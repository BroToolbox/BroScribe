//! People (design §4 "People", plan §4.3): the list of people in the library
//! with their emails, meetings, talk time and voice samples, and a detail
//! pane to edit name / aliases / emails / notes (through `broscribe people
//! edit --spec-stdin`, the CLI parity endpoint: values on stdin, fenced by
//! the revision read when the editor opened, so a reload never moves the
//! editor's baseline and a field changed elsewhere is kept or the save is
//! refused, never overwritten; a saved edit offers a short Undo through
//! `people undo-edit`), play voice samples for their source range and forget
//! a voice or a person after a confirmation (no Undo: design §4 People).
//! Cached directory photos show in the list and detail; the detail searches
//! the signed-in accounts' directories (`broscribe people lookup`), links a
//! result's email to the person and fetches their photo (`broscribe people
//! photo`, exact email only), all on the background executor and fenced by
//! person existence and account generation (design §10).
//!
//! This module also holds the bounded sample playback shared with the review
//! queue ([`SamplePlayback`], plan §8 items 12, 15, 16): the sample's file is
//! located on the background executor within [`SAMPLE_START_DEADLINE`];
//! natively playable files are prepared by the
//! [`AudioPlayer`](broscribe_platform::AudioPlayer) (its probe runs on the
//! background executor, bounded and cancellable) and then played, other
//! formats play from the playback cache made by the CLI worker (a
//! `playback-cache` job is queued when the cache does not exist yet). The
//! player is polled at 4 Hz only while a sample loads or plays; the clip's
//! end timer starts once its audio plays. Stopping, starting another sample
//! or releasing the owning view cancels a start in flight and stops the
//! sample; a superseded start ends silently.
//!
//! Mounting: `cx.new(|cx| PeopleView::new(state.clone(), window, cx))` once
//! per window, rendered for [`Route::People`](crate::state::Route::People).
//! Playback needs [`AppState::set_player`] to have installed a player;
//! without one the sample buttons report that playback is unavailable.

pub(crate) fn render(view: Option<&Entity<PeopleView>>) -> gpui::AnyElement {
    div().size_full().children(view.cloned()).into_any_element()
}

use crate::i18n::{self, Key};
use crate::ui::kit::{self, StatusKind, button};
use crate::views::actions::data::{self as actions, Edit as ActionEdit};
use crate::views::person_picker::{self, PeopleIndex};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::ui::kit::Button;
use crate::ui::kit::Input;
use crate::ui::kit::Textarea;
use broscribe_core::index::{
    ActionItem, ActionQuery, Index, MeetingHit, PersonSummary, SearchQuery,
};
use broscribe_core::ops::{
    self, ForgetOutcome, PersonEditSpec, PersonField, PersonRevision, PersonState,
};
use broscribe_core::schema::{Person, Strength, VoiceprintKind};
use broscribe_core::{Error, Library, MeetingId, PersonId, Result};
use broscribe_integrations::IntegrationId;
use broscribe_platform::PlayerState;
use broscribe_platform::player::{
    PLAYBACK_CACHE_CHANGED, PLAYBACK_CANCELLED, PLAYBACK_NEEDS_CACHE, PLAYBACK_SUPERSEDED,
    PlaybackCancel, PlaybackPreparation, PreparedPlayback,
};
use chrono::{DateTime, FixedOffset};
use gpui::component::button::ButtonVariants as _;
use gpui::component::input::{InputEvent, InputState, TextareaState, Undo};
use gpui::component::kbd::Kbd;
use gpui::component::popover::Popover;
use gpui::component::{ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Context, Entity, FocusHandle, Focusable,
    Image, ImageFormat, ImageSource, InteractiveElement as _, IntoElement, KeyDownEvent,
    ParentElement as _, PathPromptOptions, Render, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, WeakEntity, Window, div,
};

use crate::jobs::{
    ChildKind, CliError, CliRunner, core_user_text_in, failure_text, playback_cache_failure_in,
};
use crate::state::{AppState, Route};
#[cfg(test)]
use crate::ui::format::spoken_length;
use crate::ui::kit::fact_row;
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{heading, text_line, title};
use crate::views::meeting::PersonLabel;
use crate::views::meeting::{PLAYBACK_TICK, enqueue_playback_cache, prepare_verified_cache};
use crate::views::settings::muted;
use crate::views::speaker_review::UNDO_WINDOW;

mod editor;
pub use editor::*;
mod own_voice;
mod render;
mod sections;

/// Sub-folder of `people/<id>/` holding the kept enrollment passage.
pub use broscribe_core::ops::ENROLLMENT_DIR;

const PERSON_MEETINGS_SHOWN: usize = 10;
const PERSON_SAMPLES_SHOWN: usize = 5;
const TYPE_SELECT_WINDOW: Duration = Duration::from_millis(500);

gpui::actions!(
    people,
    [
        ForgetSelectedPerson,
        SavePerson,
        CancelPersonEdit,
        KeepEditingPerson
    ]
);

// ---- shared sample playback ----

pub use broscribe_core::ops::{
    Clip, ClipFiles, ClipSource, ClipUnavailableReason, PlaybackCache, clip_of, locate_clip,
};

/// What to do to play a clip.
#[derive(Clone, Debug, PartialEq)]
pub enum ClipPlan {
    Play {
        path: PathBuf,
        cache: Option<(MeetingId, String)>,
        start_s: f64,
        end_s: f64,
    },
    /// Queue a `playback-cache` job, then play the cache.
    PrepareCache {
        meeting_id: MeetingId,
        sha256: String,
    },
    Unavailable(Key),
}

/// Decides how to play `clip` given its files and what the player plays
/// natively. Cache positions are recording-relative, like the original's.
pub fn plan_clip(files: ClipFiles, clip: &Clip, natively: impl Fn(&Path) -> bool) -> ClipPlan {
    let play = |path, cache| ClipPlan::Play {
        path,
        cache,
        start_s: clip.start_s,
        end_s: clip.end_s,
    };
    match files {
        ClipFiles::Unavailable(reason) => ClipPlan::Unavailable(match reason {
            ClipUnavailableReason::VoiceReadingDeleted => Key::PeopleStateReadingDeleted,
            ClipUnavailableReason::MeetingDeleted => Key::PeopleStateMeetingDeleted,
            ClipUnavailableReason::NoRecording => Key::PeopleStateNoRecording,
            ClipUnavailableReason::SampleRecordingReplaced => Key::PeopleStateSampleReplaced,
            ClipUnavailableReason::RecordingDeleted => Key::PeopleStateRecordingDeleted,
            ClipUnavailableReason::RecordingMissing => Key::PeopleStateRecordingMissing,
        }),
        ClipFiles::Found {
            audio,
            cache,
            mix_required,
        } => {
            if !mix_required && natively(&audio) {
                return play(audio, None);
            }
            match cache {
                Some(c) if c.exists => play(c.path, Some((c.meeting_id, c.sha256))),
                Some(c) => ClipPlan::PrepareCache {
                    meeting_id: c.meeting_id,
                    sha256: c.sha256,
                },
                None => ClipPlan::Unavailable(Key::PeopleStateUnsupported),
            }
        }
    }
}

#[allow(
    clippy::large_enum_variant,
    reason = "Keep common playback preparation inline instead of allocating on every sample start."
)]
enum StartOutcome {
    /// The player issued a preparation of the file for this view: it runs
    /// off the UI loop, then plays the clip.
    Preparing {
        preparation: PlaybackPreparation,
        pending: PendingStart,
    },
    /// The recording needs its playable cache first.
    MakeCache {
        meeting_id: MeetingId,
        sha256: String,
    },
    Unavailable(SampleStatus),
}

/// A start whose file the player is preparing.
struct PendingStart {
    /// The player's owner token this view holds.
    owner: u64,
    start_s: f64,
    end_s: f64,
    /// Meeting and recording hash for the cache at the preparation's path.
    cache: Option<(MeetingId, String)>,
    /// The clip and its files, planned again without native playback when
    /// the player answers that the file needs the playable cache; `None`
    /// once that was done (the cache itself is not retried).
    retry: Option<(ClipFiles, Clip)>,
}

/// Takes the player and asks it to prepare `clip`'s file (UI loop: the
/// player does no file I/O here).
fn begin_clip(state: &mut AppState, files: ClipFiles, clip: &Clip) -> StartOutcome {
    let Some(player) = state.player_mut() else {
        return StartOutcome::Unavailable(SampleStatus::Unavailable(
            Key::PeopleStatePlaybackUnavailable,
        ));
    };
    match plan_clip(files.clone(), clip, |path| player.can_play_natively(path)) {
        ClipPlan::Play {
            path,
            cache,
            start_s,
            end_s,
        } => {
            let owner = state.claim_player();
            match state
                .player_owned(owner)
                .expect("player was checked")
                .prepare(&path)
            {
                Ok(preparation) => StartOutcome::Preparing {
                    preparation,
                    pending: PendingStart {
                        owner,
                        start_s,
                        end_s,
                        retry: cache.is_none().then(|| (files, clip.clone())),
                        cache,
                    },
                },
                Err(e) => StartOutcome::Unavailable(SampleStatus::Failed(
                    Key::PeopleStateSampleFailed,
                    Box::new(e),
                )),
            }
        }
        ClipPlan::PrepareCache { meeting_id, sha256 } => {
            StartOutcome::MakeCache { meeting_id, sha256 }
        }
        ClipPlan::Unavailable(key) => StartOutcome::Unavailable(SampleStatus::Unavailable(key)),
    }
}

fn localized_load_failure(error: &Error, cx: &App) -> String {
    let locale = i18n::locale(cx);
    load_failure_in(&core_user_text_in(locale, error), locale)
}

fn people_failure(heading: Key, error: &Error, cx: &App) -> String {
    failure_text(
        i18n::t(heading, cx),
        &core_user_text_in(i18n::locale(cx), error),
        "",
    )
}

/// "Couldn't load people. {Cause}. Try again." (WRT-08)
pub(super) fn load_failure_in(cause: &str, locale: i18n::Locale) -> String {
    failure_text(
        i18n::t_in(locale, Key::PeopleStateLoadFailed),
        cause,
        i18n::t_in(locale, Key::PeopleStateRetry),
    )
}

/// Sample actions depend on the phase, including while the language changes.
/// Resolve both the heading and any cause in the same locale at render time.
#[derive(Debug)]
pub(super) enum SampleStatus {
    Loading,
    PreparingCache,
    Unavailable(Key),
    Failed(Key, Box<Error>),
    PlayerFailed,
    CacheFailed(Option<String>),
    PreparedMissing,
}

impl SampleStatus {
    fn is_pending(&self) -> bool {
        matches!(self, Self::Loading | Self::PreparingCache)
    }

    pub(super) fn text(&self, cx: &App) -> String {
        let locale = i18n::locale(cx);
        let (heading, cause) = match self {
            Self::Loading => return i18n::t(Key::PeopleStateLoadingSample, cx).to_owned(),
            Self::PreparingCache => return i18n::t(Key::PeopleStatePreparingCache, cx).to_owned(),
            Self::Unavailable(key) => return i18n::t(*key, cx).to_owned(),
            Self::Failed(Key::PeopleStateSampleFailed, error) => (
                Key::PeopleStateSampleFailed,
                crate::jobs::player_error_in(locale, error),
            ),
            Self::Failed(key, error) => (*key, core_user_text_in(locale, error)),
            Self::PlayerFailed => (
                Key::PeopleStateSampleFailed,
                i18n::t(Key::MeetingFailurePlayerStopped, cx).to_owned(),
            ),
            Self::CacheFailed(error) => (
                Key::PeopleStatePrepareFailed,
                playback_cache_failure_in(locale, error.as_deref()),
            ),
            Self::PreparedMissing => (
                Key::PeopleStatePrepareFailed,
                i18n::t(Key::PeopleStatePreparedMissing, cx).to_owned(),
            ),
        };
        failure_text(i18n::t(heading, cx), &cause, "")
    }
}

/// How long finding a sample's file may take before the start is abandoned.
pub const SAMPLE_START_DEADLINE: std::time::Duration = std::time::Duration::from_secs(15);

/// One view's sample playback: which sample is active (by a view-chosen
/// key), whether it plays, and a status line. Starting a sample stops the
/// previous one; results of a superseded start are discarded (generation).
/// Releasing the view that owns it stops its sample (the player is shared
/// by every view, so a released view never leaves it playing).
#[derive(Default)]
pub struct SamplePlayback {
    active: Option<SharedString>,
    playing: bool,
    status: Option<SampleStatus>,
    generation: u64,
    tick: Option<Task<()>>,
    cache_wait: Option<Task<()>>,
    owner: Option<u64>,
    end_timer: Option<Task<()>>,
    /// End of the current clip, recording-relative.
    end_s: f64,
    /// Cancels the current start: finding the file, then the player's
    /// preparation of it.
    cancel: Option<PlaybackCancel>,
    /// Stops the sample when the owning view is released.
    release: Option<Subscription>,
}

impl SamplePlayback {
    /// Key of the sample playing, loading or reporting a status.
    pub fn active(&self) -> Option<&SharedString> {
        self.active.as_ref()
    }

    pub fn is_playing(&self, key: &str) -> bool {
        self.playing && self.active.as_ref().is_some_and(|k| k.as_ref() == key)
    }

    pub(super) fn status_of(&self, key: &str) -> Option<&SampleStatus> {
        match &self.active {
            Some(k) if k.as_ref() == key => self.status.as_ref(),
            _ => None,
        }
    }

    pub(crate) fn is_pending(&self, key: &str) -> bool {
        self.status_of(key).is_some_and(SampleStatus::is_pending)
    }

    /// Plays `clip`, or stops it when `key` is already playing or loading.
    /// `field` returns this playback inside the view `V`.
    pub fn toggle<V: 'static>(
        &mut self,
        key: SharedString,
        clip: Clip,
        state: &Entity<AppState>,
        cx: &mut Context<V>,
        field: fn(&mut V) -> &mut SamplePlayback,
    ) {
        if self.is_playing(&key) || self.is_pending(&key) {
            self.stop(state, cx);
            cx.notify();
        } else {
            self.play(key, clip, state, cx, field);
        }
    }

    /// Plays `clip` (bounded to its range) after locating its file on the
    /// background executor.
    pub fn play<V: 'static>(
        &mut self,
        key: SharedString,
        clip: Clip,
        state: &Entity<AppState>,
        cx: &mut Context<V>,
        field: fn(&mut V) -> &mut SamplePlayback,
    ) {
        self.stop(state, cx);
        if self.release.is_none() {
            let state = state.clone();
            self.release = Some(cx.on_release(move |view, cx| field(view).stop(&state, cx)));
        }
        let generation = self.generation;
        self.active = Some(key);
        self.status = Some(SampleStatus::Loading);
        let cancel = PlaybackCancel::default();
        self.cancel = Some(cancel.clone());
        cx.notify();
        let (lib, cache_dir) = {
            let s = state.read(cx);
            (s.library().clone(), s.paths().cache_dir.clone())
        };
        let source = clip.source.clone();
        let task = cx.background_executor().spawn(async move {
            if cancel.is_cancelled() {
                return None;
            }
            Some(locate_clip(&lib, &cache_dir, &source))
        });
        let deadline = cx.background_executor().timer(SAMPLE_START_DEADLINE);
        let state = state.clone();
        cx.spawn(async move |this, cx| {
            let located = match futures::future::select(task, deadline).await {
                futures::future::Either::Left((located, _)) => located,
                futures::future::Either::Right(_) => {
                    this.update(cx, |view, cx| {
                        let pb = field(view);
                        if pb.generation == generation {
                            pb.abandon();
                            cx.notify();
                        }
                    })
                    .ok();
                    return;
                }
            };
            let Some(files) = located else {
                return;
            };
            this.update(cx, |view, cx| {
                if field(view).generation != generation {
                    return;
                }
                let outcome = match files {
                    Ok(files) => state.update(cx, |s, _| begin_clip(s, files, &clip)),
                    Err(e) => StartOutcome::Unavailable(SampleStatus::Failed(
                        Key::PeopleStateSampleOpenFailed,
                        Box::new(e),
                    )),
                };
                match outcome {
                    StartOutcome::Preparing {
                        preparation,
                        pending,
                    } => run_preparation(
                        field(view),
                        &state,
                        generation,
                        preparation,
                        pending,
                        cx,
                        field,
                    ),
                    StartOutcome::MakeCache { meeting_id, sha256 } => {
                        field(view).cache_wait = Some(prepare_cache(
                            state.clone(),
                            meeting_id,
                            sha256,
                            clip.clone(),
                            generation,
                            cx,
                            field,
                        ));
                        field(view).status = Some(SampleStatus::PreparingCache);
                    }
                    StartOutcome::Unavailable(status) => field(view).status = Some(status),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Stops this view's sample (if it holds the player) and forgets its
    /// status; a start in flight is cancelled (the player's preparation
    /// included) and its late result discarded. Never waits.
    pub fn stop(&mut self, state: &Entity<AppState>, cx: &mut App) {
        self.generation += 1;
        self.tick = None;
        self.cache_wait = None;
        self.end_timer = None;
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        if let Some(owner) = self.owner.take() {
            // Only while this view still holds the player: stops playback
            // and cancels a pending preparation, never another view's.
            state.update(cx, |s, _| s.release_player(owner));
        }
        self.playing = false;
        self.active = None;
        self.status = None;
    }

    /// Discard late results after the start deadline passes.
    fn abandon(&mut self) {
        self.generation += 1;
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.status = Some(SampleStatus::Unavailable(Key::PeopleStateSampleTimeout));
    }
}

/// Runs `preparation` (checking and probing the file, bounded by the
/// player's `PREPARE_TIMEOUT`) on the background executor, never on the UI
/// loop, then plays `pending` with its result.
fn run_preparation<V: 'static>(
    pb: &mut SamplePlayback,
    state: &Entity<AppState>,
    generation: u64,
    preparation: PlaybackPreparation,
    mut pending: PendingStart,
    cx: &mut Context<V>,
    field: fn(&mut V) -> &mut SamplePlayback,
) {
    pb.owner = Some(pending.owner);
    pb.end_s = pending.end_s;
    pb.cancel = Some(preparation.cancel_handle());
    let app = state.read(cx);
    let cache_check = pending.cache.take().map(|(id, sha)| {
        (
            app.library().clone(),
            app.paths().cache_dir.clone(),
            id,
            sha,
        )
    });
    let run = app.cli().spawn(cx.background_executor(), async move {
        match cache_check {
            Some((lib, cache_dir, id, sha)) => {
                prepare_verified_cache(preparation, &lib, &cache_dir, &id, &sha)
            }
            None => preparation.run(),
        }
    });
    let state = state.clone();
    cx.spawn(async move |this, cx| {
        let prepared = run.await;
        this.update(cx, |view, cx| {
            start_prepared(view, &state, generation, pending, prepared, cx, field)
        })
        .ok();
    })
    .detach();
}

/// The player prepared the file of start `generation` (off the UI loop):
/// plays it unless the start was superseded meanwhile (by this view, or by
/// another view taking the player), which ends silently. A file the player
/// can only play from the playable cache goes that way instead.
fn start_prepared<V: 'static>(
    view: &mut V,
    state: &Entity<AppState>,
    generation: u64,
    pending: PendingStart,
    prepared: Result<PreparedPlayback>,
    cx: &mut Context<V>,
    field: fn(&mut V) -> &mut SamplePlayback,
) {
    if field(view).generation != generation {
        return;
    }
    field(view).cancel = None;
    if prepared
        .as_ref()
        .is_err_and(|e| e.code() == PLAYBACK_NEEDS_CACHE)
    {
        play_from_cache(view, state, generation, pending, cx, field);
        cx.notify();
        return;
    }
    let owner = pending.owner;
    let started = prepared.map(|prepared| {
        state.update(cx, |s, _| {
            s.player_owned(owner)
                .map(|player| player.play_prepared(prepared, pending.start_s, Some(pending.end_s)))
        })
    });
    let pb = field(view);
    match started {
        Ok(Some(Ok(()))) => {
            pb.playing = true;
            pb.tick = Some(spawn_tick(state.clone(), generation, cx, field));
            observe(view, state, generation, cx, field);
        }
        // Another view took the player, or a newer request superseded this.
        Ok(None) => pb.reset(),
        Ok(Some(Err(e))) | Err(e)
            if matches!(e.code(), PLAYBACK_CANCELLED | PLAYBACK_SUPERSEDED) =>
        {
            pb.reset();
        }
        Ok(Some(Err(e))) | Err(e) if e.code() == PLAYBACK_CACHE_CHANGED => {
            pb.owner = None;
            pb.status = Some(SampleStatus::Unavailable(Key::PeopleStateRecordingChanged));
        }
        Ok(Some(Err(e))) | Err(e) => {
            pb.owner = None;
            pb.status = Some(SampleStatus::Failed(
                Key::PeopleStateSampleFailed,
                Box::new(e),
            ));
        }
    }
    cx.notify();
}

/// The player cannot play the clip's file itself: plays it from the
/// playable cache, or queues that cache, as for a format the player never
/// plays natively.
fn play_from_cache<V: 'static>(
    view: &mut V,
    state: &Entity<AppState>,
    generation: u64,
    pending: PendingStart,
    cx: &mut Context<V>,
    field: fn(&mut V) -> &mut SamplePlayback,
) {
    let owner = pending.owner;
    let Some((files, clip)) = pending.retry else {
        let pb = field(view);
        pb.owner = None;
        pb.status = Some(SampleStatus::Unavailable(Key::PeopleStateUnsupported));
        return;
    };
    match plan_clip(files, &clip, |_| false) {
        ClipPlan::Play {
            path,
            cache,
            start_s,
            end_s,
        } => match state.update(cx, |s, _| s.player_owned(owner).map(|p| p.prepare(&path))) {
            Some(Ok(preparation)) => run_preparation(
                field(view),
                state,
                generation,
                preparation,
                PendingStart {
                    owner,
                    start_s,
                    end_s,
                    cache,
                    retry: None,
                },
                cx,
                field,
            ),
            Some(Err(e)) => {
                let pb = field(view);
                pb.owner = None;
                pb.status = Some(SampleStatus::Failed(
                    Key::PeopleStateSampleFailed,
                    Box::new(e),
                ));
            }
            None => field(view).reset(),
        },
        ClipPlan::PrepareCache { meeting_id, sha256 } => {
            let pb = field(view);
            pb.owner = None;
            pb.status = Some(SampleStatus::PreparingCache);
            pb.cache_wait = Some(prepare_cache(
                state.clone(),
                meeting_id,
                sha256,
                clip,
                generation,
                cx,
                field,
            ));
        }
        ClipPlan::Unavailable(key) => {
            let pb = field(view);
            pb.owner = None;
            pb.status = Some(SampleStatus::Unavailable(key));
        }
    }
}

impl SamplePlayback {
    /// Nothing active (a superseded start).
    fn reset(&mut self) {
        self.owner = None;
        self.playing = false;
        self.active = None;
        self.status = None;
    }
}

/// Polls the player for this view's sample and applies what it reports;
/// returns whether to keep polling. The clip's end timer starts once audio
/// plays (not while the player is still loading the file), unless the player
/// ends clips itself.
fn observe<V: 'static>(
    view: &mut V,
    state: &Entity<AppState>,
    generation: u64,
    cx: &mut Context<V>,
    field: fn(&mut V) -> &mut SamplePlayback,
) -> bool {
    if field(view).generation != generation {
        return false;
    }
    let owner = field(view).owner;
    let mut ends_clips = false;
    let polled = state.update(cx, |s, _| {
        owner.and_then(|owner| s.player_owned(owner)).map(|p| {
            ends_clips = p.ends_clips();
            p.poll()
        })
    });
    let pb = field(view);
    match polled {
        Some(PlayerState::Loading { .. }) => {
            if pb.status.is_none() {
                pb.status = Some(SampleStatus::Loading);
                cx.notify();
            }
            true
        }
        Some(PlayerState::Playing { position_s }) => {
            if pb.status.take().is_some() {
                cx.notify();
            }
            if pb.end_timer.is_none()
                && !ends_clips
                && let Some(owner) = owner
            {
                let left = (pb.end_s - position_s).max(0.0);
                pb.end_timer = Some(spawn_end_timer(
                    state.clone(),
                    generation,
                    owner,
                    left,
                    cx,
                    field,
                ));
            }
            true
        }
        Some(PlayerState::Paused { .. }) => {
            pb.playing = false;
            cx.notify();
            false
        }
        Some(PlayerState::Failed { .. }) => {
            pb.playing = false;
            pb.status = Some(SampleStatus::PlayerFailed);
            cx.notify();
            false
        }
        Some(PlayerState::Finished { .. } | PlayerState::Stopped) | None => {
            pb.playing = false;
            pb.active = None;
            pb.status = None;
            cx.notify();
            false
        }
    }
}

/// Stops the clip `left_s` seconds after its audio started, without
/// waiting for the next poll.
fn spawn_end_timer<V: 'static>(
    state: Entity<AppState>,
    generation: u64,
    owner: u64,
    left_s: f64,
    cx: &mut Context<V>,
    field: fn(&mut V) -> &mut SamplePlayback,
) -> Task<()> {
    let duration = std::time::Duration::from_secs_f64(left_s);
    cx.spawn(async move |this, cx| {
        cx.background_executor().timer(duration).await;
        this.update(cx, |view, cx| {
            let pb = field(view);
            if pb.generation != generation {
                return;
            }
            state.update(cx, |state, _| state.release_player(owner));
            pb.owner = None;
            pb.playing = false;
            pb.active = None;
            pb.tick = None;
            cx.notify();
        })
        .ok();
    })
}

/// Polls the player at [`PLAYBACK_TICK`] while the sample loads or plays;
/// repaints only when that changes.
fn spawn_tick<V: 'static>(
    state: Entity<AppState>,
    generation: u64,
    cx: &mut Context<V>,
    field: fn(&mut V) -> &mut SamplePlayback,
) -> Task<()> {
    cx.spawn(async move |this, cx| {
        loop {
            cx.background_executor().timer(PLAYBACK_TICK).await;
            let keep_going = this
                .update(cx, |view, cx| observe(view, &state, generation, cx, field))
                .unwrap_or(false);
            if !keep_going {
                break;
            }
        }
    })
}

/// Queues the playable cache on the background executor and starts the
/// worker.
fn prepare_cache<V: 'static>(
    state: Entity<AppState>,
    meeting_id: MeetingId,
    sha256: String,
    clip: Clip,
    generation: u64,
    cx: &mut Context<V>,
    field: fn(&mut V) -> &mut SamplePlayback,
) -> Task<()> {
    use broscribe_core::queue::{JobState, Queue};
    let lib = state.read(cx).library().clone();
    let cache_dir = state.read(cx).paths().cache_dir.clone();
    let executor = cx.background_executor().clone();
    let failed = |error| SampleStatus::Failed(Key::PeopleStatePrepareFailed, Box::new(error));
    let enqueue = executor.spawn({
        let lib = lib.clone();
        let meeting_id = meeting_id.clone();
        let sha256 = sha256.clone();
        async move { enqueue_playback_cache(&lib, &meeting_id, &sha256) }
    });
    cx.spawn(async move |this, cx| {
        let result = async {
            let job = enqueue.await.map_err(failed)?;
            state.update(cx, |state, cx| state.kick_jobs(cx));
            loop {
                let lib = lib.clone();
                let cache_dir = cache_dir.clone();
                let meeting_id = meeting_id.clone();
                let sha256 = sha256.clone();
                let job = job.clone();
                let ready = executor
                    .spawn(async move {
                        let job = Queue::open(lib.root()).and_then(|queue| queue.get(&job));
                        if broscribe_core::ops::ready_playback_cache(
                            &lib,
                            &cache_dir,
                            &meeting_id,
                            &sha256,
                        )
                        .map_err(failed)?
                        .is_some()
                        {
                            return Ok(true);
                        }
                        let job = job.map_err(failed)?;
                        match job.state {
                            JobState::Failed => Err(SampleStatus::CacheFailed(job.error)),
                            JobState::Done => Err(SampleStatus::PreparedMissing),
                            _ => Ok(false),
                        }
                    })
                    .await?;
                if ready {
                    return Ok::<_, SampleStatus>(());
                }
                executor.timer(PLAYBACK_TICK).await;
            }
        }
        .await;
        let _ = this.update(cx, |view, cx| {
            let playback = field(view);
            if playback.generation != generation {
                return;
            }
            if let Err(status) = result {
                playback.status = Some(status);
                cx.notify();
            } else if let Some(key) = playback.active.clone() {
                playback.play(key, clip, &state, cx, field);
            }
        });
    })
}

