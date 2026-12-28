use std::time::{Duration, Instant};

use broscribe_platform::dictation::native::HoldGesture;
use broscribe_platform::{
    CopyReason, DeliveryOptions, DeliveryOutcome, Error, FocusedControl, HotkeyAction,
    HotkeyBinding, HotkeyKey, HotkeyKind, HotkeyModifiers, Result, TargetApp,
};

pub const CONTROL_R: u32 = 0xffe4;
pub const CONTROL_L: u32 = 0xffe3;
pub const ESCAPE: u32 = 0xff1b;
pub const RETURN: u32 = 0xff0d;
pub const MAX_CLIPBOARD_BYTES: usize = 4 * 1024 * 1024;

/// Keep keyboard focus even when the window manager lags behind. The
/// focused process can still expose a password field in a different window.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Focus {
    pub keyboard: u32,
    pub pid: Option<u32>,
    pub window: Option<u32>,
}

pub enum Field {
    Editor {
        bus: String,
        peer: String,
        path: String,
    },
    Protected,
    Unfocused,
    Other,
}

impl Focus {
    pub fn target(self, inspect: impl FnOnce(u32) -> Field) -> Option<TargetApp> {
        let pid = self.pid?;
        let field = inspect(pid);
        let secure_input = matches!(field, Field::Protected);
        let control = match field {
            Field::Editor { bus, peer, path }
                if self.window.is_some() && pid != std::process::id() =>
            {
                Some(FocusedControl::new((self.keyboard, bus, peer, path)))
            }
            _ => None,
        };
        Some(TargetApp {
            pid,
            window_id: self.window.map(u64::from),
            control,
            bundle_id: None,
            app_name: String::new(),
            secure_input,
        })
    }
}

/// A switch during AT-SPI inspection disqualifies this delivery even if
/// the original focus returns. Still check the new field for a password.
pub fn delivery_state(
    opts: &DeliveryOptions,
    mut reason: Option<CopyReason>,
    mut observe: impl FnMut() -> Result<Focus>,
    mut inspect: impl FnMut(u32) -> Field,
) -> Result<(Focus, DeliveryOutcome)> {
    let mut focus = observe()?;
    for _ in 0..3 {
        let current = focus.target(&mut inspect);
        // Preserve a more specific focus change if posting a key failed.
        let changed = reason.filter(|r| *r == CopyReason::TargetChanged);
        let outcome = match opts.check_focus(current.as_ref(), changed) {
            Ok(()) => reason.map_or(DeliveryOutcome::Pasted, DeliveryOutcome::Copied),
            Err(DeliveryOutcome::SavedOnlySecureField) => {
                return Ok((focus, DeliveryOutcome::SavedOnlySecureField));
            }
            Err(_) if opts.paste && current.is_none() && opts.expected_target.is_some() => {
                DeliveryOutcome::Copied(CopyReason::TargetChanged)
            }
            Err(outcome) => outcome,
        };
        let next = observe()?;
        if focus == next {
            return Ok((focus, outcome));
        }
        focus = next;
        reason = Some(CopyReason::TargetChanged);
    }
    Err(Error::Unsupported(
        "X11 focus kept changing during dictation delivery".into(),
    ))
}

const ENTER: Duration = Duration::from_millis(40);
const SETTLE: Duration = Duration::from_millis(180);
const TRANSFER_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Default)]
pub struct TransferTiming {
    pub wait_for_text: Option<Instant>,
    pub restore_at: Option<Instant>,
    enter: Option<Instant>,
}

