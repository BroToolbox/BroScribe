//! Where the windows were left (SHL-39, PNL-56): `<data_dir>/ui-state.json`.
//!
//! This is UI state, not settings: it never goes in `config.toml`, it is not
//! part of the library and nothing is ever rebuilt from it. A missing,
//! unreadable or damaged file means "nothing remembered" and never stops a
//! launch. It holds:
//!
//! - the main window's bounds (windowed, maximized or full screen, with the
//!   windowed frame to return to), the display they were on, whether the
//!   sidebar shows, the last section and the "Keywords only" search choice;
//! - the About and Settings windows' positions and the last Settings pane;
//! - the recording controls' last frame per display
//!   (`recording_controls.frames`, keyed by [`display_key`]) and the display
//!   they were last left on.
//!
//! A window opens where it was left only when the display it was on is still
//! present and its frame overlaps that display by at least
//! [`MIN_OVERLAP`]×[`MIN_OVERLAP`] px; otherwise it opens at its default
//! place. Keys a later BroScribe adds (one-time tips, other windows) are
//! kept as they were.
//!
//! The app keeps one copy in memory ([`UiStateStore`]), updated as windows
//! move, resize and change section, and writes it atomically, off the UI
//! thread, when a window closes and when the app quits; the recording
//! controls' frame also once they stop moving ([`PANEL_SETTLE`]). Writes
//! land in the order they were made: an older copy never replaces a newer
//! one.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{
    App, Bounds, DisplayId, Global, Pixels, PlatformDisplay, Task, Window, WindowBounds, point, px,
    size,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::state::{Route, SettingsPage};

/// The file's name in the data folder.
pub const FILE_NAME: &str = "ui-state.json";
/// How much of a remembered frame must lie on its display, each way, for it
/// to be used.
pub const MIN_OVERLAP: f32 = 100.;
/// The recording controls' smallest frame (PNL-37's 360×440, which the
/// cross-surface review chose over SYS-30's 360×420).
pub const PANEL_MIN: (f32, f32) = (360., 440.);
/// How long the recording controls must stay where they are before their
/// frame is written.
pub const PANEL_SETTLE: Duration = Duration::from_secs(1);

/// A rectangle in GPUI's window coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Frame {
    pub fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Whether `other` and this share at least `min`×`min`.
    pub fn overlaps_by(&self, other: &Frame, min: f32) -> bool {
        let width = (self.x + self.width).min(other.x + other.width) - self.x.max(other.x);
        let height = (self.y + self.height).min(other.y + other.height) - self.y.max(other.y);
        width >= min && height >= min
    }

    /// Whether every field is a finite number and the size is positive.
    fn is_usable(&self) -> bool {
        [self.x, self.y, self.width, self.height]
            .iter()
            .all(|v| v.is_finite())
            && self.width > 0.
            && self.height > 0.
    }

    pub fn bounds(&self) -> Bounds<Pixels> {
        Bounds::new(
            point(px(self.x), px(self.y)),
            size(px(self.width), px(self.height)),
        )
    }
}

impl From<Bounds<Pixels>> for Frame {
    fn from(bounds: Bounds<Pixels>) -> Self {
        Self::new(
            f32::from(bounds.origin.x),
            f32::from(bounds.origin.y),
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
        )
    }
}

/// How a window was shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowMode {
    Windowed,
    Maximized,
    Fullscreen,
}

/// A window as it was left.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedWindow {
    pub mode: WindowMode,
    /// The windowed frame (the one to return to when maximized or full
    /// screen).
    pub frame: Frame,
    /// The display it was on ([`display_key`]); absent when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
}

impl SavedWindow {
    pub fn window_bounds(&self) -> WindowBounds {
        let bounds = self.frame.bounds();
        match self.mode {
            WindowMode::Windowed => WindowBounds::Windowed(bounds),
            WindowMode::Maximized => WindowBounds::Maximized(bounds),
            WindowMode::Fullscreen => WindowBounds::Fullscreen(bounds),
        }
    }
}

/// The main window's sidebar sections.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Today,
    Meetings,
    People,
    Review,
    Search,
    Actions,
    Activity,
    Live,
    Import,
    Dictation,
}

impl Section {
    const ALL: [Section; 10] = [
        Self::Today,
        Self::Meetings,
        Self::People,
        Self::Review,
        Self::Search,
        Self::Actions,
        Self::Activity,
        Self::Live,
        Self::Import,
        Self::Dictation,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Today => "today",
            Self::Meetings => "meetings",
            Self::People => "people",
            Self::Review => "review",
            Self::Search => "search",
            Self::Actions => "actions",
            Self::Activity => "activity",
            Self::Live => "live",
            Self::Import => "import",
            Self::Dictation => "dictation",
        }
    }

    /// Reads the old keys as well as the current ones. The next route save
    /// writes the current spelling.
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "library" => Some(Self::Meetings),
            "review_queue" => Some(Self::Review),
            _ => Self::ALL.into_iter().find(|section| section.key() == key),
        }
    }

    pub fn of(route: &Route) -> Self {
        match route {
            Route::Today => Self::Today,
            Route::Meetings | Route::Meeting { .. } | Route::LibraryPerson { .. } => Self::Meetings,
            Route::People { .. } => Self::People,
            Route::Review | Route::Identify { .. } => Self::Review,
            Route::Search { .. } => Self::Search,
            Route::Actions => Self::Actions,
            Route::Activity => Self::Activity,
            Route::Live => Self::Live,
            Route::Import => Self::Import,
            Route::Dictation => Self::Dictation,
        }
    }

    pub fn route(self) -> Route {
        match self {
            Self::Today => Route::Today,
            Self::Meetings => Route::Meetings,
            Self::People => Route::people(),
            Self::Review => Route::Review,
            Self::Search => Route::Search {
                query: String::new(),
            },
            Self::Actions => Route::Actions,
            Self::Activity => Route::Activity,
            Self::Live => Route::Live,
            Self::Import => Route::Import,
            Self::Dictation => Route::Dictation,
        }
    }
}

fn shown() -> bool {
    true
}

/// The main window as it was left.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MainWindowState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<SavedWindow>,
    /// The user's sidebar preference. A narrow window may collapse it.
    #[serde(default = "shown")]
    pub sidebar_visible: bool,
    /// Searches match keywords only, so their words go to no search server.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keywords_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar_width: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library_width: Option<f32>,
    /// The last section, by [`Section::key`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    #[serde(flatten)]
    pub(crate) other: Map<String, Value>,
}

