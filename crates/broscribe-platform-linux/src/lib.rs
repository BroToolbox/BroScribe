//! Linux implementations of the platform contracts. GPUI owns the UI loop.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

mod default_nodes;
mod dictation_policy;

#[cfg(target_os = "linux")]
mod about;
#[cfg(target_os = "linux")]
mod accessibility;
#[cfg(target_os = "linux")]
mod audio_ring;
#[cfg(target_os = "linux")]
mod capture;
#[cfg(target_os = "linux")]
mod desktop;
#[cfg(target_os = "linux")]
mod dictation;
#[cfg(target_os = "linux")]
mod display;
#[cfg(target_os = "linux")]
mod ipc;
#[cfg(target_os = "linux")]
mod machine;
#[cfg(target_os = "linux")]
mod process_tree;
#[cfg(target_os = "linux")]
mod services;
#[cfg(target_os = "linux")]
mod status;
#[cfg(target_os = "linux")]
pub mod uninstall;
#[cfg(target_os = "linux")]
mod update;
#[cfg(target_os = "linux")]
mod visual;
#[cfg(target_os = "linux")]
mod watcher;

#[cfg(target_os = "linux")]
pub use {
    about::LinuxAboutReader,
    accessibility::LinuxAppUiReader,
    capture::{LinuxDeviceInfo, LinuxMicCapture, LinuxMicUsageMonitor, LinuxSystemAudioCapture},
    desktop::LinuxWindowInspector,
    dictation::{LinuxDictationOutput, LinuxGlobalHotkeyMonitor, LinuxSystemAudioMuter},
    display::LinuxDisplayAccessibility,
    ipc::{LinuxPeerCredentials, profile_identity, socket_location},
    machine::{
        LinuxPaths, LinuxProcessPriority, LinuxProcessProbe, LinuxResourceUsage, LinuxSystemInfo,
    },
    services::{
        LinuxAutostart, LinuxBrowserLauncher, LinuxFollowUpLauncher, LinuxNotifier,
        LinuxSecretStore, LinuxSystemSettings, SECRET_SERVICE_BASE,
    },
    status::LinuxStatusItem,
    update::LinuxUpdatePlatform,
    visual::LinuxVisualTileReader,
    watcher::LinuxLibraryWatcher,
};

/// Linux keeps a decorated floating window and accounts for the main window
/// when choosing its initial frame.
#[cfg(target_os = "linux")]
pub struct LinuxRecordingOverlay;

#[cfg(target_os = "linux")]
impl broscribe_platform::overlay::RecordingOverlay for LinuxRecordingOverlay {
    fn capability(&self) -> broscribe_platform::overlay::OverlayCapability {
        broscribe_platform::overlay::OverlayCapability::Standard
    }

    fn default_frame(
        &self,
        visible: broscribe_platform::overlay::OverlayRect,
        default: broscribe_platform::overlay::OverlayRect,
        main: Option<broscribe_platform::overlay::OverlayRect>,
        min_width: f64,
    ) -> broscribe_platform::overlay::OverlayRect {
        broscribe_platform::overlay::beside_main_window(visible, default, main, min_width)
    }

    fn present_standard(
        &self,
        window: &dyn broscribe_platform::overlay::HasWindowHandle,
    ) -> broscribe_platform::Result<()> {
        use broscribe_platform::overlay::RawWindowHandle;
        use x11rb::protocol::xproto::{ConfigureWindowAux, ConnectionExt as _, StackMode};
        let xid = match window.window_handle().map(|handle| handle.as_raw()) {
            Ok(RawWindowHandle::Xlib(handle)) => handle.window as u32,
            Ok(RawWindowHandle::Xcb(handle)) => handle.window.get(),
            // Wayland has no client-side raise that leaves activation alone.
            _ => return Ok(()),
        };
        let (connection, _) = x11rb::connect(None).map_err(|error| {
            platform_error("connecting to X11 to present recording controls", error)
        })?;
        connection
            .configure_window(xid, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))
            .map_err(|error| platform_error("raising recording controls", error))?
            .check()
            .map_err(|error| platform_error("raising recording controls", error))
    }
}

/// Confirmation dialogs place Cancel before the action on Linux (SYS-151).
#[cfg(target_os = "linux")]
pub fn dialog_button_order() -> broscribe_platform::DialogButtonOrder {
    broscribe_platform::DialogButtonOrder::CancelFirst
}

/// Where the status icon lives (SHL-14): the system tray when a
/// StatusNotifierWatcher runs on the session bus, nowhere otherwise.
#[cfg(target_os = "linux")]
pub fn status_icon_place() -> broscribe_platform::StatusIconPlace {
    if status::status_notifier_watcher_present() {
        broscribe_platform::StatusIconPlace::SystemTray
    } else {
        broscribe_platform::StatusIconPlace::NoTrayHost
    }
}