impl TransferTiming {
    pub fn awaiting_text(now: Instant, press_enter: bool, restore: bool) -> Self {
        Self {
            wait_for_text: Some(now + TRANSFER_TIMEOUT),
            restore_at: restore.then_some(now + SETTLE),
            enter: press_enter.then_some(now + ENTER),
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.wait_for_text
            .or_else(|| self.enter.into_iter().chain(self.restore_at).min())
    }

    pub fn confirm_text(
        &mut self,
        now: Instant,
        target_pid: Option<u32>,
        requestor_pid: Option<u32>,
    ) {
        if self.wait_for_text.is_some_and(|deadline| now < deadline)
            && target_pid.is_some()
            && target_pid == requestor_pid
        {
            self.wait_for_text = None;
            self.enter = self.enter.map(|_| now + ENTER);
            self.restore_at = self.restore_at.map(|_| now + SETTLE);
        }
    }

    pub fn take_enter(&mut self, now: Instant) -> bool {
        if let Some(deadline) = self.wait_for_text {
            if now >= deadline {
                self.wait_for_text = None;
                self.enter = None;
                self.restore_at = Some(now);
            }
            return false;
        }
        self.enter.is_some_and(|at| now >= at) && self.enter.take().is_some()
    }

    pub fn restore_due(&self, now: Instant) -> bool {
        self.wait_for_text.is_none() && self.restore_at.is_some_and(|at| now >= at)
    }

    pub fn is_transient(&self) -> bool {
        self.wait_for_text.is_some() || self.restore_at.is_some()
    }
}

pub fn keysym(key: HotkeyKey) -> Option<u32> {
    Some(match key {
        HotkeyKey::Fn => return None,
        HotkeyKey::Space => 0x20,
        HotkeyKey::Enter => RETURN,
        HotkeyKey::Tab => 0xff09,
        HotkeyKey::Backspace => 0xff08,
        HotkeyKey::Left => 0xff51,
        HotkeyKey::Up => 0xff52,
        HotkeyKey::Right => 0xff53,
        HotkeyKey::Down => 0xff54,
        HotkeyKey::Character(c) if c.is_ascii() => u32::from(c.to_ascii_lowercase()),
        HotkeyKey::Function(n @ 1..=24) => 0xffbd + u32::from(n),
        _ => return None,
    })
}

pub fn modifier_mask(modifiers: HotkeyModifiers, alt: u16, super_key: u16) -> Option<u16> {
    if (modifiers.option && alt == 0)
        || (modifiers.command && super_key == 0)
        || (modifiers.option && modifiers.command && alt & super_key != 0)
    {
        return None;
    }
    Some(
        u16::from(modifiers.shift)
            | (u16::from(modifiers.ctrl) << 2)
            | (if modifiers.option { alt } else { 0 })
            | (if modifiers.command { super_key } else { 0 }),
    )
}

pub fn lock_variations(mask: u16) -> Vec<u16> {
    let mut masks = vec![0];
    for index in 0..8 {
        let bit = 1 << index;
        if mask & bit != 0 {
            let additions: Vec<_> = masks.iter().map(|mask| mask | bit).collect();
            masks.extend(additions);
        }
    }
    masks
}

pub fn portal_trigger(kind: HotkeyKind, binding: HotkeyBinding) -> Option<String> {
    let mut trigger = String::new();
    for (enabled, name) in [
        (binding.modifiers.ctrl, "CTRL+"),
        (binding.modifiers.option, "ALT+"),
        (binding.modifiers.shift, "SHIFT+"),
        (binding.modifiers.command, "LOGO+"),
    ] {
        if enabled {
            trigger.push_str(name);
        }
    }
    let name = match binding.key {
        HotkeyKey::RightCtrl if kind == HotkeyKind::Hold && trigger.is_empty() => "Control_R",
        _ if kind == HotkeyKind::Hold => return None,
        HotkeyKey::Fn | HotkeyKey::RightCtrl | HotkeyKey::Esc => return None,
        HotkeyKey::Space => "space",
        HotkeyKey::Enter => "Return",
        HotkeyKey::Tab => "Tab",
        HotkeyKey::Backspace => "BackSpace",
        HotkeyKey::Left => "Left",
        HotkeyKey::Right => "Right",
        HotkeyKey::Up => "Up",
        HotkeyKey::Down => "Down",
        HotkeyKey::Function(n @ 1..=24) => return Some(format!("{trigger}F{n}")),
        HotkeyKey::Character(c) => match c {
            '-' => "minus",
            '=' => "equal",
            '[' => "bracketleft",
            ']' => "bracketright",
            '\\' => "backslash",
            ';' => "semicolon",
            '\'' => "apostrophe",
            ',' => "comma",
            '.' => "period",
            '/' => "slash",
            '`' => "grave",
            c if c.is_ascii_alphanumeric() => {
                trigger.push(c.to_ascii_lowercase());
                return Some(trigger);
            }
            _ => return None,
        },
        _ => return None,
    };
    trigger.push_str(name);
    Some(trigger)
}

pub fn portal_action(id: &str, down: bool) -> Option<HotkeyAction> {
    match (id, down) {
        ("hold", true) => Some(HotkeyAction::HoldDown),
        ("hold", false) => Some(HotkeyAction::HoldUp),
        ("toggle", true) => Some(HotkeyAction::Toggle),
        ("ai", true) => Some(HotkeyAction::AiToggle),
        _ => None,
    }
}

pub fn latin1(text: &[u8]) -> Option<Vec<u8>> {
    std::str::from_utf8(text)
        .ok()?
        .chars()
        .map(|c| u8::try_from(c).ok())
        .collect()
}

pub fn key_down(map: &[u8; 32], code: u8) -> bool {
    map[usize::from(code / 8)] & (1 << (code % 8)) != 0
}

#[derive(Clone, Copy)]
pub struct RecordKey {
    pub code: u8,
    pub down: bool,
    pub time: u32,
}

pub struct RecordGesture {
    right_ctrl: u8,
    modifiers: Vec<u8>,
    pressed: [u8; 32],
    release: Option<u32>,
    hold: HoldGesture,
}

impl RecordGesture {
    pub fn new(right_ctrl: u8, modifiers: Vec<u8>, pressed: [u8; 32]) -> Self {
        let mut hold = HoldGesture::default();
        if key_down(&pressed, right_ctrl) {
            hold.key(true, true, true);
        }
        Self {
            right_ctrl,
            modifiers,
            pressed,
            release: None,
            hold,
        }
    }

