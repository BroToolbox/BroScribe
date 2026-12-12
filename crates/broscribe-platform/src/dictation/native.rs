//! Shared policy for desktop adapters with pinned windows and endpoint IDs.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use super::TargetApp;
use crate::{Error, Result, open_regular_nofollow, write_atomic_with_mode};

pub fn target_matches(expected: &TargetApp, current: &TargetApp) -> bool {
    expected.pid != 0
        && expected.pid == current.pid
        && expected.window_id.is_some()
        && expected.window_id == current.window_id
}

pub struct DeliveryGeneration {
    generation: AtomicU64,
    input: Mutex<()>,
}

impl DeliveryGeneration {
    pub const fn new() -> Self {
        Self {
            generation: AtomicU64::new(0),
            input: Mutex::new(()),
        }
    }

    pub fn begin(&self) -> u64 {
        let _input = self.input.lock().unwrap_or_else(|e| e.into_inner());
        self.generation
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1)
    }

    pub fn current(&self, generation: u64) -> bool {
        self.generation.load(Ordering::Relaxed) == generation
    }

    pub fn send_if_current<T>(&self, generation: u64, send: impl FnOnce() -> T) -> Option<T> {
        let _input = self.input.lock().unwrap_or_else(|e| e.into_inner());
        self.current(generation).then(send)
    }
}

impl Default for DeliveryGeneration {
    fn default() -> Self {
        Self::new()
    }
}

/// Edges for a pass-through RightCtrl gesture. Auto-repeat after cancellation
/// must stay cancelled until the physical key is released.
#[derive(Default)]
pub struct HoldGesture {
    down: bool,
    active: bool,
}

impl HoldGesture {
    pub fn key(
        &mut self,
        right_ctrl: bool,
        down: bool,
        other_modifiers: bool,
    ) -> Option<super::HotkeyAction> {
        use super::HotkeyAction::*;
        if right_ctrl {
            let previous = std::mem::replace(&mut self.down, down);
            if down && !previous && !other_modifiers {
                self.active = true;
                return Some(HoldDown);
            }
            if !down && std::mem::take(&mut self.active) {
                return Some(HoldUp);
            }
        } else if down && std::mem::take(&mut self.active) {
            return Some(Cancel);
        }
        None
    }
    pub fn cancel(&mut self) -> Option<super::HotkeyAction> {
        std::mem::take(&mut self.active).then_some(super::HotkeyAction::Cancel)
    }
}

const MAX_MARKER_BYTES: u64 = 4096;
const VOLUME_TOLERANCE: f32 = 0.02;