// ---- small shared helpers ----

// ---- people: data ----

/// A row of the people list.
#[derive(Clone, Debug, PartialEq)]
pub struct PersonRow {
    pub summary: PersonSummary,
    /// Voiceprints in `voiceprints.json`.
    pub voice_samples: usize,
    pub enrolled: bool,
}

/// One voiceprint as the detail pane shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct VoiceSample {
    pub id: String,
    pub kind: VoiceprintKind,
    pub strength: Strength,
    pub device: Option<String>,
    pub meeting_id: Option<MeetingId>,
    pub meeting_title: Option<String>,
    pub meeting_date: Option<DateTime<FixedOffset>>,
    /// `None` when the sample has no playable source range.
    pub clip: Option<Clip>,
    /// Set when this sample sounds unlike the person's other recordings.
    pub outlier: Option<ops::SampleOutlier>,
    /// False for live unconfirmed `auto` samples backed by an automatic
    /// speaker assignment (rejecting the speaker removes them instead).
    pub removable: bool,
}

/// The selected person.
#[derive(Debug)]
pub struct PersonDetail {
    pub person: Person,
    pub notes: String,
    /// The persisted field hashes as read: an editor's baseline.
    pub revision: PersonRevision,
    pub samples: Vec<VoiceSample>,
    /// Meetings the person is named in, newest first.
    pub meetings: Vec<MeetingHit>,
    /// A damaged action file must not make a contact unavailable.
    pub open_actions: Option<Vec<ActionItem>>,
    identity_checks: Option<Result<ops::IdentityChecks>>,
    /// Arrives after the samples are shown.
    saved_voices: Option<Result<ops::SavedVoices>>,
}

impl PersonDetail {
    /// What the saved voice check says about a sample the user has not kept.
    fn doubt(&self, sample_id: &str) -> Option<&ops::SavedVoice> {
        let found = self.saved_voices.as_ref()?.as_ref().ok()?;
        let mut samples = found.samples.iter().filter(|s| !s.kept);
        samples.find(|s| s.sample_id == sample_id)
    }
}

/// Every indexed person with their voice-sample count; empty without an index.
fn people_rows(lib: &Library) -> Result<(Vec<PersonRow>, bool)> {
    let (mut summaries, incomplete) = match Index::read_people(lib, || Ok(())) {
        Ok(result) => result,
        Err(Error::NotFound(_)) if !Index::path(lib.root()).exists() => {
            return Ok((Vec::new(), false));
        }
        Err(e) => return Err(e),
    };
    summaries.sort_by_key(|person| !person.is_self);
    let rows = summaries
        .into_iter()
        .map(|summary| {
            let voices = ops::voiceprint_summary(lib, &summary.id);
            let (voice_samples, enrolled) = match voices.as_deref() {
                Ok((owner, count, has_enrollment)) if *owner == summary.id => {
                    (*count, summary.is_self && *has_enrollment)
                }
                Ok((owner, ..)) => {
                    tracing::warn!(
                        person = %summary.id,
                        owner = %owner,
                        "ignoring voiceprints belonging to a different profile"
                    );
                    (0, false)
                }
                Err(e) => {
                    tracing::warn!(code = e.code(), "reading voiceprints");
                    (0, false)
                }
            };
            PersonRow {
                summary,
                voice_samples,
                enrolled,
            }
        })
        .collect();
    Ok((rows, incomplete))
}

/// The person's files, voice samples and meetings.
pub fn load_detail(lib: &Library, id: &PersonId, locale: i18n::Locale) -> Result<PersonDetail> {
    let PersonState {
        person,
        notes,
        revision,
    } = ops::person_state(lib, id)?;
    let prints = match lib.load_voiceprints(id)? {
        prints if prints.person_id == *id => prints,
        prints => {
            tracing::warn!(
                person = %id,
                owner = %prints.person_id,
                "ignoring voiceprints belonging to a different profile"
            );
            broscribe_core::schema::Voiceprints::empty(id.clone())
        }
    };
    let (index, meetings) = match Index::open_readonly(lib.root()) {
        Ok(index) => {
            let meetings = index.search_meetings(&SearchQuery {
                person: Some(id.as_str().to_owned()),
                ..SearchQuery::default()
            })?;
            (Some(index), meetings)
        }
        Err(Error::NotFound(_)) if !Index::path(lib.root()).exists() => (None, Vec::new()),
        Err(e) => return Err(e),
    };
    let pending = if index.is_some() {
        Index::pending_review_meetings(lib.root()).unwrap_or_default()
    } else {
        BTreeSet::new()
    };
    let mut titles: HashMap<MeetingId, (Option<String>, DateTime<FixedOffset>)> = meetings
        .iter()
        .map(|m| (m.meeting_id.clone(), (m.title.clone(), m.started_at)))
        .collect();
    let mut loaded_meetings: HashMap<MeetingId, Option<broscribe_core::schema::Meeting>> =
        HashMap::new();
    // Most samples carry their own clip. Scan the meeting tree only if
    // this profile needs a canonical read, then reuse it for every sample.
    let lookup = std::cell::OnceCell::new();
    let load = |id: &MeetingId| {
        lookup
            .get_or_init(|| lib.meeting_lookup_tolerant().ok())
            .as_ref()
            .and_then(|lookup| lookup.load_without_words(id).ok())
    };
    let mut samples = Vec::with_capacity(prints.embeddings.len());
    for vp in &prints.embeddings {
        let (meeting_title, meeting_date) = match &vp.source.meeting_id {
            Some(mid) => {
                if !titles.contains_key(mid) && !loaded_meetings.contains_key(mid) {
                    // A sample from a meeting the person is no longer named in.
                    let loaded = load(mid);
                    if let Some(m) = &loaded {
                        titles.insert(mid.clone(), (m.title.clone(), m.started_at));
                    }
                    loaded_meetings.insert(mid.clone(), loaded);
                }
                match titles.get(mid) {
                    Some((title, date)) => (title.clone(), Some(*date)),
                    None => (None, None),
                }
            }
            None => (None, None),
        };
        let removable = if vp.strength == Strength::Weak
            && vp.source.kind == VoiceprintKind::Auto
            && let Some(mid) = &vp.source.meeting_id
        {
            // Fast path for button visibility only; `ops::remove_voice_sample`
            // always re-checks canonical `meeting.json` under the writer lock.
            let indexed_not_auto = index
                .as_ref()
                .filter(|_| !pending.contains(mid))
                .and_then(|idx| idx.has_auto_speaker_for_person(mid, id).ok())
                == Some(false);
            if indexed_not_auto {
                true
            } else {
                let meeting = loaded_meetings
                    .entry(mid.clone())
                    .or_insert_with(|| load(mid));
                match meeting {
                    Some(meeting) => {
                        !ops::is_live_auto_sample_in_meeting(meeting, id, vp).unwrap_or(true)
                    }
                    None => true,
                }
            }
        } else {
            true
        };
        samples.push(VoiceSample {
            id: vp.id.clone(),
            kind: vp.source.kind,
            strength: vp.strength,
            device: vp.device.clone(),
            meeting_id: vp
                .source
                .meeting_id
                .clone()
                .filter(|id| titles.contains_key(id)),
            meeting_title,
            meeting_date,
            clip: match &vp.source.meeting_id {
                // A sample saved without ranges plays one turn of its speaker.
                Some(mid) if ops::sample_reads_meeting(&vp.source) => {
                    let meeting = loaded_meetings
                        .entry(mid.clone())
                        .or_insert_with(|| load(mid));
                    ops::clip_of_sample_in_meeting(meeting.as_ref(), id, &vp.source)
                }
                _ => clip_of(id, &vp.source),
            },
            outlier: None,
            removable,
        });
    }
    let open_actions = if index.is_some() {
        Index::open_for_actions(lib)
            .and_then(|index| {
                let index = index.with_voice_words(crate::ui::format::voice_words_in(locale));
                index.list_actions(&ActionQuery {
                    owner: Some(id.clone()),
                    status: Some(broscribe_core::schema::ActionStatus::Open),
                    ..Default::default()
                })
            })
            .map_err(|error| tracing::warn!(code = error.code(), "reading assigned actions"))
            .ok()
    } else {
        Some(Vec::new())
    };
    Ok(PersonDetail {
        open_actions,
        person,
        notes,
        revision,
        samples,
        meetings,
        identity_checks: None,
        saved_voices: None,
    })
}

/// Forget voice or forget person.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForgetKind {
    Voice,
    Person,
}

#[derive(Debug)]
struct ForgetReceipt {
    outcome: ForgetOutcome,
    retained: Option<RetainedItems>,
    locale: i18n::Locale,
}

/// The user can copy the original receipt, including paths. Only three titles
/// and a count are needed to redraw the on-screen disclosure.
#[derive(Debug, Default)]
struct RetainedItems {
    details: String,
    titles: Vec<Option<String>>,
    remaining: usize,
    /// Copies of meeting folders stayed ([`ForgetOutcome::left_in_place`]).
    copies: bool,
}

#[cfg(test)]
fn forget(
    lib: &Library,
    data_dir: &Path,
    id: &PersonId,
    kind: ForgetKind,
) -> Result<ForgetReceipt> {
    forget_in(lib, data_dir, id, kind, i18n::Locale::EnUs)
}

fn forget_in(
    lib: &Library,
    data_dir: &Path,
    id: &PersonId,
    kind: ForgetKind,
    locale: i18n::Locale,
) -> Result<ForgetReceipt> {
    broscribe_integrations::with_forget(
        lib,
        data_dir,
        broscribe_integrations::ForgetSubject::Reference(id.as_str()),
        kind == ForgetKind::Voice,
        || Ok(()),
        |tx, _, outcome| {
            let retained =
                (!outcome.is_pending()).then(|| retained_after_forget(tx, &outcome, kind, locale));
            Ok(ForgetReceipt {
                outcome,
                retained,
                locale,
            })
        },
    )
}

fn retained_after_forget(
    tx: &broscribe_core::WriteTx<'_>,
    outcome: &ForgetOutcome,
    kind: ForgetKind,
    locale: i18n::Locale,
) -> RetainedItems {
    let mut items = RetainedItems::default();
    let mut details = retained_message(kind, locale);
    if kind == ForgetKind::Voice {
        details.push_str(&format!(
            "\n\n{}\n{}",
            i18n::t_in(locale, Key::PeopleStateProfile),
            tx.library().person_dir(&outcome.person_id).display()
        ));
    }
    for id in &outcome.meetings_changed {
        let Ok((dir, meeting)) = tx.find_meeting_without_segments(id) else {
            continue;
        };
        let title = meeting
            .title
            .as_deref()
            .filter(|title| !title.trim().is_empty());
        if items.titles.len() < 3 {
            items.titles.push(title.map(str::to_owned));
        } else {
            items.remaining += 1;
        }
        let title = title.unwrap_or_else(|| i18n::t_in(locale, Key::CommonUntitledMeeting));
        details.push_str(&format!("\n\n{title}\n{}", dir.display()));
        let transcript = dir.join(broscribe_core::paths::MEETING_MD);
        if transcript.is_file() {
            details.push_str(&format!("\n{}", transcript.display()));
        }
        if let Some(recording) = &meeting.recording {
            let main = (recording.state == broscribe_core::schema::RecordingState::Available)
                .then_some(recording.path.as_path());
            let tracks = recording.sources.iter().map(|track| track.path.as_path());
            let mut shown = HashSet::new();
            for path in main.into_iter().chain(tracks).map(|path| dir.join(path)) {
                if path.is_file() && shown.insert(path.clone()) {
                    details.push_str(&format!("\n{}", path.display()));
                }
            }
        }
    }
    if !outcome.left_in_place.is_empty() {
        items.copies = true;
        details.push_str("\n\n");
        details.push_str(i18n::t_in(locale, Key::PeopleStateRetainedCopies));
        for item in &outcome.left_in_place {
            details.push_str(&format!("\n{}", item.path.display()));
        }
    }
    items.details = details;
    items
}

fn retained_message(kind: ForgetKind, locale: i18n::Locale) -> String {
    let mut words = i18n::t_in(locale, Key::PeopleStateRetained).to_owned();
    if kind == ForgetKind::Voice {
        words.push(' ');
        words.push_str(i18n::t_in(locale, Key::PeopleStateRetainedProfile));
    }
    words
}

// ---- people: directory lookup and photos ----

/// A directory search result and the account generation it was read under.
#[derive(Clone, Debug, PartialEq)]
pub struct DirectoryMatch {
    pub integration: IntegrationId,
    pub generation: u64,
    pub source: Option<broscribe_integrations::AccountDirectorySource>,
    pub name: Option<String>,
    pub email: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DirectorySearch {
    pub results: Vec<DirectoryMatch>,
    /// One line per signed-in account that could not be searched.
    pub errors: Vec<AccountProblem>,
}

/// Each account's generation (its sign-in epoch) when read.
pub type AccountGenerations = BTreeMap<IntegrationId, u64>;

fn account_generations(data_dir: &Path) -> AccountGenerations {
    IntegrationId::ALL
        .into_iter()
        .filter_map(|id| {
            broscribe_integrations::account_generation(data_dir, id)
                .ok()
                .map(|generation| (id, generation))
        })
        .collect()
}

/// `people lookup` output. An account whose generation changed while the
/// search ran (signed out or replaced) contributes no results.
pub fn parse_lookup(
    value: &serde_json::Value,
    before: &AccountGenerations,
    after: &AccountGenerations,
) -> DirectorySearch {
    let mut search = DirectorySearch {
        errors: account_errors(value),
        ..DirectorySearch::default()
    };
    for result in value["results"].as_array().into_iter().flatten() {
        let Ok(integration) =
            serde_json::from_value::<IntegrationId>(result["integration"].clone())
        else {
            continue;
        };
        let person = &result["person"];
        let source = serde_json::from_value::<broscribe_integrations::AccountDirectorySource>(
            person["source"].clone(),
        )
        .ok();
        let generation = if integration == IntegrationId::MicrosoftGraph {
            let Some(source) = &source else {
                continue;
            };
            if source.account.integration.as_str() != integration.as_str() {
                continue;
            }
            source.generation
        } else {
            let (Some(read_at), Some(now)) = (before.get(&integration), after.get(&integration))
            else {
                continue;
            };
            if read_at != now {
                continue;
            }
            *now
        };
        let text = |value: &serde_json::Value| {
            value
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        search.results.push(DirectoryMatch {
            integration,
            generation,
            source,
            name: text(&person["name"]),
            email: text(&person["email"]),
        });
    }
    search
}

/// Keep the account identity separate from the localized cause. Two accounts
/// from the same provider can have the same display name.
#[derive(Clone, Debug, PartialEq)]
pub struct AccountProblem {
    account: String,
    error: CliError,
}

impl AccountProblem {
    fn text_in(&self, locale: i18n::Locale) -> String {
        let cause = match self.error.code.as_str() {
            "conditional_access_blocked" => {
                i18n::t_in(locale, Key::FeedbackSettingsCalendarBlocked).to_owned()
            }
            "signed_out" => i18n::t_in(locale, Key::FeedbackCauseReauth).to_owned(),
            "forbidden" => i18n::t_in(locale, Key::PeopleStateDirectoryForbidden).to_owned(),
            "transient" | "timeout" => {
                i18n::t_in(locale, Key::PeopleStateDirectoryUnavailable).to_owned()
            }
            "superseded" => i18n::t_in(locale, Key::PeopleStateAccountChanged).to_owned(),
            _ => self.error.user_text_in(locale),
        };
        let cause = if cause.is_empty() {
            i18n::t_in(locale, Key::FeedbackCauseRefusal)
        } else {
            &cause
        };
        if self.account.is_empty() {
            return cause.to_owned();
        }
        i18n::fmt_in(
            locale,
            Key::PeopleStateAccountProblem,
            &[("account", &self.account), ("cause", cause)],
        )
    }
}

fn account_errors(value: &serde_json::Value) -> Vec<AccountProblem> {
    value["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| {
            let integration = e["account"]["integration"]
                .as_str()
                .or_else(|| e["integration"].as_str())
                .unwrap_or_default();
            let mut account = e["account"]["account_id"]
                .as_str()
                .map(|handle| format!("{integration}/{handle}"))
                .unwrap_or_else(|| integration.to_owned());
            if let Some(label) = e["account_label"]
                .as_str()
                .filter(|label| !label.is_empty())
            {
                account = format!("{account} ({label})");
            }
            AccountProblem {
                account,
                error: CliError::answered(
                    e["code"].as_str().unwrap_or_default(),
                    e["message"].as_str().unwrap_or_default(),
                ),
            }
        })
        .collect()
}

/// Searches the signed-in accounts' directories through `people lookup
/// --query-stdin` (the query never in argv; blocking: background executor
/// only). Never creates a local person.
fn search_directory(
    cli: &CliRunner,
    data_dir: &Path,
    query: &str,
) -> std::result::Result<DirectorySearch, DirectoryMessage> {
    let before = account_generations(data_dir);
    let args = crate::views::settings::args(["people", "lookup", "--query-stdin"]);
    let stdin = serde_json::to_vec(&serde_json::json!({ "query": query }))
        .expect("a lookup query serializes");
    let value = cli
        .run_blocking_stdin(&args, ChildKind::Command, stdin)
        .map_err(|e| DirectoryMessage::Command(Key::PeopleStateDirectoryFailed, e))?;
    Ok(parse_lookup(
        &value,
        &before,
        &account_generations(data_dir),
    ))
}

/// The `people edit` change linking `email` to `person`; `None` when they
/// already have that exact address (case-insensitive).
pub fn link_edit(person: &Person, email: &str) -> Option<PersonEditSpec> {
    let email = email.trim();
    (!email.is_empty() && !person.emails.iter().any(|e| e.eq_ignore_ascii_case(email))).then(|| {
        PersonEditSpec {
            add_emails: vec![email.to_owned()],
            ..PersonEditSpec::default()
        }
    })
}

/// Why `found` can no longer be linked, if so: the person was forgotten, the
/// result has no email, or the account changed generation since the search.
pub fn link_refusal(
    found: &DirectoryMatch,
    current_generation: u64,
    person_exists: bool,
) -> Option<Key> {
    if !person_exists {
        Some(Key::PeopleStatePersonGone)
    } else if found.email.is_none() {
        Some(Key::PeopleStateNoLinkEmail)
    } else if current_generation != found.generation {
        Some(Key::PeopleStateAccountChanged)
    } else {
        None
    }
}

/// A photo request's result: the cached photo, if any account had one, and
/// per-account problems.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PhotoOutcome {
    pub photo: Option<PathBuf>,
    pub errors: Vec<AccountProblem>,
}

pub fn parse_photo(value: &serde_json::Value) -> PhotoOutcome {
    PhotoOutcome {
        photo: value["photos"]
            .as_array()
            .into_iter()
            .flatten()
            .find_map(|p| p["path"].as_str())
            .map(PathBuf::from),
        errors: account_errors(value),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PhotoSource {
    Google,
    Microsoft(broscribe_core::calendar::AccountRef),
}

impl PhotoSource {
    fn selection_key(&self) -> String {
        match self {
            Self::Google => IntegrationId::Google.as_str().into(),
            Self::Microsoft(account) => {
                format!("{}/{}", account.integration.as_str(), account.account_id)
            }
        }
    }

    pub fn args(&self, person: &PersonId) -> Vec<OsString> {
        let mut args = crate::views::settings::args(["people", "photo", person.as_str()]);
        if let Self::Microsoft(account) = self {
            args.push("--account".into());
            args.push(format!("{}/{}", account.integration.as_str(), account.account_id).into());
        }
        args
    }
}

#[derive(Clone, Debug)]
pub struct PhotoAccountChoice {
    pub source: PhotoSource,
    pub available: bool,
    name: Option<String>,
    /// One-based position within this provider, to distinguish equal names.
    number: usize,
}

impl PhotoAccountChoice {
    fn label_in(&self, locale: i18n::Locale) -> String {
        if self.source == PhotoSource::Google {
            return "Google".into();
        }
        let label = i18n::fmt_in(
            locale,
            Key::PeopleStateMicrosoftAccount,
            &[("number", &self.number.to_string())],
        );
        match &self.name {
            Some(name) => format!("{label} · {name}"),
            None => label,
        }
    }
}

pub fn parse_photo_accounts(
    value: &serde_json::Value,
) -> std::result::Result<Vec<PhotoAccountChoice>, CliError> {
    let statuses: Vec<broscribe_integrations::IntegrationStatus> =
        serde_json::from_value(value["integrations"].clone()).map_err(|error| {
            tracing::warn!(category = ?error.classify(), "reading the photo accounts");
            CliError::new("bad_output", "")
        })?;
    let mut choices = Vec::new();
    for status in statuses {
        if status.integration == IntegrationId::Google {
            choices.push(PhotoAccountChoice {
                source: PhotoSource::Google,
                name: None,
                number: 1,
                available: status.configured
                    && status.state.status == broscribe_integrations::AccountStatus::Active,
            });
        }
        for (index, account) in status.microsoft_accounts.into_iter().enumerate() {
            let available = account.status == broscribe_integrations::AccountStatus::Active
                && account.access_error.is_none();
            choices.push(PhotoAccountChoice {
                name: crate::views::integrations::microsoft_account_name(&account),
                number: index + 1,
                source: PhotoSource::Microsoft(account.account),
                available,
            });
        }
    }
    Ok(choices)
}

#[derive(Debug, Default)]
struct PhotoAccounts {
    choices: Vec<PhotoAccountChoice>,
    selected: Option<PhotoAccountChoice>,
    generation: u64,
    loading: bool,
    error: Option<CliError>,
}

/// Asks the signed-in accounts for `person`'s photo through `people photo`,
/// which matches the person's emails exactly and re-checks that the person
/// exists and the account generation is unchanged before caching (blocking).
fn request_photo(
    cli: &CliRunner,
    lib: &Library,
    person: &PersonId,
    source: &PhotoSource,
) -> std::result::Result<PhotoOutcome, DirectoryMessage> {
    match lib.load_person(person) {
        Ok(p) if p.emails.is_empty() => {
            return Err(DirectoryMessage::Label(Key::PeopleStatePhotoNeedsEmail));
        }
        Ok(_) => {}
        Err(Error::NotFound(_)) => {
            return Err(DirectoryMessage::Label(Key::PeopleStatePersonGone));
        }
        Err(e) => {
            return Err(DirectoryMessage::Library(
                Key::PeopleStatePhotoFailed,
                Box::new(e),
            ));
        }
    }
    let args = source.args(person);
    let value = cli
        .run_blocking(&args, ChildKind::Command)
        .map_err(|e| DirectoryMessage::Command(Key::PeopleStatePhotoFailed, e))?;
    Ok(parse_photo(&value))
}

/// `people edit` arguments for a [`link_edit`] spec (sent on stdin) that the
/// child commits only while `found`'s account is still signed in at the
/// generation the result was read under: it checks under that account's
/// lock and holds it through the commit, so a sign-out or replacement
/// meanwhile adds nothing.
pub fn link_args(person: &PersonId, found: &DirectoryMatch) -> Vec<OsString> {
    let mut args = edit_args(person);
    let identity = found.source.as_ref().map_or_else(
        || found.integration.as_str().to_owned(),
        |source| {
            format!(
                "{}/{}",
                source.account.integration.as_str(),
                source.account.account_id
            )
        },
    );
    args.push(format!("--expect-generation={identity}:{}", found.generation).into());
    args
}

/// Adds a directory result's email to `person`, then requests their photo
/// (blocking: background executor only).
fn link_directory_match(
    cli: &CliRunner,
    lib: &Library,
    data_dir: &Path,
    person: &PersonId,
    found: &DirectoryMatch,
) -> std::result::Result<(Option<String>, DirectoryMessage), DirectoryMessage> {
    let current = match lib.load_person(person) {
        Ok(p) => Some(p),
        Err(Error::NotFound(_)) => None,
        Err(e) => {
            return Err(DirectoryMessage::Library(
                Key::PeopleStateLinkFailed,
                Box::new(e),
            ));
        }
    };
    // Early refusal without a child; the child re-checks at the commit.
    // The child rechecks Microsoft authority atomically under its account lock.
    let generation = match &found.source {
        Some(source) => source.generation,
        None => broscribe_integrations::account_generation(data_dir, found.integration).map_err(
            |e| {
                let public = e.public();
                tracing::warn!(code = %public.code, "reading the account generation");
                DirectoryMessage::Command(
                    Key::PeopleStateLinkFailed,
                    CliError::answered(&public.code, public.message),
                )
            },
        )?,
    };
    if let Some(reason) = link_refusal(found, generation, current.is_some()) {
        return Err(DirectoryMessage::Label(reason));
    }
    let (Some(current), Some(email)) = (current, found.email.as_deref()) else {
        return Err(DirectoryMessage::Label(Key::PeopleStateLinkUnavailable));
    };
    let added_email = if let Some(spec) = link_edit(&current, email) {
        let edit = cli
            .run_blocking_stdin(
                &link_args(person, found),
                ChildKind::Command,
                spec_stdin(&spec),
            )
            .map_err(|e| DirectoryMessage::Command(Key::PeopleStateLinkFailed, e))?;
        (edit["changed"] == true).then(|| email.trim().to_owned())
    } else {
        None
    };
    let source = found.source.as_ref().map_or(PhotoSource::Google, |source| {
        PhotoSource::Microsoft(source.account.clone())
    });
    // The edit is already committed even if the account disappears before
    // the separate photo command. Keep its confirmation and refresh the view.
    let photo = match request_photo(cli, lib, person, &source) {
        Ok(outcome) => DirectoryMessage::photo(outcome),
        Err(error) if added_email.is_some() => error,
        Err(error) => return Err(error),
    };
    Ok((added_email, photo))
}

/// Number of directory avatars loaded eagerly with the initial People list.
const EAGER_PHOTO_LIMIT: usize = 64;

/// Maximum resident directory avatars kept in GPUI's image cache for the People
/// view (older off-screen avatars are evicted and reloaded on scroll).
const MAX_CACHED_PHOTOS: usize = 256;

/// Cached photos of the given people (display only; no network), read into
/// memory and keyed by their bytes ([`Image::id`]). GPUI caches images by
/// source, and a refreshed photo replaces the same file, so a path source
/// would keep showing the old picture. One batched lookup per load: the
/// integrations resolve their authorized photo directories once and drop any
/// photo whose account lost its authority while the bytes were being read.
fn cached_photos<'a>(
    data_dir: &Path,
    people: impl IntoIterator<Item = &'a PersonId>,
) -> HashMap<PersonId, Arc<Image>> {
    broscribe_integrations::cached_photos(
        data_dir,
        people.into_iter().map(|id| (id, id.as_str())),
        photo_image,
    )
    .into_iter()
    .map(|(id, image)| (id.clone(), image))
    .collect()
}

/// The photo at `path` (a file removed meanwhile, or of an unknown format, has none).
fn photo_image(path: &Path) -> Option<Arc<Image>> {
    let bytes = std::fs::read(path).ok()?;
    let format = image_format(&bytes)?;
    Some(Arc::new(Image::from_bytes(format, bytes)))
}

/// The format by magic bytes: directories serve JPEG or PNG, rarely the others.
fn image_format(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(ImageFormat::Png)
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(ImageFormat::Jpeg)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(ImageFormat::Gif)
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some(ImageFormat::Webp)
    } else if bytes.starts_with(b"BM") {
        Some(ImageFormat::Bmp)
    } else {
        None
    }
}

/// Images shown before that `now` no longer shows (replaced or removed, e.g.
/// by sign-out): their decoded frames leave GPUI's image cache.
pub fn dropped_photos(
    before: &HashMap<PersonId, Arc<Image>>,
    now: &HashMap<PersonId, Arc<Image>>,
) -> Vec<Arc<Image>> {
    let kept: HashSet<u64> = now.values().map(|image| image.id()).collect();
    before
        .values()
        .filter(|image| !kept.contains(&image.id()))
        .cloned()
        .collect()
}

/// Whether another resident photo entry still references the same GPUI image
/// asset (`Image::id()`, keyed by bytes), so evicting or replacing one person's
/// entry never drops the decoded texture shared by another person.
fn photo_asset_still_referenced(photos: &HashMap<PersonId, Arc<Image>>, removed: &Image) -> bool {
    let removed_id = removed.id();
    photos.values().any(|image| image.id() == removed_id)
}