    fn edge(&mut self, code: u8, down: bool) -> Option<HotkeyAction> {
        let mask = 1 << (code % 8);
        let byte = &mut self.pressed[usize::from(code / 8)];
        if down {
            *byte |= mask;
        } else {
            *byte &= !mask;
        }
        let modifiers = self
            .modifiers
            .iter()
            .any(|&code| code != self.right_ctrl && key_down(&self.pressed, code));
        self.hold.key(code == self.right_ctrl, down, modifiers)
    }

    pub fn key(&mut self, event: RecordKey, mut emit: impl FnMut(HotkeyAction)) {
        if event.code == self.right_ctrl && event.down && self.release == Some(event.time) {
            self.release = None;
            return;
        }
        if let Some(action) = self.flush_release() {
            emit(action);
        }
        if event.code == self.right_ctrl && !event.down {
            self.release = Some(event.time);
        } else if let Some(action) = self.edge(event.code, event.down) {
            emit(action);
        }
    }

    pub fn release_pending(&self) -> bool {
        self.release.is_some()
    }

    pub fn flush_release(&mut self) -> Option<HotkeyAction> {
        self.release.take()?;
        self.edge(self.right_ctrl, false)
    }

    pub fn cancel(&mut self) -> Option<HotkeyAction> {
        self.hold.cancel()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_platform::parse_hotkey;

    const ORIGINAL: Focus = Focus {
        keyboard: 52,
        pid: Some(u32::MAX),
        window: Some(41),
    };

    fn editor(path: &str) -> Field {
        Field::Editor {
            bus: "bus".into(),
            peer: ":1.42".into(),
            path: path.into(),
        }
    }

    #[test]
    fn changed_x11_or_at_spi_focus_disqualifies_automatic_delivery() {
        let opts = DeliveryOptions {
            expected_target: ORIGINAL.target(|_| editor("/one")),
            paste: true,
            press_enter: true,
            ..Default::default()
        };
        let check = |focus, path, reason| {
            delivery_state(&opts, reason, || Ok(focus), |_| editor(path))
                .unwrap()
                .1
        };
        let changed = DeliveryOutcome::Copied(CopyReason::TargetChanged);
        assert_eq!(check(ORIGINAL, "/one", None), DeliveryOutcome::Pasted);
        assert_eq!(check(ORIGINAL, "/two", None), changed);
        let child = Focus {
            keyboard: 53,
            ..ORIGINAL
        };
        assert_eq!(check(child, "/one", None), changed);
        let gone = Focus {
            keyboard: 0,
            pid: None,
            window: None,
        };
        assert_eq!(check(gone, "/one", None), changed);
        assert_eq!(
            check(ORIGINAL, "/two", Some(CopyReason::PasteUnavailable)),
            changed
        );
        let missing = DeliveryOptions {
            expected_target: ORIGINAL.target(|_| Field::Other),
            ..opts
        };
        assert_eq!(
            delivery_state(&missing, None, || Ok(ORIGINAL), |_| editor("/one"))
                .unwrap()
                .1,
            DeliveryOutcome::Copied(CopyReason::PasteUnavailable)
        );
    }

    #[test]
    fn a_switch_during_inspection_can_only_downgrade_and_rechecks_passwords() {
        let other = Focus {
            window: Some(43),
            ..ORIGINAL
        };
        for paste in [true, false] {
            let opts = DeliveryOptions {
                expected_target: ORIGINAL.target(|_| editor("/one")),
                paste,
                ..Default::default()
            };
            let mut observed = [ORIGINAL, other, ORIGINAL, ORIGINAL].into_iter();
            let result = delivery_state(
                &opts,
                None,
                || Ok(observed.next().unwrap()),
                |_| editor("/one"),
            );
            assert_eq!(
                result.unwrap().1,
                DeliveryOutcome::Copied(if paste {
                    CopyReason::TargetChanged
                } else {
                    CopyReason::CopyOnlyMode
                })
            );
            let mut observed = [ORIGINAL, other].into_iter();
            let mut fields = [editor("/one"), Field::Protected].into_iter();
            let result = delivery_state(
                &opts,
                None,
                || Ok(observed.next().unwrap()),
                |_| fields.next().unwrap(),
            );
            assert_eq!(result.unwrap().1, DeliveryOutcome::SavedOnlySecureField);
        }
    }

    #[test]
    fn clipboard_manager_cannot_start_settle_timers() {
        let start = Instant::now();
        let mut timing = TransferTiming::awaiting_text(start, true, true);
        timing.confirm_text(start + ENTER, Some(42), Some(17));
        assert_eq!(timing.deadline(), Some(start + TRANSFER_TIMEOUT));
        assert!(!timing.take_enter(start + SETTLE));
        assert!(!timing.restore_due(start + SETTLE));

        let consumed = start + SETTLE;
        timing.confirm_text(consumed, Some(42), Some(42));
        assert_eq!(timing.deadline(), Some(consumed + ENTER));
        assert!(!timing.take_enter(consumed));
        assert!(timing.take_enter(consumed + ENTER));
        assert!(!timing.take_enter(consumed + ENTER));
        assert!(!timing.restore_due(consumed + ENTER));
        assert!(timing.restore_due(consumed + SETTLE));
    }

    #[test]
    fn unverified_or_late_reads_do_not_prevent_timeout() {
        let start = Instant::now();
        let deadline = start + TRANSFER_TIMEOUT;
        let mut timing = TransferTiming::awaiting_text(start, true, false);
        timing.confirm_text(start + ENTER, None, None);
        timing.confirm_text(deadline, Some(42), Some(42));
        assert!(!timing.take_enter(deadline));
        assert!(timing.restore_due(deadline));
        assert!(!timing.take_enter(deadline + ENTER));
    }

    #[test]
    fn unconfirmed_transfer_without_restore_stays_transient_until_consumed() {
        let start = Instant::now();
        let mut timing = TransferTiming::awaiting_text(start, false, false);
        assert!(timing.is_transient());

        timing.confirm_text(start + ENTER, Some(42), Some(42));
        assert!(!timing.is_transient());

        let keep = TransferTiming::awaiting_text(start, true, true);
        assert!(keep.is_transient());
    }

    #[test]
    fn x11_uses_layout_symbols_and_all_lock_combinations() {
        let binding = parse_hotkey("Ctrl+Win+Alt+Shift+F24").unwrap();
        assert_eq!(keysym(binding.key), Some(0xffd5));
        assert_eq!(modifier_mask(binding.modifiers, 8, 64), Some(77));
        assert_eq!(modifier_mask(binding.modifiers, 0, 64), None);
        assert_eq!(lock_variations(2 | 16 | 32), [0, 2, 16, 18, 32, 34, 48, 50]);
    }

    #[test]
    fn portal_reserves_escape_and_uses_activation_edges() {
        assert_eq!(
            portal_trigger(
                HotkeyKind::Toggle,
                parse_hotkey("Ctrl+Win+Shift+/").unwrap()
            )
            .as_deref(),
            Some("CTRL+SHIFT+LOGO+slash")
        );
        assert!(portal_trigger(HotkeyKind::Toggle, parse_hotkey("Esc").unwrap()).is_none());
        assert_eq!(portal_action("hold", false), Some(HotkeyAction::HoldUp));
        assert_eq!(portal_action("toggle", false), None);
    }

    #[test]
    fn record_hold_tracks_seeded_and_live_physical_modifiers() {
        let mut keys = [0; 32];
        keys[5] = 1;
        let mut hold = RecordGesture::new(50, vec![40, 50], keys);
        let mut actions = Vec::new();
        for (code, down, time) in [
            (50, true, 1),
            (50, false, 2),
            (40, false, 3),
            (50, true, 4),
            (40, true, 5),
            (50, true, 6),
            (50, false, 7),
        ] {
            hold.key(RecordKey { code, down, time }, |action| {
                actions.push(action)
            });
        }
        assert_eq!(hold.flush_release(), None);
        assert_eq!(actions, [HotkeyAction::HoldDown, HotkeyAction::Cancel]);
    }

    #[test]
    fn record_hold_suppresses_repeat_pairs_across_packets() {
        let mut hold = RecordGesture::new(50, vec![50], [0; 32]);
        let mut actions = Vec::new();
        for (down, time) in [(true, 1), (false, 2), (true, 2), (false, 3)] {
            hold.key(
                RecordKey {
                    code: 50,
                    down,
                    time,
                },
                |action| actions.push(action),
            );
        }
        assert!(hold.release_pending());
        assert_eq!(hold.flush_release(), Some(HotkeyAction::HoldUp));
        assert_eq!(actions, [HotkeyAction::HoldDown]);
    }

    #[test]
    fn legacy_string_is_only_offered_when_representable() {
        assert_eq!(latin1("café".as_bytes()).unwrap(), b"caf\xe9");
        assert!(latin1("東京".as_bytes()).is_none());
    }
}