pub fn volume_matches(actual: f32, expected: f32) -> bool {
    (actual - expected).abs() <= VOLUME_TOLERANCE
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MuteControl {
    Mute,
    Volume { prior_volume: f32 },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MuteEntry {
    pub device_uid: String,
    #[serde(flatten)]
    pub control: MuteControl,
}

#[derive(Default, Serialize, Deserialize)]
pub struct MuteJournal {
    devices: Vec<MuteEntry>,
}

impl MuteJournal {
    pub fn pending(&self, uid: &str) -> bool {
        self.devices.iter().any(|entry| entry.device_uid == uid)
    }

    pub fn read(path: &Path, check_private: impl FnOnce(&File) -> Result<()>) -> Result<Self> {
        let file = match open_regular_nofollow(OpenOptions::new().read(true), path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(Error::io_at(path, e)),
        };
        check_private(&file)?;
        let mut bytes = Vec::new();
        file.take(MAX_MARKER_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| Error::io_at(path, e))?;
        Self::decode(&bytes)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let invalid = || Error::Schema("invalid dictation mute crash marker".into());
        if bytes.len() as u64 > MAX_MARKER_BYTES {
            return Err(invalid());
        }
        let journal: Self = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        for (index, entry) in journal.devices.iter().enumerate() {
            if entry.device_uid.is_empty()
                || entry.device_uid.contains('\0')
                || journal.devices[..index]
                    .iter()
                    .any(|prior| prior.device_uid == entry.device_uid)
                || matches!(entry.control, MuteControl::Volume { prior_volume }
                    if !(VOLUME_TOLERANCE..=1.0).contains(&prior_volume))
            {
                return Err(invalid());
            }
        }
        Ok(journal)
    }

    fn write(&self, path: &Path) -> Result<()> {
        if self.devices.is_empty() {
            return match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                Err(e) => Err(Error::io_at(path, e)),
            };
        }
        let bytes = serde_json::to_vec(self).map_err(|e| Error::Schema(e.to_string()))?;
        if bytes.len() as u64 > MAX_MARKER_BYTES {
            return Err(Error::InvalidInput(
                "dictation mute crash marker exceeds 4096 bytes".into(),
            ));
        }
        Self::decode(&bytes)?;
        write_atomic_with_mode(path, &bytes, Some(0o600))
    }

    /// A synchronous rejection means the change was never applied. Once a
    /// write was accepted, the caller confirms it separately and leaves the
    /// entry pending if the device disappeared or failed to confirm.
    pub fn apply(
        &mut self,
        path: &Path,
        device_uid: String,
        control: MuteControl,
        write: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        if self.pending(&device_uid) {
            return Err(Error::AlreadyExists(
                "dictation mute recovery is pending for this output".into(),
            ));
        }
        self.devices.push(MuteEntry {
            device_uid,
            control,
        });
        if let Err(error) = self.write(path) {
            self.devices.pop();
            return Err(error);
        }
        if let Err(error) = write() {
            self.devices.pop();
            self.write(path).map_err(|rollback| {
                Error::Internal(format!(
                    "{error}. Dictation mute journal rollback also failed ({rollback})"
                ))
            })?;
            return Err(error);
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.devices.is_empty()
    }

    pub fn recover_status(
        mut self,
        path: &Path,
        mut restore: impl FnMut(&MuteEntry) -> Result<bool>,
    ) -> Result<MuteRecovery> {
        let before = self.devices.len();
        let mut failure = None;
        self.devices.retain(|entry| match restore(entry) {
            Ok(handled) => !handled,
            Err(e) => {
                failure.get_or_insert(e);
                true
            }
        });
        let recovered = self.devices.len() < before;
        if recovered || before == 0 {
            self.write(path)?;
        }
        failure.map_or(
            Ok(MuteRecovery {
                recovered,
                pending: !self.devices.is_empty(),
            }),
            Err,
        )
    }

    pub fn recover(
        self,
        path: &Path,
        restore: impl FnMut(&MuteEntry) -> Result<bool>,
    ) -> Result<bool> {
        self.recover_status(path, restore)
            .map(|outcome| outcome.recovered)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MuteRecovery {
    pub recovered: bool,
    pub pending: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_stays_cancelled_until_control_is_released() {
        use super::super::HotkeyAction;

        let mut hold = HoldGesture::default();
        assert_eq!(hold.key(true, true, false), Some(HotkeyAction::HoldDown));
        assert_eq!(hold.key(false, true, false), Some(HotkeyAction::Cancel));
        assert_eq!(hold.key(true, true, false), None);
        assert_eq!(hold.key(true, false, false), None);
        assert_eq!(hold.key(true, true, true), None);
    }

    #[test]
    fn journal_bounds_before_effect_and_rolls_back_rejected_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mute.json");
        let mut journal = MuteJournal::default();
        assert!(
            journal
                .apply(&path, "x".repeat(4096), MuteControl::Mute, || panic!(
                    "write"
                ))
                .is_err()
        );
        assert!(!path.exists());
        let mut journal = MuteJournal::default();
        journal
            .apply(&path, "first".into(), MuteControl::Mute, || Ok(()))
            .unwrap();
        assert!(
            journal
                .apply(&path, "first".into(), MuteControl::Mute, || panic!(
                    "duplicate"
                ))
                .is_err()
        );
        assert!(
            journal
                .apply(&path, "second".into(), MuteControl::Mute, || Err(
                    Error::Unsupported("write".into())
                ))
                .is_err()
        );
        let journal = MuteJournal::read(&path, |_| Ok(())).unwrap();
        assert!(journal.pending("first"));
        assert!(!journal.pending("second"));
        assert!(!journal.recover(&path, |_| Ok(false)).unwrap());
        assert!(
            MuteJournal::read(&path, |_| Ok(()))
                .unwrap()
                .recover(&path, |_| Ok(true))
                .unwrap()
        );
        assert!(!path.exists());
    }

    #[test]
    fn journal_recover_status_tracks_partial_and_full_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mute.json");
        let mut journal = MuteJournal::default();
        journal
            .apply(&path, "first".into(), MuteControl::Mute, || Ok(()))
            .unwrap();
        journal
            .apply(&path, "second".into(), MuteControl::Mute, || Ok(()))
            .unwrap();

        let status = MuteJournal::read(&path, |_| Ok(()))
            .unwrap()
            .recover_status(&path, |_| Ok(false))
            .unwrap();
        assert_eq!(
            status,
            MuteRecovery {
                recovered: false,
                pending: true
            }
        );
        assert!(path.exists());

        let status = MuteJournal::read(&path, |_| Ok(()))
            .unwrap()
            .recover_status(&path, |entry| Ok(entry.device_uid == "first"))
            .unwrap();
        assert_eq!(
            status,
            MuteRecovery {
                recovered: true,
                pending: true
            }
        );
        assert!(path.exists());
        assert!(
            !MuteJournal::read(&path, |_| Ok(()))
                .unwrap()
                .pending("first")
        );
        assert!(
            MuteJournal::read(&path, |_| Ok(()))
                .unwrap()
                .pending("second")
        );

        let status = MuteJournal::read(&path, |_| Ok(()))
            .unwrap()
            .recover_status(&path, |_| Ok(true))
            .unwrap();
        assert_eq!(
            status,
            MuteRecovery {
                recovered: true,
                pending: false
            }
        );
        assert!(!path.exists());
    }

    #[test]
    fn volume_tolerance_and_delayed_input_generation() {
        assert!(volume_matches(0.019, 0.0));
        assert!(!volume_matches(0.021, 0.0));
        assert!(volume_matches(0.49, 0.5));
        assert!(!volume_matches(f32::NAN, 0.5));
        let generation = DeliveryGeneration::new();
        let old = generation.begin();
        let latest = generation.begin();
        assert_eq!(
            generation.send_if_current(old, || panic!("stale input")),
            None::<()>
        );
        assert_eq!(generation.send_if_current(latest, || 7), Some(7));
    }
}
