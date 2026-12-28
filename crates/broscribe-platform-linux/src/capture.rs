#[path = "dictation/mute.rs"]
mod mute;
pub use mute::LinuxSystemAudioMuter;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::audio_ring::{
    CAPACITY, ClockAnchor, Mixer, RATE, TimedRing, deliver_timed, scaled_ticks,
};
use crate::default_nodes::DefaultNodes;
use crate::mic_watch::MicWatch;
use crate::pipewire_error::{
    ActiveNegotiations, CLOCK_MONITOR, FormatUpdate, NegotiatedAudioFormat, RetiredProxies,
    TargetIdentity, classify_negotiated_format, is_bound_sink_class, mic_error_is_fatal,
    node_matches_target, note_core_error, reaped_monitors, select_target_identity, stale_monitors,
    startup_ready,
};
use broscribe_platform::devices::{collect_devices, default_device_id, lists_device};
use broscribe_platform::{
    AudioDevice, CaptureSession, DeviceDetails, DeviceInfo, DeviceTransport, Error, InputChannel,
    MicCapture, MicInput, MicOptions, MicSink, MicUsageMonitor, MicUser, Result,
    SystemAudioCapture,
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use pipewire as pw;
use pw::client::ClientChangeMask;
use pw::properties::properties;
use pw::proxy::ProxyT as _;
use pw::spa;

const TICK: Duration = Duration::from_millis(10);
type Failure = Arc<Mutex<Option<String>>>;
fn fail(failure: &Failure, message: impl Into<String>) {
    let mut slot = failure.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        *slot = Some(message.into());
    }
}

struct Session {
    channel: InputChannel,
    input_uid: Option<String>,
    rate: u32,
    name: String,
    stop: Arc<AtomicBool>,
    failure: Failure,
    thread: Option<JoinHandle<()>>,
}
impl Session {
    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            fail(&self.failure, "audio capture worker panicked");
        }
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.shutdown();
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
        self.failure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    fn stop(mut self: Box<Self>) -> Result<()> {
        self.shutdown();
        match self.failure() {
            Some(message) => Err(crate::platform_error("capturing audio", message)),
            None => Ok(()),
        }
    }
}

fn host() -> cpal::Host {
    cpal::host_from_id(cpal::HostId::PipeWire).unwrap_or_else(|_| cpal::default_host())
}
/// Identifiers of the default microphone and output. cpal's PipeWire defaults
/// are constant stand-ins, so the real nodes come from PipeWire's metadata;
/// without it cpal's answer stands.
fn default_ids(host: &cpal::Host) -> (Option<String>, Option<String>) {
    let id = |device: Option<cpal::Device>| Some(device?.id().ok()?.to_string());
    let input = id(host.default_input_device());
    let output = id(host.default_output_device());
    if host.id() != cpal::HostId::PipeWire {
        return (input, output);
    }
    let nodes = read_graph(|graph| graph.defaults.borrow().clone()).unwrap_or_default();
    let listed: Vec<String> = host
        .devices()
        .into_iter()
        .flatten()
        .filter_map(|device| id(Some(device)))
        .collect();
    (
        default_device_id(&listed, nodes.source.as_deref(), input),
        default_device_id(&listed, nodes.sink.as_deref(), output),
    )
}

fn sample_rates(ranges: impl Iterator<Item = cpal::SupportedStreamConfigRange>) -> Vec<u32> {
    let mut rates = BTreeSet::new();
    for range in ranges {
        rates.insert(range.min_sample_rate());
        rates.insert(range.max_sample_rate());
        for rate in [8000, 16000, 24000, 32000, 44100, 48000, 96000] {
            if range.contains_rate(rate) {
                rates.insert(rate);
            }
        }
    }
    rates.into_iter().collect()
}

