//! Audio capture and microphone usage.
//!
//! The app uses `MicCapture` for voice enrollment and setup. The agent detects
//! meetings with `MicUsageMonitor` and records mic and system audio separately.

use std::collections::BTreeMap;
use std::num::NonZeroU16;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::Result;

/// Minimum interval between repeated microphone `Xrun` warnings.
const XRUN_WARN_INTERVAL: Duration = Duration::from_secs(10);

/// Emits throttled warnings for transient microphone `Xrun` glitches counted
/// atomically from the audio callback.
#[derive(Default)]
pub struct XrunThrottle {
    last_warned: Option<Instant>,
}

impl XrunThrottle {
    /// Returns the pending `Xrun` count to log at `now`, or `None` when none
    /// occurred or a warning was emitted within the throttle window (unless
    /// `force` is set for final teardown).
    fn take_due(&mut self, pending: &AtomicU64, now: Instant, force: bool) -> Option<u64> {
        if pending.load(Ordering::Relaxed) == 0 {
            return None;
        }
        if !force
            && self
                .last_warned
                .is_some_and(|last| now.saturating_duration_since(last) < XRUN_WARN_INTERVAL)
        {
            return None;
        }
        let count = pending.swap(0, Ordering::Relaxed);
        if count == 0 {
            return None;
        }
        self.last_warned = Some(now);
        Some(count)
    }

    /// Logs a throttled warning when `pending` has unreported `Xrun`s.
    pub fn log(&mut self, pending: &AtomicU64, force: bool) {
        if pending.load(Ordering::Relaxed) == 0 {
            return;
        }
        if let Some(count) = self.take_due(pending, Instant::now(), force) {
            tracing::warn!(
                count,
                "microphone stream reported transient buffer xrun; continuing capture"
            );
        }
    }
}

/// Captures the system output (other participants) as one mono track.
///
/// Like [`MicCapture`], chunks reach `sink` on a capture worker thread, never
/// on the real-time audio thread. A session ends on its own when the output
/// route changes (device switch, sample-rate change, tap lost): the sink is
/// dropped and [`CaptureSession::failure`] says why, so the recorder starts a
/// new segment with a fresh session.
pub trait SystemAudioCapture: Send + Sync {
    /// Processes whose audio is left out of the capture (BroScribe's own
    /// helpers, audio-check playback). Running sessions are updated in place
    /// where the platform allows it; otherwise the list applies from the next
    /// [`start`](Self::start).
    fn set_excluded_pids(&self, pids: &[u32]) -> Result<()>;

    /// Starts capturing everything the system plays except the excluded
    /// processes. Chunks reach `sink` until the session stops or fails.
    fn start(&self, sink: MicSink) -> Result<Box<dyn CaptureSession>>;
}

/// An audio input device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDevice {
    /// Stable identifier to pass back to [`MicCapture::start`].
    pub id: String,
    /// Human-readable name.
    pub name: String,
    pub is_default: bool,
    /// Channels in this input's default format at enumeration time, if known.
    /// Capture must read the actual format again when the stream opens.
    pub input_channels: Option<std::num::NonZeroU16>,
    /// Supported capture rates (Hz), ascending.
    pub sample_rates: Vec<u32>,
}

/// Compare two enrollment inputs. A default selector has no ID, so use the
/// opened names when known. A renamed explicit device keeps its identity.
pub fn same_microphone(
    (id, name): (Option<&str>, Option<&str>),
    (other_id, other_name): (Option<&str>, Option<&str>),
) -> bool {
    match (id, other_id, name, other_name) {
        (Some(a), Some(b), _, _) | (_, _, Some(a), Some(b)) => a == b,
        _ => id == other_id,
    }
}

