use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use broscribe_platform::{CopyReason, DeliveryOutcome, HotkeyBinding, HotkeyKey};

pub const RIGHT_CTRL: u32 = 0xa3;
pub const ESCAPE: u32 = 0x1b;
pub const EXCLUDE_MONITOR: &str = "ExcludeClipboardContentFromMonitorProcessing";
pub const EXCLUDE_HISTORY: &str = "CanIncludeInClipboardHistory";
pub const EXCLUDE_CLOUD: &str = "CanUploadToCloudClipboard";

pub fn delivery_state<T: Eq>(
    pinned: Option<T>,
    focused: Option<T>,
    password: Option<bool>,
    reason: Option<CopyReason>,
    elevated: bool,
) -> DeliveryOutcome {
    if password == Some(true) {
        return DeliveryOutcome::SavedOnlySecureField;
    }
    if (focused.is_none() || focused != pinned) && reason != Some(CopyReason::CopyOnlyMode) {
        return DeliveryOutcome::Copied(CopyReason::TargetChanged);
    }
    reason
        .or_else(|| elevated.then_some(CopyReason::ElevatedTarget))
        .or_else(|| password.is_none().then_some(CopyReason::PasteUnavailable))
        .map_or(DeliveryOutcome::Pasted, DeliveryOutcome::Copied)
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

#[derive(Default)]
pub struct AbandonOnDrop(pub Arc<AtomicBool>);

impl Drop for AbandonOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub fn live_command<T>(command: T, abandoned: &AtomicBool) -> Option<T> {
    (!abandoned.load(Ordering::Acquire)).then_some(command)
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

    #[test]
    fn same_process_switch_to_password_suppresses_copy() {
        for reason in [
            None,
            Some(CopyReason::CopyOnlyMode),
            Some(CopyReason::TargetChanged),
        ] {
            assert_eq!(
                delivery_state(Some((1, 42)), Some((2, 42)), Some(true), reason, false),
                DeliveryOutcome::SavedOnlySecureField
            );
        }
        assert_eq!(
            delivery_state(Some((1, 42)), Some((2, 42)), Some(false), None, false),
            DeliveryOutcome::Copied(CopyReason::TargetChanged)
        );
        assert_eq!(
            delivery_state(Some((1, 42)), None, None, None, false),
            DeliveryOutcome::Copied(CopyReason::TargetChanged)
        );
        assert_eq!(
            delivery_state(
                None::<u64>,
                None,
                None,
                Some(CopyReason::CopyOnlyMode),
                false
            ),
            DeliveryOutcome::Copied(CopyReason::CopyOnlyMode)
        );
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
    fn abandoned_queued_command_is_skipped() {
        let (send, receive) = std::sync::mpsc::channel();
        let abandoned = AbandonOnDrop::default();
        let live = AbandonOnDrop::default();
        send.send((1, abandoned.0.clone())).unwrap();
        send.send((2, live.0.clone())).unwrap();
        drop(abandoned);
        let live: Vec<_> = receive
            .try_iter()
            .filter_map(|(command, abandoned)| live_command(command, &abandoned))
            .collect();
        assert_eq!(live, [2]);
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
