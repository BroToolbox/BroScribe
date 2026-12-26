//! The app shell's platform behaviour (U22):
//!
//! - [`InstanceChannel`]: the desktop app's own single-instance channel, one
//!   per data folder (SHL-14). A second launch hands its request to the
//!   running app through it, so bringing the window forward never depends on
//!   the recording agent. The real channel is a Unix socket in a folder
//!   private to the user (peer user checked on every connection) or a
//!   Windows named pipe with a current-user ACL (peer SID checked on both
//!   ends), in `broscribe-platform-native`.
//! - [`AppActivation`]: the activation policy that gives the app a Dock icon
//!   and a ⌘-Tab entry while a regular window is open (SHL-15). It only has
//!   an effect on macOS; the app applies it through its UI toolkit.
//! - [`StatusIconPlace`]: where the app's status icon lives, for text that
//!   sends the user there.
//!
//! The wire format is one request line answered by one line:
//! [`HANDOFF_DONE`] once the running app has handled the request, anything
//! else (or nothing) when it couldn't.

use std::borrow::Cow;
use std::sync::mpsc;
use std::time::Duration;

use crate::{Error, Result};

/// `'…'`-quotes `s` for a POSIX shell when needed.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+:@,".contains(c))
    {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// Quotes a printed CLI argument for PowerShell (`powershell = true`) or POSIX.
pub fn cli_arg_quote(s: &str, powershell: bool) -> String {
    if powershell {
        if !s.is_empty()
            && !s.starts_with('-')
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || r"/\._-+:".contains(c))
        {
            s.to_owned()
        } else {
            let mut quoted = String::with_capacity(s.len() + 2);
            quoted.push('\'');
            for ch in s.chars() {
                quoted.push(ch);
                if matches!(ch, '\'' | '\u{2018}'..='\u{201b}') {
                    quoted.push(ch);
                }
            }
            quoted.push('\'');
            quoted
        }
    } else {
        shell_quote(s)
    }
}

/// What a second launch asks the running app to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandoffRequest {
    /// Bring the main window forward, opening it when it is closed.
    Show,
    NotificationStatus,
    RequestNotifications,
    AccessibilityStatus,
    RequestAccessibility,
    LibrarySwitchStatus,
    LibraryApplied,
    ReloadLibrary,
    Dock(DockCommand),
}

impl HandoffRequest {
    /// The request's line on the wire, without its newline.
    pub fn word(self) -> Cow<'static, str> {
        Cow::Borrowed(match self {
            Self::Show => "show",
            Self::NotificationStatus => "notification-status",
            Self::RequestNotifications => "request-notifications",
            Self::AccessibilityStatus => "accessibility-status",
            Self::RequestAccessibility => "request-accessibility",
            Self::LibrarySwitchStatus => "library-switch-status",
            Self::LibraryApplied => "library-applied",
            Self::ReloadLibrary => "reload-library",
            Self::Dock(command) => return command.word(),
        })
    }

    /// The request a line names; `None` for anything else.
    pub fn parse(line: &str) -> Option<Self> {
        match line.trim_end_matches(['\r', '\n']) {
            "show" => Some(Self::Show),
            "notification-status" => Some(Self::NotificationStatus),
            "request-notifications" => Some(Self::RequestNotifications),
            "accessibility-status" => Some(Self::AccessibilityStatus),
            "request-accessibility" => Some(Self::RequestAccessibility),
            "library-switch-status" => Some(Self::LibrarySwitchStatus),
            "library-applied" => Some(Self::LibraryApplied),
            "reload-library" => Some(Self::ReloadLibrary),
            word => DockCommand::parse(word).map(Self::Dock),
        }
    }
}

/// A Dock or jump-list action. Recording links carry the generation of
/// the recording state that produced them, even across a process handoff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockCommand {
    StartRecording(u64),
    StopRecording(u64),
    /// An older installed task carried only a command word.
    RefreshRecordingMenu,
    ShowRecordingControls,
    ReviewQueue,
}