impl Default for MainWindowState {
    fn default() -> Self {
        Self {
            window: None,
            sidebar_visible: true,
            keywords_only: false,
            sidebar_width: None,
            library_width: None,
            section: None,
            other: Map::new(),
        }
    }
}

impl MainWindowState {
    pub fn section(&self) -> Option<Section> {
        self.section.as_deref().and_then(Section::from_key)
    }

    fn migrate_section(&mut self) -> bool {
        let Some(section) = self.section() else {
            return false;
        };
        if self.section.as_deref() == Some(section.key()) {
            return false;
        }
        self.section = Some(section.key().to_owned());
        true
    }
}

/// The recording controls' last frame on each display.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RecordingControlsState {
    #[serde(default)]
    pub frames: BTreeMap<String, Frame>,
    /// The display they were last left on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_display: Option<String>,
}

impl RecordingControlsState {
    fn is_empty(&self) -> bool {
        self.frames.is_empty() && self.last_display.is_none()
    }
}

/// Everything in `ui-state.json`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UiState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_window: Option<MainWindowState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about_window: Option<SavedWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_window: Option<SavedWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_page: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seen_notices: Vec<String>,
    #[serde(default, skip_serializing_if = "RecordingControlsState::is_empty")]
    pub recording_controls: RecordingControlsState,
    #[serde(default, skip_serializing_if = "UpdateNoticeState::is_empty")]
    pub update_notices: UpdateNoticeState,
    /// Keys this version doesn't know, kept as they were.
    #[serde(flatten)]
    pub other: Map<String, Value>,
    // Keep additions inside known objects as well as new root keys.
    #[serde(skip)]
    pub(crate) nested_fields: BTreeMap<Vec<String>, Map<String, Value>>,
}

/// Check timing and the build numbers the app has already surfaced.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateNoticeState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt: Option<UpdateCheckAttempt>,
    /// The updater's hash of the feed URL, channel and trusted keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outstanding_offer: Option<SavedUpdateOffer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notified_build: Option<u64>,
    /// A durable claim can authorize a submission, but only delivery deduplicates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_build: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dismissed_build: Option<u64>,
    /// Delivered builds still deduplicate if the user returns to an earlier feed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub prior_notified_builds: BTreeMap<String, u64>,
    /// Previous feeds in order of last use, oldest first.
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub prior_notified_order: VecDeque<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedUpdateOffer {
    pub version: String,
    pub build: u64,
}

const MAX_PRIOR_UPDATE_SCOPES: usize = 32;

impl UpdateNoticeState {
    pub(crate) fn use_scope(&mut self, scope: &str) {
        if self.feed_scope.as_deref() != Some(scope) {
            let previous = self.feed_scope.replace(scope.to_owned());
            if let (Some(previous), Some(build)) = (previous, self.notified_build) {
                self.prior_notified_order.retain(|scope| scope != &previous);
                self.prior_notified_order.push_back(previous.clone());
                self.prior_notified_builds.insert(previous, build);
            }
            self.last_attempt = None;
            self.outstanding_offer = None;
            self.notified_build = self.prior_notified_builds.remove(scope);
            self.prior_notified_order.retain(|prior| prior != scope);
            self.claimed_build = None;
            self.dismissed_build = None;
        }
        self.trim_update_history();
    }

    fn trim_update_history(&mut self) {
        let mut seen = std::collections::BTreeSet::new();
        // If a scope occurs twice, the later entry records its last use.
        self.prior_notified_order.make_contiguous().reverse();
        self.prior_notified_order.retain(|scope| {
            self.prior_notified_builds.contains_key(scope) && seen.insert(scope.clone())
        });
        self.prior_notified_order.make_contiguous().reverse();
        while self.prior_notified_builds.len() > MAX_PRIOR_UPDATE_SCOPES {
            // Older files have build numbers but no recency. Drop those first.
            if let Some(legacy) = self
                .prior_notified_builds
                .keys()
                .find(|scope| !self.prior_notified_order.contains(scope))
                .cloned()
            {
                self.prior_notified_builds.remove(&legacy);
            } else if let Some(oldest) = self.prior_notified_order.pop_front() {
                self.prior_notified_builds.remove(&oldest);
            }
        }
    }

    fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCheckAttempt {
    pub at: chrono::DateTime<chrono::Utc>,
    pub failed: bool,
}

/// Keys the typed schema reads inside its known objects. Dynamic display
/// names in `frames` are keys of a map, so inspect each frame separately.
fn nested_fields(raw: &Value) -> BTreeMap<Vec<String>, Map<String, Value>> {
    let mut extra = BTreeMap::new();
    let mut remember = |path: &[&str], known: &[&str]| {
        let object = path.iter().try_fold(raw, |value, key| value.get(*key));
        if let Some(fields) = object.and_then(Value::as_object) {
            let fields: Map<_, _> = fields
                .iter()
                .filter(|(key, _)| !known.contains(&key.as_str()))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            if !fields.is_empty() {
                extra.insert(path.iter().map(|part| (*part).to_owned()).collect(), fields);
            }
        }
    };
    let coordinates = ["x", "y", "width", "height"];
    for window in [
        &["main_window", "window"][..],
        &["about_window"][..],
        &["settings_window"][..],
    ] {
        remember(window, &["mode", "frame", "display"]);
        let mut path = window.to_vec();
        path.push("frame");
        remember(&path, &coordinates);
    }
    remember(&["recording_controls"], &["frames", "last_display"]);
    if let Some(frames) = raw["recording_controls"]["frames"].as_object() {
        for display in frames.keys() {
            remember(&["recording_controls", "frames", display], &coordinates);
        }
    }
    remember(
        &["update_notices"],
        &[
            "last_attempt",
            "feed_scope",
            "outstanding_offer",
            "notified_build",
            "claimed_build",
            "dismissed_build",
            "prior_notified_builds",
            "prior_notified_order",
        ],
    );
    remember(&["update_notices", "last_attempt"], &["at", "failed"]);
    remember(
        &["update_notices", "outstanding_offer"],
        &["version", "build"],
    );
    extra
}

impl UiState {
    /// The file at `path`; nothing remembered when it is missing,
    /// unreadable or damaged (logged, never fatal).
    pub fn load(path: &Path) -> Self {
        match std::fs::read(path) {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes).and_then(|raw| {
                let nested_fields = nested_fields(&raw);
                serde_json::from_value::<Self>(raw).map(|mut state| {
                    state.nested_fields = nested_fields;
                    state
                })
            }) {
                Ok(mut state) => {
                    state.update_notices.trim_update_history();
                    state
                }
                Err(error) => {
                    tracing::warn!(%error, "ignoring the damaged window state file");
                    Self::default()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                tracing::warn!(%error, "cannot read the window state file");
                Self::default()
            }
        }
    }

