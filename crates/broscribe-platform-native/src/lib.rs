//! The one place that picks the platform implementation for the current OS.

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
compile_error!("BroScribe supports macOS, Windows and Linux");

#[cfg(target_os = "linux")]
use broscribe_platform_linux as imp;
#[cfg(target_os = "macos")]
use broscribe_platform_macos as imp;
#[cfg(target_os = "windows")]
use broscribe_platform_windows as imp;
#[cfg(target_os = "linux")]
use imp::LinuxSystemSettings as NativeSystemSettings;
#[cfg(target_os = "macos")]
use imp::MacSystemSettings as NativeSystemSettings;
#[cfg(target_os = "windows")]
use imp::WinSystemSettings as NativeSystemSettings;

mod about;
mod calendar;
mod cue;
mod instance;
pub mod ipc;
pub mod library_switch;
#[cfg(unix)]
mod process_tree;
mod trust;
pub mod uninstall;
#[cfg(not(target_os = "macos"))]
mod watcher;

use broscribe_platform::visual_context::{ContextReader, Purpose};
use broscribe_platform::{
    AppPaths, AppUiReader, AudioPlayer, BrowserLauncher, CalendarAuthority, DecoderChain,
    FollowUpLauncher, LibraryWatcher, MicCapture, MicUsageMonitor, ProcessProbe, ResourceUsage,
    Result, SecretStore, StatusClickSender, StatusItem, SystemCalendar, SystemInfo,
    WindowInspector,
};
use broscribe_platform::{HostPlatform, SystemSettingsOpener};

pub use instance::NativeInstanceChannel;

pub struct NativePlatform;

impl NativePlatform {
    /// No notification source means the document picker stays unavailable.
    pub fn desktop_interruptions()
    -> Option<Box<dyn broscribe_platform::visual_context::DesktopInterruptions>> {
        #[cfg(target_os = "macos")]
        return Some(Box::new(imp::MacDesktopInterruptions));
        #[cfg(target_os = "windows")]
        return Some(Box::new(imp::WinDesktopInterruptions));
        #[cfg(target_os = "linux")]
        return Some(Box::new(imp::LinuxDesktopInterruptions::default()));
    }

    /// Selects the platform's title style for fixed notification copy.
    pub fn notification_title(mac: &str, other: &str) -> String {
        if Self::host_platform() == HostPlatform::MacOs {
            mac
        } else {
            other
        }
        .into()
    }

    pub fn jump_list(
        data_dir: Option<&std::path::Path>,
        library: Option<&std::path::Path>,
    ) -> Result<Option<Box<dyn broscribe_platform::shell::JumpList>>> {
        #[cfg(target_os = "windows")]
        {
            Ok(Some(Box::new(imp::WinJumpList::new(data_dir, library)?)))
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (data_dir, library);
            Ok(None)
        }
    }

    pub fn decoder_chain() -> DecoderChain {
        imp::decoder_chain()
    }

    /// The agent provides remote calendar authority on every platform and
    /// live opt-in/grant generations on macOS over its private endpoint.
    /// This process never calls EventKit for these checks.
    pub fn calendar_authority(data_dir: &std::path::Path) -> Box<dyn CalendarAuthority> {
        Box::new(calendar::HelperCalendarAuthority::new(ipc::Endpoint::new(
            data_dir,
        )))
    }

    pub fn system_settings() -> impl SystemSettingsOpener {
        NativeSystemSettings
    }

    pub fn host_platform() -> HostPlatform {
        Self::system_settings().host_platform()
    }

    /// Directory links for agent skill folders: symlinks on Unix, NTFS
    /// junctions on Windows.
    pub fn dir_link() -> std::sync::Arc<dyn broscribe_platform::DirLink> {
        #[cfg(unix)]
        {
            std::sync::Arc::new(broscribe_platform::links::UnixDirLink)
        }
        #[cfg(target_os = "windows")]
        {
            std::sync::Arc::new(imp::WinDirLink)
        }
    }
}

#[cfg(not(target_os = "macos"))]
impl NativePlatform {
    pub fn library_watcher() -> Box<dyn LibraryWatcher> {
        Box::new(watcher::NotifyLibraryWatcher)
    }

    /// The system calendar is a macOS feature.
    pub fn system_calendar() -> Box<dyn SystemCalendar> {
        Box::new(broscribe_platform::UnsupportedSystemCalendar)
    }

