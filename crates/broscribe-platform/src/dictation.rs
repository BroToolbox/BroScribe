//! Native shortcuts, text delivery and output muting for dictation (design §3.2).

use std::any::Any;
use std::fmt;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use crate::{Error, Result};

#[doc(hidden)]
pub mod native;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HotkeyKind {
    Hold,
    Toggle,
    AiToggle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyAction {
    HoldDown,
    HoldUp,
    Toggle,
    AiToggle,
    Cancel,
    /// An established registration was lost. Finish privately, never deliver.
    Interrupted(Option<HotkeyKind>),
    /// Re-read the desktop's asynchronous registration result.
    RegistrationChanged,
}

/// Some desktops choose their own shortcuts after registration. An accepted
/// shortcut can lack a human-readable description.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DesktopShortcuts {
    #[default]
    Pending,
    Active(Vec<(HotkeyKind, Option<String>)>),
    Unavailable,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct HotkeyModifiers {
    pub ctrl: bool,
    pub option: bool,
    pub shift: bool,
    pub command: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HotkeyKey {
    Fn,
    RightCtrl,
    Space,
    Esc,
    Enter,
    Tab,
    Backspace,
    Left,
    Right,
    Up,
    Down,
    Character(char),
    Function(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HotkeyBinding {
    pub modifiers: HotkeyModifiers,
    pub key: HotkeyKey,
}

/// Parses case-insensitive key names and normalizes modifier aliases and order.
pub fn parse_hotkey(input: &str) -> Result<HotkeyBinding> {
    let invalid = || Error::InvalidInput("invalid dictation shortcut".into());
    let mut parts = input.split('+').map(str::trim);
    let key = parts.next_back().ok_or_else(invalid)?.to_ascii_lowercase();
    let mut modifiers = HotkeyModifiers::default();
    for part in parts {
        let flag = match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => &mut modifiers.ctrl,
            "option" | "alt" | "opt" => &mut modifiers.option,
            "shift" => &mut modifiers.shift,
            "command" | "cmd" | "super" | "win" | "meta" => &mut modifiers.command,
            _ => return Err(invalid()),
        };
        if std::mem::replace(flag, true) {
            return Err(invalid());
        }
    }
    let key = match key.as_str() {
        "fn" | "globe" => HotkeyKey::Fn,
        "rightctrl" | "rightcontrol" | "right-ctrl" | "right-control" | "right ctrl"
        | "right control" => HotkeyKey::RightCtrl,
        "space" => HotkeyKey::Space,
        "esc" | "escape" => HotkeyKey::Esc,
        "enter" | "return" => HotkeyKey::Enter,
        "tab" => HotkeyKey::Tab,
        "backspace" => HotkeyKey::Backspace,
        "left" | "arrowleft" => HotkeyKey::Left,
        "right" | "arrowright" => HotkeyKey::Right,
        "up" | "arrowup" => HotkeyKey::Up,
        "down" | "arrowdown" => HotkeyKey::Down,
        _ if key.len() == 1 => {
            let character = key.as_bytes()[0];
            if !character.is_ascii_alphanumeric() && !b"-=[]\\;',./`".contains(&character) {
                return Err(invalid());
            }
            HotkeyKey::Character(character.to_ascii_uppercase().into())
        }
        _ if key.starts_with('f') => {
            let number = key[1..]
                .parse::<u8>()
                .ok()
                .filter(|number| (1..=24).contains(number))
                .ok_or_else(invalid)?;
            HotkeyKey::Function(number)
        }
        _ => return Err(invalid()),
    };
    if matches!(key, HotkeyKey::Fn | HotkeyKey::RightCtrl)
        && modifiers != HotkeyModifiers::default()
    {
        return Err(invalid());
    }
    Ok(HotkeyBinding { modifiers, key })
}

impl FromStr for HotkeyBinding {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self> {
        parse_hotkey(input)
    }
}

impl fmt::Display for HotkeyBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let modifiers = self.modifiers;
        for (active, name) in [
            (modifiers.ctrl, "Ctrl+"),
            (modifiers.option, "Option+"),
            (modifiers.shift, "Shift+"),
            (modifiers.command, "Command+"),
        ] {
            if active {
                f.write_str(name)?;
            }
        }
        f.write_str(match self.key {
            HotkeyKey::Fn => "Fn",
            HotkeyKey::RightCtrl => "RightCtrl",
            HotkeyKey::Space => "Space",
            HotkeyKey::Esc => "Esc",
            HotkeyKey::Enter => "Enter",
            HotkeyKey::Tab => "Tab",
            HotkeyKey::Backspace => "Backspace",
            HotkeyKey::Left => "Left",
            HotkeyKey::Right => "Right",
            HotkeyKey::Up => "Up",
            HotkeyKey::Down => "Down",
            HotkeyKey::Character(character) => return write!(f, "{character}"),
            HotkeyKey::Function(number) => return write!(f, "F{number}"),
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HotkeyBindings {
    pub hold: Option<HotkeyBinding>,
    pub toggle: Option<HotkeyBinding>,
    pub ai: Option<HotkeyBinding>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PermissionState {
    Allowed,
    Denied,
    NotDetermined,
    #[default]
    Unsupported,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HotkeyPermissions {
    pub accessibility: PermissionState,
    pub input_monitoring: PermissionState,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HotkeyCapabilities {
    pub hold_supported: bool,
    pub cancel_supported: bool,
    /// Whether the platform's hold shortcut needs Input Monitoring.
    pub requires_input_monitoring: bool,
    pub requires_accessibility_for_paste: bool,
    /// Whether the OS prevents paste into higher-integrity applications.
    pub elevated_targets_copy_only: bool,
    pub notes: Option<String>,
}

pub type HotkeyCallback = Arc<dyn Fn(HotkeyAction) + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HotkeyRegistrationIssue {
    pub kind: HotkeyKind,
    pub already_in_use: bool,
    pub permission_missing: bool,
    pub message: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HotkeyRegistrationReport {
    pub failed: Vec<HotkeyRegistrationIssue>,
}

/// Owns native registrations. Keep and drop on the UI thread that started it.
pub trait HotkeySubscription {
    fn desktop_shortcuts(&self) -> Option<DesktopShortcuts> {
        None
    }

    fn set_bindings(&self, bindings: HotkeyBindings) -> Result<HotkeyRegistrationReport>;
    /// Enable global Escape handling for the duration of a dictation only.
    fn set_cancel_active(&self, active: bool) -> Result<()>;
}

pub trait GlobalHotkeyMonitor {
    /// Whether preferred keys need confirmation from the desktop.
    fn desktop_managed(&self) -> bool {
        false
    }

    fn capabilities(&self) -> HotkeyCapabilities;
    /// Read permission state without prompting.
    fn permissions(&self) -> HotkeyPermissions;
    /// Start on the platform UI loop. The callback should enqueue work and
    /// return promptly. A new subscription starts with Escape inactive.
    fn start(
        &self,
        bindings: HotkeyBindings,
        on_event: HotkeyCallback,
    ) -> Result<(Box<dyn HotkeySubscription>, HotkeyRegistrationReport)>;
}

/// A session-local reference to an editor, comparable only by its native
/// identity. It must not contain the editor's value, title or selection.
#[derive(Clone)]
pub struct FocusedControl(Arc<dyn ControlIdentity>);

trait ControlIdentity: Any + Send + Sync {
    fn same(&self, other: &dyn Any) -> bool;
}

impl<T: Any + Send + Sync + Eq> ControlIdentity for T {
    fn same(&self, other: &dyn Any) -> bool {
        other.downcast_ref::<T>() == Some(self)
    }
}

impl FocusedControl {
    pub fn new(identity: impl Any + Send + Sync + Eq) -> Self {
        Self(Arc::new(identity))
    }
}

impl PartialEq for FocusedControl {
    fn eq(&self, other: &Self) -> bool {
        self.0.as_ref().same(other.0.as_ref())
    }
}

impl Eq for FocusedControl {}

#[derive(Clone, PartialEq, Eq)]
pub struct TargetApp {
    pub pid: u32,
    pub bundle_id: Option<String>,
    pub window_id: Option<u64>,
    pub control: Option<FocusedControl>,
    pub app_name: String,
    pub secure_input: bool,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct DeliveryOptions {
    pub paste: bool,
    /// Try to restore the previous clipboard after sending the paste shortcut.
    pub keep_clipboard: bool,
    /// Append a space to pasted text when it has no trailing whitespace.
    pub trailing_space: bool,
    pub press_enter: bool,
    pub expected_target: Option<TargetApp>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyReason {
    CopyOnlyMode,
    TargetChanged,
    PermissionMissing,
    ElevatedTarget,
    PasteUnavailable,
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// Returned by `deliver` once the shortcut was sent. Insertion is unconfirmed.
    Pasted,
    Copied(CopyReason),
    SavedOnlySecureField,
}

impl DeliveryOptions {
    /// Check a fresh observation against the target pinned at shortcut time.
    /// Invoke again before Return. Sending paste cannot authorize a later key.
    pub fn check_focus(
        &self,
        current: Option<&TargetApp>,
        restriction: Option<CopyReason>,
    ) -> std::result::Result<(), DeliveryOutcome> {
        use DeliveryOutcome::{Copied, SavedOnlySecureField};
        let expected = self.expected_target.as_ref();
        if current.is_some_and(|t| t.secure_input) || expected.is_some_and(|t| t.secure_input) {
            return Err(SavedOnlySecureField);
        }
        if restriction == Some(CopyReason::Unsupported) {
            return Err(Copied(CopyReason::Unsupported));
        }
        if !self.paste {
            return Err(Copied(CopyReason::CopyOnlyMode));
        }
        let unavailable = Copied(CopyReason::PasteUnavailable);
        let expected = expected.ok_or(unavailable)?;
        let current = current.ok_or(unavailable)?;
        if expected.pid == 0 || current.pid == 0 || expected.window_id.unwrap_or(0) == 0 {
            return Err(unavailable);
        }
        if !native::target_matches(expected, current) {
            return Err(Copied(CopyReason::TargetChanged));
        }
        if let Some(reason) = restriction {
            return Err(Copied(reason));
        }
        match (&expected.control, &current.control) {
            (Some(a), Some(b)) if a == b => Ok(()),
            (Some(_), Some(_)) => Err(Copied(CopyReason::TargetChanged)),
            _ => Err(unavailable),
        }
    }
}

impl TargetApp {
    /// An automatic provider request requires the same evidence as paste,
    /// even when the user selected copy only. Never inspect the field value.
    pub fn can_verify_for_dictation(&self) -> bool {
        !self.secure_input
            && self.pid != 0
            && self.pid != std::process::id()
            && self.window_id.unwrap_or(0) != 0
            && self.control.is_some()
    }
}

pub trait DictationOutput: Send + Sync {
    /// One fresh observation per outbound handoff. Only a pinned, non-secure
    /// editor can authorize it. A missing observation never means "safe".
    fn verify_dictation_target(&self, pinned: &TargetApp) -> bool {
        pinned.can_verify_for_dictation()
            && self.is_secure_input().is_ok_and(|secure| !secure)
            && DeliveryOptions {
                paste: true,
                expected_target: Some(pinned.clone()),
                ..Default::default()
            }
            .check_focus(self.capture_target().ok().as_ref(), None)
            .is_ok()
    }

    fn capture_target(&self) -> Result<TargetApp>;
    /// The shortcut time lets a platform discard a superseded grab.
    fn capture_target_at(&self, _triggered: std::time::Instant) -> Result<TargetApp> {
        self.capture_target()
    }
    fn is_secure_input(&self) -> Result<bool>;
    /// Delivers the text or reports why paste was skipped. For a secure input
    /// field the caller keeps its saved text and the platform leaves input and
    /// clipboard alone. Starting a new delivery supersedes any pending delayed
    /// `Return` from an earlier delivery (dropped rather than flushed onto the
    /// newer text). Clipboard restoration can complete after this returns.
    fn deliver(&self, text: &str, opts: &DeliveryOptions) -> Result<DeliveryOutcome>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MuteOutcome {
    Muted,
    AlreadyMuted,
    Unsupported,
}

pub trait SystemAudioMuter: Send + Sync {
    fn mute_for_dictation(&self, crash_marker: &Path) -> Result<MuteOutcome>;
    fn restore(&self, crash_marker: &Path) -> Result<()>;
    /// Returns whether a pending marker was handled.
    fn recover_from_crash_marker(&self, crash_marker: &Path) -> Result<bool>;
}

/// Resolves once a cue has played; a player that gives up on the cue drops
/// the sender, which resolves it as cancelled. Callers bound the wait.
pub type CueDone = futures::channel::oneshot::Receiver<()>;

/// The player's half of a [`CueDone`] signal.
pub struct CueFinished(futures::channel::oneshot::Sender<()>);

impl CueFinished {
    /// The cue has played. Dropping without calling this means it gave up.
    pub fn finished(self) {
        let _ = self.0.send(());
    }
}

/// A fresh cue completion signal.
pub fn cue_signal() -> (CueFinished, CueDone) {
    let (done, finished) = futures::channel::oneshot::channel();
    (CueFinished(done), finished)
}

/// Plays short sound cues, such as the dictation chimes, on the default output.
pub trait CuePlayer: Send + Sync {
    /// Starts mono `samples` at `sample_rate` without blocking; the signal
    /// resolves when the sound has left the output.
    fn play(&self, samples: Arc<[f32]>, sample_rate: u32) -> Result<CueDone>;
}

pub struct UnsupportedGlobalHotkeyMonitor;

impl GlobalHotkeyMonitor for UnsupportedGlobalHotkeyMonitor {
    fn capabilities(&self) -> HotkeyCapabilities {
        HotkeyCapabilities::default()
    }

    fn permissions(&self) -> HotkeyPermissions {
        HotkeyPermissions::default()
    }

    fn start(
        &self,
        _: HotkeyBindings,
        _: HotkeyCallback,
    ) -> Result<(Box<dyn HotkeySubscription>, HotkeyRegistrationReport)> {
        Err(Error::Unsupported(
            "global dictation shortcuts are unavailable".into(),
        ))
    }
}

pub struct UnsupportedDictationOutput;

impl DictationOutput for UnsupportedDictationOutput {
    fn capture_target(&self) -> Result<TargetApp> {
        Err(Error::Unsupported("dictation output is unavailable".into()))
    }

    fn is_secure_input(&self) -> Result<bool> {
        Err(Error::Unsupported(
            "secure input detection is unavailable".into(),
        ))
    }

    fn deliver(&self, _: &str, _: &DeliveryOptions) -> Result<DeliveryOutcome> {
        Err(Error::Unsupported("dictation output is unavailable".into()))
    }
}

pub struct UnsupportedSystemAudioMuter;

impl SystemAudioMuter for UnsupportedSystemAudioMuter {
    fn mute_for_dictation(&self, _: &Path) -> Result<MuteOutcome> {
        Ok(MuteOutcome::Unsupported)
    }

    fn restore(&self, _: &Path) -> Result<()> {
        Ok(())
    }

    fn recover_from_crash_marker(&self, _: &Path) -> Result<bool> {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_normalize_and_round_trip() {
        for (input, expected) in [
            ("Fn", "Fn"),
            ("RightCtrl", "RightCtrl"),
            ("right-ctrl", "RightCtrl"),
            ("Right Control", "RightCtrl"),
            ("Opt+Space", "Option+Space"),
            ("Option+Space", "Option+Space"),
            ("Shift+Option+Space", "Option+Shift+Space"),
            (" Ctrl + Shift + Space ", "Ctrl+Shift+Space"),
            ("Ctrl+Alt+Space", "Ctrl+Option+Space"),
            ("escape", "Esc"),
            ("cmd+k", "Command+K"),
            ("F12", "F12"),
            ("Ctrl+\\", "Ctrl+\\"),
        ] {
            let binding = parse_hotkey(input).unwrap();
            assert_eq!(binding.to_string(), expected);
            assert_eq!(parse_hotkey(expected).unwrap(), binding);
        }
    }

    #[test]
    fn rejects_invalid_or_ambiguous_shortcuts() {
        for input in [
            "",
            "Alt+",
            "Alt+Option+Space",
            "Ctrl+Fn",
            "Ctrl+Alt",
            "F25",
            "+a",
        ] {
            assert!(parse_hotkey(input).is_err(), "{input}");
        }
    }
}