    /// Replaces the file at `path` atomically.
    pub fn save(&self, path: &Path) -> broscribe_core::Result<()> {
        if self.nested_fields.is_empty() {
            return broscribe_core::fsutil::write_json_atomic(path, self);
        }
        let mut raw = serde_json::to_value(self).map_err(|error| {
            broscribe_core::Error::Internal(format!("serialising UI state: {error}"))
        })?;
        for (path, fields) in &self.nested_fields {
            // These default to an empty object and may be skipped by serde
            // when they contain only fields written by a newer version.
            if path.len() == 1
                && matches!(path[0].as_str(), "recording_controls" | "update_notices")
                && raw.get(&path[0]).is_none()
            {
                raw[&path[0]] = Value::Object(Map::new());
            }
            if let Some(object) = path
                .iter()
                .try_fold(&mut raw, |value, part| value.get_mut(part))
                .and_then(Value::as_object_mut)
            {
                for (key, value) in fields {
                    object.entry(key.clone()).or_insert_with(|| value.clone());
                }
            }
        }
        broscribe_core::fsutil::write_json_atomic(path, &raw)
    }
}

/// A display as the restore rules see it.
#[derive(Clone, Debug, PartialEq)]
pub struct DisplayFrame {
    /// [`display_key`].
    pub key: String,
    pub bounds: Frame,
    /// The part outside the menu bar, Dock or taskbar.
    pub visible: Frame,
}

/// The display a remembered window opens on (an index into `displays`):
/// the one it was on, when it is still present and the frame overlaps it by
/// at least [`MIN_OVERLAP`] each way. A window whose display wasn't known
/// opens on the first display its frame overlaps that much.
pub fn restorable(saved: &SavedWindow, displays: &[DisplayFrame]) -> Option<usize> {
    if !saved.frame.is_usable() {
        return None;
    }
    let fits = |display: &DisplayFrame| saved.frame.overlaps_by(&display.bounds, MIN_OVERLAP);
    match &saved.display {
        Some(key) => displays
            .iter()
            .position(|display| &display.key == key)
            .filter(|&index| fits(&displays[index])),
        None => displays.iter().position(fits),
    }
}

/// [`restorable`] for a window that remembers only its position: the frame
/// at the saved origin with `size`.
pub fn restorable_position(
    saved: &SavedWindow,
    size: (f32, f32),
    displays: &[DisplayFrame],
) -> Option<(usize, Frame)> {
    let moved = SavedWindow {
        mode: WindowMode::Windowed,
        frame: Frame::new(saved.frame.x, saved.frame.y, size.0, size.1),
        display: saved.display.clone(),
    };
    restorable(&moved, displays).map(|index| (index, moved.frame))
}

/// The recording controls' remembered frame for the display they open on:
/// the display they were last left on, else any other present display
/// with a frame of its own, in the system's order. A frame is used only
/// when its display is present and it overlaps that display's visible area
/// by at least [`MIN_OVERLAP`] each way; it is then held to [`PANEL_MIN`]
/// and to half the display's visible width. `None` means today's placement.
pub fn panel_frame(
    state: &RecordingControlsState,
    displays: &[DisplayFrame],
) -> Option<(usize, Frame)> {
    let candidates = state
        .last_display
        .iter()
        .chain(displays.iter().map(|display| &display.key));
    for key in candidates {
        let Some(frame) = state.frames.get(key).filter(|frame| frame.is_usable()) else {
            continue;
        };
        let Some(index) = displays.iter().position(|display| &display.key == key) else {
            continue;
        };
        let visible = &displays[index].visible;
        let clamped = clamp_panel(*frame, visible);
        if frame.overlaps_by(visible, MIN_OVERLAP) && clamped.overlaps_by(visible, MIN_OVERLAP) {
            return Some((index, clamped));
        }
    }
    None
}

/// At least [`PANEL_MIN`], at most half the visible width and the visible
/// height (never below the minimum).
fn clamp_panel(frame: Frame, visible: &Frame) -> Frame {
    let width = frame.width.min(visible.width / 2.).max(PANEL_MIN.0);
    let height = frame.height.min(visible.height).max(PANEL_MIN.1);
    Frame::new(frame.x, frame.y, width, height)
}

// ---- GPUI ----

/// A display's stable key: its UUID where the system reports one, else its
/// bounds (X11 reports a nil UUID for every display; *verify* that Windows
/// and Wayland keep theirs across restarts).
pub fn display_key(display: &dyn PlatformDisplay) -> String {
    match display.uuid() {
        Ok(uuid) if !uuid.is_nil() => format!("uuid:{uuid}"),
        _ => {
            let bounds = Frame::from(display.bounds());
            format!(
                "bounds:{},{},{}x{}",
                bounds.x, bounds.y, bounds.width, bounds.height
            )
        }
    }
}

/// The present displays, the primary one first.
pub fn displays(cx: &App) -> Vec<(DisplayFrame, DisplayId)> {
    let primary = cx.primary_display().map(|display| display.id());
    let mut displays: Vec<(DisplayFrame, DisplayId)> = cx
        .displays()
        .iter()
        .map(|display| {
            (
                DisplayFrame {
                    key: display_key(display.as_ref()),
                    bounds: display.bounds().into(),
                    visible: display.visible_bounds().into(),
                },
                display.id(),
            )
        })
        .collect();
    displays.sort_by_key(|(_, id)| Some(*id) != primary);
    displays
}

/// The app's copy of the file (installed at launch with [`install`]).
pub struct UiStateStore {
    path: PathBuf,
    state: UiState,
    /// Changed since the last write was started.
    dirty: bool,
    /// The number of the last copy handed to a write.
    generation: u64,
    /// The number of the last copy written; writes hold it while writing.
    written: Arc<Mutex<WriteProgress>>,
    /// The recording controls' write, waiting for them to settle.
    panel_write: Option<Task<()>>,
    uninstalling: bool,
}

impl Global for UiStateStore {}

/// Loads `<data_dir>/ui-state.json` and writes it again whenever a window
/// closes (when something changed).
pub fn install(data_dir: &Path, cx: &mut App) {
    let path = data_dir.join(FILE_NAME);
    let mut state = UiState::load(&path);
    let migrated = state
        .main_window
        .as_mut()
        .is_some_and(MainWindowState::migrate_section);
    cx.set_global(UiStateStore {
        path,
        state,
        dirty: migrated,
        generation: 0,
        written: Arc::default(),
        panel_write: None,
        uninstalling: false,
    });
    cx.on_window_closed(|cx, _| save(cx).detach()).detach();
}

/// The remembered state, when the store is installed.
pub fn current(cx: &App) -> Option<&UiState> {
    cx.try_global::<UiStateStore>().map(|store| &store.state)
}

fn update(cx: &mut App, change: impl FnOnce(&mut UiState)) {
    if !cx.has_global::<UiStateStore>() {
        return;
    }
    let store = cx.global_mut::<UiStateStore>();
    let before = store.state.clone();
    change(&mut store.state);
    if store.state != before {
        store.dirty = true;
    }
}

pub(crate) fn remember_update_notice(cx: &mut App, change: impl FnOnce(&mut UpdateNoticeState)) {
    update(cx, |state| change(&mut state.update_notices));
    save(cx).detach();
}

/// Save a claim before submitting the corresponding notice. A claim left
/// by an earlier host is retryable until the platform acknowledges delivery.
pub(crate) fn claim_update_notice(cx: &mut App, scope: &str, build: u64) -> Task<bool> {
    let Some(store) = cx.try_global::<UiStateStore>() else {
        return Task::ready(false);
    };
    if store.uninstalling || store.state.update_notices.feed_scope.as_deref() != Some(scope) {
        return Task::ready(false);
    }
    let store = cx.global_mut::<UiStateStore>();
    store.state.update_notices.claimed_build = Some(build);
    store.dirty = true;
    save_state(cx, false, |saved| saved)
}

/// A newer feed, offer or uninstall can supersede an in-flight claim.
pub(crate) fn update_claim_is_current(cx: &App, scope: &str, build: u64) -> bool {
    cx.try_global::<UiStateStore>().is_some_and(|store| {
        !store.uninstalling
            && store.state.update_notices.feed_scope.as_deref() == Some(scope)
            && store.state.update_notices.claimed_build == Some(build)
    })
}

pub(crate) fn finish_update_claim(cx: &mut App, scope: &str, build: u64, delivered: bool) {
    if update_claim_is_current(cx, scope, build) {
        remember_update_notice(cx, |saved| {
            saved.claimed_build = None;
            if delivered {
                saved.notified_build = saved.notified_build.max(Some(build));
            }
        });
    }
}

/// Rewind an acknowledged post when the platform later reports that it failed.
pub(crate) fn undo_update_delivery(cx: &mut App, scope: &str, build: u64, previous: Option<u64>) {
    remember_update_notice(cx, |saved| {
        if saved.feed_scope.as_deref() == Some(scope) {
            if saved.notified_build == Some(build) {
                saved.notified_build = previous;
            }
        } else if saved.prior_notified_builds.get(scope) == Some(&build) {
            if let Some(previous) = previous {
                saved
                    .prior_notified_builds
                    .insert(scope.to_owned(), previous);
            } else {
                saved.prior_notified_builds.remove(scope);
                saved.prior_notified_order.retain(|entry| entry != scope);
            }
        }
    });
}

/// Writes the remembered state off the UI thread when it changed since
/// the last write; the task ends when it is written.
pub fn save(cx: &mut App) -> Task<()> {
    save_state(cx, false, |_| ())
}

/// Flushes dirty or previously issued state writes on quit so in-flight
/// detached writes finish and temporarily failed writes retry, while honoring
/// uninstall suspension and retired generations.
pub fn flush_on_quit(cx: &mut App) -> Task<()> {
    save_state(cx, true, |_| ())
}

fn save_state<T: Send + 'static>(
    cx: &mut App,
    flush_issued: bool,
    result: impl FnOnce(bool) -> T + Send + 'static,
) -> Task<T> {
    if !cx.has_global::<UiStateStore>() {
        return Task::ready(result(false));
    }
    let store = cx.global_mut::<UiStateStore>();
    if store.uninstalling {
        return Task::ready(result(false));
    }
    if flush_issued {
        store.panel_write.take();
    }
    if store.dirty {
        store.dirty = false;
        store.generation += 1;
    } else if !flush_issued || store.generation == 0 {
        return Task::ready(result(false));
    }
    let generation = store.generation;
    let state = store.state.clone();
    let path = store.path.clone();
    let written = store.written.clone();
    cx.background_executor().spawn(async move {
        let saved = write_in_order(&path, &state, generation, &written).unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot save the window state");
            false
        });
        result(saved)
    })
}

