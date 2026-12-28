use crate::timed::{HostClock, TimedRing};
use broscribe_platform::capture::XrunThrottle;
use broscribe_platform::devices::collect_devices;
use broscribe_platform::{
    AudioDevice, CaptureSession, Error, InputChannel, MicCapture, MicChunk, MicInput, MicOptions,
    MicSink, MicUsageMonitor, MicUser, Result, SystemAudioCapture,
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::Duration,
};
use windows::Win32::System::Com::{CO_MTA_USAGE_COOKIE, CoDecrementMTAUsage, CoIncrementMTAUsage};

pub struct WinMicCapture;
/// Keeps its endpoint enumerator between polls. A new one per poll also starts
/// and ends COM each time when no other thread of the process uses it.
#[derive(Default)]
pub struct WinMicUsageMonitor {
    kept: Mutex<Option<Enumerator>>,
}
#[derive(Default)]
pub struct WinSystemAudioCapture {
    excluded_root: Mutex<Option<u32>>,
}
/// Only a transient buffer underrun/overrun (`Xrun`) is recoverable on the
/// microphone stream; every other CPAL error ends the segment.
fn mic_error_is_fatal(kind: cpal::ErrorKind) -> bool {
    kind != cpal::ErrorKind::Xrun
}

struct State {
    stop: AtomicBool,
    failure: Mutex<Option<String>>,
    xruns: AtomicU64,
}
impl State {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            stop: AtomicBool::new(false),
            failure: Mutex::new(None),
            xruns: AtomicU64::new(0),
        })
    }
    fn fail(&self, e: impl std::fmt::Display) {
        *self.failure.lock().unwrap_or_else(|e| e.into_inner()) = Some(e.to_string());
        self.stop.store(true, Ordering::Release);
    }
    fn record_stream_error(&self, error: &cpal::Error) {
        if mic_error_is_fatal(error.kind()) {
            self.fail(error);
        } else {
            self.xruns.fetch_add(1, Ordering::Relaxed);
        }
    }
}
struct Session {
    channel: InputChannel,
    input_uid: Option<String>,
    state: Arc<State>,
    thread: Option<JoinHandle<()>>,
    rate: u32,
    name: String,
}
impl Session {
    fn finish(&mut self) -> Result<()> {
        self.state.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            t.join()
                .map_err(|_| Error::Internal("capture worker panicked".into()))?;
            if let Some(message) = self.failure() {
                return Err(Error::Internal(message));
            }
        }
        Ok(())
    }
}
impl CaptureSession for Session {
    fn input_uid(&self) -> Option<&str> {
        self.input_uid.as_deref()
    }

    fn input_channel(&self) -> InputChannel {
        self.channel
    }