#[derive(Default)]
pub struct LinuxMicCapture;
impl MicCapture for LinuxMicCapture {
    /// Every input through the shared collector: a device whose identifier
    /// cannot be read is left out (logged by position) rather than failing the
    /// list, so a pinned microphone beside it stays selectable; only a listing
    /// where no device is readable fails. Formats are optional facts: a device
    /// whose formats cannot be read right now is listed without them.
    fn devices(&self) -> Result<Vec<AudioDevice>> {
        let host = host();
        let (default, _) = default_ids(&host);
        let listed = host
            .input_devices()
            .map_err(|e| crate::platform_error("listing Linux microphones", e))?;
        collect_devices("microphones", listed, |device| -> Result<_> {
            let id = device
                .id()
                .map_err(|e| crate::platform_error("reading microphone id", e))?;
            if id == cpal::DeviceId::new(cpal::HostId::Alsa, "null") {
                return Ok(None);
            }
            let id = id.to_string();
            let is_default = default.as_ref() == Some(&id);
            if !lists_device(&id, is_default) {
                return Ok(None);
            }
            let sample_rates = sample_rates(device.supported_input_configs().into_iter().flatten());
            Ok(Some(AudioDevice {
                is_default,
                id,
                name: device.to_string(),
                input_channels: device
                    .default_input_config()
                    .ok()
                    .and_then(|f| std::num::NonZeroU16::new(f.channels())),
                sample_rates,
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
        let device_id = device.map(str::to_owned);
        let stop = Arc::new(AtomicBool::new(false));
        let failure = Arc::new(Mutex::new(None));
        let thread_stop = stop.clone();
        let thread_failure = failure.clone();
        let (ready, started) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new().name("broscribe-mic-delivery".into()).spawn(move || {
            let meter_clock = options.meter.as_ref().map(|_| Arc::new(OnceLock::new()));
            let setup = (|| -> Result<_> {
                let parsed_id = device_id
                    .as_deref()
                    .map(|id| {
                        id.parse::<cpal::DeviceId>()
                            .map_err(|e| crate::platform_error("parsing microphone id", e))
                    })
                    .transpose()?;
                let host = match parsed_id.as_ref() {
                    Some(id) => cpal::host_from_id(id.host())
                        .map_err(|e| crate::platform_error("opening microphone host", e))?,
                    None => host(),
                };
                let device = match parsed_id.as_ref() {
                    Some(id) => host
                        .device_by_id(id)
                        .ok_or_else(|| Error::NotFound("selected microphone".into()))?,
                    None => host
                        .default_input_device()
                        .ok_or_else(|| Error::NotFound("default microphone".into()))?,
                };
                let format = device.default_input_config().map_err(|e| crate::platform_error("reading microphone format", e))?;
                let rate = format.sample_rate();
                let opened = device.id().ok().map(|id| id.to_string());
                // Keep the CPAL alias for channel selection: its stream is a mix.
                // For calibration, verify the route even for a named target.
                let target = opened.as_deref().filter(|_| options.identify_input)
                    .and_then(|id| id.strip_prefix("pipewire:"));
                let observer = target.and_then(SourceWatch::open);
                let input = options.prepare(opened.as_deref(), format.channels(), rate)?;
                let channel = input.channel;
                let ring = Arc::new(TimedRing::new((rate as usize).saturating_mul(2)));
                let failed = Arc::new(AtomicBool::new(false));
                macro_rules! stream {
                    ($t:ty) => {
                        mic_stream::<$t>(&device, format.config(), ring.clone(), failed.clone(), input, meter_clock.clone())
                    };
                }
                let stream = match format.sample_format() {
                    cpal::SampleFormat::F32 => stream!(f32),
                    cpal::SampleFormat::F64 => stream!(f64),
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
                    other => return Err(Error::Unsupported(format!("CPAL microphone sample format {other}"))),
                }?;
                // Calibrate before the first callback. The short check uses the
                // same stream clock for channel peaks and delivered mono blocks.
                if let Some(clock) = &meter_clock {
                    let _ = clock.set(ClockAnchor::new(stream.now().as_nanos() as i128, Instant::now()));
                }
                stream.play().map_err(|e| crate::platform_error("starting microphone", e))?;
                let uid = if target.is_some() {
                    observer.and_then(|watch| watch.confirm(&ring, &failed))
                } else {
                    opened
                };
                Ok((stream, ring, failed, rate, device.to_string(), channel, uid))
            })();
            let (stream, ring, failed, rate, name, channel, opened) = match setup { Ok(s) => s, Err(e) => { let _ = ready.send(Err(e)); return; } };
            if ready.send(Ok((rate, name, channel, opened))).is_err() { return; }
            // CPAL stamps each block with its capture instant on the stream's
            // own clock; pairing that clock with `Instant` on every pass maps
            // the stamps onto the recorder's timeline. Delivery time (worker
            // scheduling, stalls) never enters the timestamps.
            let anchor = |stream: &cpal::Stream| {
                meter_clock.as_ref().and_then(|c| c.get()).copied().unwrap_or_else(|| ClockAnchor::new(stream.now().as_nanos() as i128, Instant::now()))
            };
            let mut clock = anchor(&stream);
            // cpal's PipeWire stream reports a changed default itself (`failed`).
            while !thread_stop.load(Ordering::Acquire) && !failed.load(Ordering::Acquire) {
                clock = anchor(&stream);
                if let Err(error) = deliver_timed(&ring, rate, clock, &mut sink) {
                    fail(&thread_failure, error.to_string());
                    break;
                }
                if ring.dropped() != 0 { fail(&thread_failure, "microphone delivery overrun; capture stopped rather than losing audio silently"); break; }
                std::thread::sleep(TICK);
            }
            drop(stream); // stop the producer before the final drain
            if failed.load(Ordering::Acquire) { fail(&thread_failure, "microphone stream failed or device/format was lost"); }
            if let Err(error) = deliver_timed(&ring, rate, clock, &mut sink) {
                fail(&thread_failure, error.to_string());
            }
            if ring.dropped() != 0 {
                fail(&thread_failure, "microphone delivery overrun");
            }
        })?;
        match started.recv() {
            Ok(Ok((rate, name, channel, input_uid))) => Ok(Box::new(Session {
                input_uid,
                channel,
                rate,
                name,
                stop,
                failure,
                thread: Some(thread),
            })),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(e) => {
                let _ = thread.join();
                Err(crate::platform_error("starting microphone worker", e))
            }
        }
    }
}
fn mic_stream<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    ring: Arc<TimedRing>,
    failed: Arc<AtomicBool>,
    input: MicInput,
    clock: Option<Arc<OnceLock<ClockAnchor>>>,
) -> Result<cpal::Stream>
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    let channels = config.channels as usize;
    let channel = input.channel;
    let mut meter = input.meter.zip(clock);
    device
        .build_input_stream::<T, _, _>(
            config,
            move |data: &[T], info: &cpal::InputCallbackInfo| {
                let captured = info
                    .timestamp()
                    .capture
                    .as_nanos()
                    .min(u128::from(u64::MAX)) as u64;
                if let Some((meter, clock)) = &mut meter {
                    let at = clock.get().and_then(|c| c.instant_at(i128::from(captured)));
                    meter.observe(data, at, <f32 as cpal::FromSample<T>>::from_sample_);
                }
                ring.push(0, captured, data.len() / channels, |frame| {
                    channel.mono(
                        &data[frame * channels..(frame + 1) * channels],
                        <f32 as cpal::FromSample<T>>::from_sample_,
                        |sum| sum / channels as f32,
                    )
                });
            },
            move |error| {
                if mic_error_is_fatal(matches!(error.kind(), cpal::ErrorKind::Xrun)) {
                    failed.store(true, Ordering::Release);
                }
            },
            None,
        )
        .map_err(|e| crate::platform_error("building microphone stream", e))
}

#[derive(Default)]
pub struct LinuxDeviceInfo;
impl DeviceInfo for LinuxDeviceInfo {
    /// Every device through the shared collector: one whose identifier or
    /// description cannot be read is left out (logged by position) rather than
    /// failing the list; only a listing where no device is readable fails.
    fn devices(&self) -> Result<Vec<DeviceDetails>> {
        let host = host();
        let (input, output) = default_ids(&host);
        let listed = host
            .devices()
            .map_err(|e| crate::platform_error("listing audio devices", e))?;
        collect_devices("audio devices", listed, |device| -> Result<_> {
            let id = device
                .id()
                .map_err(|e| crate::platform_error("reading audio device id", e))?
                .to_string();
            let is_default_input = input.as_ref() == Some(&id);
            let is_default_output = output.as_ref() == Some(&id);
            if !lists_device(&id, is_default_input || is_default_output) {
                return Ok(None);
            }
            let description = device
                .description()
                .map_err(|e| crate::platform_error("reading audio device description", e))?;
            let input_format = device.default_input_config().ok();
            let output_format = device.default_output_config().ok();
            let input_channels = input_format
                .as_ref()
                .map(|f| f.channels() as u32)
                .unwrap_or(0);
            let output_channels = output_format
                .as_ref()
                .map(|f| f.channels() as u32)
                .unwrap_or(0);
            let nominal_rate = input_format
                .as_ref()
                .or(output_format.as_ref())
                .map(|f| f.sample_rate())
                .unwrap_or(0);
            let available_rates = sample_rates(
                device
                    .supported_input_configs()
                    .into_iter()
                    .flatten()
                    .chain(device.supported_output_configs().into_iter().flatten()),
            );
            let transport = match description.interface_type() {
                cpal::InterfaceType::BuiltIn => DeviceTransport::BuiltIn,
                cpal::InterfaceType::Usb => DeviceTransport::Usb,
                cpal::InterfaceType::Bluetooth => DeviceTransport::Bluetooth,
                cpal::InterfaceType::Pci => DeviceTransport::Pci,
                cpal::InterfaceType::FireWire => DeviceTransport::FireWire,
                cpal::InterfaceType::Thunderbolt => DeviceTransport::Thunderbolt,
                cpal::InterfaceType::Hdmi => DeviceTransport::Hdmi,
                cpal::InterfaceType::DisplayPort => DeviceTransport::DisplayPort,
                cpal::InterfaceType::Virtual => DeviceTransport::Virtual,
                cpal::InterfaceType::Aggregate => DeviceTransport::Aggregate,
                _ => DeviceTransport::Unknown,
            };
            Ok(Some(DeviceDetails {
                id,
                name: description.name().into(),
                manufacturer: description.manufacturer().unwrap_or_default().into(),
                transport,
                output_data_source: None,
                input_data_source: None,
                nominal_rate,
                available_rates,
                input_channels,
                output_channels,
                is_default_input,
                is_default_output,
            }))
        })
    }
}

#[derive(Clone, Default)]
struct Node {
    properties: HashMap<String, String>,
    /// `None` until PipeWire reports the node's state.
    running: Option<bool>,
    /// Monotonic local generation assigned on each PipeWire registry addition.
    generation: u64,
}
type BoundProxies = Rc<RefCell<HashSet<u32>>>;
type HeldBinding = (Rc<Cell<bool>>, Box<dyn std::any::Any>);
type RetiringProxies = Rc<RefCell<RetiredProxies<Box<dyn std::any::Any>>>>;

#[derive(Clone)]
struct NodeBinding {
    removed: Rc<Cell<bool>>,
    // Drop listeners before the proxy so hooks unregister before pw_proxy_destroy.
    _proxy_listener: Rc<pw::proxy::ProxyListener>,
    _listener: Rc<pw::node::NodeListener>,
    _node: Rc<pw::node::Node>,
    mute_writable: Rc<Cell<bool>>,
}
fn retire_bindings(retiring: &RetiringProxies, old: impl IntoIterator<Item = HeldBinding>) {
    let mut ready = retiring.borrow_mut().take_ready();
    for (removed, binding) in old {
        if let Some(drop_now) = retiring.borrow_mut().retire(removed, binding) {
            ready.push(drop_now);
        }
    }
    drop(ready);
}
struct Graph {
    _listener: pw::registry::Listener,
    revision: Rc<Cell<u64>>,
    nodes: Rc<RefCell<HashMap<u32, Node>>>,
    clients: Rc<RefCell<HashMap<u32, HashMap<String, String>>>>,
    links: Rc<RefCell<HashMap<u32, (u32, u32)>>>,
    defaults: Rc<RefCell<DefaultNodes>>,
    _bindings: Rc<RefCell<HashMap<u32, NodeBinding>>>,
    _proxies: Rc<RefCell<HashMap<u32, HeldBinding>>>,
    retiring: RetiringProxies,
}
impl Graph {
    fn new(registry: &pw::registry::RegistryRc, bound: BoundProxies) -> Self {
        let nodes = Rc::new(RefCell::new(HashMap::<u32, Node>::new()));
        let revision = Rc::new(Cell::new(0u64));
        let changed = revision.clone();
        let removed = revision.clone();
        let clients = Rc::new(RefCell::new(HashMap::<u32, HashMap<String, String>>::new()));
        let proxies = Rc::new(RefCell::new(HashMap::<u32, HeldBinding>::new()));
        let links = Rc::new(RefCell::new(HashMap::new()));
        let defaults = Rc::new(RefCell::new(DefaultNodes::default()));
        let bindings = Rc::new(RefCell::new(HashMap::new()));
        let retiring: RetiringProxies = Rc::new(RefCell::new(RetiredProxies::default()));
        let (c, cr, p, pr) = (
            clients.clone(),
            clients.clone(),
            proxies.clone(),
            proxies.clone(),
        );
        let (n, nr, l, lr) = (nodes.clone(), nodes.clone(), links.clone(), links.clone());
        let (d, removed_defaults) = (defaults.clone(), defaults.clone());
        let (b, br) = (bindings.clone(), bindings.clone());
        let (rg_retiring, rr_retiring) = (retiring.clone(), retiring.clone());
        let next_generation = Cell::new(0u64);
        let r = registry.clone();
        let listener = registry
            .add_listener_local()
            .global(move |global| {
                let watch_proxy = |proxy: &pw::proxy::Proxy| {
                    let proxy_id = proxy.id();
                    let removed = Rc::new(Cell::new(false));
                    let flag = removed.clone();
                    let bound_on_remove = bound.clone();
                    let listener = proxy
                        .add_listener_local()
                        .removed(move || {
                            bound_on_remove.borrow_mut().remove(&proxy_id);
                            flag.set(true);
                        })
                        .register();
                    (proxy_id, removed, listener)
                };
                let empty;
                let properties = match global.props {
                    Some(properties) => properties,
                    None => {
                        empty = pw::properties::PropertiesBox::new();
                        empty.as_ref()
                    }
                };
                let id = global.id;
                let mut replaced: Option<HeldBinding> = None;
                match global.type_ {
                    pw::types::ObjectType::Client => {
                        c.borrow_mut().insert(
                            id,
                            properties
                                .iter()
                                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                                .collect(),
                        );
                        if let Ok(client) = r.bind::<pw::client::Client, _>(global) {
                            let (_, proxy_removed, proxy_listener) =
                                watch_proxy(client.upcast_ref());
                            let clients = c.clone();
                            let changed = changed.clone();
                            let listener = client
                                .add_listener_local()
                                .info(move |info| {
                                    // The crate's `change_mask()` panics on an unknown bit.
                                    let mask = info.as_raw().change_mask;
                                    let mask = ClientChangeMask::from_bits_retain(mask);
                                    take_properties(
                                        clients.borrow_mut().entry(id).or_default(),
                                        mask.contains(ClientChangeMask::PROPS),
                                        info.props(),
                                    );
                                    changed.set(changed.get().wrapping_add(1));
                                })
                                .register();
                            // Tuple fields drop in order: listeners before proxy.
                            replaced = p.borrow_mut().insert(
                                id,
                                (proxy_removed, Box::new((proxy_listener, listener, client))),
                            );
                        }
                    }
                    pw::types::ObjectType::Node => {
                        let generation = next_generation.get().wrapping_add(1);
                        next_generation.set(generation);
                        let props = properties
                            .iter()
                            .map(|(k, v)| (k.to_owned(), v.to_owned()))
                            .collect();
                        n.borrow_mut().insert(
                            id,
                            Node {
                                properties: props,
                                running: None,
                                generation,
                            },
                        );
                        if let Ok(node) = r.bind::<pw::node::Node, _>(global) {
                            let (proxy_id, proxy_removed, proxy_listener) =
                                watch_proxy(node.upcast_ref());
                            let nodes = n.clone();
                            let changed = changed.clone();
                            let bound = bound.clone();
                            let mute_writable = Rc::new(Cell::new(false));
                            let writable = mute_writable.clone();
                            let listener = node
                                .add_listener_local()
                                .info(move |info| {
                                    let mask = info.change_mask();
                                    if mask.contains(pw::node::NodeChangeMask::PARAMS) {
                                        writable.set(info.params().iter().any(|param| {
                                            param.id() == spa::param::ParamType::Props
                                                && param
                                                    .flags()
                                                    .contains(spa::param::ParamInfoFlags::READWRITE)
                                        }));
                                    }
                                    let running =
                                        matches!(info.state(), pw::node::NodeState::Running);
                                    if let Some(node) = nodes.borrow_mut().get_mut(&id) {
                                        node.running = Some(running);
                                        take_properties(
                                            &mut node.properties,
                                            mask.contains(pw::node::NodeChangeMask::PROPS),
                                            info.props(),
                                        );
                                        if is_bound_sink_class(
                                            node.properties.get("media.class").map(String::as_str),
                                        ) {
                                            bound.borrow_mut().insert(proxy_id);
                                        } else {
                                            bound.borrow_mut().remove(&proxy_id);
                                        }
                                        changed.set(changed.get().wrapping_add(1));
                                    }
                                })
                                .register();
                            replaced = b
                                .borrow_mut()
                                .insert(
                                    id,
                                    NodeBinding {
                                        removed: proxy_removed,
                                        _proxy_listener: Rc::new(proxy_listener),
                                        _listener: Rc::new(listener),
                                        _node: Rc::new(node),
                                        mute_writable,
                                    },
                                )
                                .map(|old| (old.removed.clone(), Box::new(old) as _));
                        }
                    }
                    pw::types::ObjectType::Link => {
                        if let (Some(output), Some(input)) = (
                            properties
                                .get("link.output.node")
                                .and_then(|v| v.parse().ok()),
                            properties
                                .get("link.input.node")
                                .and_then(|v| v.parse().ok()),
                        ) {
                            l.borrow_mut().insert(id, (output, input));
                        }
                    }
                    pw::types::ObjectType::Metadata
                        if properties.get("metadata.name") == Some("default") =>
                    {
                        if let Ok(metadata) = r.bind::<pw::metadata::Metadata, _>(global) {
                            let (_, proxy_removed, proxy_listener) =
                                watch_proxy(metadata.upcast_ref());
                            let defaults = d.clone();
                            let listener = metadata
                                .add_listener_local()
                                .property(move |subject, key, _, value| {
                                    defaults.borrow_mut().set(id, subject, key, value);
                                    0
                                })
                                .register();
                            replaced = p.borrow_mut().insert(
                                id,
                                (
                                    proxy_removed,
                                    Box::new((proxy_listener, listener, metadata)),
                                ),
                            );
                        }
                    }
                    _ => {}
                }
                retire_bindings(&rg_retiring, replaced);
                changed.set(changed.get().wrapping_add(1));
            })
            .global_remove(move |id| {
                nr.borrow_mut().remove(&id);
                lr.borrow_mut().remove(&id);
                cr.borrow_mut().remove(&id);
                removed_defaults.borrow_mut().remove_provider(id);
                let old_node = br
                    .borrow_mut()
                    .remove(&id)
                    .map(|old| (old.removed.clone(), Box::new(old) as _));
                let old_proxy = pr.borrow_mut().remove(&id);
                retire_bindings(&rr_retiring, old_node.into_iter().chain(old_proxy));
                removed.set(removed.get().wrapping_add(1));
            })
            .register();
        Self {
            _listener: listener,
            revision,
            nodes,
            clients,
            links,
            defaults,
            _bindings: bindings,
            _proxies: proxies,
            retiring,
        }
    }

    fn reap_retired(&self) {
        retire_bindings(&self.retiring, None);
    }
}
/// Takes the properties an info event sent. An event that changes them sends
/// all of them, so one it leaves out is gone; any other sends an empty list.
fn take_properties(
    kept: &mut HashMap<String, String>,
    changed: bool,
    sent: Option<&spa::utils::dict::DictRef>,
) {
    if changed {
        *kept = sent
            .into_iter()
            .flat_map(|sent| sent.iter())
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
    }
}
fn process_property<'a>(
    node: &'a Node,
    clients: &'a HashMap<u32, HashMap<String, String>>,
    key: &str,
) -> Option<&'a str> {
    node.properties.get(key).map(String::as_str).or_else(|| {
        let client_id = node.properties.get("client.id")?.parse::<u32>().ok()?;
        clients.get(&client_id)?.get(key).map(String::as_str)
    })
}
const _: () = assert!(crate::pipewire_error::CORE_ID == pw::core::PW_ID_CORE);

fn note_error(
    error: &RefCell<Option<String>>,
    bound: &HashSet<u32>,
    id: u32,
    code: i32,
    message: &str,
) {
    note_core_error(
        &mut error.borrow_mut(),
        bound,
        id,
        code,
        message,
        [-libc::ENOENT, -libc::ESTALE],
    );
}
fn watch_core_errors(
    core: &pw::core::Core,
) -> (
    Rc<RefCell<Option<String>>>,
    BoundProxies,
    pw::core::Listener,
) {
    let error = Rc::new(RefCell::new(None));
    let bound = Rc::new(RefCell::new(HashSet::new()));
    let slot = error.clone();
    let bound_for_errors = bound.clone();
    let listener = core
        .add_listener_local()
        .error(move |id, _, code, message| {
            note_error(&slot, &bound_for_errors.borrow(), id, code, message);
        })
        .register();
    (error, bound, listener)
}
/// How a round trip ended, if it did: an error that came with the server's
/// answer, or before it, wins.
fn outcome(error: &RefCell<Option<String>>, answered: bool) -> Option<Result<()>> {
    match error.borrow().as_ref() {
        Some(error) => Some(Err(crate::platform_error("reading PipeWire graph", error))),
        None => answered.then_some(Ok(())),
    }
}
fn roundtrip(
    loop_: &pw::loop_::Loop,
    core: &pw::core::Core,
    error: &Rc<RefCell<Option<String>>>,
) -> Result<()> {
    roundtrip_until(loop_, core, error, Instant::now() + Duration::from_secs(3))
}

fn roundtrip_until(
    loop_: &pw::loop_::Loop,
    core: &pw::core::Core,
    error: &Rc<RefCell<Option<String>>>,
    deadline: Instant,
) -> Result<()> {
    let done = Rc::new(Cell::new(false));
    let finished = done.clone();
    let pending = core
        .sync(0)
        .map_err(|e| crate::platform_error("synchronizing PipeWire graph", e))?;
    let _listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE && seq == pending {
                finished.set(true);
            }
        })
        .register();
    loop {
        if let Some(outcome) = outcome(error, done.get()) {
            return outcome;
        }
        if Instant::now() >= deadline {
            return Err(crate::platform_error(
                "reading PipeWire graph",
                "server timed out",
            ));
        }
        loop_.iterate(pw::loop_::Timeout::Finite(TICK));
    }
}

