//! Audio capture and microphone usage.
//!
//! The app uses `MicCapture` for voice enrollment and setup. The agent detects
//! meetings with `MicUsageMonitor` and records mic and system audio separately.

use std::sync::atomic::{AtomicU64, Ordering};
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
}

/// A running capture. Dropping it without `stop` also stops capture.
pub trait CaptureSession: Send {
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
