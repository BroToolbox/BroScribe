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
const QUIET: f32 = 0.001;
const VOLUME_RESTORE_TOLERANCE: f32 = 0.02;
const MAX_MARKER_SIZE: u64 = 4096;
const MAX_JOURNAL_ENTRIES: usize = 8;
static MUTE_LOCK: Mutex<()> = Mutex::new(());

pub struct MacSystemAudioMuter;

trait AudioBackend {
    fn default_output_device(&self) -> Result<Option<AudioObjectID>>;
    fn device_uid(&self, device: AudioObjectID) -> Result<String>;
    fn device_for_uid(&self, uid: &str) -> Result<Option<AudioObjectID>>;
    fn has_property(&self, device: AudioObjectID, selector: AudioObjectPropertySelector) -> bool;
    fn is_settable(&self, device: AudioObjectID, selector: AudioObjectPropertySelector) -> bool;
    fn get_u32(
        &self,
        device: AudioObjectID,
        selector: AudioObjectPropertySelector,
    ) -> std::result::Result<u32, i32>;
    fn set_u32(
        &self,
        device: AudioObjectID,
        selector: AudioObjectPropertySelector,
        val: u32,
    ) -> Result<()>;
    fn get_f32(
        &self,
        device: AudioObjectID,
        selector: AudioObjectPropertySelector,
    ) -> std::result::Result<f32, i32>;
    fn set_f32(
        &self,
        device: AudioObjectID,
        selector: AudioObjectPropertySelector,
        val: f32,
    ) -> Result<()>;
    fn confirm_timeout(&self) -> Duration {
        Duration::from_millis(150)
    }
    fn poll_interval(&self) -> Duration {
        Duration::from_millis(10)
    }
}

struct CoreAudioBackend;

impl AudioBackend for CoreAudioBackend {
    fn default_output_device(&self) -> Result<Option<AudioObjectID>> {
        let device = value::<AudioObjectID>(
            kAudioObjectSystemObject as AudioObjectID,
            kAudioHardwarePropertyDefaultOutputDevice,
            GLOBAL,
        )
        .map_err(|status| audio_error("finding the default output device", status))?;
        Ok((device != kAudioObjectUnknown).then_some(device))
    }

    fn device_uid(&self, device: AudioObjectID) -> Result<String> {
        uid(device)
    }

    fn device_for_uid(&self, uid: &str) -> Result<Option<AudioObjectID>> {
        device_for_uid(uid)
    }

    fn has_property(&self, device: AudioObjectID, selector: AudioObjectPropertySelector) -> bool {
        has(device, selector)
    }

    fn is_settable(&self, device: AudioObjectID, selector: AudioObjectPropertySelector) -> bool {
        settable(device, selector)
    }

    fn get_u32(
        &self,
        device: AudioObjectID,
        selector: AudioObjectPropertySelector,
    ) -> std::result::Result<u32, i32> {
        value::<u32>(device, selector, OUTPUT)
    }

    fn set_u32(
        &self,
        device: AudioObjectID,
        selector: AudioObjectPropertySelector,
        val: u32,
    ) -> Result<()> {
        set(device, selector, val)
    }

    fn get_f32(
        &self,
        device: AudioObjectID,
        selector: AudioObjectPropertySelector,
    ) -> std::result::Result<f32, i32> {
        value::<f32>(device, selector, OUTPUT)
    }