    /// AccessKit announces live regions through UIA on Windows and AT-SPI on Linux.
    pub fn announcer() -> std::sync::Arc<dyn broscribe_platform::Announcer> {
        std::sync::Arc::new(broscribe_platform::NoopAnnouncer)
    }
}

#[cfg(target_os = "macos")]
impl NativePlatform {
    pub fn diagnostic_policy() -> broscribe_platform::about::DiagnosticPolicy {
        broscribe_platform::about::DiagnosticPolicy {
            external_tools_beside_executable: false,
            native_playback: true,
            reader_permission_is_app_specific: true,
        }
    }

    pub fn paths() -> Box<dyn AppPaths> {
        Box::new(imp::MacPaths::new())
    }

    pub fn process_probe() -> Box<dyn ProcessProbe> {
        Box::new(imp::MacProcessProbe)
    }

    pub fn mic_capture() -> Box<dyn MicCapture> {
        Box::new(imp::MacMicCapture)
    }

    pub fn system_audio_capture() -> std::sync::Arc<dyn broscribe_platform::SystemAudioCapture> {
        std::sync::Arc::new(imp::MacSystemAudioCapture::default())
    }

    pub fn process_priority() -> std::sync::Arc<dyn broscribe_platform::ProcessPriority> {
        std::sync::Arc::new(imp::MacProcessPriority)
    }

    pub fn audio_encoder() -> std::sync::Arc<dyn broscribe_platform::AudioEncoder> {
        std::sync::Arc::new(imp::MacAudioEncoder)
    }

    pub fn device_info() -> Box<dyn broscribe_platform::DeviceInfo> {
        Box::new(imp::MacDeviceInfo)
    }

    /// Processes holding a microphone (meeting detection).
    pub fn mic_usage_monitor() -> Box<dyn MicUsageMonitor> {
        Box::new(imp::MacMicUsageMonitor::new())
    }

    /// On-screen windows (meeting detection); titles only with Screen Recording.
    pub fn window_inspector() -> Box<dyn WindowInspector> {
        Box::new(imp::MacWindowInspector::default())
    }

    /// Whether window titles are readable; never prompts for the permission.
    pub fn window_titles_available() -> bool {
        imp::MacWindowInspector::titles_available()
    }

    /// Meeting-app UI through the Accessibility API (readers, design §9).
    /// Observers must be attached on the UI loop's main thread.
    pub fn app_ui_reader() -> Box<dyn AppUiReader> {
        Box::new(imp::MacAppUiReader::default())
    }

    /// Optional non-prompting visual/OCR tile fallback scoped to `data_dir`.
    pub fn visual_tile_reader_for(
        _data_dir: &std::path::Path,
    ) -> std::sync::Arc<dyn broscribe_platform::VisualTileReader> {
        std::sync::Arc::new(imp::MacVisualTileReader::default())
    }

    /// Main-thread player (`!Send`).
    pub fn audio_player() -> Box<dyn AudioPlayer> {
        Box::new(imp::MacAudioPlayer::new())
    }

    pub fn library_watcher() -> Box<dyn LibraryWatcher> {
        Box::new(imp::MacLibraryWatcher)
    }

    pub fn system_info() -> Box<dyn SystemInfo> {
        Box::new(imp::MacSystemInfo)
    }

    /// The calling process's peak memory and CPU time (bench workers).
    pub fn resource_usage() -> Box<dyn ResourceUsage> {
        Box::new(imp::MacResourceUsage)
    }

    pub fn browser() -> Box<dyn BrowserLauncher> {
        Box::new(imp::MacBrowserLauncher)
    }

    /// Follow-up drafts staged under `cache_dir` (the profile's cache folder).
    pub fn follow_up(cache_dir: &std::path::Path) -> Box<dyn FollowUpLauncher> {
        Box::new(imp::MacFollowUpLauncher::new(cache_dir.to_path_buf()))
    }

    /// The Keychain store for provider API keys and integration tokens of
    /// the data folder `data_dir` (see [`Self::secret_service`]).
    pub fn secret_store(data_dir: &std::path::Path) -> Box<dyn SecretStore> {
        Box::new(imp::MacKeychain::with_service(&Self::secret_service(
            imp::KEYCHAIN_SERVICE,
            data_dir,
        )))
    }

    pub fn notifier(_profile: Option<&std::path::Path>) -> Box<dyn broscribe_platform::Notifier> {
        Box::new(imp::MacNotifier)
    }

