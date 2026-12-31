//! macOS implementations of the platform traits. Empty on other systems.
#![cfg(target_os = "macos")]

pub mod about;
mod announcer;
mod autostart;
mod ax;
mod browser;
mod calendar;
mod decoder;
mod desktop;
mod devices;
mod dictation;
mod display;
mod encoder;
mod follow_up;
mod keychain;
mod mic;
mod mic_usage;
mod notifier;
mod overlay;
mod peer;
mod player;
mod priority;
mod resource;
mod status_item;
mod system_info;
mod tap;
pub mod uninstall;
mod update;
mod visual;
mod watcher;
mod windows;

pub use announcer::MacAnnouncer;
pub use autostart::{AgentStatus, MacAutostart};
pub use notifier::MacNotifier;

use std::path::PathBuf;

use broscribe_platform::ffmpeg_decoder::FfmpegDecoder;
use broscribe_platform::symphonia_decoder::SymphoniaDecoder;
use broscribe_platform::{AppPaths, DecoderChain, ProcessProbe};

pub use ax::MacAppUiReader;
pub use browser::{MacBrowserLauncher, MacSystemSettings};
pub use calendar::{
    CalendarKind, EventStoreAccess, MAX_WINDOW_S, MacSystemCalendar, PROMPT_TIMEOUT,
    ParticipantKind, RawCalendar, RawCalendarEvent, RawParticipant, SourceKind, eligible_calendars,
    selected_events,
};
pub use decoder::MacMediaDecoder;
pub use desktop::MacDesktopInterruptions;
pub use devices::MacDeviceInfo;
pub use dictation::{MacDictationOutput, MacGlobalHotkeyMonitor, MacSystemAudioMuter};
pub use display::MacDisplayAccessibility;
pub use encoder::MacAudioEncoder;
pub use follow_up::MacFollowUpLauncher;
pub use keychain::{KEYCHAIN_SERVICE, MacKeychain, profile_identity};
pub use mic::MacMicCapture;
pub use mic_usage::MacMicUsageMonitor;
pub use overlay::MacRecordingOverlay;
pub use peer::{MacPeerCredentials, socket_location};
pub use player::{MacAudioPlayer, NATIVE_EXTENSIONS};
pub use priority::MacProcessPriority;
pub use resource::MacResourceUsage;
pub use status_item::MacStatusItem;
pub use system_info::MacSystemInfo;
pub use tap::MacSystemAudioCapture;
pub use update::MacUpdatePlatform;
pub use visual::MacVisualTileReader;
pub use watcher::MacLibraryWatcher;
pub use windows::{MacDictationTextReader, MacWindowInspector};

/// Confirmation dialogs place Cancel before the action on macOS (SYS-151).
pub fn dialog_button_order() -> broscribe_platform::DialogButtonOrder {
    broscribe_platform::DialogButtonOrder::CancelFirst
}

/// The status icon lives in the menu bar on macOS (SHL-14).
pub fn status_icon_place() -> broscribe_platform::StatusIconPlace {
    broscribe_platform::StatusIconPlace::MenuBar
}

/// `~/Library/Application Support/BroScribe`, `~/Library/Caches/BroScribe`, `~/BroScribe`.
pub struct MacPaths {
    home: PathBuf,
}

impl MacPaths {
    pub fn new() -> Self {
        Self {
            home: std::env::home_dir().unwrap_or_else(|| PathBuf::from("/")),
        }
    }
}

impl Default for MacPaths {
    fn default() -> Self {
        Self::new()
    }
}

impl AppPaths for MacPaths {
    fn data_dir(&self) -> PathBuf {
        self.home.join("Library/Application Support/BroScribe")
    }
    fn default_data_dir_source(&self) -> &'static str {
        "HOME"
    }
    fn cache_dir(&self) -> PathBuf {
        self.home.join("Library/Caches/BroScribe")
    }
    fn documents_dir(&self) -> PathBuf {
        self.home.join("Documents")
    }
    fn default_library_dir(&self) -> PathBuf {
        self.home.join("BroScribe")
    }
}

/// Liveness via `kill(pid, 0)`; `EPERM` (another user's process) counts as alive.
pub struct MacProcessProbe;

impl ProcessProbe for MacProcessProbe {
    fn is_alive(&self, pid: u32) -> bool {
        broscribe_platform_unix::process_is_alive(pid)
    }

    fn current_pid(&self) -> u32 {
        std::process::id()
    }
}

/// Decoders in order: AVFoundation (native containers and codecs, one track
/// at a time), symphonia (formats AVFoundation cannot open, such as Ogg),
/// then ffmpeg when `ffmpeg` and `ffprobe` are installed. A decoder that
/// fails before emitting audio passes the file to the next one.
pub fn decoder_chain() -> DecoderChain {
    DecoderChain::new(vec![
        Box::new(MacMediaDecoder),
        Box::new(SymphoniaDecoder::new()),
        Box::new(FfmpegDecoder::locate()),
    ])
}

#[cfg(test)]
mod test_audio {
    use std::path::Path;

    /// 16-bit PCM WAV with `channels` interleaved channels.
    pub(crate) fn write_wav(path: &Path, rate: u32, channels: u16, interleaved: &[i16]) {
        let data = (interleaved.len() * 2) as u32;
        let mut bytes = Vec::with_capacity(44 + data as usize);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&channels.to_le_bytes());
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
        bytes.extend_from_slice(&(channels * 2).to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data.to_le_bytes());
        for sample in interleaved {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        std::fs::write(path, bytes).unwrap();
    }

    pub(crate) fn energy(samples: &[f32], frequency: f64, rate: f64) -> f64 {
        let (mut real, mut imaginary) = (0.0, 0.0);
        for (index, sample) in samples.iter().enumerate() {
            let phase = std::f64::consts::TAU * frequency * index as f64 / rate;
            real += f64::from(*sample) * phase.cos();
            imaginary += f64::from(*sample) * phase.sin();
        }
        real * real + imaginary * imaginary
    }

    /// Mono 440 Hz tone with a peak in signed 16-bit PCM units.
    pub(crate) fn write_tone_wav(path: &Path, seconds: u32, rate: u32, peak: f64) {
        let samples: Vec<_> = (0..rate * seconds)
            .map(|frame| {
                let phase = f64::from(frame) * 440.0 * std::f64::consts::TAU / f64::from(rate);
                (phase.sin() * peak) as i16
            })
            .collect();
        write_wav(path, rate, 1, &samples);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_process_is_alive() {
        let p = MacProcessProbe;
        assert!(p.is_alive(p.current_pid()));
        assert!(!p.is_alive(0));
        assert!(!p.is_alive(u32::MAX));
    }

    #[test]
    fn paths_under_home() {
        let p = MacPaths {
            home: PathBuf::from("/Users/example"),
        };
        assert_eq!(
            p.data_dir(),
            PathBuf::from("/Users/example/Library/Application Support/BroScribe")
        );
        assert_eq!(
            p.default_library_dir(),
            PathBuf::from("/Users/example/BroScribe")
        );
    }

    #[test]
    fn chain_is_avfoundation_then_symphonia_then_optional_ffmpeg() {
        let chain = decoder_chain();
        let names = chain.names();
        assert_eq!(names[..2], [MacMediaDecoder::NAME, SymphoniaDecoder::NAME]);
        let ffmpeg = FfmpegDecoder::locate().is_available();
        assert_eq!(names.len(), 2 + usize::from(ffmpeg));
        assert_eq!(names.get(2) == Some(&"ffmpeg"), ffmpeg);
    }
}
