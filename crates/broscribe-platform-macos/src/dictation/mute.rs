use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::ptr::{self, NonNull};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use broscribe_platform::{
    Error, MuteOutcome, Result, SystemAudioMuter, open_regular_nofollow, write_atomic_with_mode,
};
use objc2_core_audio::*;
use objc2_core_foundation::CFString;
use serde_json::{Value, json};

use crate::devices::{address, string, value};

const GLOBAL: AudioObjectPropertyScope = kAudioObjectPropertyScopeGlobal;
const OUTPUT: AudioObjectPropertyScope = kAudioObjectPropertyScopeOutput;
// AudioToolbox/AudioHardwareService.h. Some devices expose this master
// control through AudioObject APIs even when their scalar control is absent.
const VIRTUAL_MAIN_VOLUME: AudioObjectPropertySelector = u32::from_be_bytes(*b"vmvc");
const QUIET: f32 = 0.001;
const MAX_MARKER_SIZE: u64 = 4096;
static MUTE_LOCK: Mutex<()> = Mutex::new(());

pub struct MacSystemAudioMuter;

#[derive(Clone, Copy)]
enum Control {
    Mute,
    Volume {
        selector: AudioObjectPropertySelector,
        prior_volume: f32,
    },
}

impl Control {
    fn is_quiet(self, device: AudioObjectID) -> Result<bool> {
        match self {
            Self::Mute => {
                value::<u32>(device, kAudioDevicePropertyMute, OUTPUT).map(|current| current != 0)
            }
            Self::Volume { selector, .. } => {
                value::<f32>(device, selector, OUTPUT).map(|current| current.abs() <= QUIET)
            }
        }
        .map_err(|status| audio_error("checking the dictation output level", status))
    }

    fn apply(self, device: AudioObjectID, mute: bool) -> Result<()> {
        let read_matches = match self {
            Self::Mute => {
                let requested = u32::from(mute);
                set(device, kAudioDevicePropertyMute, requested)?;
                wait_for_value(|| {
                    value::<u32>(device, kAudioDevicePropertyMute, OUTPUT).map(|v| v == requested)
                })?
            }
            Self::Volume {
                selector,
                prior_volume,
            } => {
                let requested = if mute { 0.0 } else { prior_volume };
                set(device, selector, requested)?;
                wait_for_value(|| {
                    value::<f32>(device, selector, OUTPUT).map(|v| (v - requested).abs() <= QUIET)
                })?
            }
        };
        if !read_matches {
            return Err(Error::Unsupported(
                "Core Audio did not confirm the dictation output level".into(),
            ));
        }
        Ok(())
    }
}

struct Marker {
    device_uid: String,
    control: Control,
}

impl Marker {
    fn encode(&self) -> Vec<u8> {
        match self.control {
            Control::Mute => json!({
                "device_uid": self.device_uid,
                "kind": "mute",
                "prior_volume": null
            }),
            Control::Volume {
                selector,
                prior_volume,
            } => json!({
                "device_uid": self.device_uid,
                "kind": "volume",
                "selector": selector,
                "prior_volume": prior_volume
            }),
        }
        .to_string()
        .into_bytes()
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let invalid = || Error::Schema("invalid dictation mute crash marker".into());
        let data: Value = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        let device_uid = data["device_uid"]
            .as_str()
            .filter(|uid| !uid.is_empty())
            .ok_or_else(invalid)?;
        let control = match data["kind"].as_str() {
            Some("mute") => Control::Mute,
            Some("volume") => {
                let selector = data["selector"]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|&selector| {
                        selector == VIRTUAL_MAIN_VOLUME
                            || selector == kAudioDevicePropertyVolumeScalar
                    })
                    .ok_or_else(invalid)?;
                let prior_volume = data["prior_volume"]
                    .as_f64()
                    .filter(|volume| (0.0..=1.0).contains(volume) && *volume > f64::from(QUIET))
                    .ok_or_else(invalid)? as f32;
                Control::Volume {
                    selector,
                    prior_volume,
                }
            }
            _ => return Err(invalid()),
        };
        Ok(Self {
            device_uid: device_uid.into(),
            control,
        })
    }

    fn read(path: &Path) -> Result<Option<Self>> {
        let file = match open_regular_nofollow(OpenOptions::new().read(true), path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(Error::io_at(path, error)),
        };
        let metadata = file.metadata().map_err(|error| Error::io_at(path, error))?;
        // SAFETY: geteuid is a read-only process query.
        if metadata.permissions().mode() & 0o077 != 0
            || metadata.uid() != unsafe { libc::geteuid() }
        {
            return Err(Error::InvalidInput(
                "the dictation mute crash marker must be private and owned by you".into(),
            ));
        }
        let mut bytes = Vec::new();
        file.take(MAX_MARKER_SIZE + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| Error::io_at(path, error))?;
        if bytes.len() as u64 > MAX_MARKER_SIZE {
            return Err(Error::Schema(
                "the dictation mute crash marker is too large".into(),
            ));
        }
        Self::decode(&bytes).map(Some)
    }
}

