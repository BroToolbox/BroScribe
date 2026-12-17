//! Speaker review pieces shared by the review queue and the meeting's
//! Speakers tab (design §4 "Review queue").
//!
//! Samples: a speaker's candidate clips come from [`ops::sample_clips`] in
//! rank order (longest first). "Play sample" plays the current clip (the
//! longest until the user steps); while a speaker has more than one clip,
//! "Previous" / "Next" step through them in rank order ("Sample 2 of 5") and
//! play the clip they reach; the line being played shows under the row so it
//! can be read while heard. Playback goes through the view's
//! [`SamplePlayback`], so starting another speaker's sample stops the current
//! one; the [`SampleCursor`] remembers which speaker's clip is current.
//!
//! "Can't tell": [`set_review_dismissed`] dismisses a speaker from review
//! (or restores it) through `ops::dismiss_review` / `ops::restore_review`,
//! which check the meeting is done and idle and the speaker fence under the
//! library lock. The view offers Undo for [`UNDO_WINDOW`] afterwards.

use crate::i18n::{self, Key, Locale};
use crate::ui::kit::{self, StatusKind, button};
use std::time::Duration;

use crate::ui::format::{format_clock, spoken_position_in};
use crate::ui::kit::Button;
use broscribe_core::index::Index;
use broscribe_core::ops::{self, DismissOutcome, SampleClip, SpeakerFence};
use broscribe_core::schema::Meeting;
use broscribe_core::{Library, MeetingId, Result, SpeakerId, WriteTx};
use chrono::{DateTime, FixedOffset};
use gpui::base::TestTextExt as _;
use gpui::component::button::ButtonVariants as _;
use gpui::component::{ActiveTheme as _, Disableable as _, Sizable as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    Action, AnyElement, Context, Div, ElementId, InteractiveElement as _, IntoElement,
    ParentElement as _, Role, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _,
    Window, div,
};

use crate::ui::Spoken as _;
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::views::people::{Clip, ClipSource, LOADING, SamplePlayback};

/// How long "Dismissed — Undo" stays offered after "Can't tell" (well under
/// the retention grace, `retention::DISMISS_GRACE`).
pub const UNDO_WINDOW: Duration = Duration::from_secs(10);

// ---- samples (pure, tested) ----

/// The speaker whose samples were last played and the clip that is current
/// for them: its position in their [`ops::sample_clips`] and its range, so a
/// reload that changes the candidates can find it again
/// ([`Self::reconcile`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SampleCursor {
    current: Option<Current>,
}

#[derive(Clone, Debug, PartialEq)]
struct Current {
    key: SharedString,
    ix: usize,
    start: f64,
    end: f64,
}

impl SampleCursor {
    /// Whether `key`'s samples are the current ones.
    pub fn is_current(&self, key: &str) -> bool {
        self.current_key().is_some_and(|k| k.as_ref() == key)
    }

    /// The speaker whose samples are current, if any.
    pub fn current_key(&self) -> Option<&SharedString> {
        self.current.as_ref().map(|c| &c.key)
    }

    /// The current clip of `key` among `len` clips: the one last played or
    /// stepped to, else the longest (0).
    pub fn index(&self, key: &str, len: usize) -> usize {
        match &self.current {
            Some(c) if c.key.as_ref() == key && c.ix < len => c.ix,
            _ => 0,
        }
    }

    fn set(&mut self, key: &SharedString, ix: usize, clips: &[SampleClip]) -> Option<usize> {
        let clip = clips.get(ix)?;
        self.current = Some(Current {
            key: key.clone(),
            ix,
            start: clip.start,
            end: clip.end,
        });
        Some(ix)
    }

    /// Makes `key` current at its current clip, which "Play sample" plays;
    /// `None` without clips.
    pub fn select(&mut self, key: &SharedString, clips: &[SampleClip]) -> Option<usize> {
        self.set(key, self.index(key, clips.len()), clips)
    }

