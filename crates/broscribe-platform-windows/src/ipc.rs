//! Named-pipe building blocks of the daemon transport: the per-user pipe
//! name, its current-user-only security descriptor, peer SID checks on both
//! ends, and a deadline-bounded client stream. The OS-neutral protocol
//! client and the async listener live in `broscribe_platform_native::ipc`.
use crate::native::OwnedHandle;
use std::{
    ffi::c_void,
    io::{self, Read, Write},
    mem::size_of,
    os::windows::io::RawHandle,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        Security::{Authorization::*, *},
        Storage::FileSystem::*,
        System::{Pipes::*, Threading::*},
    },
    core::{PCWSTR, PWSTR},
};
fn io_error(e: windows::core::Error) -> io::Error {
    io::Error::from_raw_os_error((e.code().0 as u32 & 0xffff) as i32)
}
fn process_sid(process: HANDLE) -> io::Result<String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token).map_err(io_error)?;
        let token = OwnedHandle(token);
        let mut len = 0;
        let _ = GetTokenInformation(token.0, TokenUser, None, 0, &mut len);
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut data = vec![0usize; (len as usize).div_ceil(size_of::<usize>())];
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(data.as_mut_ptr().cast()),
            len,
            &mut len,
        )
        .map_err(io_error)?;
        let user = &*data.as_ptr().cast::<TOKEN_USER>();
        let mut text = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut text).map_err(io_error)?;
        let result = text
            .to_string()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
        result
    }
}
pub fn current_user_sid() -> io::Result<String> {
    unsafe { process_sid(GetCurrentProcess()) }
}
/// The daemon pipe for this user and `data_dir` (one endpoint per data
/// folder, like the Unix socket).
pub fn pipe_name(data_dir: &std::path::Path) -> io::Result<String> {
    Ok(crate::pipe_naming::pipe_name_for(
        &current_user_sid()?,
        data_dir,
    ))
}

/// Observe the first-instance claim without opening or creating a pipe.
pub fn agent_instance_held(data_dir: &std::path::Path) -> io::Result<bool> {
    let name = crate::wide(pipe_name(data_dir)?);
    // SAFETY: the pipe name is NUL-terminated and lives through the call.
    if unsafe { WaitNamedPipeW(PCWSTR(name.as_ptr()), NMPWAIT_NOWAIT) }.as_bool() {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error().map(|code| code as u32) {
        Some(code) if code == ERROR_SEM_TIMEOUT.0 => Ok(true), // All instances are busy.
        Some(code) if code == ERROR_FILE_NOT_FOUND.0 || code == ERROR_PATH_NOT_FOUND.0 => Ok(false),
        _ => Err(error),
    }
}

/// The desktop app's single-instance pipe for this user and `data_dir`
/// (SHL-14).
pub fn app_pipe_name(data_dir: &std::path::Path) -> io::Result<String> {
    Ok(crate::pipe_naming::app_pipe_name_for(
        &current_user_sid()?,
        data_dir,
    ))
}
fn check_peer(handle: HANDLE, server: bool) -> io::Result<()> {
    unsafe {
        let mut pid = 0;
        if server {
            GetNamedPipeServerProcessId(handle, &mut pid)
        } else {
            GetNamedPipeClientProcessId(handle, &mut pid)
        }
        .map_err(io_error)?;
        let process = OwnedHandle(
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).map_err(io_error)?,
        );
        if process_sid(process.0)? != current_user_sid()? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "named pipe peer is not the current user",
            ));
        }
        Ok(())
    }
}
/// `PermissionDenied` unless the client connected to the server pipe
/// instance `handle` runs as the current user.
pub fn verify_pipe_client(handle: RawHandle) -> io::Result<()> {
    check_peer(HANDLE(handle), false)
}

/// Current-user-only security attributes for pipe instances and private
/// helper folders. Keep the descriptor alive through the create call.
pub struct PipeSecurity {
    descriptor: PSECURITY_DESCRIPTOR,
    attributes: Box<SECURITY_ATTRIBUTES>,
}
// SAFETY: the descriptor is process-heap memory owned by this value and
// never thread-affine; Win32 reads it only during the create call.
unsafe impl Send for PipeSecurity {}
impl PipeSecurity {
    pub fn current_user() -> io::Result<Self> {
        Self::current_user_with_inheritance("")
    }

