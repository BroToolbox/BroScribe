//! Opens web links (http and https only) and known System Settings panes.

use std::path::PathBuf;

use broscribe_platform::system::check_web_url;
use broscribe_platform::{
    AppUiReader as _, BrowserLauncher, Error, HostPlatform, Result, SettingsPane,
    SystemSettingsOpener,
};
use objc2_app_kit::NSWorkspace;
use objc2_foundation::{NSBundle, NSString, NSURL};

pub struct MacBrowserLauncher;

impl BrowserLauncher for MacBrowserLauncher {
    fn open(&self, url: &str) -> Result<()> {
        check_web_url(url)?;
        let ns_url = NSURL::URLWithString(&NSString::from_str(url))
            .ok_or_else(|| Error::InvalidInput(format!("malformed URL {url}")))?;
        // Re-check what Foundation parsed, not only the input text.
        let scheme = ns_url.scheme().map(|s| s.to_string()).unwrap_or_default();
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return Err(Error::InvalidInput(format!("refusing to open {url}")));
        }
        if NSWorkspace::sharedWorkspace().openURL(&ns_url) {
            Ok(())
        } else {
            Err(Error::Internal(format!("the system could not open {url}")))
        }
    }
}

pub struct MacSystemSettings;

// IOKit/hidsystem/IOHIDLib.h, macOS 10.15+. Apple DTS recommends this
// request for listing the app in Input Monitoring (forums/thread/828052).
const LISTEN_EVENT: std::ffi::c_uint = 1; // kIOHIDRequestTypeListenEvent

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOHIDRequestAccess(request_type: std::ffi::c_uint) -> bool;
}

// Never offer a different installation, the login helper or a bare cargo
// binary. The user may have moved or renamed this copy of BroScribe.
fn permission_app(bundle: &NSBundle) -> Option<PathBuf> {
    let path = bundle.bundleURL().to_file_path()?;
    (path.extension()?.eq_ignore_ascii_case("app")
        && bundle.bundleIdentifier()?.to_string() == "org.broscribe.BroScribe")
        .then_some(path)
}

fn settings_url(pane: SettingsPane) -> Option<&'static str> {
    Some(match pane {
        SettingsPane::Microphone => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
        }
        SettingsPane::SystemAudio => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
        }
        SettingsPane::Accessibility => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
        }
        SettingsPane::InputMonitoring => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent"
        }
        SettingsPane::Notifications => {
            "x-apple.systempreferences:com.apple.Notifications-Settings.extension"
        }
        SettingsPane::LoginItems => {
            "x-apple.systempreferences:com.apple.LoginItems-Settings.extension"
        }
        SettingsPane::Taskbar => return None,
    })
}

impl SystemSettingsOpener for MacSystemSettings {
    fn host_platform(&self) -> HostPlatform {
        HostPlatform::MacOs
    }

    fn supports(&self, pane: SettingsPane) -> bool {
        settings_url(pane).is_some()
    }

    fn notifications_permission(&self) -> Option<&'static str> {
        crate::notifier::authorization_status()
    }

    fn permission_app(&self) -> Option<PathBuf> {
        permission_app(&NSBundle::mainBundle())
    }

    fn request_and_open(&self, pane: SettingsPane) -> Result<()> {
        // Request from the GUI process itself. macOS may suppress a repeat
        // prompt, so still open the list for a manual grant.
        if self.permission_app().is_some() {
            match pane {
                SettingsPane::InputMonitoring => {
                    // SAFETY: the documented listen-only IOHIDRequestType.
                    unsafe { IOHIDRequestAccess(LISTEN_EVENT) };
                }
                SettingsPane::Accessibility => {
                    crate::MacAppUiReader::default().request_trust();
                }
                _ => {}
            }
        }
        self.open(pane)
    }

    fn open(&self, pane: SettingsPane) -> Result<()> {
        let url = settings_url(pane)
            .ok_or_else(|| Error::Unsupported("system settings pane unavailable".into()))?;
        let url = NSURL::URLWithString(&NSString::from_str(url))
            .ok_or_else(|| Error::Internal("invalid System Settings destination".into()))?;
        if NSWorkspace::sharedWorkspace().openURL(&url) {
            Ok(())
        } else {
            Err(Error::Internal("couldn't open System Settings".into()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_app_uses_the_bundle_location_and_rejects_the_agent() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for (name, id, eligible) in [
            ("My Copy.app", "org.broscribe.BroScribe", true),
            ("Renamed.APP", "org.broscribe.BroScribe", true),
            ("BroScribe Agent.app", "org.broscribe.Agent", false),
            ("BroScribe.app", "org.example.other", false),
        ] {
            let path = root.join(name);
            std::fs::create_dir_all(path.join("Contents/MacOS")).unwrap();
            std::fs::write(
                path.join("Contents/Info.plist"),
                format!(
                    r#"<plist version="1.0"><dict>
                    <key>CFBundleIdentifier</key><string>{id}</string>
                    <key>CFBundlePackageType</key><string>APPL</string>
                    </dict></plist>"#
                ),
            )
            .unwrap();
            let bundle =
                NSBundle::bundleWithPath(&NSString::from_str(path.to_str().unwrap())).unwrap();
            // Foundation can return /var for a bundle under /private/var.
            assert_eq!(
                permission_app(&bundle).map(|p| p.canonicalize().unwrap()),
                eligible.then_some(path)
            );
        }
        assert_eq!(MacSystemSettings.permission_app(), None, "bare test binary");
    }

    #[test]
    fn refuses_non_web_urls_without_opening_anything() {
        for bad in [
            "file:///etc/hosts",
            "javascript:alert(1)",
            "x-apple.systempreferences:",
        ] {
            assert!(MacBrowserLauncher.open(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn settings_use_fixed_privacy_destinations() {
        assert_eq!(
            settings_url(SettingsPane::Microphone),
            Some("x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone")
        );
        assert_eq!(
            settings_url(SettingsPane::SystemAudio),
            Some("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture")
        );
        assert_eq!(
            settings_url(SettingsPane::Accessibility),
            Some("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
        );
        assert_eq!(
            settings_url(SettingsPane::Notifications),
            Some("x-apple.systempreferences:com.apple.Notifications-Settings.extension")
        );
        assert_eq!(
            settings_url(SettingsPane::LoginItems),
            Some("x-apple.systempreferences:com.apple.LoginItems-Settings.extension")
        );
        assert_eq!(
            settings_url(SettingsPane::InputMonitoring),
            Some("x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent")
        );
        assert!(!MacSystemSettings.supports(SettingsPane::Taskbar));
    }
}
