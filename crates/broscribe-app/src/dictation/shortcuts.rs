//! The three dictation shortcuts: platform defaults, effective bindings, how
//! a shortcut reads in the app and how a recorded keystroke becomes a chord.

use broscribe_core::dictation_config::DictationConfig;
use broscribe_platform::{
    HostPlatform, HotkeyBinding, HotkeyBindings, HotkeyKey, HotkeyModifiers, parse_hotkey,
};

/// One configurable dictation shortcut (Esc cancels and is fixed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shortcut {
    Hold,
    Toggle,
    Ai,
}

impl Shortcut {
    pub const ALL: [Self; 3] = [Self::Hold, Self::Toggle, Self::Ai];

    pub fn enabled(self, config: &DictationConfig) -> bool {
        match self {
            Self::Hold => config.hold_enabled,
            Self::Toggle => config.toggle_enabled,
            Self::Ai => config.ai_enabled,
        }
    }

    pub fn set_enabled(self, config: &mut DictationConfig, on: bool) {
        match self {
            Self::Hold => config.hold_enabled = on,
            Self::Toggle => config.toggle_enabled = on,
            Self::Ai => config.ai_enabled = on,
        }
    }

    pub fn custom_key(self, config: &DictationConfig) -> Option<&str> {
        match self {
            Self::Hold => config.hold_key.as_deref(),
            Self::Toggle => config.toggle_key.as_deref(),
            Self::Ai => config.ai_key.as_deref(),
        }
    }

    /// `None` returns to the platform default.
    pub fn set_key(self, config: &mut DictationConfig, key: Option<String>) {
        match self {
            Self::Hold => config.hold_key = key,
            Self::Toggle => config.toggle_key = key,
            Self::Ai => config.ai_key = key,
        }
    }

    pub fn default_key(self, host: HostPlatform) -> &'static str {
        match (host, self) {
            (HostPlatform::MacOs, Self::Hold) => "Fn",
            (HostPlatform::MacOs, Self::Toggle) => "Option+Space",
            (HostPlatform::MacOs, Self::Ai) => "Option+Shift+Space",
            (_, Self::Hold) => "RightCtrl",
            (_, Self::Toggle) => "Ctrl+Shift+Space",
            (_, Self::Ai) => "Ctrl+Alt+Space",
        }
    }

    /// The configured binding, enabled or not; an unreadable custom key, or
    /// a hold key this platform cannot watch, falls back to the default.
    pub fn binding(self, config: &DictationConfig, host: HostPlatform) -> HotkeyBinding {
        self.custom_key(config)
            .and_then(|key| parse_hotkey(key).ok())
            .filter(|binding| self != Self::Hold || hold_key_allowed(binding, host))
            .unwrap_or_else(|| parse_hotkey(self.default_key(host)).expect("valid default"))
    }

    pub fn is_custom(self, config: &DictationConfig) -> bool {
        self.custom_key(config).is_some()
    }

    /// Whether the key recorder can change this shortcut. Hold-to-talk uses
    /// the one key each platform can watch on its own (Fn on macOS,
    /// RightCtrl elsewhere; the desktop portal picks it on Wayland).
    pub fn recordable(self) -> bool {
        self != Self::Hold
    }
}

/// Whether the platform's hold monitor can watch `binding`: a bare Fn on
/// macOS, a bare RightCtrl on Windows and X11.
pub fn hold_key_allowed(binding: &HotkeyBinding, host: HostPlatform) -> bool {
    let key = if host == HostPlatform::MacOs {
        HotkeyKey::Fn
    } else {
        HotkeyKey::RightCtrl
    };
    binding.key == key && binding.modifiers == HotkeyModifiers::default()
}

/// The bindings to register: only enabled shortcuts.
pub fn bindings(config: &DictationConfig, host: HostPlatform) -> HotkeyBindings {
    let on = |shortcut: Shortcut| {
        shortcut
            .enabled(config)
            .then(|| shortcut.binding(config, host))
    };
    HotkeyBindings {
        hold: on(Shortcut::Hold),
        toggle: on(Shortcut::Toggle),
        ai: on(Shortcut::Ai),
    }
}

pub fn any_enabled(config: &DictationConfig) -> bool {
    Shortcut::ALL
        .iter()
        .any(|shortcut| shortcut.enabled(config))
}