fn audio_error(operation: &str, status: i32) -> Error {
    Error::Unsupported(format!(
        "Core Audio failed while {operation} (OSStatus {status})"
    ))
}

fn uid(device: AudioObjectID) -> Result<String> {
    let uid = string(device, kAudioDevicePropertyDeviceUID, GLOBAL)
        .map_err(|status| audio_error("reading the output device identity", status))?;
    if uid.is_empty() {
        return Err(Error::Unsupported(
            "the audio output device has no persistent identifier".into(),
        ));
    }
    Ok(uid)
}

fn device_for_uid(uid: &str) -> Result<AudioObjectID> {
    let cf_uid = CFString::from_str(uid);
    let qualifier: *const CFString = &*cf_uid;
    let address = address(kAudioHardwarePropertyTranslateUIDToDevice, GLOBAL);
    let mut device = kAudioObjectUnknown;
    let mut size = size_of::<AudioObjectID>() as u32;
    // SAFETY: the documented qualifier is a pointer to a live CFStringRef;
    // the output buffer is sized and aligned for an AudioObjectID.
    let status = unsafe {
        AudioObjectGetPropertyData(
            kAudioObjectSystemObject as AudioObjectID,
            NonNull::from(&address),
            size_of::<*const CFString>() as u32,
            ptr::from_ref(&qualifier).cast(),
            NonNull::from(&mut size),
            NonNull::from(&mut device).cast(),
        )
    };
    if status != 0 {
        return Err(audio_error("finding the dictation output device", status));
    }
    if size as usize != size_of::<AudioObjectID>() || device == kAudioObjectUnknown {
        return Err(Error::NotFound(
            "the dictation output device is disconnected; mute recovery is pending".into(),
        ));
    }
    Ok(device)
}

fn has(device: AudioObjectID, selector: AudioObjectPropertySelector) -> bool {
    let property = address(selector, OUTPUT);
    // SAFETY: the address points to a live, correctly sized property address.
    unsafe { AudioObjectHasProperty(device, NonNull::from(&property)) }
}

fn settable(device: AudioObjectID, selector: AudioObjectPropertySelector) -> bool {
    let property = address(selector, OUTPUT);
    let mut settable = 0;
    // SAFETY: property and settable are valid input/output buffers.
    let status = unsafe {
        AudioObjectIsPropertySettable(
            device,
            NonNull::from(&property),
            NonNull::from(&mut settable),
        )
    };
    status == 0 && settable != 0
}

