//! Microphone capture through cpal (Core Audio).
//!
//! The real-time callback downmixes into a preallocated timestamped block
//! ring (no allocation, no locks). A worker drains it every 20 ms; each block
//! retains the Core Audio host time of its first sample.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use broscribe_platform::capture::XrunThrottle;
use broscribe_platform::devices::collect_devices;
use broscribe_platform::{
    AudioDevice, CaptureSession, Error, InputChannel, MicCapture, MicChunk, MicInput, MicOptions,
    MicSink, Result,
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use objc2_core_audio::{
    AudioObjectID, AudioObjectPropertyAddress, kAudioDevicePropertyDeviceIsAlive,
    kAudioDevicePropertyNominalSampleRate, kAudioHardwarePropertyDefaultInputDevice,
    kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject, kAudioObjectUnknown,
};

/// Seconds of audio the ring holds if the worker stalls.
const RING_SECONDS: usize = 2;
const DRAIN_INTERVAL: Duration = Duration::from_millis(20);
/// Rates reported for devices that support a range.
const COMMON_RATES: [u32; 12] = [
    8_000, 11_025, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 88_200, 96_000, 176_400, 192_000,
];

fn audio_err(context: &str, e: impl std::fmt::Display) -> Error {
    Error::Internal(format!("{context}: {e}"))
}

pub struct MacMicCapture;

impl MacMicCapture {
    fn find_device(host: &cpal::Host, id: Option<&str>) -> Result<cpal::Device> {
        match id {
            None => host
                .default_input_device()
                .ok_or_else(|| Error::NotFound("no audio input device".into())),
            Some(id) => host
                .input_devices()
                .map_err(|e| audio_err("listing audio input devices", e))?
                .find(|d| d.id().is_ok_and(|d_id| d_id.to_string() == id))
                .ok_or_else(|| Error::NotFound(format!("audio input device {id}"))),
        }
    }
}

fn sample_rates(device: &cpal::Device, default_rate: Option<u32>) -> Vec<u32> {
    let mut rates = Vec::new();
    if let Ok(configs) = device.supported_input_configs() {
        for range in configs {
            let (lo, hi) = (range.min_sample_rate(), range.max_sample_rate());
            rates.extend(
                COMMON_RATES
                    .iter()
                    .copied()
                    .filter(|r| (lo..=hi).contains(r)),
            );
            rates.push(lo);
            rates.push(hi);
        }
    }
    rates.extend(default_rate);
    rates.retain(|&r| r > 0);
    rates.sort_unstable();
    rates.dedup();
    rates
}

impl MicCapture for MacMicCapture {
    /// Every input device through the shared collector: one whose identifier
    /// cannot be read is left out (logged by position), and only a listing
    /// where no device is readable fails. Names and formats are optional facts.
    fn devices(&self) -> Result<Vec<AudioDevice>> {
        let host = cpal::default_host();
        let default_id = host
            .default_input_device()
            .and_then(|d| d.id().ok())
            .map(|id| id.to_string());
        let devices = host
            .input_devices()
            .map_err(|e| audio_err("listing audio input devices", e))?;
        collect_devices("microphones", devices, |device| -> Result<_> {
            let id = device
                .id()
                .map_err(|e| audio_err("reading the input device identifier", e))?
                .to_string();
            let name = device
                .description()
                .map(|d| d.name().to_owned())
                .unwrap_or_else(|_| device.to_string());
            let format = device.default_input_config().ok();
            Ok(Some(AudioDevice {
                is_default: default_id.as_deref() == Some(id.as_str()),
                input_channels: format
                    .as_ref()
                    .and_then(|f| std::num::NonZeroU16::new(f.channels())),
                sample_rates: sample_rates(&device, format.map(|f| f.sample_rate())),
                id,
                name,
            }))
        })
    }

    fn start(&self, device: Option<&str>, sink: MicSink) -> Result<Box<dyn CaptureSession>> {
        self.start_with_options(device, sink, MicOptions::default())
    }

    fn start_with_options(
        &self,
        device: Option<&str>,
        sink: MicSink,
        options: MicOptions,
    ) -> Result<Box<dyn CaptureSession>> {
        let host = cpal::default_host();
        let follows_default = device.is_none();
        let device = Self::find_device(&host, device)?;
        let device_id = device.id().ok().map(|id| id.to_string());
        let device_name = device
            .description()
            .map(|d| d.name().to_owned())
            .unwrap_or_else(|_| device.to_string());
        let config = device
            .default_input_config()
            .map_err(|e| audio_err("reading the input configuration", e))?;
        let sample_rate = config.sample_rate();
        let stream_config = config.config();
        let input = options.prepare(device_id.as_deref(), stream_config.channels, sample_rate)?;
        let channel = input.channel;
        let ring = Arc::new(TimedRing::new(sample_rate as usize * RING_SECONDS));
        // Initialize the shared mach-to-Instant mapping outside the callback.
        let _ = crate::tap::host_instant(crate::tap::current_host_ticks());
        let failure = Arc::new(StreamFailure::default());

        let on_error = {
            let failure = failure.clone();
            move |e: cpal::Error| failure.record_stream_error(&e)
        };
        let stream = match config.sample_format() {
            SampleFormat::F32 => {
                build::<f32>(&device, stream_config, ring.clone(), input, on_error)
            }
            SampleFormat::I16 => {
                build::<i16>(&device, stream_config, ring.clone(), input, on_error)
            }
            SampleFormat::U16 => {
                build::<u16>(&device, stream_config, ring.clone(), input, on_error)
            }
            other => {
                return Err(Error::Unsupported(format!(
                    "microphone sample format {other}"
                )));
            }
        }?;
        stream
            .play()
            .map_err(|e| audio_err("starting microphone capture", e))?;

        let stop = Arc::new(AtomicBool::new(false));
        let worker = spawn_worker(ring, sample_rate, sink, stop.clone(), failure.clone())?;
        let route_observer = (follows_default && device_id.is_some())
            .then(RouteObserver::start)
            .flatten();
        Ok(Box::new(MacCaptureSession {
            channel,
            stream: Some(stream),
            worker: Some(worker),
            stop,
            failure,
            sample_rate,
            device_id,
            follows_default,
            route_observer,
            device_name,
        }))
    }
}

fn build<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    ring: Arc<TimedRing>,
    input: MicInput,
    on_error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream>
where
    T: SizedSample + Send + 'static,
    f32: FromSample<T>,
{
    let MicInput { channel, mut meter } = input;
    let channels = usize::from(config.channels).max(1);
    let scale = 1.0 / channels as f32;
    device
        .build_input_stream::<T, _, _>(
            config,
            move |data: &[T], info: &cpal::InputCallbackInfo| {
                let frames = data.len() / channels;
                // cpal's CoreAudio backend reports mach absolute time in ns,
                // including its input-latency correction. Keep it with the block.
                let host_ns = info
                    .timestamp()
                    .capture
                    .as_nanos()
                    .min(u128::from(u64::MAX)) as u64;
                if let Some(meter) = &mut meter {
                    let ticks = unsafe { objc2_core_audio::AudioConvertNanosToHostTime(host_ns) };
                    meter.observe(
                        data,
                        crate::tap::checked_host_instant(ticks),
                        f32::from_sample_,
                    );
                }
                ring.push(frames, host_ns, |i| {
                    let frame = &data[i * channels..(i + 1) * channels];
                    channel.mono(frame, f32::from_sample_, |sum| sum * scale)
                });
            },
            on_error,
            None,
        )
        .map_err(|e| audio_err("opening the microphone", e))
}

fn spawn_worker(
    ring: Arc<TimedRing>,
    sample_rate: u32,
    mut sink: MicSink,
    stop: Arc<AtomicBool>,
    failure: Arc<StreamFailure>,
) -> Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("broscribe-mic".into())
        .spawn(move || {
            if let Err(error) = broscribe_platform::ProcessPriority::set_current_thread(
                &crate::priority::MacProcessPriority,
                broscribe_platform::PriorityClass::Capture,
            ) {
                tracing::warn!(%error, "microphone worker priority unavailable");
            }
            let mut xrun_log = XrunThrottle::default();
            loop {
                // Read the flags before draining so the final drain after a
                // stop still delivers everything captured.
                let stopping = stop.load(Ordering::Acquire);
                let failing = failure.failed();
                let mut samples = Vec::new();
                while let Some(host_ns) = ring.pop(&mut samples) {
                    let ticks = unsafe { objc2_core_audio::AudioConvertNanosToHostTime(host_ns) };
                    let mut chunk = MicChunk::new(std::mem::take(&mut samples), sample_rate);
                    chunk.host_time = crate::tap::checked_host_instant(ticks);
                    sink(chunk);
                }
                let dropped = ring.dropped();
                if dropped != 0 {
                    xrun_log.log(&failure.xruns, true);
                    failure.record(|| format!("microphone delivery overrun ({dropped} samples)"));
                    return;
                }
                if stopping || failing {
                    xrun_log.log(&failure.xruns, true);
                    // Dropping the sink tells its owner capture is over.
                    return;
                }
                xrun_log.log(&failure.xruns, false);
                std::thread::sleep(DRAIN_INTERVAL);
            }
        })
        .map_err(|e| Error::Io {
            context: "starting the microphone worker".into(),
            source: e,
        })
}

