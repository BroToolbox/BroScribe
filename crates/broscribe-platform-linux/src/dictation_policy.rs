use broscribe_platform::{HotkeyAction, HotkeyBinding, HotkeyKey, HotkeyKind, HotkeyModifiers};

pub const CONTROL_R: u32 = 0xffe4;
pub const CONTROL_L: u32 = 0xffe3;
pub const ESCAPE: u32 = 0xff1b;
pub const RETURN: u32 = 0xff0d;
pub const MAX_CLIPBOARD_BYTES: usize = 4 * 1024 * 1024;

pub fn keysym(key: HotkeyKey) -> Option<u32> {
    Some(match key {
        HotkeyKey::Fn => return None,
        HotkeyKey::RightCtrl => CONTROL_R,
        HotkeyKey::Space => 0x20,
        HotkeyKey::Esc => ESCAPE,
        HotkeyKey::Enter => RETURN,
        HotkeyKey::Tab => 0xff09,
        HotkeyKey::Backspace => 0xff08,
        HotkeyKey::Left => 0xff51,
        HotkeyKey::Up => 0xff52,
        HotkeyKey::Right => 0xff53,
        HotkeyKey::Down => 0xff54,
        HotkeyKey::Character(c) if c.is_ascii() => u32::from(c.to_ascii_lowercase()),
        HotkeyKey::Function(n @ 1..=24) => 0xffbd + u32::from(n),
        _ => return None,
    })
}

pub fn modifier_mask(modifiers: HotkeyModifiers, alt: u16, super_key: u16) -> Option<u16> {
    if (modifiers.option && alt == 0)
        || (modifiers.command && super_key == 0)
        || (modifiers.option && modifiers.command && alt & super_key != 0)
    {
        return None;
    }
    Some(
        u16::from(modifiers.shift)
            | (u16::from(modifiers.ctrl) << 2)
            | (if modifiers.option { alt } else { 0 })
            | (if modifiers.command { super_key } else { 0 }),
    )
}

pub fn lock_variations(mask: u16) -> Vec<u16> {
    let mut masks = vec![0];
    for index in 0..8 {
        let bit = 1 << index;
        if mask & bit != 0 {
            let additions: Vec<_> = masks.iter().map(|mask| mask | bit).collect();
            masks.extend(additions);
        }
    }
    masks
}

pub fn portal_trigger(kind: HotkeyKind, binding: HotkeyBinding) -> Option<String> {
    let mut trigger = String::new();
    for (enabled, name) in [
        (binding.modifiers.ctrl, "CTRL+"),
        (binding.modifiers.option, "ALT+"),
        (binding.modifiers.shift, "SHIFT+"),
        (binding.modifiers.command, "LOGO+"),
    ] {
        if enabled {
            trigger.push_str(name);
        }
    }
    let name = match binding.key {
        HotkeyKey::RightCtrl if kind == HotkeyKind::Hold && trigger.is_empty() => "Control_R",
        _ if kind == HotkeyKind::Hold => return None,
        HotkeyKey::Fn | HotkeyKey::RightCtrl | HotkeyKey::Esc => return None,
        HotkeyKey::Space => "space",
        HotkeyKey::Enter => "Return",
        HotkeyKey::Tab => "Tab",
        HotkeyKey::Backspace => "BackSpace",
        HotkeyKey::Left => "Left",
        HotkeyKey::Right => "Right",
        HotkeyKey::Up => "Up",
        HotkeyKey::Down => "Down",
        HotkeyKey::Function(n @ 1..=24) => return Some(format!("{trigger}F{n}")),
        HotkeyKey::Character(c) => match c {
            '-' => "minus",
            '=' => "equal",
            '[' => "bracketleft",
            ']' => "bracketright",
            '\\' => "backslash",
            ';' => "semicolon",
            '\'' => "apostrophe",
            ',' => "comma",
            '.' => "period",
            '/' => "slash",
            '`' => "grave",
            c if c.is_ascii_alphanumeric() => {
                trigger.push(c.to_ascii_lowercase());
                return Some(trigger);
            }
            _ => return None,
        },
        _ => return None,
    };
    trigger.push_str(name);
    Some(trigger)
}

pub fn portal_action(id: &str, down: bool) -> Option<HotkeyAction> {
    match (id, down) {
        ("hold", true) => Some(HotkeyAction::HoldDown),
        ("hold", false) => Some(HotkeyAction::HoldUp),
        ("toggle", true) => Some(HotkeyAction::Toggle),
        ("ai", true) => Some(HotkeyAction::AiToggle),
        _ => None,
    }
}

pub fn latin1(text: &[u8]) -> Option<Vec<u8>> {
    std::str::from_utf8(text)
        .ok()?
        .chars()
        .map(|c| u8::try_from(c).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_platform::parse_hotkey;

    #[test]
    fn x11_uses_layout_symbols_and_all_lock_combinations() {
        let binding = parse_hotkey("Ctrl+Win+Alt+Shift+F24").unwrap();
        assert_eq!(keysym(binding.key), Some(0xffd5));
        assert_eq!(modifier_mask(binding.modifiers, 8, 64), Some(77));
        assert_eq!(modifier_mask(binding.modifiers, 0, 64), None);
        assert_eq!(lock_variations(2 | 16 | 32), [0, 2, 16, 18, 32, 34, 48, 50]);
    }

    #[test]
    fn portal_reserves_escape_and_uses_activation_edges() {
        assert_eq!(
            portal_trigger(
                HotkeyKind::Toggle,
                parse_hotkey("Ctrl+Win+Shift+/").unwrap()
            )
            .as_deref(),
            Some("CTRL+SHIFT+LOGO+slash")
        );
        assert!(portal_trigger(HotkeyKind::Toggle, parse_hotkey("Esc").unwrap()).is_none());
        assert_eq!(portal_action("hold", false), Some(HotkeyAction::HoldUp));
        assert_eq!(portal_action("toggle", false), None);
    }

    #[test]
    fn legacy_string_is_only_offered_when_representable() {
        assert_eq!(latin1("café".as_bytes()).unwrap(), b"caf\xe9");
        assert!(latin1("東京".as_bytes()).is_none());
    }
}