    /// Steps `key` to the next (or previous) clip in rank order, wrapping
    /// around; `None` without clips.
    pub fn step(
        &mut self,
        key: &SharedString,
        clips: &[SampleClip],
        forward: bool,
    ) -> Option<usize> {
        let len = clips.len();
        if len == 0 {
            return None;
        }
        let ix = self.index(key, len);
        let ix = if forward {
            (ix + 1) % len
        } else {
            (ix + len - 1) % len
        };
        self.set(key, ix, clips)
    }

    /// After a reload: `clips` are the current speaker's candidates now
    /// (`None`: the speaker is gone). Re-points the cursor to its clip
    /// wherever it moved and returns `true`; when the clip is no longer a
    /// candidate, forgets it and returns `false` (the caller stops its
    /// playback). `true` without a current speaker.
    pub fn reconcile(&mut self, clips: Option<&[SampleClip]>) -> bool {
        let Some(current) = &mut self.current else {
            return true;
        };
        match clips.and_then(|clips| {
            clips
                .iter()
                .position(|c| c.start == current.start && c.end == current.end)
        }) {
            Some(ix) => {
                current.ix = ix;
                true
            }
            None => {
                self.current = None;
                false
            }
        }
    }
}

/// "Sample 2 of 5" (no position for a single clip).
pub fn sample_position(ix: usize, len: usize, locale: Locale) -> String {
    if len <= 1 {
        i18n::t_in(locale, Key::ReviewSampleSingle).to_owned()
    } else {
        sample_number_in(ix, len, locale)
    }
}

/// [`sample_position`] with "· longest" on the first clip of several.
pub fn sample_label(ix: usize, len: usize, locale: Locale) -> String {
    if ix == 0 && len > 1 {
        format!(
            "{} · {}",
            sample_position(ix, len, locale),
            i18n::t_in(locale, Key::ReviewSampleLongest)
        )
    } else {
        sample_position(ix, len, locale)
    }
}

/// The line shown under the row while `clip` is current:
/// `Sample 2 of 5 · 1:05 Voice 3: text`.
pub fn sample_line_text(
    ix: usize,
    len: usize,
    speaker: &str,
    clip: &SampleClip,
    locale: Locale,
) -> String {
    let position = sample_label(ix, len, locale);
    let time = format_clock(clip.start);
    match clip.text.trim() {
        "" => format!("{position} · {time} {speaker}"),
        text => format!("{position} · {time} {speaker}: {text}"),
    }
}

/// "Sample 2 of 5 of Voice 3: text", for assistive technology.
pub fn sample_aria(
    ix: usize,
    len: usize,
    speaker: &str,
    clip: &SampleClip,
    locale: Locale,
) -> String {
    let position = sample_position(ix, len, locale);
    let time = spoken_position_in(locale, clip.start);
    let spoken = i18n::fmt_in(
        locale,
        Key::ReviewSampleDescription,
        &[("sample", &position), ("speaker", speaker), ("time", &time)],
    );
    match clip.text.trim() {
        "" => spoken,
        text => format!("{spoken}: {text}"),
    }
}

/// The playable range of `clip` in the recording `source`.
pub fn clip_of(source: &ClipSource, clip: &SampleClip) -> Clip {
    Clip {
        source: source.clone(),
        start_s: clip.start,
        end_s: clip.end,
    }
}

// ---- samples (rendering) ----

/// One speaker's samples as a row shows them.
pub struct SampleControls<'a> {
    /// The row's sample key in the view's [`SamplePlayback`].
    pub key: &'a SharedString,
    /// The speaker as the row names it ("Voice 3", "Ana").
    pub speaker: &'a str,
    pub clips: &'a [SampleClip],
    /// The recording can be played (else "Play sample" is disabled).
    pub playable: bool,
    pub tab_stop: bool,
    pub keyboard: Option<SampleKeyboard<'a>>,
}

pub struct SampleKeyboard<'a> {
    pub actions: [&'a dyn Action; 3],
    pub context: &'static str,
}

