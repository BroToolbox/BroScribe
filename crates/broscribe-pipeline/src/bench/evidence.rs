//! Ephemeral hypotheses. No embeddings, no second transcript on disk.
//! Speaker IDs belong to one analysis, so each word points to its raw ID
//! and both independently computed views map from that same namespace.

use crate::Turn;
use broscribe_core::config::Thresholds;
use broscribe_core::schema::{Assignment, AutoNameSource, GroupOrigin, Meeting};
use broscribe_core::{MeetingId, Result, SpeakerId, ops};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Evidence {
    pub sources: Vec<String>,
    pub tracks: BTreeMap<SpeakerId, String>,
    pub turns: Vec<Turn>,
    pub words: Vec<HypWord>,
    pub calibration: View,
    pub displayed: Option<View>,
    #[serde(default)]
    pub display_failed: bool,
    pub displayed_processing_s: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct HypWord {
    pub track: String,
    pub text: String,
    pub start: f64,
    pub end: f64,
    pub timing: Timing,
    pub speaker: Option<SpeakerId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(super) enum Timing {
    Measured,
    Estimated,
    Region,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct View {
    pub remap: BTreeMap<SpeakerId, SpeakerId>,
    pub named: BTreeMap<SpeakerId, String>,
    pub pending_names: usize,
    pub pending_merges: usize,
}

impl View {
    pub fn group(&self, speaker: SpeakerId) -> SpeakerId {
        self.remap.get(&speaker).copied().unwrap_or(speaker)
    }

    pub fn resolved(meeting: &Meeting, remap: BTreeMap<SpeakerId, SpeakerId>) -> Self {
        Self {
            remap,
            named: ops::effective_speakers(meeting)
                .filter_map(|s| Some((s.id, s.named_person()?.to_string())))
                .collect(),
            pending_names: ops::effective_speakers(meeting)
                .filter(|s| s.assignment == Assignment::Suggested)
                .count(),
            pending_merges: 0,
        }
    }
}

impl Evidence {
    pub fn raw(
        m: &Meeting,
        turns: Vec<Turn>,
        inferred_times: &crate::analyze::InferredTimes,
    ) -> Self {
        let mut words = Vec::new();
        for seg in &m.segments {
            let mut add = |text: &str, start, end, timing| {
                words.push(HypWord {
                    track: seg.track.clone(),
                    text: text.into(),
                    start,
                    end,
                    timing,
                    speaker: seg.speaker,
                })
            };
            if seg.words.is_empty() {
                add(&seg.text, seg.start, seg.end, Timing::Region);
            } else {
                let inferred = inferred_times.get(&seg.id);
                for (i, w) in seg.words.iter().enumerate() {
                    let timing = if w.end <= w.start || inferred.is_some_and(|flags| flags[i]) {
                        Timing::Estimated
                    } else {
                        Timing::Measured
                    };
                    add(&w.text, w.start, w.end, timing);
                }
            }
        }
        Self {
            tracks: m.speakers.iter().map(|s| (s.id, s.track.clone())).collect(),
            turns,
            words,
            ..Self::default()
        }
    }
}

/// A fresh analysis cannot replay edits in a previous speaker namespace or
/// apply sidecars without their publication transaction. Do not silently
/// substitute the engine's result for a displayed outcome in these cases.
pub(super) fn can_replay(env: &crate::Env<'_>, source: Option<&Meeting>) -> bool {
    source.is_none_or(|m| {
        m.import_kind.is_meeting()
            && m.segments.iter().all(|s| s.original_text.is_none())
            && m.live_attributions.is_empty()
            && m.utterance_people.is_empty()
            && m.not_same.is_empty()
            && m.pending_confirmations.is_empty()
            && m.speaker_forget_revisions.is_empty()
            && m.speaker_groups
                .iter()
                .all(|g| g.origin != GroupOrigin::User)
            && m.speakers.iter().all(|s| {
                s.assignment != Assignment::Confirmed
                    && !s.has_caption_hold()
                    && !matches!(
                        s.auto_source,
                        Some(AutoNameSource::Captions | AutoNameSource::UiActivity)
                    )
                    && !s.live_speaker_override
                    && s.live_promotion.is_none()
                    && s.live_suggestion_lines.is_none()
                    && s.review_dismissed_at.is_none()
                    && s.rejected_person_ids.is_empty()
                    && s.identity_conflict.is_none()
            })
            && matches!(ops::has_saved_captions(env.lib, &m.id), Ok(false))
    })
}

/// The fresh publication path without saved caption/activity or user
/// evidence. No writes, weak-sample sync, or cross-candidate state.
pub(super) fn display(
    m: &mut Meeting,
    model: &str,
    people: &ops::PeopleSamples,
    held_out: &[MeetingId],
    thresholds: Option<&Thresholds>,
    invitees: bool,
) -> Result<View> {
    crate::finish::resolve_identities_excluding(m, model, people, held_out, thresholds, invitees)?;
    ops::guard_automatic_names(m);
    let proven = BTreeMap::new();
    ops::apply_auto_groups(m, model, thresholds, &proven)?;
    // Fresh speakers have no user rejections to re-resolve.
    ops::guard_automatic_names(m);
    let groups = m
        .speakers
        .iter()
        .filter_map(|s| {
            let kept = ops::effective_speaker(m, s.id);
            (kept != s.id).then_some((s.id, kept))
        })
        .collect();
    let mut view = View::resolved(m, groups);
    view.pending_merges = ops::duplicate_suggestions(m, model, thresholds, &proven)?.len();
    Ok(view)
}

use super::metrics::{self, LabelledTurn, Metric};

/// Aggregate-only evidence for a single analysis. All references carry the
/// same historical collar and minimum-coverage rules at all three stages.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stages {
    pub raw: Stage,
    pub calibration: Stage,
    pub displayed: Option<Stage>,
    pub displayed_processing_s: Metric,
    pub reference_speakers_under_1s: Option<usize>,
    pub reference_turns_under_1s: Option<usize>,
    pub reference_turns_up_to_1_5s: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stage {
    pub groups: usize,
    pub named: usize,
    pub pending_names: usize,
    pub pending_merges: usize,
    pub der: Metric,
    pub der_no_collar: Metric,
    /// Distribution of group counts, in ascending order, without identities.
    pub clusters_per_speaker: Option<Vec<usize>>,
}

impl Evidence {
    pub fn stages(&self, reference: Option<&[LabelledTurn]>, region: (f64, f64)) -> Stages {
        let stage = |view: &View| {
            let groups = self
                .tracks
                .keys()
                .map(|&s| view.group(s))
                .collect::<std::collections::BTreeSet<_>>()
                .len();
            let turns: Vec<_> = self
                .turns
                .iter()
                .map(|t| LabelledTurn {
                    label: view.group(t.speaker).to_string(),
                    start: t.start,
                    end: t.end,
                })
                .collect();
            let der = |collar| {
                reference.map_or_else(
                    || Metric::unavailable("no reference turns"),
                    |r| metrics::diarization_errors(r, &turns, region, collar).der(),
                )
            };
            Stage {
                groups,
                named: view.named.len(),
                pending_names: view.pending_names,
                pending_merges: view.pending_merges,
                der: der(metrics::COLLAR_S),
                der_no_collar: der(0.0),
                clusters_per_speaker: reference.map(|r| {
                    let mut counts: Vec<_> = metrics::clusters_per_speaker(r, &turns, region)
                        .into_values()
                        .collect();
                    counts.sort_unstable();
                    counts
                }),
            }
        };
        let clipped = |t: &LabelledTurn| (t.start.max(region.0), t.end.min(region.1));
        let short = |within: fn(f64, f64) -> bool| {
            reference.map(|r| {
                r.iter()
                    .filter(|t| {
                        let (start, end) = clipped(t);
                        end > start && within(start, end)
                    })
                    .count()
            })
        };
        let raw = stage(&View::default());
        let reference_speakers_under_1s = reference.map(|r| {
            let mut speech = BTreeMap::<_, Vec<_>>::new();
            for t in r {
                let (start, end) = clipped(t);
                if end > start {
                    speech.entry(&t.label).or_default().push((start, end));
                }
            }
            // Round each reference union once to nanoseconds, independently
            // of hypothesis boundaries in the historical cluster metric.
            speech
                .values()
                .filter(|spans| (crate::ranges::total(spans) * 1e9).round() < 1e9)
                .count()
        });
        Stages {
            raw,
            calibration: stage(&self.calibration),
            displayed: self.displayed.as_ref().map(stage),
            displayed_processing_s: self.displayed_processing_s.map_or_else(
                || {
                    Metric::unavailable(if self.display_failed {
                        "publication simulation failed"
                    } else {
                        "cannot replay all publication evidence"
                    })
                },
                |s| Metric::value(s, 1.0, "excerpt"),
            ),
            reference_speakers_under_1s,
            // Decimal equality may round to either neighbor of the cutoff.
            reference_turns_under_1s: short(|a, b| b < (a + 1.0).next_down()),
            reference_turns_up_to_1_5s: short(|a, b| b <= (a + 1.5).next_up()),
        }
    }
}