/// A block of captured audio, downmixed to mono at the device rate, with its levels.
#[derive(Clone, Debug, PartialEq)]
pub struct MicChunk {
    pub samples_mono_f32: Vec<f32>,
    /// The device's capture rate; resampling to 16 kHz happens in the pipeline.
    pub sample_rate: u32,
    /// Host-clock instant of the first captured sample (before buffering).
    /// `None` is supported for simple fakes; the recorder then uses arrival time.
    pub host_time: Option<std::time::Instant>,
    /// Largest `|x|` in the chunk (linear, 0..=1 for in-range audio).
    pub level_peak: f32,
    /// Root mean square of the chunk (linear).
    pub level_rms: f32,
}

impl MicChunk {
    /// Builds a chunk and computes its levels.
    pub fn new(samples_mono_f32: Vec<f32>, sample_rate: u32) -> Self {
        let (level_peak, level_rms) = levels(&samples_mono_f32);
        Self {
            samples_mono_f32,
            sample_rate,
            host_time: None,
            level_peak,
            level_rms,
        }
    }
}

/// Peak `|x|` and RMS of `samples`; `(0, 0)` when empty.
pub fn levels(samples: &[f32]) -> (f32, f32) {
    if samples.is_empty() {
        return (0.0, 0.0);
    }
    let mut peak = 0.0f32;
    let mut sum_sq = 0.0f64;
    for &s in samples {
        peak = peak.max(s.abs());
        sum_sq += f64::from(s) * f64::from(s);
    }
    (peak, (sum_sq / samples.len() as f64).sqrt() as f32)
}

/// Receives captured chunks on a capture worker thread (never on the
/// real-time audio thread).
pub type MicSink = Box<dyn FnMut(MicChunk) + Send>;

/// Peak levels for one microphone test, before mixing or resampling.
/// Clones share a single stream. No audio samples are retained.
#[derive(Clone)]
pub struct InputMeter {
    peaks: Arc<OnceLock<Vec<AtomicU32>>>,
    epoch: Option<Instant>,
    limit: Duration,
}

impl InputMeter {
    /// The agent places timed chunks on a timeline starting at `epoch`.
    /// In-process checks take the first `limit` worth of frames instead.
    pub fn new(limit: Duration, epoch: Option<Instant>) -> Self {
        Self {
            peaks: Arc::default(),
            epoch,
            limit,
        }
    }

    /// Bind one writer to the actual stream before starting its audio callback.
    pub fn prepare(&self, channels: u16, rate: u32) -> Result<InputPeaks> {
        if channels == 0 || rate == 0 {
            return Err(crate::Error::InvalidInput("empty microphone format".into()));
        }
        self.peaks
            .set(
                (0..channels)
                    .map(|_| AtomicU32::new(f32::NAN.to_bits()))
                    .collect(),
            )
            .map_err(|_| crate::Error::Internal("microphone meter already in use".into()))?;
        Ok(InputPeaks {
            meter: self.clone(),
            maxima: vec![0.0; usize::from(channels)],
            remaining: (self.limit.as_secs_f64() * f64::from(rate)) as usize,
            rate,
        })
    }

    /// No complete frame means no reading. Digital silence has a real floor.
    pub fn peaks_dbfs(&self) -> Vec<f32> {
        let Some(peaks) = self.peaks.get() else {
            return Vec::new();
        };
        peaks
            .iter()
            .map(|peak| {
                let amplitude = f32::from_bits(peak.load(Ordering::Acquire));
                amplitude
                    .is_finite()
                    .then(|| 20.0 * amplitude.max(1e-9).log10())
            })
            .collect::<Option<_>>()
            .unwrap_or_default()
    }
}

/// Single callback writer. No allocation, locks or logarithms on the audio thread.
pub struct InputPeaks {
    meter: InputMeter,
    maxima: Vec<f32>,
    remaining: usize,
    rate: u32,
}