    fn sample_rate(&self) -> u32 {
        self.rate
    }
    fn device_name(&self) -> Option<String> {
        Some(self.name.clone())
    }
    fn failure(&self) -> Option<String> {
        self.state
            .failure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    fn stop(mut self: Box<Self>) -> Result<()> {
        self.finish()
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}
type Startup = (u32, String, InputChannel, Option<String>);

fn start_worker(
    name: &str,
    run: impl FnOnce(Arc<State>, mpsc::SyncSender<Result<Startup>>) -> Result<()> + Send + 'static,
) -> Result<Box<dyn CaptureSession>> {
    let state = State::new();
    let worker_state = state.clone();
    let (tx, rx) = mpsc::sync_channel(1);
    let thread_name = name.to_owned();
    let thread = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            if let Err(error) = broscribe_platform::ProcessPriority::set_current_thread(
                &crate::native::WinProcessPriority,
                broscribe_platform::PriorityClass::Capture,
            ) {
                broscribe_platform::tracing::warn!(
                    thread = %thread_name,
                    %error,
                    "capture worker priority unavailable"
                );
            }
            if let Err(e) = run(worker_state.clone(), tx.clone()) {
                worker_state.fail(&e);
                let _ = tx.try_send(Err(e));
            }
        })?;
    match rx.recv() {
        Ok(Ok((rate, name, channel, input_uid))) => Ok(Box::new(Session {
            input_uid,
            channel,
            state,
            thread: Some(thread),
            rate,
            name,
        })),
        result => {
            state.stop.store(true, Ordering::Release);
            let _ = thread.join();
            Err(match result {
                Ok(Err(e)) => e,
                _ => Error::Internal("capture worker ended before startup".into()),
            })
        }
    }
}
fn device_name(d: &cpal::Device) -> String {
    d.description()
        .map(|d| d.name().to_owned())
        .unwrap_or_else(|_| "Microphone".into())
}
impl MicCapture for WinMicCapture {
    /// Every input through the shared collector: a device whose identifier
    /// cannot be read is left out (logged by position) rather than failing the
    /// list, so a pinned microphone beside it stays selectable; only a listing
    /// where no device is readable fails. Formats are optional facts: a device
    /// whose formats cannot be read right now is listed without them.
    fn devices(&self) -> Result<Vec<AudioDevice>> {
        let host = cpal::default_host();
        let default = host.default_input_device().and_then(|d| d.id().ok());
        let listed = host
            .input_devices()
            .map_err(|e| crate::error("listing microphones", e))?;
        collect_devices("microphones", listed, |d| -> Result<_> {
            let id = d
                .id()
                .map_err(|e| crate::error("microphone identifier", e))?;
            let mut rates = Vec::new();
            for range in d.supported_input_configs().into_iter().flatten() {
                rates.extend([range.min_sample_rate(), range.max_sample_rate()]);
                for rate in [16000, 24000, 44100, 48000, 96000] {
                    if rate >= range.min_sample_rate() && rate <= range.max_sample_rate() {
                        rates.push(rate);
                    }
                }
            }
            rates.sort_unstable();
            rates.dedup();
            Ok(Some(AudioDevice {
                id: id.to_string(),
                name: device_name(&d),
                is_default: default.as_ref() == Some(&id),
                input_channels: d
                    .default_input_config()
                    .ok()
                    .and_then(|f| std::num::NonZeroU16::new(f.channels())),
                sample_rates: rates,
            }))
        })
    }
    fn start(&self, device: Option<&str>, sink: MicSink) -> Result<Box<dyn CaptureSession>> {
        self.start_with_options(device, sink, MicOptions::default())
    }

