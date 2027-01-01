//! Review-queue decisions that are not identities (design §4, §6.4): the
//! voice samples a reviewer plays to decide, and "Can't tell" — dismissing
//! a speaker from review without naming or rejecting anyone.
//!
//! A dismissal is `Speaker::review_dismissed_at` in `meeting.json` and
//! nothing else: no rejection, voiceprint, assignment or suggestion
//! changes. A shown speaker (a group counts once) is dismissed only while
//! every one of its speakers carries the flag ([`review_dismissed`]), so
//! merging a pending speaker into a dismissed group brings the group back
//! to the queue and unmerging leaves each speaker's own flag.

use std::collections::{BTreeSet, HashMap};

use chrono::{DateTime, FixedOffset};
use serde::Serialize;

use super::grouping::dismissable_meeting;
use super::{
    REVIEW_SAMPLE_SEGMENTS, ReviewFiles, SpeakerFence, check_speaker_fence, effective_attribution,
    effective_speaker, effective_speakers, effective_talk_s, group_of, save_and_index,
    speaker_not_found,
};
use crate::index::Index;
use crate::intervals::IntervalIndex;
use crate::schema::{self, Assignment, Meeting, Segment};
use crate::{Error, Library, MeetingId, PersonId, Result, SpeakerId, WriteTx};

// ---- voice samples ----

/// Longest voice sample played for a speaker, in seconds.
pub const MAX_SAMPLE_S: f64 = 15.0;
/// Samples offered per speaker.
pub const MAX_SAMPLES: usize = 5;
/// Largest share of a (capped) sample other speakers may talk over before
/// the sample is left out.
const MAX_OVERLAP_SHARE: f64 = 0.3;

/// One line of a speaker played as a voice sample (seconds), with its text.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SampleClip {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

/// First transcript segment of a shown speaker, including grouped members.
pub fn first_speaker_segment(meeting: &Meeting, id: SpeakerId) -> Option<&Segment> {
    let shown = effective_speaker(meeting, id);
    meeting.segments.iter().find(|segment| {
        segment
            .speaker
            .is_some_and(|id| effective_speaker(meeting, id) == shown)
    })
}

/// Saved clean turns are in meeting time. A duration alone cannot locate one.
pub(super) fn diarized_sample_ranges(
    meeting: &Meeting,
    shown: SpeakerId,
) -> impl Iterator<Item = (f64, f64)> {
    meeting
        .speakers
        .iter()
        .filter(move |speaker| effective_speaker(meeting, speaker.id) == shown)
        .filter_map(|speaker| speaker.centroid.as_ref())
        .flat_map(|centroid| &centroid.ranges)
        .filter_map(|&[start, end]| {
            let (start, end) = (f64::from(start), f64::from(end));
            if !start.is_finite()
                || !end.is_finite()
                || start < 0.0
                || !meeting.duration_s.is_finite()
            {
                return None;
            }
            let end = end.min(meeting.duration_s).min(start + MAX_SAMPLE_S);
            (end > start).then_some((start, end))
        })
}

fn rank_samples((a, b): (f64, f64), (c, d): (f64, f64)) -> std::cmp::Ordering {
    (d - c).total_cmp(&(b - a)).then(a.total_cmp(&c))
}

/// The lines of the speaker shown as `shown` (a member ID means its group)
/// worth playing to recognise the voice, best first: the shown speaker's
/// segments (every group member's included) minus lines a line correction
/// attributes to someone else, each capped to [`MAX_SAMPLE_S`] from its
/// start; capped lines that other speech, including unassigned speech,
/// overlaps by more than 30 % are left out unless that leaves none. The
/// tracks play mixed, so overlap on any track counts. Longest first (ties:
/// earlier), at most [`MAX_SAMPLES`]. Length only ranks: a speaker with
/// only short lines still gets them. Without a transcript, use saved clean
/// diarization ranges as clips with empty text.
pub fn sample_clips(meeting: &Meeting, shown: SpeakerId) -> Vec<SampleClip> {
    MeetingSampleClips::new(meeting).sample_clips(shown)
}