    /// EventKit access. Only the installed agent may use it: its bundle owns
    /// the calendar grant (other processes get `helper_required` on request).
    pub fn system_calendar() -> Box<dyn SystemCalendar> {
        Box::new(imp::MacSystemCalendar)
    }

    pub fn autostart(executable: std::path::PathBuf) -> Box<dyn broscribe_platform::Autostart> {
        Box::new(imp::MacAutostart::new(executable))
    }

    /// The menu-bar item. Call on the main thread, inside the UI event loop
    /// (GPUI's launch callback); errors otherwise. Clicks arrive on `clicks`
    /// as menu item ids.
    pub fn status_item(clicks: StatusClickSender) -> Result<Box<dyn StatusItem>> {
        Ok(Box::new(imp::MacStatusItem::new(clicks)?))
    }
    /// The recording panel's nonactivating overlay. Use on the main thread.
    pub fn recording_overlay() -> std::rc::Rc<dyn broscribe_platform::overlay::RecordingOverlay> {
        std::rc::Rc::new(imp::MacRecordingOverlay::default())
    }

    /// Direct assistive-technology announcements on macOS (Q1 Option B).
    pub fn announcer() -> std::sync::Arc<dyn broscribe_platform::Announcer> {
        std::sync::Arc::new(imp::MacAnnouncer)
    }

    /// Increase Contrast and Reduce Transparency (ACC-32).
    pub fn display_accessibility() -> std::sync::Arc<dyn broscribe_platform::DisplayAccessibility> {
        std::sync::Arc::new(imp::MacDisplayAccessibility)
    }
}

#[cfg(target_os = "windows")]
impl NativePlatform {
    pub fn diagnostic_policy() -> broscribe_platform::about::DiagnosticPolicy {
        broscribe_platform::about::DiagnosticPolicy {
            external_tools_beside_executable: true,
            native_playback: false,
            reader_permission_is_app_specific: false,
        }
    }

    pub fn paths() -> Box<dyn AppPaths> {
        Box::new(imp::WinPaths::new())
    }
    pub fn process_probe() -> Box<dyn ProcessProbe> {
        Box::new(imp::WinProcessProbe)
    }
    pub fn mic_capture() -> Box<dyn MicCapture> {
        Box::new(imp::WinMicCapture)
    }
    pub fn system_audio_capture() -> std::sync::Arc<dyn broscribe_platform::SystemAudioCapture> {
        std::sync::Arc::new(imp::WinSystemAudioCapture::default())
    }
    pub fn process_priority() -> std::sync::Arc<dyn broscribe_platform::ProcessPriority> {
        std::sync::Arc::new(imp::WinProcessPriority)
    }
    pub fn audio_encoder() -> std::sync::Arc<dyn broscribe_platform::AudioEncoder> {
        std::sync::Arc::new(imp::audio_encoder())
    }
    pub fn device_info() -> Box<dyn broscribe_platform::DeviceInfo> {
        Box::new(imp::WinDeviceInfo)
    }
    pub fn mic_usage_monitor() -> Box<dyn MicUsageMonitor> {
        Box::new(imp::WinMicUsageMonitor::default())
    }
    pub fn window_inspector() -> Box<dyn WindowInspector> {
        Box::new(imp::WinWindowInspector)
    }
    pub fn window_titles_available() -> bool {
        true
    }
    pub fn app_ui_reader() -> Box<dyn AppUiReader> {
        Box::new(imp::WinAppUiReader)
    }
    /// Optional non-prompting visual/OCR tile fallback scoped to `data_dir`.
    pub fn visual_tile_reader_for(
        _data_dir: &std::path::Path,
    ) -> std::sync::Arc<dyn broscribe_platform::VisualTileReader> {
        std::sync::Arc::new(imp::WinVisualTileReader::default())
    }
    pub fn audio_player() -> Box<dyn AudioPlayer> {
        Box::new(imp::audio_player())
    }
    pub fn system_info() -> Box<dyn SystemInfo> {
        Box::new(imp::WinSystemInfo)
    }
    pub fn resource_usage() -> Box<dyn ResourceUsage> {
        Box::new(imp::WinResourceUsage)
    }
    pub fn browser() -> Box<dyn BrowserLauncher> {
        Box::new(imp::WinBrowserLauncher)
    }
    /// Follow-up drafts staged under `cache_dir` (the profile's cache folder).
    pub fn follow_up(cache_dir: &std::path::Path) -> Box<dyn FollowUpLauncher> {
        Box::new(imp::WinFollowUpLauncher::new(cache_dir.to_path_buf()))
    }
    /// Credential Manager for the data folder `data_dir` (see [`Self::secret_service`]).
    pub fn secret_store(data_dir: &std::path::Path) -> Box<dyn SecretStore> {
        Box::new(imp::WinSecretStore::with_service(&Self::secret_service(
            imp::SECRET_SERVICE_BASE,
            data_dir,
        )))
    }
    pub fn status_item(clicks: StatusClickSender) -> Result<Box<dyn StatusItem>> {
        Ok(Box::new(imp::WinStatusItem::new(clicks)?))
    }
    pub fn recording_overlay() -> std::rc::Rc<dyn broscribe_platform::overlay::RecordingOverlay> {
        std::rc::Rc::new(imp::WinRecordingOverlay)
    }
    pub fn autostart(executable: std::path::PathBuf) -> Box<dyn broscribe_platform::Autostart> {
        Box::new(imp::WinAutostart::new(executable))
    }
    pub fn notifier(profile: Option<&std::path::Path>) -> Box<dyn broscribe_platform::Notifier> {
        Box::new(imp::WinNotifier::new(profile))
    }
    pub fn process_tree_control() -> std::sync::Arc<dyn broscribe_platform::ProcessTreeControl> {
        std::sync::Arc::new(imp::WinProcessTreeControl)
    }