/// A connection to PipeWire and the graph it keeps current. PipeWire objects
/// stay on the thread that opened them, which must not be GPUI's.
struct LiveGraph {
    graph: Graph,
    _registry: pw::registry::RegistryRc,
    _errors: pw::core::Listener,
    error: Rc<RefCell<Option<String>>>,
    core: pw::core::CoreRc,
    _context: pw::context::ContextRc,
    loop_: pw::main_loop::MainLoopRc,
}
impl LiveGraph {
    fn open() -> Result<Self> {
        pw::init();
        let loop_ = pw::main_loop::MainLoopRc::new(None)
            .map_err(|e| crate::platform_error("opening PipeWire loop", e))?;
        let context = pw::context::ContextRc::new(&loop_, None)
            .map_err(|e| crate::platform_error("opening PipeWire context", e))?;
        let core = context
            .connect_rc(None)
            .map_err(|e| crate::platform_error("connecting PipeWire", e))?;
        let (error, bound, errors) = watch_core_errors(&core);
        let registry = core
            .get_registry_rc()
            .map_err(|e| crate::platform_error("opening PipeWire registry", e))?;
        Ok(Self {
            graph: Graph::new(&registry, bound),
            _registry: registry,
            _errors: errors,
            error,
            core,
            _context: context,
            loop_,
        })
    }
    /// Returns once the server has answered and had nothing to add, so new
    /// objects have reported their state too.
    fn settle(&self) -> Result<()> {
        self.settle_until(Instant::now() + Duration::from_secs(3))
    }

