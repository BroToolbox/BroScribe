//! Private stdin/stdout protocol for one offline recognizer. Each request is
//! a language (empty for detection) and one region of little-endian f32 PCM.
//! The child acknowledges loading before the first region. No text in argv.
use std::io::{self, ErrorKind, Read, Write};

use serde::{Deserialize, Serialize};

const MAX_SAMPLES: usize = 30 * 16_000 + 1; // allow rounding at slice boundaries

#[derive(Serialize, Deserialize)]
pub enum Reply {
    Ready { backend: String },
    Transcript { text: String, words: Vec<TimedWord> },
}

#[derive(Serialize, Deserialize)]
pub struct TimedWord {
    pub text: String,
    pub start_ms: i64,
    pub end_ms: i64,
}

fn invalid() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "invalid offline speech frame")
}

fn write_bytes(w: &mut impl Write, data: &[u8], limit: usize) -> io::Result<()> {
    if data.len() > limit {
        return Err(invalid());
    }
    w.write_all(&(data.len() as u32).to_le_bytes())?;
    w.write_all(data)
}

fn read_bytes(r: &mut impl Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut size = [0; 4];
    r.read_exact(&mut size)?;
    let len = u32::from_le_bytes(size) as usize;
    if len > limit {
        return Err(invalid());
    }
    let mut data = vec![0; len];
    r.read_exact(&mut data)?;
    Ok(data)
}

pub fn write_region(w: &mut impl Write, lang: Option<&str>, samples: &[f32]) -> io::Result<()> {
    if samples.is_empty() || samples.len() > MAX_SAMPLES {
        return Err(invalid());
    }
    write_bytes(
        w,
        lang.unwrap_or_default().as_bytes(),
        crate::live::MAX_LANGUAGE_BYTES,
    )?;
    let byte_len = samples.len() * 4;
    w.write_all(&(byte_len as u32).to_le_bytes())?;
    #[cfg(target_endian = "little")]
    {
        // SAFETY: `f32` has no padding, `u8` has alignment 1, and `samples` is
        // initialized little-endian IEEE-754 PCM with `byte_len <= isize::MAX`.
        let bytes = unsafe { std::slice::from_raw_parts(samples.as_ptr().cast::<u8>(), byte_len) };
        w.write_all(bytes)?;
    }
    #[cfg(not(target_endian = "little"))]
    {
        let mut chunk_buf = [0u8; 4096];
        for chunk in samples.chunks(chunk_buf.len() / 4) {
            for (dst, &sample) in chunk_buf.as_chunks_mut::<4>().0.iter_mut().zip(chunk) {
                *dst = sample.to_le_bytes();
            }
            w.write_all(&chunk_buf[..chunk.len() * 4])?;
        }
    }
    w.flush()
}

pub fn read_region(r: &mut impl Read) -> io::Result<(Option<String>, Vec<f32>)> {
    let lang = String::from_utf8(read_bytes(r, crate::live::MAX_LANGUAGE_BYTES)?)
        .map_err(|_| invalid())?;
    let mut size = [0; 4];
    r.read_exact(&mut size)?;
    let len = u32::from_le_bytes(size) as usize;
    if len == 0 || len > MAX_SAMPLES * 4 || !len.is_multiple_of(4) {
        return Err(invalid());
    }
    #[cfg(target_endian = "little")]
    let samples = {
        let mut samples = vec![0.0f32; len / 4];
        // SAFETY: `samples` is initialized, exclusively borrowed, `u8` has
        // alignment 1, and every 4-byte bit pattern is a valid `f32`.
        let bytes =
            unsafe { std::slice::from_raw_parts_mut(samples.as_mut_ptr().cast::<u8>(), len) };
        r.read_exact(bytes)?;
        samples
    };
    #[cfg(not(target_endian = "little"))]
    let samples = {
        let mut samples = Vec::with_capacity(len / 4);
        let mut chunk_buf = [0u8; 4096];
        let mut remaining = len;
        while remaining > 0 {
            let to_read = remaining.min(chunk_buf.len());
            r.read_exact(&mut chunk_buf[..to_read])?;
            for bytes in chunk_buf[..to_read].as_chunks::<4>().0 {
                samples.push(f32::from_le_bytes(*bytes));
            }
            remaining -= to_read;
        }
        samples
    };
    Ok(((!lang.is_empty()).then_some(lang), samples))
}

impl Reply {
    pub fn write(&self, w: &mut impl Write) -> io::Result<()> {
        let data = serde_json::to_vec(self).map_err(|_| invalid())?;
        write_bytes(w, &data, crate::MAX_LINE_BYTES)?;
        w.flush()
    }

    pub fn read(r: &mut impl Read) -> io::Result<Self> {
        serde_json::from_slice(&read_bytes(r, crate::MAX_LINE_BYTES)?).map_err(|_| invalid())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_region_carries_its_own_language() {
        let mut data = vec![];
        write_region(&mut data, Some("pt"), &[0.25, -0.75]).unwrap();
        write_region(&mut data, None, &[0.0]).unwrap();
        let mut input = data.as_slice();
        assert_eq!(
            read_region(&mut input).unwrap(),
            (Some("pt".into()), vec![0.25, -0.75])
        );
        assert_eq!(read_region(&mut input).unwrap(), (None, vec![0.0]));
        assert!(input.is_empty());
    }

    #[test]
    fn oversized_and_partial_frames_are_refused() {
        assert!(Reply::read(&mut u32::MAX.to_le_bytes().as_slice()).is_err());
        assert!(read_region(&mut [0, 0, 0, 0, 1, 0, 0, 0, 3].as_slice()).is_err());
        let mut data = vec![];
        write_region(&mut data, None, &[1.0]).unwrap();
        data.pop();
        assert!(read_region(&mut data.as_slice()).is_err());
        assert!(write_region(&mut data, None, &vec![0.0; MAX_SAMPLES + 1]).is_err());
    }
}