    /// A Windows contrast theme (ACC-32).
    pub fn display_accessibility() -> std::sync::Arc<dyn broscribe_platform::DisplayAccessibility> {
        std::sync::Arc::new(imp::WinDisplayAccessibility)
    }
}

#[cfg(target_os = "linux")]
impl NativePlatform {
    pub fn diagnostic_policy() -> broscribe_platform::about::DiagnosticPolicy {
        broscribe_platform::about::DiagnosticPolicy {
            external_tools_beside_executable: false,
            native_playback: false,
            reader_permission_is_app_specific: false,
        }
    }

    pub fn paths() -> Box<dyn AppPaths> {
        Box::new(imp::LinuxPaths::new())
    }
    pub fn process_probe() -> Box<dyn ProcessProbe> {
        Box::new(imp::LinuxProcessProbe)
    }
    pub fn mic_capture() -> Box<dyn MicCapture> {
        Box::new(imp::LinuxMicCapture)
    }
    pub fn system_audio_capture() -> std::sync::Arc<dyn broscribe_platform::SystemAudioCapture> {
        std::sync::Arc::new(imp::LinuxSystemAudioCapture::default())
    }
    pub fn process_priority() -> std::sync::Arc<dyn broscribe_platform::ProcessPriority> {
        std::sync::Arc::new(imp::LinuxProcessPriority)
    }
    pub fn audio_encoder() -> std::sync::Arc<dyn broscribe_platform::AudioEncoder> {
        std::sync::Arc::new(broscribe_platform::ffmpeg_encoder::FfmpegEncoder::locate())
    }
    pub fn device_info() -> Box<dyn broscribe_platform::DeviceInfo> {
        Box::new(imp::LinuxDeviceInfo)
    }
    pub fn mic_usage_monitor() -> Box<dyn MicUsageMonitor> {
        Box::new(imp::LinuxMicUsageMonitor::default())
    }
    pub fn window_inspector() -> Box<dyn WindowInspector> {
        Box::new(imp::LinuxWindowInspector)
    }
    pub fn window_titles_available() -> bool {
        imp::LinuxWindowInspector::titles_available()
    }
    pub fn app_ui_reader() -> Box<dyn AppUiReader> {
        Box::new(imp::LinuxAppUiReader)
    }
    /// Optional non-prompting visual/OCR tile fallback scoped to `data_dir`
    /// so Linux OCR loads `<data_dir>/models/ocrs-latin` when installed.
    pub fn visual_tile_reader_for(
        data_dir: &std::path::Path,
    ) -> std::sync::Arc<dyn broscribe_platform::VisualTileReader> {
        std::sync::Arc::new(imp::LinuxVisualTileReader::new(data_dir.join("models")))
    }
    pub fn audio_player() -> Box<dyn AudioPlayer> {
        Box::new(broscribe_platform::ffmpeg_player::FfplayPlayer::locate())
    }
    pub fn system_info() -> Box<dyn SystemInfo> {
        Box::new(imp::LinuxSystemInfo)
    }
    pub fn resource_usage() -> Box<dyn ResourceUsage> {
        Box::new(imp::LinuxResourceUsage)
    }
    pub fn browser() -> Box<dyn BrowserLauncher> {
        Box::new(imp::LinuxBrowserLauncher)
    }
    /// Follow-up drafts staged under `cache_dir` (the profile's cache folder).
    pub fn follow_up(cache_dir: &std::path::Path) -> Box<dyn FollowUpLauncher> {
        Box::new(imp::LinuxFollowUpLauncher::new(cache_dir.to_path_buf()))
    }
    /// Secret Service for the data folder `data_dir` (see [`Self::secret_service`]).
    pub fn secret_store(data_dir: &std::path::Path) -> Box<dyn SecretStore> {
        Box::new(imp::LinuxSecretStore::with_service(&Self::secret_service(
            imp::SECRET_SERVICE_BASE,
            data_dir,
        )))
    }
    pub fn status_item(clicks: StatusClickSender) -> Result<Box<dyn StatusItem>> {
        Ok(Box::new(imp::LinuxStatusItem::new(clicks)?))
    }
    pub fn recording_overlay() -> std::rc::Rc<dyn broscribe_platform::overlay::RecordingOverlay> {
        std::rc::Rc::new(imp::LinuxRecordingOverlay)
    }
    pub fn autostart(executable: std::path::PathBuf) -> Box<dyn broscribe_platform::Autostart> {
        Box::new(imp::LinuxAutostart::new(executable))
    }
    pub fn notifier(_profile: Option<&std::path::Path>) -> Box<dyn broscribe_platform::Notifier> {
        Box::new(imp::LinuxNotifier)
    }