/// Only a transient buffer underrun/overrun (`Xrun`) is recoverable on the
/// microphone stream; every other CPAL error ends the segment.
fn mic_error_is_fatal(kind: cpal::ErrorKind) -> bool {
    kind != cpal::ErrorKind::Xrun
}

/// What the stream's error callback reported. The flag is authoritative: the
/// callback may run on the audio thread, so it only `try_lock`s to keep the
/// first message, and a message it could not store still reads as a failure
/// (capture never ends silently while the call goes on).
#[derive(Default)]
struct StreamFailure {
    failed: AtomicBool,
    message: Mutex<Option<String>>,
    xruns: AtomicU64,
}

impl StreamFailure {
    const UNDESCRIBED: &'static str = "microphone stream error";

    /// Never waits; builds the message only when it can be stored.
    fn record(&self, message: impl FnOnce() -> String) {
        if let Ok(mut stored) = self.message.try_lock()
            && stored.is_none()
        {
            *stored = Some(message());
        }
        self.failed.store(true, Ordering::Release);
    }

    /// Audio-thread CPAL error handler: counts transient `Xrun`s atomically
    /// for throttled worker logging and records every other error as fatal.
    fn record_stream_error(&self, error: &cpal::Error) {
        if mic_error_is_fatal(error.kind()) {
            self.record(|| error.to_string());
        } else {
            self.xruns.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    fn message(&self) -> Option<String> {
        if !self.failed() {
            return None;
        }
        let stored = self.message.lock().unwrap_or_else(|e| e.into_inner());
        Some(stored.clone().unwrap_or_else(|| Self::UNDESCRIBED.into()))
    }
}

/// Monotonic counter bumped by any Core Audio HAL input route / rate / liveness
/// property callback. Using a process-lifetime atomic instead of a per-observer
/// heap allocation eliminates both callback use-after-free risk and per-session
/// leaked allocations.
static ROUTE_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

unsafe extern "C-unwind" fn route_property_changed(
    _: AudioObjectID,
    _: u32,
    _: NonNull<AudioObjectPropertyAddress>,
    _: *mut c_void,
) -> i32 {
    // No allocation, lock, dereference, or HAL query happens in this callback.
    ROUTE_GENERATION.fetch_add(1, Ordering::Release);
    0
}

/// Low-frequency safety poll interval (ms) in case a HAL notification is
/// missed or a device settles asynchronously without a second event.
const ROUTE_SAFETY_POLL_MS: u64 = 5_000;

/// Core Audio HAL property listeners watching the default input route and its
/// nominal sample rate / liveness so `MacCaptureSession::failure` does not poll
/// `cpal` at 50 Hz over Mach IPC during recording.
struct RouteObserver {
    seen_generation: std::sync::atomic::AtomicU64,
    force_dirty: AtomicBool,
    started: std::time::Instant,
    last_check_ms: std::sync::atomic::AtomicU64,
    _listeners: crate::devices::HalListeners,
}

impl RouteObserver {
    fn start() -> Option<Self> {
        let system = kAudioObjectSystemObject as AudioObjectID;
        let global = kAudioObjectPropertyScopeGlobal;
        let input_dev =
            crate::devices::value::<u32>(system, kAudioHardwarePropertyDefaultInputDevice, global)
                .ok()
                .filter(|&id| id != kAudioObjectUnknown)?;

        let listeners = match crate::devices::HalListeners::install(
            Some(route_property_changed),
            [
                (system, kAudioHardwarePropertyDefaultInputDevice),
                (input_dev, kAudioDevicePropertyNominalSampleRate),
                (input_dev, kAudioDevicePropertyDeviceIsAlive),
            ],
        ) {
            Ok(listeners) => listeners,
            Err(status) => {
                tracing::debug!(
                    status,
                    "Core Audio input route listener unavailable; falling back to polling"
                );
                return None;
            }
        };
        // Start with `force_dirty = true` so the first `failure()` check closes
        // any race window between opening the stream and registering listeners.
        Some(Self {
            seen_generation: std::sync::atomic::AtomicU64::new(
                ROUTE_GENERATION.load(Ordering::Acquire),
            ),
            force_dirty: AtomicBool::new(true),
            started: std::time::Instant::now(),
            last_check_ms: std::sync::atomic::AtomicU64::new(0),
            _listeners: listeners,
        })
    }

    fn should_check(&self) -> bool {
        let now_ms = self.started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let cur_gen = ROUTE_GENERATION.load(Ordering::Acquire);
        let gen_changed = self.seen_generation.swap(cur_gen, Ordering::AcqRel) != cur_gen;
        let forced = self.force_dirty.swap(false, Ordering::AcqRel);
        if gen_changed || forced {
            self.last_check_ms.store(now_ms, Ordering::Release);
            return true;
        }
        let prev = self.last_check_ms.load(Ordering::Acquire);
        if now_ms.saturating_sub(prev) >= ROUTE_SAFETY_POLL_MS {
            self.last_check_ms.store(now_ms, Ordering::Release);
            return true;
        }
        false
    }

    fn mark_dirty(&self) {
        self.force_dirty.store(true, Ordering::Release);
    }
}

struct MacCaptureSession {
    channel: InputChannel,
    stream: Option<cpal::Stream>,
    worker: Option<JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    failure: Arc<StreamFailure>,
    sample_rate: u32,
    device_id: Option<String>,
    follows_default: bool,
    route_observer: Option<RouteObserver>,
    device_name: String,
}

impl MacCaptureSession {
    fn finish(&mut self) -> Result<()> {
        let mut result = Ok(());
        drop(self.route_observer.take());
        if let Some(stream) = self.stream.take() {
            if let Err(e) = stream.pause() {
                tracing::debug!("pausing the microphone stream: {e}");
            }
            // Dropping the stream closes the device; no callback runs after.
            drop(stream);
        }
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            result = Err(Error::Internal("microphone worker panicked".into()));
        }
        if let Some(message) = self.failure.message() {
            return Err(Error::Internal(message));
        }
        result
    }
}

impl CaptureSession for MacCaptureSession {
    fn input_uid(&self) -> Option<&str> {
        self.device_id.as_deref()?.strip_prefix("coreaudio:")
    }