    pub(crate) fn private_directory() -> io::Result<Self> {
        Self::current_user_with_inheritance("OICI")
    }

    fn current_user_with_inheritance(inheritance: &str) -> io::Result<Self> {
        let sid = current_user_sid()?;
        let sddl = crate::wide(format!("D:P(A;{inheritance};GA;;;{sid})"));
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .map_err(io_error)?;
        let attributes = Box::new(SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        });
        Ok(Self {
            descriptor,
            attributes,
        })
    }
    pub(crate) fn attributes(&self) -> &SECURITY_ATTRIBUTES {
        &self.attributes
    }

    /// The `SECURITY_ATTRIBUTES` pointer for pipe creation.
    pub fn as_ptr(&mut self) -> *mut c_void {
        (&mut *self.attributes as *mut SECURITY_ATTRIBUTES).cast()
    }
}
impl Drop for PipeSecurity {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.descriptor.0)));
        }
    }
}

/// Whether a pipe-creation or accept failure is resource exhaustion that
/// only a pause can relieve.
pub fn is_resource_exhaustion(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(code) if code == ERROR_TOO_MANY_OPEN_FILES.0 as i32
            || code == ERROR_NO_SYSTEM_RESOURCES.0 as i32
            || code == ERROR_NOT_ENOUGH_MEMORY.0 as i32
    )
}

/// Longest pause while polling a nonblocking pipe.
const MAX_POLL: Duration = Duration::from_millis(20);

/// The only constructor authenticates the server's process-token SID before
/// returning; callers cannot accidentally send credentials to an impostor.
/// Reads and writes honour a caller deadline; without one, reads block.
pub struct WinPipeStream {
    handle: OwnedHandle,
    nonblocking: bool,
}
impl WinPipeStream {
    /// Connects to the daemon pipe of `data_dir` within `deadline`. A
    /// missing pipe is `NotFound`.
    pub fn connect(data_dir: &std::path::Path, deadline: Instant) -> io::Result<Self> {
        Self::connect_named(&pipe_name(data_dir)?, deadline)
    }
    /// Connects to the pipe `name` within `deadline`, authenticating its
    /// server's user. A missing pipe is `NotFound`.
    pub fn connect_named(name: &str, deadline: Instant) -> io::Result<Self> {
        let name = crate::wide(name);
        let open = || unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                // This applies from the open, before we know the server's SID.
                SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS,
                None,
            )
        };
        let handle = loop {
            match open() {
                Ok(handle) => break OwnedHandle(handle),
                Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() => {
                    let left = remaining(deadline)?;
                    let millis = left.as_millis().clamp(1, u128::from(u32::MAX - 1)) as u32;
                    // A busy pipe that frees no instance in time is a timeout;
                    // a vanished one is reported by the next open.
                    let _ = unsafe { WaitNamedPipeW(PCWSTR(name.as_ptr()), millis) };
                }
                Err(e) => return Err(io_error(e)),
            }
        };
        check_peer(handle.0, true)?;
        let mut stream = Self {
            handle,
            nonblocking: false,
        };
        stream.set_nonblocking(true)?;
        Ok(stream)
    }
    pub fn server_process_id(&self) -> io::Result<u32> {
        let mut pid = 0;
        unsafe { GetNamedPipeServerProcessId(self.handle.0, &mut pid) }.map_err(io_error)?;
        Ok(pid)
    }
    fn set_nonblocking(&mut self, nonblocking: bool) -> io::Result<()> {
        if self.nonblocking == nonblocking {
            return Ok(());
        }
        let mode = PIPE_READMODE_BYTE | if nonblocking { PIPE_NOWAIT } else { PIPE_WAIT };
        unsafe { SetNamedPipeHandleState(self.handle.0, Some(&mode), None, None) }
            .map_err(io_error)?;
        self.nonblocking = nonblocking;
        Ok(())
    }
    /// Reads at least one byte (0 at end of stream) before `deadline`;
    /// `None` blocks until data arrives.
    pub fn read_within(
        &mut self,
        bytes: &mut [u8],
        deadline: Option<Instant>,
    ) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let Some(deadline) = deadline else {
            self.set_nonblocking(false)?;
            return read_handle(self.handle.0, bytes, false);
        };
        self.set_nonblocking(true)?;
        poll_pipe(deadline, || read_handle(self.handle.0, bytes, true))
    }
    /// Writes all of `bytes` before `deadline`.
    pub fn write_all_within(&mut self, mut bytes: &[u8], deadline: Instant) -> io::Result<()> {
        while !bytes.is_empty() {
            let written = self.write_some_within(bytes, deadline)?;
            bytes = &bytes[written..];
        }
        Ok(())
    }
    /// Writes at least one byte of the nonempty `bytes` before `deadline`
    /// and returns how many; `TimedOut` only when none was written, so a
    /// caller resuming after it never loses or repeats bytes.
    pub fn write_some_within(&mut self, bytes: &[u8], deadline: Instant) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        self.set_nonblocking(true)?;
        poll_pipe(deadline, || write_handle(self.handle.0, bytes))
    }
    /// One response line (lifecycle commands), bounded in time and size.
    pub fn read_line(&mut self, timeout: Duration, max_bytes: usize) -> io::Result<String> {
        let deadline = Instant::now() + timeout;
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            if self.read_within(&mut byte, Some(deadline))? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            if byte[0] == b'\n' {
                return String::from_utf8(line)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
            }
            if line.len() >= max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "named pipe line too large",
                ));
            }
            line.push(byte[0]);
        }
    }
}
impl Read for WinPipeStream {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.read_within(bytes, None)
    }
}
impl Write for WinPipeStream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.set_nonblocking(false)?;
        write_handle(self.handle.0, bytes)
    }
    // Writes are synchronous; FlushFileBuffers would wait for the peer to read
    // and can deadlock a request/response protocol, so it is not a flush here.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn poll_pipe(
    deadline: Instant,
    mut attempt: impl FnMut() -> io::Result<usize>,
) -> io::Result<usize> {
    let mut pause = Duration::from_millis(1);
    loop {
        // Check before I/O, never after a successful partial transfer.
        remaining(deadline)?;
        match attempt() {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(pause.min(remaining(deadline)?));
                pause = (pause * 2).min(MAX_POLL);
            }
            result => return result,
        }
    }
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "named pipe deadline passed",
        ))
    } else {
        Ok(left)
    }
}