    /// The XDG Settings portal's contrast setting (ACC-32).
    pub fn display_accessibility() -> std::sync::Arc<dyn broscribe_platform::DisplayAccessibility> {
        std::sync::Arc::new(imp::LinuxDisplayAccessibility)
    }
}

impl NativePlatform {
    pub fn global_hotkey_monitor() -> Box<dyn broscribe_platform::GlobalHotkeyMonitor> {
        #[cfg(target_os = "macos")]
        return Box::new(imp::MacGlobalHotkeyMonitor);
        #[cfg(target_os = "windows")]
        return Box::new(imp::WinGlobalHotkeyMonitor);
        #[cfg(target_os = "linux")]
        return Box::new(imp::LinuxGlobalHotkeyMonitor);
    }

    /// Dictation chimes on the default sound output.
    pub fn cue_player() -> std::sync::Arc<dyn broscribe_platform::CuePlayer> {
        std::sync::Arc::new(cue::CpalCuePlayer)
    }

    /// One worker per profile for the opt-in dictation preview. Creating
    /// the worker neither requests permission nor reads a document.
    pub fn dictation_context_reader() -> Option<ContextReader> {
        Self::context_reader(Purpose::Dictation)
    }

    /// The caller must independently verify a continuous window share and
    /// obtain consent. The shipping app does not install a meeting reader.
    pub fn presentation_context_reader() -> Option<ContextReader> {
        Self::context_reader(Purpose::Meeting)
    }

    fn context_reader(purpose: Purpose) -> Option<ContextReader> {
        #[cfg(target_os = "macos")]
        return ContextReader::new(imp::MacTextReader::new(purpose)).ok();
        #[cfg(not(target_os = "macos"))]
        {
            let _ = purpose;
            None
        }
    }

    pub fn dictation_output() -> Box<dyn broscribe_platform::DictationOutput> {
        #[cfg(target_os = "macos")]
        return Box::new(imp::MacDictationOutput);
        #[cfg(target_os = "windows")]
        return Box::new(imp::WinDictationOutput);
        #[cfg(target_os = "linux")]
        return Box::new(imp::LinuxDictationOutput::default());
    }

    pub fn system_audio_muter() -> Box<dyn broscribe_platform::SystemAudioMuter> {
        #[cfg(target_os = "macos")]
        return Box::new(imp::MacSystemAudioMuter);
        #[cfg(target_os = "windows")]
        return Box::new(imp::WinSystemAudioMuter);
        #[cfg(target_os = "linux")]
        return Box::new(imp::LinuxSystemAudioMuter);
    }

