//! Keeps the list of microphone users current over one connection, so that a
//! poll reads memory instead of connecting to PipeWire. A list counts only
//! while the server keeps confirming it: before the first answer, after a lost
//! connection and while the server is silent the users are unknown (an error),
//! never "nobody", which would end a running recording.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use broscribe_platform::{Error, MicUser, Result};

/// A quiet connection is asked again this often: a hung server reports nothing.
const RESYNC: Duration = Duration::from_secs(5);
/// Wait between two attempts to connect.
const RETRY: Duration = Duration::from_secs(1);
/// Age at which a list nobody confirmed is unknown: a resync and the longest
/// the server may take to answer it.
const MAX_AGE: Duration = Duration::from_secs(12);
/// The worker and its connection end once nobody asked for this long.
const KEEP: Duration = Duration::from_secs(10);

#[derive(Default)]
struct State {
    running: bool,
    asked: Option<Instant>,
    /// The worker's last word and when it had it; `None` before the first.
    last: Option<(Instant, std::result::Result<Vec<MicUser>, String>)>,
}

impl State {
    fn answer(&self, now: Instant) -> Result<Vec<MicUser>> {
        let why = match &self.last {
            Some((at, Ok(users))) if now.saturating_duration_since(*at) < MAX_AGE => {
                return Ok(users.clone());
            }
            Some((_, Err(why))) => why,
            _ => "the sound server does not answer",
        };
        Err(Error::io(
            "finding who uses the microphone",
            std::io::Error::other(why.to_owned()),
        ))
    }
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    answered: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn publish(&self, users: Result<Vec<MicUser>>) {
        self.lock().last = Some((Instant::now(), users.map_err(|e| e.to_string())));
        self.answered.notify_all();
    }

    fn wanted(&self) -> bool {
        self.lock().asked.is_some_and(|at| at.elapsed() < KEEP)
    }
}

/// Clears the worker's state however it ends, so the next poll starts another.
struct Worker(Arc<Shared>);

impl Drop for Worker {
    fn drop(&mut self) {
        *self.0.lock() = State::default();
        self.0.answered.notify_all();
    }
}

#[derive(Default)]
pub struct MicWatch(Arc<Shared>);

