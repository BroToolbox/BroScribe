//! Keeps one connection to the sound server that says who uses the microphone,
//! instead of a new one for each poll. A poll asks the server again over it;
//! only the idle check answers from memory. Before the first answer, after a
//! lost connection and while the server is silent the users are unknown (an
//! error), never "nobody", which would end a running recording.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use broscribe_platform::{Error, MicUser, Result};

/// The longest a poll waits for the server.
const ANSWER: Duration = Duration::from_secs(3);
/// A quiet connection is asked again this often: a hung server reports nothing.
const RESYNC: Duration = Duration::from_secs(5);
/// Wait between two attempts to connect.
const RETRY: Duration = Duration::from_secs(1);
/// Age at which the idle check stops believing the last list: a resync and the
/// longest the server may take to answer it.
const MAX_AGE: Duration = Duration::from_secs(12);
/// The worker and its connection end once nobody asked for this long.
const KEEP: Duration = Duration::from_secs(10);

/// The worker's last word.
struct Last {
    /// The polls made before the server was asked for it.
    polls: u64,
    at: Instant,
    users: std::result::Result<Vec<MicUser>, String>,
}

#[derive(Default)]
struct State {
    running: bool,
    polls: u64,
    asked: Option<Instant>,
    /// Ends the worker's wait.
    wake: Option<Box<dyn Fn() + Send>>,
    last: Option<Last>,
}

impl State {
    fn wanted(&self, now: Instant) -> bool {
        self.asked
            .is_some_and(|at| now.saturating_duration_since(at) < KEEP)
    }

    fn idle(&self, now: Instant) -> bool {
        self.last.as_ref().is_some_and(|last| {
            last.users.as_ref().is_ok_and(Vec::is_empty)
                && now.saturating_duration_since(last.at) < MAX_AGE
        })
    }
}

#[derive(Default)]
pub struct Watch {
    state: Mutex<State>,
    answered: Condvar,
}

impl Watch {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether no poll came since the `polls` this answers.
    fn publish(&self, polls: u64, users: Result<Vec<MicUser>>) -> bool {
        let mut state = self.lock();
        state.last = Some(Last {
            polls,
            at: Instant::now(),
            users: users.map_err(|e| e.to_string()),
        });
        self.answered.notify_all();
        state.polls == polls
    }

    /// Follows one open connection until it fails or nobody asks any more.
    /// `list` asks the server for the users; `wait` returns after a change, a
    /// `wake` from another thread (also one made before it) or the given time.
    pub fn follow(
        &self,
        wake: impl Fn() + Send + 'static,
        mut wait: impl FnMut(Duration),
        mut list: impl FnMut() -> Result<Vec<MicUser>>,
    ) -> Result<()> {
        self.lock().wake = Some(Box::new(wake));
        while self.lock().wanted(Instant::now()) {
            let polls = self.lock().polls;
            if self.publish(polls, Ok(list()?)) {
                wait(RESYNC);
            }
        }
        Ok(())
    }
}

/// Clears the worker's state however it ends, so the next poll starts another.
struct Worker(Arc<Watch>);

impl Drop for Worker {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        *state = State {
            polls: state.polls,
            ..Default::default()
        };
        self.0.answered.notify_all();
    }
}

#[derive(Default)]
pub struct MicWatch(Arc<Watch>);

impl MicWatch {
    /// Who uses the microphone, as the server confirms it after this call.
    /// `connect` runs on the worker's thread: it opens a connection and hands
    /// it to [`Watch::follow`].
    pub fn users(
        &self,
        connect: impl Fn(&Watch) -> Result<()> + Send + 'static,
    ) -> Result<Vec<MicUser>> {
        let mut state = self.0.lock();
        state.polls += 1;
        state.asked = Some(Instant::now());
        let poll = state.polls;
        if !state.running {
            let watch = self.0.clone();
            std::thread::Builder::new()
                .name("broscribe-mic-users".into())
                .spawn(move || work(&Worker(watch).0, connect))?;
            state.running = true;
        } else if let Some(wake) = &state.wake {
            wake();
        }
        let answers = |last: &Last| last.users.is_err() || last.polls >= poll;
        let (state, _) = self
            .0
            .answered
            .wait_timeout_while(state, ANSWER, |s| {
                s.running && !s.last.as_ref().is_some_and(answers)
            })
            .unwrap_or_else(PoisonError::into_inner);
        let why = match state.last.as_ref().filter(|last| answers(last)) {
            Some(Last {
                users: Ok(users), ..
            }) => return Ok(users.clone()),
            Some(Last {
                users: Err(why), ..
            }) => why,
            None => "the sound server does not answer",
        };
        Err(Error::io(
            "finding who uses the microphone",
            std::io::Error::other(why.to_owned()),
        ))
    }