    fn set_f32(
        &self,
        device: AudioObjectID,
        selector: AudioObjectPropertySelector,
        val: f32,
    ) -> Result<()> {
        set(device, selector, val)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Control {
    Mute,
    Volume {
        selector: AudioObjectPropertySelector,
        prior_volume: f32,
    },
}

impl Control {
    fn is_quiet(self, backend: &dyn AudioBackend, device: AudioObjectID) -> Result<bool> {
        match self {
            Self::Mute => backend
                .get_u32(device, kAudioDevicePropertyMute)
                .map(|current| current != 0),
            Self::Volume { selector, .. } => backend
                .get_f32(device, selector)
                .map(|current| current.abs() <= QUIET),
        }
        .map_err(|status| audio_error("checking the dictation output level", status))
    }

    fn set(self, backend: &dyn AudioBackend, device: AudioObjectID, mute: bool) -> Result<()> {
        match self {
            Self::Mute => backend.set_u32(device, kAudioDevicePropertyMute, u32::from(mute)),
            Self::Volume {
                selector,
                prior_volume,
            } => {
                let requested = if mute { 0.0 } else { prior_volume };
                backend.set_f32(device, selector, requested)
            }
        }
    }

    fn confirm(self, backend: &dyn AudioBackend, device: AudioObjectID, mute: bool) -> Result<()> {
        let read_matches = match self {
            Self::Mute => {
                let requested = u32::from(mute);
                wait_for_value(backend.confirm_timeout(), backend.poll_interval(), || {
                    backend
                        .get_u32(device, kAudioDevicePropertyMute)
                        .map(|v| v == requested)
                })?
            }
            Self::Volume {
                selector,
                prior_volume,
            } => {
                let requested = if mute { 0.0 } else { prior_volume };
                wait_for_value(backend.confirm_timeout(), backend.poll_interval(), || {
                    backend.get_f32(device, selector).map(|v| {
                        if mute {
                            v.abs() <= QUIET
                        } else {
                            v > QUIET && (v - requested).abs() <= VOLUME_RESTORE_TOLERANCE
                        }
                    })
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

#[derive(Clone, Debug, PartialEq)]
struct Marker {
    device_uid: String,
    control: Control,
    pending: bool,
}

impl Marker {
    fn to_json(&self) -> Value {
        match self.control {
            Control::Mute => json!({
                "device_uid": self.device_uid,
                "pending": self.pending,
                "kind": "mute",
                "prior_volume": null
            }),
            Control::Volume {
                selector,
                prior_volume,
            } => json!({
                "device_uid": self.device_uid,
                "pending": self.pending,
                "kind": "volume",
                "selector": selector,
                "prior_volume": prior_volume
            }),
        }
    }

    fn from_value(data: &Value) -> Result<Self> {
        let invalid = || Error::Schema("invalid dictation mute crash marker".into());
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
                    .filter(|&selector| selector == kAudioDevicePropertyVolumeScalar)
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
            pending: match data.get("pending") {
                Some(value) => value.as_bool().ok_or_else(invalid)?,
                None => false,
            },
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct MarkerJournal {
    devices: Vec<Marker>,
}

impl MarkerJournal {
    fn encode(&self) -> Vec<u8> {
        json!({
            "devices": self.devices.iter().map(Marker::to_json).collect::<Vec<_>>()
        })
        .to_string()
        .into_bytes()
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let invalid = || Error::Schema("invalid dictation mute crash marker".into());
        let data: Value = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        let entries = data["devices"].as_array().ok_or_else(invalid)?;
        if entries.len() > MAX_JOURNAL_ENTRIES {
            return Err(invalid());
        }
        let mut devices = Vec::with_capacity(entries.len());
        for entry in entries {
            let marker = Marker::from_value(entry)?;
            if devices
                .iter()
                .any(|existing: &Marker| existing.device_uid == marker.device_uid)
            {
                return Err(invalid());
            }
            devices.push(marker);
        }
        Ok(Self { devices })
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

    fn write(&self, path: &Path) -> Result<()> {
        if self.devices.is_empty() {
            match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
                Err(error) => Err(Error::io_at(path, error)),
            }
        } else {
            let bytes = self.encode();
            if bytes.len() as u64 > MAX_MARKER_SIZE {
                return Err(Error::InvalidInput(
                    "dictation mute crash marker exceeds maximum size".into(),
                ));
            }
            write_atomic_with_mode(path, &bytes, Some(0o600))
        }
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

fn device_for_uid(uid: &str) -> Result<Option<AudioObjectID>> {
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
        return Ok(None);
    }
    Ok(Some(device))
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
fn wait_for_value(
    timeout: Duration,
    poll_interval: Duration,
    mut check: impl FnMut() -> std::result::Result<bool, i32>,
) -> Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        if check().map_err(|status| audio_error("confirming the dictation output level", status))? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        if !poll_interval.is_zero() {
            std::thread::sleep(poll_interval);
        }
    }
}

fn volume_control(backend: &dyn AudioBackend, device: AudioObjectID) -> Option<Control> {
    let selector = kAudioDevicePropertyVolumeScalar;
    if !backend.has_property(device, selector) {
        return None;
    }
    let prior_volume = backend.get_f32(device, selector).ok()?;
    if !(0.0..=1.0).contains(&prior_volume)
        || (prior_volume > QUIET && !backend.is_settable(device, selector))
    {
        return None;
    }
    Some(Control::Volume {
        selector,
        prior_volume,
    })
}

fn mute_for_dictation_with(backend: &dyn AudioBackend, path: &Path) -> Result<MuteOutcome> {
    let Some(device) = backend.default_output_device()? else {
        return Ok(MuteOutcome::Unsupported);
    };
    let mut journal = MarkerJournal::read(path)?.unwrap_or_default();
    let device_uid = backend.device_uid(device)?;
    if journal
        .devices
        .iter()
        .any(|entry| entry.device_uid == device_uid)
    {
        return Err(Error::AlreadyExists(
            "a dictation mute crash marker for this output device is awaiting recovery".into(),
        ));
    }
    let mute = Control::Mute;
    let muted = backend
        .has_property(device, kAudioDevicePropertyMute)
        .then(|| mute.is_quiet(backend, device).ok())
        .flatten();
    if muted == Some(true) {
        return Ok(MuteOutcome::AlreadyMuted);
    }
    let control = if muted == Some(false) && backend.is_settable(device, kAudioDevicePropertyMute) {
        mute
    } else if let Some(volume) = volume_control(backend, device) {
        if matches!(volume, Control::Volume { prior_volume, .. } if prior_volume <= QUIET) {
            return Ok(MuteOutcome::AlreadyMuted);
        }
        volume
    } else {
        return Ok(MuteOutcome::Unsupported);
    };

    if journal.devices.len() >= MAX_JOURNAL_ENTRIES {
        return Err(Error::AlreadyExists(
            "too many pending dictation mute crash markers are awaiting recovery".into(),
        ));
    }
    journal.devices.push(Marker {
        device_uid: device_uid.clone(),
        control,
        pending: true,
    });
    journal.write(path)?;

    if let Err(err) = control.set(backend, device, true) {
        // Core Audio rejected the write synchronously, so no mute occurred.
        journal
            .devices
            .retain(|entry| entry.device_uid != device_uid);
        if let Err(rollback_err) = journal.write(path) {
            return Err(Error::Unsupported(format!(
                "{err}; additionally failed to roll back mute crash marker (recovery required): {rollback_err}"
            )));
        }
        return Err(err);
    }
    control.confirm(backend, device, true)?;
    journal.devices.last_mut().expect("new mute marker").pending = false;
    journal.write(path)?;
    Ok(MuteOutcome::Muted)
}

fn recover_status_with(backend: &dyn AudioBackend, path: &Path) -> Result<(bool, bool)> {
    let Some(journal) = MarkerJournal::read(path)? else {
        return Ok((false, false));
    };
    if journal.devices.is_empty() {
        journal.write(path)?;
        return Ok((false, false));
    }
    let mut remaining = Vec::with_capacity(journal.devices.len());
    let mut recovered_any = false;
    let mut first_error = None;
    for entry in journal.devices {
        match backend.device_for_uid(&entry.device_uid) {
            Ok(Some(device)) => {
                let res = (|| {
                    // A pending write may have taken effect, may still be
                    // settling, or may never have reached the device.
                    if entry.pending || entry.control.is_quiet(backend, device)? {
                        entry.control.set(backend, device, false)?;
                        entry.control.confirm(backend, device, false)?;
                    }
                    Ok(())
                })();
                match res {
                    Ok(()) => recovered_any = true,
                    Err(err) => {
                        if first_error.is_none() {
                            first_error = Some(err);
                        }
                        remaining.push(entry);
                    }
                }
            }
            Ok(None) => {
                // Keep disconnected device entries without blocking other outputs.
                remaining.push(entry);
            }
            Err(err) => {
                if first_error.is_none() {
                    first_error = Some(err);
                }
                remaining.push(entry);
            }
        }
    }
    let pending = !remaining.is_empty();
    MarkerJournal { devices: remaining }.write(path)?;
    if let Some(err) = first_error {
        return Err(err);
    }
    Ok((recovered_any, pending))
}

fn recover_with(backend: &dyn AudioBackend, path: &Path) -> Result<bool> {
    recover_status_with(backend, path).map(|(recovered, _)| recovered)
}

fn restore_with(backend: &dyn AudioBackend, path: &Path) -> Result<()> {
    let (_, pending) = recover_status_with(backend, path)?;
    if pending {
        return Err(Error::Service {
            code: "dictation_mute_recovery_pending",
            message: "System audio unmute is still pending until the muted output reconnects."
                .into(),
        });
    }
    Ok(())
}

impl SystemAudioMuter for MacSystemAudioMuter {
    fn mute_for_dictation(&self, path: &Path) -> Result<MuteOutcome> {
        let _operation = MUTE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        mute_for_dictation_with(&CoreAudioBackend, path)
    }

    fn restore(&self, path: &Path) -> Result<()> {
        let _operation = MUTE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        restore_with(&CoreAudioBackend, path)
    }

    fn recover_from_crash_marker(&self, path: &Path) -> Result<bool> {
        let _operation = MUTE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        recover_with(&CoreAudioBackend, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    struct FakeDevice {
        id: AudioObjectID,
        uid: String,
        muted: Option<bool>,
        volume: Option<f32>,
        connected: bool,
        fail_next_set: bool,
        freeze_readback: bool,
        quantize_step: Option<f32>,
    }

    struct FakeAudioBackend {
        default_uid: RefCell<Option<String>>,
        devices: RefCell<HashMap<AudioObjectID, FakeDevice>>,
        on_next_fail_set: RefCell<Option<Box<dyn FnMut()>>>,
    }

    impl FakeAudioBackend {
        fn with_device(uid: &str, muted: Option<bool>, volume: Option<f32>) -> Self {
            let mut devices = HashMap::new();
            devices.insert(
                1,
                FakeDevice {
                    id: 1,
                    uid: uid.into(),
                    muted,
                    volume,
                    connected: true,
                    fail_next_set: false,
                    freeze_readback: false,
                    quantize_step: None,
                },
            );
            Self {
                default_uid: RefCell::new(Some(uid.into())),
                devices: RefCell::new(devices),
                on_next_fail_set: RefCell::new(None),
            }
        }
    }

    impl AudioBackend for FakeAudioBackend {
        fn default_output_device(&self) -> Result<Option<AudioObjectID>> {
            let uid = self.default_uid.borrow().clone();
            Ok(uid.and_then(|uid| {
                self.devices
                    .borrow()
                    .values()
                    .find(|d| d.connected && d.uid == uid)
                    .map(|d| d.id)
            }))
        }

        fn device_uid(&self, device: AudioObjectID) -> Result<String> {
            Ok(self.devices.borrow()[&device].uid.clone())
        }

        fn device_for_uid(&self, uid: &str) -> Result<Option<AudioObjectID>> {
            Ok(self
                .devices
                .borrow()
                .values()
                .find(|d| d.connected && d.uid == uid)
                .map(|d| d.id))
        }

        fn has_property(
            &self,
            device: AudioObjectID,
            selector: AudioObjectPropertySelector,
        ) -> bool {
            let devices = self.devices.borrow();
            let d = &devices[&device];
            match selector {
                s if s == kAudioDevicePropertyMute => d.muted.is_some(),
                s if s == kAudioDevicePropertyVolumeScalar => d.volume.is_some(),
                _ => false,
            }
        }

        fn is_settable(
            &self,
            device: AudioObjectID,
            selector: AudioObjectPropertySelector,
        ) -> bool {
            self.has_property(device, selector)
        }

        fn get_u32(
            &self,
            device: AudioObjectID,
            selector: AudioObjectPropertySelector,
        ) -> std::result::Result<u32, i32> {
            let devices = self.devices.borrow();
            let d = &devices[&device];
            if selector == kAudioDevicePropertyMute {
                d.muted.map(u32::from).ok_or(-1)
            } else {
                Err(-1)
            }
        }

        fn set_u32(
            &self,
            device: AudioObjectID,
            selector: AudioObjectPropertySelector,
            val: u32,
        ) -> Result<()> {
            let mut devices = self.devices.borrow_mut();
            let d = devices.get_mut(&device).unwrap();
            if d.fail_next_set {
                d.fail_next_set = false;
                drop(devices);
                if let Some(mut cb) = self.on_next_fail_set.borrow_mut().take() {
                    cb();
                }
                return Err(audio_error("setting the dictation output level", -50));
            }
            if selector == kAudioDevicePropertyMute && !d.freeze_readback {
                d.muted = Some(val != 0);
            }
            Ok(())
        }

        fn get_f32(
            &self,
            device: AudioObjectID,
            selector: AudioObjectPropertySelector,
        ) -> std::result::Result<f32, i32> {
            let devices = self.devices.borrow();
            let d = &devices[&device];
            if selector == kAudioDevicePropertyVolumeScalar {
                d.volume.ok_or(-1)
            } else {
                Err(-1)
            }
        }

        fn set_f32(
            &self,
            device: AudioObjectID,
            selector: AudioObjectPropertySelector,
            val: f32,
        ) -> Result<()> {
            let mut devices = self.devices.borrow_mut();
            let d = devices.get_mut(&device).unwrap();
            if d.fail_next_set {
                d.fail_next_set = false;
                return Err(audio_error("setting the dictation output level", -50));
            }
            if selector == kAudioDevicePropertyVolumeScalar && !d.freeze_readback {
                let snapped = match d.quantize_step {
                    Some(step) if val > 0.0 => (val / step).round() * step,
                    _ => val,
                };
                d.volume = Some(snapped.clamp(0.0, 1.0));
            }
            Ok(())
        }

        fn confirm_timeout(&self) -> Duration {
            Duration::from_millis(2)
        }

        fn poll_interval(&self) -> Duration {
            Duration::ZERO
        }
    }

    #[test]
    fn crash_marker_is_private_and_round_trips_both_controls() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("mute.json");
        assert!(MarkerJournal::read(&path).unwrap().is_none());
        for control in [
            Control::Mute,
            Control::Volume {
                selector: kAudioDevicePropertyVolumeScalar,
                prior_volume: 0.5,
            },
        ] {
            let journal = MarkerJournal {
                devices: vec![Marker {
                    device_uid: "test-output".into(),
                    control,
                    pending: false,
                }],
            };
            journal.write(&path).unwrap();
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let restored = MarkerJournal::read(&path).unwrap().unwrap();
            assert_eq!(restored, journal);
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(MarkerJournal::read(&path).is_err());
    }

    #[test]
    fn crash_marker_rejects_unknown_controls_and_invalid_volumes() {
        for (selector, volume) in [
            (0, 0.5),
            (kAudioDevicePropertyVolumeScalar, 1.5),
            (kAudioDevicePropertyVolumeScalar, 0.0),
        ] {
            let bytes = json!({
                "devices": [{
                    "device_uid": "test-output",
                    "kind": "volume",
                    "selector": selector,
                    "prior_volume": volume
                }]
            })
            .to_string();
            assert!(MarkerJournal::decode(bytes.as_bytes()).is_err());
        }
    }

    #[test]
    fn failed_write_clears_marker_while_confirm_timeout_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mute.json");
        let backend = FakeAudioBackend::with_device("built-in", Some(false), None);
        backend
            .devices
            .borrow_mut()
            .get_mut(&1)
            .unwrap()
            .fail_next_set = true;

        assert!(mute_for_dictation_with(&backend, &path).is_err());
        assert!(!path.exists(), "rejected Core Audio write leaves no marker");
        assert_eq!(
            mute_for_dictation_with(&backend, &path).unwrap(),
            MuteOutcome::Muted
        );
        assert!(recover_with(&backend, &path).unwrap());
        assert!(!path.exists());

        // Freeze readback: set succeeds (muting externally), confirm times out, marker stays.
        backend
            .devices
            .borrow_mut()
            .get_mut(&1)
            .unwrap()
            .freeze_readback = true;
        assert!(mute_for_dictation_with(&backend, &path).is_err());
        assert!(MarkerJournal::read(&path).unwrap().is_some());
        assert!(matches!(
            mute_for_dictation_with(&backend, &path),
            Err(Error::AlreadyExists(_))
        ));
        {
            let mut devices = backend.devices.borrow_mut();
            let device = devices.get_mut(&1).unwrap();
            // The original mute only becomes visible after the timeout.
            device.muted = Some(true);
        }
        assert!(recover_with(&backend, &path).is_err());
        assert!(MarkerJournal::read(&path).unwrap().unwrap().devices[0].pending);
        backend
            .devices
            .borrow_mut()
            .get_mut(&1)
            .unwrap()
            .freeze_readback = false;
        assert!(recover_with(&backend, &path).unwrap());
        assert_eq!(backend.devices.borrow()[&1].muted, Some(false));
        assert!(!path.exists());
    }

    #[test]
    fn pending_marker_recovers_when_the_device_is_already_unmuted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mute.json");
        let backend = FakeAudioBackend::with_device("built-in", Some(false), None);
        MarkerJournal {
            devices: vec![Marker {
                device_uid: "built-in".into(),
                control: Control::Mute,
                pending: true,
            }],
        }
        .write(&path)
        .unwrap();

        assert!(recover_with(&backend, &path).unwrap());
        assert!(!path.exists());
        assert_eq!(
            mute_for_dictation_with(&backend, &path).unwrap(),
            MuteOutcome::Muted
        );
    }

    #[test]
    fn quantized_volume_restores_and_disconnected_devices_do_not_block_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mute.json");
        let backend = FakeAudioBackend::with_device("bt-headset", None, Some(0.5));
        {
            let mut devs = backend.devices.borrow_mut();
            let bt = devs.get_mut(&1).unwrap();
            bt.quantize_step = Some(0.0156);
            devs.insert(
                2,
                FakeDevice {
                    id: 2,
                    uid: "speakers".into(),
                    muted: Some(false),
                    volume: None,
                    connected: true,
                    fail_next_set: false,
                    freeze_readback: false,
                    quantize_step: None,
                },
            );
        }

        // Mute BT headset via volume, then disconnect it before restore.
        assert_eq!(
            mute_for_dictation_with(&backend, &path).unwrap(),
            MuteOutcome::Muted
        );
        backend.devices.borrow_mut().get_mut(&1).unwrap().connected = false;
        assert!(!recover_with(&backend, &path).unwrap());
        assert_eq!(
            MarkerJournal::read(&path).unwrap().unwrap().devices.len(),
            1
        );

        // Switch default output to speakers: pending disconnected headset does not block mute.
        *backend.default_uid.borrow_mut() = Some("speakers".into());
        assert_eq!(
            mute_for_dictation_with(&backend, &path).unwrap(),
            MuteOutcome::Muted
        );
        assert_eq!(
            MarkerJournal::read(&path).unwrap().unwrap().devices.len(),
            2
        );

        // Reconnect headset and recover both devices cleanly, tolerating quantized volume step.
        backend.devices.borrow_mut().get_mut(&1).unwrap().connected = true;
        assert!(recover_with(&backend, &path).unwrap());
        assert!(!path.exists());
        assert_eq!(backend.devices.borrow()[&2].muted, Some(false));
        let restored_vol = backend.devices.borrow()[&1].volume.unwrap();
        assert!((restored_vol - 0.5).abs() <= VOLUME_RESTORE_TOLERANCE);
    }

    #[test]
    fn already_muted_device_writes_no_marker() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mute.json");
        let backend = FakeAudioBackend::with_device("built-in", Some(true), None);
        assert_eq!(
            mute_for_dictation_with(&backend, &path).unwrap(),
            MuteOutcome::AlreadyMuted
        );
        assert!(!path.exists());
    }

    #[test]
    fn oversized_journal_entry_is_rejected_before_muting_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mute.json");
        let uid = "x".repeat(MAX_MARKER_SIZE as usize + 64);
        let backend = FakeAudioBackend::with_device(&uid, Some(false), None);

        assert!(matches!(
            mute_for_dictation_with(&backend, &path),
            Err(Error::InvalidInput(_))
        ));
        assert!(!path.exists());
        assert_eq!(backend.devices.borrow()[&1].muted, Some(false));
    }

    #[test]
    fn rollback_failure_after_core_audio_rejection_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mute.json");
        let backend = FakeAudioBackend::with_device("built-in", Some(false), None);
        backend
            .devices
            .borrow_mut()
            .get_mut(&1)
            .unwrap()
            .fail_next_set = true;
        let blocked_path = path.clone();
        *backend.on_next_fail_set.borrow_mut() = Some(Box::new(move || {
            // Replace the marker file with a directory so journal.write's remove_file fails
            // deterministically without relying on chmod behavior under root.
            fs::remove_file(&blocked_path).unwrap();
            fs::create_dir(&blocked_path).unwrap();
        }));

        let err = mute_for_dictation_with(&backend, &path).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Core Audio failed"), "{msg}");
        assert!(msg.contains("roll back mute crash marker"), "{msg}");
        assert_eq!(backend.devices.borrow()[&1].muted, Some(false));
        fs::remove_dir(&path).unwrap();
    }

    #[test]
    fn reconnected_device_reports_pending_restore_and_cannot_masquerade_as_already_muted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mute.json");
        let backend = FakeAudioBackend::with_device("bt-headset", Some(false), None);

        assert_eq!(
            mute_for_dictation_with(&backend, &path).unwrap(),
            MuteOutcome::Muted
        );
        backend.devices.borrow_mut().get_mut(&1).unwrap().connected = false;
        let err = restore_with(&backend, &path).unwrap_err();
        assert_eq!(err.code(), "dictation_mute_recovery_pending");
        assert!(MarkerJournal::read(&path).unwrap().is_some());

        // Reconnect while still muted: must refuse with AlreadyExists until recovered.
        backend.devices.borrow_mut().get_mut(&1).unwrap().connected = true;
        assert!(matches!(
            mute_for_dictation_with(&backend, &path),
            Err(Error::AlreadyExists(_))
        ));

        restore_with(&backend, &path).unwrap();
        assert!(!path.exists());
        assert_eq!(backend.devices.borrow()[&1].muted, Some(false));

        // Manually muted device without a journal entry stays muted and untouched on restore.
        backend.devices.borrow_mut().get_mut(&1).unwrap().muted = Some(true);
        assert_eq!(
            mute_for_dictation_with(&backend, &path).unwrap(),
            MuteOutcome::AlreadyMuted
        );
        restore_with(&backend, &path).unwrap();
        assert_eq!(backend.devices.borrow()[&1].muted, Some(true));
    }
}