    /// AccessKit's AT-SPI adapter exposes only numeric Value interfaces.
    /// Use the accessible description for a timer's value in words there.
    pub const fn timer_value_uses_description() -> bool {
        cfg!(target_os = "linux")
    }

    /// Order of the safe (Cancel) and action buttons in confirmation dialogs
    /// (SYS-151): `CancelFirst` on macOS and Linux, `ActionFirst` on Windows,
    /// unless a test installed [`broscribe_platform::fakes::FakeDialogButtonOrder`].
    pub fn dialog_button_order() -> broscribe_platform::DialogButtonOrder {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(order) = broscribe_platform::fakes::dialog_button_order_override() {
            return order;
        }
        imp::dialog_button_order()
    }

    /// The desktop app's own single-instance channel for `data_dir`
    /// (SHL-14): a second launch hands its request to the running app
    /// through it, without the recording agent.
    pub fn instance_channel(
        data_dir: &std::path::Path,
    ) -> std::sync::Arc<dyn broscribe_platform::InstanceChannel> {
        std::sync::Arc::new(NativeInstanceChannel::new(data_dir))
    }

    /// Where the status icon lives (SHL-14): the menu bar on macOS, the
    /// notification area on Windows, the system tray on Linux when a
    /// StatusNotifierWatcher runs and nowhere otherwise; unless a test
    /// installed [`broscribe_platform::fakes::FakeStatusIconPlace`].
    pub fn status_icon_place() -> broscribe_platform::StatusIconPlace {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(place) = broscribe_platform::fakes::status_icon_place_override() {
            return place;
        }
        imp::status_icon_place()
    }

    /// The secret namespace of `data_dir`: `base` when it is the native
    /// default data folder (also when an override names that folder), so
    /// existing entries keep their names; `<base>.profile-<hash>` for any
    /// other, so profiles never share secrets. Only `BROSCRIBE_DATA_DIR` /
    /// `--data-dir` select a profile: moving the native default itself
    /// (`HOME`, `XDG_DATA_HOME`, `APPDATA`) keeps the base namespace.
    fn secret_service(base: &str, data_dir: &std::path::Path) -> String {
        broscribe_platform::secret_namespace(
            base,
            &imp::profile_identity(data_dir),
            &imp::profile_identity(&Self::paths().data_dir()),
        )
    }

    /// Contains helper children with their descendants (process groups on
    /// Unix, Job Objects on Windows).
    #[cfg(unix)]
    pub fn process_tree_control() -> std::sync::Arc<dyn broscribe_platform::ProcessTreeControl> {
        std::sync::Arc::new(process_tree::GroupTreeControl)
    }

    /// A working directory outside any installation that Windows may remove.
    pub fn update_runner_working_directory(
        _runner_dir: &std::path::Path,
    ) -> Result<std::path::PathBuf> {
        #[cfg(target_os = "windows")]
        return imp::system_directory();
        #[cfg(not(target_os = "windows"))]
        Ok(_runner_dir.to_path_buf())
    }

    /// Start the runner without holding the calling CLI's capture pipes.
    pub fn spawn_update_runner(command: &mut std::process::Command) -> Result<u32> {
        #[cfg(target_os = "windows")]
        return imp::spawn_update_runner(command);
        #[cfg(not(target_os = "windows"))]
        command.spawn().map(|child| child.id()).map_err(|error| {
            broscribe_platform::Error::io_at(command.get_program().as_ref(), error)
        })
    }

    /// The OS side of the signed, opt-in updater for this platform.
    pub fn updater() -> std::sync::Arc<dyn broscribe_platform::update::UpdatePlatform> {
        #[cfg(target_os = "macos")]
        {
            std::sync::Arc::new(imp::MacUpdatePlatform::new())
        }
        #[cfg(target_os = "linux")]
        {
            std::sync::Arc::new(imp::LinuxUpdatePlatform::new())
        }
        #[cfg(target_os = "windows")]
        {
            std::sync::Arc::new(imp::WindowsUpdatePlatform::new())
        }
    }