impl InputPeaks {
    pub fn observe<T: Copy>(&mut self, data: &[T], at: Option<Instant>, sample: impl Fn(T) -> f32) {
        let channels = self.maxima.len();
        let frames = data.len() / channels;
        let (start, end) = if let (Some(epoch), Some(at)) = (self.meter.epoch, at) {
            let offset = |time: Instant| {
                (time.saturating_duration_since(at).as_secs_f64() * f64::from(self.rate)).round()
                    as usize
            };
            (offset(epoch), offset(epoch + self.meter.limit).min(frames))
        } else {
            let take = self.remaining.min(frames);
            self.remaining -= take;
            (0, take)
        };
        if start >= end {
            return;
        }
        for frame in data[start * channels..end * channels].chunks_exact(channels) {
            for (max, &raw) in self.maxima.iter_mut().zip(frame) {
                let value = sample(raw);
                if value.is_finite() {
                    *max = max.max(value.abs());
                }
            }
        }
        for (peak, max) in self.meter.peaks.get().unwrap().iter().zip(&self.maxima) {
            peak.store(max.to_bits(), Ordering::Release);
        }
    }
}

/// One-based input preferences by device ID. An absent preference means average.
#[derive(Default)]
pub struct MicOptions {
    pub channels: BTreeMap<String, NonZeroU16>,
    pub meter: Option<InputMeter>,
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

/// Resolved outside the real-time callback, using the opened stream's format.
pub struct MicInput {
    pub channel: InputChannel,
    pub meter: Option<InputPeaks>,
}

impl MicOptions {
    /// Take a snapshot before opening the stream. The backend resolves the
    /// device ID, which can differ from a pin or an earlier device listing.
    pub fn configured(
        audio: &broscribe_core::config::AudioConfig,
        meter: Option<InputMeter>,
    ) -> Self {
        Self {
            channels: audio.mic_channels.clone(),
            meter,
        }
    }

    pub fn prepare(self, device: Option<&str>, channels: u16, rate: u32) -> Result<MicInput> {
        if channels == 0 || rate == 0 {
            return Err(crate::Error::InvalidInput("empty microphone format".into()));
        }
        let requested = device
            .filter(|id| crate::devices::supports_input_channel(id))
            .and_then(|id| self.channels.get(id).copied());
        let channel = match requested {
            None => InputChannel::Average,
            Some(requested) if requested.get() > channels => InputChannel::Unavailable {
                requested,
                available: channels,
            },
            Some(n) => InputChannel::Selected(n),
        };
        Ok(MicInput {
            channel,
            meter: self.meter.map(|m| m.prepare(channels, rate)).transpose()?,
        })
    }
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

/// Microphone capture.
pub trait MicCapture: Send + Sync {
    /// Input devices; may be empty.
    fn devices(&self) -> Result<Vec<AudioDevice>>;

    /// Starts capturing from `device` (an [`AudioDevice::id`]) or the default
    /// input. Chunks reach `sink` on a worker thread until the session is
    /// stopped. If the device fails, capture ends and `sink` is dropped, so a
    /// channel sender inside it disconnects; [`CaptureSession::failure`] then
    /// says why.
    fn start(&self, device: Option<&str>, sink: MicSink) -> Result<Box<dyn CaptureSession>>;

    /// As `start`, with optional channel selection and setup peaks.
    /// Sources that only supply mono chunks leave the meter empty.
    /// Resolve preferences again on every open, including after device loss.
    fn start_with_options(
        &self,
        device: Option<&str>,
        sink: MicSink,
        _options: MicOptions,
    ) -> Result<Box<dyn CaptureSession>> {
        self.start(device, sink)
    }
}

/// A running capture. Dropping it without `stop` also stops capture.
pub trait CaptureSession: Send {
    /// The actual input selection. Only meaningful for microphone streams.
    fn input_channel(&self) -> InputChannel {
        InputChannel::Average
    }