    fn input_channel(&self) -> InputChannel {
        self.channel
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn device_name(&self) -> Option<String> {
        Some(self.device_name.clone())
    }

    fn failure(&self) -> Option<String> {
        if let Some(failure) = self.failure.message() {
            return Some(failure);
        }
        if self.follows_default
            && let Some(id) = &self.device_id
        {
            // Skip Core Audio HAL IPC unless a property listener notified us,
            // the low-frequency safety interval elapsed, or listener
            // registration fell back to polling.
            if let Some(observer) = &self.route_observer
                && !observer.should_check()
            {
                return None;
            }
            let current = cpal::default_host().default_input_device();
            let Some(device) =
                current.filter(|d| d.id().is_ok_and(|device_id| device_id.to_string() == *id))
            else {
                let message = "default microphone changed";
                self.failure.record(|| message.into());
                return Some(message.into());
            };
            match device.default_input_config() {
                Ok(config) if config.sample_rate() != self.sample_rate => {
                    let message = "microphone sample rate changed";
                    self.failure.record(|| message.into());
                    return Some(message.into());
                }
                Err(_) => {
                    // Transient HAL reconfiguration error: re-arm so the next
                    // poll retries instead of suppressing rate-change detection.
                    if let Some(observer) = &self.route_observer {
                        observer.mark_dirty();
                    }
                }
                Ok(_) => {}
            }
        }
        None
    }

    fn stop(mut self: Box<Self>) -> Result<()> {
        self.finish()
    }
}

impl Drop for MacCaptureSession {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

/// SPSC blocks: timestamps and samples are published together. The callback
/// writes only atomics into preallocated storage and drops whole blocks on
/// overflow, so a later block keeps its true host time rather than closing a gap.
struct TimedBlock {
    host_ns: AtomicU64,
    start: AtomicUsize,
    frames: AtomicUsize,
}

struct TimedRing {
    samples: Box<[AtomicU32]>,
    blocks: Box<[TimedBlock]>,
    sample_read: AtomicUsize,
    sample_write: AtomicUsize,
    block_read: AtomicUsize,
    block_write: AtomicUsize,
    dropped: AtomicU64,
}

impl TimedRing {
    fn new(capacity: usize) -> Self {
        Self {
            samples: (0..capacity.max(1)).map(|_| AtomicU32::new(0)).collect(),
            blocks: (0..1024)
                .map(|_| TimedBlock {
                    host_ns: AtomicU64::new(0),
                    start: AtomicUsize::new(0),
                    frames: AtomicUsize::new(0),
                })
                .collect(),
            sample_read: AtomicUsize::new(0),
            sample_write: AtomicUsize::new(0),
            block_read: AtomicUsize::new(0),
            block_write: AtomicUsize::new(0),
            dropped: AtomicU64::new(0),
        }
    }