fn read_handle(handle: HANDLE, bytes: &mut [u8], nonblocking: bool) -> io::Result<usize> {
    if bytes.is_empty() {
        return Ok(0);
    }
    let mut read = 0;
    match unsafe { ReadFile(handle, Some(bytes), Some(&mut read), None) } {
        Ok(()) if read == 0 && nonblocking => Err(io::ErrorKind::WouldBlock.into()),
        Ok(()) => Ok(read as usize),
        Err(e) if e.code() == ERROR_BROKEN_PIPE.to_hresult() => Ok(0),
        Err(e) if e.code() == ERROR_NO_DATA.to_hresult() && nonblocking => {
            Err(io::ErrorKind::WouldBlock.into())
        }
        Err(e) => Err(io_error(e)),
    }
}

/// One write; a nonblocking pipe without room reports `WouldBlock`.
fn write_handle(handle: HANDLE, bytes: &[u8]) -> io::Result<usize> {
    if bytes.is_empty() {
        return Ok(0);
    }
    let mut written = 0;
    match unsafe { WriteFile(handle, Some(bytes), Some(&mut written), None) } {
        Ok(()) if written == 0 => Err(io::ErrorKind::WouldBlock.into()),
        Ok(()) => Ok(written as usize),
        Err(e) if e.code() == ERROR_NO_DATA.to_hresult() => {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe is closing"))
        }
        Err(e) => Err(io_error(e)),
    }
}

/// Switches an anonymous child pipe (stdin of a worker) to nonblocking
/// writes, so a stalled reader never blocks the sender thread.
pub fn set_pipe_nonblocking(handle: RawHandle) -> io::Result<()> {
    let mode = PIPE_READMODE_BYTE | PIPE_NOWAIT;
    unsafe { SetNamedPipeHandleState(HANDLE(handle), Some(&mode), None, None) }.map_err(io_error)
}

/// One nonblocking write to a pipe set up by [`set_pipe_nonblocking`].
pub fn write_nonblocking(handle: RawHandle, bytes: &[u8]) -> io::Result<usize> {
    write_handle(HANDLE(handle), bytes)
}

