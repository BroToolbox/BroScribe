//! One checked selection per profile. Config reloads and local edits end
//! the old selection before waiting for disk, even if the same values return.

use std::{
    rc::Rc,
    sync::{Arc, Mutex, PoisonError, Weak},
};

use broscribe_core::config::VisualSettingsSnapshot;
use broscribe_platform::visual_context::{DesktopInterruptions, DesktopSubscription};
use futures::{
    channel::oneshot,
    future::{Either, select},
};
use gpui::{AppContext as _, Context, Entity, Subscription, Task};

use super::{PresentationShare, Purpose, VisualCapture, VisualPicker};
use crate::state::AppState;

#[derive(Default)]
pub(crate) struct VisualPolicy {
    // The watcher may expire the worker before the main loop processes a
    // batch. Never hold the lock over a read, a GPUI update or a disk access.
    active: Arc<Mutex<Option<Current>>>,
    desktop: Option<Box<dyn DesktopInterruptions>>,
    watch: Option<Watch>,
    probes: super::picker::Probes,
    edits: Rc<()>,
}

struct Current {
    token: Arc<()>,
    // Dropping the sole worker token also wakes GPUI exactly once.
    _ended: oneshot::Sender<()>,
}

struct Watch {
    end: Entity<()>,
    _desktop: Box<dyn DesktopSubscription>,
    _capture: Subscription,
    _cleanup: Task<()>,
}

pub(super) struct Binding {
    pub token: Weak<()>,
    pub expire: Arc<dyn Fn() + Send + Sync>,
    pub end: gpui::WeakEntity<()>,
    pub lease: Rc<Subscription>,
    pub probes: super::picker::Probes,
}

impl VisualPolicy {
    pub(crate) fn set_desktop(&mut self, desktop: Option<Box<dyn DesktopInterruptions>>) {
        self.revoke();
        self.desktop = desktop;
    }

    pub(crate) fn revoke(&mut self) {
        let expired = self
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        drop(expired);
        self.watch = None;
    }

    pub(super) fn arm(
        &mut self,
        capture: &VisualCapture,
        cx: &mut Context<AppState>,
    ) -> Option<(Binding, oneshot::Receiver<()>)> {
        let desktop = self.desktop.as_ref()?;
        let source = capture.end.upgrade()?;
        let (ended, wake) = oneshot::channel();
        let lifetime = Arc::new(());
        let token = Arc::downgrade(&lifetime);
        let previous = self
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(Current {
                token: lifetime,
                _ended: ended,
            });
        drop(previous);

        // A callback already in flight at removal belongs only to its
        // original selection. Never upgrade the worker token, even briefly.
        let active = Arc::downgrade(&self.active);
        let expected = token.clone();
        let interrupt = Arc::new(move || {
            if let Some(active) = active.upgrade() {
                let _expired = active
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take_if(|current| expected.ptr_eq(&Arc::downgrade(&current.token)));
            }
        });
        let cancel = interrupt.clone();
        // A failed check, abandoned chooser or dismissed panel releases
        // the last lease even when the audio session continues.
        let lease = Rc::new(Subscription::new(move || cancel()));
        let (ready, listening) = oneshot::channel();
        let observer = desktop.subscribe(interrupt.clone(), ready)?;
        let expire = interrupt.clone();
        let end = cx.new(|_| ());
        let marker = end.downgrade();
        let id = end.entity_id();
        self.watch = Some(Watch {
            end,
            _desktop: observer,
            _capture: cx.observe_release(&source, move |_, _, _| interrupt()),
            _cleanup: cx.spawn(async move |this, cx| {
                let _ = wake.await;
                let _ = this.update(cx, |state, _| {
                    let watch = &mut state.visual_policy.watch;
                    if watch.as_ref().is_some_and(|w| w.end.entity_id() == id) {
                        *watch = None;
                    }
                });
            }),
        });
        Some((
            Binding {
                token,
                expire,
                end: marker,
                lease,
                probes: self.probes.clone(),
            },
            listening,
        ))
    }

    pub(crate) fn watcher(&self) -> impl Fn() + Send + 'static {
        let active = Arc::downgrade(&self.active);
        move || {
            if let Some(active) = active.upgrade() {
                let _expired = active.lock().unwrap_or_else(PoisonError::into_inner).take();
            }
        }
    }

    /// Keep a guard for each outstanding edit, including edits in other windows.
    pub(crate) fn begin_edit(&mut self) -> Rc<()> {
        self.revoke();
        self.edits.clone()
    }
}