pub(crate) struct SampleButtons {
    pub play: Button,
    pub navigation: Vec<Button>,
}

#[derive(Clone, Copy)]
pub(crate) enum SamplePresentation {
    Compact,
    Player(gpui::Rems),
}

pub(crate) fn sample_number(index: usize, total: usize, cx: &gpui::App) -> String {
    sample_number_in(index, total, i18n::locale(cx))
}
fn sample_number_in(index: usize, total: usize, locale: Locale) -> String {
    i18n::fmt_in(
        locale,
        Key::ReviewSample,
        &[
            ("i", &(index + 1).to_string()),
            ("total", &total.to_string()),
        ],
    )
}

impl SampleControls<'_> {
    /// Play/Stop and stable Previous/Next buttons for speakers with multiple clips.
    pub fn buttons<V: 'static>(
        &self,
        id: impl Into<ElementId>,
        cursor: &SampleCursor,
        playback: &SamplePlayback,
        cx: &Context<V>,
        on_play: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
        on_step: impl Fn(&mut V, bool, &mut Window, &mut Context<V>) + Clone + 'static,
    ) -> Stateful<Div> {
        let speaker = self.speaker;
        let len = self.clips.len();
        let ix = cursor.index(self.key, len);
        let SampleButtons { play, navigation } =
            self.sample_buttons(cursor, playback, None, cx, (on_play, on_step));
        div()
            .id(id)
            .role(Role::Group)
            .aria_label(i18n::fmt(Key::ReviewSamples, &[("label", speaker)], cx))
            .flex()
            .flex_wrap()
            .min_w_0()
            .max_w_full()
            .gap(kit::SPACE_1)
            .items_center()
            .child(play)
            .children(navigation)
            .when(len > 1, |group| {
                group.child(
                    crate::ui::text_line(
                        format!("sample-position-{}", self.key),
                        Role::Status,
                        i18n::fmt(
                            Key::ReviewSampleAt,
                            &[("i", &(ix + 1).to_string()), ("total", &len.to_string())],
                            cx,
                        ),
                    )
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground),
                )
            })
            .when(!self.playable, |group| {
                group.child(
                    crate::ui::text_line(
                        format!("sample-unavailable-{}", self.key),
                        Role::Label,
                        i18n::t(Key::ReviewNoAudio, cx),
                    )
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground),
                )
            })
    }

    pub(crate) fn sample_buttons<V: 'static>(
        &self,
        cursor: &SampleCursor,
        playback: &SamplePlayback,
        presentation: Option<SamplePresentation>,
        cx: &Context<V>,
        (on_play, on_step): (
            impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
            impl Fn(&mut V, bool, &mut Window, &mut Context<V>) + Clone + 'static,
        ),
    ) -> SampleButtons {
        let speaker = self.speaker;
        let play_id = format!("sample-play-{}", self.key);
        let len = self.clips.len();
        let playing = playback.is_playing(self.key) || playback.is_pending(self.key);
        let reason = if self.playable {
            i18n::fmt(Key::ReviewNoStretch, &[("speaker", speaker)], cx)
        } else {
            i18n::t(Key::ReviewNoAudio, cx).to_owned()
        };
        let play_description = |to: usize| {
            let clip = &self.clips[to];
            let label = i18n::fmt(
                Key::ReviewPlayClip,
                &[
                    ("sample", &sample_number(to, len, cx)),
                    ("speaker", speaker),
                    (
                        "time",
                        &crate::ui::format::spoken_position_in(i18n::locale(cx), clip.start),
                    ),
                ],
                cx,
            );
            match clip.text.trim() {
                "" => label,
                text => format!("{label}: {text}"),
            }
        };
        let enabled = playing || (self.playable && len > 0);
        let ix = cursor.index(self.key, len);
        let decorate = |button: Button, action: usize, description: String| {
            let button = button.small().ghost().tab_stop(self.tab_stop);
            let Some(keyboard) = self.keyboard.as_ref() else {
                return button.tooltip(description);
            };
            let action = keyboard.actions[action];
            button.tooltip_with_action(description, action, Some(keyboard.context))
        };
        let play_text = |button: Button, text| match presentation {
            Some(SamplePresentation::Player(_)) => button,
            Some(SamplePresentation::Compact) => button.child(
                div()
                    .text_role(TextRole::Caption)
                    .child(text)
                    .test_text(text),
            ),
            None => button.label(text),
        };
        let play = if enabled {
            let (text, description, icon) = if playing {
                (
                    i18n::t(Key::ReviewStop, cx),
                    i18n::fmt(Key::ReviewStopHelp, &[("speaker", speaker)], cx),
                    crate::ui::icons::STOP,
                )
            } else {
                let description = match self.clips.get(ix) {
                    Some(_) if len > 1 => play_description(ix),
                    _ => i18n::fmt(Key::ReviewPlayHelp, &[("speaker", speaker)], cx),
                };
                (
                    i18n::t(Key::ReviewPlay, cx),
                    description,
                    crate::ui::icons::PLAY,
                )
            };
            decorate(
                play_text(button(play_id, "", true, cx, on_play), text)
                    .icon(icon)
                    .accessibility_label(format!("{text} · {speaker}")),
                0,
                description,
            )
        } else {
            play_text(Button::new(play_id), i18n::t(Key::ReviewPlay, cx))
                .icon(crate::ui::icons::PLAY)
                .accessibility_label(format!("{} · {speaker}", i18n::t(Key::ReviewPlay, cx)))
                .tooltip(reason.clone())
                .small()
                .ghost()
                .disabled(true)
                .tab_stop(self.tab_stop)
        };
        let play = play.when_some(presentation, |play, presentation| match presentation {
            SamplePresentation::Compact => play,
            SamplePresentation::Player(size) => gpui::Styled::rounded_full(play.outline())
                .flex_none()
                .size(size)
                .border_color(cx.theme().input)
                .when(playing, |play| {
                    play.bg(cx.theme().list_active)
                        .border_color(cx.theme().primary)
                }),
        });
        let mut navigation = Vec::new();
        if len > 1 {
            let step_description = |to: usize| {
                if enabled {
                    play_description(to)
                } else {
                    reason.clone()
                }
            };
            let back = on_step.clone();
            let nav_text = |label| if presentation.is_some() { "" } else { label };
            navigation.extend([
                decorate(
                    button(
                        format!("sample-previous-{}", self.key),
                        nav_text(i18n::t(Key::ReviewSamplePrevious, cx)),
                        enabled,
                        cx,
                        move |this: &mut V, window, cx| back(this, false, window, cx),
                    )
                    .icon(gpui::assets::IconName::ChevronLeft)
                    .accessibility_label(format!(
                        "{} · {speaker}",
                        i18n::t(Key::ShortcutsLabelPreviousSample, cx)
                    )),
                    1,
                    step_description((ix + len - 1) % len),
                ),
                decorate(
                    button(
                        format!("sample-next-{}", self.key),
                        nav_text(i18n::t(Key::ReviewSampleNext, cx)),
                        enabled,
                        cx,
                        move |this: &mut V, window, cx| on_step(this, true, window, cx),
                    )
                    .icon(gpui::assets::IconName::ChevronRight)
                    .accessibility_label(format!(
                        "{} · {speaker}",
                        i18n::t(Key::ShortcutsLabelNextSample, cx)
                    )),
                    2,
                    step_description((ix + 1) % len),
                ),
            ]);
        }
        SampleButtons { play, navigation }
    }

    /// Compact caption for the visible clip, including before the first play.
    /// The longer transcript excerpt from `line` can stay with the sample
    /// after playback begins.
    pub(crate) fn clip_caption(&self, cursor: &SampleCursor, cx: &gpui::App) -> Option<String> {
        let len = self.clips.len();
        let ix = cursor.index(self.key, len);
        let clip = self.clips.get(ix)?;
        Some(i18n::fmt(
            Key::ReviewClipCaption,
            &[
                ("sample", &sample_number(ix, len, cx)),
                ("duration", &format_clock(clip.end - clip.start)),
                ("time", &format_clock(clip.start)),
            ],
            cx,
        ))
    }

    /// The current start or playback result belongs to this sample's row.
    pub fn status(
        &self,
        id: impl Into<ElementId>,
        playback: &SamplePlayback,
        cx: &gpui::App,
    ) -> Option<Stateful<Div>> {
        let text = playback.status_of(self.key)?;
        let (kind, words) = if text == LOADING {
            (StatusKind::Pending, i18n::t(Key::ReviewSampleLoading, cx))
        } else {
            (StatusKind::Failed, text)
        };
        Some(kit::status_line(id, kind, words.to_owned(), cx))
    }

    /// The text of the current clip, muted under the row, once this speaker's
    /// samples are current.
    pub fn line<V: 'static>(
        &self,
        id: impl Into<ElementId>,
        cursor: &SampleCursor,
        cx: &Context<V>,
    ) -> Option<AnyElement> {
        let (text, aria) = self.current_line(cursor, i18n::locale(cx))?;
        Some(
            div()
                .id(id)
                .spoken(Role::Status, aria)
                .text_role(TextRole::Caption)
                .text_color(cx.theme().muted_foreground)
                .child(text)
                .into_any_element(),
        )
    }

    /// The text [`Self::line`] shows and its accessible label, once this
    /// speaker's samples are current.
    pub fn current_line(&self, cursor: &SampleCursor, locale: Locale) -> Option<(String, String)> {
        if !cursor.is_current(self.key) {
            return None;
        }
        let len = self.clips.len();
        let ix = cursor.index(self.key, len);
        let clip = self.clips.get(ix)?;
        Some((
            sample_line_text(ix, len, self.speaker, clip, locale),
            sample_aria(ix, len, self.speaker, clip, locale),
        ))
    }
}