/// Keycap text: macOS modifier symbols (`⌥ ⇧ Space`), elsewhere the words
/// joined by `+` (`Ctrl+Shift+Space`).
pub fn display(binding: &HotkeyBinding, host: HostPlatform) -> String {
    let modifiers = binding.modifiers;
    let key = match binding.key {
        HotkeyKey::Fn => "Fn".to_owned(),
        HotkeyKey::RightCtrl => "RightCtrl".to_owned(),
        HotkeyKey::Space => "Space".to_owned(),
        HotkeyKey::Esc => "Esc".to_owned(),
        HotkeyKey::Enter => if host == HostPlatform::MacOs {
            "↩"
        } else {
            "Enter"
        }
        .to_owned(),
        HotkeyKey::Tab => "Tab".to_owned(),
        HotkeyKey::Backspace => if host == HostPlatform::MacOs {
            "⌫"
        } else {
            "Backspace"
        }
        .to_owned(),
        HotkeyKey::Left => "←".to_owned(),
        HotkeyKey::Right => "→".to_owned(),
        HotkeyKey::Up => "↑".to_owned(),
        HotkeyKey::Down => "↓".to_owned(),
        HotkeyKey::Character(character) => character.to_string(),
        HotkeyKey::Function(number) => format!("F{number}"),
    };
    let parts: Vec<&str> = if host == HostPlatform::MacOs {
        [
            (modifiers.ctrl, "⌃"),
            (modifiers.option, "⌥"),
            (modifiers.shift, "⇧"),
            (modifiers.command, "⌘"),
        ]
        .into_iter()
        .filter_map(|(on, symbol)| on.then_some(symbol))
        .chain([key.as_str()])
        .collect()
    } else {
        [
            (modifiers.ctrl, "Ctrl"),
            (modifiers.option, "Alt"),
            (modifiers.shift, "Shift"),
            (modifiers.command, "Win"),
        ]
        .into_iter()
        .filter_map(|(on, word)| on.then_some(word))
        .chain([key.as_str()])
        .collect()
    };
    parts.join(if host == HostPlatform::MacOs {
        " "
    } else {
        "+"
    })
}

/// Why a recorded keystroke cannot become a shortcut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordRefusal {
    /// Esc cancels dictation.
    Escape,
    /// A key without Ctrl, Option/Alt or Command would fire while typing.
    NeedsModifier,
    /// Not a key BroScribe can register.
    Unsupported,
    /// Another dictation shortcut already uses it.
    Conflict(Shortcut),
}

/// Turns a recorded keystroke (GPUI key name and modifiers) into the stored
/// chord, or says why it cannot be one. Modifier-only presses are ignored.
pub fn chord_from_keystroke(
    key: &str,
    modifiers: HotkeyModifiers,
) -> Option<Result<String, RecordRefusal>> {
    let key = key.to_ascii_lowercase();
    let name = match key.as_str() {
        "" | "shift" | "control" | "alt" | "platform" | "function" | "fn" | "cmd" | "ctrl" => {
            return None;
        }
        "escape" => return Some(Err(RecordRefusal::Escape)),
        "space" => "Space".to_owned(),
        "enter" => "Enter".to_owned(),
        "tab" => "Tab".to_owned(),
        "backspace" => "Backspace".to_owned(),
        "left" | "right" | "up" | "down" => key.clone(),
        other if other.chars().count() == 1 => other.to_ascii_uppercase(),
        other if other.starts_with('f') && other[1..].parse::<u8>().is_ok() => other.to_uppercase(),
        _ => return Some(Err(RecordRefusal::Unsupported)),
    };
    if !(modifiers.ctrl || modifiers.option || modifiers.command) {
        return Some(Err(RecordRefusal::NeedsModifier));
    }
    let mut chord = String::new();
    for (on, word) in [
        (modifiers.ctrl, "Ctrl+"),
        (modifiers.option, "Option+"),
        (modifiers.shift, "Shift+"),
        (modifiers.command, "Command+"),
    ] {
        if on {
            chord.push_str(word);
        }
    }
    chord.push_str(&name);
    Some(
        parse_hotkey(&chord)
            .map(|binding| binding.to_string())
            .map_err(|_| RecordRefusal::Unsupported),
    )
}

