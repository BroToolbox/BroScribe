use broscribe_platform::{
    CopyReason, DeliveryOptions, DeliveryOutcome, Error, FocusedControl, HotkeyBinding, HotkeyKey,
    Result, TargetApp,
};

pub const RIGHT_CTRL: u32 = 0xa3;
pub const ESCAPE: u32 = 0x1b;
pub const EXCLUDE_MONITOR: &str = "ExcludeClipboardContentFromMonitorProcessing";
pub const EXCLUDE_HISTORY: &str = "CanIncludeInClipboardHistory";
pub const EXCLUDE_CLOUD: &str = "CanUploadToCloudClipboard";

/// Keyboard focus may be a child HWND or shared by several virtual UIA editors.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Focus {
    pub pid: u32,
    pub window: u64,
    pub keyboard: Option<u64>,
}

pub enum Field {
    Protected,
    Other,
    Editor(Vec<i32>),
}

impl Focus {
    pub fn target(self, field: Field) -> TargetApp {
        let secure_input = matches!(field, Field::Protected);
        let control = match (self.keyboard, field) {
            (Some(hwnd), Field::Editor(id)) => Some(FocusedControl::new((hwnd, id))),
            _ => None,
        };
        TargetApp {
            pid: self.pid,
            window_id: Some(self.window),
            control,
            bundle_id: None,
            app_name: String::new(),
            secure_input,
        }
    }
}

/// A change while UIA was running can only downgrade a delivery. Recheck
/// protection at the new destination before allowing even a manual copy.
pub fn delivery_state(
    opts: &DeliveryOptions,
    mut reason: Option<CopyReason>,
    mut foreground: impl FnMut() -> Option<Focus>,
    mut inspect: impl FnMut(u32, bool) -> Field,
    elevated: impl Fn(u32) -> bool,
) -> Result<(Option<Focus>, DeliveryOutcome)> {
    let mut focus = foreground();
    for _ in 0..3 {
        let current = focus.map(|f| {
            let original = opts
                .expected_target
                .as_ref()
                .filter(|t| t.pid == f.pid && t.window_id == Some(f.window));
            if opts.paste && reason.is_none() && original.is_some() && elevated(f.pid) {
                reason = Some(CopyReason::ElevatedTarget);
            }
            let need_editor = opts.paste
                && reason.is_none()
                && f.keyboard.is_some()
                && original.is_some_and(|t| t.control.is_some());
            f.target(inspect(f.pid, need_editor))
        });
        let state = match opts.check_focus(current.as_ref(), reason) {
            Ok(()) => DeliveryOutcome::Pasted,
            Err(DeliveryOutcome::SavedOnlySecureField) => {
                return Ok((focus, DeliveryOutcome::SavedOnlySecureField));
            }
            Err(_) if opts.paste && current.is_none() && opts.expected_target.is_some() => {
                DeliveryOutcome::Copied(CopyReason::TargetChanged)
            }
            Err(outcome) => outcome,
        };
        let next = foreground();
        if focus == next {
            return Ok((focus, state));
        }
        reason = Some(CopyReason::TargetChanged);
        focus = next;
    }
    Err(Error::Unsupported(
        "Windows foreground kept changing during dictation delivery".into(),
    ))
}

pub enum PrivacyMarker {
    Absent,
    Unreadable,
    Readable(Vec<u8>),
}

pub type Snapshot = Vec<(u32, Vec<u8>)>;

pub fn snapshot_with_privacy(
    markers: [(u32, PrivacyMarker); 3],
    read_payload: impl FnOnce(&mut SnapshotBudget, &mut Snapshot),
) -> Snapshot {
    let restrict = markers
        .iter()
        .any(|(_, marker)| matches!(marker, PrivacyMarker::Unreadable));
    let mut contents: Vec<_> = markers
        .into_iter()
        .enumerate()
        .filter_map(|(index, (format, marker))| {
            if restrict {
                // Monitor exclusion is the first marker. History and cloud use 0.
                return Some((format, u32::from(index == 0).to_le_bytes().to_vec()));
            }
            match marker {
                PrivacyMarker::Readable(bytes) => Some((format, bytes)),
                _ => None,
            }
        })
        .collect();
    let mut budget = SnapshotBudget::default();
    for (_, bytes) in &contents {
        budget.include(bytes.len());
    }
    read_payload(&mut budget, &mut contents);
    contents
}

