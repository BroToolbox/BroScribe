//! Project recording-time decisions onto the current transcript, both
//! during publication and when an edit changes line ownership.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::{LiveAction, LiveAttribution, LiveOutcome, ROUNDING_S, refresh_review_notes};
use crate::ops::{SegmentFingerprint, segment_fingerprint};
use crate::schema::{Meeting, UtterancePerson};
use crate::{Error, Library, PersonId, Result};

fn overlap(a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.1.min(b.1) - a.0.max(b.0)).max(0.0)
}

type Key = (String, u64, u64, String);

fn key_of(fp: &SegmentFingerprint) -> Key {
    (
        fp.track.clone(),
        fp.start.to_bits(),
        fp.end.to_bits(),
        fp.text_sha256.clone(),
    )
}

fn entry_key(u: &UtterancePerson) -> Key {
    (
        u.track.clone(),
        u.start.to_bits(),
        u.end.to_bits(),
        u.text_sha256.clone(),
    )
}

/// The names of the people `records` refer to that still exist (a person
/// missing here reads as forgotten). An unreadable person file is an
/// error, never taken for a forgotten person.
fn names_of(lib: &Library, records: &[LiveAttribution]) -> Result<BTreeMap<PersonId, String>> {
    let mut names = BTreeMap::new();
    for person in records.iter().filter_map(|r| r.person_id.as_ref()) {
        if names.contains_key(person) {
            continue;
        }
        match lib.load_person(person) {
            Ok(p) => {
                names.insert(person.clone(), p.name);
            }
            Err(Error::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(names)
}

/// Recomputes every record's outcome against `meeting.segments`, adds the
/// lines of fully supported decisions, retracts the lines of decisions that
/// lost that support, and regenerates the LivePreview review notes from
/// the records ([`refresh_review_notes`], the one generator). Cleared
/// records stay cleared; records whose person is gone (not in `names`)
/// become forgotten.
pub(crate) fn reconcile(
    meeting: &mut Meeting,
    mut records: Vec<LiveAttribution>,
    names: &BTreeMap<PersonId, String>,
) {
    for r in &mut records {
        r.supported.clear();
        if r.action == LiveAction::Clear {
            r.outcome = LiveOutcome::Cleared;
            r.person_id = None;
        } else if r.outcome == LiveOutcome::Forgotten
            || r.person_id.as_ref().is_none_or(|p| !names.contains_key(p))
        {
            r.outcome = LiveOutcome::Forgotten;
            r.person_id = None;
        } else {
            r.outcome = LiveOutcome::Unmapped;
        }
    }
    let mapped = |r: &LiveAttribution| r.from_s.is_some() && r.to_s.is_some();
    let active = |r: &LiveAttribution| {
        !matches!(r.outcome, LiveOutcome::Cleared | LiveOutcome::Forgotten) && mapped(r)
    };
    // A forgotten decision still says the user named *someone* there: it
    // keeps blocking other names for those lines (forgetting a person must
    // never promote a decision it conflicted with). Only a Clear withdraws.
    let claims =
        |r: &LiveAttribution| (active(r) || r.outcome == LiveOutcome::Forgotten) && mapped(r);
    let span = |r: &LiveAttribution| (r.from_s.unwrap_or(0.0), r.to_s.unwrap_or(0.0));
    // Index segments per track by start time with prefix-max-end bounds so each
    // record finds overlapping segments in O(log S + k) instead of O(S).
    struct TrackIntervals {
        entries: Vec<(f64, f64, usize)>,
        prefix_max_end: Vec<f64>,
        has_nan_start: bool,
    }
    let mut by_track: HashMap<&str, Vec<(f64, f64, usize)>> = HashMap::new();
    for (i, s) in meeting.segments.iter().enumerate() {
        by_track
            .entry(s.track.as_str())
            .or_default()
            .push((s.start, s.end, i));
    }
    let mut track_index: HashMap<&str, TrackIntervals> = HashMap::with_capacity(by_track.len());
    for (track, mut entries) in by_track {
        entries.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.2.cmp(&b.2)));
        let mut prefix_max_end = Vec::with_capacity(entries.len());
        let mut max_end = f64::NEG_INFINITY;
        let mut has_nan_start = false;
        for &(start, end, _) in &entries {
            if start.is_nan() {
                has_nan_start = true;
            }
            if end.is_nan() {
                max_end = f64::INFINITY;
            } else if end > max_end {
                max_end = end;
            }
            prefix_max_end.push(max_end);
        }
        track_index.insert(
            track,
            TrackIntervals {
                entries,
                prefix_max_end,
                has_nan_start,
            },
        );
    }
    // Final segments each claiming record overlaps by more than rounding.
    let overlapping: Vec<Vec<usize>> = records
        .iter()
        .map(|r| {
            if !claims(r) {
                return Vec::new();
            }
            let r_span = span(r);
            let Some(TrackIntervals {
                entries,
                prefix_max_end,
                has_nan_start,
            }) = track_index.get(r.range.track.as_str())
            else {
                return Vec::new();
            };
            let mut hits = Vec::new();
            if !*has_nan_start && r_span.0.is_finite() && r_span.1.is_finite() {
                let hi = entries.partition_point(|&(start, _, _)| start < r_span.1);
                let lo = prefix_max_end[..hi].partition_point(|&m| m <= r_span.0);
                for &(start, end, i) in &entries[lo..hi] {
                    if overlap((start, end), r_span) > ROUNDING_S {
                        hits.push(i);
                    }
                }
            } else {
                for &(start, end, i) in entries {
                    if overlap((start, end), r_span) > ROUNDING_S {
                        hits.push(i);
                    }
                }
            }
            hits.sort_unstable();
            hits
        })
        .collect();
    // Compute segment fingerprints lazily only for segments actually referenced
    // by a record, avoiding hashing untouched segments and reusing the digest
    // when publishing applied lines.
    let mut keys: Vec<Option<Key>> = vec![None; meeting.segments.len()];
    let key_of_seg = |keys: &mut [Option<Key>], segments: &[crate::schema::Segment], idx: usize| {
        keys[idx]
            .get_or_insert_with(|| key_of(&segment_fingerprint(&segments[idx])))
            .clone()
    };
    // Coverage is shared by all decisions for a person on a track. A
    // different name still conflicts at the individual segment below.
    let mut coverage = BTreeMap::<_, Vec<_>>::new();
    for record in records.iter().filter(|r| active(r)) {
        coverage
            .entry((record.person_id.as_ref(), &record.range.track))
            .or_default()
            .push(span(record));
    }
    for ranges in coverage.values_mut() {
        ranges.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut merged: Vec<(f64, f64)> = Vec::new();
        for (start, end) in ranges.drain(..) {
            match merged.last_mut() {
                Some(last) if start <= last.1 + ROUNDING_S => last.1 = last.1.max(end),
                _ => merged.push((start, end)),
            }
        }
        *ranges = merged;
    }
    // Reverse segment-to-claim summary: each segment records whether no
    // claiming record touched it, all claiming records agreed on one
    // `Option<&PersonId>`, or at least two claiming records disagreed.
    #[derive(Clone, Copy)]
    enum SegClaim<'a> {
        Empty,
        Single(Option<&'a PersonId>),
        Conflict,
    }
    let mut seg_claims: Vec<SegClaim<'_>> = vec![SegClaim::Empty; meeting.segments.len()];
    for (idx, r) in records.iter().enumerate() {
        if !claims(r) {
            continue;
        }
        let person = r.person_id.as_ref();
        for &i in &overlapping[idx] {
            seg_claims[i] = match seg_claims[i] {
                SegClaim::Empty => SegClaim::Single(person),
                SegClaim::Single(existing) if existing == person => SegClaim::Single(existing),
                SegClaim::Single(_) | SegClaim::Conflict => SegClaim::Conflict,
            };
        }
    }
    // Index manual (non-live) line attributions by fingerprint key.
    let mut user_claims: HashMap<Key, SegClaim<'_>> = HashMap::new();
    for u in &meeting.utterance_people {
        if u.live_decision.is_some() {
            continue;
        }
        let k = entry_key(u);
        let p = Some(&u.person_id);
        user_claims
            .entry(k)
            .and_modify(|claim| {
                if !matches!(*claim, SegClaim::Single(existing) if existing == p) {
                    *claim = SegClaim::Conflict;
                }
            })
            .or_insert(SegClaim::Single(p));
    }

    let mut outcomes = Vec::with_capacity(records.len());
    for (idx, r) in records.iter().enumerate() {
        if !active(r) {
            outcomes.push((r.outcome, Vec::new()));
            continue;
        }
        let segs = &overlapping[idx];
        if segs.is_empty() {
            outcomes.push((LiveOutcome::Unmapped, Vec::new()));
            continue;
        }
        let person = r.person_id.as_ref();
        let parts: Vec<[f64; 2]> = segs
            .iter()
            .map(|&i| {
                let s = &meeting.segments[i];
                [s.start.max(span(r).0), s.end.min(span(r).1)]
            })
            .collect();
        // Another decision, or a line the user set, names someone else here.
        let conflict = segs.iter().any(|&i| {
            let record_conflict = match seg_claims[i] {
                SegClaim::Empty => false,
                SegClaim::Single(p) => p != person,
                SegClaim::Conflict => true,
            };
            if record_conflict {
                return true;
            }
            if user_claims.is_empty() {
                return false;
            }
            let key =
                keys[i].get_or_insert_with(|| key_of(&segment_fingerprint(&meeting.segments[i])));
            match user_claims.get(key) {
                None | Some(SegClaim::Empty) => false,
                Some(SegClaim::Single(p)) => *p != person,
                Some(SegClaim::Conflict) => true,
            }
        });
        if conflict {
            outcomes.push((LiveOutcome::Conflicting, parts));
            continue;
        }
        let merged = &coverage[&(person, &r.range.track)];
        let full = segs.iter().all(|&i| {
            let s = &meeting.segments[i];
            let end = merged.partition_point(|&(start, _)| start <= s.start + ROUNDING_S);
            end > 0 && merged[end - 1].1 >= s.end - ROUNDING_S
        });
        if full {
            let whole = segs
                .iter()
                .map(|&i| [meeting.segments[i].start, meeting.segments[i].end])
                .collect();
            outcomes.push((LiveOutcome::Applied, whole));
        } else {
            outcomes.push((LiveOutcome::Partial, parts));
        }
    }

    // Lines each decision may keep: the segments it fully supports now.
    let mut entitled: BTreeSet<(u64, Key)> = BTreeSet::new();
    for (idx, (outcome, _)) in outcomes.iter().enumerate() {
        if *outcome == LiveOutcome::Applied {
            for &i in &overlapping[idx] {
                entitled.insert((
                    records[idx].decision,
                    key_of_seg(&mut keys, &meeting.segments, i),
                ));
            }
        }
    }
    // Retract every live-created line that lost its support (or whose
    // decision is gone); the user's own lines are never touched.
    meeting.utterance_people.retain(|u| match u.live_decision {
        Some(d) => entitled.contains(&(d, entry_key(u))),
        None => true,
    });
    let mut existing_pairs: HashSet<(Key, PersonId)> = meeting
        .utterance_people
        .iter()
        .map(|u| (entry_key(u), u.person_id.clone()))
        .collect();

    for (idx, (outcome, supported)) in outcomes.into_iter().enumerate() {
        let r = &mut records[idx];
        r.outcome = outcome;
        r.supported = supported;
        if outcome == LiveOutcome::Applied
            && !r.user_override
            && let Some(person) = r.person_id.clone()
        {
            for &i in &overlapping[idx] {
                let key = key_of_seg(&mut keys, &meeting.segments, i);
                if existing_pairs.insert((key.clone(), person.clone())) {
                    let seg = &meeting.segments[i];
                    meeting.utterance_people.push(UtterancePerson {
                        track: key.0,
                        start: seg.start,
                        end: seg.end,
                        text_sha256: key.3,
                        person_id: person.clone(),
                        at: r.at,
                        live_decision: Some(r.decision),
                    });
                }
            }
        }
    }
    meeting.utterance_people.sort_by(|a, b| {
        a.start
            .total_cmp(&b.start)
            .then(a.track.cmp(&b.track))
            .then(a.end.total_cmp(&b.end))
    });
    meeting.live_attributions = records;
    refresh_review_notes(meeting, names);
}

/// Publish mapped recording-time decisions with the current line corrections.
pub fn apply_records(
    lib: &Library,
    meeting: &mut Meeting,
    records: Vec<LiveAttribution>,
) -> Result<()> {
    let names = names_of(lib, &records)?;
    reconcile(meeting, records, &names);
    Ok(())
}

/// Reevaluate the saved live decisions after edits or reprocessing and
/// retract lines whose decisions lost full support.
pub fn recheck_meeting(lib: &Library, meeting: &mut Meeting) -> Result<()> {
    if meeting.live_attributions.is_empty()
        && !meeting
            .utterance_people
            .iter()
            .any(|u| u.live_decision.is_some())
    {
        return Ok(());
    }
    let records = std::mem::take(&mut meeting.live_attributions);
    apply_records(lib, meeting, records)
}

#[cfg(test)]
mod nan_interval_tests {
    use super::*;
    use crate::live_identity::{LiveAction, LiveAttribution, LiveOutcome, LiveRange};
    use crate::schema::{Segment, Source};
    use crate::{MeetingId, PersonId};

    #[test]
    fn reconcile_handles_negative_nan_segment_start_without_missing_overlaps() {
        let mut meeting = Meeting::new(
            MeetingId::parse("m-a00001").unwrap(),
            Source::Recording,
            crate::schema::now(),
        );
        meeting.segments = vec![
            Segment {
                id: 0,
                track: "system".into(),
                speaker: None,
                start: -f64::NAN,
                end: 1.0,
                text: "malformed start".into(),
                original_text: None,
                words: Vec::new(),
                speech_overlap: Vec::new(),
            },
            Segment {
                id: 1,
                track: "system".into(),
                speaker: None,
                start: 2.0,
                end: 4.0,
                text: "valid turn".into(),
                original_text: None,
                words: Vec::new(),
                speech_overlap: Vec::new(),
            },
        ];
        let pid = PersonId::parse("p-a1a1a1").unwrap();
        let record = LiveAttribution {
            turn_id: "t-1".into(),
            decision: 1,
            action: LiveAction::Name,
            person_id: Some(pid.clone()),
            range: LiveRange {
                track: "system".into(),
                from_sample: 32_000,
                to_sample: 64_000,
                from: None,
                to: None,
            },
            from_s: Some(2.0),
            to_s: Some(4.0),
            supported: Vec::new(),
            outcome: LiveOutcome::Applied,
            forget_fence: None,
            user_override: false,
            at: meeting.created_at,
        };
        let mut names = BTreeMap::new();
        names.insert(pid.clone(), "Ana Example".into());
        reconcile(&mut meeting, vec![record], &names);
        assert_eq!(meeting.utterance_people.len(), 1);
        assert_eq!(meeting.utterance_people[0].person_id, pid);
        assert_eq!(meeting.utterance_people[0].start, 2.0);
    }
}