    fn push(&self, frames: usize, host_ns: u64, mut sample: impl FnMut(usize) -> f32) {
        if frames == 0 {
            return;
        }
        let sw = self.sample_write.load(Ordering::Relaxed);
        let bw = self.block_write.load(Ordering::Relaxed);
        if frames
            > self
                .samples
                .len()
                .saturating_sub(sw.wrapping_sub(self.sample_read.load(Ordering::Acquire)))
            || bw.wrapping_sub(self.block_read.load(Ordering::Acquire)) >= self.blocks.len()
        {
            self.dropped.fetch_add(frames as u64, Ordering::Relaxed);
            return;
        }
        for i in 0..frames {
            self.samples[sw.wrapping_add(i) % self.samples.len()]
                .store(sample(i).to_bits(), Ordering::Relaxed);
        }
        let block = &self.blocks[bw % self.blocks.len()];
        block.host_ns.store(host_ns, Ordering::Relaxed);
        block.start.store(sw, Ordering::Relaxed);
        block.frames.store(frames, Ordering::Relaxed);
        self.sample_write
            .store(sw.wrapping_add(frames), Ordering::Relaxed);
        self.block_write
            .store(bw.wrapping_add(1), Ordering::Release);
    }

    fn pop(&self, samples: &mut Vec<f32>) -> Option<u64> {
        let br = self.block_read.load(Ordering::Relaxed);
        if br == self.block_write.load(Ordering::Acquire) {
            return None;
        }
        let block = &self.blocks[br % self.blocks.len()];
        let host = block.host_ns.load(Ordering::Relaxed);
        let start = block.start.load(Ordering::Relaxed);
        let frames = block.frames.load(Ordering::Relaxed);
        samples.clear();
        samples.reserve(frames);
        samples.extend((0..frames).map(|i| {
            f32::from_bits(
                self.samples[start.wrapping_add(i) % self.samples.len()].load(Ordering::Relaxed),
            )
        }));
        self.sample_read
            .store(start.wrapping_add(frames), Ordering::Release);
        self.block_read.store(br.wrapping_add(1), Ordering::Release);
        Some(host)
    }

    fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timed_ring_keeps_callback_boundaries_and_reports_whole_block_drops() {
        let ring = TimedRing::new(4);
        ring.push(3, 100, |i| i as f32);
        ring.push(2, 200, |_| 9.0);
        assert_eq!(ring.dropped(), 2);
        let mut out = Vec::new();
        assert_eq!(ring.pop(&mut out), Some(100));
        assert_eq!(out, [0.0, 1.0, 2.0]);
        ring.push(2, 300, |i| 3.0 + i as f32);
        assert_eq!(ring.pop(&mut out), Some(300));
        assert_eq!(out, [3.0, 4.0]);
        assert_eq!(ring.pop(&mut out), None);
    }

    fn session(failure: Arc<StreamFailure>) -> Box<dyn CaptureSession> {
        Box::new(MacCaptureSession {
            stream: None,
            worker: None,
            stop: Arc::new(AtomicBool::new(false)),
            failure,
            sample_rate: 48_000,
            // A pinned device: no default-device comparison in these tests.
            device_id: None,
            follows_default: false,
            route_observer: None,
            channel: InputChannel::Average,
            device_name: "synthetic".into(),
        })
    }

    #[test]
    fn stream_error_is_reported_even_when_its_message_was_lost() {
        let failure = Arc::new(StreamFailure::default());
        let capture = session(failure.clone());
        assert_eq!(capture.failure(), None);
        {
            // The realtime callback finds the message slot busy.
            let _busy = failure.message.lock().unwrap();
            failure.record(|| unreachable!("no message is built when it cannot be stored"));
        }
        assert_eq!(
            capture.failure().as_deref(),
            Some(StreamFailure::UNDESCRIBED)
        );
        assert!(capture.stop().is_err());

        let failure = Arc::new(StreamFailure::default());
        let capture = session(failure.clone());
        failure.record(|| "device unplugged".into());
        failure.record(|| "a later error".into());
        assert_eq!(capture.failure().as_deref(), Some("device unplugged"));
    }