    fn settle_until(&self, deadline: Instant) -> Result<()> {
        loop {
            let revision = self.graph.revision.get();
            let result = roundtrip_until(self.loop_.loop_(), &self.core, &self.error, deadline);
            self.graph.reap_retired();
            result?;
            if self.graph.revision.get() == revision {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(crate::platform_error(
                    "reading PipeWire graph",
                    "it does not stop changing",
                ));
            }
        }
    }
    /// The microphone users as the server confirms them now.
    fn mic_users(&self) -> Result<Vec<MicUser>> {
        self.settle()?;
        mic_users_from_graph(
            &self.graph.nodes.borrow(),
            &self.graph.links.borrow(),
            &self.graph.clients.borrow(),
        )
    }
}

/// Observe one stream opening. A stable default alone cannot identify
/// the input because PipeWire may restore an application-specific route.
struct SourceWatch {
    live: LiveGraph,
    default_revision: Option<u64>,
    generation: u64,
    source: u32,
    name: String,
}

impl SourceWatch {
    fn open(target: &str) -> Option<Self> {
        let live = LiveGraph::open().ok()?;
        live.settle().ok()?;
        let (name, default_revision) = if target == "input_default" {
            let defaults = live.graph.defaults.borrow();
            (defaults.source.clone()?, Some(defaults.source_revision))
        } else {
            (target.to_owned(), None)
        };
        let (source, generation) = {
            let nodes = live.graph.nodes.borrow();
            let mut matching = nodes
                .iter()
                .filter(|(_, n)| n.properties.get("node.name") == Some(&name));
            let (&source, _) = matching.next()?;
            if matching.next().is_some() {
                return None;
            }
            (source, nodes.values().map(|n| n.generation).max()?)
        };
        Some(Self {
            live,
            default_revision,
            generation,
            source,
            name,
        })
    }

    /// Keep the check well within the two-second capture ring. An uncertain
    /// route loses only the calibration. The worker still drains the audio.
    fn confirm(self, ring: &TimedRing, failed: &AtomicBool) -> Option<String> {
        let deadline = Instant::now() + Duration::from_millis(250);
        while !ring.has_packets() {
            if Instant::now() >= deadline || failed.load(Ordering::Acquire) {
                return None;
            }
            self.live
                .loop_
                .loop_()
                .iterate(pw::loop_::Timeout::Finite(TICK));
        }
        // Include client identity and links created during activation.
        self.live.settle_until(deadline).ok()?;
        let graph = &self.live.graph;
        let nodes = graph.nodes.borrow();
        let source = nodes.get(&self.source)?;
        if source.generation > self.generation
            || source.properties.get("node.name") != Some(&self.name)
            || self
                .default_revision
                .is_some_and(|r| r != graph.defaults.borrow().source_revision)
        {
            return None;
        }
        let clients = graph.clients.borrow();
        let streams = nodes.iter().filter_map(|(&id, node)| {
            (node.generation > self.generation
                && node.running == Some(true)
                && is_mic_stream(node)
                && stream_pid(node, &clients) == Some(std::process::id()))
            .then_some(id)
        });
        if !crate::default_nodes::confirms_source(self.source, streams, &graph.links.borrow())
            || Instant::now() >= deadline
            || failed.load(Ordering::Acquire)
        {
            return None;
        }
        Some(format!("pipewire:{}", self.name))
    }
}

fn is_mic_stream(node: &Node) -> bool {
    node.properties.get("media.class").map(String::as_str) == Some("Stream/Input/Audio")
        && node
            .properties
            .get("stream.capture.sink")
            .is_none_or(|v| v != "true")
}

/// Connects to PipeWire and hands `read` one snapshot of its graph.
fn read_graph<T>(read: impl FnOnce(&Graph) -> T) -> Result<T> {
    let live = LiveGraph::open()?;
    live.settle()?;
    Ok(read(&live.graph))
}

/// The graph snapshot is also the seam used by synthetic PipeWire tests. A
/// capture stream whose state never came fails it: its app may be in a call.
fn mic_users_from_graph(
    nodes: &HashMap<u32, Node>,
    links: &HashMap<u32, (u32, u32)>,
    clients: &HashMap<u32, HashMap<String, String>>,
) -> Result<Vec<MicUser>> {
    let mut users = BTreeSet::new();
    for (id, node) in nodes {
        if node.running == Some(false) || !is_mic_stream(node) {
            continue;
        }
        let microphone_link = links.values().any(|(source, target)| {
            target == id
                && nodes.get(source).is_some_and(|n| {
                    n.properties
                        .get("media.class")
                        .is_some_and(|v| v.starts_with("Audio/Source"))
                        && n.properties.get("device.class").map(String::as_str) != Some("monitor")
                        && !n
                            .properties
                            .get("node.name")
                            .is_some_and(|v| v.ends_with(".monitor"))
                })
        });
        if !microphone_link {
            continue;
        }
        let pid = stream_pid(node, clients);
        // Before the state: our own recording is never the meeting app.
        if pid == Some(std::process::id()) {
            continue;
        }
        if node.running.is_none() {
            return Err(crate::platform_error(
                "reading PipeWire graph",
                "a capture stream did not report its state",
            ));
        }
        // Anonymous capture nodes are not attributable; they must not hide
        // other apps that PipeWire can identify in the same snapshot.
        let Some(pid) = pid else {
            continue;
        };
        let name = process_property(node, clients, "application.id")
            .or_else(|| process_property(node, clients, "application.process.binary"));
        users.insert((pid, name));
    }
    // Every name the streams of a process tell: a rule may know only one.
    let named = |pid| users.iter().any(|&(p, name)| p == pid && name.is_some());
    Ok(users
        .iter()
        .filter(|&&(pid, name)| name.is_some() || !named(pid))
        .map(|&(pid, name)| MicUser {
            pid,
            bundle_id: name.map(str::to_owned),
            ..Default::default()
        })
        .collect())
}

#[derive(Default)]
pub struct LinuxMicUsageMonitor(MicWatch);
impl MicUsageMonitor for LinuxMicUsageMonitor {
    fn mic_users(&self) -> Result<Vec<MicUser>> {
        let mut users = self.0.users(|watch| {
            let live = LiveGraph::open()?;
            let loop_ = live.loop_.loop_();
            let (sender, receiver) = pw::channel::channel();
            let _receiver = receiver.attach(loop_, |()| {});
            let wake = move || sender.send(()).unwrap_or_default();
            let wait = |limit| {
                loop_.iterate(pw::loop_::Timeout::Finite(limit));
                live.graph.reap_retired();
            };
            watch.follow(wake, wait, || live.mic_users())
        })?;
        // Read at each poll: a helper's parent can change while it records.
        attribute_helpers(&mut users, crate::process_tree::proc_info);
        Ok(users)
    }
    fn try_mic_users_nonblocking(&self) -> Option<Result<Vec<MicUser>>> {
        self.0.idle().then(|| Ok(Vec::new()))
    }
}

/// Points browser/Electron audio helpers at their application process (the
/// one the accessibility reader can find).
fn attribute_helpers(
    users: &mut [MicUser],
    info: impl Fn(u32) -> Option<crate::process_tree::ProcessInfo> + Copy,
) {
    for user in users {
        if let Some((pid, binary)) = crate::process_tree::responsible_process(user.pid, info) {
            user.responsible_pid = Some(pid);
            user.responsible_bundle_id = binary;
        }
    }
}

fn is_playback_stream(node: &Node) -> bool {
    node.properties.get("media.class").map(String::as_str) == Some("Stream/Output/Audio")
        && !forwards_audio(node)
}

fn stream_pid(node: &Node, clients: &HashMap<u32, HashMap<String, String>>) -> Option<u32> {
    process_property(node, clients, "application.process.id")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|pid| *pid != 0)
}

/// Playback streams recorded through per-application monitors (node id →
/// monitor target): every `Stream/Output/Audio` node except forwarding
/// outputs ([`forwards_audio`]), BroScribe's own processes (`own`) and the
/// caller's `excluded` pids (sorted). A node without a process identity is
/// recorded, unless the caller excluded processes: then its audio might be
/// one of them.
fn capture_targets(
    nodes: &HashMap<u32, Node>,
    clients: &HashMap<u32, HashMap<String, String>>,
    excluded: &[u32],
    own: &mut OwnProcesses<impl Fn(u32) -> bool>,
) -> Result<HashMap<u32, TargetIdentity>> {
    own.begin_revision(nodes, clients);
    let mut targets = HashMap::new();
    for (id, node) in nodes {
        if !is_playback_stream(node) {
            continue;
        }
        match stream_pid(node, clients) {
            Some(pid)
                if excluded.binary_search(&pid).is_ok()
                    || own.is_own(pid, *id, node.generation) =>
            {
                continue;
            }
            Some(_) => {}
            None if excluded.is_empty() => {}
            None => {
                return Err(crate::platform_error(
                    "enforcing system-audio exclusions",
                    "PipeWire did not expose a playback node's process identity",
                ));
            }
        }
        let identity = select_target_identity(
            *id,
            node.generation,
            &node.properties,
            nodes
                .iter()
                .map(|(&node_id, other)| (node_id, &other.properties)),
        )
        .ok_or_else(|| {
            crate::platform_error(
                "enforcing system-audio exclusions",
                "PipeWire did not expose a unique playback stream identity",
            )
        })?;
        targets.insert(*id, identity);
    }
    Ok(targets)
}