/// Meeting-scoped projection of effective speaker IDs, line attribution, first
/// segments, and sorted speech intervals so multi-speaker callers (such as
/// building every speaker row of a meeting) compute attribution and interval
/// sorting once in O(N log N) instead of O(S * N log N).
pub struct MeetingSampleClips<'a> {
    meeting: &'a Meeting,
    effective_by_raw: HashMap<SpeakerId, SpeakerId>,
    first_segments: HashMap<SpeakerId, &'a Segment>,
    own_segments: HashMap<SpeakerId, Vec<&'a Segment>>,
    all_intervals: IntervalIndex<Option<SpeakerId>>,
}

impl<'a> MeetingSampleClips<'a> {
    pub fn new(meeting: &'a Meeting) -> Self {
        let mut effective_by_raw = HashMap::with_capacity(meeting.speakers.len());
        for group in &meeting.speaker_groups {
            for &member in &group.members {
                effective_by_raw.entry(member).or_insert(group.kept);
            }
        }
        let resolve = |id: SpeakerId| effective_by_raw.get(&id).copied().unwrap_or(id);

        let mut named_by_shown: HashMap<SpeakerId, Option<&crate::PersonId>> =
            HashMap::with_capacity(meeting.speakers.len());
        for s in &meeting.speakers {
            named_by_shown
                .entry(s.id)
                .or_insert_with(|| s.named_person());
        }

        let attribution = effective_attribution(meeting);
        let mut first_segments: HashMap<SpeakerId, &'a Segment> = HashMap::new();
        let mut own_segments: HashMap<SpeakerId, Vec<&'a Segment>> = HashMap::new();
        let clean_speech_count: usize = meeting.speakers.iter().map(|s| s.clean_speech.len()).sum();
        let mut all_intervals: Vec<(f64, f64, Option<SpeakerId>)> =
            Vec::with_capacity(meeting.segments.len() + clean_speech_count);

        for (segment, attr) in meeting.segments.iter().zip(&attribution) {
            let shown = segment.speaker.map(resolve);
            if let Some(shown_id) = shown {
                first_segments.entry(shown_id).or_insert(segment);
            }
            if segment.start.is_finite() && segment.end.is_finite() && segment.end > segment.start {
                all_intervals.push((segment.start, segment.end, shown));
                if let Some(shown_id) = shown
                    && segment.start >= 0.0
                    && let Some(&named) = named_by_shown.get(&shown_id)
                    && attr.line_person().is_none_or(|p| Some(p) == named)
                {
                    own_segments.entry(shown_id).or_default().push(segment);
                }
            }
        }

        for speaker in &meeting.speakers {
            let shown = Some(resolve(speaker.id));
            for &[a, b] in &speaker.clean_speech {
                if a.is_finite() && b.is_finite() && b > a {
                    all_intervals.push((a, b, shown));
                }
            }
        }

        Self {
            meeting,
            effective_by_raw,
            first_segments,
            own_segments,
            all_intervals: IntervalIndex::new(all_intervals),
        }
    }

    fn effective(&self, id: SpeakerId) -> SpeakerId {
        self.effective_by_raw.get(&id).copied().unwrap_or(id)
    }