    fn start_with_options(
        &self,
        device: Option<&str>,
        mut sink: MicSink,
        options: MicOptions,
    ) -> Result<Box<dyn CaptureSession>> {
        let selected = device.map(str::to_owned);
        start_worker("broscribe-wasapi-mic", move |state, ready| {
            let _com = crate::Com::new()?;
            let host = cpal::default_host();
            let follows_default = selected.is_none();
            let device = if let Some(id) = selected.as_deref() {
                host.input_devices()
                    .map_err(|e| crate::error("listing microphones", e))?
                    .find(|d| d.id().is_ok_and(|v| v.to_string() == id))
            } else {
                host.default_input_device()
            }
            .ok_or_else(|| Error::NotFound("microphone".into()))?;
            let default_id = follows_default.then(|| device.id().ok()).flatten();
            // WASAPI can resolve a different default between id() and activation.
            // Bind the endpoint before using its preference, or mix the default.
            let (device, opened) = if let Some(id) = &default_id
                && (options.identify_input
                    || (!options.channels.is_empty()
                        && options.channels.contains_key(&id.to_string())))
                && let Some(endpoint) = host.device_by_id(id)
            {
                (endpoint, Some(id.to_string()))
            } else {
                (device, selected)
            };
            let mut last_check = std::time::Instant::now();
            let supported = device
                .default_input_config()
                .map_err(|e| microphone_error("default microphone format", e))?;
            let config: cpal::StreamConfig = supported.into();
            let rate = config.sample_rate;
            let input = options.prepare(opened.as_deref(), config.channels, rate)?;
            let channel = input.channel;
            let ring = Arc::new(TimedRing::new());
            let clock = HostClock::new()?;
            macro_rules! stream {
                ($t:ty) => {
                    mic_stream::<$t>(&device, &config, ring.clone(), state.clone(), input, clock)?
                };
            }
            let stream = match supported.sample_format() {
                cpal::SampleFormat::I8 => stream!(i8),
                cpal::SampleFormat::I16 => stream!(i16),
                cpal::SampleFormat::I24 => stream!(cpal::I24),
                cpal::SampleFormat::I32 => stream!(i32),
                cpal::SampleFormat::I64 => stream!(i64),
                cpal::SampleFormat::U8 => stream!(u8),
                cpal::SampleFormat::U16 => stream!(u16),
                cpal::SampleFormat::U24 => stream!(cpal::U24),
                cpal::SampleFormat::U32 => stream!(u32),
                cpal::SampleFormat::U64 => stream!(u64),
                cpal::SampleFormat::F32 => stream!(f32),
                cpal::SampleFormat::F64 => stream!(f64),
                format => {
                    return Err(Error::Unsupported(format!(
                        "microphone sample representation {format:?}"
                    )));
                }
            };
            stream
                .play()
                .map_err(|e| crate::error("starting microphone", e))?;
            ready
                .send(Ok((rate, device_name(&device), channel, opened)))
                .map_err(|e| crate::error("capture startup", e))?;
            let mut input_changed = false;
            let mut xrun_log = XrunThrottle::default();
            while !state.stop.load(Ordering::Acquire) {
                if let Some(initial) = &default_id
                    && last_check.elapsed() >= Duration::from_secs(1)
                {
                    last_check = std::time::Instant::now();
                    if host
                        .default_input_device()
                        .and_then(|d| d.id().ok())
                        .as_ref()
                        != Some(initial)
                    {
                        input_changed = true;
                        break;
                    }
                }
                xrun_log.log(&state.xruns, false);
                if ring.dropped() != 0 {
                    break;
                }
                // Recheck stop and overruns between blocks even if the sink
                // is slower than the live producer and the ring never empties.
                let mut samples = Vec::new();
                if let Some(time) = ring.pop(&mut samples) {
                    let mut chunk = MicChunk::new(samples, rate);
                    chunk.host_time = clock.instant(time);
                    sink(chunk);
                } else {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            drop(stream);
            xrun_log.log(&state.xruns, true);
            let mut tail = Vec::new();
            while let Some(time) = ring.pop(&mut tail) {
                let mut chunk = MicChunk::new(std::mem::take(&mut tail), rate);
                chunk.host_time = clock.instant(time);
                sink(chunk);
            }
            if ring.dropped() != 0 {
                return Err(Error::Internal("microphone delivery overrun".into()));
            }
            if input_changed {
                return Err(Error::Internal("default microphone changed".into()));
            }
            Ok(())
        })
    }
}
fn mic_stream<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    ring: Arc<TimedRing>,
    state: Arc<State>,
    input: MicInput,
    clock: HostClock,
) -> Result<cpal::Stream>
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    let channels = usize::from(config.channels);
    let rate = config.sample_rate;
    let MicInput { channel, mut meter } = input;
    device
        .build_input_stream(
            *config,
            move |data: &[T], info: &cpal::InputCallbackInfo| {
                let time =
                    (info.timestamp().capture.as_nanos() / 100).min(u128::from(u64::MAX)) as u64;
                if let Some(meter) = &mut meter {
                    meter.observe(
                        data,
                        clock.instant(time),
                        <f32 as cpal::FromSample<T>>::from_sample_,
                    );
                }
                ring.push(data.len() / channels, time, rate, |frame| {
                    channel.mono(
                        &data[frame * channels..(frame + 1) * channels],
                        <f32 as cpal::FromSample<T>>::from_sample_,
                        |sum| sum / channels as f32,
                    )
                });
            },
            move |e: cpal::Error| state.record_stream_error(&e),
            None,
        )
        .map_err(|e| microphone_error("building microphone stream", e))
}