/// Whether a playback stream forwards audio another stream already played:
/// the output side of a loopback, filter-chain, echo-cancel or combine
/// module (paired with its capture side through `node.link-group`) or a
/// virtual node. The original application streams are recorded instead;
/// recording both would double them and let excluded audio back in.
fn forwards_audio(node: &Node) -> bool {
    let set = |key: &str| node.properties.get(key).is_some_and(|v| !v.is_empty());
    let yes = |key: &str| node.properties.get(key).map(String::as_str) == Some("true");
    set("node.link-group") || yes("node.virtual") || yes("stream.is-loopback")
}

#[derive(Default)]
pub struct LinuxSystemAudioCapture {
    excluded: Mutex<Vec<u32>>,
    generation: Arc<AtomicU64>,
}
impl SystemAudioCapture for LinuxSystemAudioCapture {
    fn set_excluded_pids(&self, pids: &[u32]) -> Result<()> {
        let mut next = pids.to_vec();
        next.sort_unstable();
        next.dedup();
        let mut current = self.excluded.lock().unwrap_or_else(|e| e.into_inner());
        if *current != next {
            *current = next;
            self.generation.fetch_add(1, Ordering::AcqRel);
        }
        Ok(())
    }
    fn start(&self, sink: MicSink) -> Result<Box<dyn CaptureSession>> {
        let guard = self.excluded.lock().unwrap_or_else(|e| e.into_inner());
        let excluded = guard.clone();
        let generation = self.generation.clone();
        let initial_generation = generation.load(Ordering::Acquire);
        drop(guard);
        let stop = Arc::new(AtomicBool::new(false));
        let failure = Arc::new(Mutex::new(None));
        let thread_stop = stop.clone();
        let thread_failure = failure.clone();
        let (ready, started) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("broscribe-pipewire-delivery".into())
            .spawn(move || {
                let result = system_worker(
                    sink,
                    &excluded,
                    &generation,
                    initial_generation,
                    &thread_stop,
                    &ready,
                );
                if let Err(error) = result {
                    fail(&thread_failure, error.to_string());
                    let _ = ready.try_send(Err(error));
                }
            })?;
        match started.recv() {
            Ok(Ok(())) => Ok(Box::new(Session {
                rate: RATE,
                name: "PipeWire system output".into(),
                channel: InputChannel::Average,
                input_uid: None,
                stop,
                failure,
                thread: Some(thread),
            })),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(e) => {
                let _ = thread.join();
                Err(crate::platform_error("starting PipeWire capture", e))
            }
        }
    }
}
/// Whether playback processes are BroScribe's own ([`is_own_process`]
/// reads several procfs files per process and ancestor), remembered while
/// the process keeps playing. Graph revisions are frequent (every node state
/// change); a process that stops playing is forgotten at the next revision,
/// so a recycled PID is examined afresh.
///
/// [`is_own_process`]: crate::process_tree::is_own_process
struct OwnProcesses<F> {
    probe: F,
    known: HashMap<u32, PlaybackOwner>,
}
struct PlaybackOwner {
    is_own: bool,
    streams: Vec<(u32, u64)>,
}
impl<F: Fn(u32) -> bool> OwnProcesses<F> {
    fn new(probe: F) -> Self {
        Self {
            probe,
            known: HashMap::new(),
        }
    }
    /// A PID can be reused between two revisions. Keep the cached answer
    /// only when at least one of its previous streams is still present.
    fn begin_revision(
        &mut self,
        nodes: &HashMap<u32, Node>,
        clients: &HashMap<u32, HashMap<String, String>>,
    ) {
        self.known.retain(|pid, owner| {
            let continuing = owner.streams.iter().any(|&(id, generation)| {
                nodes.get(&id).is_some_and(|node| {
                    node.generation == generation
                        && is_playback_stream(node)
                        && stream_pid(node, clients) == Some(*pid)
                })
            });
            owner.streams.clear();
            continuing
        });
    }
    fn is_own(&mut self, pid: u32, id: u32, generation: u64) -> bool {
        let owner = self.known.entry(pid).or_insert_with(|| PlaybackOwner {
            is_own: (self.probe)(pid),
            streams: Vec::new(),
        });
        owner.streams.push((id, generation));
        owner.is_own
    }
}

struct CaptureData {
    ring: Arc<TimedRing>,
    invalid_audio: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    negotiated: Arc<AtomicBool>,
}

fn parse_audio_format(parameter: &spa::pod::Pod) -> NegotiatedAudioFormat {
    // SPA leaves omitted fields untouched, so each update needs a fresh value.
    let mut info = spa::param::audio::AudioInfoRaw::new();
    NegotiatedAudioFormat {
        parsed_ok: info.parse(parameter).is_ok(),
        rate: info.rate(),
        channels: info.channels(),
        is_f32le: info.format() == spa::param::audio::AudioFormat::F32LE,
    }
}

fn audio_format_bytes(
    id: spa::param::ParamType,
    format: spa::param::audio::AudioInfoRaw,
) -> Result<Vec<u8>> {
    let object = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: id.as_raw(),
        properties: format.into(),
    };
    let (bytes, _) = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(object),
    )
    .map_err(|e| crate::platform_error("serializing PipeWire audio format", e))?;
    Ok(bytes.into_inner())
}

struct Monitor {
    // Drop listener before stream, and keep both on the PipeWire owner thread.
    _listener: pw::stream::StreamListener<CaptureData>,
    stream: pw::stream::StreamRc,
    ring: Arc<TimedRing>,
    target: Option<TargetIdentity>,
    failed: Arc<AtomicBool>,
    negotiated: Arc<AtomicBool>,
}
impl Monitor {
    fn new(
        core: &pw::core::CoreRc,
        clock_sink: Option<&str>,
        target: Option<TargetIdentity>,
        invalid_audio: &Arc<AtomicBool>,
    ) -> Result<Self> {
        let clock = target.is_none();
        let mut props = properties! { "media.type" => "Audio", "media.category" => "Capture", "media.role" => "Production", "application.name" => "BroScribe", "stream.capture.sink" => "true", "node.passive" => "true", "node.dont-reconnect" => "true" };
        if clock {
            props.insert("node.always-process", "true");
        }
        if let Some(target_object) = target.as_ref().map(TargetIdentity::as_str).or(clock_sink) {
            props.insert("target.object", target_object);
        }
        let stream = pw::stream::StreamRc::new(core.clone(), "BroScribe system capture", props)
            .map_err(|e| crate::platform_error("creating PipeWire monitor stream", e))?;
        // The clock monitor keeps cycle metadata only: no PCM storage.
        let ring = Arc::new(TimedRing::new(if clock { 0 } else { CAPACITY }));
        let failed = Arc::new(AtomicBool::new(false));
        let negotiated = Arc::new(AtomicBool::new(false));
        let data = CaptureData {
            ring: ring.clone(),
            invalid_audio: invalid_audio.clone(),
            failed: failed.clone(),
            negotiated: negotiated.clone(),
        };
        let listener = stream
            .add_local_listener_with_user_data(data)
            .state_changed(|_, data, old, state| {
                if matches!(state, pw::stream::StreamState::Error(_))
                    || (matches!(state, pw::stream::StreamState::Unconnected)
                        && !matches!(old, pw::stream::StreamState::Unconnected))
                {
                    data.failed.store(true, Ordering::Release);
                }
            })
            .param_changed(|_, data, id, parameter| {
                if id != spa::param::ParamType::Format.as_raw() {
                    return;
                }
                let parsed = parameter.map(parse_audio_format);
                match classify_negotiated_format(parsed, RATE) {
                    FormatUpdate::Valid => data.negotiated.store(true, Ordering::Release),
                    FormatUpdate::Cleared => {
                        // PipeWire clears Format on stream suspension; keep the
                        // passive monitor registered and require renegotiation if
                        // its target later resumes Running (or for the clock).
                        data.negotiated.store(false, Ordering::Release);
                    }
                    FormatUpdate::Invalid => {
                        data.negotiated.store(false, Ordering::Release);
                        data.invalid_audio.store(true, Ordering::Release);
                    }
                }
            })
            .process(|stream, data| {
                if !data.negotiated.load(Ordering::Acquire) {
                    return;
                }
                let Ok(time) = stream.time() else {
                    data.invalid_audio.store(true, Ordering::Release);
                    return;
                };
                // The cycle's graph-clock position only aligns streams; the
                // mixer places samples by count (audio_ring.rs). `ticks` are
                // rebased per stream; `now` is the driver's cycle time
                // (`clock.nsec`), shared by every stream of the graph.
                let rate = time.rate();
                let Some(ticks) = scaled_ticks(time.ticks(), rate.num, rate.denom) else {
                    data.invalid_audio.store(true, Ordering::Release);
                    return;
                };
                // The driver's cycle time places the stream on the session
                // timeline and stamps delivered chunks; a cycle without one
                // cannot be placed.
                let Ok(cycle_ns) = u64::try_from(time.now()) else {
                    data.invalid_audio.store(true, Ordering::Release);
                    return;
                };
                if cycle_ns == 0 {
                    data.invalid_audio.store(true, Ordering::Release);
                    return;
                }
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let Some(data_buffer) = buffer.datas_mut().first_mut() else {
                    data.invalid_audio.store(true, Ordering::Release);
                    return;
                };
                let offset = data_buffer.chunk().offset() as usize;
                let size = data_buffer.chunk().size() as usize;
                if data_buffer
                    .chunk()
                    .flags()
                    .contains(spa::buffer::ChunkFlags::CORRUPTED)
                    || !matches!(data_buffer.chunk().stride(), 0 | 4)
                {
                    data.invalid_audio.store(true, Ordering::Release);
                    return;
                }
                if let Some(bytes) = data_buffer.data() {
                    let end = offset.saturating_add(size);
                    if end > bytes.len() || !size.is_multiple_of(4) {
                        data.invalid_audio.store(true, Ordering::Release);
                        return;
                    }
                    let bytes = &bytes[offset..end];
                    data.ring.push(ticks, cycle_ns, bytes.len() / 4, |i| {
                        f32::from_le_bytes([
                            bytes[i * 4],
                            bytes[i * 4 + 1],
                            bytes[i * 4 + 2],
                            bytes[i * 4 + 3],
                        ])
                    });
                } else if size != 0 {
                    data.invalid_audio.store(true, Ordering::Release);
                }
            })
            .register()
            .map_err(|e| crate::platform_error("registering PipeWire capture callbacks", e))?;
        let mut format = spa::param::audio::AudioInfoRaw::new();
        format.set_format(spa::param::audio::AudioFormat::F32LE);
        format.set_rate(RATE);
        format.set_channels(1);
        let bytes = audio_format_bytes(spa::param::ParamType::EnumFormat, format)?;
        let parameter = spa::pod::Pod::from_bytes(&bytes)
            .ok_or_else(|| Error::Internal("invalid PipeWire audio parameter".into()))?;
        stream
            .connect(
                spa::utils::Direction::Input,
                None,
                pw::stream::StreamFlags::AUTOCONNECT
                    | pw::stream::StreamFlags::MAP_BUFFERS
                    | pw::stream::StreamFlags::RT_PROCESS,
                &mut [parameter],
            )
            .map_err(|e| crate::platform_error("connecting PipeWire monitor", e))?;
        Ok(Self {
            _listener: listener,
            stream,
            ring,
            target,
            failed,
            negotiated,
        })
    }
}
fn check_segment_health(
    error: &RefCell<Option<String>>,
    sink_revision: u64,
    initial_sink_revision: u64,
) -> Result<()> {
    if let Some(error) = error.borrow().as_ref() {
        return Err(crate::platform_error("capturing PipeWire graph", error));
    }
    if sink_revision != initial_sink_revision {
        return Err(crate::platform_error(
            "capturing system audio",
            "default output route changed; start a fresh capture segment",
        ));
    }
    Ok(())
}