    /// Equivalent to [`first_speaker_segment`], answered in O(1).
    pub fn first_segment(&self, id: SpeakerId) -> Option<&'a Segment> {
        self.first_segments.get(&self.effective(id)).copied()
    }

    /// Equivalent to [`sample_clips`], reusing the meeting-wide projection.
    pub fn sample_clips(&self, shown: SpeakerId) -> Vec<SampleClip> {
        self.clips_inner(shown, false)
    }

    /// Equivalent to [`clean_sample_clips`], reusing the meeting-wide projection.
    pub fn clean_sample_clips(&self, shown: SpeakerId) -> Vec<SampleClip> {
        self.clips_inner(shown, true)
    }

    /// Voices heard around a passage, closest first. Use the same ownership
    /// rule as samples so a corrected line cannot nominate its old speaker.
    pub fn nearby_speakers(
        &self,
        track: &str,
        start: f64,
        end: f64,
        context: f64,
    ) -> Vec<SpeakerId> {
        let mut voices = Vec::new();
        for (&speaker, lines) in &self.own_segments {
            let distance = lines
                .iter()
                .filter(|s| {
                    s.track == track && s.speech_overlap.is_empty() && !s.text.trim().is_empty()
                })
                .map(|s| (start - s.end).max(s.start - end).max(0.))
                .fold(f64::INFINITY, f64::min);
            if distance < context {
                voices.push((distance, speaker));
            }
        }
        voices.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        voices.into_iter().map(|(_, id)| id).collect()
    }

    /// An independent listening reference for a disputed passage. Playback
    /// mixes tracks, so require a clean diarized interval and no competing
    /// speech on any track. Never fall back to the passage itself.
    pub fn comparison_sample(&self, shown: SpeakerId, exclude: (f64, f64)) -> Option<(f64, f64)> {
        let shown = self.effective(shown);
        self.own_segments
            .get(&shown)?
            .iter()
            .filter_map(|s| {
                if !s.speech_overlap.is_empty() || s.text.trim().is_empty() {
                    return None;
                }
                let speaker = self.meeting.speaker(s.speaker?)?;
                let clean = &speaker.clean_speech;
                let first = clean.partition_point(|&[_, b]| b <= s.start);
                clean[first..]
                    .iter()
                    .take_while(|[a, _]| *a < s.end)
                    .filter_map(|&[from, to]| {
                        let start = s.start.max(from);
                        let end = s.end.min(to).min(start + MAX_SAMPLE_S);
                        (speaker.track == s.track
                            && end - start >= super::MIN_CLEAN_S
                            && (end <= exclude.0 || start >= exclude.1)
                            && self.covered_others(shown, start, end) == 0.)
                            .then_some((start, end))
                    })
                    .min_by(|&a, &b| rank_samples(a, b))
            })
            .min_by(|&a, &b| rank_samples(a, b))
    }

    fn clips_inner(&self, shown: SpeakerId, clean_only: bool) -> Vec<SampleClip> {
        let shown = self.effective(shown);
        if self.meeting.speaker(shown).is_none() {
            return Vec::new();
        }
        if !self.first_segments.contains_key(&shown) {
            if clean_only {
                return Vec::new();
            }
            let mut ranges: Vec<_> = diarized_sample_ranges(self.meeting, shown).collect();
            ranges.sort_by(|&a, &b| rank_samples(a, b));
            ranges.dedup();
            return ranges
                .into_iter()
                .take(MAX_SAMPLES)
                .map(|(start, end)| SampleClip {
                    start,
                    end,
                    text: String::new(),
                })
                .collect();
        }
        let own = self
            .own_segments
            .get(&shown)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let clear: Vec<&Segment> = own
            .iter()
            .copied()
            .filter(|s| {
                let (a, b) = capped(s);
                self.covered_others(shown, a, b) <= MAX_OVERLAP_SHARE * (b - a)
            })
            .collect();
        let mut picked = if clear.is_empty() && !clean_only {
            own.to_vec()
        } else {
            clear
        };
        picked.sort_by(|x, y| rank_samples(capped(x), capped(y)));
        picked.truncate(MAX_SAMPLES);
        picked
            .into_iter()
            .map(|s| {
                let (start, end) = capped(s);
                SampleClip {
                    start,
                    end,
                    text: s.text.clone(),
                }
            })
            .collect()
    }

    /// Exact union coverage of `[a, b]` by intervals belonging to any speaker
    /// other than `Some(shown)`.
    fn covered_others(&self, shown: SpeakerId, a: f64, b: f64) -> f64 {
        let mut total = 0.0_f64;
        let mut current: Option<(f64, f64)> = None;
        for &(c, d, owner) in self.all_intervals.touching(a, b) {
            if owner == Some(shown) || d <= a {
                continue;
            }
            match current {
                Some((sc, sd)) if c <= sd => current = Some((sc, sd.max(d))),
                Some((sc, sd)) => {
                    total += sd.min(b) - sc.max(a);
                    current = Some((c, d));
                }
                None => current = Some((c, d)),
            }
        }
        if let Some((sc, sd)) = current {
            total += sd.min(b) - sc.max(a);
        }
        total
    }
}

/// `segment`'s range cut to [`MAX_SAMPLE_S`] from its start.
fn capped(segment: &Segment) -> (f64, f64) {
    (segment.start, segment.end.min(segment.start + MAX_SAMPLE_S))
}

// ---- "Can't tell" ----

/// Every speaker of the group shown as `shown` (kept first), or `shown`.
pub(super) fn shown_group(meeting: &Meeting, shown: SpeakerId) -> Vec<SpeakerId> {
    group_of(meeting, shown).map_or_else(|| vec![shown], |g| g.speakers().collect())
}

