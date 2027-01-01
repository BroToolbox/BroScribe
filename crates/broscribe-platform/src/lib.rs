//! Platform traits (design §3.2). Implementations live in the
//! `broscribe-platform-*` crates; every trait has a fake in [`fakes`].

pub mod about;
pub mod bounded;
pub mod calendar;
pub mod capture;
pub mod devices;
pub mod dictation;
pub mod encoder;
#[cfg(any(test, feature = "test-support"))]
pub mod fakes;
pub mod ffmpeg_decoder;
pub mod ffmpeg_encoder;
pub mod ffmpeg_player;
pub mod follow_up;
pub mod links;
pub mod media;
pub mod overlay;
pub mod paths;
pub mod player;
pub mod priority;
pub mod process_tree;
pub mod profile;
pub mod profile_cleanup;
pub mod release_layout;
pub mod shell;
pub mod symphonia_decoder;
pub mod system;
pub mod trust;
pub mod ui;
pub mod uninstall;
pub mod update;
pub mod verbatim;
pub mod visual;
pub mod visual_context;
pub mod watch;

pub use broscribe_core::fsutil::write_atomic_with_mode;
pub use broscribe_core::process::ProcessProbe;
pub use broscribe_core::secret;
pub use broscribe_core::{Error, Result};
pub use calendar::{
    CalendarAuthority, CalendarAuthorization, CalendarProvider, CalendarQuery, SystemCalendar,
    SystemCalendarAttendee, SystemCalendarEvent, SystemCalendarInfo, UnsupportedCalendarAuthority,
    UnsupportedSystemCalendar,
};
#[cfg(any(test, feature = "test-support"))]
pub use calendar::{FakeCalendarAuthority, FakeSystemCalendar};
pub use capture::{
    AudioDevice, CaptureSession, InputChannel, InputMeter, MicCapture, MicChunk, MicInput,
    MicOptions, MicSink, MicUsageMonitor, MicUser, SystemAudioCapture,
};
pub use devices::{DeviceDetails, DeviceInfo, DeviceTransport};
pub use dictation::*;
pub use encoder::{AudioEncoder, EncodeSettings, EncodedTrack, EncoderTrack, PcmSource};
pub use follow_up::FollowUpLauncher;
pub use links::{DirEntryKind, DirLink};
pub use media::{DecoderChain, MediaDecoder, MediaInfo, PcmSink, TrackInfo};
pub use overlay::{DictationOverlayPlacement, NotchGeometry};
pub use paths::{AppPaths, ResolvedPaths, resolve_paths};
pub use player::{AudioPlayer, PlayerState};
pub use priority::{PriorityClass, ProcessPriority};
pub use process_tree::{ProcessTreeControl, ProcessTreeHandle, TreeExit, wait_tree};
pub use profile::{
    library_fingerprint, paths_overlap, profile_key, same_path, secret_namespace, stable_path,
};
pub use shell::{
    ActivationPolicy, AppActivation, Handoff, HandoffDelivery, HandoffListener, HandoffReceiver,
    HandoffRequest, HandoffSender, InstanceChannel, StatusIconPlace, handoff_channel,
};
pub use system::{
    AgentInstanceProbe, AgentServiceStatus, Autostart, BrowserLauncher, HostPlatform, LoginJob,
    LoginRegistrationGuard, Notifier, ProcessUsage, RegisteredProfile, ResourceUsage, SecretStore,
    SettingsPane, SystemInfo, SystemSettingsOpener,
};
#[doc(hidden)]
pub use tracing;
pub use trust::{TlsTrust, TrustStore};
pub use ui::{
    AX_ROLES, AX_TRANSIENT, AnnouncementPriority, Announcer, AppUiReader, AxChange,
    AxChangeCallback, AxIncomplete, AxLimits, AxNode, AxObservation, AxRect, AxScope,
    AxScopePolicy, AxTree, DialogButtonOrder, DictationPanelProbe, DisplayAccessibility,
    DisplayPreferences, DisplaySubscription, DocumentContext, MenuItemSpec, NoDisplayAccessibility,
    NoVisualTileReader, NoopAnnouncer, StatusClickSender, StatusIcon, StatusItem, TaskbarState,
    VisualInspectOutcome, VisualTileQuery, VisualTileReader, VisualTileResult, WindowInfo,
    WindowInspector, ax_transient, is_ax_transient,
};
pub use verbatim::plain_verbatim;
pub use watch::{ChangeCallback, LibraryWatcher, WatchHandle};