    /// Whether nobody uses the microphone, known without waiting: the last
    /// list, which is good enough to go on idling and for nothing else.
    pub fn idle(&self) -> bool {
        let Ok(mut state) = self.0.state.try_lock() else {
            return false;
        };
        let now = Instant::now();
        let idle = state.idle(now);
        if idle {
            state.asked = Some(now);
        }
        idle
    }
}

fn work(watch: &Watch, connect: impl Fn(&Watch) -> Result<()>) {
    while watch.lock().wanted(Instant::now()) {
        if let Err(error) = connect(watch) {
            watch.publish(0, Err(error));
            std::thread::sleep(RETRY);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    type Users = Result<Vec<MicUser>>;

    /// A sound server: `None` while it is down.
    #[derive(Clone, Default)]
    struct Server {
        up: Arc<Mutex<Option<Vec<MicUser>>>>,
        stalled: Arc<AtomicBool>,
        change: Arc<Mutex<Option<mpsc::Sender<()>>>>,
        connections: Arc<AtomicUsize>,
    }

    impl Server {
        fn set(&self, users: Option<Vec<MicUser>>) {
            *self.up.lock().unwrap() = users;
        }

        /// Tells the open connection of a change.
        fn announce(&self) {
            let _ = self.change.lock().unwrap().as_ref().unwrap().send(());
        }

        fn poll(&self, watch: &MicWatch) -> Users {
            let server = self.clone();
            watch.users(move |watch| {
                let list = || {
                    while server.stalled.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    let up = server.up.lock().unwrap().clone();
                    up.ok_or_else(|| Error::Internal("connection lost".into()))
                };
                server.connections.fetch_add(1, Ordering::SeqCst);
                list()?;
                let (sender, changed) = mpsc::channel();
                *server.change.lock().unwrap() = Some(sender.clone());
                let wake = move || sender.send(()).unwrap_or_default();
                let wait = |limit| changed.recv_timeout(limit).unwrap_or_default();
                watch.follow(wake, wait, list)
            })
        }

        /// Waits until `done`.
        fn until(&self, done: impl Fn() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done() {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn call() -> Vec<MicUser> {
        vec![MicUser {
            pid: 7,
            ..Default::default()
        }]
    }
    fn in_call(users: &Users) -> bool {
        users.as_ref().is_ok_and(|users| *users == call())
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
        }
        assert!(watch.idle());
        server.set(Some(call()));
        server.announce();
        server.until(|| !watch.idle());
        assert!(in_call(&server.poll(&watch)));
        assert_eq!(server.connections.load(Ordering::SeqCst), 1);

        server.set(None);
        assert!(server.poll(&watch).is_err());
        assert!(!watch.idle());
        server.set(Some(call()));
        server.until(|| {
            let users = server.poll(&watch);
            assert!(users.is_err() || in_call(&users), "{users:?}");
            users.is_ok()
        });
        assert_eq!(server.connections.load(Ordering::SeqCst), 2);
    }

    /// The last seconds before an automatic stop: neither a call that took the
    /// microphone back unannounced nor a server that hangs reads as the
    /// "nobody" of a moment ago.
    #[test]
    fn a_poll_asks_the_server_again_and_only_idling_answers_from_memory() {
        let (server, watch) = (Server::default(), MicWatch::default());
        server.set(Some(Vec::new()));
        assert!(nobody(&server.poll(&watch)));
        server.set(Some(call()));
        assert!(watch.idle());
        assert!(in_call(&server.poll(&watch)));

        server.set(Some(Vec::new()));
        assert!(nobody(&server.poll(&watch)));
        server.stalled.store(true, Ordering::SeqCst);
        assert!(server.poll(&watch).is_err());
        server.stalled.store(false, Ordering::SeqCst);
        assert!(nobody(&server.poll(&watch)));
    }

    #[test]
    fn idling_does_not_believe_a_list_the_server_stopped_confirming() {
        let at = Instant::now();
        let state = State {
            last: Some(Last {
                polls: 0,
                at,
                users: Ok(Vec::new()),
            }),
            ..Default::default()
        };
        assert!(state.idle(at + RESYNC));
        assert!(!state.idle(at + MAX_AGE));
    }

    #[test]
    fn a_worker_that_ended_or_died_is_replaced_at_the_next_poll() {
        let (server, watch) = (Server::default(), MicWatch::default());
        let died = watch.users(|_| panic!("synthetic worker failure"));
        assert!(died.is_err());
        server.set(Some(Vec::new()));
        assert!(nobody(&server.poll(&watch)));

        // Nobody asked for a while: the next wake ends it.
        watch.0.lock().asked = Instant::now().checked_sub(KEEP);
        server.announce();
        server.until(|| !watch.0.lock().running);
        assert!(nobody(&server.poll(&watch)));
        assert_eq!(server.connections.load(Ordering::SeqCst), 2);
    }
}