/// When the speaker shown as `id` (a member ID means its group) was
/// dismissed from review: the latest flag of its speakers, `None` unless
/// every one of them carries it.
pub fn review_dismissed_at(meeting: &Meeting, id: SpeakerId) -> Option<DateTime<FixedOffset>> {
    let shown = effective_speaker(meeting, id);
    let mut latest: Option<DateTime<FixedOffset>> = None;
    for s in shown_group(meeting, shown) {
        let at = meeting.speaker(s)?.review_dismissed_at?;
        latest = Some(latest.map_or(at, |l| l.max(at)));
    }
    latest
}

/// Whether the speaker shown as `id` is dismissed from review ("Can't
/// tell"): its kept speaker and every member carry the flag. The one rule
/// the review queue, review counts, the Speakers tab, the CLI and MCP use.
pub fn review_dismissed(meeting: &Meeting, id: SpeakerId) -> bool {
    review_dismissed_at(meeting, id).is_some()
}

/// Result of [`dismiss_review`] and [`restore_review`].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DismissOutcome {
    pub meeting_id: MeetingId,
    /// The shown speaker (its group's kept speaker for a member ID).
    pub speaker_id: SpeakerId,
    /// The member ID the request named, when it was redirected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirected_from: Option<SpeakerId>,
    /// Every speaker of the shown group whose flag was written or cleared.
    pub speakers: Vec<SpeakerId>,
    /// Whether the speaker is dismissed now.
    pub dismissed: bool,
    /// Whether anything was written (both are idempotent).
    pub changed: bool,
}

/// "Can't tell": takes the speaker shown as `speaker_id` out of review
/// without any identity effect, flagging every speaker of its group (those
/// already flagged keep their time). Refused unless the meeting is `done`
/// and idle (`library_busy`; `invalid_input` when processing failed), and
/// fenced like naming (`speakers_reanalysed`, `speakers_regrouped`).
/// Retention is not applied here: the daemon's maintenance pass counts a
/// dismissal as settled once `retention::DISMISS_GRACE` has passed.
pub fn dismiss_review(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    fence: &SpeakerFence,
) -> Result<DismissOutcome> {
    set_dismissed(tx, index, meeting_id, speaker_id, fence, Dismissal::Set)
}

/// Undoes [`dismiss_review`]: clears the flag on every speaker of the
/// group shown as `speaker_id`, which returns to the queue if still
/// pending. Refused and fenced like [`dismiss_review`].
pub fn restore_review(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    fence: &SpeakerFence,
) -> Result<DismissOutcome> {
    set_dismissed(tx, index, meeting_id, speaker_id, fence, Dismissal::Clear)
}

/// Replays the saved per-member flags for the whole group under the same
/// fence and write checks as [`restore_review`].
pub fn restore_review_dismissals(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    fence: &SpeakerFence,
    members: &[(SpeakerId, Option<DateTime<FixedOffset>>)],
) -> Result<DismissOutcome> {
    set_dismissed(
        tx,
        index,
        meeting_id,
        speaker_id,
        fence,
        Dismissal::Replay(members),
    )
}

enum Dismissal<'a> {
    Set,
    Clear,
    Replay(&'a [(SpeakerId, Option<DateTime<FixedOffset>>)]),
}

fn set_dismissed(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    fence: &SpeakerFence,
    dismissal: Dismissal<'_>,
) -> Result<DismissOutcome> {
    let mut meeting = dismissable_meeting(tx, meeting_id)?;
    check_speaker_fence(&meeting, fence)?;
    if meeting.speaker(speaker_id).is_none() {
        return Err(speaker_not_found(meeting_id, speaker_id));
    }
    let shown = effective_speaker(&meeting, speaker_id);
    let speakers = shown_group(&meeting, shown);
    let mismatched_group =
        || Error::InvalidInput("Dismissal history does not match the speaker group.".into());
    if let Dismissal::Replay(members) = dismissal
        && members.len() != speakers.len()
    {
        return Err(mismatched_group());
    }
    let at = schema::now();
    let mut changed = false;
    for id in &speakers {
        let s = meeting
            .speaker_mut(*id)
            .ok_or_else(|| speaker_not_found(meeting_id, *id))?;
        let next = match dismissal {
            Dismissal::Set => s.review_dismissed_at.or(Some(at)),
            Dismissal::Clear => None,
            Dismissal::Replay(members) => {
                members
                    .iter()
                    .find(|(member, _)| member == id)
                    .ok_or_else(mismatched_group)?
                    .1
            }
        };
        if s.review_dismissed_at != next {
            s.review_dismissed_at = next;
            changed = true;
        }
    }
    if changed {
        save_and_index(tx, index, &mut meeting)?;
    }
    Ok(DismissOutcome {
        meeting_id: meeting_id.clone(),
        speaker_id: shown,
        redirected_from: (shown != speaker_id).then_some(speaker_id),
        speakers,
        dismissed: review_dismissed(&meeting, shown),
        changed,
    })
}