impl DockCommand {
    pub fn word(self) -> Cow<'static, str> {
        Cow::Borrowed(match self {
            Self::StartRecording(generation) => return recording_link("record-start", generation),
            Self::StopRecording(generation) => return recording_link("record-stop", generation),
            Self::RefreshRecordingMenu => "refresh-recording-menu",
            Self::ShowRecordingControls => "recording-controls",
            Self::ReviewQueue => "review-queue",
        })
    }

    pub fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "record-start" | "record-stop" | "refresh-recording-menu" => Self::RefreshRecordingMenu,
            "recording-controls" => Self::ShowRecordingControls,
            "review-queue" => Self::ReviewQueue,
            _ => {
                let (command, generation) = word.split_once(':')?;
                let generation = parse_recording_generation(generation)?;
                match command {
                    "record-start" => Self::StartRecording(generation),
                    "record-stop" => Self::StopRecording(generation),
                    _ => return None,
                }
            }
        })
    }
}

/// The same fixed-width generation goes across the status click bridge and
/// the single-instance channel. The token carries no meeting or session text.
pub fn recording_link(command: &str, generation: u64) -> Cow<'static, str> {
    Cow::Owned(format!("{command}:{generation:016x}"))
}

pub fn parse_recording_generation(word: &str) -> Option<u64> {
    if word.len() != 16 || !word.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(word, 16).ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DockItem {
    pub command: DockCommand,
    pub label: &'static str,
}

/// Publishes Windows taskbar tasks through the native shell.
pub trait JumpList: Send + Sync {
    fn replace(&self, items: &[DockItem]) -> Result<()>;
}

/// The running app's answer once it handled a request.
pub const HANDOFF_DONE: &str = "done";
/// Its answer when it couldn't handle the request in time or didn't know it.
pub const HANDOFF_REFUSED: &str = "refused";
/// Longest request or answer line, newline included.
pub const HANDOFF_MAX_LINE: usize = 64;
/// How long the running app's channel waits for the app to handle a request
/// before it answers [`HANDOFF_REFUSED`].
pub const HANDOFF_HANDLE_WAIT: Duration = Duration::from_secs(5);
/// How long a second launch waits in all: for the running app's channel to
/// accept (it may still be starting), for the request to be handled and for
/// the answer.
pub const HANDOFF_TIMEOUT: Duration = Duration::from_secs(8);
/// Bounded wait for the listener thread to finish writing a handoff reply
/// before the app exits for a restart.
pub const HANDOFF_FLUSH_WAIT: Duration = Duration::from_millis(500);

/// Completes once the listener thread finishes flushing a `done` reply
/// (`true`), or drops the acknowledgement without a confirmed flush (`false`).
#[derive(Debug)]
pub struct HandoffAck(Option<futures::channel::oneshot::Sender<bool>>);

impl HandoffAck {
    pub fn flushed(mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(true);
        }
    }
}

impl Drop for HandoffAck {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(false);
        }
    }
}

/// Outcome of sending [`HANDOFF_DONE`] via [`Handoff::done_flushed`].
#[derive(Debug)]
pub enum HandoffDelivery {
    /// Reply was accepted by a channel that does not track wire flush (fakes).
    Delivered,
    /// Reply was accepted by the listener; resolves to `true` once flushed to
    /// the peer, or `false` if writing/flushing failed or the listener exited.
    Pending(futures::channel::oneshot::Receiver<bool>),
    /// The listener already timed out (replied `refused`) or closed before the
    /// app could answer.
    Expired,
}

/// One request delivered to the running app. [`Handoff::done`] answers the
/// second launch; dropping it unanswered refuses.
#[derive(Debug)]
pub struct Handoff {
    pub request: HandoffRequest,
    answered: mpsc::SyncSender<&'static str>,
    flushed: Option<futures::channel::oneshot::Receiver<bool>>,
}

impl Handoff {
    /// A request and the receiver its answer arrives on.
    pub fn new(request: HandoffRequest) -> (Self, mpsc::Receiver<&'static str>) {
        let (answered, receiver) = mpsc::sync_channel(1);
        (
            Self {
                request,
                answered,
                flushed: None,
            },
            receiver,
        )
    }

    /// A request paired with a writer acknowledgement that resolves once the
    /// listener thread has written the reply line.
    pub fn new_with_ack(
        request: HandoffRequest,
    ) -> (Self, mpsc::Receiver<&'static str>, HandoffAck) {
        let (answered, receiver) = mpsc::sync_channel(1);
        let (flush_tx, flush_rx) = futures::channel::oneshot::channel();
        (
            Self {
                request,
                answered,
                flushed: Some(flush_rx),
            },
            receiver,
            HandoffAck(Some(flush_tx)),
        )
    }