/// Maximum time `WM_ENDSESSION` waits for orderly shutdown (`daemon.finish()`)
/// before returning control to Windows.
const SESSION_END_GRACE: Duration = Duration::from_secs(5);

struct EndState {
    ended: bool,
    done: bool,
}

struct SessionEndShared {
    /// Valid `HWND` while the hidden window exists; cleared under this lock in
    /// `WM_NCDESTROY` so `Drop` never posts `WM_CLOSE` to a destroyed or
    /// recycled handle.
    live_hwnd: Mutex<Option<usize>>,
    state: Mutex<EndState>,
    done_cv: Condvar,
}

impl SessionEndShared {
    fn mark_done(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.done = true;
        self.done_cv.notify_all();
    }
}

/// Completion handle handed to the `WM_ENDSESSION` callback. Keep it alive
/// until orderly shutdown (stopping capture, flushing audio journals, closing
/// state) finishes; dropping it releases `WM_ENDSESSION` so Windows can finish
/// ending the session.
pub struct SessionEndAck {
    shared: Arc<SessionEndShared>,
}

impl Drop for SessionEndAck {
    fn drop(&mut self) {
        self.shared.mark_done();
    }
}

struct SessionEndState {
    on_end: Option<Box<dyn FnOnce(SessionEndAck) + Send>>,
    shared: Arc<SessionEndShared>,
}

/// Hidden top-level Win32 window on a dedicated message-pump thread that
/// translates `WM_ENDSESSION` into an orderly shutdown signal.
///
/// GUI-subsystem executables (`broscribed.exe`) do not receive
/// `CTRL_LOGOFF_EVENT` or `CTRL_SHUTDOWN_EVENT` without an attached console;
/// Windows notifies top-level windows via `WM_QUERYENDSESSION` / `WM_ENDSESSION`
/// instead. Dropping the watcher posts `WM_CLOSE` and joins the thread cleanly
/// on normal exit, while leaving an in-progress `WM_ENDSESSION` handler blocked
/// until its [`SessionEndAck`] is dropped.
pub struct SessionEndWatcher {
    shared: Arc<SessionEndShared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SessionEndWatcher {
    pub fn start(on_end: impl FnOnce(SessionEndAck) + Send + 'static) -> io::Result<Self> {
        let shared = Arc::new(SessionEndShared {
            live_hwnd: Mutex::new(None),
            state: Mutex::new(EndState {
                ended: false,
                done: false,
            }),
            done_cv: Condvar::new(),
        });
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<io::Result<()>>(1);
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("broscribe-session-end".into())
            .spawn(move || session_end_thread(Box::new(on_end), thread_shared, ready_tx))?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                shared,
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                Err(io::Error::other(
                    "session-end watcher stopped before startup",
                ))
            }
        }
    }
}

impl Drop for SessionEndWatcher {
    fn drop(&mut self) {
        use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.ended {
                // `WM_ENDSESSION` already fired and is waiting for `SessionEndAck`
                // to be dropped once `daemon.finish()` completes. Never mark done,
                // post `WM_CLOSE`, or join here (which would release Windows early
                // or deadlock the shutdown caller).
                return;
            }
            state.done = true;
            self.shared.done_cv.notify_all();
        }
        let mut posted = false;
        for attempt in 0..5 {
            // Hold `live_hwnd` across the asynchronous `PostMessageW` so
            // `WM_NCDESTROY` cannot finish destroying and recycling this `HWND`
            // underneath us.
            let post_result = {
                let hwnd = self
                    .shared
                    .live_hwnd
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                hwnd.map(|raw_hwnd| unsafe {
                    PostMessageW(
                        Some(HWND(raw_hwnd as *mut c_void)),
                        WM_CLOSE,
                        WPARAM(0),
                        LPARAM(0),
                    )
                })
            };
            match post_result {
                None | Some(Ok(())) => {
                    posted = true;
                    break;
                }
                Some(Err(_)) if attempt + 1 < 5 => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Some(Err(_)) => {}
            }
        }
        // Only join if the window was already gone or accepted `WM_CLOSE`;
        // avoiding an indefinite join if Windows rejected posting due to a
        // full message queue.
        if posted && let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn session_end_thread(
    on_end: Box<dyn FnOnce(SessionEndAck) + Send>,
    shared: Arc<SessionEndShared>,
    ready: std::sync::mpsc::SyncSender<io::Result<()>>,
) {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, MSG, RegisterClassW,
        WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
    };