/// Clears the dismissal of every speaker of the group shown as `shown`:
/// naming or confirming it is the decision "Can't tell" postponed.
pub(super) fn clear_dismissal(meeting: &mut Meeting, shown: SpeakerId) {
    for id in shown_group(meeting, shown) {
        if let Some(s) = meeting.speaker_mut(id) {
            s.review_dismissed_at = None;
        }
    }
}

/// A shown speaker dismissed from review ([`dismissed_speakers`]).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DismissedRow {
    pub meeting_id: MeetingId,
    pub meeting_title: Option<String>,
    pub started_at: DateTime<FixedOffset>,
    pub speaker_id: SpeakerId,
    /// The group's total for a kept speaker.
    pub talk_s: f64,
    pub assignment: Assignment,
    /// The person it is named (`confirmed`/`auto`) or suggested as, if any.
    pub person_id: Option<PersonId>,
    /// The latest dismissal of the group's speakers.
    pub dismissed_at: DateTime<FixedOffset>,
    /// The speaker's first lines.
    pub sample_text: Vec<String>,
}

/// Every shown speaker dismissed from review, newest meeting first, read
/// from the meeting files (whatever happened to the speaker since, e.g. a
/// later auto-name). Unreadable meetings are skipped. Call on a background
/// executor: it reads every meeting.
pub fn dismissed_speakers(lib: &Library) -> Result<Vec<DismissedRow>> {
    let mut out = Vec::new();
    for dir in lib.list_meeting_dirs()? {
        let Ok(meeting) = lib.load_meeting_without_words_at(&dir) else {
            continue;
        };
        collect_dismissed(&meeting, &mut out);
    }
    sort_dismissed(&mut out);
    Ok(out)
}

fn dismissed_candidate_meetings(lib: &Library) -> Result<Option<BTreeSet<MeetingId>>> {
    let pending = Index::pending_review_state(lib.root())?;
    if pending.rebuild {
        return Ok(None);
    }
    let index = match Index::open_unmigrated(lib.root()) {
        Ok(index) if index.review_evidence_ready()? => index,
        _ => return Ok(None),
    };
    let mut candidates = pending.meetings;
    candidates.extend(index.dismissed_meeting_ids()?);
    Ok(Some(candidates))
}

/// The dismissed section of a detailed Review snapshot.
pub fn dismissed_speakers_using(
    lib: &Library,
    files: &mut ReviewFiles<'_>,
) -> Result<Vec<DismissedRow>> {
    let Some(candidates) = dismissed_candidate_meetings(lib)? else {
        return dismissed_speakers(lib);
    };
    let mut rows = Vec::new();
    for id in candidates {
        if let Ok((_, meeting)) = files.find(&id) {
            collect_dismissed(meeting, &mut rows);
        }
    }
    sort_dismissed(&mut rows);
    Ok(rows)
}

/// Count of shown speakers dismissed from review, using the index's partial
/// dismissed-speakers index and `files` without cloning sample text.
pub fn dismissed_speakers_count_using(lib: &Library, files: &mut ReviewFiles<'_>) -> Result<usize> {
    let Some(candidates) = dismissed_candidate_meetings(lib)? else {
        return review_dismissed_count(lib);
    };
    let mut total = 0usize;
    for id in candidates {
        if let Ok((_, meeting)) = files.find(&id) {
            total += effective_speakers(meeting)
                .filter(|s| review_dismissed_at(meeting, s.id).is_some())
                .count();
        }
    }
    Ok(total)
}