    /// The updater for the installation of `executable` instead of the
    /// running one: the external update runner, copied outside the
    /// installation it replaces, passes the original executable BroScribe's
    /// own `update install` handed it. Only the path is taken from the
    /// caller (absolute, resolved to a regular file); every native location,
    /// ownership, identity, architecture and signer check of
    /// [`Self::updater`] applies to that installation unchanged, and the
    /// install admission is still required.
    pub fn updater_for(
        executable: std::path::PathBuf,
    ) -> std::sync::Arc<dyn broscribe_platform::update::UpdatePlatform> {
        #[cfg(target_os = "macos")]
        {
            std::sync::Arc::new(imp::MacUpdatePlatform::for_executable(executable))
        }
        #[cfg(target_os = "linux")]
        {
            std::sync::Arc::new(imp::LinuxUpdatePlatform::for_executable(executable))
        }
        #[cfg(target_os = "windows")]
        {
            std::sync::Arc::new(imp::WindowsUpdatePlatform::for_executable(executable))
        }
    }

    /// The platform-selected HTTPS verifier or explicit anchor snapshot.
    /// An unavailable probe never disables verification or substitutes roots.
    pub fn trust_store() -> std::sync::Arc<dyn broscribe_platform::TrustStore> {
        std::sync::Arc::new(trust::NativeTrustStore)
    }

    /// Run once on GPUI's foreground executor. Linux AT-SPI notifications are
    /// marshalled here; macOS and Windows dispatch directly on their native loop.
    pub async fn dispatch_ui_events() {
        #[cfg(target_os = "linux")]
        imp::LinuxAppUiReader::dispatch_events().await;
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        std::future::pending::<()>().await;
    }
}

/// Shared primitives for the app handoff and daemon listeners.
#[cfg(windows)]
mod named_pipe {
    use std::io;

    use broscribe_platform_windows::PipeSecurity;
    use tokio::net::windows::named_pipe::{NamedPipeServer, PipeMode, ServerOptions};

    pub(super) fn create(
        name: &str,
        security: &mut PipeSecurity,
        first: bool,
    ) -> io::Result<NamedPipeServer> {
        let mut options = ServerOptions::new();
        options
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .access_inbound(true)
            .access_outbound(true)
            .pipe_mode(PipeMode::Byte);
        // SAFETY: `security` holds a valid SECURITY_ATTRIBUTES (current-user
        // DACL) that outlives this call.
        unsafe { options.create_with_security_attributes_raw(name, security.as_ptr()) }
    }

    /// ERROR_FILE_NOT_FOUND or ERROR_PATH_NOT_FOUND means nobody listens.
    pub(super) fn is_absent(error: &io::Error) -> bool {
        error.kind() == io::ErrorKind::NotFound || matches!(error.raw_os_error(), Some(2 | 3))
    }
}

/// Platform-specific Unix endpoint policy, shared by daemon and clients.
#[cfg(unix)]
pub(crate) fn unix_socket_location(
    data_dir: &std::path::Path,
) -> std::io::Result<broscribe_platform_unix::SocketLocation> {
    imp::socket_location(data_dir)
}

