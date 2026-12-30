//! One checked selection per profile. Config reloads and local edits end
//! the old selection before waiting for disk, even if the same values return.

use std::{
    rc::Rc,
    sync::{Arc, Mutex, PoisonError},
};

use gpui::{AppContext as _, Context, Entity, Task};

use super::{Purpose, VisualCapture, VisualPicker};
use crate::state::AppState;

#[derive(Default)]
pub(crate) struct VisualPolicy {
    // The watcher may expire the worker before the main loop processes a
    // batch. Never hold the lock over a read, a GPUI update or a disk access.
    active: Arc<Mutex<Option<Arc<()>>>>,
    end: Option<Entity<()>>,
    edits: Rc<()>,
}

impl VisualPolicy {
    pub(crate) fn revoke(&mut self) {
        self.active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        self.end = None;
    }

    pub(crate) fn watcher(&self) -> impl Fn() + Send + 'static {
        let active = Arc::downgrade(&self.active);
        move || {
            if let Some(active) = active.upgrade() {
                active.lock().unwrap_or_else(PoisonError::into_inner).take();
            }
        }
    }

    /// Keep a guard for each outstanding edit, including edits in other windows.
    pub(crate) fn begin_edit(&mut self) -> Rc<()> {
        self.revoke();
        self.edits.clone()
    }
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
    /// deleted, invalid or older file. Require a fresh matching disk read
    /// and the same capture on both sides of that read.
    pub fn visual_picker(
        &mut self,
        purpose: Purpose,
        cx: &mut Context<Self>,
    ) -> Task<Option<VisualPicker>> {
        self.visual_policy.revoke();
        let Some(capture) = self.visual_source(purpose, cx) else {
            return Task::ready(None);
        };
        let lifetime = Arc::new(());
        let policy = Arc::downgrade(&lifetime);
        *self
            .visual_policy
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(lifetime);
        let end = cx.new(|_| ());
        let marker = end.downgrade();
        self.visual_policy.end = Some(end);
        // A watcher notification can arrive before GPUI gets a chance to
        // run again. Arm the worker lifetime before dispatching any I/O.
        let disk = self.read_config_after_revocation(cx);
        cx.spawn(async move |this, cx| {
            let config = disk.await.ok()?;
            this.read_with(cx, |state, _| {
                (capture.active()
                    && policy.strong_count() != 0
                    && state.settings_library_mismatch().is_none()
                    && &config == state.config())
                .then(|| VisualPicker::new(capture, policy, marker, config.visual_context))
            })
            .ok()?
        })
    }
}
