use broscribe_platform::Result;
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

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
