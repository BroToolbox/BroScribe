//! Event fan-out to IPC subscribers (plan §14.1): each subscriber has its
//! own bounded queue. Publishing never blocks and never waits on a
//! subscriber; when a queue is full its oldest event is dropped and the
//! subscriber receives a `lagged` marker with the count before its next
//! event.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

use crate::daemon::lock;

use broscribe_ipc::{Event, IpcError};
use tokio::sync::Notify;

/// Default per-subscriber queue length.
pub const DEFAULT_CAPACITY: usize = 256;

#[derive(Clone)]
pub struct EventBus {
    shared: Arc<BusShared>,
}

struct BusShared {
    capacity: usize,
    subs: Mutex<Subs>,
}

#[derive(Default)]
struct Subs {
    next_id: u64,
    queues: HashMap<u64, Arc<SubQueue>>,
}

struct SubQueue {
    /// The desktop app, which runs readers and shows notices; else a watcher.
    app: bool,
    state: Mutex<QueueState>,
    notify: Notify,
}

/// One published event shared across subscribers so large events are cloned
/// by reference and serialized to JSON at most once across all wire writers.
pub struct SharedEvent {
    event: Event,
    framed: OnceLock<Result<String, IpcError>>,
}

impl SharedEvent {
    fn new(event: Event) -> Self {
        Self {
            event,
            framed: OnceLock::new(),
        }
    }

    fn framed_line(&self) -> Result<&str, IpcError> {
        match self.framed.get_or_init(|| {
            let mut line = self.event.to_line()?;
            line.push('\n');
            Ok(line)
        }) {
            Ok(line) => Ok(line.as_str()),
            Err(error) => Err(error.clone()),
        }
    }
}

/// An item delivered to a subscriber: either a shared published event or a
/// per-subscriber `Lagged` marker.
#[derive(Clone)]
pub struct PublishedEvent(Arc<SharedEvent>);

impl PublishedEvent {
    pub fn event(&self) -> &Event {
        &self.0.event
    }

    /// The wire-framed JSON line (terminated with `\n`), serialized once and
    /// cached across every subscriber sharing this event.
    pub fn framed_line(&self) -> Result<&str, IpcError> {
        self.0.framed_line()
    }
}

#[derive(Default)]
struct QueueState {
    events: VecDeque<Arc<SharedEvent>>,
    dropped: u64,
    closed: bool,
}

impl QueueState {
    fn pop(&mut self) -> Option<PublishedEvent> {
        if self.dropped > 0 {
            let dropped = std::mem::take(&mut self.dropped);
            return Some(PublishedEvent(Arc::new(SharedEvent::new(Event::Lagged {
                dropped,
            }))));
        }
        self.events.pop_front().map(PublishedEvent)
    }
}

impl EventBus {
    pub fn new(capacity: usize) -> Self {
        Self {
            shared: Arc::new(BusShared {
                capacity: capacity.max(1),
                subs: Mutex::new(Subs::default()),
            }),
        }
    }

    /// The desktop app's subscription.
    pub fn subscribe(&self) -> Subscriber {
        self.add(true)
    }

    /// A subscription that only looks (CLI, MCP): never counted as the app.
    pub fn watch(&self) -> Subscriber {
        self.add(false)
    }

    fn add(&self, app: bool) -> Subscriber {
        let queue = Arc::new(SubQueue {
            app,
            state: Mutex::new(QueueState::default()),
            notify: Notify::new(),
        });
        let mut subs = lock(&self.shared.subs);
        let id = subs.next_id;
        subs.next_id += 1;
        subs.queues.insert(id, Arc::clone(&queue));
        Subscriber {
            id,
            queue,
            bus: Arc::clone(&self.shared),
        }
    }

    /// Queues `event` for every subscriber; never blocks on a subscriber.
    /// Returns how many open apps it was queued for.
    pub fn publish(&self, event: Event) -> usize {
        let subscribers = lock(&self.shared.subs);
        if subscribers.queues.is_empty() {
            return 0;
        }
        let shared = Arc::new(SharedEvent::new(event));
        let mut apps = 0;
        for q in subscribers.queues.values() {
            {
                let mut st = lock(&q.state);
                if st.closed {
                    continue;
                }
                while st.events.len() >= self.shared.capacity {
                    st.events.pop_front();
                    st.dropped += 1;
                }
                st.events.push_back(Arc::clone(&shared));
            }
            q.notify.notify_one();
            apps += usize::from(q.app);
        }
        apps
    }

    pub fn subscriber_count(&self) -> usize {
        lock(&self.shared.subs).queues.len()
    }