/// The config with `shortcut` set to `chord`, refused when it would clash
/// with another enabled shortcut on any platform.
pub fn with_chord(
    config: &DictationConfig,
    shortcut: Shortcut,
    chord: Option<String>,
    host: HostPlatform,
) -> Result<DictationConfig, RecordRefusal> {
    if shortcut == Shortcut::Hold
        && let Some(chord) = &chord
        && !parse_hotkey(chord).is_ok_and(|binding| hold_key_allowed(&binding, host))
    {
        return Err(RecordRefusal::Unsupported);
    }
    let mut next = config.clone();
    shortcut.set_key(&mut next, chord);
    let name = |s: Shortcut| match s {
        Shortcut::Hold => "hold",
        Shortcut::Toggle => "toggle",
        Shortcut::Ai => "ai",
    };
    if let Some((first, second, _)) = next
        .shortcut_conflicts()
        .into_iter()
        .find(|(a, b, _)| *a == name(shortcut) || *b == name(shortcut))
    {
        let other = if first == name(shortcut) {
            second
        } else {
            first
        };
        let other = Shortcut::ALL
            .into_iter()
            .find(|s| name(*s) == other)
            .unwrap_or(shortcut);
        return Err(RecordRefusal::Conflict(other));
    }
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mods(ctrl: bool, option: bool, shift: bool, command: bool) -> HotkeyModifiers {
        HotkeyModifiers {
            ctrl,
            option,
            shift,
            command,
        }
    }

    #[test]
    fn defaults_follow_the_host_and_disabled_shortcuts_are_not_registered() {
        let mut config = DictationConfig::default();
        let mac = bindings(&config, HostPlatform::MacOs);
        assert_eq!(mac.hold.unwrap().to_string(), "Fn");
        assert_eq!(mac.toggle.unwrap().to_string(), "Option+Space");
        assert!(mac.ai.is_none());
        let other = bindings(&config, HostPlatform::Windows);
        assert_eq!(other.hold.unwrap().to_string(), "RightCtrl");
        assert_eq!(other.toggle.unwrap().to_string(), "Ctrl+Shift+Space");
        config.hold_enabled = false;
        config.toggle_enabled = false;
        assert_eq!(
            bindings(&config, HostPlatform::Linux),
            HotkeyBindings::default()
        );
        assert!(!any_enabled(&config));
    }

    #[test]
    fn keycaps_use_symbols_on_macos_and_words_elsewhere() {
        let ai = parse_hotkey("Option+Shift+Space").unwrap();
        assert_eq!(display(&ai, HostPlatform::MacOs), "⌥ ⇧ Space");
        let win = parse_hotkey("Ctrl+Alt+Space").unwrap();
        assert_eq!(display(&win, HostPlatform::Windows), "Ctrl+Alt+Space");
    }

    #[test]
    fn recorder_refuses_escape_bare_keys_and_conflicts() {
        assert_eq!(
            chord_from_keystroke("shift", mods(false, false, true, false)),
            None
        );
        assert_eq!(
            chord_from_keystroke("escape", mods(true, false, false, false)),
            Some(Err(RecordRefusal::Escape))
        );
        assert_eq!(
            chord_from_keystroke("k", mods(false, false, true, false)),
            Some(Err(RecordRefusal::NeedsModifier))
        );
        assert_eq!(
            chord_from_keystroke("d", mods(true, false, true, false)),
            Some(Ok("Ctrl+Shift+D".into()))
        );
        let config = DictationConfig {
            ai_enabled: true,
            ..DictationConfig::default()
        };
        assert_eq!(
            with_chord(
                &config,
                Shortcut::Ai,
                Some("Ctrl+Shift+Space".into()),
                HostPlatform::Windows
            )
            .unwrap_err(),
            RecordRefusal::Conflict(Shortcut::Toggle)
        );
        let next = with_chord(
            &config,
            Shortcut::Toggle,
            Some("Ctrl+Shift+D".into()),
            HostPlatform::Windows,
        )
        .unwrap();
        assert_eq!(next.toggle_key.as_deref(), Some("Ctrl+Shift+D"));
        assert!(next.validate().is_ok());
    }

    #[test]
    fn hold_takes_only_the_key_each_platform_can_watch() {
        let config = DictationConfig::default();
        for (host, ordinary) in [
            (HostPlatform::MacOs, "Option+K"),
            (HostPlatform::Windows, "Ctrl+Alt+K"),
            (HostPlatform::Linux, "Ctrl+Alt+K"),
        ] {
            assert_eq!(
                with_chord(&config, Shortcut::Hold, Some(ordinary.into()), host).unwrap_err(),
                RecordRefusal::Unsupported,
                "{host:?}"
            );
            let own = Shortcut::Hold.default_key(host);
            assert!(with_chord(&config, Shortcut::Hold, Some(own.into()), host).is_ok());
            // A stored chord the monitor cannot watch is never registered.
            let mut stale = config.clone();
            stale.hold_key = Some(ordinary.into());
            assert_eq!(
                Shortcut::Hold.binding(&stale, host).to_string(),
                own,
                "{host:?}"
            );
        }
        assert!(!Shortcut::Hold.recordable());
        assert!(Shortcut::Toggle.recordable() && Shortcut::Ai.recordable());
    }
}