fn microphone_error(operation: &'static str, error: cpal::Error) -> Error {
    if error.kind() == cpal::ErrorKind::PermissionDenied {
        Error::Service {
            code: "microphone_privacy",
            message: "Windows denied microphone access".into(),
        }
    } else {
        crate::error(operation, error)
    }
}
impl SystemAudioCapture for WinSystemAudioCapture {
    fn set_excluded_pids(&self, pids: &[u32]) -> Result<()> {
        let mut roots = vec![std::process::id()];
        roots.extend_from_slice(pids);
        roots.sort_unstable();
        roots.dedup();
        // A process-loopback activation excludes one process tree, not a union.
        // Require an actual helper root rather than excluding an unrelated app.
        let table = process_table();
        let root = roots
            .iter()
            .copied()
            .find(|root| roots.iter().all(|pid| descendant(&table, *pid, *root)))
            .ok_or_else(|| {
                Error::InvalidInput(
                    "WASAPI exclusions must belong to one BroScribe helper process tree".into(),
                )
            })?;
        *self.excluded_root.lock().unwrap_or_else(|e| e.into_inner()) = Some(root);
        Ok(())
    }
    fn start(&self, mut sink: MicSink) -> Result<Box<dyn CaptureSession>> {
        let root = self
            .excluded_root
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unwrap_or_else(std::process::id);
        start_worker("broscribe-process-loopback", move |state, ready| {
            let _com = crate::Com::new()?;
            let mut client = wasapi::AudioClient::new_application_loopback_client(root, false)
                .map_err(|e| {
                    crate::error("WASAPI process loopback (Windows build 20348+ required)", e)
                })?;
            let rate = 48000;
            let format =
                wasapi::WaveFormat::new(32, 32, wasapi::SampleType::Float, rate as usize, 2, None);
            client
                .initialize_client(
                    &format,
                    wasapi::Direction::Capture,
                    wasapi::StreamMode::EventsShared {
                        autoconvert: true,
                        buffer_duration_hns: 0,
                    },
                    None,
                )
                .map_err(|e| crate::error("initializing process loopback", e))?;
            let event = client
                .set_get_eventhandle()
                .map_err(|e| crate::error("loopback event handle", e))?;
            let capture = client
                .get_audiocaptureclient()
                .map_err(|e| crate::error("process capture client", e))?;
            let mut bytes = vec![0u8; 64 * 1024];
            let clock = HostClock::new()?;
            let mut seen = false;
            client
                .start_stream()
                .map_err(|e| crate::error("starting loopback", e))?;
            ready
                .send(Ok((
                    rate,
                    "WASAPI system output (helper tree excluded)".into(),
                    InputChannel::Average,
                    None,
                )))
                .map_err(|e| crate::error("loopback startup", e))?;
            let mut drain = || -> Result<()> {
                loop {
                    let frames = capture
                        .get_next_packet_size()
                        .map_err(|e| crate::error("loopback packet", e))?
                        .unwrap_or(0);
                    if frames == 0 {
                        break;
                    }
                    let needed = frames as usize * 8;
                    if bytes.len() < needed {
                        bytes.resize(needed, 0);
                    }
                    let (frames, info) = capture
                        .read_from_device(&mut bytes)
                        .map_err(|e| crate::error("reading process loopback", e))?;
                    if info.flags.data_discontinuity && seen {
                        return Err(Error::Internal(
                            "WASAPI discontinuity; restarting audio segment".into(),
                        ));
                    }
                    let mono: Vec<f32> = bytes[..frames as usize * 8]
                        .as_chunks::<8>()
                        .0
                        .iter()
                        .map(|b| {
                            (f32::from_le_bytes(b[..4].try_into().expect("four bytes"))
                                + f32::from_le_bytes(b[4..].try_into().expect("four bytes")))
                                * 0.5
                        })
                        .collect();
                    let mut chunk = MicChunk::new(mono, rate);
                    chunk.host_time = if info.flags.timestamp_error {
                        None
                    } else {
                        clock.instant(info.timestamp)
                    };
                    sink(chunk);
                    seen = true;
                }
                Ok(())
            };
            let result = (|| {
                while !state.stop.load(Ordering::Acquire) {
                    drain()?;
                    if let Err(e) = event.wait_for_event(100)
                        && !matches!(e, wasapi::WasapiError::EventTimeout)
                    {
                        return Err(crate::error("waiting for process loopback", e));
                    }
                }
                Ok(())
            })();
            client
                .stop_stream()
                .map_err(|e| crate::error("stopping loopback", e))?;
            // Stop freezes the capture buffer. Include packets that arrived
            // while waiting for the last event without extending the segment.
            result?;
            drain()
        })
    }
}
fn descendant(
    table: &std::collections::HashMap<u32, crate::process_tree::Process>,
    mut pid: u32,
    root: u32,
) -> bool {
    for _ in 0..=table.len() {
        if pid == root {
            return true;
        }
        let Some(process) = table.get(&pid) else {
            return false;
        };
        if process.parent == pid {
            return false;
        }
        pid = process.parent;
    }
    false
}
/// Keeps the multithreaded apartment alive without a thread in it.
struct Apartment(CO_MTA_USAGE_COOKIE);
impl Apartment {
    fn new() -> Result<Self> {
        // SAFETY: takes no pointer; the cookie is given back once, on drop.
        unsafe { CoIncrementMTAUsage() }
            .map(Self)
            .map_err(|e| crate::error("keeping COM for the audio endpoints", e))
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: the cookie of this value's own increment.
        let _ = unsafe { CoDecrementMTAUsage(self.0) };
    }
}
/// An endpoint enumerator and, dropped after it, the apartment it lives in.
struct Enumerator {
    endpoints: wasapi::DeviceEnumerator,
    _apartment: Apartment,
}
// SAFETY: `mic_users` keeps and calls it only on threads of the multithreaded
// apartment, which may all use it, and `Apartment` keeps that apartment alive
// until the enumerator is released.
unsafe impl Send for Enumerator {}
impl Enumerator {
    fn new() -> Result<Self> {
        Ok(Self {
            _apartment: Apartment::new()?,
            endpoints: wasapi::DeviceEnumerator::new()
                .map_err(|e| crate::error("audio endpoint enumerator", e))?,
        })
    }

