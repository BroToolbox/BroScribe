//! Live decisions into the published meeting: anchors mapped through the
//! journal timeline onto final segments, only lines that lie entirely
//! inside the user's reviewed ranges attributed, everything else kept as a
//! durable, reviewable record.
//!
//! Lines a decision created carry its number (`UtterancePerson::live_decision`):
//! when a later reconciliation (reprocessing, a clear, a forget) no longer
//! fully supports the decision, exactly those lines are retracted. Lines the
//! user set on the meeting (no live number) are never removed, and a line
//! the user edited takes the decision out of line creation for good
//! (`LiveAttribution::user_override`).

use broscribe_capture::journal::Track as CaptureTrack;
use broscribe_capture::timeline::Timeline;
use broscribe_core::live_identity::{
    JournalPoint, LiveAttribution, LiveOutcome, LiveRange, SidecarCheck, apply_records,
    check_sidecar,
};
use broscribe_core::schema::Meeting;
use broscribe_core::{Error, Result, WriteTx};

/// Recording seconds on `timeline` of journal position `point` of
/// `track`; `None` when that chunk is not on the timeline (cut off).
pub fn map_point(timeline: &Timeline, track: CaptureTrack, point: JournalPoint) -> Option<f64> {
    let rate = f64::from(timeline.sample_rate);
    for run in &timeline.track(track).runs {
        let mut before = 0u64;
        for chunk in &run.chunks {
            let frames = chunk.frames.unwrap_or(0);
            if chunk.seq == point.seq {
                let input = (before + point.frame.min(frames)).saturating_sub(run.skip_input);
                let output = run.start_frame as f64 + input as f64 * rate / run.effective_rate;
                return Some(output / rate);
            }
            before += frames;
        }
    }
    None
}

/// The final time range of a live range: through its journal anchors when
/// it has them, else its recording time. `None` when it does not map.
pub fn map_range(timeline: &Timeline, range: &LiveRange) -> Option<(f64, f64)> {
    let track = match range.track.as_str() {
        "mic" => CaptureTrack::Mic,
        "system" => CaptureTrack::System,
        _ => return None,
    };
    let (a, b) = match (range.from, range.to) {
        (Some(from), Some(to)) => (
            map_point(timeline, track, from)?,
            map_point(timeline, track, to)?,
        ),
        _ => (range.from_s(), range.to_s()),
    };
    let duration = timeline.duration_s();
    (b > a && a < duration).then_some((a, b.min(duration)))
}

/// Inside the publication's locked commit: carries the session's live
/// decisions (its sidecar) into `meeting`, mapped through `timeline` (the
/// 16 kHz analysis timeline the segments were made on). Lines entirely
/// inside the person's reviewed ranges become line attributions marked with
/// the decision; partial, conflicting and unmapped decisions stay as
/// records with a review note; cleared and forgotten ones are kept so
/// nothing brings them back. Idempotent; never touches speakers,
/// voiceprints or samples.
pub fn apply_session_decisions(
    tx: &mut WriteTx<'_>,
    meeting: &mut Meeting,
    session_id: &str,
    timeline: &Timeline,
) -> Result<()> {
    let sidecar = match check_sidecar(tx.root(), session_id)? {
        SidecarCheck::Owned { sidecar, .. } => sidecar,
        SidecarCheck::Foreign {
            contents: Err(error @ Error::Schema(_)),
            ..
        } => return Err(error),
        _ => return Ok(()),
    };
    let lib = tx.library().clone();
    let records: Vec<LiveAttribution> = sidecar
        .decisions
        .iter()
        .map(|d| {
            let mapped = map_range(timeline, &d.range);
            // A user edit on an earlier pass's line stays in force.
            let user_override = meeting
                .live_attributions
                .iter()
                .any(|a| a.decision == d.decision && a.user_override);
            LiveAttribution {
                turn_id: d.turn_id.clone(),
                decision: d.decision,
                action: d.action,
                person_id: d.person().cloned(),
                range: d.range.clone(),
                from_s: mapped.map(|m| m.0),
                to_s: mapped.map(|m| m.1),
                supported: Vec::new(),
                outcome: if d.forgotten {
                    LiveOutcome::Forgotten
                } else {
                    LiveOutcome::Unmapped
                },
                at: d.at,
                user_override,
                forget_fence: d.forget_fence.clone(),
            }
        })
        .collect();
    apply_records(&lib, meeting, records)
}

/// Like [`apply_session_decisions`], falling back to remapping `prior_live`
/// records through `timeline` when the `.live/<session>.json` sidecar is
/// absent (for example, an older partial rescue saved before sidecars were
/// preserved across partial rescues).
pub fn apply_session_or_existing_decisions(
    tx: &mut WriteTx<'_>,
    meeting: &mut Meeting,
    session_id: &str,
    prior_live: &[LiveAttribution],
    timeline: &Timeline,
) -> Result<()> {
    match check_sidecar(tx.root(), session_id)? {
        SidecarCheck::Owned { .. } => apply_session_decisions(tx, meeting, session_id, timeline),
        SidecarCheck::Foreign {
            contents: Err(error @ Error::Schema(_)),
            ..
        } => Err(error),
        _ => {
            if prior_live.is_empty() {
                return Ok(());
            }
            let lib = tx.library().clone();
            let records: Vec<LiveAttribution> = prior_live
                .iter()
                .map(|d| {
                    let mapped = map_range(timeline, &d.range);
                    let user_override = d.user_override
                        || meeting
                            .live_attributions
                            .iter()
                            .any(|a| a.decision == d.decision && a.user_override);
                    LiveAttribution {
                        turn_id: d.turn_id.clone(),
                        decision: d.decision,
                        action: d.action,
                        person_id: d.person_id.clone(),
                        range: d.range.clone(),
                        from_s: mapped.map(|m| m.0),
                        to_s: mapped.map(|m| m.1),
                        supported: Vec::new(),
                        outcome: d.outcome,
                        at: d.at,
                        user_override,
                        forget_fence: d.forget_fence.clone(),
                    }
                })
                .collect();
            apply_records(&lib, meeting, records)
        }
    }
}