// ---- known-voice comparison ----

/// "Play {name}'s voice" / "Stop" button for comparing a person's known voice.
pub fn reference_voice_button<V: 'static>(
    id: impl Into<ElementId>,
    key: &str,
    name: &str,
    variant: kit::ActionVariant,
    playback: &SamplePlayback,
    cx: &Context<V>,
    on_click: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> Button {
    let active = playback.is_playing(key) || playback.is_pending(key);
    let label = i18n::fmt(Key::ReviewReference, &[("name", name)], cx);
    kit::design_button(
        id,
        if active {
            i18n::t(Key::ReviewStop, cx).to_owned()
        } else {
            label.clone()
        },
        kit::ActionStyle {
            size: kit::ActionSize::Small,
            variant,
            ..Default::default()
        },
        cx,
        on_click,
    )
    .accessibility_label(if active {
        i18n::fmt(Key::ReviewStopReference, &[("name", name)], cx)
    } else {
        i18n::fmt(Key::ReviewReferenceDescription, &[("label", &label)], cx)
    })
}

/// Pending or failed playback status line for `key`, if any.
pub fn playback_status_line(
    id: impl Into<ElementId>,
    key: &str,
    playback: &SamplePlayback,
    cx: &gpui::App,
) -> Option<Stateful<Div>> {
    let status = playback.status_of(key)?;
    let kind = if playback.is_pending(key) {
        StatusKind::Pending
    } else {
        StatusKind::Failed
    };
    let words = if status == LOADING {
        i18n::t(Key::ReviewSampleLoading, cx)
    } else {
        status
    };
    Some(kit::status_line(id, kind, words.to_owned(), cx))
}