fn system_worker(
    mut sink: MicSink,
    excluded: &[u32],
    generation: &AtomicU64,
    initial_generation: u64,
    stop: &AtomicBool,
    ready: &mpsc::SyncSender<Result<()>>,
) -> Result<()> {
    pw::init();
    let loop_ = pw::main_loop::MainLoopRc::new(None)
        .map_err(|e| crate::platform_error("opening PipeWire capture loop", e))?;
    let context = pw::context::ContextRc::new(&loop_, None)
        .map_err(|e| crate::platform_error("opening PipeWire capture context", e))?;
    let core = context
        .connect_rc(None)
        .map_err(|e| crate::platform_error("connecting PipeWire capture", e))?;
    let (error, bound, _error_listener) = watch_core_errors(&core);
    let registry = core
        .get_registry_rc()
        .map_err(|e| crate::platform_error("opening capture graph", e))?;
    let graph = Graph::new(&registry, bound);
    roundtrip(loop_.loop_(), &core, &error)?;
    graph.reap_retired();
    roundtrip(loop_.loop_(), &core, &error)?;
    graph.reap_retired();
    let initial = graph.defaults.borrow().clone();
    let mut monitors = HashMap::<u32, Monitor>::new();
    // A stream may disconnect normally when its target exits or we stop it.
    // Rejected audio, even from a monitor already reaped, is session-wide.
    let invalid_audio = Arc::new(AtomicBool::new(false));
    let mut overrun = false;
    let mut stream_lost = false;
    // The sink monitor supplies the graph clock; its PCM is never copied out
    // of PipeWire. Per-app monitors, not unmixing an already-mixed sink,
    // leave out BroScribe's own playback and the excluded processes.
    monitors.insert(
        CLOCK_MONITOR,
        Monitor::new(&core, initial.sink.as_deref(), None, &invalid_audio)?,
    );
    let clock = monitors[&CLOCK_MONITOR].ring.clone();
    let mut ended_rings = Vec::new();
    let self_pid = std::process::id();
    let mut own = OwnProcesses::new(|pid| {
        crate::process_tree::is_own_process(pid, self_pid, crate::process_tree::proc_info)
    });
    let mut mixer = Mixer::new(ClockAnchor::monotonic()?);
    let mut announced = false;
    const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(5);
    let deadline = Instant::now() + NEGOTIATION_TIMEOUT;
    let mut active_negotiations = ActiveNegotiations::default();
    let mut graph_revision = u64::MAX;
    // A graph or route error also ends a segment. Preserve its valid tail.
    let capture = (|| -> Result<()> {
        while !stop.load(Ordering::Acquire) {
            if generation.load(Ordering::Acquire) != initial_generation {
                return Err(crate::platform_error(
                    "capturing system audio",
                    "process exclusions changed; start a fresh capture segment",
                ));
            }
            if graph.revision.get() != graph_revision {
                let targets = capture_targets(
                    &graph.nodes.borrow(),
                    &graph.clients.borrow(),
                    excluded,
                    &mut own,
                )?;
                let removed = stale_monitors(
                    monitors.iter().map(|(&id, m)| (id, m.target.as_ref())),
                    &targets,
                );
                for id in removed {
                    if let Some(monitor) = monitors.remove(&id) {
                        overrun |= reap(monitor, &mut ended_rings);
                    }
                }
                if overrun || invalid_audio.load(Ordering::Acquire) {
                    break;
                }
                for (id, target) in targets {
                    if let std::collections::hash_map::Entry::Vacant(entry) = monitors.entry(id) {
                        entry.insert(Monitor::new(&core, None, Some(target), &invalid_audio)?);
                    }
                }
                graph_revision = graph.revision.get();
            }
            loop_.loop_().iterate(pw::loop_::Timeout::Finite(TICK));
            graph.reap_retired();
            let classify_failed = |monitors: &HashMap<u32, Monitor>| {
                let failed: Vec<_> = monitors
                    .iter()
                    .filter(|(_, m)| m.failed.load(Ordering::Acquire))
                    .map(|(&id, m)| (id, m.target.as_ref()))
                    .collect();
                let nodes = graph.nodes.borrow();
                reaped_monitors(&failed, |id, target| {
                    node_matches_target(
                        target,
                        nodes.get(&id).map(|n| (n.generation, &n.properties)),
                    )
                })
            };
            let mut decision = classify_failed(&monitors);
            if matches!(decision, Err(id) if id != CLOCK_MONITOR) {
                // The target's removal may still be queued behind its monitor's
                // failure: settle the graph once before deciding.
                roundtrip(loop_.loop_(), &core, &error)?;
                graph.reap_retired();
                decision = classify_failed(&monitors);
            }
            // Stop can arrive inside iterate or the settling roundtrip.
            // Check the last graph events before leaving this iteration.
            check_segment_health(
                &error,
                graph.defaults.borrow().sink_revision,
                initial.sink_revision,
            )?;
            match decision {
                Ok(ended) => {
                    for id in ended {
                        if let Some(monitor) = monitors.remove(&id) {
                            overrun |= reap(monitor, &mut ended_rings);
                        }
                    }
                }
                Err(_) => stream_lost = true,
            }
            overrun |= monitors.values().any(|m| m.ring.dropped() != 0);
            if stream_lost
                || overrun
                || invalid_audio.load(Ordering::Acquire)
                || generation.load(Ordering::Acquire) != initial_generation
            {
                break;
            }
            {
                let nodes = graph.nodes.borrow();
                let formats = monitors
                    .iter()
                    .map(|(&id, m)| (id, m.target.as_ref(), m.negotiated.load(Ordering::Acquire)));
                let target_running = |id: u32, target: &TargetIdentity| {
                    let node = nodes.get(&id)?;
                    node_matches_target(target, Some((node.generation, &node.properties)))
                        .then_some(node.running)
                };
                if announced {
                    if active_negotiations
                        .check(formats, target_running, Instant::now(), NEGOTIATION_TIMEOUT)
                        .is_some()
                    {
                        return Err(crate::platform_error(
                            "capturing system audio",
                            "PipeWire active stream format negotiation timed out",
                        ));
                    }
                } else if startup_ready(formats, target_running) {
                    ready
                        .send(Ok(()))
                        .map_err(|e| crate::platform_error("starting system capture", e))?;
                    announced = true;
                } else if Instant::now() >= deadline {
                    return Err(crate::platform_error(
                        "starting system capture",
                        "PipeWire format negotiation timed out",
                    ));
                }
            }
            mixer.drain_system(
                &clock,
                monitors
                    .iter()
                    .filter(|(id, _)| **id != CLOCK_MONITOR)
                    .map(|(_, m)| m.ring.as_ref()),
                &mut ended_rings,
                &mut sink,
                false,
            )?;
            if !ended_rings.is_empty() && Instant::now() >= deadline {
                return Err(crate::platform_error(
                    "capturing system audio",
                    "PipeWire graph clock did not start",
                ));
            }
        }
        Ok(())
    })();
    // Stop and drop every producer even if an earlier disconnect failed.
    // Keep ownership of their rings until all the callbacks have stopped.
    let mut disconnected = Ok(());
    for (id, monitor) in monitors {
        disconnected = disconnected.and(
            monitor
                .stream
                .disconnect()
                .map_err(|e| crate::platform_error("stopping PipeWire monitor", e)),
        );
        if id != CLOCK_MONITOR {
            ended_rings.push(monitor.ring);
        }
    }
    // Never publish pending audio after the exclusion set has changed.
    if generation.load(Ordering::Acquire) != initial_generation {
        return capture.and(Err(crate::platform_error(
            "capturing system audio",
            "process exclusions changed; start a fresh capture segment",
        )));
    }
    overrun |= clock.dropped() != 0 || ended_rings.iter().any(|ring| ring.dropped() != 0);
    let drained = mixer.drain_system(
        &clock,
        std::iter::empty(),
        &mut ended_rings,
        &mut sink,
        true,
    );
    capture.and(drained)?;
    if stream_lost || invalid_audio.load(Ordering::Acquire) {
        return Err(crate::platform_error(
            "capturing system audio",
            "PipeWire stream failed or output/format was lost",
        ));
    }
    if overrun {
        return Err(crate::platform_error(
            "capturing system audio",
            "delivery overrun",
        ));
    }
    disconnected
}

