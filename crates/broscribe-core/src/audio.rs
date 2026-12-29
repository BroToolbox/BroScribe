//! Microphone routing shared by the capture adapters and recording status.
use std::num::NonZeroU16;

/// The agent writes this exact mono IEEE float format for scratch audio.
pub fn float_wav_header(length: u32, rate: u32) -> [u8; 44] {
    let mut out = Vec::with_capacity(44);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(length + 36).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&3u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 4).to_le_bytes());
    out.extend_from_slice(&4u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&length.to_le_bytes());
    out.try_into().expect("fixed WAV header")
}

/// The choice made at stream open. A missing channel falls back to the
/// average for this stream only. The caller can report why to the user.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputChannel {
    #[default]
    Average,
    Selected(NonZeroU16),
    Unavailable {
        requested: NonZeroU16,
        available: u16,
    },
}

impl InputChannel {
    /// A missing input produces the same mix as choosing the average.
    pub fn selected(self) -> Option<NonZeroU16> {
        match self {
            Self::Selected(n) => Some(n),
            Self::Average | Self::Unavailable { .. } => None,
        }
    }

    /// Convert one complete interleaved frame. Each backend retains its
    /// existing averaging arithmetic when no individual input is selected.
    #[inline]
    pub fn mono<T: Copy>(
        self,
        frame: &[T],
        sample: impl Fn(T) -> f32,
        average: impl FnOnce(f32) -> f32,
    ) -> f32 {
        if let Self::Selected(n) = self
            && let Some(&value) = frame.get(usize::from(n.get() - 1))
        {
            return sample(value);
        }
        average(frame.iter().copied().map(sample).sum())
    }
}

pub fn is_device_alias(id: &str) -> bool {
    matches!(
        id,
        "pipewire:input_default"
            | "pipewire:output_default"
            | "pipewire:sink_default"
            | "pipewire:unknown"
            | "alsa:default"
    )
}

/// ALSA plugins can follow the default and numeric card indices can be
/// reassigned on reconnect. Only use hardware PCMs with a named card.
pub fn supports_input_channel(id: &str) -> bool {
    if let Some(pcm) = id.strip_prefix("alsa:") {
        let Some(("hw" | "plughw", params)) = pcm.split_once(":CARD=") else {
            return false;
        };
        let card = params.split(',').next().unwrap_or_default();
        return card.bytes().any(|b| b.is_ascii_alphabetic());
    }
    let name = id.split_once(':').map_or(id, |(_, name)| name);
    !name.trim().is_empty() && !is_device_alias(id)
}
