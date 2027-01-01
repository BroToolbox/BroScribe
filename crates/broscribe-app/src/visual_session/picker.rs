//! Window choices are hints only. The host must independently observe the
//! chosen window and document before consent and on every subsequent read.

use std::{sync::Arc, time::Duration};

use broscribe_core::config::{VisualAppId, VisualContextRequests};
use broscribe_platform::{
    FocusedControl, TargetApp, WindowInspector,
    visual_context::{DocumentProbe, Region, WindowCandidate},
};
use futures::future::{Either, LocalBoxFuture, select};
use gpui::{App, AppContext as _};

use super::{Purpose, Scope, Target, VisualCapture, VisualPicker};

pub(super) struct Editor {
    window: EditorWindow,
    control: FocusedControl,
}

// Enumeration needs the window identity only. Keep the native control
// handle with the picker even if a platform call never returns.
#[derive(Clone)]
struct EditorWindow {
    pid: u32,
    window_id: u64,
    bundle_id: Option<String>,
}

impl VisualCapture {
    /// The shortcut's original field remains authoritative after the
    /// one-shot attempt has been spent. Don't take a new capture here.
    pub(super) fn matches_editor(&self, scope: &Scope) -> bool {
        let Some(editor) = &self.editor else {
            return false;
        };
        let target = &scope.target;
        self.active()
            && self.profile == scope.profile
            && scope.purpose == Purpose::Dictation
            && scope.valid()
            && !scope.allow_local_ocr
            && editor.window.pid == target.pid
            && editor.window.window_id == target.window_id
            && editor.window.bundle_id.as_ref() == Some(&target.app_id)
            && target.editor.as_ref() == Some(&editor.control)
    }

    pub(super) fn editor_window(&self) -> Option<(u32, u64)> {
        let window = &self.editor.as_ref()?.window;
        Some((window.pid, window.window_id))
    }

    /// Use the shortcut's original field, never the frontmost window at
    /// picker time. Don't retain a display name or fetch the editor value.
    pub(crate) fn for_editor(mut self, target: &TargetApp) -> Option<Self> {
        if self.purpose() != Purpose::Dictation
            || self.dictation_read.spent()
            || target.secure_input
            || target.pid == 0
            || target.pid == std::process::id()
        {
            return None;
        }
        self.editor = Some(Editor {
            window: EditorWindow {
                pid: target.pid,
                window_id: target.window_id.filter(|id| *id != 0)?,
                bundle_id: target.bundle_id.clone(),
            },
            control: target.control.clone()?,
        });
        Some(self)
    }
}

/// One frozen list per request. A refresh needs a new picker, invalidating
/// callbacks for the previous list even if the same row number is reused.
pub struct WindowList {
    pub(super) picker: VisualPicker,
    pub(super) inspector: Arc<dyn WindowInspector>,
    windows: Vec<WindowCandidate>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Area {
    WholeWindow,
    Region(Region),
}

/// Only this row survives the metadata check. No area has been chosen yet.
pub(super) struct BoundWindow {
    pub(super) picker: VisualPicker,
    pub(super) target: Target,
    pub(super) probe: Arc<DocumentProbe>,
}

/// Keep the selection immutable through consent. A caller can supply live
/// evidence but cannot replace the selected area with a larger one.
pub struct VisualSelection {
    pub(super) picker: VisualPicker,
    pub(super) scope: Scope,
    pub(super) probe: Arc<DocumentProbe>,
}

impl VisualSelection {
    pub fn scope(&self) -> &Scope {
        &self.scope
    }
}

/// A replacement request shares the same slot. Dropping its task cannot
/// free a slot still held by a blocking platform call.
#[derive(Clone, Default)]
pub(super) struct Probes(Arc<futures::lock::Mutex<()>>);

impl Probes {
    pub(super) fn acquire(&self) -> Option<impl Send + use<>> {
        self.0.try_lock_owned()
    }
}

const PROBE_LIMIT: Duration = Duration::from_secs(3);

impl VisualPicker {
    pub(super) fn probe<T: Send + Unpin + 'static>(
        &self,
        cx: &App,
        inspect: impl FnOnce(&dyn Fn() -> bool) -> T + Send + 'static,
    ) -> LocalBoxFuture<'static, Option<T>> {
        if !self.active() {
            return Box::pin(std::future::ready(None));
        }
        let Some(slot) = self.probes.acquire() else {
            return Box::pin(std::future::ready(None));
        };
        let session = self.session.clone();
        let worker_session = session.clone();
        let clock = cx.background_executor().clone();
        let worker_clock = clock.clone();
        let deadline = clock.now() + PROBE_LIMIT;
        let limit = clock.timer(PROBE_LIMIT);
        let work = cx.background_spawn(async move {
            let _slot = slot;
            let current = || worker_session.active() && worker_clock.now() < deadline;
            if !current() || !worker_session.settings_current() || !current() {
                return None;
            }
            let result = inspect(&current);
            (current() && worker_session.settings_current() && current()).then_some(result)
        });
        // Check the deadline in the consuming task. A separate foreground
        // task can finish in time but leave its result queued behind UI work.
        Box::pin(async move {
            match select(work, limit).await {
                Either::Left((result, _)) if session.active() && clock.now() < deadline => result,
                _ => None,
            }
        })
    }

    /// Enumerate off the UI thread after the session and settings checks.
    /// No fallback to meeting detection, which may collect titles.
    pub fn windows(
        self,
        inspector: Box<dyn WindowInspector>,
        cx: &App,
    ) -> LocalBoxFuture<'static, broscribe_platform::Result<WindowList>> {
        let filter = self.filter();
        let unavailable = crate::i18n::t(crate::i18n::Key::VisualListUnavailable, cx);
        let inspector = Arc::<dyn WindowInspector>::from(inspector);
        let source = inspector.clone();
        let work = self.probe(cx, move |_| {
            source.document_windows().map(|rows| filter.apply(rows))
        });
        Box::pin(async move {
            let windows = work
                .await
                .ok_or_else(|| broscribe_platform::Error::Service {
                    code: "window_list_unavailable",
                    message: unavailable.into(),
                })??;
            Ok(WindowList {
                picker: self,
                inspector,
                windows,
            })
        })
    }

    fn filter(&self) -> Filter {
        Filter {
            purpose: self.purpose,
            shared_window: self.shared_window.clone(),
            requests: self.requests.clone(),
            editor: self.editor.as_ref().map(|editor| editor.window.clone()),
        }
    }

    #[cfg(test)]
    pub(super) fn test_windows(self, inspector: Arc<dyn WindowInspector>) -> WindowList {
        let windows = self.filter().apply(inspector.document_windows().unwrap());
        WindowList {
            picker: self,
            inspector,
            windows,
        }
    }
}

