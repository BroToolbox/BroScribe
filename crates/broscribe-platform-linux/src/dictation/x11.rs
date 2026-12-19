use broscribe_platform::Result;
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

use crate::dictation_policy::key_down;

pub fn error(e: impl std::fmt::Display) -> broscribe_platform::Error {
    crate::platform_error("accessing X11 dictation services", e)
}

pub fn connect() -> Result<(RustConnection, u32)> {
    let (conn, screen) = x11rb::connect(None).map_err(error)?;
    let root = conn.setup().roots[screen].root;
    Ok((conn, root))
}

pub struct Keyboard {
    first: u8,
    per_key: usize,
    symbols: Vec<u32>,
}

impl Keyboard {
    pub fn read(conn: &RustConnection) -> Result<Self> {
        let first = conn.setup().min_keycode;
        let count = conn.setup().max_keycode - first + 1;
        let mapping = conn
            .get_keyboard_mapping(first, count)
            .map_err(error)?
            .reply()
            .map_err(error)?;
        if mapping.keysyms_per_keycode == 0 {
            return Err(super::unsupported("X11 keyboard has no keysyms"));
        }
        Ok(Self {
            first,
            per_key: usize::from(mapping.keysyms_per_keycode),
            symbols: mapping.keysyms,
        })
    }

    pub fn code(&self, keysym: u32) -> Option<u8> {
        self.symbols
            .chunks_exact(self.per_key)
            .position(|symbols| symbols.first() == Some(&keysym) || symbols.get(1) == Some(&keysym))
            .map(|index| self.first + index as u8)
    }

    pub fn modifier_codes(&self, conn: &RustConnection) -> Result<Vec<u8>> {
        let mapping = conn
            .get_modifier_mapping()
            .map_err(error)?
            .reply()
            .map_err(error)?;
        Ok(mapping
            .keycodes
            .into_iter()
            .filter(|&code| code != 0 && !self.contains(code, &[0xffe5, 0xffe6, 0xff7f, 0xff14]))
            .collect())
    }

    pub fn pressed(&self, conn: &RustConnection) -> Result<[u8; 32]> {
        Ok(conn
            .query_keymap()
            .map_err(error)?
            .reply()
            .map_err(error)?
            .keys)
    }

    pub fn modifiers_held(&self, conn: &RustConnection) -> Result<bool> {
        let codes = self.modifier_codes(conn)?;
        let down = self.pressed(conn)?;
        Ok(codes.into_iter().any(|code| key_down(&down, code)))
    }

    pub fn contains(&self, code: u8, keysyms: &[u32]) -> bool {
        code.checked_sub(self.first)
            .and_then(|index| {
                self.symbols
                    .chunks_exact(self.per_key)
                    .nth(usize::from(index))
            })
            .is_some_and(|symbols| keysyms.iter().any(|sym| symbols.contains(sym)))
    }
}