    #[test]
    fn xrun_is_ignored_while_every_other_stream_error_is_fatal() {
        let failure = Arc::new(StreamFailure::default());
        let capture = session(failure.clone());
        let xrun = cpal::Error::new(cpal::ErrorKind::Xrun);
        failure.record_stream_error(&xrun);
        failure.record_stream_error(&xrun);
        assert_eq!(capture.failure(), None);
        assert_eq!(failure.xruns.load(Ordering::Relaxed), 2);
        assert!(capture.stop().is_ok());

        let fatal_kinds = [
            cpal::ErrorKind::DeviceBusy,
            cpal::ErrorKind::DeviceChanged,
            cpal::ErrorKind::DeviceNotAvailable,
            cpal::ErrorKind::HostUnavailable,
            cpal::ErrorKind::InvalidInput,
            cpal::ErrorKind::PermissionDenied,
            cpal::ErrorKind::RealtimeDenied,
            cpal::ErrorKind::ResourceExhausted,
            cpal::ErrorKind::StreamInvalidated,
            cpal::ErrorKind::UnsupportedConfig,
            cpal::ErrorKind::UnsupportedOperation,
            cpal::ErrorKind::BackendError,
            cpal::ErrorKind::Other,
        ];
        for kind in fatal_kinds {
            let failure = Arc::new(StreamFailure::default());
            let capture = session(failure.clone());
            failure.record_stream_error(&cpal::Error::new(kind));
            assert_eq!(failure.xruns.load(Ordering::Relaxed), 0);
            assert!(capture.failure().is_some(), "{kind:?} must remain fatal");
            assert!(capture.stop().is_err(), "{kind:?} must fail stop");
        }

        // A fatal error after earlier Xruns still ends the session and keeps its message.
        let failure = Arc::new(StreamFailure::default());
        let capture = session(failure.clone());
        failure.record_stream_error(&xrun);
        failure.record_stream_error(&cpal::Error::with_message(
            cpal::ErrorKind::DeviceNotAvailable,
            "microphone unplugged",
        ));
        assert_eq!(failure.xruns.load(Ordering::Relaxed), 1);
        assert_eq!(capture.failure().as_deref(), Some("microphone unplugged"));
        assert!(capture.stop().is_err());
    }