pub fn chord(binding: HotkeyBinding) -> Option<(u32, u32)> {
    let modifiers = binding.modifiers;
    // RegisterHotKey cannot distinguish AltGr from Ctrl+Alt.
    if modifiers.option && (modifiers.ctrl || binding.key == HotkeyKey::Space) {
        return None;
    }
    let vk = match binding.key {
        HotkeyKey::Space => 0x20,
        HotkeyKey::Enter => 0x0d,
        HotkeyKey::Tab => 0x09,
        HotkeyKey::Backspace => 0x08,
        HotkeyKey::Left => 0x25,
        HotkeyKey::Up => 0x26,
        HotkeyKey::Right => 0x27,
        HotkeyKey::Down => 0x28,
        HotkeyKey::Function(n @ 1..=24) => 0x6f + u32::from(n),
        HotkeyKey::Character(c) => match c.to_ascii_uppercase() {
            c @ ('A'..='Z' | '0'..='9') => u32::from(c),
            ';' => 0xba,
            '=' => 0xbb,
            ',' => 0xbc,
            '-' => 0xbd,
            '.' => 0xbe,
            '/' => 0xbf,
            '`' => 0xc0,
            '[' => 0xdb,
            '\\' => 0xdc,
            ']' => 0xdd,
            '\'' => 0xde,
            _ => return None,
        },
        _ => return None,
    };
    let flags = u32::from(modifiers.option)
        | (u32::from(modifiers.ctrl) << 1)
        | (u32::from(modifiers.shift) << 2)
        | (u32::from(modifiers.command) << 3);
    Some((flags, vk))
}

pub fn is_hold(binding: HotkeyBinding) -> bool {
    binding.key == HotkeyKey::RightCtrl && binding.modifiers == Default::default()
}

pub fn is_elevated_target(current: (bool, u32), target: (bool, u32)) -> bool {
    target.1 > current.1 || (target.0 && !current.0)
}

pub fn skip_format(format: u32, name: &str) -> bool {
    matches!(name, "DataObject" | "Ole Private Data")
        || matches!(format, 0x0200..=0x03ff | 0x0080..=0x008e)
}

#[derive(Default)]
pub struct SnapshotBudget {
    formats: usize,
    bytes: usize,
}

impl SnapshotBudget {
    pub fn full(&self) -> bool {
        self.formats >= 16
    }

    pub fn fits(&self, bytes: usize) -> bool {
        !self.full() && bytes <= 4 * 1024 * 1024 - self.bytes
    }