/// Same-user check of accepted daemon socket connections.
#[cfg(unix)]
pub(crate) fn peer_credentials() -> Box<dyn broscribe_platform_unix::PeerCredentials> {
    #[cfg(target_os = "macos")]
    {
        Box::new(imp::MacPeerCredentials)
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(imp::LinuxPeerCredentials)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn native_dictation_advertises_mac_shortcuts() {
        let capability = NativePlatform::global_hotkey_monitor().capabilities();
        assert!(capability.hold_supported && capability.cancel_supported);
        assert!(
            capability.requires_input_monitoring && capability.requires_accessibility_for_paste
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn native_dictation_advertises_windows_shortcuts() {
        let capabilities = NativePlatform::global_hotkey_monitor().capabilities();
        assert!(capabilities.hold_supported && capabilities.cancel_supported);
        assert!(capabilities.elevated_targets_copy_only);
        assert!(
            !capabilities.requires_input_monitoring
                && !capabilities.requires_accessibility_for_paste
        );
        let dir = tempfile::tempdir().unwrap();
        assert!(
            !NativePlatform::system_audio_muter()
                .recover_from_crash_marker(&dir.path().join("mute.json"))
                .unwrap()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_dictation_is_unsupported_in_headless_linux() {
        use broscribe_platform::{DeliveryOptions, Error, HotkeyBindings, MuteOutcome};

        const TEST: &str = "tests::native_dictation_is_unsupported_in_headless_linux";
        const FLAG: &str = "BROSCRIBE_TEST_DICTATION_HEADLESS";
        if std::env::var_os(FLAG).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST])
                .env(FLAG, "1")
                .env("PIPEWIRE_REMOTE", "broscribe-test-missing-pipewire")
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("XDG_SESSION_TYPE")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let monitor = NativePlatform::global_hotkey_monitor();
        let capabilities = monitor.capabilities();
        assert!(!capabilities.hold_supported && !capabilities.cancel_supported);
        assert!(matches!(
            monitor.start(HotkeyBindings::default(), std::sync::Arc::new(|_| {})),
            Err(Error::Unsupported(_))
        ));
        let output = NativePlatform::dictation_output();
        assert!(matches!(
            output.capture_target(),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            output.is_secure_input(),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            output.deliver("sample", &DeliveryOptions::default()),
            Err(Error::Unsupported(_))
        ));
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("mute.json");
        let muter = NativePlatform::system_audio_muter();
        assert_eq!(
            muter.mute_for_dictation(&marker).unwrap(),
            MuteOutcome::Unsupported
        );
        assert!(!muter.recover_from_crash_marker(&marker).unwrap());
    }

    #[test]
    fn handed_off_updaters_share_the_platform_capability_and_refuse_bad_paths() {
        let running = NativePlatform::updater();
        let relative = NativePlatform::updater_for(std::path::PathBuf::from("broscribe"));
        assert_eq!(relative.replacement(), running.replacement());
        assert_eq!(relative.installation().unwrap_err().code(), "invalid_input");
        let missing = std::env::current_exe()
            .unwrap()
            .with_file_name("broscribe-missing-handoff");
        assert_eq!(
            NativePlatform::updater_for(missing)
                .installation()
                .unwrap_err()
                .code(),
            "not_found"
        );
    }

    #[test]
    fn only_the_native_default_data_folder_keeps_the_base_secret_namespace() {
        const BASE: &str = "org.broscribe.BroScribe.test";
        let native = NativePlatform::paths().data_dir();
        assert_eq!(NativePlatform::secret_service(BASE, &native), BASE);
        assert_eq!(
            NativePlatform::secret_service(BASE, &native.join(".")),
            BASE
        );
        let tmp = tempfile::tempdir().unwrap();
        let profile = NativePlatform::secret_service(BASE, tmp.path());
        assert!(profile.starts_with("org.broscribe.BroScribe.test.profile-"));
        assert_eq!(
            profile,
            NativePlatform::secret_service(BASE, &tmp.path().join("x").join(".."))
        );
        assert_ne!(
            profile,
            NativePlatform::secret_service(BASE, &tmp.path().join("other"))
        );
    }

    #[test]
    fn status_icon_place_follows_platform_and_respects_fake_override() {
        use broscribe_platform::StatusIconPlace;
        use broscribe_platform::fakes::FakeStatusIconPlace;

        let native = NativePlatform::status_icon_place();
        #[cfg(target_os = "macos")]
        assert_eq!(native, StatusIconPlace::MenuBar);
        #[cfg(target_os = "windows")]
        assert_eq!(native, StatusIconPlace::NotificationArea);
        #[cfg(target_os = "linux")]
        assert!(matches!(
            native,
            StatusIconPlace::SystemTray | StatusIconPlace::NoTrayHost
        ));
        {
            let place = match native {
                StatusIconPlace::NoTrayHost => StatusIconPlace::MenuBar,
                _ => StatusIconPlace::NoTrayHost,
            };
            let _fake = FakeStatusIconPlace::new(place);
            assert_eq!(NativePlatform::status_icon_place(), place);
        }
        assert_eq!(NativePlatform::status_icon_place(), native);
    }

    #[test]
    fn dialog_button_order_follows_platform_and_respects_fake_override() {
        use broscribe_platform::DialogButtonOrder;
        use broscribe_platform::fakes::FakeDialogButtonOrder;

        let native = NativePlatform::dialog_button_order();
        #[cfg(target_os = "windows")]
        assert_eq!(native, DialogButtonOrder::ActionFirst);
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        assert_eq!(native, DialogButtonOrder::CancelFirst);

        {
            let _fake = FakeDialogButtonOrder::new(DialogButtonOrder::ActionFirst);
            assert_eq!(
                NativePlatform::dialog_button_order(),
                DialogButtonOrder::ActionFirst
            );
        }
        {
            let _fake = FakeDialogButtonOrder::new(DialogButtonOrder::CancelFirst);
            assert_eq!(
                NativePlatform::dialog_button_order(),
                DialogButtonOrder::CancelFirst
            );
        }
        assert_eq!(NativePlatform::dialog_button_order(), native);
    }
}