impl MicWatch {
    /// Who uses the microphone. `connect` opens a connection on the worker's
    /// thread; what it returns waits up to the given time for a change and
    /// then lists the users as the server confirms them, or fails for good.
    pub fn users<N>(&self, connect: impl Fn() -> Result<N> + Send + 'static) -> Result<Vec<MicUser>>
    where
        N: FnMut(Duration) -> Result<Vec<MicUser>> + 'static,
    {
        let mut state = self.0.lock();
        state.asked = Some(Instant::now());
        if !state.running {
            let shared = self.0.clone();
            std::thread::Builder::new()
                .name("broscribe-mic-users".into())
                .spawn(move || work(&Worker(shared).0, connect))?;
            state.running = true;
        }
        let (state, _) = self
            .0
            .answered
            .wait_timeout_while(state, MAX_AGE, |s| s.running && s.last.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        state.answer(Instant::now())
    }

    /// Whether nobody uses the microphone, known without waiting.
    pub fn idle(&self) -> bool {
        let Ok(mut state) = self.0.state.try_lock() else {
            return false;
        };
        let now = Instant::now();
        let idle = state.answer(now).is_ok_and(|users| users.is_empty());
        if idle {
            state.asked = Some(now);
        }
        idle
    }
}

fn work<N>(shared: &Shared, connect: impl Fn() -> Result<N>)
where
    N: FnMut(Duration) -> Result<Vec<MicUser>>,
{
    let follow = || -> Result<()> {
        let mut next = connect()?;
        let mut wait = Duration::ZERO;
        while shared.wanted() {
            shared.publish(Ok(next(wait)?));
            wait = RESYNC;
        }
        Ok(())
    };
    while shared.wanted() {
        if let Err(error) = follow() {
            shared.publish(Err(error));
            std::thread::sleep(RETRY);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    type Users = Result<Vec<MicUser>>;

    /// A sound server: `None` while it is down. A connection sees each change
    /// sent to it and fails once its sender is gone.
    #[derive(Clone, Default)]
    struct Server {
        up: Arc<Mutex<Option<Vec<MicUser>>>>,
        change: Arc<Mutex<Option<mpsc::Sender<()>>>>,
        connections: Arc<AtomicUsize>,
    }

    impl Server {
        fn set(&self, users: Option<Vec<MicUser>>) {
            let up = users.is_some();
            *self.up.lock().unwrap() = users;
            let mut change = self.change.lock().unwrap();
            if up {
                let _ = change.as_ref().map(|change| change.send(()));
            } else {
                *change = None;
            }
        }

        fn poll(&self, watch: &MicWatch) -> Users {
            let server = self.clone();
            watch.users(move || {
                let lost = || Error::Internal("connection lost".into());
                server.connections.fetch_add(1, Ordering::SeqCst);
                server.up.lock().unwrap().as_ref().ok_or_else(lost)?;
                let (sender, changed) = mpsc::channel();
                *server.change.lock().unwrap() = Some(sender);
                let up = server.up.clone();
                Ok(move |wait| {
                    if changed.recv_timeout(wait) == Err(mpsc::RecvTimeoutError::Disconnected) {
                        return Err(lost());
                    }
                    up.lock().unwrap().clone().ok_or_else(lost)
                })
            })
        }

        /// Polls until `done`; every answer on the way must satisfy `allowed`.
        fn until(&self, watch: &MicWatch, allowed: fn(&Users) -> bool, done: fn(&Users) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let users = self.poll(watch);
                if done(&users) {
                    return;
                }
                assert!(allowed(&users) && Instant::now() < deadline, "{users:?}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn in_call(users: &Users) -> bool {
        users.as_ref().is_ok_and(|users| users.len() == 1)
    }
    fn nobody(users: &Users) -> bool {
        users.as_ref().is_ok_and(Vec::is_empty)
    }

    /// The server restarts in a call: the call is known, then nothing is, then
    /// the call again. "Nobody" on the way would end the recording.
    #[test]
    fn polls_share_a_connection_and_a_lost_one_is_unknown_never_nobody() {
        let (server, watch) = (Server::default(), MicWatch::default());
        assert!(!watch.idle(), "nothing is known before the first answer");
        server.set(Some(Vec::new()));
        for _ in 0..60 {
            assert!(nobody(&server.poll(&watch)));
            assert!(watch.idle());
        }
        assert_eq!(server.connections.load(Ordering::SeqCst), 1);

        let call = vec![MicUser {
            pid: 7,
            ..Default::default()
        }];
        server.set(Some(call.clone()));
        server.until(&watch, nobody, in_call);
        assert!(!watch.idle());

        server.set(None);
        server.until(&watch, in_call, Users::is_err);
        assert!(!watch.idle());
        server.set(Some(call));
        server.until(&watch, Users::is_err, in_call);
        assert_eq!(server.connections.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_list_the_server_stopped_confirming_is_unknown() {
        let now = Instant::now();
        let state = State {
            last: Some((now, Ok(Vec::new()))),
            ..Default::default()
        };
        assert!(nobody(&state.answer(now + RESYNC)));
        assert!(state.answer(now + MAX_AGE).is_err());
        assert!(State::default().answer(now).is_err());
    }

    #[test]
    fn a_worker_that_died_is_replaced_at_the_next_poll() {
        let (server, watch) = (Server::default(), MicWatch::default());
        let died = watch.users(|| {
            let connection = |_: Duration| -> Users { panic!("synthetic worker failure") };
            Ok(connection)
        });
        assert!(died.is_err());
        server.set(Some(Vec::new()));
        server.until(&watch, Users::is_err, nobody);
    }
}
