mod hotkey;
mod output;
mod poll;
mod portal;
mod wayland;
mod x11;

pub use crate::capture::LinuxSystemAudioMuter;
pub use hotkey::LinuxGlobalHotkeyMonitor;
pub use output::LinuxDictationOutput;

fn unsupported(message: &str) -> broscribe_platform::Error {
    broscribe_platform::Error::Unsupported(message.into())
}