/// Wait for any geometry write already underway, then suppress later writes
/// so quitting from Settings cannot recreate a deleted data folder.
pub fn suspend_for_uninstall(cx: &mut App) -> Task<()> {
    if !cx.has_global::<UiStateStore>() {
        return Task::ready(());
    }
    let store = cx.global_mut::<UiStateStore>();
    store.uninstalling = true;
    store.panel_write.take();
    let generation = store.generation;
    let written = store.written.clone();
    cx.background_executor().spawn(async move {
        advance_write_floor(&written, generation);
    })
}

pub(crate) fn resume_after_failed_uninstall(cx: &mut App) {
    if let Some(store) = cx.try_global::<UiStateStore>()
        && store.uninstalling
    {
        let store = cx.global_mut::<UiStateStore>();
        store.uninstalling = false;
        store.dirty = true;
    }
}

#[derive(Default)]
struct WriteProgress {
    saved: u64,
    retired: u64,
}

fn advance_write_floor(written: &Mutex<WriteProgress>, generation: u64) {
    let mut progress = written.lock().unwrap_or_else(|error| error.into_inner());
    progress.retired = progress.retired.max(generation);
}

/// Return whether this snapshot or a newer one has been written. A snapshot
/// retired during uninstall cannot authorize a notification.
fn write_in_order(
    path: &Path,
    state: &UiState,
    generation: u64,
    written: &Mutex<WriteProgress>,
) -> broscribe_core::Result<bool> {
    let mut progress = written.lock().unwrap_or_else(|e| e.into_inner());
    if generation <= progress.retired {
        return Ok(false);
    }
    if generation > progress.saved {
        state.save(path)?;
        progress.saved = generation;
    }
    Ok(true)
}

fn saved_window(window: &Window, cx: &App) -> SavedWindow {
    let (mode, bounds) = match window.window_bounds() {
        WindowBounds::Windowed(bounds) => (WindowMode::Windowed, bounds),
        WindowBounds::Maximized(bounds) => (WindowMode::Maximized, bounds),
        WindowBounds::Fullscreen(bounds) => (WindowMode::Fullscreen, bounds),
    };
    SavedWindow {
        mode,
        frame: bounds.into(),
        display: window
            .display(cx)
            .map(|display| display_key(display.as_ref())),
    }
}