    let class = crate::wide("BroScribe.Platform.SessionEnd");
    let module = match unsafe { GetModuleHandleW(None) } {
        Ok(module) => module,
        Err(error) => {
            let _ = ready.send(Err(io_error(error)));
            return;
        }
    };
    let window_class = WNDCLASSW {
        hInstance: module.into(),
        lpszClassName: PCWSTR(class.as_ptr()),
        lpfnWndProc: Some(session_end_wnd_proc),
        ..Default::default()
    };
    if unsafe { RegisterClassW(&window_class) } == 0
        && unsafe { GetLastError() } != ERROR_CLASS_ALREADY_EXISTS
    {
        let _ = ready.send(Err(io::Error::last_os_error()));
        return;
    }
    let mut init: Option<Box<SessionEndState>> = Some(Box::new(SessionEndState {
        on_end: Some(on_end),
        shared: Arc::clone(&shared),
    }));
    // Must be a hidden top-level window (not HWND_MESSAGE) so Windows delivers
    // `WM_QUERYENDSESSION` and `WM_ENDSESSION` broadcasts on logoff/shutdown.
    let hwnd = match unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            PCWSTR(class.as_ptr()),
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(module.into()),
            Some(std::ptr::from_mut(&mut init).cast()),
        )
    } {
        Ok(hwnd) => hwnd,
        Err(error) => {
            let _ = ready.send(Err(io_error(error)));
            return;
        }
    };
    *shared.live_hwnd.lock().unwrap_or_else(|e| e.into_inner()) = Some(hwnd.0 as usize);
    if ready.send(Ok(())).is_err() {
        let _ = unsafe { DestroyWindow(hwnd) };
        return;
    }
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        unsafe {
            let _ = DispatchMessageW(&msg);
        }
    }
    let still_live = shared
        .live_hwnd
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some();
    if still_live {
        let _ = unsafe { DestroyWindow(hwnd) };
    }
}