    /// The device capture rate (Hz) of every chunk.
    fn sample_rate(&self) -> u32;
    /// The capturing device's name, when the implementation knows it
    /// (recorded in the journal's segment list).
    fn device_name(&self) -> Option<String> {
        None
    }
    /// Why capture ended on its own (device lost, stream error), if it did.
    fn failure(&self) -> Option<String>;
    /// Stops capture; returns once the sink has received its last chunk.
    fn stop(self: Box<Self>) -> Result<()>;
}

/// A process currently capturing from an input device.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MicUser {
    pub pid: u32,
    /// The process's own bundle id (helpers have their own, e.g.
    /// `com.google.Chrome.helper`), when it has one.
    pub bundle_id: Option<String>,
    /// The process the system holds responsible for it (the app that launched
    /// a helper or XPC service), when it differs from `pid`.
    pub responsible_pid: Option<u32>,
    /// Bundle id of `responsible_pid`, when known.
    pub responsible_bundle_id: Option<String>,
}

/// Which processes are using a microphone (polled by the daemon's detector).
pub trait MicUsageMonitor: Send + Sync {
    fn mic_users(&self) -> Result<Vec<MicUser>>;

    /// Non-blocking fast path: returns `Some(Ok(Vec::new()))` only when an
    /// in-memory cache already knows no process holds a microphone without
    /// performing OS or blocking I/O. Returns `None` when a blocking
    /// [`mic_users`](Self::mic_users) scan is required.
    fn try_mic_users_nonblocking(&self) -> Option<Result<Vec<MicUser>>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_channel_requires_a_known_device_and_valid_format() {
        let open = |id: Option<&str>, width, rate| {
            MicOptions {
                channels: BTreeMap::from([(id.unwrap_or_default().into(), NonZeroU16::MIN)]),
                meter: None,
            }
            .prepare(id, width, rate)
        };
        for id in [
            None,
            Some(""),
            Some("pipewire:"),
            Some("pipewire:input_default"),
            Some("pipewire:unknown"),
            Some("alsa:default"),
            Some("alsa:pulse"),
            Some("alsa:pipewire"),
            Some("alsa:hw:CARD=0,DEV=0"),
            Some("alsa:plughw:CARD=12,DEV=1"),
        ] {
            assert_eq!(
                open(id, 2, 48_000).unwrap().channel,
                InputChannel::Average,
                "{id:?}"
            );
        }
        assert!(open(Some("usb"), 0, 48_000).is_err());
        assert!(open(Some("usb"), 1, 0).is_err());
        let mono = open(Some("alsa:hw:CARD=Studio,DEV=0"), 1, 48_000)
            .unwrap()
            .channel;
        assert_eq!(mono, InputChannel::Selected(NonZeroU16::MIN));
        assert_eq!(
            mono.mono(&[i16::MIN], |s| f32::from(s) / 32768., |_| unreachable!()),
            -1.
        );
    }

    #[test]
    fn input_channel_rechecks_the_opened_device_and_width_on_reconnect() {
        let eight = NonZeroU16::new(8).unwrap();
        let open = |id, width| {
            MicOptions {
                channels: BTreeMap::from([("desk".into(), eight)]),
                meter: None,
            }
            .prepare(Some(id), width, 48_000)
            .unwrap()
            .channel
        };
        let frame = [0i16, 0, 0, 0, 0, 0, 0, 28672];
        let sample = |s: i16| f32::from(s) / 32768.;
        let selected = open("desk", 8);
        assert_eq!(selected.mono(&frame, sample, |sum| sum / 8.), 0.875);
        assert_eq!(open("other", 8), InputChannel::Average);
        let fallback = open("desk", 2);
        assert_eq!(
            fallback,
            InputChannel::Unavailable {
                requested: eight,
                available: 2
            }
        );
        assert_eq!(
            fallback.mono(&[16384, -8192], sample, |sum| sum / 2.),
            0.125
        );
    }