/// A meeting needs an uninterrupted window share in addition to audio.
pub enum VisualSource<'a> {
    Dictation,
    Presentation(&'a mut PresentationShare),
}

impl AppState {
    fn visual_source(&self, purpose: Purpose, cx: &Context<Self>) -> Option<VisualCapture> {
        if !self.data_dir_watched()
            || self.settings_library_mismatch().is_some()
            || Rc::strong_count(&self.visual_policy.edits) != 1
        {
            return None;
        }
        let requests = &self.config().visual_context;
        match purpose {
            Purpose::Meeting if requests.meetings => self.daemon()?.read(cx).visual_capture(),
            Purpose::Dictation if requests.dictation => {
                self.dictation()?.read(cx).session()?.visual_capture()
            }
            _ => None,
        }
    }

    /// Start only on user request. The in-memory settings can outlive a
    /// deleted, invalid or older file, and agent events may be delayed.
    /// Confirm both with the sources on a worker under the same deadline.
    pub fn visual_picker(
        &mut self,
        source: VisualSource<'_>,
        cx: &mut Context<Self>,
    ) -> Task<Option<VisualPicker>> {
        self.visual_policy.revoke();
        let purpose = match source {
            VisualSource::Dictation => Purpose::Dictation,
            VisualSource::Presentation(_) => Purpose::Meeting,
        };
        let Some(capture) = self.visual_source(purpose, cx) else {
            return Task::ready(None);
        };
        let Some(daemon) = self.daemon() else {
            return Task::ready(None);
        };
        let same_capture = daemon.read(cx).capture_check(capture.interval.clone());
        let clock = cx.background_executor().clone();
        let timeout = std::time::Duration::from_secs(3);
        let deadline = clock.now() + timeout;
        let limit = clock.timer(timeout);
        let Some((binding, listening)) = self.visual_policy.arm(&capture, cx) else {
            return Task::ready(None);
        };
        // Bind before the first await. Reusing the same window for a later
        // share cannot satisfy a pending request.
        let shared_window = match source {
            VisualSource::Dictation => None,
            VisualSource::Presentation(share) => Some(share.bind(binding.expire.clone())),
        };
        let data_dir = self.paths().data_dir.clone();
        cx.spawn(async move |this, cx| {
            // Connecting to the system bus must not block GPUI. A delayed
            // acknowledgement cannot start I/O for a replaced capture.
            let Either::Left((Ok(()), limit)) = select(listening, limit).await else {
                return None;
            };
            if clock.now() >= deadline || !capture.active() || binding.token.strong_count() == 0 {
                return None;
            }
            // Share the chooser's slot and the original deadline. Do not
            // keep the lease on a worker that may be stuck in the filesystem.
            let slot = binding.probes.acquire()?;
            let disk = cx.background_spawn(async move {
                let _slot = slot;
                let (snapshot, config) = VisualSettingsSnapshot::load(&data_dir)?;
                same_capture().then_some((snapshot, config, same_capture))
            });
            let Either::Left((Some((snapshot, config, same_capture)), _)) =
                select(disk, limit).await
            else {
                return None;
            };
            this.update(cx, |state, cx| {
                if clock.now() >= deadline
                    || !capture.active()
                    || binding.token.strong_count() == 0
                    || state.settings_library_mismatch().is_some()
                {
                    return None;
                }
                if &config != state.config() {
                    // A missed file event must not keep rejecting every
                    // subsequent attempt. Only the normal serialized loader
                    // can adopt changes. Never resume this request.
                    if config.revision() >= state.config().revision() {
                        state.schedule_config_reload(cx);
                    }
                    return None;
                }
                // Only an already presented one-shot result can enter
                // review. No new picker or acquisition is allowed there.
                let review_until = capture.review_until.clone();
                Some(VisualPicker::new(
                    capture,
                    binding,
                    shared_window,
                    config.visual_context,
                    move || {
                        snapshot.current()
                            && match review_until.get() {
                                None => same_capture(),
                                Some(end) => std::time::Instant::now() < *end,
                            }
                    },
                ))
            })
            .ok()?
        })
    }
}