unsafe extern "system" fn session_end_wnd_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    use windows::Win32::UI::WindowsAndMessaging::{
        CREATESTRUCTW, DefWindowProcW, DestroyWindow, GWLP_USERDATA, GetWindowLongPtrW,
        PostQuitMessage, SetWindowLongPtrW, WM_CLOSE, WM_ENDSESSION, WM_NCCREATE, WM_NCDESTROY,
        WM_QUERYENDSESSION,
    };

    let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match message {
        WM_NCCREATE => {
            // SAFETY: CreateWindowExW synchronously passes our stack `Option<Box<_>>`.
            let init = unsafe {
                let create = &*(lparam.0 as *const CREATESTRUCTW);
                &mut *create.lpCreateParams.cast::<Option<Box<SessionEndState>>>()
            };
            let Some(boxed) = init.take() else {
                return Some(LRESULT(0));
            };
            let raw = Box::into_raw(boxed);
            unsafe {
                SetLastError(ERROR_SUCCESS);
                if SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw as isize) == 0
                    && GetLastError() != ERROR_SUCCESS
                {
                    drop(Box::from_raw(raw));
                    return Some(LRESULT(0));
                }
            }
            None
        }
        WM_QUERYENDSESSION => Some(LRESULT(1)),
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                let raw = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut SessionEndState;
                if !raw.is_null() {
                    // SAFETY: valid on this window's thread until `WM_NCDESTROY`.
                    let (shared, on_end) =
                        unsafe { (Arc::clone(&(*raw).shared), (*raw).on_end.take()) };
                    let already_done = {
                        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                        if state.done {
                            true
                        } else {
                            state.ended = true;
                            false
                        }
                    };
                    if !already_done && let Some(on_end) = on_end {
                        on_end(SessionEndAck {
                            shared: Arc::clone(&shared),
                        });
                        // Keep `WM_ENDSESSION` blocked (bounded) until the agent
                        // finishes stopping capture/flushing journals and drops
                        // `SessionEndAck`.
                        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                        let _ = shared
                            .done_cv
                            .wait_timeout_while(state, SESSION_END_GRACE, |s| !s.done);
                    }
                }
                // Stop the message pump after returning from `WM_ENDSESSION`;
                // `session_end_thread` destroys the window once `GetMessageW` exits.
                unsafe { PostQuitMessage(0) };
            }
            Some(LRESULT(0))
        }
        WM_CLOSE => {
            let _ = unsafe { DestroyWindow(hwnd) };
            Some(LRESULT(0))
        }
        WM_NCDESTROY => {
            let raw = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) } as *mut SessionEndState;
            if !raw.is_null() {
                // SAFETY: USERDATA owned this single Box allocation.
                let state = unsafe { Box::from_raw(raw) };
                // Clear `live_hwnd` before returning from `WM_NCDESTROY` so
                // user32 cannot recycle this handle while `Drop` still holds it.
                *state
                    .shared
                    .live_hwnd
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;
                drop(state);
            }
            unsafe { PostQuitMessage(0) };
            Some(LRESULT(0))
        }
        _ => None,
    }));
    match handled {
        Ok(Some(result)) => result,
        Ok(None) | Err(_) => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    #[test]
    fn expired_deadline_prevents_even_ready_pipe_io() {
        let mut bytes = Vec::new();
        let err = poll_pipe(Instant::now(), || bytes.write(b"request")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(bytes.is_empty());
    }

    #[test]
    fn session_end_watcher_handles_query_cancelled_and_waits_for_ack_on_confirmed_end_session() {
        use windows::Win32::UI::WindowsAndMessaging::{
            SendMessageW, WM_ENDSESSION, WM_QUERYENDSESSION,
        };

        // Dropping an idle watcher destroys the hidden window and joins cleanly.
        let idle = SessionEndWatcher::start(|_ack| {}).unwrap();
        drop(idle);

        let fired = Arc::new(AtomicBool::new(false));
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let flag = Arc::clone(&fired);
        let watcher = SessionEndWatcher::start(move |ack| {
            flag.store(true, Ordering::Release);
            let _ = ack_tx.send(ack);
        })
        .unwrap();
        let raw_hwnd = watcher
            .shared
            .live_hwnd
            .lock()
            .unwrap()
            .expect("live session-end HWND");
        let hwnd = HWND(raw_hwnd as *mut c_void);

        // WM_QUERYENDSESSION consents (returns 1) without triggering shutdown.
        let consent =
            unsafe { SendMessageW(hwnd, WM_QUERYENDSESSION, Some(WPARAM(0)), Some(LPARAM(0))) };
        assert_eq!(consent.0, 1);
        assert!(!fired.load(Ordering::Acquire));

        // WM_ENDSESSION with wParam == 0 (logoff cancelled) must not stop the agent.
        let _ = unsafe { SendMessageW(hwnd, WM_ENDSESSION, Some(WPARAM(0)), Some(LPARAM(0))) };
        assert!(!fired.load(Ordering::Acquire));

        // WM_ENDSESSION with wParam != 0 delivers `SessionEndAck` and stays
        // blocked until the ack is dropped, even after `SessionEndWatcher`
        // itself is dropped by `termination()`.
        let (returned_tx, returned_rx) = mpsc::sync_channel(1);
        let sender = std::thread::spawn(move || {
            let target = HWND(raw_hwnd as *mut c_void);
            let _ =
                unsafe { SendMessageW(target, WM_ENDSESSION, Some(WPARAM(1)), Some(LPARAM(0))) };
            let _ = returned_tx.send(());
        });

        let ack = ack_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("WM_ENDSESSION should deliver SessionEndAck");
        assert!(fired.load(Ordering::Acquire));
        assert!(
            returned_rx
                .recv_timeout(Duration::from_millis(150))
                .is_err(),
            "WM_ENDSESSION returned before SessionEndAck was dropped"
        );

        // Dropping the watcher must neither deadlock nor release WM_ENDSESSION.
        drop(watcher);
        assert!(
            returned_rx
                .recv_timeout(Duration::from_millis(100))
                .is_err(),
            "dropping SessionEndWatcher prematurely released WM_ENDSESSION"
        );

        // Dropping `ack` (matching `daemon.finish()` completing) releases it promptly.
        drop(ack);
        returned_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("WM_ENDSESSION should return once SessionEndAck drops");
        sender.join().unwrap();
    }
}