    /// The app handled the request.
    pub fn done(self) {
        self.reply(HANDOFF_DONE);
    }

    /// The app handled the request; returns [`HandoffDelivery`] distinguishing
    /// a tracked wire flush, an untracked delivery, and an expired/timed-out
    /// handoff where the listener already replied `refused`.
    pub fn done_flushed(self) -> HandoffDelivery {
        if self.answered.try_send(HANDOFF_DONE).is_err() {
            return HandoffDelivery::Expired;
        }
        match self.flushed {
            Some(rx) => HandoffDelivery::Pending(rx),
            None => HandoffDelivery::Delivered,
        }
    }

    /// Return a fixed protocol value to the caller.
    pub fn reply(self, value: &'static str) {
        let _ = self.answered.try_send(value);
    }
}

/// Where the running app's channel delivers second launches' requests.
pub type HandoffSender = futures::channel::mpsc::UnboundedSender<Handoff>;
/// Where the running app receives them, drained on its UI loop.
pub type HandoffReceiver = futures::channel::mpsc::UnboundedReceiver<Handoff>;

/// A new pair: the sender goes to [`InstanceChannel::listen`].
pub fn handoff_channel() -> (HandoffSender, HandoffReceiver) {
    futures::channel::mpsc::unbounded()
}

/// The next request, waiting for it on this thread; `None` once every
/// sender is gone. For tests: the app drains its receiver on the UI loop.
#[cfg(any(test, feature = "test-support"))]
pub fn next_handoff_blocking(requests: &mut HandoffReceiver) -> Option<Handoff> {
    loop {
        match requests.try_recv() {
            Ok(handoff) => return Some(handoff),
            Err(e) if e.is_closed() => return None,
            Err(_) => std::thread::sleep(Duration::from_millis(1)),
        }
    }
}

/// Hands the request `line` names to the app through `sender` and waits up
/// to `wait` for it to be handled; returns the answer line (no newline).
/// Untracked (in-memory/fake) channels answer through this so [`Handoff::done_flushed`]
/// resolves as [`HandoffDelivery::Delivered`] rather than dropping an unconfirmed ack.
pub fn answer_request(line: &str, sender: &HandoffSender, wait: Duration) -> &'static str {
    let Some(request) = HandoffRequest::parse(line) else {
        return HANDOFF_REFUSED;
    };
    let (handoff, answered) = Handoff::new(request);
    if sender.unbounded_send(handoff).is_err() {
        return HANDOFF_REFUSED;
    }
    answered.recv_timeout(wait).unwrap_or(HANDOFF_REFUSED)
}

/// Like [`answer_request`], also returning a [`HandoffAck`] the listener
/// completes once the reply line has been flushed to the peer.
pub fn answer_request_with_ack(
    line: &str,
    sender: &HandoffSender,
    wait: Duration,
) -> (&'static str, HandoffAck) {
    let Some(request) = HandoffRequest::parse(line) else {
        return (HANDOFF_REFUSED, HandoffAck(None));
    };
    let (handoff, answered, ack) = Handoff::new_with_ack(request);
    if sender.unbounded_send(handoff).is_err() {
        return (HANDOFF_REFUSED, HandoffAck(None));
    }
    match answered.recv_timeout(wait) {
        Ok(value) if value == HANDOFF_DONE => (value, ack),
        Ok(value) => (value, HandoffAck(None)),
        Err(_) => (HANDOFF_REFUSED, HandoffAck(None)),
    }
}

/// `Ok` when the running app answered that it handled the request.
pub fn check_answer(line: &str) -> Result<()> {
    if line.trim_end_matches(['\r', '\n']) == HANDOFF_DONE {
        Ok(())
    } else {
        Err(Error::Unsupported(
            "the running BroScribe didn't handle the request".into(),
        ))
    }
}

/// Kept by the running app while it listens; dropping it stops listening.
pub trait HandoffListener: Send {}

/// The desktop app's single-instance channel for one data folder (SHL-14).
/// Only the process holding the app instance lock listens.
pub trait InstanceChannel: Send + Sync {
    /// Starts accepting second launches' requests, delivered through
    /// `sender`. Fails when another process already listens here.
    fn listen(&self, sender: HandoffSender) -> Result<Box<dyn HandoffListener>>;