/// Where the main window reopens: where it was left, when that is still on
/// a present display.
pub fn main_window_bounds(cx: &App) -> Option<(WindowBounds, DisplayId)> {
    let saved = current(cx)?.main_window.as_ref()?.window.as_ref()?;
    let displays = displays(cx);
    let frames: Vec<DisplayFrame> = displays.iter().map(|(frame, _)| frame.clone()).collect();
    let index = restorable(saved, &frames)?;
    Some((saved.window_bounds(), displays[index].1))
}

/// The main window's section when the app was last left, if any.
pub fn main_window_section(cx: &App) -> Option<Section> {
    current(cx)?.main_window.as_ref()?.section()
}

/// Records the main window's bounds as they are now.
pub fn remember_main_window(window: &Window, cx: &mut App) {
    let saved = saved_window(window, cx);
    update(cx, |state| {
        state
            .main_window
            .get_or_insert_with(Default::default)
            .window = Some(saved);
    });
}

/// Records the section the main window shows.
pub fn remember_section(route: &Route, cx: &mut App) {
    let section = Section::of(route).key().to_owned();
    update(cx, |state| {
        let main = state.main_window.get_or_insert_with(Default::default);
        main.section = Some(section);
    });
}

pub fn sidebar_visible(cx: &App) -> bool {
    current(cx)
        .and_then(|state| state.main_window.as_ref())
        .is_none_or(|main| main.sidebar_visible)
}

pub fn remember_sidebar(visible: bool, cx: &mut App) {
    update(cx, |state| {
        state
            .main_window
            .get_or_insert_with(Default::default)
            .sidebar_visible = visible
    });
}

pub fn keywords_only(cx: &App) -> bool {
    current(cx)
        .and_then(|state| state.main_window.as_ref())
        .is_some_and(|main| main.keywords_only)
}

/// Saved at once: a crash must not bring back searches the user made local.
pub fn remember_keywords_only(on: bool, cx: &mut App) {
    update(cx, |state| {
        state
            .main_window
            .get_or_insert_with(Default::default)
            .keywords_only = on
    });
    save(cx).detach();
}

pub fn settings_page(cx: &App) -> Option<SettingsPage> {
    let page = current(cx)?.settings_page.as_ref()?;
    serde_json::from_value(Value::String(page.clone())).ok()
}

#[cfg(test)]
#[test]
fn legacy_settings_panes_deserialize_to_split_sections() {
    for (legacy, expected, canonical) in [
        (
            "transcription",
            SettingsPage::SpeechAndVoices,
            "speech_and_voices",
        ),
        ("voices", SettingsPage::SpeechAndVoices, "speech_and_voices"),
        ("search", SettingsPage::SpeechModels, "speech_models"),
        (
            "ai_providers",
            SettingsPage::SummariesAndAi,
            "summaries_and_ai",
        ),
        (
            "summaries",
            SettingsPage::SummariesAndAi,
            "summaries_and_ai",
        ),
        (
            "summaries_and_templates",
            SettingsPage::SummariesAndAi,
            "summaries_and_ai",
        ),
        (
            "templates",
            SettingsPage::SummaryTemplates,
            "summary_templates",
        ),
        ("help_and_diagnostics", SettingsPage::About, "about"),
    ] {
        let page: SettingsPage = serde_json::from_value(Value::String(legacy.into())).unwrap();
        assert_eq!(page, expected, "legacy key {legacy}");
        assert_eq!(serde_json::to_value(page).unwrap(), canonical);
    }
    for page in SettingsPage::ALL {
        let value = serde_json::to_value(page).unwrap();
        assert_eq!(serde_json::from_value::<SettingsPage>(value).unwrap(), page);
    }
    assert_eq!(
        SettingsPage::GROUPS
            .iter()
            .map(|group| group.len())
            .sum::<usize>(),
        SettingsPage::ALL.len()
    );
}

pub fn remember_settings_page(page: SettingsPage, cx: &mut App) {
    let name = serde_json::to_value(page)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned));
    update(cx, |state| state.settings_page = name);
}

/// Records a once-only notice outside the application preferences.
pub fn claim_notice(id: &str, cx: &mut App) -> bool {
    let mut claimed = false;
    update(cx, |state| {
        if !state.seen_notices.iter().any(|seen| seen == id) {
            state.seen_notices.push(id.to_owned());
            claimed = true;
        }
    });
    if claimed {
        save(cx).detach();
    }
    claimed
}

/// Where About reopens: its default `size` at the position it was left at,
/// when that is still on a present display.
pub fn about_window_bounds(
    about_size: (f32, f32),
    cx: &App,
) -> Option<(Bounds<Pixels>, DisplayId)> {
    auxiliary_window_bounds(current(cx)?.about_window.as_ref()?, about_size, cx)
}

fn auxiliary_window_bounds(
    saved: &SavedWindow,
    size: (f32, f32),
    cx: &App,
) -> Option<(Bounds<Pixels>, DisplayId)> {
    let displays = displays(cx);
    let frames: Vec<DisplayFrame> = displays.iter().map(|(frame, _)| frame.clone()).collect();
    let (index, frame) = restorable_position(saved, size, &frames)?;
    Some((frame.bounds(), displays[index].1))
}

/// Records About's position as it is now.
pub fn remember_about_window(window: &Window, cx: &mut App) {
    let saved = SavedWindow {
        mode: WindowMode::Windowed,
        ..saved_window(window, cx)
    };
    update(cx, |state| state.about_window = Some(saved));
}

/// Where the recording controls open: their remembered frame for the
/// display they open on ([`panel_frame`]); `None` for today's placement.
pub fn panel_bounds(cx: &App) -> Option<(Bounds<Pixels>, DisplayId)> {
    let state = &current(cx)?.recording_controls;
    let displays = displays(cx);
    let frames: Vec<DisplayFrame> = displays.iter().map(|(frame, _)| frame.clone()).collect();
    let (index, frame) = panel_frame(state, &frames)?;
    Some((frame.bounds(), displays[index].1))
}