    #[test]
    fn input_meter_keeps_channel_order_before_phase_cancellation() {
        let meter = InputMeter::new(Duration::from_secs(2), None);
        assert!(meter.peaks_dbfs().is_empty());
        let mut writer = meter.prepare(2, 48_000).unwrap();
        assert!(meter.peaks_dbfs().is_empty());
        writer.observe(&[0.5, -0.5], None, |s| s);
        let stereo = meter.peaks_dbfs();
        assert_eq!(stereo.len(), 2);
        assert!(stereo.iter().all(|db| (db + 6.02).abs() < 0.01));
        // A later block only raises the second peak. A partial frame is ignored.
        writer.observe(&[f32::NAN, 1.0, 1.0], None, |s| s);
        assert_eq!(meter.peaks_dbfs(), [stereo[0], 0.0]);
        assert!(meter.prepare(1, 48_000).is_err());
    }

    #[test]
    fn input_meter_excludes_samples_outside_the_check() {
        let epoch = Instant::now();
        for start in [None, Some(epoch)] {
            let meter = InputMeter::new(Duration::from_millis(2), start);
            let mut writer = meter.prepare(2, 1_000).unwrap();
            if let Some(at) = start {
                writer.observe(
                    &[1., 1., 0., 0.],
                    Some(at - Duration::from_millis(1)),
                    |s| s,
                );
            } else {
                writer.observe(&[0., 0.], None, |s| s);
            }
            writer.observe(
                &[0., 0.5, 1., 1.],
                start.map(|t| t + Duration::from_millis(1)),
                |s| s,
            );
            let levels = meter.peaks_dbfs();
            assert!(levels[0] < -170. && (levels[1] + 6.02).abs() < 0.01);
        }
    }

    #[test]
    fn input_meter_tracks_the_second_input_of_eight() {
        let meter = InputMeter::new(Duration::from_secs(2), None);
        assert!(meter.prepare(0, 16_000).is_err());
        let mut writer = meter.prepare(8, 16_000).unwrap();
        let mut frames = [0i16; 16];
        frames[9] = i16::MIN;
        writer.observe(&frames, None, |s| f32::from(s) / 32768.0);
        let peaks = meter.peaks_dbfs();
        assert_eq!(peaks.len(), 8);
        for (i, db) in peaks.iter().enumerate() {
            if i == 1 {
                assert_eq!(*db, 0.0)
            } else {
                assert!(*db < -170.0)
            }
        }
    }

    #[test]
    fn levels_of_known_signals() {
        assert_eq!(levels(&[]), (0.0, 0.0));
        let (peak, rms) = levels(&[0.5, -0.5, 0.5, -0.5]);
        assert!((peak - 0.5).abs() < 1e-6);
        assert!((rms - 0.5).abs() < 1e-6);
        let (peak, rms) = levels(&[0.0, -1.0]);
        assert!((peak - 1.0).abs() < 1e-6);
        assert!((rms - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);
    }

    #[test]
    fn xrun_throttle_warns_once_coalesces_bursts_and_flushes_on_exit() {
        let pending = AtomicU64::new(0);
        let mut throttle = XrunThrottle::default();
        let start = Instant::now();

        assert_eq!(throttle.take_due(&pending, start, false), None);

        pending.fetch_add(1, Ordering::Relaxed);
        assert_eq!(throttle.take_due(&pending, start, false), Some(1));
        assert_eq!(throttle.take_due(&pending, start, false), None);

        pending.fetch_add(4, Ordering::Relaxed);
        assert_eq!(
            throttle.take_due(&pending, start + Duration::from_secs(9), false),
            None
        );

        let after_window = start + XRUN_WARN_INTERVAL;
        assert_eq!(throttle.take_due(&pending, after_window, false), Some(4));
        assert_eq!(pending.load(Ordering::Relaxed), 0);

        pending.fetch_add(2, Ordering::Relaxed);
        let soon = after_window + Duration::from_secs(1);
        assert_eq!(throttle.take_due(&pending, soon, false), None);
        assert_eq!(throttle.take_due(&pending, soon, true), Some(2));
        assert_eq!(throttle.take_due(&pending, soon, true), None);
    }
}