    /// The processes with an active session on a capture endpoint; `None`
    /// when there is no such endpoint. Any failed read fails the scan.
    fn users(&self) -> Result<Option<Vec<MicUser>>> {
        let devices = self
            .endpoints
            .get_device_collection(wasapi::Direction::Capture)
            .map_err(|e| crate::error("capture endpoints", e))?;
        let count = devices
            .get_nbr_devices()
            .map_err(|e| crate::error("capture endpoint count", e))?;
        let mut users = std::collections::BTreeMap::new();
        for i in 0..count {
            let device = devices
                .get_device_at_index(i)
                .map_err(|e| crate::error("capture endpoint", e))?;
            let sessions = device
                .get_iaudiosessionmanager()
                .and_then(|m| m.get_audiosessionenumerator())
                .map_err(|e| crate::error("IAudioSessionManager2", e))?;
            for j in 0..sessions
                .get_count()
                .map_err(|e| crate::error("audio sessions", e))?
            {
                let session = sessions
                    .get_session(j)
                    .map_err(|e| crate::error("audio session", e))?;
                if session
                    .get_state()
                    .map_err(|e| crate::error("audio session state", e))?
                    != wasapi::SessionState::Active
                {
                    continue;
                }
                let pid = session
                    .get_process_id()
                    .map_err(|e| crate::error("microphone process", e))?;
                if pid == 0 {
                    continue;
                }
                users.insert(
                    pid,
                    MicUser {
                        pid,
                        bundle_id: crate::native::process_path(pid)
                            .and_then(|p| crate::native::app_identity(&p)),
                        ..Default::default()
                    },
                );
            }
        }
        Ok((count > 0).then(|| users.into_values().collect()))
    }
}
impl MicUsageMonitor for WinMicUsageMonitor {
    fn mic_users(&self) -> Result<Vec<MicUser>> {
        let com = crate::Com::new()?;
        let in_apartment = com.0;
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        // A kept enumerator is believed only when it lists an endpoint and
        // every read succeeds. Anything else is asked again of a new one, so
        // a restarted audio service never reads as "nobody". A new one that
        // lists no endpoint does: "unknown" would keep an automatic recording
        // running for ever on a PC without a microphone.
        let reused = in_apartment.then(|| kept.take()).flatten();
        let reused = reused.and_then(|e| e.users().ok()?.map(|users| (e, users)));
        let mut users = match reused {
            Some((enumerator, users)) => {
                *kept = Some(enumerator);
                users
            }
            None => {
                let enumerator = Enumerator::new()?;
                let users = enumerator.users()?;
                if in_apartment && users.is_some() {
                    *kept = Some(enumerator);
                }
                users.unwrap_or_default()
            }
        };
        drop(kept);
        attribute_helpers(&mut users);
        Ok(users)
    }
}

/// Points windowless audio helpers (Chromium's audio service, WebView2) at
/// the process owning the app's windows, the one UI Automation reads.
fn attribute_helpers(users: &mut [MicUser]) {
    if users.is_empty() {
        return;
    }
    let owners: std::collections::HashSet<u32> = crate::ui::top_windows(None)
        .map(|windows| windows.into_iter().map(|(_, pid)| pid).collect())
        .unwrap_or_default();
    if users.iter().all(|user| owners.contains(&user.pid)) {
        return;
    }
    let table = process_table();
    let parent_valid = |child: u32, parent: u32| match (created_at(child), created_at(parent)) {
        (Some(child), Some(parent)) => parent <= child,
        _ => true,
    };
    for user in users {
        if let Some((pid, exe)) = crate::process_tree::responsible_process(
            user.pid,
            &table,
            |pid| owners.contains(&pid),
            parent_valid,
        ) {
            user.responsible_pid = Some(pid);
            user.responsible_bundle_id = Some(exe);
        }
    }
}