fn collect_dismissed(meeting: &Meeting, out: &mut Vec<DismissedRow>) {
    for s in effective_speakers(meeting) {
        let Some(dismissed_at) = review_dismissed_at(meeting, s.id) else {
            continue;
        };
        out.push(DismissedRow {
            meeting_id: meeting.id.clone(),
            meeting_title: meeting.title.clone(),
            started_at: meeting.started_at,
            speaker_id: s.id,
            talk_s: effective_talk_s(meeting, s.id),
            assignment: s.assignment,
            person_id: s
                .named_person()
                .or(s.suggestion.as_ref().map(|g| &g.person_id))
                .cloned(),
            dismissed_at,
            sample_text: meeting
                .segments
                .iter()
                .filter(|g| g.speaker.map(|id| effective_speaker(meeting, id)) == Some(s.id))
                .take(REVIEW_SAMPLE_SEGMENTS)
                .map(|g| g.text.clone())
                .collect(),
        });
    }
}

fn sort_dismissed(out: &mut [DismissedRow]) {
    out.sort_by(|a, b| {
        b.started_at
            .cmp(&a.started_at)
            .then_with(|| a.meeting_id.cmp(&b.meeting_id))
            .then(a.speaker_id.cmp(&b.speaker_id))
    });
}

/// How many shown speakers are dismissed from review ([`dismissed_speakers`]),
/// read canonically from the meeting files (skipping segments). Hot UI paths
/// should call [`dismissed_speakers_count_using`] instead to leverage the
/// index when no rebuild is pending.
pub fn review_dismissed_count(lib: &Library) -> Result<usize> {
    let mut total = 0usize;
    for dir in lib.list_meeting_dirs()? {
        if let Ok(meeting) = lib.load_meeting_without_segments_at(&dir) {
            total += effective_speakers(&meeting)
                .filter(|s| review_dismissed_at(&meeting, s.id).is_some())
                .count();
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SpeakerId;
    use crate::schema::{
        Assignment, GroupOrigin, Meeting, Segment, Source, Speaker, SpeakerGroup, UtterancePerson,
        now, sha256_hex,
    };

    #[test]
    fn comparison_sample_skips_short_overlapping_and_disputed_speech() {
        let id = SpeakerId::new(1).unwrap();
        let mut m = Meeting::new(crate::MeetingId::random(), Source::Recording, now());
        let mut speaker = Speaker::new(id, "system");
        speaker.clean_speech = vec![[1., 9.], [10., 11.], [12., 16.5], [17., 20.]];
        m.speakers.push(speaker);
        m.segments = vec![
            Segment::new(1, "system", Some(id), 1., 9., "Other track interrupts"),
            Segment::new(2, "mic", None, 4., 4.1, "No"),
            Segment::new(3, "system", Some(id), 10., 11., "Short"),
            Segment::new(4, "system", Some(id), 12., 15., "Disputed"),
            Segment::new(5, "system", Some(id), 16., 21., "Clear"),
        ];
        let reference = |m: &Meeting| MeetingSampleClips::new(m).comparison_sample(id, (12., 15.));
        assert_eq!(reference(&m), Some((17., 20.)));
        m.segments[4].speech_overlap = vec![[17., 18.]];
        assert_eq!(reference(&m), None);
        m.utterance_people.push(UtterancePerson {
            track: "system".into(),
            start: 12.,
            end: 15.,
            text_sha256: sha256_hex(b"Disputed"),
            person_id: crate::PersonId::random(),
            at: now(),
            live_decision: None,
        });
        assert!(
            MeetingSampleClips::new(&m)
                .nearby_speakers("system", 12., 15., 1.)
                .is_empty()
        );
    }

    #[test]
    fn meeting_sample_clips_matches_first_group_and_first_speaker_semantics() {
        let alice = crate::PersonId::parse("p-000001").unwrap();
        let bob = crate::PersonId::parse("p-000002").unwrap();
        let s1 = SpeakerId::new(1).unwrap();
        let s2 = SpeakerId::new(2).unwrap();
        let s3 = SpeakerId::new(3).unwrap();
        let mut s1_first = Speaker::new(s1, "system");
        s1_first.assignment = Assignment::Confirmed;
        s1_first.person_id = Some(alice.clone());
        let mut s1_dup = Speaker::new(s1, "system");
        s1_dup.assignment = Assignment::Confirmed;
        s1_dup.person_id = Some(bob);

        let mut meeting = Meeting::new(
            crate::MeetingId::parse("m-000001").unwrap(),
            Source::Recording,
            now(),
        );
        meeting.duration_s = 30.0;
        meeting.speakers = vec![s1_first, s1_dup, Speaker::new(s2, "system")];
        meeting.speaker_groups = vec![
            SpeakerGroup::new(s1, [s2], GroupOrigin::User),
            SpeakerGroup::new(s3, [s2], GroupOrigin::User),
        ];
        let text = "hello from grouped speaker";
        meeting.segments = vec![Segment {
            id: 1,
            track: "system".into(),
            speaker: Some(s2),
            start: 1.0,
            end: 5.0,
            text: text.into(),
            original_text: None,
            words: vec![],
            speech_overlap: vec![],
        }];
        // Line correction pointing at Alice: must match `s1_first` (first-match
        // semantics in `Meeting::speaker`), not `s1_dup` (Bob).
        meeting.utterance_people.push(UtterancePerson {
            track: "system".into(),
            start: 1.0,
            end: 5.0,
            text_sha256: sha256_hex(text.as_bytes()),
            person_id: alice,
            at: now(),
            live_decision: None,
        });

        let clips = MeetingSampleClips::new(&meeting);
        assert_eq!(clips.sample_clips(s1), sample_clips(&meeting, s1));
        assert_eq!(clips.sample_clips(s1).len(), 1);
    }

    fn indexed_speaker(
        lib: &Library,
        id: &str,
        text: &str,
        dismissed: bool,
    ) -> (Meeting, SpeakerId, std::path::PathBuf) {
        let s1 = SpeakerId::new(1).unwrap();
        let mut speaker = Speaker::new(s1, "system");
        speaker.talk_s = 20.0;
        speaker.review_dismissed_at = dismissed.then(now);

        let mut meeting = Meeting::new(
            crate::MeetingId::parse(id).unwrap(),
            Source::Recording,
            now(),
        );
        meeting.processing.status = crate::schema::ProcessingStatus::Done;
        meeting.duration_s = 30.0;
        meeting.speakers = vec![speaker];
        meeting.segments = vec![Segment::new(1, "system", Some(s1), 1.0, 21.0, text)];

        lib.write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();
        let dir = lib.meeting_dir(&meeting.id).unwrap();
        (meeting, s1, dir)
    }

    #[test]
    fn restored_canonical_meeting_overrides_stale_index_dismissal() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let (mut meeting, s1, dir) = indexed_speaker(&lib, "m-000010", "restored line", true);
        assert!(crate::ops::review_queue(&lib, None).unwrap().is_empty());
        assert_eq!(review_dismissed_count(&lib).unwrap(), 1);

        // Externally restore canonical meeting.json with dismissal cleared
        // without touching SQLite or pending.json.
        meeting.speakers[0].review_dismissed_at = None;
        let json = serde_json::to_vec_pretty(&meeting).unwrap();
        std::fs::write(dir.join(crate::paths::MEETING_JSON), json).unwrap();

        let entries = crate::ops::review_queue(&lib, None).unwrap();
        assert_eq!(
            entries.len(),
            1,
            "restored speaker must resurface in Review"
        );
        assert_eq!(entries[0].item.speaker_id, s1);
        assert_eq!(
            review_dismissed_count(&lib).unwrap(),
            0,
            "canonical count must reflect restored file"
        );
    }

    #[test]
    fn pending_global_rebuild_falls_back_to_canonical_files_for_dismissed_speakers() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let (mut meeting, s1, dir) = indexed_speaker(&lib, "m-000011", "speaker line", false);
        assert_eq!(
            dismissed_speakers_count_using(&lib, &mut ReviewFiles::new(&lib)).unwrap(),
            0
        );

        // Dismiss on disk without updating SQLite, and mark a global pending
        // rebuild (empty `meetings` list, `rebuild: true`).
        meeting.speakers[0].review_dismissed_at = Some(now());
        std::fs::write(
            dir.join(crate::paths::MEETING_JSON),
            serde_json::to_vec_pretty(&meeting).unwrap(),
        )
        .unwrap();
        std::fs::write(
            lib.root().join(".index").join("pending.json"),
            br#"{"rebuild":true}"#,
        )
        .unwrap();

        let rows = dismissed_speakers_using(&lib, &mut ReviewFiles::new(&lib)).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].speaker_id, s1);
        assert_eq!(
            dismissed_speakers_count_using(&lib, &mut ReviewFiles::new(&lib)).unwrap(),
            1
        );
    }
}