/// Freedesktop icon name of notifications. Adwaita 48 has only the
/// `-symbolic` microphone, not `audio-input-microphone`. (The tray item
/// sends BroScribe's own waveform pixmaps instead of a themed name.)
#[cfg(target_os = "linux")]
pub(crate) const ICON_NAME: &str = "audio-input-microphone-symbolic";

#[cfg(target_os = "linux")]
pub fn decoder_chain() -> broscribe_platform::DecoderChain {
    broscribe_platform::DecoderChain::new(vec![
        Box::new(broscribe_platform::symphonia_decoder::SymphoniaDecoder::new()),
        Box::new(broscribe_platform::ffmpeg_decoder::FfmpegDecoder::locate()),
    ])
}

#[cfg(target_os = "linux")]
fn platform_error(context: &str, error: impl std::fmt::Display) -> broscribe_platform::Error {
    broscribe_platform::Error::io(context, std::io::Error::other(error.to_string()))
}

#[cfg(all(test, target_os = "linux"))]
mod contract_tests {
    use crate::{
        LinuxBrowserLauncher, LinuxLibraryWatcher, LinuxPaths, LinuxProcessProbe,
        LinuxResourceUsage, LinuxSystemInfo, decoder_chain,
    };
    use broscribe_platform::{
        AppPaths, BrowserLauncher, LibraryWatcher, PcmSink, ProcessProbe, ResourceUsage, Result,
        SystemInfo,
    };
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn process_probe_recognizes_this_process_and_refuses_pid_zero() {
        let probe = LinuxProcessProbe;
        assert_eq!(probe.current_pid(), std::process::id());
        assert!(probe.is_alive(probe.current_pid()));
        assert!(!probe.is_alive(0));
    }

