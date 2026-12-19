//! Short sound cues on the default output through cpal, on every platform.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use broscribe_platform::{CueDone, CuePlayer, Error, Result, cue_signal};
use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
use cpal::{FromSample, SampleFormat, SizedSample};

/// Room after the last sample for the device's output buffer to drain.
const TAIL: Duration = Duration::from_millis(60);
/// The longest a cue may hold its thread past its own length (a stalled or
/// very slow device): the cue is then abandoned.
const STALL: Duration = Duration::from_millis(400);

/// Plays each cue on its own short-lived thread, so callers never block on
/// the device; the returned signal says when the sound has played.
pub struct CpalCuePlayer;

impl CuePlayer for CpalCuePlayer {
    fn play(&self, samples: Arc<[f32]>, sample_rate: u32) -> Result<CueDone> {
        let (done, finished) = cue_signal();
        if samples.is_empty() || sample_rate == 0 {
            done.finished();
            return Ok(finished);
        }
        std::thread::Builder::new()
            .name("broscribe-cue".into())
            .spawn(move || {
                match play_blocking(&samples, sample_rate) {
                    Ok(()) => done.finished(),
                    // Dropping `done` tells the caller the cue gave up.
                    Err(error) => tracing::debug!(code = error.code(), "sound cue skipped"),
                }
            })
            .map(|_| finished)
            .map_err(|e| Error::io("starting a sound cue", e))
    }
}

fn play_blocking(samples: &Arc<[f32]>, rate: u32) -> Result<()> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or_else(|| Error::Unsupported("no sound output device".into()))?;
    let config = device
        .default_output_config()
        .map_err(|e| Error::Unsupported(format!("reading the sound output ({e})")))?;
    let format = config.sample_format();
    let config = config.config();
    let played = Arc::new(AtomicBool::new(false));
    let samples = samples.clone();
    let stream = match format {
        SampleFormat::F32 => build::<f32>(&device, config, samples.clone(), rate, &played),
        SampleFormat::F64 => build::<f64>(&device, config, samples.clone(), rate, &played),
        SampleFormat::I8 => build::<i8>(&device, config, samples.clone(), rate, &played),
        SampleFormat::I16 => build::<i16>(&device, config, samples.clone(), rate, &played),
        SampleFormat::I32 => build::<i32>(&device, config, samples.clone(), rate, &played),
        SampleFormat::I64 => build::<i64>(&device, config, samples.clone(), rate, &played),
        SampleFormat::U8 => build::<u8>(&device, config, samples.clone(), rate, &played),
        SampleFormat::U16 => build::<u16>(&device, config, samples.clone(), rate, &played),
        SampleFormat::U32 => build::<u32>(&device, config, samples.clone(), rate, &played),
        SampleFormat::U64 => build::<u64>(&device, config, samples.clone(), rate, &played),
        other => Err(Error::Unsupported(format!("sound output format {other}"))),
    }?;
    stream
        .play()
        .map_err(|e| Error::Unsupported(format!("starting a sound cue ({e})")))?;
    // Wait until the callback has handed over the last sample, bounded so a
    // stalled device never holds the caller; the stream stops when dropped.
    let length = Duration::from_secs_f64(samples.len() as f64 / f64::from(rate));
    let deadline = Instant::now() + length + STALL;
    while !played.load(Ordering::Acquire) {
        if Instant::now() >= deadline {
            return Err(Error::Unsupported("the sound output stalled".into()));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(TAIL);
    Ok(())
}

fn build<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    samples: Arc<[f32]>,
    rate: u32,
    played: &Arc<AtomicBool>,
) -> Result<cpal::Stream>
where
    T: SizedSample + FromSample<f32> + Send + 'static,
{
    let channels = usize::from(config.channels).max(1);
    // Nearest-sample resampling is enough for a short synthetic tone.
    let step = f64::from(rate) / f64::from(config.sample_rate);
    let mut position = 0.0_f64;
    let played = played.clone();
    device
        .build_output_stream::<T, _, _>(
            config,
            move |data: &mut [T], _| {
                for frame in data.chunks_mut(channels) {
                    let value = samples.get(position as usize).copied().unwrap_or(0.0);
                    position += step;
                    frame.fill(T::from_sample(value));
                }
                if position as usize >= samples.len() {
                    played.store(true, Ordering::Release);
                }
            },
            |error| tracing::debug!(%error, "sound cue stream"),
            None,
        )
        .map_err(|e| Error::Unsupported(format!("opening the sound output ({e})")))
}