// ---- "Can't tell" ----

/// Saved per-member dismissal timestamps of a shown speaker group.
pub type DismissalTimes = Vec<(SpeakerId, Option<DateTime<FixedOffset>>)>;

/// Snapshots each member's dismissal timestamp for the group shown as `speaker`.
pub fn group_dismissal_times(meeting: &Meeting, speaker: SpeakerId) -> DismissalTimes {
    let shown = ops::effective_speaker(meeting, speaker);
    meeting
        .speakers
        .iter()
        .filter(|member| ops::effective_speaker(meeting, member.id) == shown)
        .map(|member| (member.id, member.review_dismissed_at))
        .collect()
}

/// A fenced dismissal write applied by [`apply_review_dismissal`].
pub enum ReviewDismissal<'a> {
    Dismiss,
    Restore,
    Replay(&'a [(SpeakerId, Option<DateTime<FixedOffset>>)]),
}

/// Applies a dismissal change inside an open library write transaction,
/// checking the speaker fence and optional speaker revision first.
/// Returns the meeting loaded before the write and the dismissal outcome.
pub fn apply_review_dismissal(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    speaker: SpeakerId,
    fence: &SpeakerFence,
    revision: Option<&str>,
    op: ReviewDismissal<'_>,
) -> Result<(Meeting, DismissOutcome)> {
    let before = tx.load_meeting(meeting_id)?;
    if let Some(revision) = revision {
        // The fence first: its refusal names a regrouping or reanalysis.
        ops::check_speaker_fence(&before, fence)?;
        ops::check_speaker_revision(&before, speaker, revision)?;
    }
    let outcome = match op {
        ReviewDismissal::Dismiss => ops::dismiss_review(tx, index, meeting_id, speaker, fence),
        ReviewDismissal::Restore => ops::restore_review(tx, index, meeting_id, speaker, fence),
        ReviewDismissal::Replay(members) => {
            ops::restore_review_dismissals(tx, index, meeting_id, speaker, fence, members)
        }
    }?;
    Ok((before, outcome))
}