    /// Whether the desktop app is subscribed.
    pub fn app_open(&self) -> bool {
        lock(&self.shared.subs).queues.values().any(|q| q.app)
    }

    /// Ends every subscription (daemon shutdown).
    pub fn close(&self) {
        let subscribers = lock(&self.shared.subs);
        for q in subscribers.queues.values() {
            lock(&q.state).closed = true;
            q.notify.notify_one();
        }
    }
}

/// One subscriber's end; unsubscribes on drop.
pub struct Subscriber {
    id: u64,
    queue: Arc<SubQueue>,
    bus: Arc<BusShared>,
}

impl Subscriber {
    /// The next published item without waiting: a `lagged` marker first when
    /// events were dropped. `None` when the queue is empty.
    pub fn try_next_published(&self) -> Option<PublishedEvent> {
        lock(&self.queue.state).pop()
    }

    /// The next event without waiting: a `lagged` marker first when events
    /// were dropped. `None` when the queue is empty.
    pub fn try_next(&self) -> Option<Event> {
        self.try_next_published().map(|item| item.event().clone())
    }

    /// Waits for the next published item (sharing serialized wire lines across
    /// subscribers); `None` once the bus is closed and drained.
    pub async fn next_published(&mut self) -> Option<PublishedEvent> {
        loop {
            let notified = self.queue.notify.notified();
            {
                let mut state = lock(&self.queue.state);
                let item = state.pop();
                if item.is_some() || state.closed {
                    return item;
                }
            }
            notified.await;
        }
    }

    /// Waits for the next event; `None` once the bus is closed and drained.
    pub async fn next(&mut self) -> Option<Event> {
        self.next_published().await.map(|item| item.event().clone())
    }
}

impl Drop for Subscriber {
    fn drop(&mut self) {
        lock(&self.bus.subs).queues.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(n: u64) -> Event {
        Event::Lagged { dropped: 1000 + n }
    }

    #[test]
    fn slow_subscriber_lags_and_never_blocks_others() {
        let bus = EventBus::new(4);
        let slow = bus.subscribe();
        let fast = bus.subscribe();
        for n in 0..10 {
            bus.publish(ev(n));
            assert_eq!(fast.try_next(), Some(ev(n)));
        }
        // The slow one kept the 4 newest and learns that 6 were dropped.
        assert_eq!(slow.try_next(), Some(Event::Lagged { dropped: 6 }));
        for n in 6..10 {
            assert_eq!(slow.try_next(), Some(ev(n)));
        }
        assert_eq!(slow.try_next(), None);
    }

    #[test]
    fn publishing_with_a_never_reading_subscriber_stays_bounded() {
        let bus = EventBus::new(8);
        let _stuck = bus.subscribe();
        let start = std::time::Instant::now();
        for n in 0..100_000 {
            bus.publish(ev(n));
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        let q = lock(&bus.shared.subs)
            .queues
            .values()
            .next()
            .cloned()
            .unwrap();
        assert_eq!(lock(&q.state).events.len(), 8);
    }

    #[test]
    fn dropping_unsubscribes() {
        let bus = EventBus::new(4);
        let s = bus.subscribe();
        assert_eq!(bus.subscriber_count(), 1);
        drop(s);
        assert_eq!(bus.subscriber_count(), 0);
    }

    #[tokio::test]
    async fn next_wakes_on_publish_and_ends_on_close() {
        let bus = EventBus::new(1);
        let mut sub = bus.subscribe();
        let b = bus.clone();
        let task = tokio::spawn(async move {
            b.publish(ev(0));
            b.publish(ev(1));
            b.close();
        });
        assert_eq!(sub.next().await, Some(Event::Lagged { dropped: 1 }));
        assert_eq!(sub.next().await, Some(ev(1)));
        assert_eq!(sub.next().await, None);
        task.await.unwrap();
    }

    #[test]
    fn published_event_shares_single_serialized_line_across_subscribers() {
        let bus = EventBus::new(4);
        let sub_a = bus.subscribe();
        let sub_b = bus.subscribe();
        bus.publish(Event::Meters {
            me_dbfs: -18.0,
            others_dbfs: -120.0,
        });
        let a = sub_a.try_next_published().unwrap();
        let b = sub_b.try_next_published().unwrap();
        let line_a = a.framed_line().unwrap();
        let line_b = b.framed_line().unwrap();
        assert_eq!(line_a, line_b);
        assert!(
            std::ptr::eq(line_a.as_ptr(), line_b.as_ptr()),
            "all subscribers should share the same pre-serialized wire buffer"
        );
        assert!(line_a.ends_with('\n'));
    }
}
