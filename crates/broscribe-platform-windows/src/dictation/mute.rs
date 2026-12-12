use std::path::Path;
use std::ptr::null;
use std::sync::Mutex;

use broscribe_platform::dictation::native::{
    MuteControl, MuteJournal, MuteRecovery, volume_matches,
};
use broscribe_platform::{Error, MuteOutcome, Result, SystemAudioMuter};
use windows::Win32::{
    Foundation::ERROR_NOT_FOUND,
    Media::Audio::{
        DEVICE_STATE_ACTIVE, Endpoints::IAudioEndpointVolume, IMMDevice, IMMDeviceEnumerator,
        MMDeviceEnumerator, eConsole, eRender,
    },
    System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree},
};
use windows::core::PCWSTR;

pub struct WinSystemAudioMuter;

static OPERATION: Mutex<()> = Mutex::new(());

fn enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
        .map_err(|e| crate::error("opening WASAPI device enumerator", e))
}

fn endpoint(device: &IMMDevice) -> windows::core::Result<IAudioEndpointVolume> {
    unsafe { device.Activate(CLSCTX_ALL, None) }
}

fn identity(device: &IMMDevice) -> Result<String> {
    unsafe {
        let id = device
            .GetId()
            .map_err(|e| crate::error("reading WASAPI output ID", e))?;
        let result = id.to_string();
        CoTaskMemFree(Some(id.0.cast()));
        result.map_err(|e| crate::error("decoding WASAPI output ID", e))
    }
}

fn set(volume: &IAudioEndpointVolume, control: MuteControl, quiet: bool) -> Result<()> {
    unsafe {
        match control {
            MuteControl::Mute => volume.SetMute(quiet, null()),
            MuteControl::Volume { prior_volume } => {
                volume.SetMasterVolumeLevelScalar(if quiet { 0.0 } else { prior_volume }, null())
            }
        }
    }
    .map_err(|e| crate::error("setting WASAPI output level", e))
}

fn matches(volume: &IAudioEndpointVolume, control: MuteControl, quiet: bool) -> Result<bool> {
    unsafe {
        match control {
            MuteControl::Mute => volume.GetMute().map(|mute| mute.as_bool() == quiet),
            MuteControl::Volume { prior_volume } => volume
                .GetMasterVolumeLevelScalar()
                .map(|value| volume_matches(value, if quiet { 0.0 } else { prior_volume })),
        }
    }
    .map_err(|e| crate::error("reading WASAPI output level", e))
}

fn confirm(volume: &IAudioEndpointVolume, control: MuteControl, quiet: bool) -> Result<()> {
    if matches(volume, control, quiet)? {
        Ok(())
    } else {
        Err(Error::Unsupported(
            "WASAPI output level did not confirm the change".into(),
        ))
    }
}

impl WinSystemAudioMuter {
    fn recover_status(&self, path: &Path) -> Result<MuteRecovery> {
        let _guard = OPERATION.lock().unwrap_or_else(|e| e.into_inner());
        let journal = MuteJournal::read(path, |_| Ok(()))?;
        if journal.is_empty() {
            return journal.recover_status(path, |_| Ok(false));
        }
        let _com = crate::Com::new()?;
        let devices = enumerator()?;
        journal.recover_status(path, |entry| {
            let uid = crate::wide(&entry.device_uid);
            let device = match unsafe { devices.GetDevice(PCWSTR(uid.as_ptr())) } {
                Ok(device) => device,
                Err(e) if e.code() == ERROR_NOT_FOUND.to_hresult() => return Ok(false),
                Err(e) => return Err(crate::error("finding the saved WASAPI output", e)),
            };
            let state = unsafe { device.GetState() }
                .map_err(|e| crate::error("reading saved WASAPI output state", e))?;
            if state != DEVICE_STATE_ACTIVE {
                return Ok(false);
            }
            let volume =
                endpoint(&device).map_err(|e| crate::error("opening saved WASAPI volume", e))?;
            if matches(&volume, entry.control, true)? {
                set(&volume, entry.control, false)?;
                confirm(&volume, entry.control, false)?;
            }
            Ok(true)
        })
    }
}

impl SystemAudioMuter for WinSystemAudioMuter {
    fn mute_for_dictation(&self, path: &Path) -> Result<MuteOutcome> {
        let _guard = OPERATION.lock().unwrap_or_else(|e| e.into_inner());
        let _com = crate::Com::new()?;
        let devices = enumerator()?;
        let device = match unsafe { devices.GetDefaultAudioEndpoint(eRender, eConsole) } {
            Ok(device) => device,
            Err(e) if e.code() == ERROR_NOT_FOUND.to_hresult() => {
                return Ok(MuteOutcome::Unsupported);
            }
            Err(e) => return Err(crate::error("opening the default WASAPI output", e)),
        };
        let Ok(volume) = endpoint(&device) else {
            return Ok(MuteOutcome::Unsupported);
        };
        let uid = identity(&device)?;
        let mut journal = MuteJournal::read(path, |_| Ok(()))?;
        if journal.pending(&uid) {
            return Err(Error::AlreadyExists(
                "dictation mute recovery is pending for this output".into(),
            ));
        }
        let control = match unsafe { volume.GetMute() } {
            Ok(muted) if muted.as_bool() => return Ok(MuteOutcome::AlreadyMuted),
            Ok(_) => MuteControl::Mute,
            Err(_) => {
                let Ok(prior_volume) = (unsafe { volume.GetMasterVolumeLevelScalar() }) else {
                    return Ok(MuteOutcome::Unsupported);
                };
                if volume_matches(prior_volume, 0.0) {
                    return Ok(MuteOutcome::AlreadyMuted);
                }
                MuteControl::Volume { prior_volume }
            }
        };
        journal.apply(path, uid, control, || set(&volume, control, true))?;
        confirm(&volume, control, true)?;
        Ok(MuteOutcome::Muted)
    }

    fn restore(&self, path: &Path) -> Result<()> {
        if self.recover_status(path)?.pending {
            return Err(Error::Service {
                code: "dictation_mute_recovery_pending",
                message: "System audio unmute is still pending until the muted output reconnects."
                    .into(),
            });
        }
        Ok(())
    }

    fn recover_from_crash_marker(&self, path: &Path) -> Result<bool> {
        self.recover_status(path).map(|outcome| outcome.recovered)
    }
}