fn set<T: Copy>(
    device: AudioObjectID,
    selector: AudioObjectPropertySelector,
    value: T,
) -> Result<()> {
    let property = address(selector, OUTPUT);
    // SAFETY: each caller uses the selector's documented u32 or f32 type.
    let status = unsafe {
        AudioObjectSetPropertyData(
            device,
            NonNull::from(&property),
            0,
            ptr::null(),
            size_of::<T>() as u32,
            NonNull::from(&value).cast(),
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(audio_error("setting the dictation output level", status))
    }
}

// HAL can apply a set asynchronously. Keep the marker if an effect cannot
// be confirmed. Callers should run these hardware operations on a worker.
fn wait_for_value(mut check: impl FnMut() -> std::result::Result<bool, i32>) -> Result<bool> {
    let deadline = Instant::now() + Duration::from_millis(150);
    loop {
        if check().map_err(|status| audio_error("confirming the dictation output level", status))? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn volume_control(device: AudioObjectID) -> Option<Control> {
    [VIRTUAL_MAIN_VOLUME, kAudioDevicePropertyVolumeScalar]
        .into_iter()
        .find_map(|selector| {
            if !has(device, selector) {
                return None;
            }
            let prior_volume = value::<f32>(device, selector, OUTPUT).ok()?;
            if !(0.0..=1.0).contains(&prior_volume)
                || (prior_volume > QUIET && !settable(device, selector))
            {
                return None;
            }
            Some(Control::Volume {
                selector,
                prior_volume,
            })
        })
}

fn recover(path: &Path) -> Result<bool> {
    let Some(marker) = Marker::read(path)? else {
        return Ok(false);
    };
    // Resolve the original UID, even if another device is now the default.
    // Preserve an unresolved marker so recovery can be retried after reconnect.
    let device = device_for_uid(&marker.device_uid)?;
    if marker.control.is_quiet(device)? {
        marker.control.apply(device, false)?;
    }
    fs::remove_file(path).map_err(|error| Error::io_at(path, error))?;
    Ok(true)
}

impl SystemAudioMuter for MacSystemAudioMuter {
    fn mute_for_dictation(&self, path: &Path) -> Result<MuteOutcome> {
        let _operation = MUTE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let device = value::<AudioObjectID>(
            kAudioObjectSystemObject as AudioObjectID,
            kAudioHardwarePropertyDefaultOutputDevice,
            GLOBAL,
        )
        .map_err(|status| audio_error("finding the default output device", status))?;
        if device == kAudioObjectUnknown {
            return Ok(MuteOutcome::Unsupported);
        }
        let mute = Control::Mute;
        let muted = has(device, kAudioDevicePropertyMute)
            .then(|| mute.is_quiet(device).ok())
            .flatten();
        if muted == Some(true) {
            return Ok(MuteOutcome::AlreadyMuted);
        }
        let control = if muted == Some(false) && settable(device, kAudioDevicePropertyMute) {
            mute
        } else if let Some(volume) = volume_control(device) {
            if matches!(volume, Control::Volume { prior_volume, .. } if prior_volume <= QUIET) {
                return Ok(MuteOutcome::AlreadyMuted);
            }
            volume
        } else {
            return Ok(MuteOutcome::Unsupported);
        };
        if Marker::read(path)?.is_some() {
            return Err(Error::AlreadyExists(
                "a dictation mute crash marker is awaiting recovery".into(),
            ));
        }
        let marker = Marker {
            device_uid: uid(device)?,
            control,
        };
        write_atomic_with_mode(path, &marker.encode(), Some(0o600))?;
        control.apply(device, true)?;
        Ok(MuteOutcome::Muted)
    }

    fn restore(&self, path: &Path) -> Result<()> {
        self.recover_from_crash_marker(path).map(|_| ())
    }

    fn recover_from_crash_marker(&self, path: &Path) -> Result<bool> {
        let _operation = MUTE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        recover(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_marker_is_private_and_round_trips_both_controls() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("mute.json");
        assert!(Marker::read(&path).unwrap().is_none());
        for control in [
            Control::Mute,
            Control::Volume {
                selector: VIRTUAL_MAIN_VOLUME,
                prior_volume: 0.5,
            },
        ] {
            let marker = Marker {
                device_uid: "test-output".into(),
                control,
            };
            write_atomic_with_mode(&path, &marker.encode(), Some(0o600)).unwrap();
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let restored = Marker::read(&path).unwrap().unwrap();
            assert_eq!(restored.encode(), marker.encode());
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Marker::read(&path).is_err());
    }

    #[test]
    fn crash_marker_rejects_unknown_controls_and_invalid_volumes() {
        for (selector, volume) in [
            (0, 0.5),
            (VIRTUAL_MAIN_VOLUME, 1.5),
            (VIRTUAL_MAIN_VOLUME, 0.0),
        ] {
            let bytes = json!({
                "device_uid": "test-output",
                "kind": "volume",
                "selector": selector,
                "prior_volume": volume
            })
            .to_string();
            assert!(Marker::decode(bytes.as_bytes()).is_err());
        }
    }
}