// ---- people: view ----

struct OpenPeople(AnyWindowHandle, WeakEntity<PeopleView>);
impl gpui::Global for OpenPeople {}

pub(crate) fn track_open_editor(people: &Entity<PeopleView>, window: &Window, cx: &mut App) {
    cx.set_global(OpenPeople(window.window_handle(), people.downgrade()));
}

pub(crate) fn has_unsaved_edits(cx: &App) -> bool {
    cx.try_global::<OpenPeople>()
        .and_then(|open| open.1.upgrade())
        .is_some_and(|view| view.read(cx).has_unsaved_edits(cx))
}

pub(crate) fn prepare_to_close(window: &mut Window, cx: &mut App) -> bool {
    let Some(OpenPeople(open_window, view)) = cx.try_global::<OpenPeople>() else {
        return true;
    };
    if *open_window != window.window_handle() {
        return true;
    }
    let Some(view) = view.upgrade() else {
        return true;
    };
    if !view.read(cx).has_unsaved_edits(cx) {
        return true;
    }
    let handle = window.window_handle();
    view.update(cx, |people, cx| {
        people.prompt_exit(AfterDiscard::Close(handle), window, cx);
    });
    false
}

pub fn prepare_to_quit(on_resolved: fn(&mut App), cx: &mut App) -> bool {
    if !has_unsaved_edits(cx) {
        return true;
    }
    let OpenPeople(window, view) = cx.global::<OpenPeople>();
    let (window, view) = (*window, view.clone());
    // The shortcut can run inside an update of the main window itself.
    cx.defer(move |cx| {
        let _ = window.update(cx, |_, window, cx| {
            let _ = view.update(cx, |people, cx| {
                people.prompt_exit(AfterDiscard::Quit(on_resolved), window, cx);
            });
        });
    });
    false
}

#[derive(Clone, Copy)]
enum ListAction {
    Edit,
    Merge,
    Forget(ForgetKind),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListReturn {
    Back,
    Search,
    History,
}

enum AfterDiscard {
    Select(PersonId, bool),
    List(ListReturn),
    Quit(fn(&mut App)),
    Close(AnyWindowHandle),
}

struct PendingSelection {
    action: AfterDiscard,
    return_focus: FocusHandle,
}

/// The short Undo offered after a saved person edit (design §4 People: not
/// for forget-voice or forget-person, which have none).
struct PersonUndo {
    person: PersonId,
    undo_id: String,
    running: bool,
    /// Withdraws the offer after [`UNDO_WINDOW`].
    expiry: Task<()>,
}

/// Undo of a removed voice sample, a reopened kept identification or the
/// user's own voice named from a meeting.
pub(super) enum IdentityUndo {
    Ready {
        person: PersonId,
        label: Key,
        undone_message: Key,
        fail_prefix: Key,
        edit: Box<ops::ReviewEdit>,
    },
    Replaying(u64),
}

struct PeopleIdentityWrite {
    undo: Option<(ops::ReviewEdit, Key, Key, Key)>,
    message: PeopleMessage,
    learning: Option<broscribe_core::learning::LearningRequest>,
}

/// Keep the result of the action, so switching languages never has to replay it.
enum PeopleMessage {
    Label(Key),
    Added(String),
    Saved(PersonLabel),
    UndoFailed(CliError),
    Identified(broscribe_core::SpeakerId, Option<String>),
    Reopened(u64),
    Failed(Key, Error),
    ForgetFailed(PersonLabel, Error),
    Forgotten(Box<ForgetSummary>),
}

impl From<Key> for PeopleMessage {
    fn from(key: Key) -> Self {
        Self::Label(key)
    }
}

impl PeopleMessage {
    fn text(&self, cx: &App) -> String {
        let locale = i18n::locale(cx);
        match self {
            Self::Label(key) => i18n::t(*key, cx).into(),
            Self::Added(name) => i18n::fmt(Key::PeopleEditAdded, &[("name", name)], cx),
            Self::Saved(name) => {
                i18n::fmt(Key::PeopleEditSaved, &[("name", name.text_in(locale))], cx)
            }
            Self::UndoFailed(error) => undo_refusal(error, cx),
            Self::Identified(speaker, title) => i18n::fmt(
                Key::PeopleSectionIdentified,
                &[
                    ("voice", &sections::voice_label(*speaker, cx)),
                    (
                        "title",
                        title
                            .as_deref()
                            .unwrap_or(i18n::t(Key::CommonUntitledMeeting, cx)),
                    ),
                ],
                cx,
            ),
            Self::Reopened(n) => i18n::plural(i18n::PluralKey::PeopleStateReopened, *n, cx),
            Self::Failed(key, error) => people_failure(*key, error, cx),
            Self::ForgetFailed(name, error) => failure_text(
                &i18n::fmt(
                    Key::PeopleStateForgetFailed,
                    &[("name", name.text_in(locale))],
                    cx,
                ),
                &core_user_text_in(locale, error),
                "",
            ),
            Self::Forgotten(summary) => summary.text_in(locale),
        }
    }

    fn copy_details(&self) -> Option<&str> {
        match self {
            Self::Forgotten(summary) => summary
                .retained
                .as_ref()
                .map(|items| items.details.as_str()),
            _ => None,
        }
    }
}

pub(super) enum ContactImport {
    Imported {
        contacts: u64,
        created: u64,
        updated: u64,
    },
    InvalidName,
    Failed(CliError),
}

impl ContactImport {
    pub(super) fn text(&self, cx: &App) -> String {
        let locale = i18n::locale(cx);
        match self {
            Self::Imported {
                contacts,
                created,
                updated,
            } => i18n::fmt_plural_in(
                locale,
                i18n::PluralKey::PeopleStateImported,
                *contacts,
                &[
                    ("created", &crate::ui::format::count_in(locale, *created)),
                    ("updated", &crate::ui::format::count_in(locale, *updated)),
                ],
            ),
            Self::InvalidName => i18n::t(Key::ExportInvalidName, cx).into(),
            Self::Failed(error) => failure_text(
                i18n::t(Key::PeopleStateImportFailed, cx),
                &error.user_text_in(locale),
                "",
            ),
        }
    }
}

/// A new visit from the list changes the window history without changing routes.
pub(crate) struct OpenedFromList;
impl gpui::EventEmitter<OpenedFromList> for PeopleView {}

pub struct PeopleView {
    importing_contacts: bool,
    contacts_tip: Option<bool>,
    pub(super) import_contacts_result: Option<ContactImport>,
    state: Entity<AppState>,
    embedded: bool,
    setup_deps: Option<crate::views::setup::SetupDeps>,
    focus_handle: FocusHandle,
    detail_focus: FocusHandle,
    meeting_focus: Vec<FocusHandle>,
    pending_profile_merge: Option<ops::MergePeople>,
    single_detail: bool,
    single_forward: bool,
    restore_list_focus: bool,
    list_scroll: gpui::ListState,
    detail_scroll: gpui::ScrollHandle,
    row_popup: Option<kit::RowPopup>,
    search: Entity<InputState>,
    people_index: PeopleIndex,
    incomplete: bool,
    visible_rows: Vec<usize>,
    type_select: Option<(Instant, String)>,
    discard_focus: FocusHandle,
    edit_focus: FocusHandle,
    pending_selection: Option<PendingSelection>,
    forget_voice_focus: FocusHandle,
    forget_person_focus: FocusHandle,
    people: Vec<PersonRow>,
    list_loading: bool,
    list_error: Option<Error>,
    list_generation: u64,
    seen_revisions: (u64, u64, u64),
    /// The library changed since the last load while the view was hidden:
    /// it reloads once when People is shown again.
    stale: bool,
    selected: Option<PersonId>,
    detail: Option<PersonDetail>,
    detail_loading: bool,
    list_action_on_load: Option<ListAction>,
    detail_error: Option<Error>,
    detail_generation: u64,
    detail_voice_check: Option<Task<()>>,
    /// The last check of everyone's saved voices, and the one running.
    saved_voices: Option<Result<ops::SavedVoices>>,
    voice_check: Option<Task<()>>,
    /// The voice model of that check.
    voices_model: String,
    detail_reader: Option<Arc<std::sync::atomic::AtomicBool>>,
    editor: Option<Editor>,
    add_focus: FocusHandle,
    editor_generation: u64,
    confirm: Option<ForgetKind>,
    /// People whose forget is running.
    forgetting: HashSet<PersonId>,
    /// Result of the last edit or forget.
    message: Option<PeopleMessage>,
    message_kind: StatusKind,
    record_after_forget: bool,
    forget_recheck: Option<broscribe_core::learning::LearningRequest>,
    own_voice: Option<own_voice::VoiceFromMeeting>,
    own_voice_focus: FocusHandle,
    own_voice_serial: u64,
    show_kept_checks: bool,
    identity_action_busy: bool,
    identity_undo: Option<IdentityUndo>,
    identity_undo_serial: u64,
    samples_expanded: bool,
    actions_expanded: bool,
    action_write: Option<Task<()>>,
    /// The last status change on this profile, and its Undo.
    action_outcome: Option<(StatusKind, Key, Option<ActionEdit>)>,
    action_undo_focus: FocusHandle,
    more: kit::KitPopover,
    more_focus: FocusHandle,
    more_action_focus: FocusHandle,
    merge_picker: Option<(Entity<person_picker::PersonPicker>, Subscription)>,
    /// Undo of the last saved edit, while offered.
    undo: Option<PersonUndo>,
    playback: SamplePlayback,
    /// Cached directory photos by person (display only, bounded by
    /// `MAX_CACHED_PHOTOS` with lazy viewport loading past `EAGER_PHOTO_LIMIT`).
    photos: HashMap<PersonId, Arc<Image>>,
    photos_order: std::collections::VecDeque<PersonId>,
    photos_checked: HashSet<PersonId>,
    photos_pending: Vec<PersonId>,
    photos_loading: bool,
    photos_generation: u64,
    directory_input: Entity<InputState>,
    directory_focus: FocusHandle,
    directory: DirectoryPane,
    photo_accounts: PhotoAccounts,
    _subscriptions: Vec<Subscription>,
}

/// The selected person's directory search, link and photo requests. Every
/// result is fenced by `generation` and the person it was started for.
#[derive(Debug, Default)]
struct DirectoryPane {
    open: bool,
    generation: u64,
    searching: bool,
    /// The result being linked.
    linking: Option<usize>,
    photo_busy: bool,
    search: Option<DirectorySearch>,
    message: Option<DirectoryMessage>,
}

impl DirectoryPane {
    /// Forgets results and invalidates requests in flight (another person).
    fn reset(&mut self) {
        self.generation += 1;
        self.searching = false;
        self.linking = None;
        self.photo_busy = false;
        self.search = None;
        self.message = None;
    }

    fn busy(&self) -> bool {
        self.linking.is_some() || self.photo_busy
    }

    /// Starts a search, returning its generation. Refused while a link or
    /// photo request runs: starting over would orphan its result and busy state.
    fn start_search(&mut self) -> Option<u64> {
        if self.busy() {
            self.message = Some(DirectoryMessage::Label(Key::PeopleStateDirectoryBusy));
            return None;
        }
        self.reset();
        self.searching = true;
        Some(self.generation)
    }

    /// Starts linking result `ix` (one link or photo request at a time).
    fn start_link(&mut self, ix: usize) -> Option<u64> {
        if self.busy() {
            return None;
        }
        self.linking = Some(ix);
        self.message = None;
        Some(self.generation)
    }

    /// Starts a photo request (one link or photo request at a time).
    fn start_photo(&mut self) -> Option<u64> {
        if self.busy() {
            return None;
        }
        self.photo_busy = true;
        self.message = None;
        Some(self.generation)
    }
}

/// A language switch redraws the last reply without searching or fetching again.
#[derive(Debug)]
enum DirectoryMessage {
    Label(Key),
    Command(Key, CliError),
    Library(Key, Box<Error>),
    Photo {
        heading: Key,
        errors: Vec<AccountProblem>,
    },
    EmailAdded {
        email: String,
        photo: Box<DirectoryMessage>,
    },
}

impl DirectoryMessage {
    fn photo(outcome: PhotoOutcome) -> Self {
        let heading = if outcome.photo.is_some() {
            Key::PeopleStatePhotoUpdated
        } else if outcome.errors.is_empty() {
            Key::PeopleStateNoPhoto
        } else {
            Key::PeopleStatePhotoFailed
        };
        Self::Photo {
            heading,
            errors: outcome.errors,
        }
    }

    fn text_in(&self, locale: i18n::Locale) -> String {
        match self {
            Self::Label(key) => i18n::t_in(locale, *key).to_owned(),
            Self::Command(key, error) => {
                failure_text(i18n::t_in(locale, *key), &error.user_text_in(locale), "")
            }
            Self::Library(key, error) => failure_text(
                i18n::t_in(locale, *key),
                &core_user_text_in(locale, error),
                "",
            ),
            Self::Photo { heading, errors } => {
                let mut photo = i18n::t_in(locale, *heading).to_owned();
                for error in errors {
                    photo.push(' ');
                    photo.push_str(&error.text_in(locale));
                }
                photo
            }
            Self::EmailAdded { email, photo } => i18n::fmt_in(
                locale,
                Key::PeopleStateEmailAdded,
                &[("email", email), ("photo", &photo.text_in(locale))],
            ),
        }
    }
}

fn playback_of(view: &mut PeopleView) -> &mut SamplePlayback {
    &mut view.playback
}

impl PeopleView {
    pub(crate) fn embedded(mut self, deps: crate::views::setup::SetupDeps) -> Self {
        self.embedded = true;
        self.setup_deps = Some(deps);
        self
    }

    pub(crate) fn list_is_visible(&self) -> bool {
        (!self.people.is_empty() || self.list_error.is_some()) && !self.detail_is_visible()
    }

    pub(crate) fn detail_is_visible(&self) -> bool {
        self.adding_person() || self.selected.is_some() && self.single_detail
    }

    pub(crate) fn selected_person(&self) -> Option<&PersonId> {
        self.selected.as_ref()
    }

    /// The Edit menu's name for the Undo on offer.
    pub(crate) fn undo_for_focus(&self, window: &Window, cx: &App) -> Option<i18n::MenuKey> {
        self.can_undo_for_focus(window, cx)
            .then_some(if self.action_undo().is_some() {
                i18n::MenuKey::MenuEditUndoActionStatus
            } else {
                i18n::MenuKey::MenuEditUndoEditPerson
            })
    }

    fn can_undo_for_focus(&self, window: &Window, cx: &App) -> bool {
        if self.editor.is_some() || self.identity_busy() {
            return false;
        }
        let has_identity_undo = matches!(
            &self.identity_undo,
            Some(IdentityUndo::Ready { person, .. }) if self.selected.as_ref() == Some(person)
        );
        (self.undo.as_ref().is_some_and(|undo| !undo.running)
            || has_identity_undo
            || self.action_undo().is_some())
            && self.detail_focus.contains_focused(window, cx)
    }

    pub(crate) fn detail_focus(&self) -> &FocusHandle {
        &self.detail_focus
    }

    pub(crate) fn can_switch_single_pane(&self) -> bool {
        self.adding_person()
            || self.selected.is_some() && (self.single_detail || self.single_forward)
    }

    /// Shell history stores new drafts without a person ID. Keep those drafts
    /// open, but restore a list entry over a profile visited through a link.
    pub(crate) fn restore_history_list(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.adding_person() || !self.detail_is_visible() {
            return false;
        }
        self.return_to_list(ListReturn::History, window, cx);
        true
    }

    pub(crate) fn show_single_detail(
        &mut self,
        detail: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !detail && self.detail_is_visible() {
            self.return_to_list(ListReturn::Back, window, cx);
            return true;
        }
        if self.selected.is_none() || self.single_detail == detail {
            return false;
        }
        self.single_detail = detail;
        self.single_forward = !detail;
        let focus = if detail {
            &self.detail_focus
        } else {
            &self.focus_handle
        }
        .clone();
        window.on_next_frame(move |window, cx| focus.focus(window, cx));
        cx.notify();
        true
    }