    /// Delivers `request` to the running app and waits, at most `timeout`,
    /// until it answers that it handled it. Retries while the running app
    /// isn't listening yet.
    fn send(&self, request: HandoffRequest, timeout: Duration) -> Result<()> {
        check_answer(&self.request(request, timeout)?)
    }

    /// Asks for a short typed reply from the same authenticated endpoint.
    fn request(&self, request: HandoffRequest, timeout: Duration) -> Result<String>;
}

/// Where the app's status icon lives, named in text that sends the user
/// there (3.19 decision 3: each platform's own place name).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusIconPlace {
    /// macOS: the menu bar.
    MenuBar,
    /// Windows: the notification area, often under ^ on the taskbar.
    NotificationArea,
    /// Linux with a StatusNotifierItem host.
    SystemTray,
    /// Linux without a StatusNotifierItem host: the icon shows nowhere.
    NoTrayHost,
}

/// The app's activation policy: whether it has a Dock icon, a ⌘-Tab entry
/// and its menu bar (macOS; other systems list each window on its own).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivationPolicy {
    Regular,
    Accessory,
}

/// Sets the activation policy and activates the app, on the UI loop that
/// owns the windows. `Cx` is that loop's context (GPUI's `App` in the app),
/// so this crate needs no UI toolkit; [`crate::fakes::FakeActivation`]
/// records the calls in tests.
pub trait AppActivation<Cx: ?Sized> {
    fn set_activation_policy(&self, policy: ActivationPolicy, cx: &mut Cx);
    /// Brings the app to the front (a deliberate open only).
    fn activate(&self, cx: &mut Cx);
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn requests_and_answers_have_one_line_each() {
        assert_eq!(HandoffRequest::Show.word(), "show");
        assert_eq!(HandoffRequest::parse("show"), Some(HandoffRequest::Show));
        assert_eq!(HandoffRequest::parse("show\n"), Some(HandoffRequest::Show));
        assert_eq!(
            HandoffRequest::parse("show\r\n"),
            Some(HandoffRequest::Show)
        );
        assert_eq!(HandoffRequest::parse("Show"), None);
        assert_eq!(HandoffRequest::parse("show more"), None);
        assert_eq!(HandoffRequest::parse(""), None);
        assert!(check_answer("done\n").is_ok());
        assert!(check_answer(HANDOFF_REFUSED).is_err());
        assert!(check_answer("").is_err());
        assert!(HANDOFF_HANDLE_WAIT < HANDOFF_TIMEOUT);
    }

    #[test]
    fn a_handled_request_is_answered_done() {
        let (sender, mut requests) = handoff_channel();
        let app = std::thread::spawn(move || {
            let handoff = next_handoff_blocking(&mut requests).unwrap();
            assert_eq!(handoff.request, HandoffRequest::Show);
            handoff.done();
        });
        assert_eq!(
            answer_request("show\n", &sender, Duration::from_secs(5)),
            HANDOFF_DONE
        );
        app.join().unwrap();
    }

    #[test]
    fn unknown_unhandled_or_undeliverable_requests_are_refused() {
        let (sender, mut requests) = handoff_channel();
        // Not a request: never delivered.
        assert_eq!(
            answer_request("open", &sender, Duration::from_secs(5)),
            HANDOFF_REFUSED
        );
        assert!(requests.try_recv().is_err(), "nothing was delivered");
        // Delivered but dropped without an answer.
        let app = std::thread::spawn(move || {
            let handoff = next_handoff_blocking(&mut requests).unwrap();
            drop(handoff);
            requests
        });
        assert_eq!(
            answer_request("show", &sender, Duration::from_secs(5)),
            HANDOFF_REFUSED
        );
        let requests = app.join().unwrap();
        // Delivered but never handled: refused once the wait is over.
        let started = Instant::now();
        assert_eq!(
            answer_request("show", &sender, Duration::from_millis(50)),
            HANDOFF_REFUSED
        );
        assert!(started.elapsed() >= Duration::from_millis(50));
        // Nobody receives any more.
        drop(requests);
        assert_eq!(
            answer_request("show", &sender, Duration::from_secs(5)),
            HANDOFF_REFUSED
        );
    }
}