/// Parent and executable name of every process.
fn process_table() -> std::collections::HashMap<u32, crate::process_tree::Process> {
    use windows::Win32::System::Diagnostics::ToolHelp::*;
    let mut table = std::collections::HashMap::new();
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return table;
        };
        let snapshot = crate::native::OwnedHandle(snapshot);
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snapshot.0, &mut entry).is_ok() {
            loop {
                let name = &entry.szExeFile;
                let len = name.iter().position(|c| *c == 0).unwrap_or(name.len());
                table.insert(
                    entry.th32ProcessID,
                    crate::process_tree::Process {
                        parent: entry.th32ParentProcessID,
                        exe: String::from_utf16_lossy(&name[..len]),
                    },
                );
                if Process32NextW(snapshot.0, &mut entry).is_err() {
                    break;
                }
            }
        }
    }
    table
}

/// Creation time (FILETIME ticks) of a running process.
fn created_at(pid: u32) -> Option<u64> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let handle = crate::native::OwnedHandle(
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?,
        );
        let (mut created, mut exited, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        GetProcessTimes(handle.0, &mut created, &mut exited, &mut kernel, &mut user).ok()?;
        Some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn loopback_exclusions_require_a_path_to_the_root() {
        let process = |parent| crate::process_tree::Process {
            parent,
            exe: String::new(),
        };
        let table = std::collections::HashMap::from([
            (1, process(2)),
            (2, process(3)),
            (4, process(5)),
            (5, process(4)),
        ]);
        assert!(descendant(&table, 1, 3));
        assert!(!descendant(&table, 1, 4));
        assert!(!descendant(&table, 4, 3));
        let empty = std::collections::HashMap::new();
        assert!(descendant(&empty, 1, 1));
        assert!(!descendant(&empty, 1, 2));
    }

    #[test]
    fn microphone_privacy_refusal_survives_worker_startup() {
        let result = start_worker("test-mic", |_, _| {
            Err(microphone_error(
                "building microphone stream",
                cpal::Error::new(cpal::ErrorKind::PermissionDenied),
            ))
        });
        assert!(matches!(
            result,
            Err(Error::Service {
                code: "microphone_privacy",
                ..
            })
        ));
    }

    #[test]
    fn xrun_is_ignored_while_every_other_stream_error_is_fatal() {
        let state = State::new();
        let xrun = cpal::Error::new(cpal::ErrorKind::Xrun);
        state.record_stream_error(&xrun);
        state.record_stream_error(&xrun);
        assert!(!state.stop.load(Ordering::Acquire));
        assert_eq!(state.xruns.load(Ordering::Relaxed), 2);
        assert_eq!(state.failure.lock().unwrap().as_deref(), None);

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
            let state = State::new();
            state.record_stream_error(&cpal::Error::new(kind));
            assert!(
                state.stop.load(Ordering::Acquire),
                "{kind:?} must stop stream"
            );
            assert_eq!(state.xruns.load(Ordering::Relaxed), 0);
            assert!(
                state.failure.lock().unwrap().is_some(),
                "{kind:?} must record failure"
            );
        }

        // A fatal error after earlier Xruns still stops and records the failure.
        state.record_stream_error(&cpal::Error::with_message(
            cpal::ErrorKind::DeviceNotAvailable,
            "microphone unplugged",
        ));
        assert!(state.stop.load(Ordering::Acquire));
        assert_eq!(state.xruns.load(Ordering::Relaxed), 2);
        assert_eq!(
            state.failure.lock().unwrap().as_deref(),
            Some("microphone unplugged")
        );
    }

    /// Prints counts and times only. Each scan runs on a thread of its own, as
    /// the daemon's polls may, and the new enumerators run first: a kept one
    /// also spares the others the loading.
    #[test]
    #[ignore = "reads this PC's audio sessions"]
    fn a_kept_enumerator_agrees_with_new_ones() {
        let scan = |monitor: &WinMicUsageMonitor| {
            let start = Instant::now();
            let users = std::thread::scope(|s| s.spawn(|| monitor.mic_users()).join().unwrap());
            (users.unwrap().len(), start.elapsed())
        };
        let new: Vec<_> = (0..20)
            .map(|_| scan(&WinMicUsageMonitor::default()))
            .collect();
        let monitor = WinMicUsageMonitor::default();
        let kept: Vec<_> = (0..20).map(|_| scan(&monitor)).collect();
        println!("(users, time) per scan\nnew:  {new:?}\nkept: {kept:?}");
        assert!(monitor.kept.lock().unwrap().is_some());
        assert_eq!(new[19].0, kept[19].0);
    }
}