    pub fn new(state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let seen_revisions = revisions(&state, cx);
        let directory_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(i18n::t(Key::PeopleStateDirectoryQuery, cx))
        });
        let search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(i18n::t(Key::PeopleListQuery, cx))
                .clean_on_escape()
        });
        let focus_handle = cx.focus_handle();
        let subscriptions = vec![
            cx.observe_global_in::<i18n::ActiveLocale>(window, |this: &mut Self, window, cx| {
                this.type_select = None;
                this.index_contacts(cx);
                // Its actions are written in the reader's language.
                this.load_detail(cx);
                for (field, key) in [
                    (&this.directory_input, Key::PeopleStateDirectoryQuery),
                    (&this.search, Key::PeopleListQuery),
                ] {
                    field.update(cx, |field, cx| {
                        field.set_placeholder(i18n::t(key, cx), window, cx)
                    });
                }
                if let Some(editor) = &this.editor {
                    for (field, key) in [
                        (&editor.name, Key::PeopleEditFullName),
                        (&editor.emails, Key::PeopleEditEmailExample),
                        (&editor.aliases, Key::PeopleEditAliasExamples),
                    ] {
                        field.update(cx, |field, cx| {
                            field.set_placeholder(i18n::t(key, cx), window, cx)
                        });
                    }
                }
                cx.notify();
            }),
            crate::ui::kit::on_keyboard_focus(
                &focus_handle,
                window,
                cx,
                |this: &mut Self, _, cx| {
                    if let Some(selected) = &this.selected
                        && let Some(index) = this
                            .visible_rows
                            .iter()
                            .position(|&i| this.people[i].summary.id == *selected)
                    {
                        this.reveal_person_row(index);
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &search,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.search_changed(window, cx);
                    }
                },
            ),
            // Retained while another route shows: a change only marks the
            // list stale; it reloads (once) on People.
            {
                let mut on_people = matches!(state.read(cx).route(), Route::People { .. });
                cx.observe_in(&state, window, move |this: &mut Self, state, window, cx| {
                    let now = revisions(&state, cx);
                    if now != this.seen_revisions {
                        this.seen_revisions = now;
                        this.stale = true;
                    }
                    let in_people = matches!(state.read(cx).route(), Route::People { .. });
                    let leaving = on_people && !in_people;
                    on_people = in_people;
                    if in_people {
                        if this.stale {
                            this.reload(cx);
                        }
                        if this.forget_recheck.is_some() {
                            cx.notify();
                        }
                    } else if this.embedded {
                        // The window owns any remaining history once we leave People.
                        this.single_forward = false;
                        if this.unnamed_draft(cx) {
                            this.editor = None;
                            this.pending_selection = None;
                            this.single_detail = false;
                        }
                        this.row_popup = None;
                        if this.more.is_open(cx) {
                            this.more.dismiss(window, cx);
                        }
                        this.merge_picker = None;
                        if this.own_voice.is_some() && this.cancel_own_voice(cx) {
                            window.close_dialog(cx);
                        }
                        if leaving && matches!(this.identity_undo, Some(IdentityUndo::Ready { .. }))
                        {
                            this.identity_undo = None;
                        }
                        this.action_outcome = None;
                        if this.undo.take().is_some()
                            && matches!(this.message, Some(PeopleMessage::Saved(_)))
                        {
                            this.message = None;
                        }
                        if this.playback.active().is_some() {
                            this.playback.stop(&state, cx);
                        }
                    }
                })
            },
            cx.subscribe_in(
                &directory_input,
                window,
                |this, _, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.search_directory(cx);
                    }
                },
            ),
        ];
        let more_focus = cx.focus_handle();
        let more = kit::KitPopover::new(more_focus.clone(), cx);
        let mut view = Self {
            importing_contacts: false,
            contacts_tip: None,
            import_contacts_result: None,
            state,
            embedded: false,
            setup_deps: None,
            focus_handle,
            detail_focus: cx.focus_handle(),
            meeting_focus: (0..PERSON_MEETINGS_SHOWN)
                .map(|_| cx.focus_handle().tab_index(0).tab_stop(true))
                .collect(),
            pending_profile_merge: None,
            single_detail: false,
            single_forward: false,
            restore_list_focus: false,
            list_scroll: crate::ui::kit::list_state(
                gpui::ListAlignment::Top,
                crate::ui::kit::LIST_OVERDRAW,
            ),
            detail_scroll: gpui::ScrollHandle::new(),
            row_popup: None,
            search,
            people_index: PeopleIndex::default(),
            incomplete: false,
            visible_rows: Vec::new(),
            type_select: None,
            discard_focus: cx.focus_handle(),
            edit_focus: cx.focus_handle(),
            pending_selection: None,
            forget_voice_focus: cx.focus_handle(),
            forget_person_focus: cx.focus_handle(),
            people: Vec::new(),
            list_loading: false,
            list_error: None,
            list_generation: 0,
            seen_revisions,
            stale: false,
            selected: None,
            detail: None,
            detail_loading: false,
            list_action_on_load: None,
            detail_error: None,
            detail_generation: 0,
            detail_voice_check: None,
            saved_voices: None,
            voice_check: None,
            voices_model: String::new(),
            detail_reader: None,
            editor: None,
            add_focus: cx.focus_handle(),
            editor_generation: 0,
            confirm: None,
            forgetting: HashSet::new(),
            message: None,
            message_kind: StatusKind::Info,
            record_after_forget: false,
            forget_recheck: None,
            own_voice: None,
            own_voice_focus: cx.focus_handle(),
            own_voice_serial: 0,
            show_kept_checks: false,
            identity_action_busy: false,
            identity_undo: None,
            identity_undo_serial: 0,
            samples_expanded: false,
            actions_expanded: false,
            action_write: None,
            action_outcome: None,
            action_undo_focus: cx.focus_handle(),
            more,
            more_focus,
            more_action_focus: cx.focus_handle(),
            merge_picker: None,
            undo: None,
            playback: SamplePlayback::default(),
            photos: HashMap::new(),
            photos_order: std::collections::VecDeque::new(),
            photos_checked: HashSet::new(),
            photos_pending: Vec::new(),
            photos_loading: false,
            photos_generation: 0,
            directory_input,
            directory_focus: cx.focus_handle(),
            directory: DirectoryPane::default(),
            photo_accounts: PhotoAccounts::default(),
            _subscriptions: subscriptions,
        };
        view.reload(cx);
        view
    }

    #[cfg(test)]
    pub(crate) fn people(&self) -> &[PersonRow] {
        &self.people
    }

    #[cfg(test)]
    pub(crate) fn detail(&self) -> Option<&PersonDetail> {
        self.detail.as_ref()
    }

    /// Reloads the list and the selected person (background executor).
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.stale = false;
        self.list_error = None;
        self.list_generation += 1;
        let generation = self.list_generation;
        self.list_loading = true;
        self.photos_generation += 1;
        self.photos_loading = false;
        self.photos_pending.clear();
        let lib = self.state.read(cx).library().clone();
        let data_dir = self.state.read(cx).paths().data_dir.clone();
        let selected = self.selected.clone();
        // Keep resident avatars across reloads (capped at `MAX_CACHED_PHOTOS`)
        // so edits past row 64 don't flash visible rows back to initials even
        // when the cache is saturated; `cached_photos` still re-checks account
        // authority. Preserves oldest-to-newest eviction order.
        let resident_oldest_first: Vec<PersonId> = self.photos_order.iter().cloned().collect();
        let task = cx.background_executor().spawn(async move {
            people_rows(&lib).map(|(people, incomplete)| {
                let known: HashSet<&PersonId> = people.iter().map(|row| &row.summary.id).collect();
                let mut seen = HashSet::new();
                let mut initial_ids: Vec<PersonId> = Vec::new();
                let push_id =
                    |ids: &mut Vec<PersonId>, seen: &mut HashSet<PersonId>, id: &PersonId| {
                        if ids.len() < MAX_CACHED_PHOTOS
                            && known.contains(id)
                            && seen.insert(id.clone())
                        {
                            ids.push(id.clone());
                        }
                    };
                // Selection priority under the cache cap: selected person first,
                // then already-resident avatars (newest first so recent rows
                // win at capacity), then the first EAGER_PHOTO_LIMIT rows.
                if let Some(sel) = selected.as_ref() {
                    push_id(&mut initial_ids, &mut seen, sel);
                }
                for id in resident_oldest_first.iter().rev() {
                    push_id(&mut initial_ids, &mut seen, id);
                }
                let eager_start = initial_ids.len();
                for row in people.iter().take(EAGER_PHOTO_LIMIT) {
                    push_id(&mut initial_ids, &mut seen, &row.summary.id);
                }
                let photos = cached_photos(&data_dir, initial_ids.iter());
                // Eviction order oldest-first: newly loaded eager rows, then
                // surviving residents oldest-to-newest, with `selected` last.
                let photos_order: std::collections::VecDeque<PersonId> = initial_ids[eager_start..]
                    .iter()
                    .chain(initial_ids[..eager_start].iter().rev())
                    .filter(|id| photos.contains_key(*id))
                    .cloned()
                    .collect();
                let pending = ops::pending_person_merge(&lib).unwrap_or_else(|error| {
                    tracing::warn!(code = error.code(), "reading pending People merge");
                    None
                });
                (
                    people,
                    initial_ids,
                    photos,
                    photos_order,
                    pending,
                    incomplete,
                )
            })
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |view, cx| {
                if view.list_generation != generation {
                    return;
                }
                view.list_loading = false;
                match result {
                    Ok((people, initial_ids, photos, photos_order, pending, incomplete)) => {
                        view.incomplete = incomplete;
                        view.pending_profile_merge = pending;
                        for image in dropped_photos(&view.photos, &photos) {
                            ImageSource::Image(image).remove_asset(cx);
                        }
                        view.people = people;
                        view.match_saved_voices(cx);
                        view.index_contacts(cx);
                        // Invalidate any lazy photo batch spawned while the
                        // previous list was still visible during reload.
                        view.photos_generation += 1;
                        view.photos_order = photos_order;
                        view.photos = photos;
                        view.photos_checked = initial_ids.into_iter().collect();
                        view.photos_pending.clear();
                        view.photos_loading = false;
                        view.list_error = None;
                        if let Some(sel) = view.selected.clone() {
                            view.ensure_photo_loaded(&sel, cx);
                        }
                    }
                    Err(e) => {
                        tracing::warn!(code = e.code(), "reading people");
                        view.list_error = Some(e)
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        // An open editor keeps its own baseline, so the detail reloads too:
        // that is how changes made elsewhere meanwhile are noticed.
        if self.selected.is_some()
            && (self.single_detail
                || self.single_forward
                || self.list_action_on_load.is_some()
                || self.confirm.is_some())
            && !self.adding_person()
            && !self.forgetting_selected()
        {
            self.load_detail(cx);
        } else {
            // A row command can load a hidden profile. Never reuse that
            // snapshot (or a pending read) across a library change.
            self.invalidate_detail();
        }
        cx.notify();
    }

    /// Lazily loads a cached directory photo for a visible or selected person
    /// beyond [`EAGER_PHOTO_LIMIT`], coalescing all rows rendered in one frame
    /// into a single background batch and bounding resident GPUI textures to
    /// [`MAX_CACHED_PHOTOS`].
    pub(super) fn ensure_photo_loaded(&mut self, id: &PersonId, cx: &mut Context<Self>) {
        if self.photos_checked.contains(id) {
            return;
        }
        self.photos_checked.insert(id.clone());
        self.photos_pending.push(id.clone());
        if !self.photos_loading {
            self.photos_loading = true;
            let view = cx.weak_entity();
            cx.defer(move |cx| {
                let _ = view.update(cx, |this, cx| this.start_photo_batch(cx));
            });
        }
    }

    fn start_photo_batch(&mut self, cx: &mut Context<Self>) {
        if self.photos_pending.is_empty() {
            self.photos_loading = false;
            return;
        }
        let generation = self.photos_generation;
        let batch = std::mem::take(&mut self.photos_pending);
        let data_dir = self.state.read(cx).paths().data_dir.clone();
        let task = cx
            .background_executor()
            .spawn(async move { cached_photos(&data_dir, batch.iter()) });
        cx.spawn(async move |this, cx| {
            let loaded = task.await;
            this.update(cx, |view, cx| {
                if view.photos_generation != generation {
                    return;
                }
                let mut changed = false;
                for (id, image) in loaded {
                    if view.people_index.position(&id).is_none()
                        && view.selected.as_ref() != Some(&id)
                    {
                        continue;
                    }
                    changed = true;
                    let prev = view.photos.insert(id.clone(), image);
                    if let Some(prev) = prev {
                        if !photo_asset_still_referenced(&view.photos, &prev) {
                            ImageSource::Image(prev).remove_asset(cx);
                        }
                    } else {
                        view.photos_order.push_back(id);
                    }
                }
                let mut spins = view.photos_order.len();
                while view.photos.len() > MAX_CACHED_PHOTOS && spins > 0 {
                    spins -= 1;
                    let Some(oldest) = view.photos_order.pop_front() else {
                        break;
                    };
                    if view.selected.as_ref() == Some(&oldest) {
                        view.photos_order.push_back(oldest);
                        continue;
                    }
                    if let Some(evicted) = view.photos.remove(&oldest) {
                        if !photo_asset_still_referenced(&view.photos, &evicted) {
                            ImageSource::Image(evicted).remove_asset(cx);
                        }
                        view.photos_checked.remove(&oldest);
                    }
                }
                if !view.photos_pending.is_empty() {
                    view.start_photo_batch(cx);
                } else {
                    view.photos_loading = false;
                }
                if changed {
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Shows `id` in the detail pane.
    pub fn select(&mut self, id: PersonId, cx: &mut Context<Self>) {
        self.single_detail = true;
        self.single_forward = false;
        self.highlight(id, cx);
        self.ensure_detail(cx);
    }

    fn ensure_detail(&mut self, cx: &mut Context<Self>) {
        if self.detail.is_none() && !self.detail_loading {
            self.load_detail(cx);
        }
    }

    // Moving the list selection should not scan a person's recordings,
    // voice samples and action index until their profile is requested.
    fn highlight(&mut self, id: PersonId, cx: &mut Context<Self>) {
        self.ensure_photo_loaded(&id, cx);
        if self.selected.as_ref() == Some(&id) {
            return;
        }
        self.clear_selection(cx);
        self.selected = Some(id);
    }

    fn invalidate_detail(&mut self) {
        self.detail = None;
        self.detail_error = None;
        self.detail_loading = false;
        self.detail_generation += 1;
        self.detail_voice_check = None;
        if let Some(cancel) = &self.detail_reader {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn clear_selection(&mut self, cx: &mut Context<Self>) {
        self.detail_scroll.set_offset(Default::default());
        self.playback.stop(&self.state, cx);
        self.single_forward = false;
        self.selected = None;
        self.invalidate_detail();
        self.list_action_on_load = None;
        self.editor = None;
        self.confirm = None;
        self.message = None;
        self.record_after_forget = false;
        self.drop_undo_offers();
        self.show_kept_checks = false;
        self.samples_expanded = false;
        self.actions_expanded = false;
        self.pending_selection = None;
        self.directory.open = false;
        self.directory.reset();
        cx.notify();
    }

    pub(crate) fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.detail_is_visible() {
            self.return_to_list(ListReturn::Search, window, cx);
        } else if self.list_is_visible() {
            self.search.update(cx, |field, cx| field.focus(window, cx));
        }
    }

    fn unnamed_draft(&self, cx: &App) -> bool {
        self.editor.as_ref().is_some_and(|editor| {
            editor.baseline.is_none()
                && !editor.saving
                && editor.name.read(cx).value().trim().is_empty()
        })
    }

    fn return_to_list(&mut self, target: ListReturn, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_selection.is_some() {
            return;
        }
        if let Some(editor) = &self.editor {
            if editor.saving {
                return;
            }
            if self.has_unsaved_edits(cx) {
                self.pending_selection = Some(PendingSelection {
                    action: AfterDiscard::List(target),
                    return_focus: editor.last_field.clone(),
                });
                self.discard_focus.focus(window, cx);
                cx.notify();
                return;
            }
        }
        self.show_list(target, window, cx);
    }

    fn show_list(&mut self, target: ListReturn, window: &mut Window, cx: &mut Context<Self>) {
        // A merged profile only survives while its editor is open for copying.
        if self.editor.as_ref().is_some_and(|editor| editor.merged) {
            self.clear_selection(cx);
        }
        self.playback.stop(&self.state, cx);
        if self.single_detail {
            self.single_forward =
                target != ListReturn::History && self.selected.is_some() && !self.adding_person();
            self.single_detail = false;
        }
        self.editor = None;
        self.action_outcome = None;
        self.list_action_on_load = None;
        self.directory.open = false;
        if self.more.is_open(cx) {
            self.more.dismiss(window, cx);
            self.merge_picker = None;
        }
        if self.embedded
            && matches!(
                self.state.read(cx).route(),
                Route::People { person: Some(_) }
            )
        {
            self.state
                .update(cx, |state, cx| state.navigate(Route::people(), cx));
        }
        let focus = if target == ListReturn::Search && self.list_is_visible() {
            self.search.focus_handle(cx)
        } else {
            self.focus_handle.clone()
        };
        window.on_next_frame(move |window, cx| focus.focus(window, cx));
        cx.notify();
    }

    fn index_contacts(&mut self, cx: &App) {
        let contacts = self.people.iter().map(|row| {
            let mut summary = row.summary.clone();
            // The picker keeps its canonical keys. People also matches the
            // displayed fallback when filtering or typing a name in the list.
            if summary.is_self && summary.name.trim().is_empty() {
                summary.name = i18n::t(Key::PeopleListMe, cx).to_owned();
            }
            summary
        });
        self.people_index = person_picker::index_contacts(contacts.collect());
        self.filter_rows(cx);
    }

    fn filter_rows(&mut self, cx: &App) {
        let scroll = self.list_scroll.logical_scroll_top();
        self.visible_rows =
            person_picker::matching_people(&self.people_index, &self.search.read(cx).value());
        if let Some(Ok(found)) = &self.saved_voices {
            let open = found.samples.iter().filter(|s| sections::is_open(s));
            let open: HashSet<_> = open.map(|s| &s.person_id).collect();
            self.visible_rows.sort_by_key(|&ix| {
                let person = &self.people[ix].summary;
                (!person.is_self, !open.contains(&person.id))
            });
        }
        self.list_scroll.reset(self.visible_rows.len());
        if !self.visible_rows.is_empty() {
            self.list_scroll.scroll_to(gpui::ListOffset {
                item_ix: scroll.item_ix.min(self.visible_rows.len() - 1),
                ..scroll
            });
        }
    }

    /// Fits the check of everyone to a list just read, and its answer to the
    /// list shown. The answer for one person is newer than the list and stays.
    fn match_saved_voices(&mut self, cx: &App) {
        let Some(Ok(found)) = self.saved_voices.as_mut().filter(|_| !self.list_loading) else {
            return;
        };
        let current = self.voices_model == self.state.read(cx).config().profile.speaker_embedding;
        let samples = self.people.iter();
        let samples: HashMap<_, _> = samples
            .map(|row| (&row.summary.id, row.voice_samples))
            .collect();
        if current
            && found.contributors.iter().all(|id| samples.contains_key(id))
            && found
                .samples
                .iter()
                .all(|s| samples.contains_key(&s.person_id))
        {
            found.samples.retain(|s| samples[&s.person_id] > 0);
        } else {
            // The samples of someone merged went elsewhere: no total is better
            // than a wrong one.
            self.saved_voices = None;
        }
    }

    fn reveal_person_row(&self, index: usize) {
        let viewport = self.list_scroll.viewport_bounds();
        if let Some(row) = self.list_scroll.bounds_for_item(index)
            && row.top() < viewport.bottom()
        {
            // An already measured row can be revealed without jumping.
            if row.top() < viewport.top() || row.bottom() > viewport.bottom() {
                self.list_scroll.scroll_to_reveal_item(index);
            }
        } else {
            // An unmeasured row (for example after End) needs a logical
            // anchor, since it has no pixel position until GPUI lays it out.
            self.list_scroll.scroll_to(gpui::ListOffset {
                item_ix: index,
                ..Default::default()
            });
        }
    }

    fn search_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter_rows(cx);
        self.list_scroll.scroll_to(gpui::ListOffset::default());
        let hides_selected = self.selected.as_ref().is_some_and(|id| {
            !self
                .visible_rows
                .iter()
                .any(|&index| &self.people[index].summary.id == id)
        });
        if hides_selected && let Some(&index) = self.visible_rows.first() {
            self.request_selection(self.people[index].summary.id.clone(), false, window, cx);
        }
        cx.notify();
    }

    pub(crate) fn request_selection(
        &mut self,
        person: PersonId,
        open_detail: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            self.pending_selection
                .as_ref()
                .map(|pending| &pending.action),
            Some(AfterDiscard::Quit(_) | AfterDiscard::Close(_))
        ) {
            return;
        }
        if (self.selected.as_ref() != Some(&person) || self.adding_person())
            && let Some(editor) = &self.editor
        {
            if editor.saving {
                return;
            }
            if self.has_unsaved_edits(cx) {
                let return_focus = self
                    .pending_selection
                    .take()
                    .map(|pending| pending.return_focus)
                    .unwrap_or_else(|| editor.last_field.clone());
                self.pending_selection = Some(PendingSelection {
                    action: AfterDiscard::Select(person, open_detail),
                    return_focus,
                });
                self.discard_focus.focus(window, cx);
                cx.notify();
                return;
            }
        }
        if self.selected.as_ref() != Some(&person) && self.more.is_open(cx) {
            self.more.dismiss(window, cx);
            self.merge_picker = None;
        }
        if self.adding_person() && !self.has_unsaved_edits(cx) {
            self.editor = None;
        }
        // Linked visits have their own route. Local Back and Forward go
        // directly through show_single_detail and keep the remaining history.
        if open_detail
            && !self.detail_is_visible()
            && matches!(self.state.read(cx).route(), Route::People { person: None })
        {
            cx.emit(OpenedFromList);
        }
        self.highlight(person, cx);
        if open_detail || self.detail_is_visible() {
            self.ensure_detail(cx);
        }
        if let Some(index) = self
            .visible_rows
            .iter()
            .position(|&i| self.selected.as_ref() == Some(&self.people[i].summary.id))
        {
            self.reveal_person_row(index);
        }
        if open_detail && self.editor.is_none() && !self.show_single_detail(true, window, cx) {
            self.detail_focus.focus(window, cx);
        }
    }

    fn has_unsaved_edits(&self, cx: &App) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|editor| editor.saving || !editor.dirty_fields(cx).is_empty())
    }

    fn finish_exit(action: AfterDiscard, cx: &mut Context<Self>) {
        match action {
            AfterDiscard::Quit(resume) => cx.defer(resume),
            AfterDiscard::Close(handle) => cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    crate::ui::windows::close_window_checked(window, cx);
                });
            }),
            AfterDiscard::Select(_, _) | AfterDiscard::List(_) => {}
        }
    }

    fn prompt_exit(&mut self, action: AfterDiscard, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else {
            Self::finish_exit(action, cx);
            return;
        };
        if !editor.saving && editor.dirty_fields(cx).is_empty() {
            Self::finish_exit(action, cx);
            return;
        }
        cx.activate(true);
        window.activate_window();
        let blocked = match (&action, window.has_active_dialog(cx), editor.saving) {
            (AfterDiscard::Quit(_), true, _) => Some(Key::PeopleStateWaitDialog),
            (AfterDiscard::Quit(_), false, true) => Some(Key::PeopleStateWaitQuit),
            (AfterDiscard::Close(_), false, true) => Some(Key::PeopleStateWaitClose),
            _ => None,
        };
        if let Some(key) = blocked {
            struct PeopleExitBlocked;
            window.push_notification(
                gpui::component::notification::Notification::new()
                    .id::<PeopleExitBlocked>()
                    .content(move |_, _, cx| {
                        kit::status_line_role(
                            "people-exit-blocked",
                            StatusKind::Attention,
                            gpui::Role::Alert,
                            i18n::t(key, cx),
                            cx,
                        )
                        .into_any_element()
                    }),
                cx,
            );
            return;
        }
        let return_focus = self
            .pending_selection
            .take()
            .map(|pending| pending.return_focus)
            .unwrap_or_else(|| editor.last_field.clone());
        self.pending_selection = Some(PendingSelection {
            action,
            return_focus,
        });
        self.single_detail = true;
        if !matches!(self.state.read(cx).route(), Route::People { .. }) {
            let person = self.selected.clone();
            self.state
                .update(cx, |state, cx| state.navigate(Route::People { person }, cx));
        }
        self.discard_focus.focus(window, cx);
        cx.notify();
    }

    fn resolve_selection(&mut self, discard: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pending) = self.pending_selection.take() else {
            return;
        };
        match pending.action {
            action @ (AfterDiscard::Quit(_) | AfterDiscard::Close(_)) if discard => {
                self.cancel_edit(window, cx);
                Self::finish_exit(action, cx);
            }
            AfterDiscard::List(target) if discard => {
                self.show_list(target, window, cx);
            }
            AfterDiscard::Select(person, open_detail) if discard => {
                self.editor = None;
                self.focus_handle.focus(window, cx);
                self.request_selection(person, open_detail, window, cx);
            }
            action => {
                // A link can change the route before the editor asks.
                if let AfterDiscard::Select(person, _) = action {
                    self.state.update(cx, |state, cx| {
                        if matches!(state.route(), Route::People { person: Some(id) } if id == &person) {
                            state.navigate(Route::People { person: self.selected.clone() }, cx);
                        }
                    });
                }
                pending.return_focus.focus(window, cx);
            }
        }
        cx.notify();
    }

    // ---- directory lookup and photos ----

    fn search_directory(&mut self, cx: &mut Context<Self>) {
        let Some(person) = self.selected.clone() else {
            return;
        };
        let query = self.directory_input.read(cx).value().trim().to_owned();
        if query.is_empty() {
            self.directory.message = Some(DirectoryMessage::Label(Key::PeopleStateSearchHint));
            cx.notify();
            return;
        }
        let Some(generation) = self.directory.start_search() else {
            cx.notify();
            return;
        };
        let cli = self.state.read(cx).cli().clone();
        let data_dir = self.state.read(cx).paths().data_dir.clone();
        let task = cx
            .background_executor()
            .spawn(async move { search_directory(&cli, &data_dir, &query) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |view, cx| {
                if view.directory.generation != generation
                    || view.selected.as_ref() != Some(&person)
                {
                    return;
                }
                view.directory.searching = false;
                match result {
                    Ok(search) => {
                        if search.results.is_empty() && search.errors.is_empty() {
                            view.directory.message =
                                Some(DirectoryMessage::Label(Key::PeopleSectionNoMatches));
                        }
                        view.directory.search = Some(search);
                    }
                    Err(message) => view.directory.message = Some(message),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn link_directory_match(&mut self, ix: usize, cx: &mut Context<Self>) {
        let (Some(person), Some(found)) = (
            self.selected.clone(),
            self.directory
                .search
                .as_ref()
                .and_then(|s| s.results.get(ix))
                .cloned(),
        ) else {
            return;
        };
        let Some(generation) = self.directory.start_link(ix) else {
            return;
        };
        let cli = self.state.read(cx).cli().clone();
        let lib = self.state.read(cx).library().clone();
        let data_dir = self.state.read(cx).paths().data_dir.clone();
        let target = person.clone();
        let task = cx
            .background_executor()
            .spawn(async move { link_directory_match(&cli, &lib, &data_dir, &target, &found) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |view, cx| {
                if view.directory.generation != generation
                    || view.selected.as_ref() != Some(&person)
                {
                    return;
                }
                view.directory.linking = None;
                view.directory.message = Some(match result {
                    Ok((added_email, photo)) => {
                        view.reload(cx);
                        match added_email {
                            Some(email) => DirectoryMessage::EmailAdded {
                                email,
                                photo: Box::new(photo),
                            },
                            None => photo,
                        }
                    }
                    Err(message) => message,
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn load_photo_accounts(&mut self, cx: &mut Context<Self>) {
        if self.photo_accounts.loading || self.directory.busy() {
            return;
        }
        self.photo_accounts.loading = true;
        self.photo_accounts.error = None;
        self.photo_accounts.generation += 1;
        let generation = self.photo_accounts.generation;
        let cli = self.state.read(cx).cli().clone();
        let task = cx.background_executor().spawn(async move {
            let args = crate::views::settings::args(["integrations", "status"]);
            cli.run_blocking(&args, ChildKind::Command)
                .and_then(|value| parse_photo_accounts(&value))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.photo_accounts.generation != generation {
                    return;
                }
                this.photo_accounts.loading = false;
                match result {
                    Ok(choices) => {
                        if let Some(selected) = &this.photo_accounts.selected
                            && !choices
                                .iter()
                                .any(|choice| choice.source == selected.source && choice.available)
                        {
                            this.photo_accounts.selected = None;
                        }
                        this.photo_accounts.choices = choices;
                    }
                    Err(error) => {
                        this.photo_accounts.selected = None;
                        this.photo_accounts.choices.clear();
                        this.photo_accounts.error = Some(error);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn choose_photo_account(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.directory.busy() || self.photo_accounts.loading {
            return;
        }
        if let Some(choice) = self
            .photo_accounts
            .choices
            .get(index)
            .filter(|choice| choice.available)
        {
            self.photo_accounts.selected = Some(choice.clone());
            self.photo_accounts.error = None;
        }
        cx.notify();
    }

    fn request_photo(&mut self, cx: &mut Context<Self>) {
        let Some(person) = self.selected.clone() else {
            return;
        };
        let Some(source) = self
            .photo_accounts
            .selected
            .as_ref()
            .map(|choice| choice.source.clone())
        else {
            self.load_photo_accounts(cx);
            return;
        };
        let Some(generation) = self.directory.start_photo() else {
            return;
        };
        let cli = self.state.read(cx).cli().clone();
        let lib = self.state.read(cx).library().clone();
        let target = person.clone();
        let task = cx
            .background_executor()
            .spawn(async move { request_photo(&cli, &lib, &target, &source) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |view, cx| {
                if view.directory.generation != generation
                    || view.selected.as_ref() != Some(&person)
                {
                    return;
                }
                view.directory.photo_busy = false;
                view.directory.message = Some(match result {
                    Ok(outcome) => {
                        view.reload(cx);
                        DirectoryMessage::photo(outcome)
                    }
                    Err(message) => message,
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn load_detail(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        self.detail_generation += 1;
        let generation = self.detail_generation;
        self.detail_error = None;
        self.detail_loading = true;
        // Keep one reader. A burst of selections schedules only the latest
        // profile after the in-flight read finishes.
        if let Some(cancel) = &self.detail_reader {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            cx.notify();
            return;
        }
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.detail_reader = Some(cancel.clone());
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let config = app.config().clone();
        let locale = i18n::locale(cx);
        let task = cx.background_executor().spawn({
            let id = id.clone();
            async move {
                let mut detail = match load_detail(&lib, &id, locale) {
                    Err(Error::NotFound(error)) => match ops::resolve_merged_person(&lib, &id)? {
                        Some(kept) => load_detail(&lib, &kept.id, locale)?,
                        None => return Err(Error::NotFound(error)),
                    },
                    result => result?,
                };
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    return Ok(detail);
                }
                let checks =
                    ops::identity_checks_for_person_indexed(&lib, &detail.person.id, &config);
                if let Ok(ref checks) = checks {
                    for sample in &mut detail.samples {
                        sample.outlier = checks
                            .sample_outliers
                            .iter()
                            .find(|outlier| outlier.sample_id == sample.id)
                            .cloned();
                    }
                }
                detail.identity_checks = Some(checks);
                Ok(detail)
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |view, cx| {
                view.detail_reader = None;
                if view.detail_loading && view.detail_generation != generation {
                    view.load_detail(cx);
                } else {
                    view.finish_detail(&id, generation, result, cx);
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Compares saved voices with their meetings: everyone's for the list, or
    /// those of the open profile. Dropping the task stops the work.
    pub(super) fn check_saved_voices(&mut self, person: Option<PersonId>, cx: &mut Context<Self>) {
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let model = app.config().profile.speaker_embedding.clone();
        if person.is_none() {
            self.voices_model.clone_from(&model);
        }
        let (id, wanted) = (person.clone(), Arc::new(()));
        let running = Arc::downgrade(&wanted);
        let job = cx.background_spawn(async move {
            ops::check_saved_voices_while(&lib, id.as_ref(), &model, || {
                match running.strong_count() {
                    0 => Err(Error::Internal(String::new())),
                    _ => Ok(()),
                }
            })
        });
        let everyone = person.is_none();
        let check = cx.spawn(async move |this, cx| {
            let _wanted = wanted;
            let result = job.await;
            let _ = this.update(cx, |view, cx| {
                if let Some(id) = person {
                    if let (Some(Ok(list)), Ok(found)) = (&mut view.saved_voices, &result) {
                        list.samples.retain(|s| s.person_id != id);
                        list.samples.extend_from_slice(&found.samples);
                        view.filter_rows(cx);
                    }
                    if let Some(detail) = view.detail.as_mut().filter(|d| d.person.id == id) {
                        detail.saved_voices = Some(result);
                    }
                } else {
                    view.voice_check = None;
                    view.saved_voices = Some(result);
                    view.match_saved_voices(cx);
                    view.filter_rows(cx);
                    // It may have read this profile before the last decision.
                    let open = view.detail.as_ref().map(|d| d.person.id.clone());
                    if open.is_some() {
                        view.check_saved_voices(open, cx);
                    }
                }
                cx.notify();
            });
        });
        if everyone {
            self.voice_check = Some(check);
        } else {
            self.detail_voice_check = Some(check);
        }
        cx.notify();
    }

    /// A read of `id`'s detail finished. Only the newest read of the person
    /// still selected lands; an open editor keeps its baseline and only
    /// learns which fields changed elsewhere.
    fn finish_detail(
        &mut self,
        id: &PersonId,
        generation: u64,
        result: Result<PersonDetail>,
        cx: &mut Context<Self>,
    ) {
        if self.detail_generation != generation || self.selected.as_ref() != Some(id) {
            return;
        }
        self.detail_loading = false;
        match result {
            Ok(mut detail) => {
                if detail.person.id != *id {
                    if let Some(editor) = &mut self.editor {
                        // Keep the draft available for copying. Its revision
                        // belongs to the old profile, never to the survivor.
                        editor.merged = true;
                        cx.notify();
                        return;
                    }
                    self.highlight(detail.person.id.clone(), cx);
                    if self.single_detail {
                        self.ensure_detail(cx);
                    }
                    return;
                }
                if let Some(editor) = self.editor.as_mut()
                    && let Some(baseline) = &editor.baseline
                    && baseline.person.id == *id
                {
                    editor.merged = false;
                    editor.external = changed_fields(&baseline.revision, &detail.revision);
                }
                // Keep the last answer on screen until the new one arrives.
                detail.saved_voices = (self.detail.take())
                    .filter(|old| old.person.id == *id)
                    .and_then(|old| old.saved_voices);
                self.check_saved_voices(Some(id.clone()), cx);
                self.detail = Some(detail);
                self.detail_error = None;
            }
            Err(Error::NotFound(_)) => {
                // Forgotten or deleted elsewhere: nothing of theirs can be
                // saved without re-creating them.
                let editing = self.editor.is_some();
                self.restore_list_focus = self.single_detail;
                self.single_detail = false;
                self.clear_selection(cx);
                if editing {
                    self.message_kind = StatusKind::Attention;
                    self.message = Some(Key::PeopleStateDeletedElsewhere.into());
                }
                self.leave_deleted_profile(id, cx);
            }
            Err(e) => {
                tracing::warn!(code = e.code(), "reading a person");
                self.detail_error = Some(e)
            }
        }
        cx.notify();
    }

    /// Completes an assigned action, or undoes that, as Today and Actions do.
    /// `last`: no row takes its place, so keyboard focus moves on to Undo.
    fn save_action(
        &mut self,
        edit: ActionEdit,
        undo: bool,
        last: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.identity_busy() {
            return;
        }
        let focus_undo = last && self.detail_focus.contains_focused(window, cx);
        let previous = self.action_undo().cloned();
        let lib = self.state.read(cx).library().clone();
        self.action_outcome = Some((StatusKind::Pending, Key::CommonSaving, None));
        let job = cx.background_spawn(async move { actions::write(&lib, edit) });
        self.action_write = Some(cx.spawn_in(window, async move |weak, cx| {
            let result = job.await;
            let _ = weak.update_in(cx, |view, window, cx| {
                view.action_write = None;
                // Leaving the profile ended this receipt.
                if view.action_outcome.is_some() {
                    view.action_outcome = Some(match result {
                        Ok(reverse) => {
                            view.drop_undo_offers();
                            if undo {
                                if view.action_undo_focus.is_focused(window) {
                                    view.detail_focus.focus(window, cx);
                                }
                                (StatusKind::Done, Key::ActionsReopened, None)
                            } else {
                                if focus_undo && view.editor.is_none() {
                                    view.action_undo_focus.focus(window, cx);
                                }
                                (StatusKind::Done, Key::ActionsMarkedDone, Some(reverse))
                            }
                        }
                        Err(error) => match actions::published_warning(&error) {
                            Some(key) => {
                                view.drop_undo_offers();
                                (StatusKind::Attention, key, None)
                            }
                            // Nothing was written: the last completion can
                            // still be undone, a refused Undo only if the
                            // library was busy.
                            None => (
                                StatusKind::Failed,
                                actions::failure_key(&error),
                                previous
                                    .filter(|_| !undo || matches!(error, Error::LibraryBusy(_))),
                            ),
                        },
                    });
                }
                view.state.update(cx, |state, cx| {
                    state.library_changed(
                        &crate::watch::Changes {
                            index: true,
                            ..Default::default()
                        },
                        cx,
                    )
                });
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn leave_deleted_profile(&self, id: &PersonId, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            if matches!(state.route(), Route::People { person: Some(current) } if current == id) {
                state.navigate(Route::people(), cx);
            }
        });
    }

    // ---- voice samples and kept identifications ----

    /// An identity or action write, or an Undo of one, is running.
    pub(super) fn identity_busy(&self) -> bool {
        self.identity_action_busy
            || self.action_write.is_some()
            || matches!(self.identity_undo, Some(IdentityUndo::Replaying(_)))
    }

    /// Only the newest change on a profile offers Undo.
    pub(super) fn drop_undo_offers(&mut self) {
        // The timer runs on: it also ends the edit's "Saved" line.
        if let Some(undo) = self.undo.take() {
            undo.expiry.detach();
        }
        self.identity_undo = None;
        self.action_outcome = None;
    }

    pub(super) fn action_undo(&self) -> Option<&ActionEdit> {
        self.action_outcome.as_ref()?.2.as_ref()
    }

    fn run_identity_action(
        &mut self,
        person_id: PersonId,
        fail_prefix: Key,
        work: impl FnOnce(
            Library,
            broscribe_core::config::Config,
        ) -> broscribe_core::Result<PeopleIdentityWrite>
        + Send
        + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.identity_busy()
            || self.forgetting.contains(&person_id)
            || self.merge_blocks_selected()
        {
            return;
        }
        // The button pressed from the keyboard can go with its row. Undo needs
        // the focus inside the profile.
        if self.detail_focus.contains_focused(window, cx) {
            self.detail_focus.focus(window, cx);
        }
        self.identity_action_busy = true;
        self.playback.stop(&self.state, cx);
        let state = self.state.read(cx);
        let lib = state.library().clone();
        let config = state.config().clone();
        let task = cx
            .background_executor()
            .spawn(async move { work(lib, config) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.identity_action_busy = false;
                match result {
                    Ok(done) => {
                        if let Some((edit, label, undone_message, undo_fail_prefix)) = done.undo {
                            view.drop_undo_offers();
                            view.identity_undo = Some(IdentityUndo::Ready {
                                person: person_id.clone(),
                                label,
                                undone_message,
                                fail_prefix: undo_fail_prefix,
                                edit: Box::new(edit),
                            });
                        }
                        if view.selected.as_ref() == Some(&person_id) {
                            view.message = Some(done.message);
                            view.message_kind = StatusKind::Done;
                        }
                        if let Some(learning) = done.learning {
                            view.forget_recheck = Some(learning.clone());
                            view.state.update(cx, |state, cx| {
                                state.recheck_requested(learning, cx);
                                state.refresh_review_count(cx);
                            });
                        } else {
                            view.state
                                .update(cx, |state, cx| state.refresh_review_count(cx));
                        }
                    }
                    Err(error) => {
                        if view.selected.as_ref() == Some(&person_id) {
                            view.message = Some(PeopleMessage::Failed(fail_prefix, error));
                            view.message_kind = StatusKind::Failed;
                        }
                    }
                }
                // Also after a refusal, to show what it was refused for.
                view.reload(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// `shown` are the doubts the user saw on the row, which must still be open.
    pub(super) fn remove_sample(
        &mut self,
        person_id: PersonId,
        sample_id: String,
        shown: Vec<ops::SampleOutlierDecision>,
        in_meeting: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target_person = person_id.clone();
        self.run_identity_action(
            person_id,
            Key::PeopleStateRemoveFailed,
            move |lib, config| {
                let model = &config.profile.speaker_embedding;
                let (outcome, edit) = ops::with_index(&lib, |tx, index| {
                    ops::record_review_edit(tx, index, model, |tx, _| {
                        ops::check_sample_open(tx.library(), &shown, &config)?;
                        ops::remove_voice_sample(tx, &target_person, &sample_id)
                    })
                })?;
                Ok(PeopleIdentityWrite {
                    undo: edit.map(|edit| {
                        (
                            edit,
                            Key::PeopleStateUndoRemove,
                            Key::PeopleStateSampleRestored,
                            Key::PeopleStateUndoRemoveFailed,
                        )
                    }),
                    message: if in_meeting {
                        Key::PeopleStateRemovedMeeting.into()
                    } else {
                        Key::PeopleStateRemoved.into()
                    },
                    learning: Some(outcome.learning),
                })
            },
            window,
            cx,
        );
    }

    pub(super) fn reopen_kept_check(
        &mut self,
        person_id: PersonId,
        meeting_id: Option<MeetingId>,
        speaker_id: Option<broscribe_core::SpeakerId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target_person = person_id.clone();
        self.run_identity_action(
            person_id,
            Key::PeopleStateReopenFailed,
            move |lib, config| {
                let model = config.profile.speaker_embedding;
                let (reopened, edit) = ops::with_index(&lib, |tx, index| {
                    ops::record_review_edit(tx, index, &model, |tx, _| {
                        ops::reopen_identification(
                            tx,
                            &target_person,
                            meeting_id.as_ref(),
                            speaker_id,
                            &model,
                        )
                    })
                })?;
                let message = if reopened == 0 {
                    Key::PeopleStateAlreadyOpen.into()
                } else {
                    PeopleMessage::Reopened(reopened as u64)
                };
                Ok(PeopleIdentityWrite {
                    undo: edit.map(|edit| {
                        (
                            edit,
                            Key::PeopleStateUndoReopen,
                            Key::PeopleStateIdentificationRestored,
                            Key::PeopleStateUndoReopenFailed,
                        )
                    }),
                    message,
                    learning: None,
                })
            },
            window,
            cx,
        );
    }

    /// Keeps one sample with every doubt shown on it.
    pub(super) fn keep_sample(
        &mut self,
        person_id: PersonId,
        decisions: Vec<ops::SampleOutlierDecision>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_identity_action(
            person_id,
            Key::PeopleStateKeepFailed,
            move |lib, config| {
                let model = config.profile.speaker_embedding.clone();
                let ((), edit) = ops::with_index(&lib, |tx, index| {
                    ops::record_review_edit(tx, index, &model, |tx, _| {
                        ops::keep_sample(tx, &decisions, &config)
                    })
                })?;
                Ok(PeopleIdentityWrite {
                    undo: edit.map(|edit| {
                        (
                            edit,
                            Key::PeopleStateUndoKeep,
                            Key::PeopleStateCheckReopened,
                            Key::PeopleStateUndoKeepFailed,
                        )
                    }),
                    message: Key::PeopleStateKept.into(),
                    learning: None,
                })
            },
            window,
            cx,
        );
    }

    pub(super) fn reopen_sample_outlier(
        &mut self,
        person_id: PersonId,
        sample_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target_person = person_id.clone();
        self.run_identity_action(
            person_id,
            Key::PeopleStateReopenSampleFailed,
            move |lib, config| {
                let model = config.profile.speaker_embedding;
                let (reopened, edit) = ops::with_index(&lib, |tx, index| {
                    ops::record_review_edit(tx, index, &model, |tx, _| {
                        ops::reopen_sample_outlier(tx, &target_person, &sample_id, &model)
                    })
                })?;
                let message = if reopened == 0 {
                    Key::PeopleStateAlreadyOpen
                } else {
                    Key::PeopleStateSampleReopened
                };
                Ok(PeopleIdentityWrite {
                    undo: edit.map(|edit| {
                        (
                            edit,
                            Key::PeopleStateUndoReopen,
                            Key::PeopleStateKeptRestored,
                            Key::PeopleStateUndoReopenSampleFailed,
                        )
                    }),
                    message: message.into(),
                    learning: None,
                })
            },
            window,
            cx,
        );
    }

    pub(super) fn undo_identity_action(&mut self, cx: &mut Context<Self>) {
        if self.identity_busy() {
            return;
        }
        let (person, label, undone_message, fail_prefix, mut edit) = match self.identity_undo.take()
        {
            Some(IdentityUndo::Ready {
                person,
                label,
                undone_message,
                fail_prefix,
                edit,
            }) => (person, label, undone_message, fail_prefix, edit),
            undo => {
                self.identity_undo = undo;
                return;
            }
        };
        self.identity_undo_serial += 1;
        let request = self.identity_undo_serial;
        self.identity_undo = Some(IdentityUndo::Replaying(request));
        let lib = self.state.read(cx).library().clone();
        self.message = Some(Key::PeopleListUndoing.into());
        self.message_kind = StatusKind::Pending;
        let work = cx.background_executor().spawn(async move {
            let result = edit.replay(&lib, false);
            (edit, result)
        });
        cx.spawn(async move |view, cx| {
            let (edit, result) = work.await;
            let _ = view.update(cx, |view, cx| {
                if result.is_ok() {
                    view.state.update(cx, |state, cx| {
                        state.kick_jobs(cx);
                        state.refresh_review_count(cx);
                    });
                    view.reload(cx);
                }
                if !matches!(view.identity_undo, Some(IdentityUndo::Replaying(id)) if id == request)
                {
                    return;
                }
                if view.selected.as_ref() != Some(&person) {
                    view.identity_undo = None;
                    cx.notify();
                    return;
                }
                match result {
                    Ok(()) => {
                        view.identity_undo = None;
                        view.message = Some(undone_message.into());
                        view.message_kind = StatusKind::Done;
                    }
                    Err(error) => {
                        view.identity_undo = Some(IdentityUndo::Ready {
                            person,
                            label,
                            undone_message,
                            fail_prefix,
                            edit,
                        });
                        view.message = Some(PeopleMessage::Failed(fail_prefix, error));
                        view.message_kind = StatusKind::Failed;
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    // ---- forgetting ----

    fn merge_blocks_selected(&self) -> bool {
        self.pending_profile_merge.as_ref().is_some_and(|merge| {
            self.selected
                .as_ref()
                .is_some_and(|id| *id == merge.keep || *id == merge.source)
        })
    }

    fn toggle_person_more(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.merge_picker = None;
        if self.more.is_open(cx) {
            self.more.dismiss(window, cx);
        } else {
            let view = cx.weak_entity();
            self.more.open_focused(
                self.more_action_focus.clone(),
                move |_, cx| {
                    let _ = view.update(cx, |view, cx| {
                        if !view.more.is_open(cx) {
                            view.merge_picker = None;
                            cx.notify();
                        }
                    });
                },
                window,
                cx,
            );
        }
        cx.notify();
    }

    fn begin_profile_merge(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(person) = self.selected.clone() else {
            return;
        };
        let picker = cx.new(|cx| {
            let mut picker = person_picker::PersonPicker::new_unfocused(
                self.state.clone(),
                i18n::t(Key::PeopleStateMergeSearch, cx),
                window,
                cx,
            );
            picker.set_existing_only();
            picker.exclude_person(person.clone(), cx);
            picker
        });
        let subscription = cx.subscribe_in(&picker, window, move |this, _, event, window, cx| {
            use person_picker::{PersonChoice, PersonPickerEvent};
            match event {
                PersonPickerEvent::Picked(PersonChoice::Existing(other))
                    if other != &person && this.selected.as_ref() == Some(&person) =>
                {
                    this.more.dismiss(window, cx);
                    this.merge_picker = None;
                    let pair = ops::PersonPair::new(person.clone(), other.clone());
                    this.state
                        .update(cx, |state, cx| state.open_people_merge(pair, cx));
                }
                PersonPickerEvent::Picked(_) => {
                    this.message_kind = StatusKind::Attention;
                    this.message = Some(Key::PeopleStateChooseOther.into());
                }
                PersonPickerEvent::Cancelled => {
                    this.more.dismiss(window, cx);
                    this.merge_picker = None;
                }
            }
            cx.notify();
        });
        picker.update(cx, |picker, cx| picker.focus_search(window, cx));
        self.merge_picker = Some((picker, subscription));
        cx.notify();
    }

    fn forget_from_more(&mut self, kind: ForgetKind, window: &mut Window, cx: &mut Context<Self>) {
        self.more.dismiss(window, cx);
        self.ask_forget_from(kind, self.more_focus.clone(), window, cx);
    }

    fn forgetting_selected(&self) -> bool {
        self.selected
            .as_ref()
            .is_some_and(|id| self.forgetting.contains(id))
    }

    fn ask_forget(&mut self, kind: ForgetKind, window: &mut Window, cx: &mut Context<Self>) {
        let opener = match kind {
            ForgetKind::Voice => &self.forget_voice_focus,
            ForgetKind::Person => &self.forget_person_focus,
        }
        .clone();
        self.ask_forget_from(kind, opener, window, cx);
    }

    fn ask_forget_from(
        &mut self,
        kind: ForgetKind,
        opener: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.merge_blocks_selected() {
            self.message_kind = StatusKind::Attention;
            self.message = Some(Key::PeopleStateFinishMerge.into());
            cx.notify();
            return;
        }
        let Some(detail) = self.detail.as_ref().filter(|_| {
            self.confirm.is_none() && self.editor.is_none() && !self.forgetting_selected()
        }) else {
            return;
        };
        let target = detail.person.id.clone();
        let preview = self.forget_preview(detail);
        self.message = None;
        self.record_after_forget = false;
        self.confirm = Some(kind);
        cx.notify();

        let view = cx.weak_entity();
        let cancel = view.clone();
        let model = view.clone();
        let target_on_cancel = target.clone();
        let target_on_draw = target.clone();
        kit::confirm_dialog(
            opener.clone(),
            window,
            cx,
            move |cx| {
                let view = model.upgrade()?;
                let view = view.read(cx);
                let pending = view.forgetting.contains(&target_on_draw);
                let detail = view.forget_target(&target_on_draw, kind);
                let current = detail.map(|detail| view.forget_preview(detail));
                let mut spec = current.as_ref().unwrap_or(&preview).spec(kind, cx);
                spec.action_enabled = !pending && detail.is_some();
                spec.cancel_enabled = !pending;
                spec.status = if pending {
                    Some((
                        kit::confirm_line("forget-pending", i18n::t(Key::PeopleStateRemoving, cx)),
                        kit::StatusKind::Pending,
                    ))
                } else if view.detail_loading && view.selected.as_ref() == Some(&target_on_draw) {
                    Some((
                        kit::confirm_line(
                            "forget-loading",
                            i18n::t(Key::PeopleListPersonLoading, cx),
                        ),
                        kit::StatusKind::Pending,
                    ))
                } else if detail.is_none() {
                    Some((
                        kit::confirm_line(
                            "forget-unavailable",
                            i18n::t(Key::PeopleStateForgetUnavailable, cx),
                        ),
                        kit::StatusKind::Attention,
                    ))
                } else {
                    None
                };
                Some(spec)
            },
            move |_, cx| {
                cancel
                    .update(cx, |view, cx| {
                        if view.forgetting.contains(&target_on_cancel) {
                            return false;
                        }
                        if view.selected.as_ref() == Some(&target_on_cancel) {
                            view.confirm = None;
                            cx.notify();
                        }
                        true
                    })
                    .unwrap_or(true)
            },
            move |window, cx| {
                let _ = view.update(cx, |view, cx| {
                    view.confirm_forget(&target, kind, opener.clone(), window, cx);
                });
                false
            },
        );
    }

    fn forget_target(&self, id: &PersonId, kind: ForgetKind) -> Option<&PersonDetail> {
        self.detail.as_ref().filter(|detail| {
            self.confirm == Some(kind)
                && self.selected.as_ref() == Some(id)
                && detail.person.id == *id
                && !self.detail_loading
                && self.detail_error.is_none()
                && !self.merge_blocks_selected()
        })
    }

    fn confirm_forget(
        &mut self,
        target: &PersonId,
        kind: ForgetKind,
        opener: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(detail) = self.forget_target(target, kind) else {
            return;
        };
        let id = detail.person.id.clone();
        let name = person_label(&detail.person);
        let is_self = detail.person.is_self;
        if !self.forgetting.insert(id.clone()) {
            return;
        }
        // The sample may be this person's enrollment file.
        self.playback.stop(&self.state, cx);
        let lib = self.state.read(cx).library().clone();
        let data_dir = self.state.read(cx).paths().data_dir.clone();
        let locale = i18n::locale(cx);
        let task = cx.background_executor().spawn({
            let id = id.clone();
            async move { forget_in(&lib, &data_dir, &id, kind, locale) }
        });
        cx.notify();
        let window = window.window_handle();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |view, cx| {
                let current = view.selected.as_ref() == Some(&id) && view.confirm == Some(kind);
                let removed = result
                    .as_ref()
                    .is_ok_and(|receipt| receipt.outcome.person_deleted);
                let completed = result
                    .as_ref()
                    .is_ok_and(|receipt| receipt.retained.is_some());
                view.finish_forget(&id, name, kind, result, cx);
                if current && completed {
                    view.record_after_forget = is_self;
                }
                if current {
                    let _ = window.update(cx, |_, window, cx| {
                        window.close_dialog(cx);
                        let focus = if removed { &view.focus_handle } else { &opener };
                        focus.focus(window, cx);
                    });
                }
            })
            .ok();
        })
        .detach();
    }

    /// Forgetting `person` finished. Only their own confirmation, selection
    /// and detail are cleared; when the user has moved on to someone else,
    /// that person's selection, editor, draft and confirmation stay as they are.
    fn finish_forget(
        &mut self,
        person: &PersonId,
        name: PersonLabel,
        kind: ForgetKind,
        result: Result<ForgetReceipt>,
        cx: &mut Context<Self>,
    ) {
        self.forgetting.remove(person);
        let still_shown = self.selected.as_ref() == Some(person);
        if still_shown {
            self.confirm = None;
        }
        let message_kind = match &result {
            Ok(receipt) if receipt.outcome.is_pending() => StatusKind::Attention,
            Ok(_) => StatusKind::Done,
            Err(error) if error.code() == broscribe_core::cleanup::PENDING => StatusKind::Attention,
            Err(_) => StatusKind::Failed,
        };
        if let Ok(ForgetReceipt { outcome, .. }) = &result {
            if self.undo.as_ref().is_some_and(|u| u.person == *person) {
                self.undo = None;
            }
            if still_shown {
                self.playback.stop(&self.state, cx);
                self.invalidate_detail();
            }
            if outcome.person_deleted {
                let previous_position = self
                    .visible_rows
                    .iter()
                    .position(|&index| &self.people[index].summary.id == person);
                self.people.retain(|row| &row.summary.id != person);
                self.index_contacts(cx);
                if still_shown {
                    self.clear_selection(cx);
                    self.single_detail = false;
                    self.leave_deleted_profile(person, cx);
                    if let Some(&index) = previous_position.and_then(|position| {
                        self.visible_rows
                            .get(position)
                            .or_else(|| self.visible_rows.last())
                    }) {
                        self.highlight(self.people[index].summary.id.clone(), cx);
                        self.reveal_person_row(
                            previous_position.unwrap().min(self.visible_rows.len() - 1),
                        );
                    }
                }
            }
            self.reload(cx);
            self.state.update(cx, |state, cx| {
                let model = &state.config().profile.speaker_embedding;
                let active = broscribe_core::learning::profile_job_id(state.library(), model);
                let legacy = broscribe_core::learning::job_id(model);
                let request = outcome
                    .learning
                    .iter()
                    .find(|request| request.job_id == active || request.job_id == legacy)
                    .or_else(|| outcome.learning.first());
                if let Some(request) = request {
                    self.forget_recheck = Some(request.clone());
                    state.recheck_requested(request.clone(), cx);
                }
                state.refresh_review_count(cx);
            });
        } else if still_shown && self.detail.is_none() {
            // A library change can invalidate the profile during the write.
            // A failed request must leave a usable profile behind.
            self.reload(cx);
        }
        if message_kind == StatusKind::Attention {
            self.state
                .update(cx, |state, cx| state.refresh_activity(cx));
        }
        if still_shown || self.selected.is_none() || self.message.is_none() {
            self.message = Some(match result {
                Ok(receipt) => {
                    PeopleMessage::Forgotten(Box::new(ForgetSummary::new(name, kind, receipt)))
                }
                Err(error) if message_kind == StatusKind::Attention => {
                    PeopleMessage::Failed(Key::PeopleStateCleanupPending, error)
                }
                Err(error) => PeopleMessage::ForgetFailed(name, error),
            });
            self.message_kind = message_kind;
        }
        cx.notify();
    }

    // ---- rendering ----

    pub(super) fn import_contacts(&mut self, cx: &mut Context<Self>) {
        if self.importing_contacts {
            return;
        }
        self.importing_contacts = true;
        cx.notify();
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(i18n::t(Key::PeopleStateImportContacts, cx).into()),
        });
        cx.spawn(async move |this, cx| {
            let path = rx
                .await
                .ok()
                .and_then(Result::ok)
                .flatten()
                .and_then(|paths| paths.into_iter().next());
            this.update(cx, |this, cx| {
                let Some(path) = path else {
                    this.importing_contacts = false;
                    cx.notify();
                    return;
                };
                let spec = match super::setup::people_file_spec(&path) {
                    Ok(spec) => spec,
                    Err(_) => {
                        this.import_contacts_result = Some(ContactImport::InvalidName);
                        this.importing_contacts = false;
                        cx.notify();
                        return;
                    }
                };
                // The contacts file's path goes on stdin, never in argv.
                let task = this.state.read(cx).cli().run_with_stdin(
                    super::setup::people_file_args(),
                    ChildKind::Command,
                    spec,
                    cx.background_executor(),
                );
                cx.spawn(async move |this, cx| {
                    let result = task.await;
                    this.update(cx, |this, cx| {
                        this.importing_contacts = false;
                        this.import_contacts_result = Some(match result {
                            Ok(v) => {
                                let people = &v["people"];
                                this.reload(cx);
                                ContactImport::Imported {
                                    contacts: people["contacts"].as_u64().unwrap_or(0),
                                    created: people["created"].as_u64().unwrap_or(0),
                                    updated: people["updated"].as_u64().unwrap_or(0),
                                }
                            }
                            Err(error) => ContactImport::Failed(error),
                        });
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            })
            .ok();
        })
        .detach();
    }

    fn on_list_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        if key.modifiers.control
            || key.modifiers.platform
            || key.modifiers.alt
            || self.visible_rows.is_empty()
            || self.pending_selection.is_some()
        {
            return;
        }
        let current = self
            .visible_rows
            .iter()
            .position(|&i| self.selected.as_ref() == Some(&self.people[i].summary.id));
        let last = self.visible_rows.len() - 1;
        let index = match key.key.as_str() {
            "up" => current.map_or(last, |i| i.saturating_sub(1)),
            "down" => current.map_or(0, |i| (i + 1).min(last)),
            "home" => 0,
            "end" => last,
            "enter" | "space" => {
                let person = self.people[self.visible_rows[current.unwrap_or(0)]]
                    .summary
                    .id
                    .clone();
                if key.key == "space" {
                    self.request_selection(person, true, window, cx);
                } else {
                    self.run_list_action(person, ListAction::Edit, window, cx);
                }
                cx.stop_propagation();
                return;
            }
            _ => {
                let typed = key.key_char.as_deref().unwrap_or(&key.key);
                if typed.chars().count() != 1 || !typed.chars().all(char::is_alphabetic) {
                    return;
                }
                let now = Instant::now();
                let mut prefix = self
                    .type_select
                    .take()
                    .filter(|(at, _)| now.duration_since(*at) < TYPE_SELECT_WINDOW)
                    .map_or_else(String::new, |(_, prefix)| prefix);
                prefix.push_str(typed);
                let folded = broscribe_core::names::folded_name(&prefix);
                self.type_select = Some((now, prefix));
                let Some(index) = self.visible_rows.iter().position(|&i| {
                    broscribe_core::names::folded_name(&self.people_index[i].name)
                        .starts_with(&folded)
                }) else {
                    return;
                };
                index
            }
        };
        let person = self.people[self.visible_rows[index]].summary.id.clone();
        self.request_selection(person, false, window, cx);
        cx.stop_propagation();
    }

    fn run_list_action(
        &mut self,
        id: PersonId,
        action: ListAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.request_selection(
            id.clone(),
            matches!(action, ListAction::Edit | ListAction::Merge),
            window,
            cx,
        );
        if self.selected.as_ref() != Some(&id) || self.editor.is_some() {
            return;
        }
        self.ensure_detail(cx);
        if self.detail.is_some() {
            self.apply_list_action(action, window, cx);
        } else if self.detail_loading {
            self.list_action_on_load = Some(action);
        }
    }

    fn apply_list_action(
        &mut self,
        action: ListAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            ListAction::Edit => self.start_edit(window, cx),
            ListAction::Merge => {
                if self.pending_profile_merge.is_none() {
                    if !self.more.is_open(cx) {
                        self.toggle_person_more(window, cx);
                    }
                    self.begin_profile_merge(window, cx);
                }
            }
            ListAction::Forget(kind) => {
                // A filter or reload can hide the selection while the profile loads.
                if self
                    .visible_rows
                    .iter()
                    .any(|&i| self.selected.as_ref() == Some(&self.people[i].summary.id))
                {
                    self.ask_forget_from(kind, self.focus_handle.clone(), window, cx);
                }
            }
        }
    }

    fn close_row_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(popup) = self.row_popup.take() {
            popup.restore_focus(window, cx);
            cx.notify();
        }
    }

    fn open_row_menu(
        &mut self,
        id: PersonId,
        position: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.weak_entity();
        let item = |label, action| {
            let id = id.clone();
            let view = view.clone();
            kit::MenuItem::new(label).on_click(move |window, cx| {
                let _ = view.update(cx, |view, cx| {
                    view.close_row_menu(window, cx);
                    view.run_list_action(id.clone(), action, window, cx);
                });
            })
        };
        // Named for its person, as the design's row menu is.
        let name = self
            .people
            .iter()
            .find(|person| person.summary.id == id)
            .map(|person| contact_name(&person.summary.name, person.summary.is_self, &id, cx))
            .unwrap_or_else(|| id.to_string());
        use gpui::assets::IconName;
        let merge_available = self.pending_profile_merge.is_none();
        let locale = i18n::locale(cx);
        self.row_popup = Some(kit::RowPopup::open(
            position,
            &self.focus_handle,
            i18n::fmt(Key::PeopleStateActionsFor, &[("name", &name)], cx),
            window,
            cx,
            |menu| {
                menu.width(gpui::rems(16.))
                    .item(
                        item(i18n::t_in(locale, Key::PeopleStateEdit), ListAction::Edit)
                            .icon(IconName::Pencil),
                    )
                    .item(
                        item(i18n::t_in(locale, Key::PeopleListMerge), ListAction::Merge)
                            .icon(IconName::Merge)
                            .disabled(!merge_available),
                    )
                    .separator()
                    .item(item(
                        i18n::t_in(locale, Key::PeopleSectionForgetVoice),
                        ListAction::Forget(ForgetKind::Voice),
                    ))
                    .item(
                        item(
                            i18n::t_in(locale, Key::ShortcutsLabelForgetPerson),
                            ListAction::Forget(ForgetKind::Person),
                        )
                        .shortcut_for(ForgetSelectedPerson),
                    )
            },
            Self::close_row_menu,
        ));
        cx.notify();
    }

    fn forget_preview(&self, detail: &PersonDetail) -> ForgetPreview {
        ForgetPreview {
            name: person_label(&detail.person),
            is_self: detail.person.is_self,
            samples: detail.samples.len(),
            enrollment: detail
                .samples
                .iter()
                .any(|sample| sample.kind == VoiceprintKind::Enrollment),
            meetings: self
                .people
                .iter()
                .find(|row| row.summary.id == detail.person.id)
                .map_or(0, |row| row.summary.meetings),
        }
    }
}

/// While a reload disables confirmation, keep its original disclosure available
/// in the current language without holding the contact or its samples.
struct ForgetPreview {
    name: PersonLabel,
    is_self: bool,
    samples: usize,
    enrollment: bool,
    meetings: u32,
}

impl ForgetPreview {
    fn spec(&self, kind: ForgetKind, cx: &App) -> kit::ConfirmSpec {
        use crate::i18n::PluralKey;
        use kit::confirm_line;
        let named = [("name", self.name.text_in(i18n::locale(cx)))];
        let is_self = self.is_self;
        let samples = self.samples;
        let (title, action) = match kind {
            ForgetKind::Voice => (
                if is_self {
                    i18n::t(Key::PeopleStateForgetOwnVoice, cx).into()
                } else {
                    i18n::fmt(Key::PeopleStateForgetNamedVoice, &named, cx)
                },
                i18n::t(Key::PeopleSectionForgetVoice, cx),
            ),
            ForgetKind::Person => (
                if is_self {
                    i18n::t(Key::ForgetSelfTitle, cx).into()
                } else {
                    i18n::fmt(Key::ForgetTitle, &named, cx)
                },
                i18n::t(Key::ShortcutsLabelForgetPerson, cx),
            ),
        };
        let mut spec = kit::ConfirmSpec::new(
            confirm_line("forget-confirm-title", title),
            "forget-confirm",
            "forget-confirm-footer",
            "forget-confirm-cancel",
            confirm_line("forget-confirm-yes", action),
        );
        let sample_line = (samples > 0).then(|| {
            confirm_line(
                "forget-goes-samples",
                i18n::plural(
                    if is_self {
                        PluralKey::ForgetSelfSamples
                    } else {
                        PluralKey::ForgetSamples
                    },
                    samples as u64,
                    cx,
                ),
            )
        });
        match kind {
            ForgetKind::Voice => {
                spec.goes.extend(sample_line);
                if self.enrollment {
                    spec.goes.push(confirm_line(
                        "forget-goes-reading",
                        if is_self {
                            i18n::t(Key::PeopleSectionEnrollment, cx)
                        } else {
                            i18n::t(Key::PeopleStateOtherReading, cx)
                        },
                    ));
                }
                if is_self {
                    spec.goes.push(confirm_line(
                        "forget-goes-speaker-data",
                        i18n::t(Key::PeopleStateOwnVoiceData, cx),
                    ));
                    spec.changes.push(confirm_line(
                        "forget-changes-recognition",
                        i18n::t(Key::PeopleStateOwnRecognition, cx),
                    ));
                    spec.stays = vec![
                        confirm_line("forget-stays-person", i18n::t(Key::PeopleStateOwnInfo, cx)),
                        confirm_line(
                            "forget-stays-speaker-names",
                            i18n::t(Key::PeopleStateMicrophoneLabel, cx),
                        ),
                    ];
                } else {
                    spec.goes.push(confirm_line(
                        "forget-goes-speaker-data",
                        i18n::fmt(Key::PeopleStateNamedVoiceData, &named, cx),
                    ));
                    spec.changes.push(confirm_line(
                        "forget-changes-recognition",
                        i18n::fmt(Key::PeopleStateNamedRecognition, &named, cx),
                    ));
                    spec.stays = vec![
                        confirm_line(
                            "forget-stays-person",
                            i18n::fmt(Key::PeopleStateNamedInfo, &named, cx),
                        ),
                        confirm_line(
                            "forget-stays-speaker-names",
                            i18n::fmt(Key::PeopleStateExistingNames, &named, cx),
                        ),
                    ];
                }
            }
            ForgetKind::Person => {
                spec.goes.push(confirm_line(
                    "forget-goes-person",
                    if is_self {
                        i18n::t(Key::ForgetSelfProfile, cx).into()
                    } else {
                        i18n::fmt(Key::ForgetProfile, &named, cx)
                    },
                ));
                spec.goes.extend(sample_line);
                spec.goes.push(confirm_line(
                    "forget-goes-photos",
                    i18n::t(Key::ForgetPhotos, cx),
                ));
                let meetings = self.meetings;
                if meetings > 0 {
                    spec.changes.push(confirm_line(
                        "forget-changes-speakers",
                        i18n::fmt_plural(PluralKey::ForgetSpeakers, meetings as u64, &named, cx),
                    ));
                }
                spec.changes.push(confirm_line(
                    "forget-changes-attendance",
                    if is_self {
                        i18n::t(Key::ForgetSelfAttendance, cx).into()
                    } else {
                        i18n::fmt(Key::ForgetAttendance, &named, cx)
                    },
                ));
                spec.changes.push(confirm_line(
                    "forget-manual-actions",
                    i18n::t(Key::ForgetManualActions, cx),
                ));
                spec.stays.push(confirm_line(
                    "forget-stays-meetings",
                    i18n::t(Key::ForgetMeetings, cx),
                ));
                if is_self {
                    spec.stays.push(confirm_line(
                        "forget-stays-mic",
                        i18n::t(Key::ForgetMicrophone, cx),
                    ));
                }
            }
        }
        spec
    }
}

fn revisions(state: &Entity<AppState>, cx: &App) -> (u64, u64, u64) {
    let s = state.read(cx);
    (
        s.people_revision(),
        s.meetings_revision(),
        s.config().revision(),
    )
}

fn contact_label(name: &str, is_self: bool, id: &PersonId) -> PersonLabel {
    if is_self && name.trim().is_empty() {
        PersonLabel::Me
    } else {
        PersonLabel::Name(person_picker::display_name(name, is_self, id))
    }
}

fn person_label(person: &Person) -> PersonLabel {
    contact_label(&person.name, person.is_self, &person.id)
}

fn contact_name(name: &str, is_self: bool, id: &PersonId, cx: &App) -> String {
    match contact_label(name, is_self, id) {
        PersonLabel::Name(name) => name,
        PersonLabel::Me => i18n::t(Key::PeopleListMe, cx).to_owned(),
    }
}

fn display_name(person: &Person, cx: &App) -> String {
    contact_name(&person.name, person.is_self, &person.id, cx)
}

struct ForgetSummary {
    name: PersonLabel,
    kind: ForgetKind,
    speakers: usize,
    meetings: usize,
    retained: Option<RetainedItems>,
}

impl ForgetSummary {
    fn new(name: PersonLabel, kind: ForgetKind, receipt: ForgetReceipt) -> Self {
        let mut summary = Self {
            name,
            kind,
            speakers: receipt.outcome.speakers_changed,
            meetings: receipt.outcome.meetings_changed.len(),
            retained: receipt.retained,
        };
        // Keep the original receipt unchanged when the language switches.
        let heading = summary.heading(receipt.locale);
        if let Some(items) = &mut summary.retained {
            items.details = format!("{heading}\n{}", items.details);
        }
        summary
    }

    fn heading(&self, locale: i18n::Locale) -> String {
        let name = self.name.text_in(locale);
        let subject = match self.kind {
            ForgetKind::Voice => {
                i18n::fmt_in(locale, Key::PeopleStateVoiceSubject, &[("name", name)])
            }
            ForgetKind::Person => name.to_owned(),
        };
        if self.retained.is_none() {
            return i18n::fmt_in(
                locale,
                Key::PeopleStateForgetPending,
                &[("subject", &subject)],
            );
        }
        let speakers = i18n::plural_in(
            locale,
            i18n::PluralKey::PeopleStateSpeakers,
            self.speakers as u64,
        );
        let meetings = i18n::plural_in(
            locale,
            i18n::PluralKey::PeopleListMeetings,
            self.meetings as u64,
        );
        i18n::fmt_in(
            locale,
            Key::PeopleStateForgotten,
            &[
                ("subject", &subject),
                ("speakers", &speakers),
                ("meetings", &meetings),
            ],
        )
    }

    fn text_in(&self, locale: i18n::Locale) -> String {
        let mut words = self.heading(locale);
        let Some(items) = &self.retained else {
            return words;
        };
        words.push(' ');
        words.push_str(&retained_message(self.kind, locale));
        if !items.titles.is_empty() {
            let titles = items
                .titles
                .iter()
                .map(|title| {
                    let title = title
                        .as_deref()
                        .unwrap_or_else(|| i18n::t_in(locale, Key::CommonUntitledMeeting));
                    i18n::fmt_in(locale, Key::MaintenanceTitle, &[("title", title)])
                })
                .collect::<Vec<_>>()
                .join(", ");
            words.push(' ');
            words.push_str(&i18n::fmt_in(
                locale,
                Key::PeopleStateUpdatedTitles,
                &[("titles", &titles)],
            ));
            if items.remaining > 0 {
                words.push(' ');
                words.push_str(&i18n::fmt_in(
                    locale,
                    Key::PeopleStateMore,
                    &[(
                        "remaining",
                        &crate::ui::format::integer_in(locale, items.remaining),
                    )],
                ));
            }
            words.push('.');
        }
        if items.copies {
            words.push(' ');
            words.push_str(i18n::t_in(locale, Key::PeopleStateRetainedCopies));
        }
        words
    }
}

impl Focusable for PeopleView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        if let Some(editor) = &self.editor {
            editor.last_field.clone()
        } else if self.detail_is_visible() {
            self.detail_focus.clone()
        } else {
            self.focus_handle.clone()
        }
    }
}

#[cfg(test)]
#[path = "u47_tests.rs"]
mod u47_tests;

#[cfg(test)]
mod tests {
    use broscribe_core::schema::VoiceprintSource;
    use broscribe_platform::AudioPlayer as _;
    use broscribe_platform::fakes::FakeAudioPlayer;

    use super::*;

    #[gpui::test]
    fn people_failures_localize_headings_and_causes_without_paths(cx: &mut gpui::TestAppContext) {
        let private = "/synthetic/private/profile.json";
        let save = SaveRefusal::Failed(CliError::answered("schema", private));
        let check = Error::Decode(private.into());
        let problem = parse_photo(&serde_json::json!({
            "errors": [{"integration":"google","code":"schema","message":private}]
        }));
        let problem = DirectoryMessage::photo(problem);
        let playback = SamplePlayback {
            active: Some("current".into()),
            status: Some(SampleStatus::Loading),
            ..Default::default()
        };
        for locale in [i18n::Locale::EnUs, i18n::Locale::PtBr, i18n::Locale::FrFr] {
            cx.update(|cx| {
                i18n::apply_locale(locale, cx);
                let cause = i18n::t(Key::FeedbackCauseLibrary, cx);
                assert_eq!(
                    save.message(cx),
                    failure_text(i18n::t(Key::PeopleEditSaveFailed, cx), cause, "")
                );
                assert_eq!(
                    people_failure(Key::PeopleSectionChecksFailed, &check, cx),
                    failure_text(i18n::t(Key::PeopleSectionChecksFailed, cx), cause, "")
                );
                let photo = problem.text_in(locale);
                assert!(photo.starts_with(i18n::t(Key::PeopleStatePhotoFailed, cx)));
                assert!(photo.ends_with(cause));
                assert!(!photo.contains(private));
                let failed = SampleStatus::Failed(
                    Key::PeopleStateSampleFailed,
                    Box::new(Error::InvalidInput(
                        "file URL for /synthetic/private/meeting with spaces.m4a".into(),
                    )),
                );
                for (status, cause) in [
                    (failed, Key::MeetingFailurePlayerFile),
                    (SampleStatus::PlayerFailed, Key::MeetingFailurePlayerStopped),
                ] {
                    assert_eq!(
                        status.text(cx),
                        failure_text(
                            i18n::t(Key::PeopleStateSampleFailed, cx),
                            i18n::t(cause, cx),
                            ""
                        )
                    );
                }
                assert!(playback.is_pending("current"));
                assert!(!playback.is_pending("other"));
                assert_eq!(
                    playback.status_of("current").unwrap().text(cx),
                    i18n::t(Key::PeopleStateLoadingSample, cx)
                );
            });
        }
    }

    #[gpui::test]
    fn photo_control_requires_an_explicit_account_and_keeps_errors_scoped_to_it(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let p = person();
        lib.write(|tx| tx.save_person(&p)).unwrap();
        let blocked = "11111111111111111111111111111111";
        let selected = "22222222222222222222222222222222";
        let account = |handle: &str, is_blocked: bool| {
            serde_json::json!({
                "account":{"integration":"microsoft-graph","account_id":handle},
                "identity":{"authority_host":"login.microsoftonline.com","resource_tenant_id":"synthetic-tenant",
                    "object_id":handle,"client_id":"synthetic-client","display_name":"Synthetic account","verified_addresses":[]},
                "generation":4,"selection_generation":1,"status":"active",
                "access_error":if is_blocked {Some("conditional_access_blocked")} else {None},
                "granted_scopes":["User.Read","User.ReadBasic.All"],"selected_calendars":[],
                "calendar":"not_requested","directory":"available","shared_calendars":"not_requested",
                "microsoft365_groups":"not_requested","target_results":[]
            })
        };
        let status = serde_json::json!({"integrations":[
            {"integration":"microsoft-graph","configured":true,"state":{"status":"signed_out"},
                "microsoft_accounts":[account(blocked,true),account(selected,false)]},
            {"integration":"google","configured":true,"state":{"status":"active"}}
        ]});
        let requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let requests_for_cli = Arc::clone(&requests);
        let photo = dir.path().join("synthetic-photo.jpg");
        let expected_photo = format!("people photo {} --account microsoft-graph/{selected}", p.id);
        let paths = crate::test_support::test_paths(dir.path());
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(
                    paths,
                    Default::default(),
                    lib,
                    move |req, _| {
                        let joined = req.full_joined();
                        if joined.contains("integrations status") {
                            return crate::test_support::cli_result_json(status.clone());
                        }
                        if joined.contains(&expected_photo) {
                            let mut log = requests_for_cli.lock().unwrap();
                            let already_requested = !log.is_empty();
                            log.push("request".into());
                            if already_requested {
                                return crate::test_support::cli_result_raw(
                                    1,
                                    br#"{"error":{"code":"account_not_found","message":"The selected synthetic account was removed; refresh photo accounts."}}"#,
                                );
                            }
                            return crate::test_support::cli_result_json(serde_json::json!({
                                "photos": [{ "path": photo }],
                                "errors": [],
                            }));
                        }
                        requests_for_cli.lock().unwrap().push("unexpected".into());
                        crate::test_support::cli_result_raw(
                            1,
                            br#"{"error":{"code":"unexpected_source","message":"Photo source was not the explicitly selected account"}}"#,
                        )
                    },
                ),
                cx,
            )
        });
        cx.update(gpui::init);
        use crate::ui::kit::dialog_gate::{click, draw};
        let mut view = None;
        let window = cx.add_window(|window, cx| {
            let entity = cx.new(|cx| PeopleView::new(state, window, cx));
            entity.update(cx, |view, cx| view.select(p.id.clone(), cx));
            view = Some(entity.clone());
            gpui::component::Root::new(entity, window, cx)
        });
        let view = view.unwrap();
        cx.run_until_parked();
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.simulate_resize(gpui::size(gpui::px(1400.), gpui::px(1000.)));
        assert!(kit::tab_to(cx, "Find in directory…"));
        click(cx, "person-directory", Role::Button);
        assert!(
            requests.lock().unwrap().is_empty(),
            "Opening the popover is read-only"
        );
        assert!(cx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.read(tree.find("person-photo-reason")).1 == "Choose an account first"
        }));
        view.read_with(cx, |this, _| {
            assert!(
                this.photo_accounts.selected.is_none(),
                "No first-account default"
            );
            assert_eq!(this.photo_accounts.choices.len(), 3);
            assert!(!this.photo_accounts.choices[0].available);
            assert_eq!(
                this.photo_accounts.choices[2].source.args(&p.id),
                ["people", "photo", p.id.as_str()].map(OsString::from)
            );
        });
        assert!(
            requests.lock().unwrap().is_empty(),
            "Opening the picker is read-only"
        );
        click(cx, "person-photo-account", Role::ComboBox);
        cx.simulate_input("Microsoft account 2");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        draw(cx);
        view.read_with(cx, |this, _| {
            let choice = this.photo_accounts.selected.as_ref().unwrap();
            assert!(matches!(&choice.source, PhotoSource::Microsoft(account) if account.account_id.as_str() == selected));
        });
        assert!(
            requests.lock().unwrap().is_empty(),
            "Choosing the source does not fetch a photo"
        );
        cx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let photo = tree.assert_button_label("person-photo", "Get photo");
            assert_eq!(photo.description, format!("Directory photo for {}", p.name));
            view.update(cx, |view, cx| {
                view.directory.photo_busy = true;
                cx.notify();
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.assert_button_label("person-photo", "Getting photo…");
            view.update(cx, |view, cx| {
                view.directory.photo_busy = false;
                cx.notify();
            });
        });
        for (expected, heading) in [
            ("Photo updated.", Key::PeopleStatePhotoUpdated),
            (
                "Couldn't get the photo. The selected synthetic account was removed; refresh photo \
                 accounts.",
                Key::PeopleStatePhotoFailed,
            ),
        ] {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let get = cx.debug_bounds("person-photo").unwrap();
            cx.simulate_click(get.center(), gpui::Modifiers::none());
            cx.run_until_parked();
            for locale in [i18n::Locale::PtBr, i18n::Locale::FrFr, i18n::Locale::EnUs] {
                cx.update(|_, cx| i18n::apply_locale(locale, cx));
                cx.run_until_parked();
                cx.update(|window, cx| {
                    let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                    let status = tree.read(tree.find("person-directory-status")).1;
                    assert!(
                        status.starts_with(i18n::t(heading, cx)),
                        "photo status {locale:?}"
                    );
                    if locale == i18n::Locale::EnUs {
                        assert!(status == expected);
                    }
                    let ordinal =
                        i18n::fmt(Key::PeopleStateMicrosoftAccount, &[("number", "2")], cx);
                    let label = format!("{ordinal} · Synthetic account");
                    assert!(
                        gpui::base::test_support::snapshots(window)
                            .iter()
                            .any(|node| {
                                node.role() == Some(Role::ComboBox)
                                    && node.value() == Some(label.as_str())
                            }),
                        "photo source {locale:?}"
                    );
                });
            }
        }
        assert_eq!(
            requests.lock().unwrap().as_slice(),
            ["request", "request"],
            "No implicit fallback to another account or automatic retry"
        );
    }

    fn person() -> Person {
        let mut p = Person::new(PersonId::random(), "Ana Lima");
        p.aliases = vec!["Ana".into()];
        p.emails = vec!["ana@example.org".into()];
        p
    }

    fn state_of(p: &Person, notes: &str) -> PersonState {
        PersonState {
            person: p.clone(),
            notes: notes.into(),
            revision: PersonRevision::of(p, notes).unwrap(),
        }
    }

    #[test]
    fn edit_spec_sends_only_changed_fields_fenced_and_on_stdin() {
        let mut p = person();
        p.role = Some("Designer".into());
        let baseline = state_of(&p, "");
        let form = PersonForm {
            name: " Ana Lima ".into(),
            aliases: "ana, Aninha".into(),
            emails: "ana.l@example.org; ANA@example.org".into(),
            company: "  Example Co  ".into(),
            role: "  Lead  ".into(),
            notes: "Prefers mornings.\n".into(),
        };
        let spec = edit_spec(&baseline, &form).unwrap();
        assert_eq!(spec.expected.as_ref(), Some(&baseline.revision));
        assert_eq!(spec.name, None);
        assert_eq!(spec.add_aliases, vec!["Aninha".to_owned()]);
        assert!(spec.remove_aliases.is_empty() && spec.aliases.is_none());
        assert_eq!(spec.add_emails, vec!["ana.l@example.org".to_owned()]);
        assert!(spec.remove_emails.is_empty() && spec.emails.is_none());
        assert_eq!(spec.notes.as_deref(), Some("Prefers mornings.\n"));
        assert_eq!(
            spec.fields().into_iter().collect::<Vec<_>>(),
            vec![
                PersonField::Aliases,
                PersonField::Emails,
                PersonField::Company,
                PersonField::Role,
                PersonField::Notes
            ]
        );
        // Notes and every value travel on stdin; argv names only the person.
        let args = edit_args(&p.id);
        assert_eq!(
            args,
            ["people", "edit", p.id.as_str(), "--spec-stdin"].map(OsString::from)
        );
        let stdin: serde_json::Value = serde_json::from_slice(&spec_stdin(&spec)).unwrap();
        assert_eq!(stdin["company"], "Example Co");
        assert_eq!(stdin["role"], "Lead");
        assert_eq!(stdin["notes"], "Prefers mornings.\n");
        assert_eq!(stdin["expected"]["name"], baseline.revision.name.as_str());

        let removal = PersonForm {
            name: "Ana L.".into(),
            aliases: String::new(),
            emails: "ana@example.org".into(),
            company: String::new(),
            role: "  ".into(),
            notes: String::new(),
        };
        let spec = edit_spec(&baseline, &removal).unwrap();
        assert_eq!(spec.name.as_deref(), Some("Ana L."));
        assert_eq!(spec.remove_aliases, vec!["Ana".to_owned()]);
        assert_eq!(spec.company, None);
        assert_eq!(spec.role.as_deref(), Some(""));
        assert_eq!(spec.notes, None);

        let unchanged = PersonForm {
            name: "Ana Lima".into(),
            aliases: "Ana".into(),
            emails: "ana@example.org".into(),
            company: " ".into(),
            role: " Designer ".into(),
            notes: "same\n".into(),
        };
        assert!(
            edit_spec(&state_of(&p, "same"), &unchanged)
                .unwrap()
                .fields()
                .is_empty()
        );
        p.aliases.push("Lima, Ana".into());
        let only_role = PersonForm {
            aliases: p.aliases.join(", "),
            role: "Illustrator".into(),
            ..unchanged
        };
        let spec = edit_spec(&state_of(&p, "same"), &only_role).unwrap();
        assert_eq!(
            spec.fields().into_iter().collect::<Vec<_>>(),
            [PersonField::Role]
        );
        // A stored name stays while its words are in the field, whatever is
        // around them, also when they are part of a longer name.
        let stored = ["Ana", "Lima, Ana", "Ana B"];
        for (stored, typed, add, remove) in [
            (
                &stored[..],
                "Ana, Lima, Ana, Ana B, Ivy",
                vec!["Ivy"],
                vec![],
            ),
            (&stored, "lima, ana, Ivy, Ana", vec!["Ivy"], vec!["Ana B"]),
            (
                &stored,
                "Ana B, Lima",
                vec!["Lima"],
                vec!["Ana", "Lima, Ana"],
            ),
            (&stored, "Ana, Lima, Ana", vec![], vec!["Ana B"]),
            (&stored, "Ana, Ana B", vec![], vec!["Lima, Ana"]),
            (&stored, "Lima, Ana, Ana B", vec![], vec![]),
            (
                &stored,
                "Ana, Lima, Ana, Ana B, Ivy, ivy",
                vec!["Ivy"],
                vec![],
            ),
            (
                &["Lima, Ana", "Lima", "Ana"],
                "Lima, Ana, Lima, Ana, Ivy",
                vec!["Ivy"],
                vec![],
            ),
            (
                &["Lee, May", "Ann", "May, Ann", "Lee"],
                "Lee, May, Lee, May, Ann, May, Ann, Lee",
                vec![],
                vec![],
            ),
            (
                &["May", "Li, Kim", "May, Li"],
                "May, Li, Kim, May, Li, Ivy",
                vec!["Ivy"],
                vec![],
            ),
        ] {
            p.aliases = stored.iter().map(|name| name.to_string()).collect();
            let form = PersonForm {
                aliases: typed.into(),
                ..only_role.clone()
            };
            let spec = edit_spec(&state_of(&p, "same"), &form).unwrap();
            assert_eq!(spec.add_aliases, add, "{typed}");
            assert_eq!(spec.remove_aliases, remove, "{typed}");
        }
        let empty = PersonForm::default();
        assert!(edit_spec(&baseline, &empty).is_err());
    }

    #[test]
    fn clips_follow_the_sample_source() {
        let p = person();
        let enrollment = VoiceprintSource {
            kind: VoiceprintKind::Enrollment,
            meeting_id: None,
            sha256: Some("ab".repeat(32)),
            start: 3.0,
            end: 7.5,
            ranges: Vec::new(),
            speaker_id: None,
            speaker_track: None,
            speaker_namespace: String::new(),
            line: None,
        };
        assert_eq!(
            clip_of(&p.id, &enrollment),
            Some(Clip {
                source: ClipSource::Enrollment {
                    person_id: p.id.clone(),
                    sha256: "ab".repeat(32),
                },
                start_s: 3.0,
                end_s: 7.5,
            })
        );
        let hint = VoiceprintSource {
            kind: VoiceprintKind::Hint,
            meeting_id: None,
            sha256: None,
            start: 0.0,
            end: 4.0,
            ranges: Vec::new(),
            speaker_id: None,
            speaker_track: None,
            speaker_namespace: String::new(),
            line: None,
        };
        assert_eq!(clip_of(&p.id, &hint), None);
        let empty_range = VoiceprintSource {
            kind: VoiceprintKind::Enrollment,
            meeting_id: None,
            sha256: Some("cd".repeat(32)),
            start: 2.0,
            end: 2.0,
            ranges: Vec::new(),
            speaker_id: None,
            speaker_track: None,
            speaker_namespace: String::new(),
            line: None,
        };
        assert_eq!(clip_of(&p.id, &empty_range), None);
    }

    #[test]
    fn plans_native_cache_or_preparation() {
        let player = FakeAudioPlayer::new(60.0);
        let mid = MeetingId::random();
        let clip = Clip {
            source: ClipSource::Meeting {
                meeting_id: mid.clone(),
                sha256: None,
            },
            start_s: 1.0,
            end_s: 4.0,
        };
        let cache = |exists| PlaybackCache {
            path: PathBuf::from("/cache/playback/x.wav"),
            exists,
            meeting_id: mid.clone(),
            sha256: "x".into(),
        };
        let native = ClipFiles::Found {
            audio: PathBuf::from("/lib/m/audio.m4a"),
            cache: Some(cache(false)),
            mix_required: false,
        };
        assert_eq!(
            plan_clip(native, &clip, |p| player.can_play_natively(p)),
            ClipPlan::Play {
                path: PathBuf::from("/lib/m/audio.m4a"),
                cache: None,
                start_s: 1.0,
                end_s: 4.0,
            }
        );
        let cached = ClipFiles::Found {
            audio: PathBuf::from("/lib/m/audio.ogg"),
            cache: Some(cache(true)),
            mix_required: false,
        };
        assert_eq!(
            plan_clip(cached, &clip, |p| player.can_play_natively(p)),
            ClipPlan::Play {
                path: PathBuf::from("/cache/playback/x.wav"),
                cache: Some((mid.clone(), "x".into())),
                start_s: 1.0,
                end_s: 4.0,
            }
        );
        let uncached = ClipFiles::Found {
            audio: PathBuf::from("/lib/m/audio.ogg"),
            cache: Some(cache(false)),
            mix_required: false,
        };
        assert_eq!(
            plan_clip(uncached, &clip, |p| player.can_play_natively(p)),
            ClipPlan::PrepareCache {
                meeting_id: mid.clone(),
                sha256: "x".into(),
            }
        );
        for (reason, expected) in [
            (
                ClipUnavailableReason::VoiceReadingDeleted,
                Key::PeopleStateReadingDeleted,
            ),
            (
                ClipUnavailableReason::MeetingDeleted,
                Key::PeopleStateMeetingDeleted,
            ),
            (
                ClipUnavailableReason::NoRecording,
                Key::PeopleStateNoRecording,
            ),
            (
                ClipUnavailableReason::SampleRecordingReplaced,
                Key::PeopleStateSampleReplaced,
            ),
            (
                ClipUnavailableReason::RecordingDeleted,
                Key::PeopleStateRecordingDeleted,
            ),
            (
                ClipUnavailableReason::RecordingMissing,
                Key::PeopleStateRecordingMissing,
            ),
        ] {
            assert_eq!(
                plan_clip(ClipFiles::Unavailable(reason), &clip, |p| {
                    player.can_play_natively(p)
                }),
                ClipPlan::Unavailable(expected)
            );
            for locale in i18n::Locale::ALL {
                assert!(!i18n::t_in(locale, expected).is_empty());
            }
        }
    }

    #[test]
    fn missing_enrollment_file_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let id = lib.new_person_id();
        let source = ClipSource::Enrollment {
            person_id: id.clone(),
            sha256: "ef".repeat(32),
        };
        let cache_dir = dir.path().join("cache");
        let clip = Clip {
            source: source.clone(),
            start_s: 0.0,
            end_s: 1.0,
        };
        assert_eq!(
            plan_clip(
                locate_clip(&lib, &cache_dir, &source).unwrap(),
                &clip,
                |_| true
            ),
            ClipPlan::Unavailable(Key::PeopleStateReadingDeleted)
        );
        let wav = lib
            .person_dir(&id)
            .join(ENROLLMENT_DIR)
            .join(format!("{}.wav", "ef".repeat(32)));
        std::fs::create_dir_all(wav.parent().unwrap()).unwrap();
        std::fs::write(&wav, b"RIFF").unwrap();
        assert_eq!(
            locate_clip(&lib, &cache_dir, &source).unwrap(),
            ClipFiles::Found {
                audio: wav,
                cache: None,
                mix_required: false,
            }
        );
    }

    #[test]
    fn source_addressed_native_sample_requires_mix_cache() {
        let mid = MeetingId::random();
        let clip = Clip {
            source: ClipSource::Meeting {
                meeting_id: mid.clone(),
                sha256: None,
            },
            start_s: 1.0,
            end_s: 2.0,
        };
        let cache = PlaybackCache {
            path: "/cache/mix.wav".into(),
            exists: false,
            meeting_id: mid.clone(),
            sha256: "sha".into(),
        };
        let files = ClipFiles::Found {
            audio: "/external/source.m4a".into(),
            cache: Some(cache),
            mix_required: true,
        };
        assert_eq!(
            plan_clip(files, &clip, |_| true),
            ClipPlan::PrepareCache {
                meeting_id: mid,
                sha256: "sha".into()
            }
        );
    }

    #[gpui::test]
    fn sample_end_timer_stops_before_the_next_poll(cx: &mut gpui::TestAppContext) {
        struct Samples {
            playback: SamplePlayback,
        }
        fn field(view: &mut Samples) -> &mut SamplePlayback {
            &mut view.playback
        }
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let person = PersonId::random();
        let wav = lib.person_dir(&person).join(ENROLLMENT_DIR).join("sha.wav");
        std::fs::create_dir_all(wav.parent().unwrap()).unwrap();
        std::fs::write(&wav, b"synthetic").unwrap();
        let paths = crate::test_support::test_paths(dir.path());
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    paths,
                    Default::default(),
                    lib,
                    dir.path().join("unused-cli"),
                ),
                cx,
            )
        });
        let view = cx.new(|_| Samples {
            playback: SamplePlayback::default(),
        });
        // A player that ends clips itself (ffplay) may only just have started
        // to sound by then: it is left to finish.
        for ends_clips in [false, true] {
            let mut player = FakeAudioPlayer::new(60.0);
            player.ends_clips = ends_clips;
            state.update(cx, |state, _| state.set_player(Box::new(player)));
            view.update(cx, |view, cx| {
                view.playback.play(
                    "short".into(),
                    Clip {
                        source: ClipSource::Enrollment {
                            person_id: person.clone(),
                            sha256: "sha".into(),
                        },
                        start_s: 1.0,
                        end_s: 1.1,
                    },
                    &state,
                    cx,
                    field,
                )
            });
            cx.run_until_parked();
            state.update(cx, |state, _| {
                assert!(state.player_mut().unwrap().is_playing())
            });
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(101));
            cx.run_until_parked();
            state.update(cx, |state, _| {
                assert_eq!(state.player_mut().unwrap().is_playing(), ends_clips)
            });
        }
    }

    #[test]
    fn forget_voice_keeps_photos_and_forget_person_purges_them() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let person = person();
        lib.write(|tx| tx.save_person(&person)).unwrap();
        let enrollment = lib.person_dir(&person.id).join("enrollment");
        std::fs::create_dir_all(&enrollment).unwrap();
        std::fs::write(enrollment.join("synthetic.wav"), b"synthetic").unwrap();
        let photo = broscribe_integrations::account_dir(
            dir.path(),
            broscribe_integrations::IntegrationId::Google,
        )
        .join("photos")
        .join(format!("{}.img", person.id));
        std::fs::create_dir_all(photo.parent().unwrap()).unwrap();
        std::fs::write(&photo, b"synthetic").unwrap();
        forget(&lib, dir.path(), &person.id, ForgetKind::Voice).unwrap();
        assert!(!enrollment.exists());
        // Design §10: forgetting the voice leaves directory photos alone.
        assert!(photo.exists());
        assert_eq!(lib.load_person(&person.id).unwrap().name, person.name);
        let forgotten = forget(&lib, dir.path(), &person.id, ForgetKind::Person).unwrap();
        assert!(!photo.exists());
        assert!(
            !ForgetSummary::new(person_label(&person), ForgetKind::Person, forgotten,)
                .text_in(i18n::Locale::EnUs)
                .contains("photos")
        );
    }

    #[test]
    fn a_forget_shows_the_meeting_copies_that_may_still_name_the_person() {
        use broscribe_core::schema::{Assignment, Meeting, Source, Speaker};

        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("lib")).unwrap();
        let person = person();
        let mut meeting = Meeting::new(
            MeetingId::parse("m-0000a1").unwrap(),
            Source::Import,
            broscribe_core::schema::now(),
        );
        let mut speaker = Speaker::new(broscribe_core::SpeakerId::new(1).unwrap(), "t0");
        speaker.assignment = Assignment::Confirmed;
        speaker.person_id = Some(person.id.clone());
        meeting.speakers.push(speaker);
        let dir = lib
            .write(|tx| {
                tx.save_person(&person)?;
                let dir = tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
                Ok(dir)
            })
            .unwrap();
        let copy = PathBuf::from(format!("{} copy", dir.display()));
        std::fs::create_dir(&copy).unwrap();
        let record = broscribe_core::paths::MEETING_JSON;
        std::fs::copy(dir.join(record), copy.join(record)).unwrap();

        let receipt = forget(&lib, tmp.path(), &person.id, ForgetKind::Person).unwrap();
        let summary = ForgetSummary::new(person_label(&person), ForgetKind::Person, receipt);
        for locale in [i18n::Locale::EnUs, i18n::Locale::PtBr, i18n::Locale::FrFr] {
            assert!(
                summary
                    .text_in(locale)
                    .contains(i18n::t_in(locale, Key::PeopleStateRetainedCopies))
            );
        }
        let details = &summary.retained.unwrap().details;
        assert!(details.contains(&copy.display().to_string()), "{details}");
    }

    #[test]
    fn a_blocked_photo_keeps_the_person_forget_pending() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let person = person();
        lib.write(|tx| tx.save_person(&person)).unwrap();
        // A directory where the photo file should be: removing it fails.
        let photo = broscribe_integrations::account_dir(
            dir.path(),
            broscribe_integrations::IntegrationId::Google,
        )
        .join("photos")
        .join(format!("{}.img", person.id));
        std::fs::create_dir_all(photo.join("blocker")).unwrap();
        let error = forget(&lib, dir.path(), &person.id, ForgetKind::Person).unwrap_err();
        assert_eq!(error.code(), "cleanup_pending");
        assert!(lib.load_person(&person.id).is_ok());
        assert!(photo.exists());
    }

    fn found(generation: u64, email: Option<&str>) -> DirectoryMatch {
        DirectoryMatch {
            integration: IntegrationId::Google,
            generation,
            source: None,
            name: Some("Casey Example".into()),
            email: email.map(Into::into),
        }
    }

    #[test]
    fn people_directory_lookup_drops_results_of_changed_accounts() {
        let value = serde_json::json!({
            "results": [
                {"integration": "google", "person": {"remote_id": "a", "name": "Casey Example", "email": "casey@example.invalid"}},
                {"integration": "google", "person": {"remote_id": "b", "name": " ", "email": null}},
                {"integration": "microsoft-graph", "person": {"remote_id": "c", "name": "Robin Example", "email": "robin@example.invalid"}},
                {"integration": "unknown", "person": {"remote_id": "d"}}
            ],
            "errors": [{"integration": "microsoft-graph", "code": "transient", "message": "network error: synthetic"}]
        });
        let before = AccountGenerations::from([
            (IntegrationId::Google, 2),
            (IntegrationId::MicrosoftGraph, 1),
        ]);
        let after = AccountGenerations::from([
            (IntegrationId::Google, 2),
            (IntegrationId::MicrosoftGraph, 2),
        ]);
        let search = parse_lookup(&value, &before, &after);
        assert_eq!(
            search.results,
            [
                found(2, Some("casey@example.invalid")),
                DirectoryMatch {
                    integration: IntegrationId::Google,
                    generation: 2,
                    source: None,
                    name: None,
                    email: None,
                },
            ]
        );
        assert_eq!(search.errors.len(), 1);
        assert_eq!(
            search.errors[0].text_in(i18n::Locale::EnUs),
            "microsoft-graph: Couldn't reach the directory. Try again later."
        );
    }

    #[test]
    fn corporate_directory_links_keep_the_exact_account_and_epoch() {
        let handles = [
            "11111111111111111111111111111111",
            "22222222222222222222222222222222",
        ];
        let value = serde_json::json!({"results": handles.iter().map(|handle| serde_json::json!({
            "integration":"microsoft-graph","person":{"name":"Synthetic","email":"synthetic@example.invalid",
                "source":{"account":{"integration":"microsoft-graph","account_id":handle},"generation":9}}
        })).collect::<Vec<_>>()});
        let results = parse_lookup(
            &value,
            &AccountGenerations::new(),
            &AccountGenerations::new(),
        )
        .results;
        assert_eq!(results.len(), 2);
        let person = person();
        for (found, handle) in results.iter().zip(handles) {
            assert_eq!(found.generation, 9);
            assert!(
                link_args(&person.id, found).contains(&OsString::from(format!(
                    "--expect-generation=microsoft-graph/{handle}:9"
                )))
            );
        }
        assert_ne!(results[0].source, results[1].source);
    }

    #[test]
    fn directory_error_labels_do_not_confuse_accounts_on_the_same_connector() {
        let failed = "11111111111111111111111111111111";
        let successful = "22222222222222222222222222222222";
        let output = serde_json::json!({
            "results":[{"integration":"microsoft-graph","person":{"name":"Synthetic","email":"synthetic@example.invalid",
                "source":{"account":{"integration":"microsoft-graph","account_id":successful},"generation":8}}}],
            "errors":[{"integration":"microsoft-graph","account":{"integration":"microsoft-graph","account_id":failed},
                "account_label":"Synthetic unavailable account","code":"forbidden","message":"Access denied"}]
        });
        let search = parse_lookup(
            &output,
            &AccountGenerations::new(),
            &AccountGenerations::new(),
        );
        assert_eq!(search.results.len(), 1);
        assert_eq!(
            search.results[0]
                .source
                .as_ref()
                .unwrap()
                .account
                .account_id
                .as_str(),
            successful
        );
        assert_eq!(search.results[0].generation, 8);
        assert_eq!(search.errors.len(), 1);
        for locale in [i18n::Locale::EnUs, i18n::Locale::PtBr, i18n::Locale::FrFr] {
            let message = search.errors[0].text_in(locale);
            assert!(message.contains(&format!("microsoft-graph/{failed}")));
            assert!(message.contains("Synthetic unavailable account"));
            assert!(!message.contains(successful));
            assert!(message.ends_with(i18n::t_in(locale, Key::PeopleStateDirectoryForbidden)));
        }
    }

    #[test]
    fn people_directory_link_adds_only_a_new_exact_email_and_is_fenced() {
        let p = person();
        assert_eq!(link_edit(&p, "ANA@example.org"), None);
        let edit = link_edit(&p, " casey@example.invalid ").unwrap();
        assert_eq!(edit.add_emails, ["casey@example.invalid"]);
        assert!(edit.remove_emails.is_empty() && edit.name.is_none() && edit.notes.is_none());
        let ok = found(3, Some("casey@example.invalid"));
        assert_eq!(link_refusal(&ok, 3, true), None);
        assert_eq!(
            link_refusal(&ok, 3, false),
            Some(Key::PeopleStatePersonGone)
        );
        assert_eq!(
            link_refusal(&ok, 4, true),
            Some(Key::PeopleStateAccountChanged)
        );
        assert_eq!(
            link_refusal(&found(3, None), 3, true),
            Some(Key::PeopleStateNoLinkEmail)
        );
        // The child commits only for the search's account generation; the
        // email travels on stdin.
        assert_eq!(
            link_args(&p.id, &ok),
            [
                "people".to_owned(),
                "edit".to_owned(),
                p.id.as_str().to_owned(),
                "--spec-stdin".to_owned(),
                "--expect-generation=google:3".to_owned(),
            ]
            .map(OsString::from)
        );
        let stdin: serde_json::Value = serde_json::from_slice(&spec_stdin(&edit)).unwrap();
        assert_eq!(
            stdin,
            serde_json::json!({"add_emails": ["casey@example.invalid"]})
        );
    }

    #[test]
    fn people_directory_requests_check_person_and_account_before_any_network() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        // A missing CLI: any request that got past the fences would fail to spawn.
        let cli =
            crate::test_support::runner(dir.path().join("no-such-cli"), lib.root().to_path_buf());
        let mut without_email = person();
        without_email.emails.clear();
        lib.write(|tx| tx.save_person(&without_email)).unwrap();
        let photo = request_photo(&cli, &lib, &without_email.id, &PhotoSource::Google)
            .unwrap_err()
            .text_in(i18n::Locale::EnUs);
        assert!(photo.contains("email"));
        let forgotten = PersonId::random();
        assert!(
            request_photo(&cli, &lib, &forgotten, &PhotoSource::Google)
                .unwrap_err()
                .text_in(i18n::Locale::EnUs)
                .contains("forgotten")
        );
        let data_dir = dir.path().join("data");
        let state = broscribe_integrations::account_dir(&data_dir, IntegrationId::Google)
            .join("state.json");
        std::fs::create_dir_all(state.parent().unwrap()).unwrap();
        broscribe_core::fsutil::write_json_atomic(
            &state,
            &broscribe_integrations::AccountState {
                generation: 5,
                ..Default::default()
            },
        )
        .unwrap();
        let stale = found(4, Some("casey@example.invalid"));
        let refused = link_directory_match(&cli, &lib, &data_dir, &without_email.id, &stale)
            .unwrap_err()
            .text_in(i18n::Locale::EnUs);
        assert!(refused.contains("account changed"), "{refused}");
        let current = found(5, Some("casey@example.invalid"));
        let refused = link_directory_match(&cli, &lib, &data_dir, &forgotten, &current)
            .unwrap_err()
            .text_in(i18n::Locale::EnUs);
        assert!(refused.contains("forgotten"), "{refused}");
        assert!(
            lib.load_person(&without_email.id)
                .unwrap()
                .emails
                .is_empty()
        );
    }

    /// Stages a cached Google directory photo of `person` as the integration
    /// keeps one: a current, active Google Workspace account issued to the
    /// configured client, with directory permission both granted and still
    /// requested. Returns its generation-scoped photo path.
    fn stage_google_photo(
        data_dir: &std::path::Path,
        person: &PersonId,
        bytes: &[u8],
    ) -> std::path::PathBuf {
        use broscribe_integrations::{AccountState, AccountStatus, account_dir};
        std::fs::write(
            broscribe_core::config::Config::path(data_dir),
            "[integration.google]\nclient_id = \"synthetic-client\"\nworkspace = true\n",
        )
        .unwrap();
        let account = account_dir(data_dir, IntegrationId::Google);
        std::fs::create_dir_all(&account).unwrap();
        let state = AccountState {
            generation: 3,
            status: AccountStatus::Active,
            client_id: Some("synthetic-client".into()),
            scopes: vec![broscribe_integrations::config::GOOGLE_DIRECTORY_READONLY.into()],
            ..Default::default()
        };
        std::fs::write(
            account.join("state.json"),
            serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();
        let path = account
            .join("photos")
            .join(state.generation.to_string())
            .join(format!("{person}.img"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn people_photo_outcome_and_cached_photos_for_display() {
        let outcome = parse_photo(&serde_json::json!({
            "person_id": "p-synthetic",
            "photos": [{"integration": "google", "path": "/synthetic/p.img"}],
            "errors": [{"integration": "microsoft-graph", "message": "access denied"}]
        }));
        assert_eq!(outcome.photo, Some(PathBuf::from("/synthetic/p.img")));
        assert_eq!(
            DirectoryMessage::photo(outcome).text_in(i18n::Locale::EnUs),
            "Photo updated. microsoft-graph: Access denied."
        );
        assert!(
            DirectoryMessage::photo(PhotoOutcome::default())
                .text_in(i18n::Locale::EnUs)
                .starts_with("The selected account")
        );
        let dir = tempfile::tempdir().unwrap();
        let with_photo = person();
        let without = Person::new(PersonId::random(), "Robin Example");
        stage_google_photo(dir.path(), &with_photo.id, b"\x89PNG\r\n\x1a\nsynthetic-1");
        let shown = cached_photos(dir.path(), [&with_photo.id, &without.id]);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[&with_photo.id].format, ImageFormat::Png);
        // Unknown bytes are not shown.
        assert!(photo_image(&dir.path().join("missing.img")).is_none());
        std::fs::write(dir.path().join("text.img"), b"synthetic").unwrap();
        assert!(photo_image(&dir.path().join("text.img")).is_none());
    }

    /// GPUI caches images by source: a refreshed photo at the same path must
    /// get a new source, and sign-out must drop what was shown.
    #[test]
    fn people_photo_source_follows_the_bytes_and_sign_out_clears_it() {
        use broscribe_platform::fakes::{FakeBrowserLauncher, FakeSecretStore};
        let dir = tempfile::tempdir().unwrap();
        let p = person();
        let path = stage_google_photo(dir.path(), &p.id, &[0xFF, 0xD8, 0xFF, 0xE0, 1]);
        let first = cached_photos(dir.path(), [&p.id]);
        let unchanged = cached_photos(dir.path(), [&p.id]);
        assert_eq!(first[&p.id].id(), unchanged[&p.id].id());
        assert!(dropped_photos(&first, &unchanged).is_empty());
        std::fs::write(&path, [0xFF, 0xD8, 0xFF, 0xE0, 2]).unwrap();
        let refreshed = cached_photos(dir.path(), [&p.id]);
        assert_ne!(first[&p.id].id(), refreshed[&p.id].id());
        let dropped = dropped_photos(&first, &refreshed);
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].id(), first[&p.id].id());
        broscribe_integrations::Integrations::new(
            dir.path(),
            broscribe_integrations::IntegrationsConfig::default(),
            Arc::new(FakeSecretStore::default()),
            Arc::new(FakeBrowserLauncher::default()),
            Arc::new(|_| {}),
        )
        .unwrap()
        .logout(IntegrationId::Google)
        .unwrap();
        let signed_out = cached_photos(dir.path(), [&p.id]);
        assert!(signed_out.is_empty());
        assert_eq!(dropped_photos(&refreshed, &signed_out).len(), 1);
    }

    /// `count` indexed people in ID and name order, saved in one batch: saving
    /// them one by one reads every earlier profile to pick each new hue.
    fn seed_people(lib: &Library, count: usize) -> Vec<PersonId> {
        let people: Vec<_> = (1..=count)
            .map(|i| {
                Person::new(
                    PersonId::parse(&format!("p-{i:06}")).unwrap(),
                    format!("Person {i:04} Example"),
                )
            })
            .collect();
        lib.write(|tx| {
            tx.save_people_batch_returning(&people.iter().map(|p| (p, "")).collect::<Vec<_>>())?;
            broscribe_core::index::Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();
        people.into_iter().map(|p| p.id).collect()
    }

    #[gpui::test]
    fn direct_navigation_past_eager_limit_loads_cached_avatar_and_survives_reload(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let paths = crate::test_support::test_paths(dir.path());
        let ids = seed_people(&lib, 70);
        let p65 = ids[64].clone();
        let p66 = ids[65].clone();
        // Stage identical photo bytes for p65 and p66 to cover both direct
        // navigation beyond EAGER_PHOTO_LIMIT and shared-asset eviction safety.
        let shared_png = b"\x89PNG\r\n\x1a\nshared-avatar";
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        stage_google_photo(&paths.data_dir, &p65, shared_png);
        stage_google_photo(&paths.data_dir, &p66, shared_png);

        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    paths,
                    Default::default(),
                    lib,
                    dir.path().join("unused-cli"),
                ),
                cx,
            )
        });
        cx.update(gpui::init);
        let window = cx.add_window(|window, cx| PeopleView::new(state, window, cx));
        // Navigate directly to person 65 BEFORE the initial async reload finishes.
        window
            .update(cx, |view, window, cx| {
                view.request_selection(p65.clone(), true, window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.people.len(), 70);
                assert!(
                    view.photos.contains_key(&p65),
                    "person 65 photo must load after direct navigation during initial reload"
                );
                assert!(
                    !view.photos.contains_key(&p66),
                    "person 66 must stay lazy until requested"
                );
                // Lazily load person 66 too, then reload and verify neither blinks away.
                view.ensure_photo_loaded(&p66, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert!(view.photos.contains_key(&p66));
                let shared = view.photos[&p65].clone();
                let mut remaining = view.photos.clone();
                remaining.remove(&p65);
                assert!(
                    photo_asset_still_referenced(&remaining, &shared),
                    "evicting one person must keep shared GPUI image asset alive for p66"
                );
                remaining.remove(&p66);
                assert!(!photo_asset_still_referenced(&remaining, &shared));
                view.reload(cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert!(view.photos.contains_key(&p65));
                assert!(view.photos.contains_key(&p66));
                // Eviction order after reload keeps selected at the back
                // (most recent), after older resident entries.
                assert_eq!(view.photos_order.back(), Some(&p65));
                assert_eq!(view.photos_order.front(), Some(&p66));
            })
            .unwrap();
    }

    #[gpui::test]
    fn saturated_avatar_cache_preserves_resident_avatars_across_reload(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let paths = crate::test_support::test_paths(dir.path());
        let total = EAGER_PHOTO_LIMIT + MAX_CACHED_PHOTOS;
        let ids = seed_people(&lib, total);
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let png = b"\x89PNG\r\n\x1a\nsaturated-avatar";
        // Stage photos ONLY for the 256 people past EAGER_PHOTO_LIMIT (rows 0..63 have none).
        let resident = &ids[EAGER_PHOTO_LIMIT..];
        assert_eq!(resident.len(), MAX_CACHED_PHOTOS);
        let first = stage_google_photo(&paths.data_dir, &resident[0], png);
        for id in &resident[1..] {
            std::fs::write(first.with_file_name(format!("{id}.img")), png).unwrap();
        }
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    paths,
                    Default::default(),
                    lib,
                    dir.path().join("unused-cli"),
                ),
                cx,
            )
        });
        cx.update(gpui::init);
        let window = cx.add_window(|window, cx| PeopleView::new(state, window, cx));
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert!(view.photos.is_empty());
                for id in resident {
                    view.ensure_photo_loaded(id, cx);
                }
            })
            .unwrap();
        cx.run_until_parked();
        let order_before = window
            .update(cx, |view, _, cx| {
                assert_eq!(view.photos.len(), MAX_CACHED_PHOTOS);
                let order = view.photos_order.clone();
                view.reload(cx);
                order
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert_eq!(
                    view.photos.len(),
                    MAX_CACHED_PHOTOS,
                    "saturated resident avatars must not be displaced by photo-less eager rows on reload"
                );
                assert_eq!(
                    view.photos_order, order_before,
                    "reload must preserve oldest-to-newest eviction order"
                );
            })
            .unwrap();
    }

    #[test]
    fn people_directory_search_waits_for_link_and_photo_requests() {
        let mut pane = DirectoryPane::default();
        let first = pane.start_search().unwrap();
        pane.searching = false;
        let link = pane.start_link(0).unwrap();
        assert_eq!(link, first);
        // Search while linking: refused, the link keeps its generation and state.
        assert_eq!(pane.start_search(), None);
        assert_eq!((pane.generation, pane.linking), (link, Some(0)));
        assert!(
            pane.message
                .as_ref()
                .unwrap()
                .text_in(i18n::Locale::EnUs)
                .contains("Wait")
        );
        assert_eq!(pane.start_photo(), None);
        pane.linking = None;
        let photo = pane.start_photo().unwrap();
        assert_eq!(pane.start_search(), None);
        assert_eq!(pane.start_link(1), None);
        assert_eq!((pane.generation, pane.photo_busy), (photo, true));
        pane.photo_busy = false;
        assert!(pane.start_search().unwrap() > photo);
        // Another person invalidates everything in flight.
        pane.start_photo().unwrap();
        pane.reset();
        assert!(!pane.busy() && !pane.searching);
    }

    #[gpui::test]
    fn save_completion_leaves_another_persons_editor_alone(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let a = person();
        let b = Person::new(PersonId::random(), "Bea Example");
        lib.write(|tx| {
            tx.save_person(&a)?;
            tx.save_person(&b)
        })
        .unwrap();
        let paths = crate::test_support::test_paths(dir.path());
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    paths,
                    Default::default(),
                    lib,
                    dir.path().join("unused-cli"),
                ),
                cx,
            )
        });
        cx.update(gpui::init);
        let window = cx.add_window(|window, cx| PeopleView::new(state, window, cx));
        window
            .update(cx, |view, _, cx| view.select(a.id.clone(), cx))
            .unwrap();
        cx.run_until_parked();
        let a_editor = window
            .update(cx, |view, window, cx| {
                view.start_edit(window, cx);
                view.editor.as_ref().unwrap().generation
            })
            .unwrap();
        // A's save is in flight; the user moves on to B and starts editing.
        window
            .update(cx, |view, _, cx| view.select(b.id.clone(), cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, window, cx| {
                view.start_edit(window, cx);
                let editor = view.editor.as_ref().unwrap();
                editor
                    .name
                    .update(cx, |input, cx| input.set_value("Bea Unsaved", window, cx));
                view.finish_save(&a.id, a_editor, person_label(&a), Ok(None), cx);
                let editor = view.editor.as_ref().expect("B's editor stays open");
                assert_eq!(editor.name.read(cx).value().as_ref(), "Bea Unsaved");
                assert!(view.message.is_none());
                view.finish_save(
                    &a.id,
                    a_editor,
                    person_label(&a),
                    Err(SaveRefusal::Failed(CliError::new(
                        "exit",
                        "synthetic failure",
                    ))),
                    cx,
                );
                assert!(view.editor.as_ref().unwrap().error.is_none());
                // B's own save completes normally.
                let b_editor = view.editor.as_ref().unwrap().generation;
                view.finish_save(&b.id, b_editor, person_label(&b), Ok(None), cx);
                assert!(view.editor.is_none());
                assert!(view.message.as_ref().unwrap().text(cx) == format!("Saved {}.", b.name));
            })
            .unwrap();
    }

    fn people_window(
        dir: &Path,
        lib: Library,
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<AppState>, gpui::WindowHandle<PeopleView>) {
        let paths = crate::test_support::test_paths(dir);
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    paths,
                    Default::default(),
                    lib,
                    dir.join("unused-cli"),
                ),
                cx,
            )
        });
        cx.update(gpui::init);
        let window = cx.add_window({
            let state = state.clone();
            |window, cx| PeopleView::new(state, window, cx)
        });
        (state, window)
    }

    #[gpui::test]
    fn people_draw_one_title_with_or_without_a_selected_person(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let (_state, window) = people_window(dir.path(), lib.clone(), cx);
        cx.update_window(window.into(), |_, window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx).assert_title("people-list-heading");
        })
        .unwrap();

        let person = Person::new(PersonId::random(), "Synthetic Person");
        lib.write(|tx| tx.save_person(&person)).unwrap();
        window
            .update(cx, |view, _, cx| {
                view.detail = Some(load_detail(&lib, &person.id, i18n::Locale::EnUs).unwrap());
                view.selected = Some(person.id);
                view.single_detail = true;
                cx.notify();
            })
            .unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.assert_title("person-name");
            tree.assert_heading("person-meetings-heading", 2);
            tree.assert_heading("person-samples-heading", 2);
        })
        .unwrap();
    }

    #[gpui::test]
    fn a_meeting_sample_uses_the_meetings_local_date_regardless_of_stored_offset(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let (_state, window) = people_window(dir.path(), lib, cx);
        window
            .update(cx, |view, _, cx| {
                let at = DateTime::parse_from_rfc3339("2026-01-01T23:30:00Z").unwrap();
                let other = DateTime::parse_from_rfc3339("2026-01-02T01:30:00+02:00").unwrap();
                let expected =
                    crate::ui::format::spoken_local_date_in(crate::i18n::Locale::EnUs, &at);
                let mut sample = VoiceSample {
                    id: "synthetic-sample".into(),
                    kind: VoiceprintKind::Confirmation,
                    strength: Strength::Confirmed,
                    device: None,
                    meeting_id: None,
                    meeting_title: Some("Synthetic meeting".into()),
                    meeting_date: Some(at),
                    clip: None,
                    outlier: None,
                    removable: true,
                };
                let synthetic_person = PersonId::parse("p-000001").unwrap();
                let read = |sample: &VoiceSample| {
                    let element = view
                        .sample_row(0, &synthetic_person, sample, None, cx)
                        .into_element();
                    assert_eq!(gpui::Element::a11y_role(&element), Some(Role::ListItem));
                    let mut node = gpui::accesskit::Node::new(Role::ListItem);
                    gpui::Element::write_a11y_info(&element, &mut node);
                    node.label()
                        .expect("sample's visible description")
                        .to_owned()
                };
                let first = read(&sample);
                sample.meeting_date = Some(other);
                assert_eq!(read(&sample), first);
                assert!(first.contains(&expected), "{first}");
                assert!(
                    first.contains("Synthetic meeting") && first.contains("Named by you"),
                    "{first}"
                );
            })
            .unwrap();
    }

    #[test]
    fn editor_spec_keeps_changes_made_elsewhere_and_refuses_the_same_field() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let p = person();
        lib.write(|tx| tx.save_person(&p)).unwrap();
        let baseline = ops::person_state(&lib, &p.id).unwrap();
        // Elsewhere (another window, the CLI): a new email, company and notes.
        let elsewhere = PersonEditSpec {
            add_emails: vec!["lima@example.org".into()],
            company: Some("Other Co".into()),
            notes: Some("theirs".into()),
            ..PersonEditSpec::default()
        };
        ops::with_index(&lib, |tx, index| {
            ops::edit_person(tx, index, &p.id, &elsewhere)
        })
        .unwrap();
        let now = ops::person_state(&lib, &p.id).unwrap();
        assert_eq!(
            changed_fields(&baseline.revision, &now.revision),
            vec![
                PersonField::Emails,
                PersonField::Company,
                PersonField::Notes
            ]
        );
        // A conflicting change to company prevents the entire edit.
        let both = PersonForm {
            name: "Ana L. Lima".into(),
            aliases: "Ana".into(),
            emails: "ana@example.org".into(),
            company: "Example Co".into(),
            role: "Designer".into(),
            notes: String::new(),
        };
        let spec = edit_spec(&baseline, &both).unwrap();
        let refused = ops::with_index(&lib, |tx, index| ops::edit_person(tx, index, &p.id, &spec))
            .unwrap_err();
        assert_eq!(refused.code(), "stale_person");
        assert_eq!(ops::person_state(&lib, &p.id).unwrap(), now);
        // Updating the name and role keeps the changes made elsewhere.
        let rename = PersonForm {
            company: String::new(),
            ..both
        };
        let spec = edit_spec(&baseline, &rename).unwrap();
        assert!(spec.notes.is_none() && spec.remove_emails.is_empty());
        let saved =
            ops::with_index(&lib, |tx, index| ops::edit_person(tx, index, &p.id, &spec)).unwrap();
        assert!(saved.undo_id.is_some());
        let after = ops::person_state(&lib, &p.id).unwrap();
        assert_eq!(after.person.name, "Ana L. Lima");
        assert_eq!(after.person.company.as_deref(), Some("Other Co"));
        assert_eq!(after.person.role.as_deref(), Some("Designer"));
        assert!(after.person.emails.contains(&"lima@example.org".to_owned()));
        assert_eq!(after.notes.trim_end(), "theirs");
        ops::with_index(&lib, |tx, index| {
            ops::undo_person_edit(tx, index, &p.id, saved.undo_id.as_deref().unwrap())
        })
        .unwrap();
        assert_eq!(
            ops::person_state(&lib, &p.id).unwrap().revision,
            now.revision
        );
        assert!(
            conflict_message(&[PersonField::Company], crate::i18n::Locale::PtBr)
                .contains("empresa")
        );
    }

    #[gpui::test]
    fn reload_while_editing_keeps_baseline_and_draft(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let a = person();
        lib.write(|tx| tx.save_person(&a)).unwrap();
        // As saved: with the hue the library assigned.
        let a = lib.load_person(&a.id).unwrap();
        let (_state, window) = people_window(dir.path(), lib.clone(), cx);
        window
            .update(cx, |view, _, cx| view.select(a.id.clone(), cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, window, cx| {
                view.start_edit(window, cx);
                let editor = view.editor.as_ref().unwrap();
                editor
                    .aliases
                    .update(cx, |input, cx| input.set_value("Ana, Aninha", window, cx));
            })
            .unwrap();
        // Someone else renames Ana and adds an email while the editor is open.
        let mut elsewhere = a.clone();
        elsewhere.name = "Ana Souza".into();
        elsewhere.emails.push("souza@example.org".into());
        lib.write(|tx| tx.save_person(&elsewhere)).unwrap();
        window.update(cx, |view, _, cx| view.reload(cx)).unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, window, cx| {
                assert_eq!(view.detail().unwrap().person.name, "Ana Souza");
                let editor = view.editor.as_ref().expect("the editor stays open");
                assert_eq!(
                    editor.baseline.as_ref().unwrap().person,
                    a,
                    "the baseline never moves"
                );
                assert_eq!(
                    editor.external,
                    vec![PersonField::Name, PersonField::Emails]
                );
                assert_eq!(editor.aliases.read(cx).value().as_ref(), "Ana, Aninha");
                assert_eq!(editor.name.read(cx).value().as_ref(), "Ana Lima");
                // A late reply of an older read never rebinds the editor.
                let stale = view.detail_generation - 1;
                view.finish_detail(&a.id, stale, Err(Error::NotFound("gone".into())), cx);
                assert!(view.editor.is_some() && view.selected.as_ref() == Some(&a.id));
                // A current deletion must also dismiss any guard owned by this editor.
                view.return_to_list(ListReturn::Back, window, cx);
                assert!(view.pending_selection.is_some());
                view.finish_detail(
                    &a.id,
                    view.detail_generation,
                    Err(Error::NotFound("gone".into())),
                    cx,
                );
                assert!(view.editor.is_none() && view.pending_selection.is_none());
                assert!(!view.single_detail && !view.single_forward);
            })
            .unwrap();
    }

    /// WRT-08: a failed list read is an Alert with its cause in words, and
    /// a real Try again beside it reloads the list.
    #[gpui::test]
    fn a_failed_people_list_is_an_alert_with_try_again(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let a = person();
        lib.write(|tx| tx.save_person(&a)).unwrap();
        std::fs::create_dir_all(Index::path(lib.root()).parent().unwrap()).unwrap();
        std::fs::write(Index::path(lib.root()), b"not a database").unwrap();
        let (state, window) = people_window(dir.path(), lib.clone(), cx);
        state.update(cx, |s, cx| {
            s.set_local_jobs_allowed(false, cx);
            s.navigate(Route::people(), cx);
        });
        let view = window
            .update(cx, |view, _, cx| {
                view.reload(cx);
                cx.entity()
            })
            .unwrap();
        cx.run_until_parked();
        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.refresh().unwrap();
        let named = vcx
            .update_window(window.into(), |_, window, cx| {
                view.update(cx, |view, cx| {
                    crate::ui::spoken_log::while_building(|| Render::render(view, window, cx)).1
                })
            })
            .unwrap();
        let (_, role, text) = named
            .iter()
            .find(|(id, ..)| id == "people-list-error")
            .expect("the failure is a node");
        assert_eq!(*role, Role::Alert);
        assert!(
            text.starts_with("Couldn't load people. ") && text.ends_with(" Try again."),
            "{text}"
        );
        assert!(!text.contains("lib") && !text.contains("schema"), "{text}");

        // The index is repaired (gone: a new library); Try again reloads.
        std::fs::remove_file(Index::path(lib.root())).unwrap();
        let before = view.read_with(&vcx, |view, _| view.list_generation);
        let retry = vcx
            .debug_bounds("people-list-retry")
            .expect("Try again is beside the Alert");
        vcx.simulate_click(retry.center(), gpui::Modifiers::none());
        vcx.run_until_parked();
        view.read_with(&vcx, |view, _| {
            assert_eq!(view.list_generation, before + 1, "Try again reloads");
            assert!(view.list_error.is_none());
        });
    }

    /// The retained view reads nothing while another route shows: a change
    /// (watcher or window activation) only marks it stale, and showing
    /// People again reloads once, keeping the selection and the draft.
    #[gpui::test]
    fn hidden_people_reload_once_when_shown_again(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let a = person();
        lib.write(|tx| tx.save_person(&a)).unwrap();
        let (state, window) = people_window(dir.path(), lib.clone(), cx);
        // No queue worker child: only the view's own reads are counted.
        state.update(cx, |s, cx| {
            s.set_local_jobs_allowed(false, cx);
            s.navigate(Route::people(), cx);
        });
        window
            .update(cx, |view, _, cx| view.select(a.id.clone(), cx))
            .unwrap();
        cx.run_until_parked();
        let loaded = window
            .update(cx, |view, window, cx| {
                view.start_edit(window, cx);
                let editor = view.editor.as_ref().unwrap();
                editor
                    .aliases
                    .update(cx, |input, cx| input.set_value("Ana, Aninha", window, cx));
                view.list_generation
            })
            .unwrap();
        state.update(cx, |s, cx| s.navigate(Route::Meetings, cx));
        let mut elsewhere = a.clone();
        elsewhere.name = "Ana Souza".into();
        lib.write(|tx| tx.save_person(&elsewhere)).unwrap();
        state.update(cx, |s, cx| {
            s.library_changed(
                &crate::watch::Changes {
                    people: true,
                    ..Default::default()
                },
                cx,
            );
            s.refresh_all(cx);
        });
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert_eq!(view.list_generation, loaded, "no read while hidden");
                assert_eq!(view.detail().unwrap().person.name, "Ana Lima");
            })
            .unwrap();
        state.update(cx, |s, cx| s.navigate(Route::people(), cx));
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.list_generation, loaded + 1, "one reload on return");
                assert_eq!(view.detail().unwrap().person.name, "Ana Souza");
                assert_eq!(view.selected.as_ref(), Some(&a.id));
                let editor = view.editor.as_ref().expect("the editor stays open");
                assert_eq!(editor.aliases.read(cx).value().as_ref(), "Ana, Aninha");
                assert_eq!(editor.external, vec![PersonField::Name]);
            })
            .unwrap();
    }

    /// The directory query (a name or email) reaches the actual lookup
    /// child only on stdin, never in its argv.
    #[gpui::test]
    fn directory_query_travels_only_on_stdin(cx: &mut gpui::TestAppContext) {
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let p = person();
        lib.write(|tx| tx.save_person(&p)).unwrap();
        let args_log = Arc::new(Mutex::new(Vec::<String>::new()));
        let stdin_bytes = Arc::new(Mutex::new(Vec::<u8>::new()));
        let args_for_cli = Arc::clone(&args_log);
        let stdin_for_cli = Arc::clone(&stdin_bytes);
        let root = lib.root().to_owned();
        let paths = crate::test_support::test_paths(dir.path());
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(
                    paths,
                    Default::default(),
                    lib,
                    move |req, _| {
                        let words = req.words();
                        if words.first().map(AsRef::as_ref) != Some("people")
                            || words.get(1).map(AsRef::as_ref) != Some("lookup")
                        {
                            return Ok(serde_json::json!({}));
                        }
                        args_for_cli.lock().unwrap().push(req.full_joined());
                        *stdin_for_cli.lock().unwrap() = req.stdin.unwrap_or_default().to_vec();
                        Ok(serde_json::json!({"results": [], "errors": []}))
                    },
                ),
                cx,
            )
        });
        cx.update(gpui::init);
        let window = cx.add_window(|window, cx| PeopleView::new(state, window, cx));
        let query = "synthetic-marker <synthetic-marker@example.org>";
        window
            .update(cx, |view, window, cx| {
                view.select(p.id.clone(), cx);
                view.directory_input
                    .update(cx, |input, cx| input.set_value(query, window, cx));
                view.search_directory(cx);
            })
            .unwrap();
        cx.run_until_parked();
        let args = args_log.lock().unwrap().join("\n");
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            [format!(
                "--library {} --json people lookup --query-stdin",
                root.display()
            )]
        );
        assert!(!args.contains("synthetic-marker"), "{args}");
        let sent: serde_json::Value = serde_json::from_slice(&stdin_bytes.lock().unwrap()).unwrap();
        assert_eq!(sent, serde_json::json!({ "query": query }));
        window
            .update(cx, |view, _, _| {
                assert!(!view.directory.searching);
                assert_eq!(
                    view.directory
                        .message
                        .as_ref()
                        .unwrap()
                        .text_in(i18n::Locale::EnUs),
                    "No directory matches."
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn forget_dialogs_keep_their_identity_and_restore_their_openers(cx: &mut gpui::TestAppContext) {
        use crate::ui::kit::dialog_gate::{Expected, cancel_both_ways, click};

        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let person = person();
        lib.write(|tx| tx.save_person(&person)).unwrap();
        let (state, _) = people_window(dir.path(), lib, cx);
        let mut entity = None;
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|cx| PeopleView::new(state, window, cx));
            view.update(cx, |view, cx| view.select(person.id.clone(), cx));
            entity = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        let view = entity.unwrap();
        cx.run_until_parked();
        let vcx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        for (id, title, action, lines) in [
            (
                "person-forget-voice",
                format!("Forget {}'s voice?", person.name),
                "Forget voice",
                vec![
                    (
                        "forget-goes-speaker-data",
                        format!("The voice data of speakers named {}", person.name),
                    ),
                    (
                        "forget-changes-recognition",
                        format!(
                            "BroScribe stops recognizing or suggesting {} until you name them in a meeting again.",
                            person.name
                        ),
                    ),
                    (
                        "forget-stays-speaker-names",
                        format!("The name on every speaker already named {}", person.name),
                    ),
                ],
            ),
            (
                "person-forget",
                format!("Forget {}?", person.name),
                "Forget person",
                vec![
                    (
                        "forget-goes-person",
                        format!("{} and their notes", person.name),
                    ),
                    (
                        "forget-changes-attendance",
                        format!("{} leaves participant lists", person.name),
                    ),
                    (
                        "forget-manual-actions",
                        "Manual actions assigned to this person stay without an owner.".to_owned(),
                    ),
                    (
                        "forget-stays-meetings",
                        "The meetings, their transcripts and recordings are left in place"
                            .to_owned(),
                    ),
                ],
            ),
        ] {
            let lines: Vec<_> = lines
                .iter()
                .map(|(id, words)| (*id, words.as_str()))
                .collect();
            assert!(kit::tab_to(vcx, action));
            cancel_both_ways(
                vcx,
                id,
                Expected {
                    title: &title,
                    cancel_id: "forget-confirm-cancel",
                    action_id: "forget-confirm-yes",
                    action,
                    lines: &lines,
                    headings: &["What goes", "What changes", "What stays"],
                },
                |vcx| click(vcx, id, Role::Button),
            );
            assert!(view.read_with(vcx, |view, _| view.confirm.is_none()
                && view.forgetting.is_empty()));
        }
    }

    #[gpui::test]
    fn a_pending_forget_keeps_its_confirmation_open(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let person = person();
        lib.write(|tx| tx.save_person(&person)).unwrap();
        let (state, _) = people_window(dir.path(), lib, cx);
        let mut person_view = None;
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|cx| PeopleView::new(state, window, cx));
            person_view = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        let view = person_view.unwrap();
        view.update(cx, |view, cx| view.select(person.id.clone(), cx));
        cx.update_window(window.into(), |_, win, cx| win.draw(cx).clear(cx))
            .unwrap();
        cx.run_until_parked();
        cx.update_window(window.into(), |_, win, cx| {
            view.update(cx, |view, cx| {
                view.ask_forget(ForgetKind::Voice, win, cx);
                // A library reload disables the action. Its disclosure must still
                // follow the language even if the detail is temporarily absent.
                view.detail_loading = true;
                cx.notify();
            });
            i18n::apply_locale(i18n::Locale::FrFr, cx);
            let tree = crate::ui::a11y_tree::draw_and_read(win, cx);
            let title = i18n::fmt(
                Key::PeopleStateForgetNamedVoice,
                &[("name", &person.name)],
                cx,
            );
            assert!(tree.read(tree.find("forget-confirm-title")).1 == title);
            tree.find("forget-loading");
            view.update(cx, |view, cx| {
                view.detail_loading = false;
                view.forgetting.insert(person.id.clone());
                cx.notify();
            });
        })
        .unwrap();
        cx.simulate_keystrokes(window.into(), "escape");
        cx.update_window(window.into(), |_, win, cx| {
            view.update(cx, |view, cx| {
                view.start_edit(win, cx);
                view.ask_forget(ForgetKind::Person, win, cx);
                assert!(matches!(view.confirm, Some(ForgetKind::Voice)));
                assert!(view.editor.is_none());
            });
        })
        .unwrap();
    }

    #[gpui::test]
    fn r27_unfinished_forget_keeps_the_person_selected(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let person = person();
        ops::with_index(&lib, |tx, index| {
            tx.save_person(&person)?;
            index.upsert_person(tx, &person)
        })
        .unwrap();
        let hints = lib.root().join(".queue/j-00000000000000aa/hints.json");
        std::fs::create_dir_all(hints.parent().unwrap()).unwrap();
        std::fs::write(&hints, "{ torn").unwrap();
        let (_state, window) = people_window(dir.path(), lib.clone(), cx);
        window
            .update(cx, |view, _, cx| view.select(person.id.clone(), cx))
            .unwrap();
        cx.run_until_parked();

        let outcome = forget(&lib, dir.path(), &person.id, ForgetKind::Person).unwrap();
        assert!(!outcome.outcome.person_deleted);
        window
            .update(cx, |view, _, cx| {
                view.finish_forget(
                    &person.id,
                    person_label(&person),
                    ForgetKind::Person,
                    Ok(outcome),
                    cx,
                );
                assert_eq!(view.selected.as_ref(), Some(&person.id));
                assert!(view.people().iter().any(|row| row.summary.id == person.id));
                assert_eq!(view.message_kind, StatusKind::Attention);
                assert!(
                    view.message
                        .as_ref()
                        .unwrap()
                        .text(cx)
                        .contains("queued hints")
                );
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| assert_eq!(view.people().len(), 1))
            .unwrap();
    }

    #[gpui::test]
    fn forget_completion_leaves_another_persons_editor_alone(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let a = person();
        let b = Person::new(PersonId::random(), "Bea Example");
        lib.write(|tx| {
            tx.save_person(&a)?;
            tx.save_person(&b)
        })
        .unwrap();
        let (_state, window) = people_window(dir.path(), lib.clone(), cx);
        window
            .update(cx, |view, _, cx| {
                view.select(a.id.clone(), cx);
            })
            .unwrap();
        cx.run_until_parked();
        // A's forget is running; the user moves on to B and starts editing.
        window
            .update(cx, |view, _, cx| {
                view.forgetting.insert(a.id.clone());
                view.select(b.id.clone(), cx);
            })
            .unwrap();
        cx.run_until_parked();
        let outcome = forget(&lib, dir.path(), &a.id, ForgetKind::Person).unwrap();
        window
            .update(cx, |view, window, cx| {
                view.start_edit(window, cx);
                let editor = view.editor.as_ref().unwrap();
                editor
                    .name
                    .update(cx, |input, cx| input.set_value("Bea Draft", window, cx));
                view.finish_forget(&a.id, person_label(&a), ForgetKind::Person, Ok(outcome), cx);
                assert_eq!(view.selected.as_ref(), Some(&b.id));
                assert_eq!(view.detail().unwrap().person.id, b.id);
                let editor = view.editor.as_ref().expect("B's editor stays open");
                assert_eq!(editor.name.read(cx).value().as_ref(), "Bea Draft");
                assert!(view.forgetting.is_empty());
                assert!(view.message.as_ref().unwrap().text(cx).contains("Ana Lima"));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                let editor = view.editor.as_ref().expect("the reload keeps B's draft");
                assert_eq!(editor.name.read(cx).value().as_ref(), "Bea Draft");
                assert!(view.people().iter().all(|row| row.summary.id != a.id));
            })
            .unwrap();
    }

    /// Releasing a view releases only what it still holds: its playing
    /// sample stops, a newer owner's sample keeps playing, and a preparation
    /// it started is cancelled. GPUI releases a dropped view when it next
    /// flushes its effects (`cx.update`).
    #[gpui::test]
    fn releasing_the_view_stops_its_sample(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = state_with(dir.path(), FakeAudioPlayer::new(60.0), cx);
        let person = PersonId::random();
        let wav = state.read_with(cx, |s, _| {
            s.library()
                .person_dir(&person)
                .join(ENROLLMENT_DIR)
                .join("sha.wav")
        });
        std::fs::create_dir_all(wav.parent().unwrap()).unwrap();
        std::fs::write(&wav, b"synthetic").unwrap();
        let clip = Clip {
            source: ClipSource::Enrollment {
                person_id: person,
                sha256: "sha".into(),
            },
            start_s: 1.0,
            end_s: 30.0,
        };
        let playing = |cx: &mut gpui::TestAppContext| {
            state.update(cx, |state, _| state.player_mut().unwrap().is_playing())
        };
        let start = |cx: &mut gpui::TestAppContext| {
            let view = cx.new(|_| Samples {
                playback: SamplePlayback::default(),
            });
            view.update(cx, |view, cx| {
                view.playback
                    .play("long".into(), clip.clone(), &state, cx, samples_of)
            });
            cx.run_until_parked();
            view
        };

        // The view holding the player stops it.
        let view = start(cx);
        assert!(playing(cx));
        drop(view);
        cx.update(|_| {});
        assert!(!playing(cx), "the released view's sample stopped");

        // A view another view took the player from leaves it playing.
        let older = start(cx);
        let newer = start(cx);
        assert!(newer.read_with(cx, |v, _| v.playback.is_playing("long")));
        drop(older);
        cx.update(|_| {});
        assert!(playing(cx), "the newer owner's sample keeps playing");

        // A view released while the player prepares its file cancels that
        // preparation and stops the player it took over.
        let preparing = cx.new(|_| Samples {
            playback: SamplePlayback::default(),
        });
        let cancel = preparing.update(cx, |view, cx| {
            // Starting installs the release hook; the file is then found
            // and the player prepares it, as `play` does once located.
            view.playback
                .play("pending".into(), clip.clone(), &state, cx, samples_of);
            let generation = view.playback.generation;
            let (owner, preparation) = state.update(cx, |s, _| {
                let owner = s.claim_player();
                (owner, s.player_owned(owner).unwrap().prepare(&wav).unwrap())
            });
            let cancel = preparation.cancel_handle();
            let pending = PendingStart {
                owner,
                start_s: 1.0,
                end_s: 30.0,
                cache: None,
                retry: None,
            };
            run_preparation(
                &mut view.playback,
                &state,
                generation,
                preparation,
                pending,
                cx,
                samples_of,
            );
            cancel
        });
        drop(preparing);
        cx.update(|_| {});
        assert!(cancel.is_cancelled(), "the preparation was cancelled");
        assert!(!playing(cx), "the released owner stopped the player");
        cx.run_until_parked();
        assert!(!playing(cx), "the cancelled preparation never plays");
    }

    struct Samples {
        playback: SamplePlayback,
    }

    fn samples_of(view: &mut Samples) -> &mut SamplePlayback {
        &mut view.playback
    }

    fn state_with(
        dir: &Path,
        player: FakeAudioPlayer,
        cx: &mut gpui::TestAppContext,
    ) -> Entity<AppState> {
        let lib = Library::open(dir.join("lib")).unwrap();
        let paths = crate::test_support::test_paths(dir);
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    paths,
                    Default::default(),
                    lib,
                    dir.join("unused-cli"),
                ),
                cx,
            )
        });
        state.update(cx, |state, _| state.set_player(Box::new(player)));
        state
    }

    /// Claims the player and prepares `path` as the app does, running the
    /// probe here.
    fn prepared(
        state: &Entity<AppState>,
        path: &Path,
        cx: &mut Context<Samples>,
    ) -> (u64, Result<PreparedPlayback>) {
        let (owner, prep) = state.update(cx, |s, _| {
            let owner = s.claim_player();
            (owner, s.player_owned(owner).unwrap().prepare(path).unwrap())
        });
        (owner, prep.run())
    }

    #[gpui::test]
    fn a_superseded_preparation_never_plays(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = state_with(dir.path(), FakeAudioPlayer::new(60.0), cx);
        let view = cx.new(|_| Samples {
            playback: SamplePlayback::default(),
        });
        let wav = dir.path().join("synthetic.wav");
        view.update(cx, |view, cx| {
            // The probe answers (off the UI loop in the app) …
            let (owner, prepared) = prepared(&state, &wav, cx);
            assert!(prepared.is_ok());
            // … but a newer request was made meanwhile.
            let _newer = state.update(cx, |s, _| {
                s.player_owned(owner).unwrap().prepare(&wav).unwrap()
            });
            view.playback.active = Some("old".into());
            view.playback.owner = Some(owner);
            let generation = view.playback.generation;
            let pending = PendingStart {
                owner,
                start_s: 1.0,
                end_s: 2.0,
                cache: None,
                retry: None,
            };
            start_prepared(view, &state, generation, pending, prepared, cx, samples_of);
            assert_eq!(view.playback.active(), None);
            assert!(
                view.playback.status_of("old").is_none(),
                "superseded is silent"
            );
        });
        state.update(cx, |state, _| {
            assert!(!state.player_mut().unwrap().is_playing())
        });
    }

    #[gpui::test]
    fn af_library_samples_refuse_a_cache_replaced_at_player_open(cx: &mut gpui::TestAppContext) {
        use broscribe_core::ledger::{Kind, Owner, Store};
        use broscribe_core::schema::{Handling, Recording, RecordingState};
        use broscribe_pipeline::worker::wav_16k_bytes;

        for fallback in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (state, lib, fixture) =
                crate::views::person_picker::fixtures::state(cx, dir.path());
            let mut meeting = lib.load_meeting(&fixture.meeting).unwrap();
            let name = if fallback { "audio.m4a" } else { "audio.ogg" };
            let original = lib.meeting_dir(&meeting.id).unwrap().join(name);
            std::fs::write(&original, b"synthetic").unwrap();
            let sha256 = "ab".repeat(32);
            meeting.recording = Some(Recording {
                path: name.into(),
                state: RecordingState::Available,
                handling: Handling::Copy,
                original_path: None,
                sha256: sha256.clone(),
                source_sha256: None,
                sources: Vec::new(),
                bytes: 9,
                retention_override: None,
                delete_after: None,
            });
            lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
            let cache_dir = state.read_with(cx, |state, _| state.paths().cache_dir.clone());
            let cache = broscribe_core::ops::playback_cache_path(&cache_dir, &sha256);
            std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
            std::fs::write(&cache, wav_16k_bytes(&[0.0; 4]).unwrap()).unwrap();
            Store::cache(&cache_dir, lib.root())
                .record(
                    &Owner::Meeting(meeting.id.clone()),
                    &cache,
                    Kind::PlaybackCache,
                )
                .unwrap();
            let replacement = wav_16k_bytes(&[0.5; 7]).unwrap();
            let other = cache.with_extension("replacement.wav");
            std::fs::write(&other, &replacement).unwrap();

            let mut player = FakeAudioPlayer::new(60.0);
            player.needs_cache = vec![original];
            player.before_open = Some(Box::new({
                let cache = cache.clone();
                move || std::fs::rename(other, cache).unwrap()
            }));
            state.update(cx, |state, _| state.set_player(Box::new(player)));
            let view = cx.new(|_| Samples {
                playback: SamplePlayback::default(),
            });
            view.update(cx, |view, cx| {
                let clip = Clip {
                    source: ClipSource::Meeting {
                        meeting_id: meeting.id,
                        sha256: Some(sha256),
                    },
                    start_s: 1.0,
                    end_s: 2.0,
                };
                view.playback
                    .play("sample".into(), clip, &state, cx, samples_of);
            });
            cx.run_until_parked();
            assert_eq!(std::fs::read(&cache).unwrap(), replacement);
            view.read_with(cx, |view, cx| {
                assert!(!view.playback.is_playing("sample"), "fallback={fallback}");
                assert!(
                    view.playback
                        .status_of("sample")
                        .unwrap()
                        .text(cx)
                        .contains("Play the sample again")
                );
            });
        }
    }

    #[gpui::test]
    fn a_file_the_player_cannot_play_whole_plays_from_the_cache(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("recording.m4a");
        let mut player = FakeAudioPlayer::new(60.0);
        player.needs_cache = vec![original.clone()];
        let state = state_with(dir.path(), player, cx);
        let meeting_id = MeetingId::random();
        let sha256 = "cd".repeat(32);
        let cache_dir = state.read_with(cx, |state, _| state.paths().cache_dir.clone());
        let cached = ops::playback_cache_path(&cache_dir, &sha256);
        std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
        std::fs::write(
            &cached,
            broscribe_pipeline::worker::wav_16k_bytes(&[0.0; 4]).unwrap(),
        )
        .unwrap();
        let store = state.read_with(cx, |state, _| {
            broscribe_core::ledger::Store::cache(&cache_dir, state.library().root())
        });
        store
            .record(
                &broscribe_core::ledger::Owner::Meeting(meeting_id.clone()),
                &cached,
                broscribe_core::ledger::Kind::PlaybackCache,
            )
            .unwrap();
        let view = cx.new(|_| Samples {
            playback: SamplePlayback::default(),
        });
        let clip = Clip {
            source: ClipSource::Meeting {
                meeting_id: meeting_id.clone(),
                sha256: None,
            },
            start_s: 1.0,
            end_s: 2.0,
        };
        let files = |cache: Option<PlaybackCache>| ClipFiles::Found {
            audio: original.clone(),
            cache,
            mix_required: false,
        };
        let start = |view: &mut Samples, files: ClipFiles, cx: &mut Context<Samples>| {
            let (owner, prepared) = prepared(&state, &original, cx);
            assert_eq!(prepared.as_ref().unwrap_err().code(), PLAYBACK_NEEDS_CACHE);
            view.playback.active = Some("k".into());
            view.playback.status = Some(SampleStatus::Loading);
            view.playback.owner = Some(owner);
            let generation = view.playback.generation;
            let pending = PendingStart {
                owner,
                start_s: 1.0,
                end_s: 2.0,
                cache: None,
                retry: Some((files, clip.clone())),
            };
            start_prepared(view, &state, generation, pending, prepared, cx, samples_of);
        };
        // With the playable cache present, the cache plays the same range.
        let with_cache = files(Some(PlaybackCache {
            path: cached.clone(),
            exists: true,
            meeting_id,
            sha256,
        }));
        view.update(cx, |view, cx| {
            start(view, with_cache, cx);
            assert!(matches!(
                view.playback.status_of("k"),
                Some(SampleStatus::Loading)
            ));
            assert!(!view.playback.is_playing("k"));
        });
        cx.run_until_parked();
        view.update(cx, |view, _| {
            assert!(view.playback.is_playing("k"));
            assert!(view.playback.status_of("k").is_none());
        });
        state.update(cx, |state, _| {
            assert_eq!(
                state.player_mut().unwrap().poll(),
                PlayerState::Playing { position_s: 1.0 }
            )
        });
        // A file without a cache (an enrollment passage) says so.
        view.update(cx, |view, cx| {
            view.playback.stop(&state, cx);
            start(view, files(None), cx);
            assert!(matches!(
                view.playback.status_of("k"),
                Some(SampleStatus::Unavailable(Key::PeopleStateUnsupported))
            ));
        });
    }
}
