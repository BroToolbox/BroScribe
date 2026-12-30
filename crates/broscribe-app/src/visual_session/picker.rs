//! Window choices are hints only. The host must independently observe the
//! chosen window and document before consent and on every subsequent read.

use broscribe_core::config::VisualAppId;
use broscribe_platform::{
    FocusedControl, TargetApp, WindowInspector,
    visual_context::{Region, WindowCandidate},
};
use gpui::{App, AppContext as _, Task};

use super::{Purpose, Scope, Target, VisualCapture, VisualPicker};

pub(super) struct Editor {
    pid: u32,
    window_id: u64,
    bundle_id: Option<String>,
    control: FocusedControl,
}

impl VisualCapture {
    /// Use the shortcut's original field, never the frontmost window at
    /// picker time. Don't retain a display name or fetch the editor value.
    pub(crate) fn for_editor(mut self, target: &TargetApp) -> Option<Self> {
        if self.purpose != Purpose::Dictation
            || target.secure_input
            || target.pid == 0
            || target.pid == std::process::id()
        {
            return None;
        }
        self.editor = Some(Editor {
            pid: target.pid,
            window_id: target.window_id.filter(|id| *id != 0)?,
            bundle_id: target.bundle_id.clone(),
            control: target.control.clone()?,
        });
        Some(self)
    }
}

/// One frozen list per request. A refresh needs a new picker, invalidating
/// callbacks for the previous list even if the same row number is reused.
pub struct WindowList {
    pub(super) picker: VisualPicker,
    windows: Vec<WindowCandidate>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Area {
    WholeWindow,
    Region(Region),
}

/// Only this row survives the metadata check. No area has been chosen yet.
pub(super) struct BoundWindow {
    picker: VisualPicker,
    pub(super) target: Target,
}

/// Keep the selection immutable through consent. A caller can supply live
/// evidence but cannot replace the selected area with a larger one.
pub struct VisualSelection {
    pub(super) picker: VisualPicker,
    pub(super) scope: Scope,
}

impl VisualSelection {
    pub fn scope(&self) -> &Scope {
        &self.scope
    }
}

impl VisualPicker {
    fn accepts(&self, window: &WindowCandidate) -> bool {
        if window.pid == 0
            || window.pid == std::process::id()
            || window.window_id == 0
            || !VisualAppId::parse(&window.app_id)
                .is_ok_and(|id| !self.requests.excluded_apps.contains(&id))
        {
            return false;
        }
        match (self.purpose, &self.editor) {
            (Purpose::Meeting, None) => self.requests.meetings,
            (Purpose::Dictation, Some(field)) => {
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

    /// Enumerate off the UI thread after the session and settings checks.
    /// No fallback to meeting detection, which may collect titles.
    pub fn windows(
        self,
        inspector: Box<dyn WindowInspector>,
        cx: &App,
    ) -> Task<broscribe_platform::Result<WindowList>> {
        cx.background_spawn(async move {
            let windows = if self.active() {
                inspector.document_windows()?
            } else {
                Vec::new()
            };
            Ok(self.filter_windows(windows))
        })
    }

    pub(super) fn filter_windows(self, mut windows: Vec<WindowCandidate>) -> WindowList {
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
        WindowList {
            picker: self,
            windows: unique,
        }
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
        self.bind(index, current)?.select(area, allow_local_ocr)
    }

    /// Consume the exact list from which the user chose. The observation
    /// must describe the entire window before the user crops it.
    pub(super) fn bind(self, index: usize, current: Target) -> Option<BoundWindow> {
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
        })
    }
}