/// Dismisses `speaker` (any id of its group) from review without naming it
/// (`dismissed`), or restores it to the queue; refused when the meeting is
/// not done and idle, its speakers changed since `fence` was read, or the
/// speaker changed since `revision` (`ops::speaker_revision`) was read.
pub fn set_review_dismissed(
    lib: &Library,
    meeting_id: &MeetingId,
    speaker: SpeakerId,
    fence: &SpeakerFence,
    revision: Option<&str>,
    dismissed: bool,
) -> Result<DismissOutcome> {
    ops::with_index(lib, |tx, index| {
        apply_review_dismissal(
            tx,
            index,
            meeting_id,
            speaker,
            fence,
            revision,
            if dismissed {
                ReviewDismissal::Dismiss
            } else {
                ReviewDismissal::Restore
            },
        )
        .map(|(_, outcome)| outcome)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(start: f64, text: &str) -> SampleClip {
        SampleClip {
            start,
            end: start + 2.0,
            text: text.into(),
        }
    }

    #[gpui::test]
    fn sample_controls_keep_visible_names_and_describe_the_clip_or_disabled_reason(
        cx: &mut gpui::TestAppContext,
    ) {
        struct Samples;

        impl gpui::Render for Samples {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let clips = [clip(0., "Beginning"), clip(4., "Continuation")];
                div()
                    .flex()
                    .flex_col()
                    .children([("available", true), ("unavailable", false)].map(
                        |(key, playable)| {
                            SampleControls {
                                key: &key.into(),
                                speaker: "Synthetic voice",
                                clips: &clips,
                                playable,
                                tab_stop: true,
                                keyboard: None,
                            }
                            .buttons(
                                key,
                                &SampleCursor::default(),
                                &SamplePlayback::default(),
                                cx,
                                |_, _, _| {},
                                |_, _, _, _| {},
                            )
                        },
                    ))
            }
        }

        cx.update(crate::ui::theme::init);
        let (_, visual) = cx.add_window_view(|_, _| Samples);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        for (id, label, description) in [
            ("sample-play-available", "Play sample", "Beginning"),
            ("sample-previous-available", "Previous", "Continuation"),
            ("sample-next-available", "Next", "Continuation"),
            (
                "sample-play-unavailable",
                "Play sample",
                "No recording to play",
            ),
        ] {
            let button = tree.assert_button_label(id, label);
            assert!(button.name.ends_with("Synthetic voice"), "{button:?}");
            assert!(button.description.contains(description), "{button:?}");
        }
    }

    #[test]
    fn the_cursor_steps_through_one_speakers_clips() {
        let (a, b): (SharedString, SharedString) = ("a".into(), "b".into());
        let three: Vec<SampleClip> = (0..3).map(|n| clip(f64::from(n) * 10.0, "x")).collect();
        let four: Vec<SampleClip> = (0..4).map(|n| clip(f64::from(n) * 10.0, "y")).collect();
        let mut cursor = SampleCursor::default();
        assert_eq!(cursor.select(&a, &[]), None);
        assert!(!cursor.is_current(&a));
        assert_eq!(cursor.select(&a, &three), Some(0));
        assert_eq!(cursor.step(&a, &three, true), Some(1));
        assert_eq!(cursor.step(&a, &three, true), Some(2));
        assert_eq!(cursor.step(&a, &three, true), Some(0), "wraps around");
        assert_eq!(cursor.step(&a, &three, false), Some(2));
        // Play again keeps the clip stepped to.
        assert_eq!(cursor.select(&a, &three), Some(2));
        // Another speaker starts at their longest clip.
        assert_eq!(cursor.select(&b, &four), Some(0));
        assert!(cursor.is_current(&b) && !cursor.is_current(&a));
        assert_eq!(cursor.current_key(), Some(&b));
        assert_eq!(cursor.index(&a, 3), 0);
    }

    #[test]
    fn a_reload_follows_the_current_clip_or_forgets_it() {
        let key: SharedString = "a".into();
        let clips: Vec<SampleClip> = (0..4).map(|n| clip(f64::from(n) * 10.0, "x")).collect();
        let mut cursor = SampleCursor::default();
        assert!(cursor.reconcile(None), "nothing current: nothing to do");
        cursor.select(&key, &clips);
        assert_eq!(cursor.step(&key, &clips, true), Some(1));
        // Moved: an earlier candidate left; the cursor follows its clip.
        let moved = vec![clips[1].clone(), clips[2].clone(), clips[3].clone()];
        assert!(cursor.reconcile(Some(&moved)));
        assert_eq!(cursor.index(&key, moved.len()), 0);
        assert_eq!(cursor.step(&key, &moved, true), Some(1));
        assert_eq!(moved[1].start, 20.0);
        // Removed: the cursor forgets it; the next play starts at the longest.
        let removed = vec![clips[0].clone(), clips[3].clone()];
        assert!(!cursor.reconcile(Some(&removed)));
        assert!(!cursor.is_current(&key));
        assert_eq!(cursor.index(&key, removed.len()), 0);
        // The speaker is gone.
        cursor.select(&key, &removed);
        assert!(!cursor.reconcile(None));
        assert_eq!(cursor.current_key(), None);
    }

    #[test]
    fn labels_name_the_position_and_the_line() {
        assert_eq!(sample_label(0, 5, Locale::EnUs), "Sample 1 of 5 · longest");
        assert_eq!(sample_label(1, 5, Locale::EnUs), "Sample 2 of 5");
        assert_eq!(sample_label(0, 1, Locale::EnUs), "Sample");
        let c = clip(65.0, " Shall we start? ");
        assert_eq!(
            sample_line_text(1, 5, "Voice 3", &c, Locale::EnUs),
            "Sample 2 of 5 · 1:05 Voice 3: Shall we start?"
        );
        assert_eq!(
            sample_aria(1, 5, "Voice 3", &c, Locale::EnUs),
            "Sample 2 of 5 of Voice 3 at 1 minute 5 seconds: Shall we start?"
        );
    }
}