/// PipeWire may have disconnected an ended target already. Its last packets
/// join the next clock-first drain, even if a subsequent graph change fails.
fn reap(monitor: Monitor, ended: &mut Vec<Arc<TimedRing>>) -> bool {
    let _ = monitor.stream.disconnect();
    let ring = monitor.ring.clone();
    drop(monitor);
    let overrun = ring.dropped() != 0;
    if ring.has_packets() {
        ended.push(ring);
    }
    overrun
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_audio_pods_cannot_inherit_omitted_fields() {
        let parse = |rate, channels, f32le| {
            // AudioInfoRaw omits zero rates and channel counts and unset formats.
            let mut format = spa::param::audio::AudioInfoRaw::new();
            format.set_rate(rate);
            format.set_channels(channels);
            if f32le {
                format.set_format(spa::param::audio::AudioFormat::F32LE);
            }
            let bytes = audio_format_bytes(spa::param::ParamType::Format, format).unwrap();
            parse_audio_format(spa::pod::Pod::from_bytes(&bytes).unwrap())
        };
        for (rate, channels, f32le) in [(0, 1, true), (RATE, 0, true), (RATE, 1, false)] {
            let complete = parse(RATE, 1, true);
            assert_eq!(
                classify_negotiated_format(Some(complete), RATE),
                FormatUpdate::Valid
            );
            let parsed = parse(rate, channels, f32le);
            assert_eq!(
                (parsed.rate, parsed.channels, parsed.is_f32le),
                (rate, channels, f32le)
            );
            assert_eq!(
                classify_negotiated_format(Some(parsed), RATE),
                FormatUpdate::Invalid
            );
        }
    }

    #[test]
    fn anonymous_capture_stream_does_not_hide_identified_mic_users() {
        let source = Node {
            properties: HashMap::from([("media.class".into(), "Audio/Source".into())]),
            running: Some(true),
            generation: 1,
        };
        let anonymous = Node {
            properties: HashMap::from([("media.class".into(), "Stream/Input/Audio".into())]),
            running: Some(true),
            generation: 2,
        };
        let mut identified = anonymous.clone();
        identified
            .properties
            .insert("application.process.id".into(), "424242".into());
        identified
            .properties
            .insert("application.process.binary".into(), "zoom".into());
        let mut nodes = HashMap::from([(1, source), (2, anonymous), (3, identified)]);
        let links = HashMap::from([(10, (1, 2)), (11, (1, 3))]);
        let users = mic_users_from_graph(&nodes, &links, &HashMap::new()).unwrap();
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].pid, 424242);
        assert_eq!(users[0].bundle_id.as_deref(), Some("zoom"));
        // A stream that never told its state is unknown, not off the
        // microphone, unless it is our own.
        let read =
            |nodes: &HashMap<u32, Node>| mic_users_from_graph(nodes, &links, &HashMap::new());
        nodes.get_mut(&3).unwrap().running = None;
        assert!(read(&nodes).is_err());
        let own = std::process::id().to_string();
        let properties = &mut nodes.get_mut(&3).unwrap().properties;
        properties.insert("application.process.id".into(), own);
        assert_eq!(read(&nodes).unwrap(), []);
    }

    /// Two streams of one process that name it differently. Each changes in
    /// turn in the same map, so that its order cannot hide a lost name.
    #[test]
    fn a_process_is_listed_under_every_name_its_streams_tell() {
        let (id, binary) = ("application.id", "application.process.binary");
        let stream = |class, tells: &[(&str, &str)]| {
            let fixed = [("media.class", class), ("application.process.id", "424242")];
            let all = fixed.iter().chain(tells);
            Node {
                properties: all.map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                running: Some(true),
                generation: 0,
            }
        };
        let mut nodes = HashMap::from([1, 2, 3].map(|id| (id, stream("Audio/Source", &[]))));
        let links = HashMap::from([(10, (1, 2)), (11, (1, 3))]);
        let zoom = (binary, "zoom");
        for (usual, other, list) in [
            (&[(id, "zoom")][..], &[][..], "zoom"),
            (&[zoom], &[zoom, (id, "org.example")], "org.example zoom"),
            (&[(id, "zoom")], &[(id, "discord")], "discord zoom"),
            (&[], &[], "(none)"),
        ] {
            for (kept, changed) in [(2, 3), (3, 2)] {
                nodes.insert(kept, stream("Stream/Input/Audio", usual));
                nodes.insert(changed, stream("Stream/Input/Audio", other));
                let users = mic_users_from_graph(&nodes, &links, &HashMap::new()).unwrap();
                let names = users
                    .iter()
                    .map(|u| u.bundle_id.as_deref().unwrap_or("(none)"));
                assert_eq!(names.collect::<Vec<_>>().join(" "), list);
            }
        }
    }

    /// An app that drops its `application.id` is known by its binary, as in a
    /// graph read afresh; an event about its state alone keeps the rest.
    #[test]
    fn a_change_of_properties_drops_the_ones_it_leaves_out() {
        let first = properties! {"application.id" => "x", "application.process.binary" => "zoom"};
        let second = properties! {"application.process.binary" => "zoom"};
        let mut kept = HashMap::new();
        take_properties(&mut kept, true, Some(first.dict()));
        assert_eq!(kept.len(), 2);
        take_properties(&mut kept, true, Some(second.dict()));
        let nothing = pw::properties::PropertiesBox::new();
        take_properties(&mut kept, false, Some(nothing.dict()));
        let left = ("application.process.binary".into(), "zoom".into());
        assert_eq!(kept, HashMap::from([left]));
    }

    /// Without a registry the graph stays empty while the server goes on
    /// answering: that is unknown, not "nobody".
    #[test]
    fn a_registry_error_wins_over_the_answer_that_follows_it() {
        let error = RefCell::new(None);
        let bound = HashSet::new();
        assert!(outcome(&error, false).is_none());
        // An object that ended before it was bound concerns itself only.
        note_error(&error, &bound, 9, -libc::ENOENT, "no global 40");
        note_error(&error, &bound, 9, -libc::ESTALE, "no global 40 any more");
        assert!(outcome(&error, true).unwrap().is_ok());
        note_error(
            &error,
            &bound,
            2,
            -libc::ENOSPC,
            "can't create registry resource",
        );
        assert!(outcome(&error, true).unwrap().is_err());
    }

    fn playback(pid: Option<&str>, serial: &str) -> Node {
        let mut properties = HashMap::from([
            ("media.class".to_owned(), "Stream/Output/Audio".to_owned()),
            ("object.serial".to_owned(), serial.to_owned()),
        ]);
        if let Some(pid) = pid {
            properties.insert("application.process.id".into(), pid.into());
        }
        Node {
            properties,
            running: Some(true),
            generation: 0,
        }
    }

    #[test]
    fn own_playback_is_left_out_of_system_capture_by_default() {
        let mut sink = playback(None, "1");
        sink.properties
            .insert("media.class".into(), "Audio/Sink".into());
        let nodes = HashMap::from([
            (10, sink),
            (11, playback(Some("500"), "51")), // BroScribe's ffplay
            (12, playback(Some("600"), "61")), // the meeting app
            (13, playback(Some("700"), "71")), // excluded by the caller
            (14, playback(None, "81")),        // anonymous
        ]);
        let mut own = OwnProcesses::new(|pid| pid == 500);
        let targets = capture_targets(&nodes, &HashMap::new(), &[], &mut own).unwrap();
        assert_eq!(
            targets,
            HashMap::from([
                (12, TargetIdentity::Serial("61".to_owned())),
                (13, TargetIdentity::Serial("71".to_owned())),
                (14, TargetIdentity::Serial("81".to_owned())),
            ])
        );
        // With explicit exclusions an anonymous stream cannot be attributed.
        assert!(capture_targets(&nodes, &HashMap::new(), &[700], &mut own).is_err());
        let mut identified = nodes;
        identified.remove(&14);
        let targets = capture_targets(&identified, &HashMap::new(), &[700], &mut own).unwrap();
        assert_eq!(
            targets,
            HashMap::from([(12, TargetIdentity::Serial("61".to_owned()))])
        );
    }

    /// An excluded player routed into a virtual sink reaches the speakers
    /// through the sink's forwarding output (a loopback/filter-chain stream
    /// owned by PipeWire): that output is not recorded, so the player's
    /// audio stays out and an app routed the same way is recorded once.
    #[test]
    fn forwarding_outputs_of_virtual_sinks_are_not_recorded() {
        let mut virtual_sink = playback(Some("50"), "2");
        virtual_sink
            .properties
            .insert("media.class".into(), "Audio/Sink".into());
        virtual_sink
            .properties
            .insert("node.virtual".into(), "true".into());
        let mut forward = playback(Some("50"), "3"); // PipeWire's own process
        forward
            .properties
            .insert("node.link-group".into(), "loopback-50-17".into());
        let mut filter = playback(Some("50"), "4");
        filter
            .properties
            .insert("node.link-group".into(), "filter-chain-50-18".into());
        let mut loopback = playback(Some("50"), "5");
        loopback
            .properties
            .insert("stream.is-loopback".into(), "true".into());
        let nodes = HashMap::from([
            (10, playback(Some("500"), "51")), // excluded player → virtual sink
            (11, playback(Some("600"), "61")), // meeting app → virtual sink
            (20, virtual_sink),
            (21, forward),
            (22, filter),
            (23, loopback),
        ]);
        let mut own = OwnProcesses::new(|pid| pid == 500);
        let targets = capture_targets(&nodes, &HashMap::new(), &[], &mut own).unwrap();
        assert_eq!(
            targets,
            HashMap::from([(11, TargetIdentity::Serial("61".to_owned()))])
        );
    }

    /// A per-app monitor fails when its stream ends (`node.dont-reconnect`):
    /// it is reaped once the target generation left the graph, while a failed
    /// clock monitor, or one whose original target generation is still present,
    /// ends the capture.
    #[test]
    fn monitors_of_ended_streams_are_reaped_not_fatal() {
        let s11 = TargetIdentity::Serial("110".into());
        let s12 = TargetIdentity::Serial("120".into());
        let s12_reused = TargetIdentity::Serial("121".into());
        let s13 = TargetIdentity::Serial("130".into());
        let present = |id, target: &TargetIdentity| id == 12 && target == &s12;
        assert_eq!(reaped_monitors(&[], present), Ok(vec![]));
        assert_eq!(
            reaped_monitors(&[(11, Some(&s11)), (13, Some(&s13))], present),
            Ok(vec![11, 13])
        );
        // Same numeric node ID with a different serial is a stale generation, not live loss.
        assert_eq!(
            reaped_monitors(&[(12, Some(&s12_reused))], present),
            Ok(vec![12])
        );
        assert_eq!(
            reaped_monitors(&[(11, Some(&s11)), (12, Some(&s12))], present),
            Err(12)
        );
        assert_eq!(
            reaped_monitors(&[(11, Some(&s11)), (CLOCK_MONITOR, None)], present),
            Err(CLOCK_MONITOR)
        );
        // The sink monitor fails the capture even if its id were "gone".
        assert_eq!(
            reaped_monitors(&[(CLOCK_MONITOR, None)], |_, _| false),
            Err(CLOCK_MONITOR)
        );
    }

    /// Non-sink `-ENOENT`/`-ESTALE` (vanished bind or dying-target monitor on
    /// both its stream proxy and Graph's monitor-node proxy) leaves the segment
    /// running; bound `Audio/Sink`, core, other-code, own-stream, and
    /// output-route failures still end it. Mic `Xrun` stays non-fatal.
    #[test]
    fn vanished_object_error_mid_recording_keeps_segment_while_own_stream_or_core_ends_it() {
        let error = RefCell::new(None);
        let mut bound_sinks = HashSet::new();
        if is_bound_sink_class(Some("Audio/Sink")) {
            bound_sinks.insert(9);
        }
        if is_bound_sink_class(Some("Stream/Input/Audio")) {
            bound_sinks.insert(16);
        }
        let s11 = TargetIdentity::Serial("110".into());
        let s12 = TargetIdentity::Serial("120".into());
        let present = |id, target: &TargetIdentity| id == 12 && target == &s12;

        // Pending bind race plus both WirePlumber `-ENOENT` deliveries on a
        // dying app's monitor (stream proxy 15 and Graph's monitor proxy 16).
        note_error(&error, &bound_sinks, 10, -libc::ENOENT, "no global 40");
        note_error(&error, &bound_sinks, 11, -libc::ESTALE, "stale global 41");
        note_error(&error, &bound_sinks, 15, -libc::ENOENT, "target not found");
        note_error(&error, &bound_sinks, 16, -libc::ENOENT, "target not found");
        assert!(check_segment_health(&error, 1, 1).is_ok());
        assert_eq!(reaped_monitors(&[(11, Some(&s11))], present), Ok(vec![11]));

        // Own stream errors and output-route changes still end the segment.
        assert_eq!(
            reaped_monitors(&[(CLOCK_MONITOR, None)], present),
            Err(CLOCK_MONITOR)
        );
        assert_eq!(reaped_monitors(&[(12, Some(&s12))], present), Err(12));
        assert!(check_segment_health(&error, 2, 1).is_err());

        // Unrelated bound `Audio/Sink`, core, and other error codes fail.
        for (id, code, msg) in [
            (9, -libc::ENOENT, "bound sink vanished"),
            (9, -libc::ESTALE, "bound sink stale"),
            (pw::core::PW_ID_CORE, -libc::ENOENT, "core gone"),
            (16, -libc::EPERM, "permission denied"),
        ] {
            let err = RefCell::new(None);
            note_error(&err, &bound_sinks, id, code, msg);
            assert!(check_segment_health(&err, 1, 1).is_err(), "{msg}");
        }

        let mic_fatal = |kind| mic_error_is_fatal(matches!(kind, cpal::ErrorKind::Xrun));
        assert!(!mic_fatal(cpal::ErrorKind::Xrun));
        assert!(mic_fatal(cpal::ErrorKind::DeviceChanged));
        assert!(mic_fatal(cpal::ErrorKind::DeviceNotAvailable));
        assert!(mic_fatal(cpal::ErrorKind::StreamInvalidated));
    }

    #[test]
    fn browser_audio_helpers_are_attributed_to_the_browser() {
        use crate::process_tree::ProcessInfo;
        let info = |pid| {
            let (parent, binary, helper) = match pid {
                1000 => (900, "chrome", false),
                1001 => (1000, "chrome", true),
                3000 => (900, "zoom", false),
                _ => return None,
            };
            Some(ProcessInfo {
                parent,
                binary: Some(binary.into()),
                helper,
            })
        };
        let mut users = vec![
            MicUser {
                pid: 1001,
                bundle_id: Some("chrome".into()),
                ..Default::default()
            },
            MicUser {
                pid: 3000,
                bundle_id: Some("zoom".into()),
                ..Default::default()
            },
        ];
        attribute_helpers(&mut users, info);
        assert_eq!(users[0].responsible_pid, Some(1000));
        assert_eq!(users[0].responsible_bundle_id.as_deref(), Some("chrome"));
        assert_eq!(users[1].responsible_pid, None);
    }

    /// Each graph revision used to re-read procfs for every playing process.
    /// A process is examined once while it keeps playing; once it stops it is
    /// forgotten, so a recycled PID is examined again.
    #[test]
    fn own_process_checks_are_reused_while_the_process_plays() {
        let probes = std::cell::RefCell::new(Vec::new());
        let mut own = OwnProcesses::new(|pid| {
            probes.borrow_mut().push(pid);
            pid == 500
        });
        let nodes = HashMap::from([
            (11, playback(Some("500"), "51")),
            (12, playback(Some("600"), "61")),
        ]);
        for _ in 0..3 {
            let targets = capture_targets(&nodes, &HashMap::new(), &[], &mut own).unwrap();
            assert_eq!(
                targets,
                HashMap::from([(12, TargetIdentity::Serial("61".to_owned()))])
            );
        }
        let sorted = |probes: &[u32]| {
            let mut probes = probes.to_vec();
            probes.sort_unstable();
            probes
        };
        assert_eq!(sorted(probes.borrow().as_slice()), [500, 600]);
        let without_500 = HashMap::from([(12, playback(Some("600"), "61"))]);
        capture_targets(&without_500, &HashMap::new(), &[], &mut own).unwrap();
        capture_targets(&nodes, &HashMap::new(), &[], &mut own).unwrap();
        assert_eq!(sorted(probes.borrow().as_slice()), [500, 500, 600]);
    }

    #[test]
    fn a_recycled_playback_pid_is_rechecked_when_its_last_stream_changes() {
        let ours = Cell::new(false);
        let mut own = OwnProcesses::new(|_| ours.get());
        let mut nodes = HashMap::from([
            (11, playback(Some("500"), "51")),
            (12, playback(Some("500"), "52")),
        ]);
        let mut count = |nodes: &HashMap<u32, Node>| {
            capture_targets(nodes, &HashMap::new(), &[], &mut own)
                .unwrap()
                .len()
        };
        assert_eq!(count(&nodes), 2);
        ours.set(true);
        nodes.get_mut(&11).unwrap().generation = 1;
        assert_eq!(count(&nodes), 2, "one stream still connects the revisions");
        nodes.remove(&12);
        nodes.get_mut(&11).unwrap().generation = 2;
        assert_eq!(count(&nodes), 0);
        ours.set(false);
        nodes.get_mut(&11).unwrap().generation = 3;
        assert_eq!(count(&nodes), 1);
    }
}