    pub fn include(&mut self, bytes: usize) -> bool {
        if !self.fits(bytes) {
            return false;
        }
        self.formats += 1;
        self.bytes += bytes;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_platform::parse_hotkey;

    const FOCUS: Focus = Focus {
        pid: 42,
        window: 11,
        keyboard: Some(12),
    };

    fn paste_options() -> DeliveryOptions {
        DeliveryOptions {
            paste: true,
            expected_target: Some(FOCUS.target(Field::Editor(vec![42, 900]))),
            ..Default::default()
        }
    }

    #[test]
    fn another_editor_in_the_same_window_cannot_receive_a_key() {
        let opts = paste_options();
        let check = |focus, editor, elevated| {
            delivery_state(
                &opts,
                None,
                || focus,
                |_, needed| match editor {
                    Some(id) if needed => Field::Editor(vec![42, id]),
                    _ => Field::Other,
                },
                |_| elevated,
            )
            .unwrap()
            .1
        };
        let same = Some(FOCUS);
        let other_child = Some(Focus {
            keyboard: Some(13),
            ..FOCUS
        });
        let unknown_child = Some(Focus {
            keyboard: None,
            ..FOCUS
        });
        // A successful paste must not authorize Return into a different editor.
        assert_eq!(check(same, Some(900), false), DeliveryOutcome::Pasted);
        let changed = DeliveryOutcome::Copied(CopyReason::TargetChanged);
        assert_eq!(check(same, Some(901), false), changed);
        assert_eq!(check(other_child, Some(900), false), changed);
        assert_eq!(check(None, None, false), changed);
        assert_eq!(
            check(same, Some(900), true),
            DeliveryOutcome::Copied(CopyReason::ElevatedTarget)
        );
        let unknown = DeliveryOutcome::Copied(CopyReason::PasteUnavailable);
        assert_eq!(check(unknown_child, Some(900), false), unknown);
        assert_eq!(check(same, None, false), unknown);
    }

    #[test]
    fn same_process_switch_to_password_suppresses_copy() {
        let other = Focus {
            window: 22,
            ..FOCUS
        };
        for paste in [true, false] {
            for protected in [true, false] {
                let opts = DeliveryOptions {
                    paste,
                    ..paste_options()
                };
                let mut samples = [FOCUS, other, other].into_iter();
                let mut calls = 0;
                let (_, outcome) = delivery_state(
                    &opts,
                    None,
                    || samples.next(),
                    |_, needed| {
                        calls += 1;
                        assert_eq!(needed, paste && calls == 1);
                        if calls == 2 && protected {
                            Field::Protected
                        } else {
                            Field::Other
                        }
                    },
                    |_| false,
                )
                .unwrap();
                assert_eq!(calls, 2);
                let expected = if protected {
                    DeliveryOutcome::SavedOnlySecureField
                } else if paste {
                    DeliveryOutcome::Copied(CopyReason::TargetChanged)
                } else {
                    DeliveryOutcome::Copied(CopyReason::CopyOnlyMode)
                };
                assert_eq!(outcome, expected);
            }
        }
    }

    #[test]
    fn unreadable_privacy_marker_restricts_restored_payload() {
        let snapshot = snapshot_with_privacy(
            [
                (101, PrivacyMarker::Absent),
                (102, PrivacyMarker::Unreadable),
                (103, PrivacyMarker::Readable(vec![1, 0, 0, 0])),
            ],
            |budget, contents| {
                let payload = vec![b'x', 0, 0, 0];
                if budget.include(payload.len()) {
                    contents.push((13, payload));
                }
            },
        );
        assert_eq!(
            snapshot,
            [
                (101, vec![1, 0, 0, 0]),
                (102, vec![0; 4]),
                (103, vec![0; 4]),
                (13, vec![b'x', 0, 0, 0]),
            ]
        );
    }

    #[test]
    fn maps_chords_and_reserves_ambiguous_keys() {
        for unsupported in ["Esc", "Ctrl+Alt+K", "Alt+Space", "RightCtrl", "Fn"] {
            assert_eq!(chord(parse_hotkey(unsupported).unwrap()), None);
        }
        assert!(is_hold(parse_hotkey("RightCtrl").unwrap()));
        assert_eq!(
            chord(parse_hotkey("Ctrl+Shift+Space").unwrap()),
            Some((6, 0x20))
        );
        assert_eq!(chord(parse_hotkey("Win+F24").unwrap()), Some((8, 0x87)));
    }

    #[test]
    fn clipboard_bounds_and_integrity_gate() {
        for name in [EXCLUDE_MONITOR, EXCLUDE_HISTORY, EXCLUDE_CLOUD] {
            assert!(!skip_format(0xc001, name));
        }
        assert!(skip_format(0xc001, "DataObject"));
        assert!(skip_format(0xc001, "Ole Private Data"));
        assert!(skip_format(0x0200, ""));
        assert!(!skip_format(13, ""));
        let mut budget = SnapshotBudget::default();
        assert!(budget.include(4 * 1024 * 1024));
        assert!(!budget.include(1));
        let mut budget = SnapshotBudget::default();
        assert!((0..16).all(|_| budget.include(1)));
        assert!(!budget.include(1));
        assert!(is_elevated_target((false, 0x2000), (true, 0x3000)));
        assert!(!is_elevated_target((true, 0x3000), (true, 0x3000)));
    }
}