/// Records the recording controls' frame on the display they are on, and
/// writes it once they stay there for [`PANEL_SETTLE`].
pub fn remember_panel(window: &Window, cx: &mut App) {
    let Some(display) = window.display(cx) else {
        return;
    };
    let key = display_key(display.as_ref());
    let frame = Frame::from(window.bounds());
    if !cx.has_global::<UiStateStore>() {
        return;
    }
    update(cx, |state| {
        let controls = &mut state.recording_controls;
        controls.frames.insert(key.clone(), frame);
        controls.last_display = Some(key);
    });
    let timer = cx.background_executor().timer(PANEL_SETTLE);
    // A later move replaces (cancels) this wait; the write itself, once
    // started, is never cancelled.
    let task = cx.spawn(async move |cx| {
        timer.await;
        cx.update(|cx| save(cx).detach());
    });
    cx.global_mut::<UiStateStore>().panel_write = Some(task);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(key: &str, x: f32, width: f32) -> DisplayFrame {
        DisplayFrame {
            key: key.into(),
            bounds: Frame::new(x, 0., width, 1000.),
            // A 25 px menu bar and a 75 px Dock.
            visible: Frame::new(x, 25., width, 900.),
        }
    }

    fn windowed(x: f32, y: f32, display: Option<&str>) -> SavedWindow {
        SavedWindow {
            mode: WindowMode::Windowed,
            frame: Frame::new(x, y, 1120., 720.),
            display: display.map(str::to_owned),
        }
    }

    #[test]
    fn scoped_update_notices_round_trip_in_ui_state() {
        let state = UiState {
            update_notices: UpdateNoticeState {
                last_attempt: Some(UpdateCheckAttempt {
                    at: chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
                    failed: true,
                }),
                feed_scope: Some("a".repeat(64)),
                outstanding_offer: Some(SavedUpdateOffer {
                    version: "1.2.0".into(),
                    build: 12,
                }),
                notified_build: Some(12),
                claimed_build: Some(13),
                dismissed_build: Some(11),
                prior_notified_builds: BTreeMap::from([("b".repeat(64), 14)]),
                prior_notified_order: VecDeque::from(["b".repeat(64)]),
            },
            ..Default::default()
        };
        let value = serde_json::to_value(&state).unwrap();
        assert_eq!(value["update_notices"]["outstanding_offer"]["build"], 12);
        assert_eq!(serde_json::from_value::<UiState>(value).unwrap(), state);

        let mut legacy = serde_json::from_value::<UiState>(serde_json::json!({
            "update_notices": {"notified_build": 999, "dismissed_build": 999}
        }))
        .unwrap();
        legacy.update_notices.use_scope(&"a".repeat(64));
        assert_eq!(legacy.update_notices.claimed_build, None);
        assert_eq!(legacy.update_notices.notified_build, None);
        assert_eq!(legacy.update_notices.dismissed_build, None);
    }

    #[test]
    fn update_notice_history_keeps_the_most_recent_32_previous_feeds() {
        let mut notices = UpdateNoticeState::default();
        for build in 0..=32 {
            notices.use_scope(&format!("feed-{build}"));
            notices.notified_build = Some(build);
        }
        assert_eq!(notices.prior_notified_builds.len(), 32);

        // Revisiting an old feed preserves its watermark and refreshes its recency.
        notices.use_scope("feed-0");
        assert_eq!(notices.notified_build, Some(0));
        notices.use_scope("next");
        assert_eq!(notices.prior_notified_builds.len(), 32);
        assert!(!notices.prior_notified_builds.contains_key("feed-1"));
        assert_eq!(notices.prior_notified_builds.get("feed-0"), Some(&0));

        let file = tempfile::tempdir().unwrap();
        let path = file.path().join("ui-state.json");
        UiState {
            update_notices: notices,
            ..Default::default()
        }
        .save(&path)
        .unwrap();
        let mut restored = UiState::load(&path).update_notices;
        restored.use_scope("feed-32");
        assert_eq!(restored.notified_build, Some(32));
        restored.use_scope("other");
        restored.notified_build = Some(33);
        restored.use_scope("last");
        assert!(!restored.prior_notified_builds.contains_key("feed-2"));
        assert_eq!(restored.prior_notified_builds.len(), 32);
    }

    #[test]
    fn loading_an_old_update_notice_history_caps_it_without_losing_its_shape() {
        let file = tempfile::tempdir().unwrap();
        let path = file.path().join("ui-state.json");
        let previous: BTreeMap<_, _> = (0..40)
            .map(|build| (format!("feed-{build:02}"), build))
            .collect();
        let old = serde_json::json!({ "update_notices": { "prior_notified_builds": previous } });
        std::fs::write(&path, old.to_string()).unwrap();
        let mut notices = UiState::load(&path).update_notices;
        assert_eq!(notices.prior_notified_builds.len(), 32);
        notices.use_scope("feed-39");
        assert_eq!(notices.notified_build, Some(39));
    }

    #[test]
    fn loading_normalizes_duplicate_and_orphaned_order_entries_below_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui-state.json");
        std::fs::write(
            &path,
            r#"{"update_notices":{
                "prior_notified_builds":{"a":11,"b":12,"c":13},
                "prior_notified_order":["a","orphan","b","a"]
            }}"#,
        )
        .unwrap();
        let notices = UiState::load(&path).update_notices;
        assert_eq!(
            notices.prior_notified_order,
            VecDeque::from(["b".into(), "a".into()])
        );
        assert_eq!(notices.prior_notified_builds.len(), 3);
    }

    #[test]
    fn the_file_round_trips_bounds_maximized_sidebar_section_and_panel_frames() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let mut state = UiState {
            main_window: Some(MainWindowState {
                window: Some(SavedWindow {
                    mode: WindowMode::Maximized,
                    frame: Frame::new(40., 60., 900., 640.),
                    display: Some("uuid:synthetic-1".into()),
                }),
                sidebar_visible: false,
                keywords_only: true,
                sidebar_width: Some(235.),
                library_width: Some(340.),
                section: Some(Section::People.key().into()),
                other: Map::new(),
            }),
            about_window: Some(windowed(10., 20., None)),
            settings_window: Some(windowed(200., 180., Some("uuid:synthetic-1"))),
            settings_page: Some("recording".into()),
            seen_notices: vec!["tray-tip".into()],
            recording_controls: RecordingControlsState::default(),
            update_notices: UpdateNoticeState::default(),
            other: Map::new(),
            nested_fields: BTreeMap::new(),
        };
        state.recording_controls.frames.insert(
            "uuid:synthetic-1".into(),
            Frame::new(1000., 100., 420., 680.),
        );
        state.recording_controls.last_display = Some("uuid:synthetic-1".into());
        state.save(&path).unwrap();
        let loaded = UiState::load(&path);
        assert_eq!(loaded, state);
        let main = loaded.main_window.unwrap();
        assert_eq!(main.section(), Some(Section::People));
        assert!(!main.sidebar_visible);
        assert!(matches!(
            main.window.unwrap().window_bounds(),
            WindowBounds::Maximized(_)
        ));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"recording_controls\""));
        assert!(text.contains("\"frames\""));
    }

    #[test]
    fn writes_are_atomic_and_an_older_copy_never_replaces_a_newer_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let written = Mutex::new(WriteProgress::default());
        let older = UiState {
            about_window: Some(windowed(1., 1., None)),
            ..UiState::default()
        };
        let newer = UiState {
            about_window: Some(windowed(2., 2., None)),
            ..UiState::default()
        };
        write_in_order(&path, &newer, 2, &written).unwrap();
        write_in_order(&path, &older, 1, &written).unwrap();
        assert_eq!(UiState::load(&path), newer);
        // Nothing but the file itself is left behind.
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, [FILE_NAME]);
        let cleanup =
            broscribe_platform::profile_cleanup::clean(dir.path(), "data", false, &[], false)
                .unwrap();
        assert!(
            cleanup.kept.is_empty(),
            "the UI state writer must stay on the uninstall allowlist"
        );
    }

    #[test]
    fn a_failed_uninstall_can_admit_new_writes_without_replaying_old_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let written = Mutex::new(WriteProgress::default());
        let state = UiState::default();
        advance_write_floor(&written, 2);
        assert!(!write_in_order(&path, &state, 2, &written).unwrap());
        assert!(!path.exists());
        write_in_order(&path, &state, 3, &written).unwrap();
        assert!(path.exists());
        assert_eq!(written.lock().unwrap().saved, 3);
    }

    #[test]
    fn a_missing_or_damaged_file_remembers_nothing_and_unknown_keys_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        assert_eq!(UiState::load(&path), UiState::default());
        std::fs::write(&path, b"{ not json").unwrap();
        assert_eq!(UiState::load(&path), UiState::default());
        std::fs::write(
            &path,
            br#"{"main_window":{"section":"timeline"},"tips":{"tray_shown":true}}"#,
        )
        .unwrap();
        let loaded = UiState::load(&path);
        let main = loaded.main_window.clone().unwrap();
        assert_eq!(main.section(), None, "a section this version doesn't know");
        assert!(main.sidebar_visible, "shown unless saved hidden");
        loaded.save(&path).unwrap();
        let again: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(again["tips"]["tray_shown"], Value::Bool(true));
        assert_eq!(again["main_window"]["section"], "timeline");
    }

    #[gpui::test]
    fn legacy_sections_migrate_without_dropping_saved_window_data(cx: &mut gpui::TestAppContext) {
        for (old, expected) in [
            ("library", Section::Meetings),
            ("review_queue", Section::Review),
            ("people", Section::People),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(FILE_NAME);
            let original = serde_json::json!({
                "main_window": {
                    "section": old,
                    "sidebar_width": 229.5,
                    "library_width": 342.0,
                    "future_pane": {"collapsed": true},
                    "window": {
                        "mode": "windowed",
                        "frame": {"x": 0.0, "y": 0.0, "width": 950.0, "height": 780.0, "future_scale": 2}
                    }
                },
                "settings_page": "recording",
                "update_notices": {"future_feed": true},
                "future_window": {"visible": true}
            });
            std::fs::write(&path, serde_json::to_vec(&original).unwrap()).unwrap();
            cx.update(|cx| {
                install(dir.path(), cx);
                assert_eq!(main_window_section(cx), Some(expected));
                save(cx).detach();
            });
            cx.run_until_parked();
            let mut saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(saved["main_window"]["section"], expected.key());
            saved["main_window"]
                .as_object_mut()
                .unwrap()
                .remove("sidebar_visible");
            saved["main_window"]["section"] = Value::String(old.into());
            assert_eq!(saved, original);
        }
    }

    #[test]
    fn sections_follow_the_sidebar() {
        assert_eq!(Section::of(&Route::Meetings), Section::Meetings);
        assert_eq!(
            Section::of(&Route::meeting(broscribe_core::MeetingId::random())),
            Section::Meetings
        );
        assert_eq!(Section::of(&Route::Review), Section::Review);
        assert_eq!(Section::of(&Route::people()), Section::People);
        assert_eq!(Section::of(&Route::Actions), Section::Actions);
        assert_eq!(Section::of(&Route::Activity), Section::Activity);
        assert_eq!(Section::of(&Route::Live), Section::Live);
        assert_eq!(Section::of(&Route::Import), Section::Import);
        assert_eq!(Section::of(&Route::Dictation), Section::Dictation);
        for section in Section::ALL {
            assert_eq!(Section::from_key(section.key()), Some(section));
            assert_eq!(Section::of(&section.route()), section);
        }
    }

    #[test]
    fn a_window_reopens_only_on_its_display_and_only_when_it_overlaps_enough() {
        let displays = [
            display("uuid:a", 0., 1440.),
            display("uuid:b", 1440., 1920.),
        ];
        assert_eq!(
            restorable(&windowed(100., 100., Some("uuid:a")), &displays),
            Some(0)
        );
        assert_eq!(
            restorable(&windowed(1600., 100., Some("uuid:b")), &displays),
            Some(1)
        );
        // Its display is gone.
        assert_eq!(
            restorable(&windowed(100., 100., Some("uuid:gone")), &displays),
            None
        );
        // Only 99 px of it lies on its display, either way.
        assert_eq!(
            restorable(&windowed(1341., 100., Some("uuid:a")), &displays),
            None
        );
        assert_eq!(
            restorable(&windowed(100., 901., Some("uuid:a")), &displays),
            None
        );
        // Exactly 100×100 is enough.
        assert_eq!(
            restorable(&windowed(1340., 900., Some("uuid:a")), &displays),
            Some(0)
        );
        // Off every display.
        assert_eq!(
            restorable(&windowed(-5000., 100., Some("uuid:a")), &displays),
            None
        );
        // Its display wasn't known: the first one it overlaps enough.
        assert_eq!(restorable(&windowed(1600., 100., None), &displays), Some(1));
        assert_eq!(restorable(&windowed(9000., 100., None), &displays), None);
        // Nonsense never opens a window.
        let mut broken = windowed(100., 100., Some("uuid:a"));
        broken.frame.width = f32::NAN;
        assert_eq!(restorable(&broken, &displays), None);
        broken.frame.width = 0.;
        assert_eq!(restorable(&broken, &displays), None);
    }

    #[test]
    fn about_keeps_its_size_and_returns_to_its_position() {
        let displays = [display("uuid:a", 0., 1440.)];
        let saved = SavedWindow {
            mode: WindowMode::Windowed,
            frame: Frame::new(300., 200., 600., 900.),
            display: Some("uuid:a".into()),
        };
        assert_eq!(
            restorable_position(&saved, (520., 560.), &displays),
            Some((0, Frame::new(300., 200., 520., 560.)))
        );
        let gone = SavedWindow {
            display: Some("uuid:b".into()),
            ..saved
        };
        assert_eq!(restorable_position(&gone, (520., 560.), &displays), None);
    }

    #[test]
    fn the_panel_returns_per_display_and_only_where_it_still_fits() {
        let laptop = display("uuid:laptop", 0., 1440.);
        let external = display("uuid:external", 1440., 2560.);
        let mut state = RecordingControlsState::default();
        state
            .frames
            .insert("uuid:laptop".into(), Frame::new(1000., 100., 420., 680.));
        state
            .frames
            .insert("uuid:external".into(), Frame::new(3500., 50., 480., 800.));
        state.last_display = Some("uuid:external".into());

        // Both present: the display it was last left on.
        assert_eq!(
            panel_frame(&state, &[laptop.clone(), external.clone()]),
            Some((1, Frame::new(3500., 50., 480., 800.)))
        );
        // That display is gone: the laptop's own frame.
        assert_eq!(
            panel_frame(&state, std::slice::from_ref(&laptop)),
            Some((0, Frame::new(1000., 100., 420., 680.)))
        );
        // A frame for a display that is gone is never used on another one.
        let only_external = RecordingControlsState {
            frames: BTreeMap::from([("uuid:external".into(), Frame::new(3500., 50., 480., 800.))]),
            last_display: Some("uuid:external".into()),
        };
        assert_eq!(
            panel_frame(&only_external, std::slice::from_ref(&laptop)),
            None
        );
        // Less than 100×100 of it on the visible area: today's placement.
        let mut edge = RecordingControlsState::default();
        edge.frames
            .insert("uuid:laptop".into(), Frame::new(1341., 100., 420., 680.));
        assert_eq!(panel_frame(&edge, std::slice::from_ref(&laptop)), None);
        edge.frames
            .insert("uuid:laptop".into(), Frame::new(100., -656., 420., 680.));
        assert_eq!(
            panel_frame(&edge, std::slice::from_ref(&laptop)),
            None,
            "under the menu bar"
        );
        // Held to the minimum and to half the visible width.
        let mut odd = RecordingControlsState::default();
        odd.frames
            .insert("uuid:laptop".into(), Frame::new(100., 100., 200., 300.));
        assert_eq!(
            panel_frame(&odd, std::slice::from_ref(&laptop)),
            Some((0, Frame::new(100., 100., 360., 440.)))
        );
        odd.frames
            .insert("uuid:laptop".into(), Frame::new(100., 100., 1200., 2000.));
        assert_eq!(
            panel_frame(&odd, std::slice::from_ref(&laptop)),
            Some((0, Frame::new(100., 100., 720., 900.)))
        );
        // The saved frame overlaps by 400 px, but shrinking it hides the entire panel.
        odd.frames
            .insert("uuid:laptop".into(), Frame::new(-800., 100., 1200., 500.));
        assert_eq!(panel_frame(&odd, std::slice::from_ref(&laptop)), None);
        // Nothing remembered.
        assert_eq!(
            panel_frame(&RecordingControlsState::default(), &[laptop, external]),
            None
        );
    }

    #[gpui::test]
    fn quit_flush_waits_for_in_flight_writes_retries_failures_and_honors_uninstall(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};

        // 1. Blocked in-flight detached write: quit flush must wait for the
        //    write mutex before completing.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let written = cx.update(|cx| {
            install(dir.path(), cx);
            cx.global::<UiStateStore>().written.clone()
        });
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let released = Arc::new(AtomicBool::new(false));
        let holder = {
            let written = written.clone();
            let released = released.clone();
            std::thread::spawn(move || {
                let guard = written.lock().unwrap();
                locked_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(60));
                released.store(true, Ordering::SeqCst);
                drop(guard);
            })
        };
        locked_rx.recv().unwrap();
        let waited = Arc::new(AtomicBool::new(false));
        let waited_check = waited.clone();
        let released_check = released.clone();
        cx.update(|cx| {
            remember_sidebar(false, cx);
            save(cx).detach();
            let flush = flush_on_quit(cx);
            cx.spawn(async move |_| {
                flush.await;
                waited_check.store(released_check.load(Ordering::SeqCst), Ordering::SeqCst);
            })
            .detach();
        });
        cx.run_until_parked();
        holder.join().unwrap();
        assert!(
            waited.load(Ordering::SeqCst),
            "quit flush returned before the in-flight write lock was released"
        );
        assert!(!UiState::load(&path).main_window.unwrap().sidebar_visible);

        // 2. Temporarily failed detached write: quit flush retries once the
        //    path is writable again without needing a new edit.
        let retry_dir = tempfile::tempdir().unwrap();
        let retry_path = retry_dir.path().join(FILE_NAME);
        std::fs::create_dir(&retry_path).unwrap();
        cx.update(|cx| {
            install(retry_dir.path(), cx);
            remember_sidebar(false, cx);
            save(cx).detach();
        });
        cx.run_until_parked();
        assert!(retry_path.is_dir());
        std::fs::remove_dir(&retry_path).unwrap();
        cx.update(|cx| {
            let flush = flush_on_quit(cx);
            cx.spawn(async move |_| flush.await).detach();
        });
        cx.run_until_parked();
        assert!(
            retry_path.is_file(),
            "quit flush did not retry failed write"
        );
        assert!(
            !UiState::load(&retry_path)
                .main_window
                .unwrap()
                .sidebar_visible
        );

        // 3. Uninstall suspension before quit retry: never recreates the deleted
        //    data folder.
        let uninstall_dir = tempfile::tempdir().unwrap();
        let data_dir = uninstall_dir.path().join("data");
        std::fs::create_dir(&data_dir).unwrap();
        let uninstall_path = data_dir.join(FILE_NAME);
        std::fs::create_dir(&uninstall_path).unwrap();
        cx.update(|cx| {
            install(&data_dir, cx);
            remember_sidebar(false, cx);
            save(cx).detach();
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let suspend = suspend_for_uninstall(cx);
            cx.spawn(async move |_| suspend.await).detach();
        });
        cx.run_until_parked();
        std::fs::remove_dir_all(&data_dir).unwrap();
        cx.update(|cx| {
            let flush = flush_on_quit(cx);
            cx.spawn(async move |_| flush.await).detach();
        });
        cx.run_until_parked();
        assert!(
            !data_dir.exists(),
            "quit flush recreated data folder after uninstall suspension"
        );
    }
}