// Keep the lease on the UI loop. A hung inspector must never retain it.
struct Filter {
    purpose: Purpose,
    shared_window: Option<WindowCandidate>,
    requests: VisualContextRequests,
    editor: Option<EditorWindow>,
}

impl Filter {
    fn accepts(&self, window: &WindowCandidate) -> bool {
        if window.pid == 0
            || window.pid == std::process::id()
            || window.window_id == 0
            || !VisualAppId::parse(&window.app_id)
                .is_ok_and(|id| !self.requests.excluded_apps.contains(&id))
        {
            return false;
        }
        match (self.purpose, &self.editor, &self.shared_window) {
            (Purpose::Meeting, None, Some(row)) => self.requests.meetings && row == window,
            (Purpose::Dictation, Some(field), None) => {
                self.requests.dictation
                    && field.pid == window.pid
                    && field.window_id == window.window_id
                    && field
                        .bundle_id
                        .as_ref()
                        .is_none_or(|id| id == &window.app_id)
            }
            _ => false,
        }
    }

    fn apply(&self, mut windows: Vec<WindowCandidate>) -> Vec<WindowCandidate> {
        // An ambiguous native ID cannot distinguish two rows. Reject both,
        // including a disagreement about an excluded owner.
        windows.sort_unstable_by_key(|w| w.window_id);
        let mut unique = Vec::new();
        for group in windows.chunk_by(|a, b| a.window_id == b.window_id) {
            if let [window] = group
                && self.accepts(window)
            {
                unique.push(window.clone());
            }
        }
        unique.sort_by(|a, b| a.app_id.cmp(&b.app_id));
        unique
    }
}

impl WindowList {
    pub fn entries(&self) -> &[WindowCandidate] {
        if self.picker.active() {
            &self.windows
        } else {
            &[]
        }
    }

    #[cfg(test)]
    pub(super) fn select(
        self,
        index: usize,
        current: Target,
        area: Area,
        allow_local_ocr: bool,
    ) -> Option<VisualSelection> {
        let target = current.clone();
        let probe = DocumentProbe::new(
            self.entries().get(index)?.clone(),
            self.inspector.clone(),
            Box::new(move |_, _| Some(target.clone())),
            None,
        );
        self.bind(index, current, probe)?
            .select(area, allow_local_ocr)
    }

    /// Consume the exact list from which the user chose. The observation
    /// must describe the entire window before the user crops it.
    pub(super) fn bind(
        self,
        index: usize,
        current: Target,
        probe: Arc<DocumentProbe>,
    ) -> Option<BoundWindow> {
        let chosen = self.entries().get(index)?;
        if current.app_id != chosen.app_id
            || current.pid != chosen.pid
            || current.window_id != chosen.window_id
            || current.region.is_some()
            || current.editor.as_ref() != self.picker.editor.as_ref().map(|field| &field.control)
            || !self.picker.scope(current.clone(), false).valid()
        {
            return None;
        }
        Some(BoundWindow {
            picker: self.picker,
            target: current,
            probe,
        })
    }
}

impl BoundWindow {
    pub(super) fn scope(&self, area: Area, allow_local_ocr: bool) -> Scope {
        let mut current = self.target.clone();
        current.region = match area {
            Area::WholeWindow => None,
            Area::Region(region) => Some(region),
        };
        self.picker.scope(current, allow_local_ocr)
    }

    /// A bad rectangle must never turn into whole-window consent.
    pub(super) fn select(self, area: Area, allow_local_ocr: bool) -> Option<VisualSelection> {
        let scope = self.scope(area, allow_local_ocr);
        scope.valid().then_some(VisualSelection {
            picker: self.picker,
            scope,
            probe: self.probe,
        })
    }
}
