use std::io::Write as _;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};

use broscribe_platform::Result;
use wayland_client::backend::WaylandError;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1 as device, ext_data_control_manager_v1 as manager,
    ext_data_control_offer_v1 as offer, ext_data_control_source_v1 as source,
};

use super::poll;

const WRITE_IDLE: Duration = Duration::from_secs(2);
const UTF8: &str = "text/plain;charset=utf-8";
const PLAIN: &str = "text/plain";

pub struct Clipboard {
    stop: Arc<AtomicBool>,
    socket: Arc<Mutex<Option<OwnedFd>>>,
    wake: Option<OwnedFd>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Clipboard {
    pub fn copy(text: String) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let socket = Arc::new(Mutex::new(None));
        let worker_socket = socket.clone();
        let (read, write) = poll::pipe().map_err(|e| {
            broscribe_platform::Error::io("creating Wayland clipboard wake pipe", e)
        })?;
        let (ready, started) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("dictation-wayland-clipboard".into())
            .spawn(move || run(text, &ready, &stopped, &worker_socket, read))
            .map_err(|e| broscribe_platform::Error::io("starting Wayland clipboard owner", e))?;
        let owner = Self {
            stop,
            socket,
            wake: Some(write),
            worker: Some(worker),
        };
        if started.recv_timeout(Duration::from_secs(2)).is_err() {
            return Err(super::unsupported(
                "Wayland clipboard data-control owner is unavailable",
            ));
        }
        Ok(owner)
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake.take();
        let socket = self.socket.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(socket) = socket {
            unsafe { libc::shutdown(socket.as_raw_fd(), libc::SHUT_RDWR) };
            if let Some(worker) = self.worker.take() {
                worker.join().ok();
            }
        }
    }
}

struct State {
    text: String,
    cancelled: bool,
    wake: OwnedFd,
}

delegate_noop!(State: ignore wl_seat::WlSeat);
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
delegate_noop!(State: ignore manager::ExtDataControlManagerV1);
delegate_noop!(State: ignore offer::ExtDataControlOfferV1);

impl Dispatch<device::ExtDataControlDeviceV1, ()> for State {
    wayland_client::event_created_child!(State, device::ExtDataControlDeviceV1, [
        device::EVT_DATA_OFFER_OPCODE => (offer::ExtDataControlOfferV1, ()),
    ]);

    fn event(
        state: &mut Self,
        _: &device::ExtDataControlDeviceV1,
        event: device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            device::Event::Selection { id: Some(offer) }
            | device::Event::PrimarySelection { id: Some(offer) } => offer.destroy(),
            device::Event::Finished => state.cancelled = true,
            _ => {}
        }
    }
}

impl Dispatch<source::ExtDataControlSourceV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &source::ExtDataControlSourceV1,
        event: source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            source::Event::Send { mime_type, fd } if matches!(mime_type.as_str(), UTF8 | PLAIN) => {
                let fd_number = fd.as_raw_fd();
                let flags = unsafe { libc::fcntl(fd_number, libc::F_GETFL) };
                if flags < 0
                    || unsafe { libc::fcntl(fd_number, libc::F_SETFL, flags | libc::O_NONBLOCK) }
                        < 0
                {
                    return;
                }
                let mut file = std::fs::File::from(fd);
                let mut remaining = state.text.as_bytes();
                let mut deadline = Instant::now() + WRITE_IDLE;
                while !remaining.is_empty() && Instant::now() < deadline {
                    match file.write(remaining) {
                        Ok(0) => break,
                        Ok(bytes) => {
                            remaining = &remaining[bytes..];
                            deadline = Instant::now() + WRITE_IDLE;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            match poll::wait(
                                fd_number,
                                libc::POLLOUT,
                                Some(&state.wake),
                                Some(deadline),
                            ) {
                                Ok((events, false)) if events & libc::POLLOUT != 0 => {}
                                _ => break,
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
            source::Event::Cancelled => state.cancelled = true,
            _ => {}
        }
    }
}

fn run(
    text: String,
    ready: &mpsc::SyncSender<()>,
    stop: &AtomicBool,
    socket: &Mutex<Option<OwnedFd>>,
    wake: OwnedFd,
) {
    // A fresh connection owns the selection and closes it on drop. A
    // compositor without ext-data-control fails before any clipboard write.
    let Ok(connection) = Connection::connect_to_env() else {
        return;
    };
    {
        let mut socket = socket.lock().unwrap_or_else(|e| e.into_inner());
        if stop.load(Ordering::Acquire) {
            return;
        }
        let Ok(fd) = connection.backend().poll_fd().try_clone_to_owned() else {
            return;
        };
        *socket = Some(fd);
    }
    let Ok((globals, mut queue)) = registry_queue_init::<State>(&connection) else {
        return;
    };
    let qh = queue.handle();
    let Ok(seat) = globals.bind::<wl_seat::WlSeat, _, _>(&qh, 1..=1, ()) else {
        return;
    };
    let Ok(manager) = globals.bind::<manager::ExtDataControlManagerV1, _, _>(&qh, 1..=1, ()) else {
        return;
    };
    let device = manager.get_data_device(&seat, &qh, ());
    let source = manager.create_data_source(&qh, ());
    source.offer(UTF8.into());
    source.offer(PLAIN.into());
    if stop.load(Ordering::Acquire) {
        return;
    }
    device.set_selection(Some(&source));
    let mut state = State {
        text,
        cancelled: false,
        wake,
    };
    if queue.roundtrip(&mut state).is_err() || state.cancelled || ready.send(()).is_err() {
        return;
    }
    while !stop.load(Ordering::Acquire) && !state.cancelled {
        if queue.dispatch_pending(&mut state).is_err() || state.cancelled {
            break;
        }
        let interests = match queue.flush() {
            Ok(()) => libc::POLLIN,
            Err(WaylandError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {
                libc::POLLIN | libc::POLLOUT
            }
            Err(_) => break,
        };
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        match poll::wait(
            guard.connection_fd().as_raw_fd(),
            interests,
            Some(&state.wake),
            None,
        ) {
            Ok((events, false))
                if events & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) == 0 =>
            {
                if events & libc::POLLIN != 0 && guard.read().is_err() {
                    break;
                }
            }
            _ => break,
        }
    }
    source.destroy();
    device.destroy();
    manager.destroy();
    queue.flush().ok();
}