/// A setup microphone check on the capture's peak, without keeping audio.
pub fn mic_check(samples: &[f32]) -> (&'static str, Option<f32>) {
    if samples.is_empty() {
        return ("no_audio", None);
    }
    let peak = samples
        .iter()
        .fold(0.0f32, |max, sample| max.max(sample.abs()));
    let dbfs = 20.0 * peak.max(1e-9).log10();
    let level = if dbfs < -70.0 {
        "silence"
    } else if dbfs < -35.0 {
        "quiet"
    } else {
        "good_level"
    };
    (level, Some(dbfs))
}

/// Whether `a` and `b` (each through its nearest existing ancestor) are on
/// one volume, so their free space is one number; `None` when unknown.
/// Unix compares device IDs. Windows compares the drive letter, or the UNC
/// server and share, case-insensitively and with or without the verbatim
/// `\\?\` form (a folder mounted into another volume reads as that drive's).
pub fn same_volume(a: &std::path::Path, b: &std::path::Path) -> Option<bool> {
    fn existing(path: &std::path::Path) -> Option<std::path::PathBuf> {
        let path = std::path::absolute(path).ok()?;
        path.ancestors()
            .find(|ancestor| std::fs::symlink_metadata(ancestor).is_ok())
            .map(std::path::Path::to_path_buf)
    }
    let (a, b) = (existing(a)?, existing(b)?);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Some(std::fs::metadata(a).ok()?.dev() == std::fs::metadata(b).ok()?.dev())
    }
    #[cfg(windows)]
    {
        Some(windows_volume(&a)? == windows_volume(&b)?)
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

/// A Windows path's volume: its drive letter, or its UNC server and share,
/// the same for the plain and the verbatim (`\\?\`) spelling.
#[cfg(windows)]
fn windows_volume(path: &std::path::Path) -> Option<(String, Option<String>)> {
    use std::path::{Component, Prefix};
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return None;
    };
    match prefix.kind() {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
            Some(((letter as char).to_ascii_uppercase().to_string(), None))
        }
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => Some((
            server.to_string_lossy().to_lowercase(),
            Some(share.to_string_lossy().to_lowercase()),
        )),
        Prefix::Verbatim(_) | Prefix::DeviceNS(_) => None,
    }
}

/// The original 10% margin applies to the whole model. Checkpointed
/// sources are already on this disk and do not need a second allocation.
pub fn model_disk_required(total: u64, occupied: u64) -> u64 {
    total.saturating_sub(occupied).saturating_add(total / 10)
}

/// Whether memory is below the desktop model recommendation.
pub fn model_download_low_memory(memory: Option<u64>) -> bool {
    memory.is_some_and(|bytes| bytes > 0 && bytes < 8 * 1024 * 1024 * 1024)
}

/// Open a regular leaf without traversing a symlink or Windows reparse point.
pub fn open_regular_nofollow(
    options: &mut std::fs::OpenOptions,
    path: &std::path::Path,
) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // Opening a special file such as a FIFO must not block before the type check.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || release_layout::is_reparse(&metadata) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Expected a regular file",
        ));
    }
    Ok(file)
}

#[cfg(all(test, windows))]
mod volume_tests {
    use std::path::Path;

    #[test]
    fn verbatim_and_plain_spellings_are_one_volume() {
        let key = |path: &str| super::windows_volume(Path::new(path));
        assert_eq!(key(r"\\?\C:\Users\synthetic"), key(r"c:\Data"));
        assert_ne!(key(r"C:\Data"), key(r"D:\Data"));
        assert_eq!(
            key(r"\\?\UNC\Server\Share\synthetic"),
            key(r"\\server\share\other")
        );
        assert_ne!(key(r"\\server\share"), key(r"\\server\other"));
        assert_eq!(key(r"\\?\Volume{synthetic}\x"), None);
        assert_eq!(
            super::same_volume(Path::new(r"\\?\C:\Windows"), Path::new(r"C:\Windows")),
            Some(true)
        );
    }
}