    #[test]
    fn overrun_in_final_drain_is_reported_by_stop() {
        let ring = Arc::new(TimedRing::new(4));
        ring.push(5, 0, |_| 1.);
        let failure = Arc::new(StreamFailure::default());
        let stop = Arc::new(AtomicBool::new(true));
        let worker = spawn_worker(
            ring,
            16_000,
            Box::new(|_| {}),
            stop.clone(),
            failure.clone(),
        )
        .unwrap();
        let mut capture = MacCaptureSession {
            stream: None,
            worker: Some(worker),
            stop,
            failure,
            sample_rate: 16_000,
            device_id: None,
            follows_default: false,
            route_observer: None,
            channel: InputChannel::Average,
            device_name: "synthetic".into(),
        };
        assert!(capture.finish().is_err());
        assert!(capture.failure().unwrap().contains("overrun"));
    }

    #[test]
    fn failed_stream_delivers_captured_audio_then_ends_the_sink() {
        let ring = Arc::new(TimedRing::new(16));
        // SAFETY: converts the current host time to nanoseconds.
        let now_ns = unsafe {
            objc2_core_audio::AudioConvertHostTimeToNanos(crate::tap::current_host_ticks())
        };
        ring.push(4, now_ns, |i| i as f32);
        let failure = Arc::new(StreamFailure::default());
        failure.record(|| "synthetic failure".into());
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = spawn_worker(
            ring,
            16_000,
            Box::new(move |chunk| tx.send(chunk).unwrap()),
            Arc::new(AtomicBool::new(false)),
            failure,
        )
        .unwrap();
        let chunk = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(chunk.samples_mono_f32, [0.0, 1.0, 2.0, 3.0]);
        // The worker returns without a stop request; dropping the sink tells
        // its owner capture ended instead of leaving it waiting silently.
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        ));
        worker.join().unwrap();
    }

    #[test]
    #[ignore = "enumerates this Mac's audio hardware"]
    fn devices_lists_without_error() {
        // May be empty on machines without an input device.
        let devices = MacMicCapture.devices().unwrap();
        for d in &devices {
            assert!(!d.id.is_empty());
        }
        assert!(devices.iter().filter(|d| d.is_default).count() <= 1);
    }

    #[test]
    #[ignore = "needs a microphone and permission to use it"]
    fn captures_two_seconds() {
        let (tx, rx) = std::sync::mpsc::channel();
        let session = MacMicCapture
            .start(None, Box::new(move |c| tx.send(c).unwrap()))
            .unwrap();
        let rate = session.sample_rate();
        std::thread::sleep(Duration::from_secs(2));
        session.stop().unwrap();
        let chunks: Vec<MicChunk> = rx.iter().collect();
        let total: usize = chunks.iter().map(|c| c.samples_mono_f32.len()).sum();
        assert!(chunks.iter().all(|c| c.sample_rate == rate));
        let expected = rate as usize * 2;
        assert!(
            total > expected * 8 / 10 && total < expected * 12 / 10,
            "{total} samples at {rate} Hz"
        );
        let peak = chunks.iter().map(|c| c.level_peak).fold(0.0f32, f32::max);
        eprintln!("captured {total} samples at {rate} Hz, peak {peak}");
    }
}