    #[test]
    fn browser_rejects_non_web_urls_before_starting_a_helper() {
        let browser = LinuxBrowserLauncher;
        for url in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://",
            "https://example.invalid/\n",
        ] {
            assert_eq!(browser.open(url).unwrap_err().code(), "invalid_input");
        }
    }

    #[test]
    fn machine_traits_report_user_paths_and_existing_volume_capacity() {
        let paths = LinuxPaths::new();
        assert!(paths.data_dir().is_absolute());
        assert!(paths.cache_dir().is_absolute());
        assert!(paths.default_library_dir().is_absolute());
        let temporary = tempfile::tempdir().unwrap();
        let system = LinuxSystemInfo;
        assert!(system.cpu_cores() > 0);
        let free = system
            .free_disk_bytes(&temporary.path().join("not-created/child"))
            .unwrap();
        assert!(free > 0);
        let usage = LinuxResourceUsage.self_usage().unwrap();
        assert!(usage.peak_rss_bytes > 0);
        assert!(usage.user_cpu_s >= 0.0 && usage.system_cpu_s >= 0.0);
    }

    #[test]
    fn watcher_reports_a_synthetic_library_database_write() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        std::fs::create_dir(root.join(".index")).unwrap();
        let (sender, receiver) = mpsc::channel();
        let watch = LinuxLibraryWatcher
            .watch(
                root,
                Box::new(move |paths| {
                    sender.send(paths).unwrap();
                }),
            )
            .unwrap();
        let database = root.join(".index/broscribe.sqlite");
        std::fs::write(&database, b"synthetic change event, not a database").unwrap();
        let changes = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(changes.contains(&database));
        watch.stop();
    }

    #[derive(Default)]
    struct Pcm {
        rate: u32,
        samples: Vec<f32>,
    }

    impl PcmSink for Pcm {
        fn format(&mut self, sample_rate: u32) -> Result<()> {
            self.rate = sample_rate;
            Ok(())
        }

        fn samples(&mut self, samples: &[f32]) -> Result<()> {
            self.samples.extend_from_slice(samples);
            Ok(())
        }
    }

    #[test]
    fn decoder_chain_decodes_synthetic_pcm_without_external_binaries() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("synthetic.wav");
        let samples = [0i16, 16384, -16384, 0];
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&44u32.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&16000u32.to_le_bytes());
        wav.extend_from_slice(&32000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&8u32.to_le_bytes());
        for sample in samples {
            wav.extend_from_slice(&sample.to_le_bytes());
        }
        std::fs::write(&path, wav).unwrap();
        let mut pcm = Pcm::default();
        let info = decoder_chain().decode(&path, &mut pcm).unwrap();
        assert_eq!(info.sample_rate, 16000);
        assert_eq!(pcm.rate, 16000);
        assert_eq!(pcm.samples, vec![0.0, 0.5, -0.5, 0.0]);
    }

    #[test]
    fn wayland_session_type_disables_titles_without_wayland_display() {
        if std::env::var_os("BROSCRIBE_TEST_WAYLAND").is_some() {
            use crate::LinuxWindowInspector;
            use broscribe_platform::WindowInspector;
            assert!(!LinuxWindowInspector::titles_available());
            assert!(matches!(
                LinuxWindowInspector.windows(),
                Err(broscribe_platform::Error::Unsupported(_))
            ));
            return;
        }
        assert!(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "contract_tests::wayland_session_type_disables_titles_without_wayland_display"
                ])
                .env("BROSCRIBE_TEST_WAYLAND", "1")
                .env("XDG_SESSION_TYPE", "wayland")
                .env("DISPLAY", ":synthetic")
                .env_remove("WAYLAND_DISPLAY")
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn missing_x11_display_is_unsupported_but_a_failing_display_is_an_error() {
        if let Some(case) = std::env::var_os("BROSCRIBE_TEST_NO_DISPLAY") {
            use crate::LinuxWindowInspector;
            use broscribe_platform::WindowInspector;
            let result = LinuxWindowInspector.windows();
            if case == "absent" {
                assert!(!LinuxWindowInspector::titles_available());
                assert!(
                    matches!(result, Err(broscribe_platform::Error::Unsupported(_))),
                    "{result:?}"
                );
            } else {
                // A configured display without a server is an operational error.
                assert!(LinuxWindowInspector::titles_available());
                assert!(
                    matches!(&result, Err(e) if !matches!(e, broscribe_platform::Error::Unsupported(_))),
                    "{result:?}"
                );
            }
            return;
        }
        for (case, display) in [
            ("absent", None),
            ("empty", Some("")),
            ("failing", Some(":4242")),
        ] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "contract_tests::missing_x11_display_is_unsupported_but_a_failing_display_is_an_error",
                ])
                .env(
                    "BROSCRIBE_TEST_NO_DISPLAY",
                    if case == "failing" {
                        "failing"
                    } else {
                        "absent"
                    },
                )
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("XDG_SESSION_TYPE")
                .env_remove("DISPLAY");
            if let Some(display) = display {
                child.env("DISPLAY", display);
            }
            assert!(child.status().unwrap().success(), "{case}");
        }
    }

    #[test]
    fn uninstall_retry_environment_pins_config_and_only_an_absolute_runtime() {
        use std::path::Path;

        if let Some(scenario) = std::env::var_os("BROSCRIBE_TEST_RETRY_ENV") {
            let paths = LinuxPaths::new();
            let env: std::collections::BTreeMap<_, _> =
                paths.uninstall_retry_env().into_iter().collect();
            let home = std::env::var_os("HOME").unwrap();
            let home = Path::new(&home);
            let configured = scenario == "absolute";
            let config = home.join(if configured {
                "config with spaces"
            } else {
                ".config"
            });
            assert_eq!(env.get("XDG_CONFIG_HOME").copied(), Some(config.as_path()));
            let runtime = home.join("runtime");
            assert_eq!(
                env.get("XDG_RUNTIME_DIR").copied(),
                configured.then_some(runtime.as_path())
            );
            return;
        }

        let temporary = tempfile::tempdir().unwrap();
        for scenario in ["absolute", "relative", "unset"] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "contract_tests::uninstall_retry_environment_pins_config_and_only_an_absolute_runtime",
                ])
                .env_clear()
                .env("HOME", temporary.path())
                .env("BROSCRIBE_TEST_RETRY_ENV", scenario);
            match scenario {
                "absolute" => {
                    child.env(
                        "XDG_CONFIG_HOME",
                        temporary.path().join("config with spaces"),
                    );
                    child.env("XDG_RUNTIME_DIR", temporary.path().join("runtime"));
                }
                "relative" => {
                    child.env("XDG_CONFIG_HOME", "relative");
                    child.env("XDG_RUNTIME_DIR", "relative");
                }
                _ => {}
            }
            assert!(child.status().unwrap().success(), "{scenario}");
        }
    }

    #[test]
    fn stopping_without_an_installed_systemd_unit_is_a_noop() {
        if std::env::var_os("BROSCRIBE_TEST_STOP").is_some() {
            use crate::LinuxAutostart;
            use broscribe_platform::{Autostart, LoginJob};
            let missing = std::path::PathBuf::from("/synthetic/broscribed");
            let autostart = LinuxAutostart::new(missing);
            assert_eq!(
                autostart.login_job(std::path::Path::new("/synthetic/profile")),
                LoginJob::Absent
            );
            autostart.stop().unwrap();
            return;
        }
        let temporary = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "contract_tests::stopping_without_an_installed_systemd_unit_is_a_noop"
                ])
                .env("BROSCRIBE_TEST_STOP", "1")
                .env("XDG_CONFIG_HOME", temporary.path())
                .env("PATH", temporary.path())
                .status()
                .unwrap()
                .success()
        );
    }
}
