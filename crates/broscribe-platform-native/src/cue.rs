//! Short sound cues on the default output through cpal, on every platform.

use std::sync::Arc;
use std::time::Duration;

use broscribe_platform::{CuePlayer, Error, Result};
use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
use cpal::{FromSample, SampleFormat, SizedSample};

/// Plays each cue on its own short-lived thread, so callers never wait for
/// the device to open or the sound to end.
pub struct CpalCuePlayer;

impl CuePlayer for CpalCuePlayer {
    fn play(&self, samples: Arc<[f32]>, sample_rate: u32) -> Result<()> {
        if samples.is_empty() || sample_rate == 0 {
            return Ok(());
        }
        std::thread::Builder::new()
            .name("broscribe-cue".into())
            .spawn(move || {
                if let Err(error) = play_blocking(&samples, sample_rate) {
                    tracing::debug!(code = error.code(), "sound cue skipped");
                }
            })
            .map(drop)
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
    let stream = match format {
        SampleFormat::F32 => build::<f32>(&device, config, samples.clone(), rate),
        SampleFormat::I16 => build::<i16>(&device, config, samples.clone(), rate),
        SampleFormat::U16 => build::<u16>(&device, config, samples.clone(), rate),
        other => Err(Error::Unsupported(format!("sound output format {other}"))),
    }?;
    stream
        .play()
        .map_err(|e| Error::Unsupported(format!("starting a sound cue ({e})")))?;
    // The stream stops when dropped; leave a little room for device latency.
    let length = samples.len() as f64 / f64::from(rate);
    std::thread::sleep(Duration::from_secs_f64(length) + Duration::from_millis(80));
    Ok(())
}

fn build<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    samples: Arc<[f32]>,
    rate: u32,
) -> Result<cpal::Stream>
where
    T: SizedSample + FromSample<f32> + Send + 'static,
{
    let channels = usize::from(config.channels).max(1);
    // Nearest-sample resampling is enough for a short synthetic tone.
    let step = f64::from(rate) / f64::from(config.sample_rate);
    let mut position = 0.0_f64;
    device
        .build_output_stream::<T, _, _>(
            config,
            move |data: &mut [T], _| {
                for frame in data.chunks_mut(channels) {
                    let value = samples.get(position as usize).copied().unwrap_or(0.0);
                    position += step;
                    frame.fill(T::from_sample(value));
                }
            },
            |error| tracing::debug!(%error, "sound cue stream"),
            None,
        )
        .map_err(|e| Error::Unsupported(format!("opening the sound output ({e})")))
}
