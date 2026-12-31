//! Re-applies a recording's saved meeting-app evidence (`roster.json` and
//! `captions.jsonl`, copied into the meeting folder when the recording was
//! published) after its transcript or speakers change, e.g. on reprocessing.
//!
//! Captions are re-aligned against the current ASR spans and named exactly as
//! the record path does. The names never come from this meeting's own caption
//! voiceprints: the resolver excludes same-meeting weak samples, so without
//! this replay a person learned only from this meeting's captions would lose
//! the speaker. A caption name keeps the person this meeting's captions
//! already linked (even renamed), and identities forgotten since the meeting
//! (`people forget`, `forget-voice`) are never named or re-enrolled again.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use broscribe_core::config::UiSpeakerNaming;
use broscribe_core::index::Index;
use broscribe_core::ledger::Store;
use broscribe_core::schema::{Meeting, Person, SpeakerGroup};
use broscribe_core::{Library, MeetingId, Result, SpeakerId, WriteTx, cleanup, ops};
use broscribe_models::SpeakerEmbedder;
use broscribe_readers::alignment::{self, Candidate, CaptionNaming, RangeEmbeddings};
use broscribe_readers::{ActivityNaming, RosterMember, activity};

use crate::Env;
use crate::audio::Samples as _;
use crate::record::CaptionWrites;

/// Runs after identity resolution (`finish_meeting`) inside the same write
/// transaction, because the resolver replaces unconfirmed names. Confirmed
/// speakers, grouped members (frozen) and remembered rejections are left
/// alone. Caption samples come from `embeddings`, computed outside the lock
/// by [`embed_saved_captions_with_staged`] (empty: names only, no new samples).
/// `provisional` are speaker groups this same publish formed but has not
/// stored yet: captions align with them folded (one voice, one naming) and
/// their members are not frozen. Returns the number of speakers whose
/// assignment the captions changed and the path of any unproven captions.
#[cfg(test)]
pub(crate) fn realign(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    embeddings: &RangeEmbeddings,
    provisional: &[SpeakerGroup],
    activity_mode: UiSpeakerNaming,
) -> Result<(usize, Option<PathBuf>)> {
    let mut meeting = tx.library().load_meeting(meeting_id)?;
    let participants = meeting.participants.clone();
    let before_speakers = meeting.speakers.clone();
    let before = speaker_states(&meeting);
    let replay = realign_in_memory(
        tx,
        index,
        &mut meeting,
        embeddings,
        provisional,
        activity_mode,
    )?;
    let changes = speaker_changes(&meeting, before);
    // A link to an already correctly named speaker must persist too.
    if meeting.participants != participants || meeting.speakers != before_speakers {
        ops::sync_weak_samples(tx, &meeting, &changes)?;
        meeting.updated_at = broscribe_core::schema::now();
        tx.save_meeting(&meeting)?;
        index.upsert_meeting(tx, &meeting)?;
    }
    Ok((changes.len(), replay.kept))
}

pub(crate) struct Replay {
    pub kept: Option<PathBuf>,
    pub grouped: Option<GroupActivity>,
}

/// Apply saved reader evidence without publishing intermediate voice matches.
/// The caller syncs weak samples after replay and applies combined activity
/// votes once the final speaker groups are known.
pub(crate) fn realign_in_memory(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting: &mut Meeting,
    embeddings: &RangeEmbeddings,
    provisional: &[SpeakerGroup],
    activity_mode: UiSpeakerNaming,
) -> Result<Replay> {
    let mut people = tx.library().list_people()?;
    let mut writes = CaptionWrites::default();
    let dir = tx.library().meeting_dir(&meeting.id)?;
    let replay = plan_saved_captions(
        tx.library(),
        &dir,
        &mut people,
        meeting,
        embeddings,
        provisional,
        activity_mode,
        &mut writes,
    )?;
    ops::withdraw_disputed_samples(tx, meeting, &people)?;
    crate::record::write_caption_names(tx, index, &people, &writes)?;
    Ok(replay)
}

/// Names `meeting`'s speakers from verified saved captions in
/// memory and adds the people and samples to store to `writes`
/// ([`crate::record::write_caption_names`]). `people` is the library's
/// people, extended with those this plan creates.
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_saved_captions(
    lib: &Library,
    dir: &std::path::Path,
    people: &mut Vec<Person>,
    meeting: &mut Meeting,
    embeddings: &RangeEmbeddings,
    provisional: &[SpeakerGroup],
    activity_mode: UiSpeakerNaming,
    writes: &mut CaptionWrites,
) -> Result<Replay> {
    let mut kept = None;
    let Some(saved) = saved_namings(lib, dir, meeting, provisional, &mut kept)? else {
        return Ok(Replay {
            kept,
            grouped: None,
        });
    };
    // Rebuild reader-only disputes from verified evidence, even if a
    // missing voice vector skipped resolution. Group members stay frozen.
    for speaker in &mut meeting.speakers {
        if speaker.assignment == broscribe_core::schema::Assignment::None
            && speaker.has_caption_dispute()
            && !meeting
                .speaker_groups
                .iter()
                .any(|g| g.members.contains(&speaker.id))
        {
            speaker.caption_review = None;
        }
    }
    let raw = drop_forgotten(lib, people, meeting, &saved.roster, &saved.raw)?;
    let folded = drop_forgotten(lib, people, meeting, &saved.roster, &saved.folded)?;
    let mut grouped = None;
    let roster = &saved.roster;
    let raw_act = if activity_mode != UiSpeakerNaming::Off {
        let setup = meeting_setup(meeting);
        let self_names = crate::record::self_names_for(people, roster);
        let raw_act = crate::record::reader_activity_evidence_bytes(
            Some(&saved.captions_bytes),
            meeting,
            setup,
            &self_names,
            &[],
        )?;
        drop_forgotten_activity(lib, people, meeting, roster, &raw_act)?
    } else {
        Vec::new()
    };
    if !raw.is_empty() || !folded.is_empty() {
        let speaking = crate::record::speaking_votes(activity_mode, &raw_act);
        crate::record::plan_caption_names(
            lib, people, meeting, None, roster, &raw, &speaking, embeddings, writes,
        )?;
        if !folded.is_empty() {
            crate::record::plan_caption_names(
                lib,
                people,
                meeting,
                saved.view.as_ref().map(|view| (view, provisional)),
                roster,
                &folded,
                &speaking,
                embeddings,
                writes,
            )?;
        }
    }
    if activity_mode != UiSpeakerNaming::Off {
        if !raw_act.is_empty() {
            crate::record::plan_activity_names(
                lib,
                people,
                meeting,
                None,
                roster,
                &raw_act,
                embeddings,
                activity_mode,
                writes,
            )?;
        }
        if !provisional.is_empty() {
            grouped = Some(GroupActivity {
                bytes: saved.captions_bytes,
                roster: saved.roster,
                individual: raw_act.iter().map(|n| n.speaker_id).collect(),
                mode: activity_mode,
            });
        }
    }
    Ok(Replay {
        kept: None,
        grouped,
    })
}

/// Participant links and caption evidence can change which groups survive
/// reprocessing. Retain the verified input, not a vote on provisional groups.
pub(crate) struct GroupActivity {
    bytes: Vec<u8>,
    roster: Vec<RosterMember>,
    individual: std::collections::BTreeSet<SpeakerId>,
    mode: UiSpeakerNaming,
}

impl GroupActivity {
    pub(crate) fn plan(
        self,
        lib: &Library,
        meeting: &mut Meeting,
        people: &mut Vec<Person>,
        embeddings: &RangeEmbeddings,
        writes: &mut CaptionWrites,
    ) -> Result<()> {
        let groups: Vec<_> = meeting
            .speaker_groups
            .iter()
            .filter(|g| matches!(g.origin, broscribe_core::schema::GroupOrigin::Auto { .. }))
            .cloned()
            .collect();
        if groups.is_empty() {
            return Ok(());
        }
        let mut names = crate::record::reader_activity_evidence_bytes(
            Some(&self.bytes),
            meeting,
            meeting_setup(meeting),
            &crate::record::self_names_for(people, &self.roster),
            &groups,
        )?;
        names.retain(|n| {
            groups.iter().any(|g| {
                g.kept == n.speaker_id && !g.speakers().any(|s| self.individual.contains(&s))
            })
        });
        let names = drop_forgotten_activity(lib, people, meeting, &self.roster, &names)?;
        if names.is_empty() {
            return Ok(());
        }
        let view = caption_view(meeting, &groups)?;
        crate::record::plan_activity_names(
            lib,
            people,
            meeting,
            Some(&view),
            &self.roster,
            &names,
            embeddings,
            self.mode,
            writes,
        )
    }
}

/// The namings of a meeting folder's saved captions.
struct SavedNamings {
    roster: Vec<RosterMember>,
    /// Verified `captions.jsonl` bytes (also holds `SpeakerActivity` intervals).
    captions_bytes: Vec<u8>,
    /// Aligned against the speakers as they are.
    raw: Vec<CaptionNaming>,
    /// The meeting with the `provisional` groups folded, when there are any.
    view: Option<Meeting>,
    /// Aligned against `view`: namings of a provisional group's kept speaker
    /// when the raw alignment named none of the group's speakers.
    folded: Vec<CaptionNaming>,
}

/// Captions align with the speakers as they are first, so a cluster the
/// captions prove to be someone else keeps that proof (and is never grouped
/// against it). Only a `provisional` group (formed in this same publish)
/// the raw alignment left entirely unnamed is aligned again with its
/// clusters folded: a voice over-split into clusters too short to agree
/// with a caption alone is then named once, with all its ranges.
fn saved_namings(
    lib: &Library,
    dir: &Path,
    meeting: &Meeting,
    provisional: &[SpeakerGroup],
    kept: &mut Option<PathBuf>,
) -> Result<Option<SavedNamings>> {
    let store = Store::library(lib.root());
    let Some(captions) = saved_sidecar(&store, &meeting.id, dir, "captions.jsonl", kept) else {
        return Ok(None);
    };
    let roster = saved_sidecar(&store, &meeting.id, dir, "roster.json", &mut None);
    let align = |view| {
        crate::record::evidence_names(
            roster.as_deref(),
            Some(&captions),
            view,
            meeting_setup(meeting),
        )
    };
    let (roster, raw) = align(meeting)?;
    if provisional.is_empty() {
        return Ok(Some(SavedNamings {
            roster,
            captions_bytes: captions,
            raw,
            view: None,
            folded: Vec::new(),
        }));
    }
    let view = caption_view(meeting, provisional)?;
    let (_, names) = align(&view)?;
    let named: std::collections::BTreeSet<SpeakerId> = raw.iter().map(|n| n.speaker_id).collect();
    let folded = names
        .into_iter()
        .filter(|n| {
            provisional
                .iter()
                .any(|g| g.kept == n.speaker_id && !g.speakers().any(|s| named.contains(&s)))
        })
        .collect();
    Ok(Some(SavedNamings {
        roster,
        captions_bytes: captions,
        raw,
        view: Some(view),
        folded,
    }))
}

fn saved_sidecar(
    store: &Store,
    meeting: &MeetingId,
    dir: &Path,
    name: &str,
    kept: &mut Option<PathBuf>,
) -> Option<Vec<u8>> {
    let path = dir.join(name);
    if !cleanup::present_or_unknown(&path) {
        return None;
    }
    let bytes = store.read_meeting_sidecar(meeting, dir, name);
    if bytes.is_none() {
        *kept = Some(path);
        tracing::warn!(
            %meeting,
            sidecar = name,
            "unverified saved meeting evidence left in place"
        );
    }
    bytes
}

/// `meeting` with `groups` folded (one speaker per voice, with all its
/// clean ranges), as caption alignment and its embeddings see it.
pub(crate) fn caption_view(meeting: &Meeting, groups: &[SpeakerGroup]) -> Result<Meeting> {
    let model = meeting.models.speaker_embedding.clone().unwrap_or_default();
    crate::finish::fold_view(meeting, &model, groups)
}

/// Embeds, outside the library lock, the agreed clean ranges of every
/// speaker the saved captions name in `meeting` ([`saved_namings`] with the
/// `provisional` groups): a snapshot of the speakers and transcript about
/// to be published (the folder's saved captions and the recording's tracks
/// are read). Empty without saved captions.
/// When available, read only the wanted ranges from pre-staged
/// [`crate::multitrack::StagedTrackPcm`] files to avoid decoding tracks twice.
pub(crate) fn embed_saved_captions_with_staged(
    env: &Env<'_>,
    meeting: &Meeting,
    provisional: &[SpeakerGroup],
    embedder: &dyn SpeakerEmbedder,
    mut staged: Option<&mut [(&str, Option<crate::multitrack::StagedTrackPcm>, f64)]>,
) -> Result<RangeEmbeddings> {
    let dir = env.lib.meeting_dir(&meeting.id)?;
    let Some(saved) = saved_namings(env.lib, &dir, meeting, provisional, &mut None)? else {
        return Ok(RangeEmbeddings::new(embedder.model_id()));
    };
    let mut wanted_ranges: BTreeMap<String, Vec<[f32; 2]>> = BTreeMap::new();
    let mut collect_caption = |s: &broscribe_core::schema::Speaker, n: &CaptionNaming| {
        wanted_ranges
            .entry(s.track.clone())
            .or_default()
            .extend(alignment::agreed_clean_ranges(s, n));
    };
    for n in &saved.raw {
        if let Some(s) = meeting.speaker(n.speaker_id) {
            collect_caption(s, n);
        }
    }
    if let Some(view) = saved.view.as_ref() {
        for n in &saved.folded {
            if let Some(s) = view.speaker(n.speaker_id) {
                collect_caption(s, n);
            }
        }
    }
    if env.config.readers.speaker_activity_mode() == UiSpeakerNaming::Auto {
        let setup = meeting_setup(meeting);
        let people = env.lib.list_people()?;
        let self_names = crate::record::self_names_for(&people, &saved.roster);
        let folded = saved.view.as_ref().map(|view| (view, provisional));
        for (target, groups) in std::iter::once((meeting, &[][..])).chain(folded) {
            for n in crate::record::reader_activity_evidence_bytes(
                Some(&saved.captions_bytes),
                meeting,
                setup,
                &self_names,
                groups,
            )? {
                if n.source == broscribe_readers::ActivitySource::SoleVisiblePresence {
                    continue;
                }
                if let Some(s) = target.speaker(n.speaker_id) {
                    wanted_ranges
                        .entry(s.track.clone())
                        .or_default()
                        .extend(activity::agreed_clean_ranges(s, &n));
                }
            }
        }
    }
    let sources = crate::audio::meeting_tracks(meeting);
    let mut out = RangeEmbeddings::new(embedder.model_id());
    let mut checked = crate::audio::CheckedFiles::default();
    for (track, mut ranges) in wanted_ranges {
        ranges.sort_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])));
        ranges.dedup();
        if let Some(staged_list) = staged.as_deref_mut() {
            let idx = staged_list
                .iter()
                .position(|(id, pcm, _)| *id == track && pcm.is_some())
                .or_else(|| (staged_list.len() == 1 && staged_list[0].1.is_some()).then_some(0));
            if let Some(idx) = idx {
                let (_, pcm, offset) = &mut staged_list[idx];
                let pcm = pcm.as_mut().expect("checked is_some");
                let offset = *offset;
                embed_track_ranges(&mut out, &track, ranges, embedder, |range| {
                    let start_s = f64::from(range[0]) - offset;
                    let end_s = f64::from(range[1]) - offset;
                    pcm.read_range(start_s, end_s).map(std::borrow::Cow::Owned)
                })?;
                continue;
            }
        }
        // As re-embedding: a single source stands for any track label.
        let source = sources
            .iter()
            .find(|s| s.track == track)
            .or_else(|| (sources.len() == 1).then(|| &sources[0]));
        let Some(source) = source else {
            continue;
        };
        let wanted: Vec<_> = ranges.iter().map(|r| (r[0].into(), r[1].into())).collect();
        let samples = crate::audio::decode_meeting_ranges(
            env.lib,
            env.decoders,
            meeting,
            source,
            &wanted,
            &mut checked,
        )?;
        let rate = f64::from(crate::audio::TARGET_RATE);
        let duration = samples.total() as f64 / rate;
        let offset = source.offset_s;
        embed_track_ranges(&mut out, &track, ranges, embedder, |range| {
            let a = (f64::from(range[0]) - offset).max(0.0).min(duration);
            let b = (f64::from(range[1]) - offset).max(a).min(duration);
            let first = ((a * rate) as usize).min(samples.total());
            let last = ((b * rate) as usize).min(samples.total());
            samples.part(first..last).map(std::borrow::Cow::Borrowed)
        })?;
    }
    Ok(out)
}

fn embed_track_ranges<'a>(
    out: &mut RangeEmbeddings,
    track: &str,
    ranges: Vec<[f32; 2]>,
    embedder: &dyn SpeakerEmbedder,
    mut read_clip: impl FnMut([f32; 2]) -> Result<std::borrow::Cow<'a, [f32]>>,
) -> Result<()> {
    for range in ranges {
        let clip = read_clip(range)?;
        if clip.is_empty() {
            continue;
        }
        let embedded = crate::analyze::embed_clip_parts(&clip, embedder)?;
        let vectors: Vec<&[f32]> = embedded
            .iter()
            .map(|(_, vector)| vector.as_slice())
            .collect();
        if let Some(vector) = broscribe_core::identity::mean_normalized(&vectors) {
            out.insert(track, range, vector);
        }
    }
    Ok(())
}

/// Embeds each of the [`alignment::agreed_clean_ranges`] of the speakers
/// `names` name, one range at a time, from `track_audio(track)`: that track's
/// 16 kHz samples and its offset in meeting time (`None`: unavailable).
/// Ranges the embedder finds too short are left out.
pub(crate) fn embed_caption_ranges<'a>(
    meeting: &Meeting,
    names: &[CaptionNaming],
    embedder: &dyn SpeakerEmbedder,
    track_audio: impl FnMut(&str) -> Result<Option<(Cow<'a, [f32]>, f64)>>,
) -> Result<RangeEmbeddings> {
    let mut wanted: BTreeMap<String, Vec<[f32; 2]>> = BTreeMap::new();
    for naming in names {
        if let Some(speaker) = meeting.speaker(naming.speaker_id) {
            wanted
                .entry(speaker.track.clone())
                .or_default()
                .extend(alignment::agreed_clean_ranges(speaker, naming));
        }
    }
    embed_wanted_ranges(wanted, embedder, track_audio)
}

/// Embeds the agreed clean ranges of UI-activity namings, outside the library
/// lock.
pub(crate) fn embed_activity_ranges<'a>(
    meeting: &Meeting,
    names: &[ActivityNaming],
    embedder: &dyn SpeakerEmbedder,
    track_audio: impl FnMut(&str) -> Result<Option<(Cow<'a, [f32]>, f64)>>,
) -> Result<RangeEmbeddings> {
    let mut wanted: BTreeMap<String, Vec<[f32; 2]>> = BTreeMap::new();
    for naming in names {
        if naming.source == broscribe_readers::ActivitySource::SoleVisiblePresence {
            continue;
        }
        if let Some(speaker) = meeting.speaker(naming.speaker_id) {
            wanted
                .entry(speaker.track.clone())
                .or_default()
                .extend(activity::agreed_clean_ranges(speaker, naming));
        }
    }
    embed_wanted_ranges(wanted, embedder, track_audio)
}

fn embed_wanted_ranges<'a>(
    wanted: BTreeMap<String, Vec<[f32; 2]>>,
    embedder: &dyn SpeakerEmbedder,
    mut track_audio: impl FnMut(&str) -> Result<Option<(Cow<'a, [f32]>, f64)>>,
) -> Result<RangeEmbeddings> {
    let mut out = RangeEmbeddings::new(embedder.model_id());
    for (track, mut ranges) in wanted {
        ranges.sort_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])));
        ranges.dedup();
        let Some((samples, offset)) = track_audio(&track)? else {
            continue;
        };
        for range in ranges {
            let shifted = (f64::from(range[0]) - offset, f64::from(range[1]) - offset);
            let embedded = crate::analyze::embed_ranges(&samples, &[shifted], embedder)?;
            let vectors: Vec<&[f32]> = embedded
                .iter()
                .map(|(_, vector)| vector.as_slice())
                .collect();
            if let Some(vector) = broscribe_core::identity::mean_normalized(&vectors) {
                out.insert(&track, range, vector);
            }
        }
    }
    Ok(out)
}

fn meeting_setup(meeting: &Meeting) -> broscribe_dsp::Setup {
    meeting
        .setup
        .as_deref()
        .and_then(|s| s.parse::<broscribe_dsp::Setup>().ok())
        .unwrap_or_else(|| broscribe_dsp::SetupRules::builtin().fallback)
}

/// Every speaker's assignment, before a change [`speaker_changes`] compares.
pub(crate) fn speaker_states(meeting: &Meeting) -> Vec<(SpeakerId, ops::SpeakerState)> {
    meeting
        .speakers
        .iter()
        .map(|s| (s.id, ops::SpeakerState::of(s)))
        .collect()
}

/// The speakers of `meeting` whose assignment or person differs from `before`.
pub(crate) fn speaker_changes(
    meeting: &Meeting,
    before: Vec<(SpeakerId, ops::SpeakerState)>,
) -> Vec<ops::SpeakerChange> {
    before
        .into_iter()
        .filter_map(|(speaker_id, before)| {
            let after = ops::SpeakerState::of(meeting.speaker(speaker_id)?);
            (before.assignment != after.assignment || before.person_id != after.person_id).then(
                || ops::SpeakerChange {
                    meeting_id: meeting.id.clone(),
                    speaker_id,
                    before,
                    after,
                },
            )
        })
        .collect()
}

/// Shared forget-tombstone filter for caption and UI-activity namings.
#[allow(clippy::too_many_arguments)]
fn drop_forgotten_with<'a, T: Clone>(
    lib: &Library,
    people: &'a [Person],
    meeting: &Meeting,
    roster: &[RosterMember],
    names: &[T],
    evidence: &str,
    name_of: impl Fn(&T) -> &str,
    is_self: impl Fn(&T) -> bool,
    match_person: impl Fn(&T, &'a [Person], &[RosterMember], &Meeting) -> Candidate<&'a Person>,
) -> Result<Vec<T>> {
    let mut kept = Vec::with_capacity(names.len());
    for naming in names {
        let name = name_of(naming);
        let own = is_self(naming);
        let (link, matched) = broscribe_readers::evidence::reader_match(
            meeting,
            (!own).then_some(name),
            evidence,
            people,
            || match_person(naming, people, roster, meeting),
        );
        let person = matched.unique();
        if let Candidate::One(row) = link
            && person.is_none()
        {
            if evidence == "captions"
                && let Some(id) = &row.person_id
            {
                tracing::warn!(
                    meeting = %meeting.id,
                    person = %id,
                    "caption participant links a person missing from the library; \
                     skipping its caption naming"
                );
            }
            continue;
        }
        // A disputed link still vetoes pooling that voice. Never let a
        // namesake's tombstone remove the veto.
        let unlinked = matches!(link, Candidate::Unknown).then_some((name, own));
        if broscribe_readers::evidence::identity_is_current(lib, meeting, roster, unlinked, person)?
        {
            kept.push(naming.clone());
        }
    }
    Ok(kept)
}

/// The namings of `names` whose identity was not forgotten since `meeting`
/// started; recording and replay both filter through it. A naming is dropped
/// when the caption participant an earlier pass linked lost its person, or a
/// forget tombstone matches the linked person (ID, names, e-mails) or,
/// without a link, the caption name (normalised as caption matching does),
/// the roster's e-mail for it or the person it matches. `people` is the
/// library's people.
pub(crate) fn drop_forgotten(
    lib: &Library,
    people: &[Person],
    meeting: &Meeting,
    roster: &[RosterMember],
    names: &[CaptionNaming],
) -> Result<Vec<CaptionNaming>> {
    drop_forgotten_with(
        lib,
        people,
        meeting,
        roster,
        names,
        "captions",
        |n| &n.name,
        |n| n.is_self,
        |n, people, roster, _| alignment::caption_candidate(n, people, roster),
    )
}

/// Drops UI-activity namings whose identity was forgotten since `meeting`
/// started, matching [`drop_forgotten`].
pub(crate) fn drop_forgotten_activity(
    lib: &Library,
    people: &[Person],
    meeting: &Meeting,
    roster: &[RosterMember],
    names: &[ActivityNaming],
) -> Result<Vec<ActivityNaming>> {
    drop_forgotten_with(
        lib,
        people,
        meeting,
        roster,
        names,
        "ui_activity",
        |n| &n.name,
        |_| false,
        |n, people, roster, meeting| {
            activity::activity_candidate(&n.name, people, roster, &meeting.participants)
        },
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use broscribe_core::ledger::{Kind, Owner};
    use broscribe_core::schema::Person;
    use broscribe_core::schema::{Assignment, Strength, VoiceprintKind};
    use broscribe_core::{MeetingId, SpeakerId, ops};
    use broscribe_models::ModelSet;
    use broscribe_models::fakes::FakeAsr;

    use super::*;
    use crate::import::{ImportOptions, import_file};
    use crate::reprocess::{ReprocessOptions, reprocess};
    use crate::testutil::{Fixture, models};

    const WORDS: [&str; 4] = ["alpha", "beta", "gamma", "delta"];

    pub(crate) fn caption_models() -> ModelSet {
        let mut set = models();
        set.asr = Box::new(FakeAsr::new(&WORDS));
        set
    }

    /// Voice 0 for 4 s, a pause, then voice 1 for 4 s; the saved captions
    /// name the second voice (an invented person) while it speaks.
    pub(crate) fn caption_named_meeting(fx: &Fixture) -> MeetingId {
        caption_meeting(fx, "Niko Example")
    }

    /// [`caption_named_meeting`] with captions reading `speaker_name`.
    fn caption_meeting(fx: &Fixture, speaker_name: &str) -> MeetingId {
        let id = import_captioned(fx, speaker_name);
        // The record path's naming, on the imported transcript.
        let embeddings = caption_embeddings(fx, &id);
        let (named, _) = ops::with_index(&fx.lib, |tx, index| {
            realign(tx, index, &id, &embeddings, &[], UiSpeakerNaming::Auto)
        })
        .unwrap();
        assert_eq!(named, 1);
        id
    }

    /// What reprocessing embeds outside the lock, for the stored analysis.
    pub(crate) fn caption_embeddings(fx: &Fixture, id: &MeetingId) -> RangeEmbeddings {
        let meeting = fx.lib.load_meeting(id).unwrap();
        embed_saved_captions_with_staged(
            &fx.env(),
            &meeting,
            &[],
            caption_models().embedder.as_ref(),
            None,
        )
        .unwrap()
    }

    /// Imports the two-voice recording and saves captions reading
    /// `speaker_name` while the second voice speaks, without naming anyone.
    pub(crate) fn import_captioned(fx: &Fixture, speaker_name: &str) -> MeetingId {
        import_captioned_turns(
            fx,
            speaker_name,
            &[(Some(0), 4.0), (None, 1.0), (Some(1), 4.0), (None, 1.0)],
        )
    }

    /// [`import_captioned`] of a recording of `turns`; the captions still
    /// cover 5.5–8.5 s only.
    pub(crate) fn import_captioned_turns(
        fx: &Fixture,
        speaker_name: &str,
        turns: &[(Option<usize>, f64)],
    ) -> MeetingId {
        let wav = fx.wav("captions.wav", turns);
        let id = import_file(
            &fx.env(),
            &mut caption_models(),
            &wav,
            &ImportOptions::default(),
        )
        .unwrap()
        .meeting_id;
        write_saved_captions(fx, &id, saved_caption(speaker_name, 5.5));
        id
    }

    pub(crate) fn saved_caption(speaker_name: &str, start_s: f64) -> String {
        let event = broscribe_readers::ReaderEvent::Caption(broscribe_readers::CaptionEvent {
            caption_id: format!("synthetic-caption-{start_s}"),
            revision: 1,
            speaker_name: speaker_name.into(),
            is_self: false,
            text: WORDS.join(" "),
            observed_s: start_s + 3.0,
            start_s,
            end_s: start_s + 3.0,
        });
        format!("{}\n", serde_json::to_string(&event).unwrap())
    }

    pub(crate) fn write_saved_captions(fx: &Fixture, id: &MeetingId, captions: String) {
        let path = fx.lib.meeting_dir(id).unwrap().join("captions.jsonl");
        std::fs::write(&path, &captions).unwrap();
        Store::library(fx.lib.root())
            .record_mark(
                &Owner::Meeting(id.clone()),
                &path,
                Kind::Sidecar,
                broscribe_core::ledger::full_bytes_mark(captions.as_bytes()),
            )
            .unwrap();
    }

    pub(crate) fn niko(fx: &Fixture) -> Person {
        fx.lib
            .list_people()
            .unwrap()
            .into_iter()
            .find(|p| p.name == "Niko Example")
            .unwrap()
    }

    pub(crate) fn second_voice(fx: &Fixture, id: &MeetingId) -> broscribe_core::schema::Speaker {
        let meeting = fx.lib.load_meeting(id).unwrap();
        let speaker = meeting
            .segments
            .iter()
            .find(|s| s.start <= 7.0 && s.end >= 7.0)
            .and_then(|s| s.speaker)
            .unwrap();
        meeting.speaker(speaker).unwrap().clone()
    }

    fn visual_meeting(fx: &Fixture, caption: Option<&str>) -> Meeting {
        use broscribe_readers::{ActivitySignal, ReaderEvent, SpeakerActivityEvent};

        let wav = fx.wav(
            "visual.wav",
            &[
                (Some(1), 4.),
                (None, 1.),
                (Some(1), 4.),
                (None, 1.),
                (Some(1), 4.),
                (None, 1.),
            ],
        );
        let id = import_file(
            &fx.env(),
            &mut caption_models(),
            &wav,
            &ImportOptions::default(),
        )
        .unwrap()
        .meeting_id;
        let m = fx.lib.load_meeting(&id).unwrap();
        assert_eq!(m.speakers.len(), 1);
        let cue = ReaderEvent::SpeakerActivity(SpeakerActivityEvent {
            participant_key: "sam example".into(),
            display_name: "Sam Example".into(),
            is_self: false,
            signal: ActivitySignal::Speaking,
            methods: Default::default(),
            start_s: 0.,
            end_s: 15.,
        });
        let events = format!(
            "{}{}\n",
            caption
                .map(|name| saved_caption(name, 5.5))
                .unwrap_or_default(),
            serde_json::to_string(&cue).unwrap()
        );
        write_saved_captions(fx, &m.id, events);
        m
    }

    #[test]
    fn conflicting_visual_votes_leave_no_profile_or_link_on_replay() {
        let fx = Fixture::new();
        let m = visual_meeting(&fx, Some("Niko Example"));
        for _ in 0..2 {
            crate::reresolve::re_resolve(&fx.lib, "fake", None).unwrap();
            let checked = fx.lib.load_meeting(&m.id).unwrap();
            assert_eq!(checked.speakers[0].assignment, Assignment::None);
            assert!(checked.speakers[0].has_caption_dispute());
            assert!(checked.participants.is_empty());
            assert!(fx.lib.list_people().unwrap().is_empty());
            assert_eq!(checked.segments, m.segments);
        }
    }

    #[test]
    fn visual_votes_ignore_ui_suffixes_but_not_distinct_profiles() {
        use broscribe_core::schema::AutoNameSource::{Captions, UiActivity};
        let tile = "Sam Example";
        let host = "Sam Example (Host)";
        let unverified = "Sam Example Unverified";
        for (caption, known, source) in [
            ("Sam Example (she/her)", vec![], Some(Captions)),
            (host, vec![tile], Some(Captions)),
            (unverified, vec![unverified], Some(Captions)),
            (host, vec![tile, host], None),
            (host, vec!["Other Example"], Some(UiActivity)),
        ] {
            let fx = Fixture::new();
            let m = visual_meeting(&fx, Some(caption));
            for name in &known {
                let mut person = Person::new(fx.lib.new_person_id(), *name);
                if source == Some(UiActivity) {
                    person.emails.push("sam.example@example.invalid".into());
                }
                fx.lib.write(|tx| tx.save_person(&person)).unwrap();
            }
            crate::reresolve::re_resolve(&fx.lib, "fake", None).unwrap();
            let checked = second_voice(&fx, &m.id);
            let people = fx.lib.list_people().unwrap();
            assert_eq!(people.len(), known.len().max(1), "{caption}");
            assert_eq!(checked.auto_source, source, "{caption}");
            if source.is_none() {
                assert!(checked.has_caption_dispute());
                assert!(checked.named_person().is_none());
            } else {
                assert_eq!(checked.named_person(), Some(&people[0].id), "{caption}");
            }
        }
    }

    #[test]
    fn visual_votes_follow_activity_mode_and_recheck_prior_names() {
        use broscribe_core::schema::AutoNameSource;
        let fx = Fixture::new();
        let m = visual_meeting(&fx, Some("Niko Example"));
        let resolve = |mode| {
            crate::reresolve::re_resolve_with_live(
                &fx.lib,
                "fake",
                None,
                &Default::default(),
                mode,
            )
            .unwrap();
            second_voice(&fx, &m.id)
        };
        let named = resolve(UiSpeakerNaming::Off);
        assert_eq!(named.auto_source, Some(AutoNameSource::Captions));
        let preview = crate::reresolve::plan(&fx.lib, "fake", None).unwrap();
        assert_eq!(preview[0].changes[0].after.assignment, Assignment::None);
        assert_eq!(second_voice(&fx, &m.id), named);
        assert!(resolve(UiSpeakerNaming::Auto).has_caption_dispute());
        assert_eq!(
            resolve(UiSpeakerNaming::Suggest).named_person(),
            named.named_person()
        );
        assert_eq!(fx.lib.list_people().unwrap().len(), 1);
    }

    #[test]
    fn forgetting_a_caption_releases_conflicting_visual_votes() {
        use broscribe_core::schema::AutoNameSource;
        for voice in [true, false] {
            let fx = fixture_with_auto_naming_and_grouping();
            let m = visual_meeting(&fx, Some("Niko Example"));
            let niko = Person::new(fx.lib.new_person_id(), "Niko Example");
            let sam = Person::new(fx.lib.new_person_id(), "Sam Example");
            ops::with_index(&fx.lib, |tx, idx| {
                for p in [&niko, &sam] {
                    tx.save_person(p)?;
                    idx.upsert_person(tx, p)?;
                }
                Ok(())
            })
            .unwrap();
            let model = caption_models().embedder.model_id().to_owned();
            let resolve = || {
                let thresholds = &fx.config.identity[&fx.config.profile.speaker_embedding];
                crate::reresolve::re_resolve(
                    &fx.lib,
                    if voice { &model } else { "different-model" },
                    Some(thresholds),
                )
                .unwrap();
                second_voice(&fx, &m.id)
            };
            assert!(resolve().has_caption_dispute());
            ops::with_index(&fx.lib, |tx, idx| {
                ops::forget_person(tx, idx, niko.id.as_str())
            })
            .unwrap();
            if voice {
                confirm_voice_in_another_meeting(&fx, &sam, 1.);
            }
            let checked = resolve();
            assert_eq!(checked.named_person(), Some(&sam.id));
            assert_eq!(
                checked.auto_source,
                Some(if voice {
                    AutoNameSource::Voice
                } else {
                    AutoNameSource::UiActivity
                })
            );
            assert!(!checked.has_caption_hold());
        }
    }

    #[test]
    fn undo_rejection_after_visual_votes_replace_an_automatic_name() {
        use broscribe_core::schema::AutoNameSource;
        let fx = Fixture::new();
        let model = caption_models().embedder.model_id().to_owned();
        let mut m = visual_meeting(&fx, None);
        let prior = Person::new(fx.lib.new_person_id(), "Rae Example");
        let s = &mut m.speakers[0];
        let id = s.id;
        s.assignment = Assignment::Auto;
        s.person_id = Some(prior.id.clone());
        s.auto_source = Some(AutoNameSource::Voice);
        s.score = Some(0.99);
        let (_, edit) = ops::with_index(&fx.lib, |tx, idx| {
            tx.save_person(&prior)?;
            tx.save_meeting(&m)?;
            ops::record_review_edit(tx, idx, &model, |tx, idx| {
                ops::reject_suggestion(tx, idx, &m.id, id, None, &model, None)
            })
        })
        .unwrap();
        crate::reresolve::re_resolve(&fx.lib, &model, None).unwrap();
        let replacement = second_voice(&fx, &m.id);
        assert_eq!(replacement.auto_source, Some(AutoNameSource::UiActivity));
        let mut edit = edit.unwrap();
        edit.replay(&fx.lib, false).unwrap();
        assert_eq!(second_voice(&fx, &m.id), m.speakers[0]);
        edit.replay(&fx.lib, true).unwrap();
        crate::reresolve::re_resolve(&fx.lib, &model, None).unwrap();
        assert_eq!(second_voice(&fx, &m.id), replacement);
    }

    #[test]
    fn undo_unconfirm_after_visual_votes_are_replayed() {
        use UiSpeakerNaming::{Auto, Suggest};
        let model = caption_models().embedder.model_id().to_owned();
        for (caption, mode, weak) in [
            (None, Auto, false),
            (Some("Niko Example"), Auto, false),
            (None, Suggest, false),
            (Some("Niko Example"), Auto, true),
        ] {
            let fx = Fixture::new();
            let m = visual_meeting(&fx, caption);
            let speaker = m.speakers[0].id;
            if weak {
                confirm_second_voice(&fx);
            }
            if mode == Suggest {
                let sam = Person::new(fx.lib.new_person_id(), "Sam Example");
                fx.lib.write(|tx| tx.save_person(&sam)).unwrap();
            }
            let chosen = Person::new(fx.lib.new_person_id(), "Rae Example");
            ops::with_index(&fx.lib, |tx, idx| {
                tx.save_person(&chosen)?;
                ops::name_speaker(
                    tx,
                    idx,
                    &m.id,
                    speaker,
                    chosen.id.as_str(),
                    Vec::new(),
                    &model,
                )
            })
            .unwrap();
            let resolve = || {
                crate::reresolve::re_resolve_with_live(
                    &fx.lib,
                    &model,
                    None,
                    &Default::default(),
                    mode,
                )
                .unwrap()
            };
            resolve();
            assert_eq!(second_voice(&fx, &m.id).assignment, Assignment::Confirmed);
            let (_, mut edit) = ops::with_index(&fx.lib, |tx, idx| {
                ops::record_review_edit(tx, idx, &model, |tx, idx| {
                    ops::unconfirm_speaker(
                        tx,
                        idx,
                        &m.id,
                        speaker,
                        Some(chosen.id.as_str()),
                        &model,
                        None,
                    )
                })
            })
            .unwrap();
            if weak {
                let pending = second_voice(&fx, &m.id);
                assert_eq!(pending.assignment, Assignment::Suggested);
                assert!(!pending.has_caption_hold());
            }
            resolve();
            let reviewed = second_voice(&fx, &m.id);
            if caption.is_some() {
                assert!(reviewed.has_caption_dispute());
            } else {
                assert_eq!(
                    reviewed.auto_source,
                    Some(broscribe_core::schema::AutoNameSource::UiActivity)
                );
            }
            let edit = edit.as_mut().unwrap();
            edit.replay(&fx.lib, false)
                .unwrap_or_else(|e| panic!("mode {mode:?}, caption {caption:?}, weak {weak}: {e}"));
            let restored = second_voice(&fx, &m.id);
            assert_eq!(restored.assignment, Assignment::Confirmed);
            assert_eq!(restored.named_person(), Some(&chosen.id));
            edit.replay(&fx.lib, true).unwrap();
            resolve();
            assert_eq!(second_voice(&fx, &m.id), reviewed);
        }
    }

    #[test]
    fn grouped_activity_respects_each_members_identity_and_rejections() {
        use broscribe_core::schema::{AutoNameSource, Centroid, Segment, Source, Speaker};
        use broscribe_readers::{ActivitySignal, ReaderEvent, SpeakerActivityEvent};

        let fx = Fixture::new();
        let mut m = Meeting::new(
            MeetingId::random(),
            Source::Import,
            broscribe_core::schema::now(),
        );
        m.duration_s = 19.;
        m.models.speaker_embedding = Some("test".into());
        for (n, start, end) in [(1, 0., 10.), (2, 10., 19.)] {
            let id = SpeakerId::new(n).unwrap();
            let mut s = Speaker::new(id, "system");
            s.talk_s = end - start;
            let mut c = Centroid::new("test", &[1., 0.], 1);
            c.ranges.push([start as f32, end as f32]);
            s.centroid = Some(c);
            m.speakers.push(s);
            m.segments
                .push(Segment::new(n, "system", Some(id), start, end, "turn"));
        }
        fx.lib
            .write(|tx| {
                tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)
            })
            .unwrap();
        let dir = fx.lib.meeting_dir(&m.id).unwrap();
        let mut body = String::new();
        for (name, start_s) in [("Niko Example", 5.3), ("Sam Example", 17.8)] {
            let event = ReaderEvent::SpeakerActivity(SpeakerActivityEvent {
                participant_key: name.to_lowercase(),
                display_name: name.into(),
                is_self: false,
                signal: ActivitySignal::Speaking,
                methods: Default::default(),
                start_s,
                end_s: 19.,
            });
            body.push_str(&serde_json::to_string(&event).unwrap());
            body.push('\n');
        }
        write_saved_captions(&fx, &m.id, body);
        // After removing the disputed tail, neither voice reaches 8 s.
        // Only the provisional group has enough evidence for a name.
        let thresholds = broscribe_core::config::Thresholds {
            auto_merge: Some(0.95),
            ..Default::default()
        };
        let mut probe = m.clone();
        ops::apply_auto_groups(&mut probe, "test", Some(&thresholds), &Default::default()).unwrap();
        let groups = probe.speaker_groups;
        assert_eq!(groups.len(), 1);
        let agreed = [[5., 10.], [10., 17.5]];
        let mut embeddings = RangeEmbeddings::new("test");
        for range in agreed {
            embeddings.insert("system", range, vec![1., 0.]);
        }
        let person = Person::new(fx.lib.new_person_id(), "Niko Example");
        let replay = |mut meeting: Meeting| {
            let mut writes = CaptionWrites::default();
            let mut people = vec![person.clone()];
            let pending = plan_saved_captions(
                &fx.lib,
                &dir,
                &mut people,
                &mut meeting,
                &embeddings,
                &groups,
                UiSpeakerNaming::Auto,
                &mut writes,
            )
            .unwrap();
            ops::apply_auto_groups(&mut meeting, "test", Some(&thresholds), &Default::default())
                .unwrap();
            pending
                .grouped
                .unwrap()
                .plan(&fx.lib, &mut meeting, &mut people, &embeddings, &mut writes)
                .unwrap();
            if let Some((_, print)) = writes.prints.first() {
                assert!(
                    meeting.roster_floor().unwrap() <= ops::effective_speakers(&meeting).count()
                );
                assert_eq!(print.source.ranges, agreed);
            }
            (meeting.speakers[0].person_id.clone(), writes.prints.len())
        };
        // Linking the first remote participant requires room for the user too.
        assert_eq!(replay(m.clone()), (None, 0), "roster needs two voices");
        m.speakers
            .push(Speaker::new(SpeakerId::new(3).unwrap(), "mic"));
        assert_eq!(replay(m.clone()), (Some(person.id.clone()), 1));
        m.not_same.push([m.speakers[0].id, m.speakers[1].id]);
        assert_eq!(replay(m.clone()), (None, 0), "group did not survive");
        m.not_same.clear();
        m.speakers[1].rejected_person_ids.push(person.id.clone());
        assert_eq!(replay(m.clone()), (None, 0), "member rejected this name");
        m.speakers[1].rejected_person_ids.clear();
        m.speakers[1].assignment = Assignment::Auto;
        m.speakers[1].auto_source = Some(AutoNameSource::Captions);
        m.speakers[1].person_id = Some(fx.lib.new_person_id());
        assert_eq!(replay(m), (None, 0), "member has a caption name");
    }

    #[test]
    fn r68_unproven_saved_captions_do_not_name_or_teach() {
        for changed in [false, true] {
            let fx = Fixture::new();
            let id = import_captioned(&fx, "Niko Example");
            let path = fx.lib.meeting_dir(&id).unwrap().join("captions.jsonl");
            if changed {
                let mut bytes = std::fs::read(&path).unwrap();
                bytes.push(b'\n');
                std::fs::write(&path, bytes).unwrap();
            } else {
                let store = Store::library(fx.lib.root());
                store
                    .update(&Owner::Meeting(id.clone()), |ledger| {
                        ledger.entries.retain(|entry| store.resolve(entry) != path);
                    })
                    .unwrap();
            }
            let bytes = std::fs::read(&path).unwrap();
            let embeddings = caption_embeddings(&fx, &id);
            assert!(embeddings.is_empty(), "changed={changed}");
            let (named, kept) = ops::with_index(&fx.lib, |tx, index| {
                realign(tx, index, &id, &embeddings, &[], UiSpeakerNaming::Auto)
            })
            .unwrap();
            assert_eq!(named, 0, "changed={changed}");
            assert_eq!(kept.as_deref(), Some(path.as_path()));
            assert!(second_voice(&fx, &id).person_id.is_none());
            assert!(fx.lib.list_people().unwrap().is_empty());
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn r69_reprocess_reports_unproven_saved_captions() {
        let fx = Fixture::new();
        let id = import_captioned(&fx, "Niko Example");
        let path = fx.lib.meeting_dir(&id).unwrap().join("captions.jsonl");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.push(b'\n');
        std::fs::write(&path, &bytes).unwrap();

        reprocess_captions(&fx, &id);
        assert!(second_voice(&fx, &id).person_id.is_none());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let activity =
            broscribe_core::activity::snapshot(&fx.lib, &fx.probe, broscribe_core::schema::now())
                .unwrap();
        let row = activity
            .items
            .iter()
            .find(|row| row.id == "saved-captions")
            .expect("reprocessing should publish a kept-captions receipt");
        assert!(
            row.progress
                .words
                .contains("Kept captions.jsonl in place without using it.")
        );
        assert!(
            activity.cleanup_details[&row.id]
                .text
                .contains(path.to_str().unwrap())
        );
    }

    #[test]
    fn r71_current_captions_require_the_original_ledger() {
        let fx = Fixture::new();
        let id = import_captioned(&fx, "Niko Example");
        let model = caption_models().embedder.model_id().to_owned();
        let dir = fx.lib.meeting_dir(&id).unwrap();
        let path = dir.join("captions.jsonl");
        let changed = std::fs::read_to_string(&path)
            .unwrap()
            .replace("Niko Example", "Mara Example");
        std::fs::write(&path, &changed).unwrap();
        let store = Store::library(fx.lib.root());
        let owner = Owner::Meeting(id.clone());
        assert!(
            store
                .read_meeting_sidecar(&id, &dir, "captions.jsonl")
                .is_none()
        );
        std::fs::remove_file(store.file(&owner)).unwrap();
        for migrate in [false, true] {
            if migrate {
                std::fs::remove_file(store.base().join(".ledger/.migrated")).unwrap();
            }
            crate::reresolve::re_resolve(&fx.lib, &model, None).unwrap();
            assert!(second_voice(&fx, &id).person_id.is_none());
            assert!(fx.lib.list_people().unwrap().is_empty());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), changed);
        }
    }

    fn changed_caption_paths(fx: &Fixture) -> Vec<PathBuf> {
        let meetings = [
            import_captioned(fx, "Niko Example"),
            import_captioned_turns(
                fx,
                "Niko Example",
                &[(Some(0), 4.0), (None, 1.0), (Some(1), 4.0), (None, 2.0)],
            ),
        ];
        meetings
            .iter()
            .map(|id| {
                let path = fx.lib.meeting_dir(id).unwrap().join("captions.jsonl");
                std::fs::write(&path, "changed").unwrap();
                path
            })
            .collect()
    }

    #[test]
    fn r71_recheck_receipt_includes_both_meetings() {
        for confirmed in [false, true] {
            let fx = Fixture::new();
            let paths = changed_caption_paths(&fx);
            let mut config = fx.config.clone();
            config.profile.speaker_embedding = caption_models().embedder.model_id().to_owned();
            let model = &config.profile.speaker_embedding;
            if confirmed {
                let preview = crate::reresolve::preview(
                    &fx.lib,
                    model,
                    None,
                    &config.live,
                    UiSpeakerNaming::Auto,
                )
                .unwrap();
                crate::reresolve::re_resolve_confirmed(&fx.lib, || {
                    Ok(crate::reresolve::ReresolveAdmission {
                        config,
                        search: String::new(),
                        preview: Some(preview),
                    })
                })
                .unwrap();
            } else {
                crate::reresolve::re_resolve(&fx.lib, model, None).unwrap();
            }
            let snapshot = broscribe_core::activity::snapshot(
                &fx.lib,
                &fx.probe,
                broscribe_core::schema::now(),
            )
            .unwrap();
            let details = &snapshot.cleanup_details["saved-captions"].text;
            for path in paths {
                assert!(details.contains(path.to_str().unwrap()), "{details}");
            }
        }
    }

    #[test]
    fn r71_recheck_receipt_failure_keeps_successful_publication() {
        let mut fx = Fixture::new();
        let data = fx._tmp.path().join("profile");
        fx.lib = fx.lib.clone().with_cleanup_profile(&data);
        changed_caption_paths(&fx);
        let valid = import_captioned_turns(
            &fx,
            "Niko Example",
            &[(Some(0), 4.0), (None, 1.0), (Some(1), 4.0), (None, 3.0)],
        );
        std::fs::create_dir_all(data.join("activity/receipts.lock")).unwrap();

        let model = caption_models().embedder.model_id().to_owned();
        let result = crate::reresolve::re_resolve(&fx.lib, &model, None);
        assert_eq!(second_voice(&fx, &valid).person_id, Some(niko(&fx).id));
        assert_eq!(result.unwrap()[0].meeting_id, valid);
    }

    #[test]
    fn r71_reprocess_receipt_failure_keeps_successful_publication() {
        let mut fx = Fixture::new();
        let data = fx._tmp.path().join("profile");
        fx.lib = fx.lib.clone().with_cleanup_profile(&data);
        let paths = changed_caption_paths(&fx);
        std::fs::create_dir_all(data.join("activity/receipts.lock")).unwrap();
        let mut meeting = fx.lib.load_meeting_at(paths[0].parent().unwrap()).unwrap();
        let transcript = |meeting: &Meeting| {
            meeting
                .segments
                .iter()
                .map(|s| s.text.clone())
                .collect::<Vec<_>>()
        };
        let expected = transcript(&meeting);
        meeting.segments[0].text = "Synthetic obsolete transcript".into();
        fx.lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        let result = reprocess(
            &fx.env(),
            &mut caption_models(),
            &meeting.id,
            Default::default(),
        );
        let saved = fx.lib.load_meeting(&meeting.id).unwrap();
        assert_eq!(transcript(&saved), expected);
        assert!(result.unwrap().skipped.is_none());
    }

    /// Writes a meeting directly to disk in the 0.3.0 (`61279af`) layout:
    /// `meeting.json`, `meeting.md`, `audio.wav`, `roster.json`, `captions.jsonl`
    /// and a caption-learned person with a `VoiceprintKind::Captions` sample,
    /// with no `.ledger/` directory at all.
    fn write_v030_captioned_meeting(fx: &Fixture) -> (MeetingId, broscribe_core::PersonId) {
        use broscribe_core::schema::{
            Handling, Participant, ProcessingStatus, Recording, RecordingState, Segment, Source,
            Speaker, Voiceprint, VoiceprintSource, Voiceprints, now, sha256_hex,
        };
        use broscribe_readers::{CaptionEvent, ReaderEvent, RosterEvent, RosterMember};

        let wav = fx.wav(
            "v030-source.wav",
            &[(Some(0), 4.0), (None, 1.0), (Some(1), 4.0), (None, 1.0)],
        );
        let wav_bytes = std::fs::read(&wav).unwrap();
        let wav_sha = sha256_hex(&wav_bytes);
        let models = caption_models();
        let model_id = models.embedder.model_id().to_owned();
        let samples = crate::audio::decode_16k(fx.env().decoders, &wav)
            .unwrap()
            .samples;
        let c0 = crate::analyze::centroid_of(&samples, &[(0.5, 3.5)], models.embedder.as_ref())
            .unwrap()
            .unwrap();
        let c1 = crate::analyze::centroid_of(&samples, &[(5.5, 8.5)], models.embedder.as_ref())
            .unwrap()
            .unwrap();

        let id = MeetingId::parse("m-030c01").unwrap();
        let person_id = broscribe_core::PersonId::parse("p-030a01").unwrap();
        let (s0, s1) = (SpeakerId::new(1).unwrap(), SpeakerId::new(2).unwrap());
        let created = now();

        let mut meeting = Meeting::new(id.clone(), Source::Recording, created);
        meeting.ledger_tracked = false;
        meeting.title = Some("Legacy sync".into());
        meeting.duration_s = 10.0;
        meeting.processing.status = ProcessingStatus::Done;
        meeting.models.speaker_embedding = Some(model_id.clone());
        meeting.recording = Some(Recording {
            state: RecordingState::Available,
            handling: Handling::Copy,
            path: PathBuf::from("audio.wav"),
            original_path: None,
            sha256: wav_sha.clone(),
            bytes: wav_bytes.len() as u64,
            source_sha256: None,
            sources: vec![],
            retention_override: None,
            delete_after: None,
        });
        let (mut sp0, mut sp1) = (Speaker::new(s0, "system"), Speaker::new(s1, "system"));
        sp0.centroid = Some(c0);
        sp1.person_id = Some(person_id.clone());
        sp1.assignment = Assignment::Auto;
        sp1.centroid = Some(c1.clone());
        meeting.speakers = vec![sp0, sp1];
        meeting.segments = vec![
            Segment {
                original_text: None,
                id: 1,
                track: "system".into(),
                speaker: Some(s0),
                start: 0.5,
                end: 3.5,
                text: "one two three four".into(),
                words: vec![],
                speech_overlap: vec![],
            },
            Segment {
                original_text: None,
                id: 2,
                track: "system".into(),
                speaker: Some(s1),
                start: 5.5,
                end: 8.5,
                text: WORDS.join(" "),
                words: vec![],
                speech_overlap: vec![],
            },
        ];
        meeting.participants.push(Participant {
            name: Some("Niko Example".into()),
            email: Some("niko@example.invalid".into()),
            person_id: Some(person_id.clone()),
            evidence: vec!["captions".into(), "roster".into()],
            is_self: false,
        });

        let dir = fx
            .lib
            .root()
            .join("2026/05")
            .join(format!("2026-05-01-1000-legacy-sync-{}", id.short_hex()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("audio.wav"), &wav_bytes).unwrap();
        std::fs::write(
            dir.join("meeting.json"),
            serde_json::to_vec_pretty(&meeting).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("meeting.md"), "# Legacy sync\n").unwrap();
        let roster = RosterEvent {
            observed_s: 1.0,
            members: vec![RosterMember {
                name: "Niko Example".into(),
                email: Some("niko@example.invalid".into()),
                is_self: false,
            }],
        };
        std::fs::write(
            dir.join("roster.json"),
            serde_json::to_vec_pretty(&roster).unwrap(),
        )
        .unwrap();
        let caption = ReaderEvent::Caption(CaptionEvent {
            caption_id: "v030-caption".into(),
            revision: 1,
            speaker_name: "Niko Example".into(),
            is_self: false,
            text: WORDS.join(" "),
            observed_s: 8.5,
            start_s: 5.5,
            end_s: 8.5,
        });
        std::fs::write(
            dir.join("captions.jsonl"),
            format!("{}\n", serde_json::to_string(&caption).unwrap()),
        )
        .unwrap();

        let mut person = Person::new(person_id.clone(), "Niko Example");
        person.emails.push("niko@example.invalid".into());
        let person_dir = fx.lib.person_dir(&person_id);
        std::fs::create_dir_all(&person_dir).unwrap();
        std::fs::write(
            person_dir.join("person.md"),
            broscribe_core::render::render_person_md(&person, "").unwrap(),
        )
        .unwrap();
        let mut prints = Voiceprints::empty(person_id.clone());
        prints.upsert(vec![Voiceprint {
            id: "vp-v030-cap".into(),
            model: model_id,
            dim: c1.dim,
            vector_b64: c1.vector_b64,
            source: VoiceprintSource {
                kind: VoiceprintKind::Captions,
                meeting_id: Some(id.clone()),
                sha256: Some(wav_sha),
                start: 5.5,
                end: 8.5,
                ranges: vec![[5.5, 8.5]],
                speaker_id: Some(s1),
                speaker_track: None,
                speaker_namespace: meeting.speaker_namespace.clone(),
                line: None,
            },
            device: None,
            strength: Strength::Weak,
            created_at: created,
        }]);
        std::fs::write(
            person_dir.join("voiceprints.json"),
            serde_json::to_vec_pretty(&prints).unwrap(),
        )
        .unwrap();
        assert!(
            !fx.lib
                .root()
                .join(broscribe_core::ledger::LIBRARY_DIR)
                .exists()
        );
        (id, person_id)
    }

    #[test]
    fn r70_preupgrade_captions_survive_recheck_and_reprocess() {
        let fx = Fixture::new();
        let (id, person_id) = write_v030_captioned_meeting(&fx);
        let model = caption_models().embedder.model_id().to_owned();

        // 1. Before any write (no .ledger dir yet), read-only speaker recheck keeps the name.
        let planned = crate::reresolve::plan(&fx.lib, &model, None).unwrap();
        assert!(
            planned.is_empty(),
            "pre-migration plan dropped caption name: {planned:?}"
        );

        // 2. First write triggers ledger migration (migrated = true, sidecars stay unlisted).
        let changed = crate::reresolve::re_resolve(&fx.lib, &model, None).unwrap();
        assert!(
            changed.is_empty(),
            "recheck dropped caption name: {changed:?}"
        );
        assert_eq!(second_voice(&fx, &id).person_id.as_ref(), Some(&person_id));
        assert_eq!(second_voice(&fx, &id).assignment, Assignment::Auto);
        let store = Store::library(fx.lib.root());
        let owner = Owner::Meeting(id.clone());
        let migrated = store.read(&owner).unwrap().expect("migrated ledger");
        assert!(migrated.migrated);
        assert!(!migrated.entries.iter().any(|e| e.kind == Kind::Sidecar));

        // 3. Reprocess keeps the caption name and its caption voiceprint sample, with no notice.
        reprocess_captions(&fx, &id);
        assert_eq!(second_voice(&fx, &id).person_id.as_ref(), Some(&person_id));
        assert!(
            fx.lib
                .load_voiceprints(&person_id)
                .unwrap()
                .embeddings
                .iter()
                .any(|e| e.source.kind == VoiceprintKind::Captions),
            "reprocess dropped the caption voice sample"
        );
        let activity =
            broscribe_core::activity::snapshot(&fx.lib, &fx.probe, broscribe_core::schema::now())
                .unwrap();
        assert!(!activity.items.iter().any(|row| row.id == "saved-captions"));
        let after = store.read(&owner).unwrap().expect("migrated ledger");
        assert!(after.migrated && !after.entries.iter().any(|e| e.kind == Kind::Sidecar));

        // 4. Listed-and-changed captions are still ignored and reported even on a migrated ledger.
        let path = fx.lib.meeting_dir(&id).unwrap().join("captions.jsonl");
        let original = std::fs::read(&path).unwrap();
        store
            .record_mark(
                &owner,
                &path,
                Kind::Sidecar,
                broscribe_core::ledger::full_bytes_mark(&original),
            )
            .unwrap();
        let mut modified = original.clone();
        modified.push(b'\n');
        std::fs::write(&path, &modified).unwrap();
        let embeddings = caption_embeddings(&fx, &id);
        assert!(embeddings.is_empty());
        let (named, kept) = ops::with_index(&fx.lib, |tx, index| {
            realign(tx, index, &id, &embeddings, &[], UiSpeakerNaming::Auto)
        })
        .unwrap();
        assert_eq!(named, 0);
        assert_eq!(kept.as_deref(), Some(path.as_path()));

        // 5. A damaged ledger never falls back to legacy reading.
        std::fs::write(&path, &original).unwrap();
        std::fs::write(store.file(&owner), b"{damaged").unwrap();
        let (named, kept) = ops::with_index(&fx.lib, |tx, index| {
            realign(
                tx,
                index,
                &id,
                &RangeEmbeddings::default(),
                &[],
                UiSpeakerNaming::Auto,
            )
        })
        .unwrap();
        assert_eq!(named, 0);
        assert_eq!(kept.as_deref(), Some(path.as_path()));
    }

    #[test]
    fn r70_renamed_meeting_folder_keeps_verified_captions() {
        let fx = Fixture::new();
        let id = import_captioned(&fx, "Niko Example");
        let model = caption_models().embedder.model_id().to_owned();
        let count = || {
            crate::reresolve::ReresolveCounts::total(
                &crate::reresolve::plan(&fx.lib, &model, None).unwrap(),
            )
            .auto_named
        };
        assert_eq!(count(), 1, "control did not produce an aligned name");

        let old_dir = fx.lib.meeting_dir(&id).unwrap();
        let new_dir = old_dir.with_file_name(format!("renamed-{}", id.short_hex()));
        std::fs::rename(&old_dir, &new_dir).unwrap();

        let store = Store::library(fx.lib.root());
        let ledger_file = store.file(&Owner::Meeting(id.clone()));
        let ledger_before = std::fs::read(&ledger_file).unwrap();

        // Read-only preview resolves the renamed folder in memory without rewriting the ledger.
        let preview = crate::reresolve::preview(
            &fx.lib,
            &model,
            None,
            &Default::default(),
            UiSpeakerNaming::Auto,
        )
        .unwrap();
        assert_eq!(
            crate::reresolve::ReresolveCounts::total(&preview.meetings).auto_named,
            1
        );
        assert_eq!(std::fs::read(&ledger_file).unwrap(), ledger_before);
        assert!(!caption_embeddings(&fx, &id).is_empty());

        // Modified captions and an ambiguous duplicate folder are still refused.
        let renamed_captions = new_dir.join("captions.jsonl");
        let original = std::fs::read(&renamed_captions).unwrap();
        let mut modified = original.clone();
        modified.push(b'\n');
        std::fs::write(&renamed_captions, &modified).unwrap();
        assert_eq!(count(), 0);
        std::fs::write(&renamed_captions, &original).unwrap();
        assert_eq!(count(), 1);
        std::fs::create_dir_all(&old_dir).unwrap();
        assert_eq!(count(), 0);
    }

    #[test]
    fn caption_sample_embeds_only_agreed_clean_speech_and_reembeds_alike() {
        let fx = Fixture::new();
        // The second voice speaks twice; the captions agree with its first turn only.
        let id = import_captioned_turns(
            &fx,
            "Niko Example",
            &[
                (Some(0), 4.0),
                (None, 1.0),
                (Some(1), 4.0),
                (None, 1.0),
                (Some(1), 4.0),
                (None, 1.0),
            ],
        );
        let embeddings = caption_embeddings(&fx, &id);
        let (named, _) = ops::with_index(&fx.lib, |tx, index| {
            realign(tx, index, &id, &embeddings, &[], UiSpeakerNaming::Auto)
        })
        .unwrap();
        assert_eq!(named, 1);
        let person = niko(&fx);
        let speaker = second_voice(&fx, &id);
        assert_eq!(speaker.person_id.as_ref(), Some(&person.id));
        let clean = speaker.centroid.as_ref().unwrap().ranges.clone();
        assert!(
            clean.iter().any(|r| r[0] >= 9.5),
            "the uncaptioned turn is clean speech of the speaker: {clean:?}"
        );
        let sample = fx
            .lib
            .load_voiceprints(&person.id)
            .unwrap()
            .embeddings
            .into_iter()
            .find(|v| v.source.kind == VoiceprintKind::Captions)
            .unwrap();
        let ranges = sample.source.ranges.clone();
        assert!(!ranges.is_empty());
        assert!(
            ranges.iter().all(|r| r[0] >= 4.5 && r[1] <= 9.5),
            "only the agreed turn: {ranges:?}"
        );
        // The vector is the embedding of exactly the recorded ranges.
        let meeting = fx.lib.load_meeting(&id).unwrap();
        let source = &crate::audio::meeting_tracks(&meeting)[0];
        let audio = crate::audio::decode_meeting_track(
            &fx.lib,
            fx.env().decoders,
            &meeting,
            source,
            &mut Default::default(),
        )
        .unwrap();
        let turns: Vec<_> = ranges
            .iter()
            .map(|&[a, b]| (f64::from(a), f64::from(b)))
            .collect();
        let models = caption_models();
        let expected = crate::analyze::centroid_of(&audio, &turns, models.embedder.as_ref())
            .unwrap()
            .unwrap()
            .vector()
            .unwrap();
        let close = |a: &[f32], b: &[f32]| {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-5)
        };
        assert!(close(&sample.vector().unwrap(), &expected));
        // Re-embedding the sample (as after a model switch) rebuilds it.
        fx.lib
            .write(|tx| {
                let mut prints = tx.library().load_voiceprints(&person.id)?;
                for print in &mut prints.embeddings {
                    if print.id == sample.id {
                        print.model = "older-model".into();
                    }
                }
                tx.save_voiceprints(&prints)
            })
            .unwrap();
        crate::reembed(&fx.lib, fx.env().decoders, models.embedder.as_ref()).unwrap();
        let rebuilt = fx
            .lib
            .load_voiceprints(&person.id)
            .unwrap()
            .embeddings
            .into_iter()
            .find(|v| {
                v.source.kind == VoiceprintKind::Captions
                    && v.model == models.embedder.model_id()
                    && v.source.ranges == ranges
            })
            .expect("re-embedded caption sample");
        assert!(close(&rebuilt.vector().unwrap(), &expected));
    }

    #[test]
    fn caption_replay_renames_after_resolution_without_self_matching() {
        let fx = Fixture::new();
        let id = caption_named_meeting(&fx);
        let person = niko(&fx);
        assert_eq!(second_voice(&fx, &id).person_id.as_ref(), Some(&person.id));
        let prints = fx.lib.load_voiceprints(&person.id).unwrap();
        assert!(prints.embeddings.iter().all(|v| {
            v.source.meeting_id.as_ref() == Some(&id) && v.strength == Strength::Weak
        }));
        assert!(
            prints
                .embeddings
                .iter()
                .any(|v| v.source.kind == VoiceprintKind::Captions)
        );
        let model = caption_models().embedder.model_id().to_owned();
        let embeddings = caption_embeddings(&fx, &id);
        ops::with_index(&fx.lib, |tx, index| {
            // A fresh analysis: unassigned speakers, then identity resolution.
            let mut meeting = tx.library().load_meeting(&id)?;
            for speaker in &mut meeting.speakers {
                speaker.person_id = None;
                speaker.assignment = Assignment::None;
                speaker.score = None;
                speaker.suggestion = None;
            }
            crate::finish::finish_meeting_in_memory(
                tx.library(),
                &mut meeting,
                &model,
                None,
                None,
            )?;
            // Only this meeting's own samples exist: they must not name it.
            assert!(meeting.speakers.iter().all(|s| s.person_id.is_none()));
            tx.save_meeting(&meeting)?;
            assert_eq!(
                realign(tx, index, &id, &embeddings, &[], UiSpeakerNaming::Auto)?.0,
                1
            );
            // Idempotent once applied.
            assert_eq!(
                realign(tx, index, &id, &embeddings, &[], UiSpeakerNaming::Auto)?.0,
                0
            );
            Ok(())
        })
        .unwrap();
        let speaker = second_voice(&fx, &id);
        assert_eq!(speaker.person_id.as_ref(), Some(&person.id));
        assert_eq!(speaker.assignment, Assignment::Auto);
        let people = fx.lib.list_people().unwrap();
        assert_eq!(
            people.iter().filter(|p| p.name == "Niko Example").count(),
            1
        );
    }

    #[test]
    fn caption_replay_respects_confirmed_speakers_and_rejections() {
        let fx = Fixture::new();
        let id = caption_named_meeting(&fx);
        let person = niko(&fx);
        let speaker_id: SpeakerId = second_voice(&fx, &id).id;
        let embeddings = caption_embeddings(&fx, &id);
        ops::with_index(&fx.lib, |tx, index| {
            let mut meeting = tx.library().load_meeting(&id)?;
            let speaker = meeting.speaker_mut(speaker_id).unwrap();
            speaker.person_id = None;
            speaker.assignment = Assignment::None;
            speaker.rejected_person_ids = vec![person.id.clone()];
            tx.save_meeting(&meeting)?;
            assert_eq!(
                realign(tx, index, &id, &embeddings, &[], UiSpeakerNaming::Auto)?.0,
                0
            );
            Ok(())
        })
        .unwrap();
        assert!(second_voice(&fx, &id).person_id.is_none());
    }

    #[test]
    fn caption_replay_holds_a_speaker_with_a_different_user_line_name() {
        let fx = Fixture::new();
        let id = caption_named_meeting(&fx);
        let caption_person = niko(&fx);
        let speaker_id = second_voice(&fx, &id).id;
        let person = Person::new(fx.lib.new_person_id(), "Synthetic Blythe");
        let embeddings = caption_embeddings(&fx, &id);
        ops::with_index(&fx.lib, |tx, index| {
            tx.save_person(&person)?;
            index.upsert_person(tx, &person)?;
            let mut meeting = tx.library().load_meeting(&id)?;
            let line = meeting
                .segments
                .iter()
                .find(|s| s.speaker == Some(speaker_id))
                .map(ops::segment_fingerprint)
                .unwrap();
            meeting
                .utterance_people
                .push(broscribe_core::schema::UtterancePerson {
                    track: line.track,
                    start: line.start,
                    end: line.end,
                    text_sha256: line.text_sha256,
                    person_id: person.id.clone(),
                    at: broscribe_core::schema::now(),
                    live_decision: None,
                });
            let speaker = meeting.speaker_mut(speaker_id).unwrap();
            speaker.assignment = Assignment::None;
            speaker.person_id = None;
            tx.save_meeting(&meeting)?;
            tx.save_voiceprints(&broscribe_core::schema::Voiceprints::empty(
                caption_person.id.clone(),
            ))?;
            assert_eq!(
                realign(tx, index, &id, &embeddings, &[], UiSpeakerNaming::Auto)?.0,
                0
            );
            Ok(())
        })
        .unwrap();
        let saved = fx.lib.load_meeting(&id).unwrap();
        let people = broscribe_core::render::PeopleLookup::new(fx.lib.list_people().unwrap());
        assert_eq!(
            saved.speaker(speaker_id).unwrap().assignment,
            Assignment::None
        );
        let assert_derived_conflict = |saved: &Meeting| {
            assert!(saved.review_notes.iter().all(|note| {
                note.source != broscribe_core::schema::ReviewSource::SpeakerIdentity
            }));
            assert!(ops::visible_review_notes(saved, &people).any(|(_, note)| {
                note.source == broscribe_core::schema::ReviewSource::SpeakerIdentity
                    && note.text.contains(&caption_person.name)
                    && note.text.contains(&person.name)
            }));
        };
        assert_derived_conflict(&saved);
        assert!(
            fx.lib
                .load_voiceprints(&caption_person.id)
                .unwrap()
                .embeddings
                .is_empty()
        );
        reprocess_captions(&fx, &id);
        let saved = fx.lib.load_meeting(&id).unwrap();
        assert!(
            saved
                .speakers
                .iter()
                .all(|s| s.named_person() != Some(&caption_person.id))
        );
        assert_derived_conflict(&saved);
    }

    #[test]
    fn reprocess_keeps_caption_name_when_asr_still_matches() {
        let fx = Fixture::new();
        let id = caption_named_meeting(&fx);
        let person = niko(&fx);
        reprocess_captions(&fx, &id);
        let speaker = second_voice(&fx, &id);
        assert_eq!(speaker.person_id.as_ref(), Some(&person.id));
        assert_eq!(speaker.assignment, Assignment::Auto);
        // Replay sees the samples under the reprocessed speaker IDs.
        let prints = fx.lib.load_voiceprints(&person.id).unwrap();
        let mut captions = prints
            .embeddings
            .iter()
            .filter(|v| v.source.kind == VoiceprintKind::Captions)
            .peekable();
        assert!(
            captions.peek().is_some(),
            "missing reprocessed caption sample"
        );
        assert!(captions.all(|v| v.source.speaker_id == Some(speaker.id)));
    }

    fn reprocess_captions(fx: &Fixture, id: &MeetingId) {
        let out = reprocess(
            &fx.env(),
            &mut caption_models(),
            id,
            ReprocessOptions::default(),
        )
        .unwrap();
        assert!(out.skipped.is_none());
    }

    #[test]
    fn reprocess_never_recreates_a_forgotten_caption_person() {
        let fx = Fixture::new();
        let id = caption_named_meeting(&fx);
        let person = niko(&fx);
        ops::with_index(&fx.lib, |tx, index| {
            ops::forget_person(tx, index, person.id.as_str())
        })
        .unwrap();
        reprocess_captions(&fx, &id);
        let people = fx.lib.list_people().unwrap();
        assert!(
            people.iter().all(|p| p.name != "Niko Example"),
            "{people:?}"
        );
        assert!(!fx.lib.person_dir(&person.id).exists());
        for p in &people {
            assert!(
                fx.lib
                    .load_voiceprints(&p.id)
                    .unwrap()
                    .embeddings
                    .iter()
                    .all(|v| v.source.meeting_id.as_ref() != Some(&id))
            );
        }
        assert!(second_voice(&fx, &id).person_id.is_none());
    }

    #[test]
    fn reprocess_never_relearns_a_forgotten_caption_voice() {
        let fx = Fixture::new();
        let id = caption_named_meeting(&fx);
        let person = niko(&fx);
        ops::with_index(&fx.lib, |tx, index| {
            ops::forget_voice(tx, index, person.id.as_str())
        })
        .unwrap();
        reprocess_captions(&fx, &id);
        assert!(
            fx.lib
                .load_voiceprints(&person.id)
                .unwrap()
                .embeddings
                .is_empty()
        );
        assert_ne!(second_voice(&fx, &id).person_id.as_ref(), Some(&person.id));
    }

    /// Links the caption participant of `id` to `me`, as v0.6.0 did.
    fn link_captions_to(fx: &Fixture, id: &MeetingId, me: &Person, evidence: &[&str]) {
        ops::with_index(&fx.lib, |tx, index| {
            let mut meeting = tx.library().load_meeting(id)?;
            for p in &mut meeting.participants {
                p.person_id = Some(me.id.clone());
                p.is_self = evidence.contains(&"calendar");
                p.evidence = evidence.iter().map(|e| (*e).to_owned()).collect();
            }
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
    }

    fn local_user(fx: &Fixture) -> Person {
        let mut me = Person::new(fx.lib.new_person_id(), "Morgan Example");
        me.is_self = true;
        fx.lib.write(|tx| tx.save_person(&me)).unwrap();
        me
    }

    #[test]
    fn reprocess_leaves_an_unproven_caption_link_to_the_local_user_alone() {
        let fx = Fixture::new();
        let id = caption_named_meeting(&fx);
        let (me, person) = (local_user(&fx), niko(&fx));
        ops::with_index(&fx.lib, |tx, index| {
            ops::forget_voice(tx, index, person.id.as_str())
        })
        .unwrap();
        // The link hides the forgotten profile of the same name.
        link_captions_to(&fx, &id, &me, &["captions"]);
        let linked = fx.lib.load_meeting(&id).unwrap().participants;
        reprocess_captions(&fx, &id);
        assert!(second_voice(&fx, &id).person_id.is_none());
        for profile in [&me, &person] {
            let prints = fx.lib.load_voiceprints(&profile.id).unwrap();
            assert!(prints.embeddings.is_empty(), "{}", profile.name);
        }
        assert_eq!(fx.lib.load_meeting(&id).unwrap().participants, linked);
    }

    /// Check speakers cannot resolve a voice without a vector, so it starts from
    /// the saved name. Only a name that rested on the rejected link goes.
    #[test]
    fn recheck_withdraws_the_local_users_name_that_rested_on_an_unproven_link() {
        use broscribe_core::schema::AutoNameSource::{Captions, Voice};
        let own_row = &["calendar", "captions"][..];
        for (assignment, source, evidence, disputed, kept) in [
            (Assignment::Auto, Some(Captions), own_row, false, false),
            (Assignment::Auto, Some(Captions), own_row, true, false),
            (Assignment::Auto, Some(Voice), own_row, true, true),
            (Assignment::Confirmed, None, own_row, true, true),
            // Their merge.
            (
                Assignment::Auto,
                Some(Captions),
                &["captions"][..],
                false,
                true,
            ),
        ] {
            let fx = Fixture::new();
            let id = caption_named_meeting(&fx);
            let me = local_user(&fx);
            let voice = second_voice(&fx, &id).id;
            ops::with_index(&fx.lib, |tx, index| {
                let mut meeting = tx.library().load_meeting(&id)?;
                let original = meeting.participants.clone();
                for p in &mut meeting.participants {
                    p.person_id = Some(me.id.clone());
                    p.is_self = true;
                    p.evidence = evidence.iter().map(|e| (*e).to_owned()).collect();
                }
                if disputed {
                    meeting.participants.extend(original);
                }
                let speaker = meeting.speaker_mut(voice).unwrap();
                speaker.person_id = Some(me.id.clone());
                speaker.assignment = assignment;
                speaker.auto_source = source;
                speaker.centroid = None;
                tx.save_meeting(&meeting)?;
                index.upsert_meeting(tx, &meeting)
            })
            .unwrap();
            let linked = fx.lib.load_meeting(&id).unwrap().participants;
            let model = caption_models().embedder.model_id().to_owned();
            crate::reresolve::re_resolve(&fx.lib, &model, None).unwrap();
            let case = format!("{assignment:?} {source:?} {evidence:?} disputed={disputed}");
            let speaker = second_voice(&fx, &id);
            let expected = if kept {
                (Some(me.id.clone()), assignment)
            } else {
                (None, Assignment::None)
            };
            assert_eq!((speaker.person_id, speaker.assignment), expected, "{case}");
            let prints = fx.lib.load_voiceprints(&me.id).unwrap();
            assert!(prints.embeddings.is_empty(), "{case}");
            assert_eq!(fx.lib.load_meeting(&id).unwrap().participants, linked);
        }
    }

    #[test]
    fn reprocess_keeps_a_caption_person_the_user_merged_into_themselves() {
        let fx = Fixture::new();
        let id = caption_named_meeting(&fx);
        let (me, person) = (local_user(&fx), niko(&fx));
        let model = caption_models().embedder.model_id().to_owned();
        let pair = ops::PersonPair::new(me.id.clone(), person.id.clone());
        let request = ops::MergePeople {
            keep: me.id.clone(),
            source: person.id,
            revision: ops::preview_person_merge(&fx.lib, &pair, &model)
                .unwrap()
                .revision,
        };
        ops::with_index(&fx.lib, |tx, index| {
            ops::merge_people(tx, index, &request, &model, None)
        })
        .unwrap();
        reprocess_captions(&fx, &id);
        assert_eq!(second_voice(&fx, &id).person_id.as_ref(), Some(&me.id));
        // The user's own calendar row, tagged by v0.6.0, is no such proof.
        link_captions_to(&fx, &id, &me, &["calendar", "captions"]);
        reprocess_captions(&fx, &id);
        assert!(second_voice(&fx, &id).person_id.is_none());
    }

    #[test]
    fn reprocess_keeps_a_renamed_caption_person_without_duplicating_it() {
        let fx = Fixture::new();
        let id = caption_named_meeting(&fx);
        let mut person = niko(&fx);
        person.name = "Nikolai Renamed".into();
        ops::with_index(&fx.lib, |tx, index| {
            tx.save_person(&person)?;
            index.upsert_person(tx, &person)
        })
        .unwrap();
        reprocess_captions(&fx, &id);
        let people = fx.lib.list_people().unwrap();
        assert!(
            people.iter().all(|p| p.name != "Niko Example"),
            "{people:?}"
        );
        assert_eq!(second_voice(&fx, &id).person_id.as_ref(), Some(&person.id));
    }

    /// Existing person `name`, named by captions reading `spelling` (no
    /// roster e-mail), is forgotten; reprocessing neither recreates them nor
    /// learns their voice. `legacy` strips the caption link first, as in a
    /// meeting named before links were recorded for existing people, so only
    /// the normalised name tombstones can catch it.
    fn assert_forgotten_existing_person_stays_forgotten(name: &str, spelling: &str, legacy: bool) {
        let fx = Fixture::new();
        let daria = Person::new(fx.lib.new_person_id(), name);
        ops::with_index(&fx.lib, |tx, index| {
            tx.save_person(&daria)?;
            index.upsert_person(tx, &daria)
        })
        .unwrap();
        let id = caption_meeting(&fx, spelling);
        assert_eq!(second_voice(&fx, &id).person_id.as_ref(), Some(&daria.id));
        let linked = |m: &Meeting| {
            m.participants.iter().any(|p| {
                p.person_id.as_ref() == Some(&daria.id)
                    && p.evidence.iter().any(|e| e == "captions")
            })
        };
        assert!(linked(&fx.lib.load_meeting(&id).unwrap()), "{spelling}");
        if legacy {
            ops::with_index(&fx.lib, |tx, index| {
                let mut meeting = tx.library().load_meeting(&id)?;
                meeting
                    .participants
                    .retain(|p| !p.evidence.iter().any(|e| e == "captions"));
                tx.save_meeting(&meeting)?;
                index.upsert_meeting(tx, &meeting)
            })
            .unwrap();
        }
        ops::with_index(&fx.lib, |tx, index| {
            ops::forget_person(tx, index, daria.id.as_str())
        })
        .unwrap();
        reprocess_captions(&fx, &id);
        let people = fx.lib.list_people().unwrap();
        assert!(people.is_empty(), "{spelling} legacy={legacy}: {people:?}");
        assert!(!fx.lib.person_dir(&daria.id).exists());
        assert!(second_voice(&fx, &id).person_id.is_none());
    }

    /// (person name, caption spelling): accents, name order and suffixes,
    /// on either side.
    const SPELLINGS: [(&str, &str); 3] = [
        ("Dária Solís", "Daria Solis"),
        ("Dária Solís", "Solis, Daria"),
        ("Daria Solis", "Solís, Dária (External)"),
    ];

    #[test]
    fn reprocess_never_recreates_a_forgotten_existing_person_named_by_another_spelling() {
        for (name, spelling) in SPELLINGS {
            assert_forgotten_existing_person_stays_forgotten(name, spelling, false);
        }
    }

    #[test]
    fn reprocess_honours_normalised_name_tombstones_without_a_caption_link() {
        for (name, spelling) in SPELLINGS {
            assert_forgotten_existing_person_stays_forgotten(name, spelling, true);
        }
    }

    fn fixture_with_auto_naming_and_grouping() -> Fixture {
        let mut fx = Fixture::new();
        fx.config.identity.insert(
            fx.config.profile.speaker_embedding.clone(),
            broscribe_core::config::Thresholds {
                auto_name: Some(0.8),
                suggest: Some(0.6),
                margin: Some(0.1),
                merge: Some(0.95),
                auto_merge: Some(0.95),
            },
        );
        fx
    }

    fn with_confirmed_second_voice() -> (Fixture, Person) {
        let fx = fixture_with_auto_naming_and_grouping();
        let daria = confirm_second_voice(&fx);
        (fx, daria)
    }

    fn confirm_second_voice(fx: &Fixture) -> Person {
        let daria = Person::new(fx.lib.new_person_id(), "Daria Solis");
        ops::with_index(&fx.lib, |tx, index| {
            tx.save_person(&daria)?;
            index.upsert_person(tx, &daria)
        })
        .unwrap();
        confirm_voice_in_another_meeting(fx, &daria, 1.0);
        daria
    }

    fn confirm_voice_in_another_meeting(fx: &Fixture, daria: &Person, silence: f64) {
        // Another meeting confirms the second voice as Daria.
        let wav = fx.wav("other.wav", &[(Some(1), 4.0), (None, silence)]);
        let other = import_file(
            &fx.env(),
            &mut caption_models(),
            &wav,
            &ImportOptions::default(),
        )
        .unwrap()
        .meeting_id;
        let other_speaker = fx.lib.load_meeting(&other).unwrap().segments[0]
            .speaker
            .unwrap();
        let model = caption_models().embedder.model_id().to_owned();
        ops::with_index(&fx.lib, |tx, index| {
            ops::name_speaker(
                tx,
                index,
                &other,
                other_speaker,
                daria.id.as_str(),
                Vec::new(),
                &model,
            )
        })
        .unwrap();
    }

    // Keep the second voice, inheriting a rejection from the first.
    fn group_with_rejected_member(
        fx: &Fixture,
        id: &MeetingId,
        person: &broscribe_core::PersonId,
    ) -> ops::ReviewEdit {
        let s = second_voice(fx, id).id;
        let model = caption_models().embedder.model_id().to_owned();
        let thresholds = &fx.config.identity[&fx.config.profile.speaker_embedding];
        ops::with_index(&fx.lib, |tx, idx| {
            let mut m = tx.load_meeting(id)?;
            let member = m.speakers.iter_mut().find(|raw| raw.id != s).unwrap();
            member.rejected_person_ids.push(person.clone());
            let member = member.id;
            m.speaker_mut(s).unwrap().talk_s = 100.;
            tx.save_meeting(&m)?;
            idx.upsert_meeting(tx, &m)?;
            let fence = ops::SpeakerFence::of(&m);
            ops::record_review_edit(tx, idx, &model, |tx, idx| {
                ops::group_speakers(
                    tx,
                    idx,
                    id,
                    s,
                    &[member],
                    broscribe_core::schema::GroupOrigin::User,
                    &fence,
                    &model,
                    Some(thresholds),
                )
            })
        })
        .unwrap()
        .1
        .unwrap()
    }

    #[test]
    fn undo_group_after_replay_of_a_members_rejected_caption() {
        for replacement in [true, false] {
            let fx = fixture_with_auto_naming_and_grouping();
            let id = import_captioned(&fx, "Niko Example");
            let model = caption_models().embedder.model_id().to_owned();
            let thresholds = &fx.config.identity[&fx.config.profile.speaker_embedding];
            let recheck =
                || crate::reresolve::re_resolve(&fx.lib, &model, Some(thresholds)).unwrap();
            recheck();
            let original = second_voice(&fx, &id);
            assert_eq!(original.assignment, Assignment::Auto);
            let person = original.person_id.unwrap();
            if replacement {
                confirm_second_voice(&fx);
            }
            let mut edit = group_with_rejected_member(&fx, &id, &person);
            assert_eq!(second_voice(&fx, &id).has_caption_hold(), replacement);
            recheck();
            assert!(
                second_voice(&fx, &id)
                    .identity_conflict
                    .as_ref()
                    .is_some_and(|c| c.rejected)
            );
            edit.replay(&fx.lib, false).unwrap();
            assert_eq!(second_voice(&fx, &id).person_id, Some(person));
            edit.replay(&fx.lib, true).unwrap();
            assert!(second_voice(&fx, &id).named_person().is_none());
        }
    }

    #[derive(Clone, Copy)]
    enum Rejection {
        GroupMember,
        Suggestion,
        Confirmation,
    }

    #[test]
    fn undo_group_inheriting_rejection_of_only_disputed_voice() {
        check_disputed_rejection(Rejection::GroupMember);
    }

    #[test]
    fn undo_rejection_of_only_disputed_voice() {
        check_disputed_rejection(Rejection::Suggestion);
    }

    #[test]
    fn undo_unconfirm_of_the_only_disputed_voice_after_caption_replay() {
        check_disputed_rejection(Rejection::Confirmation);
    }

    fn check_disputed_rejection(rejection: Rejection) {
        let (fx, daria) = with_confirmed_second_voice();
        let id = import_captioned(&fx, "Niko Example");
        let s = second_voice(&fx, &id).id;
        let model = caption_models().embedder.model_id().to_owned();
        let thresholds = &fx.config.identity[&fx.config.profile.speaker_embedding];
        let recheck = || crate::reresolve::re_resolve(&fx.lib, &model, Some(thresholds)).unwrap();
        recheck();
        assert!(second_voice(&fx, &id).has_caption_dispute());
        let mut edit = if matches!(rejection, Rejection::GroupMember) {
            group_with_rejected_member(&fx, &id, &daria.id)
        } else {
            ops::with_index(&fx.lib, |tx, idx| {
                if matches!(rejection, Rejection::Confirmation) {
                    ops::name_speaker(tx, idx, &id, s, daria.id.as_str(), Vec::new(), &model)?;
                    return ops::record_review_edit(tx, idx, &model, |tx, idx| {
                        ops::unconfirm_speaker(
                            tx,
                            idx,
                            &id,
                            s,
                            Some(daria.id.as_str()),
                            &model,
                            Some(thresholds),
                        )
                    })
                    .map(|(_, edit)| edit);
                }
                ops::record_review_edit(tx, idx, &model, |tx, idx| {
                    ops::reject_suggestion(tx, idx, &id, s, None, &model, Some(thresholds))
                })
                .map(|(_, edit)| edit)
            })
            .unwrap()
            .unwrap()
        };
        assert_eq!(second_voice(&fx, &id).assignment, Assignment::None);
        recheck();
        let auto = second_voice(&fx, &id);
        assert_eq!(auto.assignment, Assignment::Auto);
        let caption = auto.person_id.unwrap();
        assert_ne!(caption, daria.id);
        edit.replay(&fx.lib, false).unwrap();
        // Keep the historical label for renames and Forget. It cannot
        // supply an independent roster boost to the withdrawn match.
        let meeting = fx.lib.load_meeting(&id).unwrap();
        assert!(
            meeting
                .participants
                .iter()
                .any(|p| p.person_id.as_ref() == Some(&caption))
        );
        assert!(!meeting.roster_person_ids(true).contains(&caption));
        let restored = second_voice(&fx, &id);
        if matches!(rejection, Rejection::Confirmation) {
            assert_eq!(restored.assignment, Assignment::Confirmed);
            assert_eq!(restored.person_id, Some(daria.id));
        } else {
            assert!(restored.has_caption_dispute());
            assert_eq!(restored.suggestion.unwrap().person_id, daria.id);
        }
        assert!(
            fx.lib
                .load_voiceprints(&caption)
                .unwrap()
                .embeddings
                .is_empty()
        );
        edit.replay(&fx.lib, true).unwrap();
        assert_eq!(second_voice(&fx, &id).assignment, Assignment::None);
        // The same name confirmed by the user is a later decision.
        recheck();
        ops::with_index(&fx.lib, |tx, idx| {
            ops::name_speaker(tx, idx, &id, s, caption.as_str(), Vec::new(), &model)
        })
        .unwrap();
        assert!(edit.replay(&fx.lib, false).is_err());
        assert_eq!(second_voice(&fx, &id).assignment, Assignment::Confirmed);
    }

    #[test]
    fn undo_rejection_after_saved_caption_recheck() {
        let (fx, daria) = with_confirmed_second_voice();
        let id = import_captioned(&fx, "Daria Solis");
        let s = second_voice(&fx, &id).id;
        let model = caption_models().embedder.model_id().to_owned();
        let thresholds = &fx.config.identity[&fx.config.profile.speaker_embedding];
        let first = Person::new(fx.lib.new_person_id(), "Synthetic Kit");
        ops::with_index(&fx.lib, |tx, idx| {
            tx.save_person(&first)?;
            idx.upsert_person(tx, &first)?;
            let mut m = tx.library().load_meeting(&id)?;
            let voice = m.speaker_mut(s).unwrap();
            voice.assignment = Assignment::Suggested;
            voice.person_id = None;
            voice.caption_review = Some(broscribe_core::schema::CaptionReview::Disputed);
            voice.suggestion = Some(broscribe_core::schema::Suggestion {
                person_id: first.id.clone(),
                score: 1.0,
            });
            tx.save_meeting(&m)?;
            idx.upsert_meeting(tx, &m)
        })
        .unwrap();
        let mut edit = ops::with_index(&fx.lib, |tx, idx| {
            ops::record_review_edit(tx, idx, &model, |tx, idx| {
                ops::reject_suggestion(tx, idx, &id, s, None, &model, Some(thresholds))
            })
        })
        .unwrap()
        .1
        .unwrap();
        let pending = second_voice(&fx, &id);
        assert!(pending.has_caption_dispute());
        assert_eq!(pending.suggestion.unwrap().person_id, daria.id);
        crate::reresolve::re_resolve(&fx.lib, &model, Some(thresholds)).unwrap();
        assert_eq!(second_voice(&fx, &id).person_id, Some(daria.id.clone()));
        edit.replay(&fx.lib, false).unwrap();
        let restored = second_voice(&fx, &id);
        assert!(restored.has_caption_dispute());
        assert_eq!(restored.suggestion.unwrap().person_id, first.id);
        edit.replay(&fx.lib, true).unwrap();
        assert_eq!(second_voice(&fx, &id).assignment, Assignment::Suggested);
    }

    #[test]
    fn refinish_keeps_the_voice_challenge_with_an_unrelated_damaged_profile() {
        let (fx, daria) = with_confirmed_second_voice();
        let id = import_captioned(&fx, "Niko Example");
        let model = caption_models().embedder.model_id().to_owned();
        let thresholds = &fx.config.identity[&fx.config.profile.speaker_embedding];
        let speaker = second_voice(&fx, &id).id;
        let first = Person::new(fx.lib.new_person_id(), "Synthetic Kit");
        ops::with_index(&fx.lib, |tx, idx| {
            tx.save_person(&first)?;
            idx.upsert_person(tx, &first)?;
            ops::name_speaker(tx, idx, &id, speaker, first.id.as_str(), Vec::new(), &model)?;
            ops::unconfirm_speaker(
                tx,
                idx,
                &id,
                speaker,
                Some(first.id.as_str()),
                &model,
                Some(thresholds),
            )
        })
        .unwrap();
        let pending = second_voice(&fx, &id);
        assert!(pending.has_caption_hold() && !pending.has_caption_dispute());
        let other = Person::new(fx.lib.new_person_id(), "Other Example");
        fx.lib.write(|tx| tx.save_person(&other)).unwrap();
        let path = fx
            .lib
            .person_dir(&other.id)
            .join(broscribe_core::paths::VOICEPRINTS_JSON);
        std::fs::write(&path, b"broken").unwrap();
        let before = fx.lib.load_voiceprints(&daria.id).unwrap();
        let count = fx.lib.list_people().unwrap().len();
        let mut cache = crate::finish::CachedPeopleSamples::new(&model);
        // First check the pending name, then repeat with a known dispute.
        for _ in 0..2 {
            ops::with_index(&fx.lib, |tx, idx| {
                crate::finish::finish_meeting_with_cache(
                    tx,
                    idx,
                    &id,
                    &model,
                    Some(thresholds),
                    Some(&mut cache),
                    UiSpeakerNaming::Auto,
                )
            })
            .unwrap();
            let held = second_voice(&fx, &id);
            assert!(held.has_caption_dispute());
            assert_eq!(held.suggestion, pending.suggestion);
        }
        // A library-wide sweep still requires a complete voice pool.
        assert!(crate::reresolve::re_resolve(&fx.lib, &model, Some(thresholds)).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"broken");
        assert_eq!(fx.lib.list_people().unwrap().len(), count);
        assert_eq!(fx.lib.load_voiceprints(&daria.id).unwrap(), before);
    }

    #[test]
    fn undo_unconfirm_after_saved_caption_recheck() {
        for (caption, mic, refinish) in [
            (None, false, false),
            (None, true, false),
            (Some("Daria Solis"), false, false),
            (Some("Synthetic Kit"), false, true),
            (Some("Niko Example"), false, false),
            (Some("Niko Example"), false, true),
        ] {
            let (fx, daria) = with_confirmed_second_voice();
            let id = import_captioned(&fx, caption.unwrap_or("Niko Example"));
            if caption.is_none() {
                write_saved_captions(&fx, &id, String::new());
            }
            let speaker = second_voice(&fx, &id).id;
            let model = caption_models().embedder.model_id().to_owned();
            let thresholds = &fx.config.identity[&fx.config.profile.speaker_embedding];
            let first = Person::new(fx.lib.new_person_id(), "Synthetic Kit");
            ops::with_index(&fx.lib, |tx, idx| {
                if mic {
                    use broscribe_core::schema::{Track, TrackRole};
                    let mut m = tx.load_meeting(&id)?;
                    m.setup = Some("headphones".into());
                    m.tracks = vec![
                        Track {
                            id: m.speaker(speaker).unwrap().track.clone(),
                            role: TrackRole::Mic,
                        },
                        Track {
                            id: "output".into(),
                            role: TrackRole::System,
                        },
                    ];
                    assert_eq!(
                        m.paired_mic_track(),
                        Some(m.speaker(speaker).unwrap().track.as_str())
                    );
                    tx.save_meeting(&m)?;
                    idx.upsert_meeting(tx, &m)?;
                }
                tx.save_person(&first)?;
                idx.upsert_person(tx, &first)?;
                ops::name_speaker(tx, idx, &id, speaker, first.id.as_str(), Vec::new(), &model)
            })
            .unwrap();
            let samples = || fx.lib.load_voiceprints(&daria.id).unwrap();
            if caption.is_none() {
                let mut full = samples();
                let template = full.embeddings[0].clone();
                // Exercise both a full and an already overfull profile.
                let count = broscribe_core::identity::MAX_WEAK + usize::from(mic);
                for i in 0..count {
                    let mut weak = template.clone();
                    weak.id = format!("older-{i}");
                    weak.source.meeting_id = Some(fx.lib.new_meeting_id().unwrap());
                    weak.source.kind = VoiceprintKind::Auto;
                    weak.strength = Strength::Weak;
                    weak.created_at -= chrono::Duration::days(i as i64 + 1);
                    full.embeddings.push(weak);
                }
                fx.lib.write(|tx| tx.save_voiceprints(&full)).unwrap();
            }
            let before = samples();
            let mut edit = ops::with_index(&fx.lib, |tx, idx| {
                ops::record_review_edit(tx, idx, &model, |tx, idx| {
                    ops::unconfirm_speaker(
                        tx,
                        idx,
                        &id,
                        speaker,
                        Some(first.id.as_str()),
                        &model,
                        Some(thresholds),
                    )
                })
            })
            .unwrap()
            .1
            .unwrap();
            let pending = second_voice(&fx, &id);
            assert_eq!(pending.assignment, Assignment::Suggested);
            assert!(!pending.has_caption_dispute());
            assert_eq!(pending.suggestion.unwrap().person_id, daria.id);
            assert_eq!(samples(), before);
            if refinish {
                // A manifest hitting the same audio can finish the saved
                // recording again before the scheduled recheck gets to it.
                let mut cache = crate::finish::CachedPeopleSamples::new(&model);
                let out = ops::with_index(&fx.lib, |tx, idx| {
                    crate::finish::finish_meeting_with_cache(
                        tx,
                        idx,
                        &id,
                        &model,
                        Some(thresholds),
                        Some(&mut cache),
                        UiSpeakerNaming::Auto,
                    )
                })
                .unwrap();
                if caption == Some("Synthetic Kit") {
                    let current = second_voice(&fx, &id);
                    assert!(current.named_person().is_none());
                    assert!(
                        current
                            .identity_conflict
                            .as_ref()
                            .is_some_and(|c| c.rejected)
                    );
                    edit.replay(&fx.lib, false).unwrap();
                    assert_eq!(second_voice(&fx, &id).person_id, Some(first.id));
                    assert_eq!(samples(), before);
                    edit.replay(&fx.lib, true).unwrap();
                    assert!(second_voice(&fx, &id).has_caption_hold());
                    continue;
                }
                assert!(second_voice(&fx, &id).has_caption_dispute());
                assert!(out.suggested > 0);
                assert_eq!(samples(), before);
            }
            if caption == Some("Niko Example") {
                // A different model may replay first, without a usable vector.
                crate::reresolve::re_resolve(&fx.lib, "other-embedding-model", None).unwrap();
                assert!(second_voice(&fx, &id).has_caption_dispute());
                assert_eq!(fx.lib.list_people().unwrap().len(), 2);
            }
            crate::reresolve::re_resolve(&fx.lib, &model, Some(thresholds)).unwrap();
            let current = second_voice(&fx, &id);
            if caption == Some("Niko Example") {
                assert!(current.has_caption_dispute());
            } else {
                assert_eq!(current.named_person(), Some(&daria.id));
                if caption.is_none() {
                    // This promotion cannot evict evidence outside the edit.
                    assert_eq!(samples(), before);
                } else {
                    assert_ne!(samples(), before);
                }
            }
            edit.replay(&fx.lib, false).unwrap();
            assert_eq!(second_voice(&fx, &id).person_id, Some(first.id));
            assert_eq!(samples(), before);
            edit.replay(&fx.lib, true).unwrap();
            assert_eq!(second_voice(&fx, &id).assignment, Assignment::Suggested);
            assert_eq!(samples(), before);
        }
    }

    #[test]
    fn a_new_voice_confirmation_can_contest_older_captions_after_forget() {
        let (fx, daria) = with_confirmed_second_voice();
        let id = import_captioned(&fx, "Niko Example");
        ops::with_index(&fx.lib, |tx, idx| {
            ops::forget_voice(tx, idx, daria.id.as_str())
        })
        .unwrap();
        assert!(second_voice(&fx, &id).centroid.is_none());
        // A different trailing pause gives the confirmation a new recording.
        confirm_voice_in_another_meeting(&fx, &daria, 2.0);
        assert!(
            fx.lib
                .load_voiceprints(&daria.id)
                .unwrap()
                .embeddings
                .iter()
                .any(|vp| vp.strength == Strength::Confirmed)
        );
        reprocess_captions(&fx, &id);
        let current = second_voice(&fx, &id);
        assert!(current.has_caption_dispute());
        assert_eq!(current.suggestion.unwrap().person_id, daria.id);
        assert_eq!(fx.lib.list_people().unwrap().len(), 1);
    }

    #[test]
    fn forgotten_namesake_cannot_cancel_an_independent_voice_match() {
        let (fx, daria) = with_confirmed_second_voice();
        let id = import_captioned(&fx, "Niko Example");
        let other = Person::new(fx.lib.new_person_id(), "Daria Solis");
        ops::with_index(&fx.lib, |tx, idx| {
            tx.save_person(&other)?;
            idx.upsert_person(tx, &other)?;
            ops::forget_person(tx, idx, other.id.as_str())
        })
        .unwrap();
        let model = caption_models().embedder.model_id().to_owned();
        let thresholds = &fx.config.identity[&fx.config.profile.speaker_embedding];
        crate::reresolve::re_resolve(&fx.lib, &model, Some(thresholds)).unwrap();
        let current = second_voice(&fx, &id);
        assert!(current.has_caption_dispute());
        assert_eq!(current.suggestion.unwrap().person_id, daria.id);
        assert_eq!(fx.lib.list_people().unwrap().len(), 1);
    }

    #[test]
    fn unreadable_unrelated_profile_cannot_settle_a_dispute_during_reprocessing() {
        let (fx, daria) = with_confirmed_second_voice();
        let id = import_captioned(&fx, "Niko Example");
        reprocess_captions(&fx, &id);
        assert!(second_voice(&fx, &id).has_caption_dispute());
        let other = Person::new(fx.lib.new_person_id(), "Other Example");
        fx.lib.write(|tx| tx.save_person(&other)).unwrap();
        std::fs::write(fx.lib.person_dir(&other.id).join("person.md"), b"broken").unwrap();
        assert!(fx.lib.load_person(&other.id).is_err());
        reprocess_captions(&fx, &id);
        let held = second_voice(&fx, &id);
        assert!(held.has_caption_dispute());
        assert_eq!(held.suggestion.unwrap().person_id, daria.id);
        assert_eq!(fx.lib.list_people().unwrap().len(), 1);
    }

    #[test]
    fn unreadable_voice_profile_cannot_let_a_caption_win_on_recheck() {
        for already_disputed in [true, false] {
            let (fx, daria) = with_confirmed_second_voice();
            let id = import_captioned(&fx, "Niko Example");
            let model = caption_models().embedder.model_id().to_owned();
            let thresholds = &fx.config.identity[&fx.config.profile.speaker_embedding];
            if already_disputed {
                crate::reresolve::re_resolve(&fx.lib, &model, Some(thresholds)).unwrap();
                assert!(second_voice(&fx, &id).has_caption_dispute());
            }
            std::fs::write(fx.lib.person_dir(&daria.id).join("person.md"), b"broken").unwrap();
            assert!(fx.lib.load_person(&daria.id).is_err());
            crate::reresolve::re_resolve(&fx.lib, &model, Some(thresholds)).unwrap();
            let held = second_voice(&fx, &id);
            assert!(held.has_caption_dispute());
            assert_eq!(held.suggestion.unwrap().person_id, daria.id);
            assert!(fx.lib.list_people().unwrap().is_empty());
        }
    }

    #[test]
    fn reprocessing_preserves_disputed_speech_with_an_unusable_voice_sample() {
        let (fx, daria) = with_confirmed_second_voice();
        let id = import_captioned(&fx, "Niko Example");
        reprocess_captions(&fx, &id);
        let held = second_voice(&fx, &id);
        assert!(held.has_caption_dispute());
        let mut prints = fx.lib.load_own_voiceprints(&daria.id).unwrap();
        assert!(!prints.embeddings.is_empty());
        for print in &mut prints.embeddings {
            print.dim = 0;
            print.vector_b64.clear();
        }
        fx.lib.write(|tx| tx.save_voiceprints(&prints)).unwrap();
        let result = reprocess(
            &fx.env(),
            &mut caption_models(),
            &id,
            ReprocessOptions::default(),
        );
        assert_eq!(held, second_voice(&fx, &id));
        assert_eq!(fx.lib.list_people().unwrap().len(), 1);
        assert!(result.is_err());
    }

    #[test]
    fn reprocessing_preserves_existing_speakers_until_a_disputed_profile_is_readable() {
        let (fx, daria) = with_confirmed_second_voice();
        let id = import_captioned(&fx, "Niko Example");
        reprocess_captions(&fx, &id);
        let held = second_voice(&fx, &id);
        assert!(held.has_caption_dispute());
        let path = fx.lib.person_dir(&daria.id).join("person.md");
        let profile = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"broken").unwrap();
        let result = reprocess(
            &fx.env(),
            &mut caption_models(),
            &id,
            ReprocessOptions::default(),
        );
        assert!(result.is_err());
        assert_eq!(held, second_voice(&fx, &id));
        assert!(fx.lib.list_people().unwrap().is_empty());
        std::fs::write(path, profile).unwrap();
        reprocess_captions(&fx, &id);
        assert!(second_voice(&fx, &id).has_caption_dispute());
    }

    #[test]
    fn caption_dispute_survives_repeated_checks_without_a_matching_model() {
        let (fx, daria) = with_confirmed_second_voice();
        let id = import_captioned(&fx, "Niko Example");
        assert_eq!(second_voice(&fx, &id).assignment, Assignment::Auto);
        for _ in 0..2 {
            crate::reresolve::re_resolve(&fx.lib, "other-embedding-model", None).unwrap();
            let speaker = second_voice(&fx, &id);
            assert_eq!(speaker.assignment, Assignment::Suggested);
            assert_eq!(speaker.suggestion.unwrap().person_id, daria.id);
            assert_eq!(fx.lib.list_people().unwrap().len(), 1);
        }
    }

    #[test]
    fn caption_dispute_excludes_a_previously_learned_reader_sample() {
        let fx = fixture_with_auto_naming_and_grouping();
        let id = caption_named_meeting(&fx);
        let old = niko(&fx);
        let model = caption_models().embedder.model_id().to_owned();
        let teaches = || {
            ops::load_person_samples(&fx.lib, &model)
                .unwrap()
                .all()
                .iter()
                .any(|p| p.person_id == old.id && !p.weak.is_empty())
        };
        assert!(teaches());
        let daria = confirm_second_voice(&fx);
        reprocess_captions(&fx, &id);
        assert_eq!(
            second_voice(&fx, &id).suggestion.unwrap().person_id,
            daria.id
        );
        assert!(!teaches());
        // Even promotion and microphone verification read the stored samples.
        // A later confirmation must not revive the old reader's claim.
        assert!(
            fx.lib
                .load_voiceprints(&old.id)
                .unwrap()
                .embeddings
                .iter()
                .all(|v| v.source.meeting_id.as_ref() != Some(&id)
                    || !matches!(
                        v.source.kind,
                        VoiceprintKind::Captions | VoiceprintKind::UiActivity
                    ))
        );
        let meeting = fx.lib.load_meeting(&id).unwrap();
        assert!(
            meeting
                .participants
                .iter()
                .any(|p| p.person_id.as_ref() == Some(&old.id))
        );
    }

    #[test]
    fn conflicting_voice_and_caption_stay_in_review_without_learning_on_replay() {
        use broscribe_core::schema::AutoNameSource;
        use broscribe_readers::{ActivitySignal, ReaderEvent, SpeakerActivityEvent};

        let (mut fx, daria) = with_confirmed_second_voice();
        fx.config.readers.speaker_activity = Some(UiSpeakerNaming::Auto);
        let id = import_captioned_turns(
            &fx,
            "Niko Example",
            &[
                (Some(0), 4.),
                (None, 1.),
                (Some(1), 4.),
                (None, 1.),
                (Some(1), 6.),
            ],
        );
        let voice = second_voice(&fx, &id);
        assert_eq!(voice.person_id.as_ref(), Some(&daria.id));
        assert_eq!(voice.auto_source, Some(AutoNameSource::Voice));
        // A speaking indicator repeating the caption is not a second vote.
        let event = ReaderEvent::SpeakerActivity(SpeakerActivityEvent {
            methods: Default::default(),
            participant_key: "niko example".into(),
            display_name: "Niko Example".into(),
            is_self: false,
            signal: ActivitySignal::Speaking,
            start_s: 5.,
            end_s: 16.,
        });
        write_saved_captions(
            &fx,
            &id,
            format!(
                "{}{}\n",
                saved_caption("Niko Example", 5.5),
                serde_json::to_string(&event).unwrap()
            ),
        );
        let check = || {
            let speaker = second_voice(&fx, &id);
            assert_eq!(speaker.assignment, Assignment::Suggested);
            assert!(speaker.person_id.is_none());
            assert_eq!(speaker.auto_source, Some(AutoNameSource::Voice));
            let suggestion = speaker.suggestion.unwrap();
            assert_eq!(suggestion.person_id, daria.id);
            assert_eq!(Some(suggestion.score), voice.score);
            assert_eq!(fx.lib.list_people().unwrap().len(), 1);
            assert!(
                fx.lib
                    .load_voiceprints(&daria.id)
                    .unwrap()
                    .embeddings
                    .iter()
                    .all(|v| v.source.meeting_id.as_ref() != Some(&id))
            );
        };
        reprocess_captions(&fx, &id);
        check();
        // An older meeting can have the same suggestion without provenance.
        fx.lib
            .write(|tx| {
                let mut meeting = tx.library().load_meeting(&id)?;
                let speaker = meeting.speaker_mut(voice.id).unwrap();
                speaker.auto_source = None;
                speaker.caption_review = None;
                tx.save_meeting(&meeting)
            })
            .unwrap();
        let model = caption_models().embedder.model_id().to_owned();
        let thresholds = &fx.config.identity[&fx.config.profile.speaker_embedding];
        crate::reresolve::re_resolve(&fx.lib, &model, Some(thresholds)).unwrap();
        check();
    }

    /// The captions name a speaker that other-meeting evidence already named
    /// correctly: replay changes no assignment but must still save the
    /// caption link, so a later rename and forget keeps the name forgotten.
    #[test]
    fn reprocess_saves_the_caption_link_of_an_already_named_speaker() {
        let (fx, daria) = with_confirmed_second_voice();
        let id = import_captioned(&fx, "Daria Solis");
        let speaker = second_voice(&fx, &id);
        assert_eq!(speaker.person_id.as_ref(), Some(&daria.id));
        assert_eq!(speaker.assignment, Assignment::Auto);
        let linked = |m: &Meeting| {
            m.participants.iter().any(|p| {
                p.person_id.as_ref() == Some(&daria.id)
                    && p.evidence.iter().any(|e| e == "captions")
            })
        };
        assert!(!linked(&fx.lib.load_meeting(&id).unwrap()));

        reprocess_captions(&fx, &id);
        assert_eq!(second_voice(&fx, &id).person_id.as_ref(), Some(&daria.id));
        assert!(linked(&fx.lib.load_meeting(&id).unwrap()));

        // Renamed, the caption name no longer matches Daria's tombstones;
        // only the saved link marks the caption naming as forgotten.
        let mut renamed = daria.clone();
        renamed.name = "Dana Renamed".into();
        ops::with_index(&fx.lib, |tx, index| {
            tx.save_person(&renamed)?;
            index.upsert_person(tx, &renamed)?;
            ops::forget_person(tx, index, daria.id.as_str()).map(drop)
        })
        .unwrap();
        reprocess_captions(&fx, &id);
        let people = fx.lib.list_people().unwrap();
        assert!(people.is_empty(), "{people:?}");
        assert!(!fx.lib.person_dir(&daria.id).exists());
        assert!(second_voice(&fx, &id).person_id.is_none());
    }

    /// Diarizes like [`crate::testutil::ToneDiarizer`], but labels the second
    /// voice's turns from 9.5 s on as another cluster: one over-split voice.
    struct SplitDiarizer;

    impl broscribe_models::Diarizer for SplitDiarizer {
        fn diarize(
            &self,
            samples_16k: &[f32],
        ) -> broscribe_core::Result<Vec<broscribe_models::DiarSegment>> {
            let mut turns = crate::testutil::ToneDiarizer.diarize(samples_16k)?;
            for turn in &mut turns {
                if turn.speaker == 1 && turn.start_s >= 9.5 {
                    turn.speaker = 3;
                }
            }
            Ok(turns)
        }
    }

    fn reprocess_split_with_short_captions(fx: &Fixture) -> Meeting {
        let split = || {
            let mut set = caption_models();
            set.diarizer = Box::new(SplitDiarizer);
            set
        };
        let wav = fx.wav(
            "split.wav",
            &[
                (Some(0), 4.0),
                (None, 1.0),
                (Some(1), 4.0),
                (None, 1.0),
                (Some(1), 4.0),
                (None, 1.0),
            ],
        );
        let id = import_file(&fx.env(), &mut split(), &wav, &ImportOptions::default())
            .unwrap()
            .meeting_id;
        let captions: String = [
            ("c1", "alpha beta", 5.5, 8.5),
            ("c2", "gamma delta", 10.5, 13.5),
        ]
        .into_iter()
        .map(|(caption_id, text, start_s, end_s)| {
            let event = broscribe_readers::ReaderEvent::Caption(broscribe_readers::CaptionEvent {
                caption_id: caption_id.into(),
                revision: 1,
                speaker_name: "Niko Example".into(),
                is_self: false,
                text: text.into(),
                observed_s: end_s,
                start_s,
                end_s,
            });
            format!("{}\n", serde_json::to_string(&event).unwrap())
        })
        .collect();
        write_saved_captions(fx, &id, captions);

        let out = reprocess(&fx.env(), &mut split(), &id, ReprocessOptions::default()).unwrap();
        assert!(out.skipped.is_none());
        fx.lib.load_meeting(&id).unwrap()
    }

    #[test]
    fn a_combined_caption_cannot_override_the_voices_of_a_provisional_group() {
        let (fx, daria) = with_confirmed_second_voice();
        let meeting = reprocess_split_with_short_captions(&fx);
        assert!(meeting.speaker_groups.is_empty());
        assert_eq!(fx.lib.list_people().unwrap().len(), 1);
        let turns: std::collections::BTreeSet<_> = meeting
            .segments
            .iter()
            .filter(|s| s.start >= 4.5)
            .filter_map(|s| s.speaker)
            .collect();
        assert_eq!(turns.len(), 2);
        for id in turns {
            let speaker = meeting.speaker(id).unwrap();
            assert!(speaker.person_id.is_none());
            assert_eq!(speaker.suggestion.as_ref().unwrap().person_id, daria.id);
        }
    }

    /// Two short captions, one per turn of the over-split voice, name it
    /// only once reprocessing groups the two clusters (a two-word caption
    /// needs a second agreeing span; captions align with this publish's
    /// groups folded). The caption sample must still be embedded for that
    /// voice, both clusters stay as diarized and the group survives.
    #[test]
    fn reprocess_embeds_caption_samples_for_namings_that_need_the_merge() {
        let fx = fixture_with_auto_naming_and_grouping();
        let meeting = reprocess_split_with_short_captions(&fx);
        let id = meeting.id.clone();
        let at = |t: f64| {
            meeting
                .segments
                .iter()
                .find(|s| s.start <= t && s.end >= t)
                .and_then(|s| s.speaker)
                .unwrap()
        };
        assert_ne!(at(7.0), at(12.0), "clusters are never folded");
        assert_eq!(
            ops::effective_speaker(&meeting, at(7.0)),
            ops::effective_speaker(&meeting, at(12.0)),
            "the over-split clusters were grouped"
        );
        let person = niko(&fx);
        let speaker = second_voice(&fx, &id);
        assert_eq!(speaker.person_id.as_ref(), Some(&person.id));
        let samples: Vec<_> = fx
            .lib
            .load_voiceprints(&person.id)
            .unwrap()
            .embeddings
            .into_iter()
            .filter(|v| v.source.kind == VoiceprintKind::Captions)
            .collect();
        assert_eq!(samples.len(), 1, "{samples:?}");
        let ranges = &samples[0].source.ranges;
        assert!(
            ranges.iter().any(|r| r[1] <= 9.5) && ranges.iter().any(|r| r[0] >= 9.5),
            "both captioned turns: {ranges:?}"
        );
        let mut removal = ops::with_index(&fx.lib, |tx, idx| {
            ops::record_review_edit(tx, idx, &samples[0].model, |tx, _| {
                ops::remove_voice_sample(tx, &person.id, &samples[0].id)
            })
        })
        .unwrap()
        .1
        .unwrap();
        let removed = fx.lib.load_voiceprints(&person.id).unwrap();
        assert!(removed.explicitly_removed(&samples[0]));
        removal.replay(&fx.lib, false).unwrap();
        assert!(
            fx.lib
                .load_voiceprints(&person.id)
                .unwrap()
                .embeddings
                .contains(&samples[0])
        );
        removal.replay(&fx.lib, true).unwrap();
        let redone = fx.lib.load_voiceprints(&person.id).unwrap();
        // Redo retains the decision, but activates it with a new stamp.
        assert_eq!(redone.embeddings, removed.embeddings);
        assert!(redone.explicitly_removed(&samples[0]));
        assert_ne!(
            redone.removal_stamp(&samples[0]),
            removed.removal_stamp(&samples[0])
        );
        let group = ops::group_of(&meeting, speaker.id).unwrap();
        ops::with_index(&fx.lib, |tx, idx| {
            ops::ungroup_speakers(tx, idx, &id, &group.id, &ops::SpeakerFence::of(&meeting))
        })
        .unwrap();
        let after = fx.lib.load_voiceprints(&person.id).unwrap();
        assert_eq!(
            removal.replay(&fx.lib, false).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert_eq!(fx.lib.load_voiceprints(&person.id).unwrap(), after);
    }
}

#[cfg(test)]
mod bounded_caption_tests {
    use super::*;
    use broscribe_core::schema::{Centroid, Source, Speaker};
    use broscribe_core::{MeetingId, SpeakerId};

    struct TwoParts;
    impl SpeakerEmbedder for TwoParts {
        fn model_id(&self) -> &str {
            "two-parts"
        }
        fn dim(&self) -> usize {
            2
        }
        fn max_input_samples(&self) -> Option<usize> {
            Some(2 * 16_000)
        }
        fn embed(&self, input: &[f32]) -> Result<Option<Vec<f32>>> {
            if input.len() > 2 * 16_000 {
                return Err(broscribe_core::Error::Inference(
                    "input exceeds capacity".into(),
                ));
            }
            Ok(Some(if input[0] > 0.0 {
                vec![1.0, 0.0]
            } else {
                vec![0.0, 1.0]
            }))
        }
    }

    #[test]
    fn caption_range_lookup_combines_every_native_piece() {
        let mut meeting = Meeting::new(
            MeetingId::random(),
            Source::Import,
            broscribe_core::schema::now(),
        );
        let id = SpeakerId::new(1).unwrap();
        let mut speaker = Speaker::new(id, "t0");
        let mut centroid = Centroid::new("two-parts", &[1.0, 0.0], 1);
        centroid.ranges = vec![[0.0, 4.0]];
        speaker.centroid = Some(centroid);
        meeting.speakers.push(speaker);
        let naming = CaptionNaming {
            speaker_id: id,
            name: "Alex Example".into(),
            is_self: false,
            distinct_spans: 3,
            purity: 1.0,
            start_s: 0.0,
            end_s: 4.0,
            ranges: vec![[0.0, 4.0]],
        };
        let mut audio = vec![0.2; 2 * 16_000];
        audio.extend(std::iter::repeat_n(-0.2, 2 * 16_000));
        let result = embed_caption_ranges(&meeting, &[naming], &TwoParts, |_| {
            Ok(Some((Cow::Borrowed(&audio), 0.0)))
        })
        .unwrap();
        let vector = result
            .get("t0", [0.0, 4.0])
            .expect("original agreed-range key");
        assert!((vector[0] - 0.70710677).abs() < 1e-5);
        assert!(
            (vector[1] - 0.70710677).abs() < 1e-5,
            "must not use only the last part"
        );
    }

    #[test]
    fn activity_naming_respects_modes_voice_precedence_and_presence_guard() {
        use broscribe_core::config::{LiveConfig, UiSpeakerNaming};
        use broscribe_core::schema::{Assignment, AutoNameSource, Person, Segment, VoiceprintKind};
        use broscribe_readers::{ActivitySignal, ReaderEvent, SpeakerActivityEvent};

        let dir = tempfile::tempdir().unwrap();
        let lib = broscribe_core::Library::open(dir.path()).unwrap();

        let existing_person_id = lib.new_person_id();
        let existing_person = Person::new(existing_person_id.clone(), "Carla Mendes");
        let voice_person_id = lib.new_person_id();
        let voice_person = Person::new(voice_person_id.clone(), "Diego Souza");
        lib.write(|tx| {
            tx.save_person(&existing_person)?;
            tx.save_person(&voice_person)
        })
        .unwrap();

        let make_meeting = |id: MeetingId,
                            voice_named: bool,
                            events: &[ReaderEvent]|
         -> broscribe_core::MeetingId {
            let mut m = Meeting::new(id.clone(), Source::Import, broscribe_core::schema::now());
            m.duration_s = 20.0;
            m.processing.status = broscribe_core::schema::ProcessingStatus::Done;
            let spk = SpeakerId::new(1).unwrap();
            let mut s = Speaker::new(spk, "system");
            s.talk_s = 12.0;
            s.centroid = Some(Centroid::new("test-embed", &[1.0, 0.0], 1));
            if voice_named {
                s.assignment = Assignment::Auto;
                s.person_id = Some(voice_person_id.clone());
                s.auto_source = Some(AutoNameSource::Voice);
                s.score = Some(0.88);
            }
            m.speakers.push(s);
            for (idx, (a, b)) in [(1.0, 5.0), (6.0, 10.0), (11.0, 15.0)]
                .into_iter()
                .enumerate()
            {
                m.segments.push(Segment {
                    original_text: None,
                    id: (idx as u32) + 1,
                    start: a,
                    end: b,
                    text: "synthetic remote turn".into(),
                    speaker: Some(spk),
                    track: "system".into(),
                    words: Vec::new(),
                    speech_overlap: Vec::new(),
                });
            }
            lib.write(|tx| {
                tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)
            })
            .unwrap();
            let mdir = lib.meeting_dir(&id).unwrap();
            let mut body = String::new();
            for ev in events {
                body.push_str(&serde_json::to_string(ev).unwrap());
                body.push('\n');
            }
            let path = mdir.join("captions.jsonl");
            std::fs::write(&path, &body).unwrap();
            Store::library(lib.root())
                .record_mark(
                    &broscribe_core::ledger::Owner::Meeting(id.clone()),
                    &path,
                    broscribe_core::ledger::Kind::Sidecar,
                    broscribe_core::ledger::full_bytes_mark(body.as_bytes()),
                )
                .unwrap();
            id
        };

        let speaking_events: Vec<_> = [(1.0, 5.0), (6.0, 10.0), (11.0, 15.0)]
            .into_iter()
            .map(|(start_s, end_s)| {
                ReaderEvent::SpeakerActivity(SpeakerActivityEvent {
                    methods: Default::default(),
                    participant_key: "carla mendes".into(),
                    display_name: "Carla Mendes".into(),
                    is_self: false,
                    signal: ActivitySignal::Speaking,
                    start_s,
                    end_s,
                })
            })
            .collect();

        let resolve = |mode| {
            crate::reresolve::re_resolve_with_live(
                &lib,
                "test-embed",
                None,
                &LiveConfig::default(),
                mode,
            )
            .unwrap();
        };

        // 1. `reresolve` with `Off` must leave the speaker untouched and create no people.
        let m_off = make_meeting(MeetingId::random(), false, &speaking_events);
        resolve(UiSpeakerNaming::Off);
        let loaded = lib.load_meeting(&m_off).unwrap();
        let spk = loaded.speaker(SpeakerId::new(1).unwrap()).unwrap();
        assert_eq!(spk.assignment, Assignment::None);
        assert!(spk.person_id.is_none());

        // 2. `reresolve` with `Suggest` suggests an existing person without auto-naming.
        resolve(UiSpeakerNaming::Suggest);
        let loaded = lib.load_meeting(&m_off).unwrap();
        let spk = loaded.speaker(SpeakerId::new(1).unwrap()).unwrap();
        assert_eq!(spk.assignment, Assignment::Suggested);
        assert_eq!(
            spk.suggestion.as_ref().map(|s| &s.person_id),
            Some(&existing_person_id)
        );
        assert!(spk.person_id.is_none());
        assert_eq!(spk.auto_source, Some(AutoNameSource::UiActivity));

        // This fixture was recorded before reader methods were stored.
        use broscribe_readers::{ActivityMethod, evidence::EvidenceReader};
        let dir = lib.meeting_dir(&m_off).unwrap();
        let explanation = EvidenceReader::new(&lib)
            .for_meeting(&dir, &loaded)
            .unwrap();
        let evidence = &explanation[&spk.id];
        assert_eq!(evidence.overlap_s, 12.);
        assert_eq!(evidence.ranges, [[1., 5.], [6., 10.], [11., 15.]]);
        assert_eq!(
            evidence.cues[&ActivitySignal::Speaking],
            [ActivityMethod::Unknown].into()
        );
        let mut disputed = loaded.clone();
        for person in [&existing_person_id, &voice_person_id] {
            disputed
                .participants
                .push(broscribe_core::schema::Participant {
                    name: Some(existing_person.name.clone()),
                    person_id: Some(person.clone()),
                    evidence: vec!["ui_activity".into()],
                    ..Default::default()
                });
        }
        assert!(
            EvidenceReader::new(&lib)
                .for_meeting(&dir, &disputed)
                .unwrap()
                .is_empty()
        );
        let mut rejected = loaded.clone();
        rejected.speakers[0]
            .rejected_person_ids
            .push(existing_person_id.clone());
        assert!(
            EvidenceReader::new(&lib)
                .for_meeting(&dir, &rejected)
                .unwrap()
                .is_empty()
        );

        // 3. `SoleVisiblePresence` stays suggestion-only even in `Auto` mode and
        //    never creates new People records or UiActivity voiceprints.
        let presence_only = vec![ReaderEvent::SpeakerActivity(SpeakerActivityEvent {
            methods: Default::default(),
            participant_key: "carla mendes".into(),
            display_name: "Carla Mendes".into(),
            is_self: false,
            signal: ActivitySignal::Present,
            start_s: 0.0,
            end_s: 20.0,
        })];
        let m_presence = make_meeting(MeetingId::random(), false, &presence_only);
        resolve(UiSpeakerNaming::Auto);
        let loaded = lib.load_meeting(&m_presence).unwrap();
        let spk = loaded.speaker(SpeakerId::new(1).unwrap()).unwrap();
        assert_eq!(spk.assignment, Assignment::Suggested);
        assert_eq!(
            spk.suggestion.as_ref().map(|s| &s.person_id),
            Some(&existing_person_id)
        );
        assert!(spk.person_id.is_none());
        let vp = lib.load_voiceprints(&existing_person_id).unwrap();
        assert!(
            !vp.embeddings
                .iter()
                .any(|e| e.source.kind == VoiceprintKind::UiActivity),
            "SoleVisiblePresence must never enroll a UiActivity voiceprint"
        );

        // 4. Existing Voice auto-name is never overwritten by UI activity even in Auto mode.
        let m_voice = make_meeting(MeetingId::random(), true, &speaking_events);
        let mut meeting = lib.load_meeting(&m_voice).unwrap();
        let mut people = lib.list_people().unwrap();
        let mut writes = crate::record::CaptionWrites::default();
        let mdir = lib.meeting_dir(&m_voice).unwrap();
        plan_saved_captions(
            &lib,
            &mdir,
            &mut people,
            &mut meeting,
            &RangeEmbeddings::default(),
            &[],
            UiSpeakerNaming::Auto,
            &mut writes,
        )
        .unwrap();
        let spk = meeting.speaker(SpeakerId::new(1).unwrap()).unwrap();
        assert_eq!(spk.assignment, Assignment::Auto);
        assert_eq!(spk.person_id.as_ref(), Some(&voice_person_id));
        assert_eq!(spk.auto_source, Some(AutoNameSource::Voice));

        // 5. A pre-upgrade journal can support the same automatic name as
        // before, but only through activity. Keep that new attribution
        // so sample repair cannot mistake it for a voice match.
        let legacy_events = [2., 7., 12.].map(|observed_s| {
            ReaderEvent::ActiveSpeaker(broscribe_readers::ActiveSpeakerEvent {
                observed_s,
                speaker_name: existing_person.name.clone(),
            })
        });
        let legacy_id = make_meeting(MeetingId::random(), false, &legacy_events);
        let mut legacy = lib.load_meeting(&legacy_id).unwrap();
        legacy.speakers[0].assignment = Assignment::Auto;
        legacy.speakers[0].person_id = Some(existing_person_id.clone());
        lib.write(|tx| tx.save_meeting(&legacy)).unwrap();

        // 6. Legacy `ActiveSpeaker` events in a journal that already carries
        //    `SpeakerActivity` intervals must be ignored so a combined Zoom
        //    banner ("Carla Mendes, Marco") never dilutes dominance.
        let mut mixed_events = speaking_events;
        mixed_events.push(ReaderEvent::ActiveSpeaker(
            broscribe_readers::ActiveSpeakerEvent {
                observed_s: 2.0,
                speaker_name: "Carla Mendes, Marco".into(),
            },
        ));
        mixed_events.push(ReaderEvent::ActiveSpeaker(
            broscribe_readers::ActiveSpeakerEvent {
                observed_s: 7.0,
                speaker_name: "Carla Mendes, Marco".into(),
            },
        ));
        let m_mixed = make_meeting(MeetingId::random(), false, &mixed_events);
        resolve(UiSpeakerNaming::Auto);
        let loaded = lib.load_meeting(&m_mixed).unwrap();
        let spk = loaded.speaker(SpeakerId::new(1).unwrap()).unwrap();
        assert_eq!(spk.assignment, Assignment::Auto);
        assert_eq!(spk.person_id.as_ref(), Some(&existing_person_id));
        assert_eq!(spk.auto_source, Some(AutoNameSource::UiActivity));
        // Even if no audio is available for the agreeing ranges, the
        // original centroid must never stand in for activity evidence.
        let has_centroid = |id: &MeetingId| {
            lib.load_voiceprints(&existing_person_id)
                .unwrap()
                .embeddings
                .iter()
                .any(|e| {
                    e.source.meeting_id.as_ref() == Some(id)
                        && e.source.kind == VoiceprintKind::Auto
                })
        };
        assert!(!has_centroid(&m_mixed), "activity added a generic centroid");
        lib.write(|tx| ops::sync_weak_samples(tx, &loaded, &[]))
            .unwrap();
        assert!(
            !has_centroid(&m_mixed),
            "retry recreated a generic centroid"
        );
        let replayed = lib.load_meeting(&legacy_id).unwrap();
        assert!(
            !has_centroid(&legacy_id),
            "legacy replay added a generic centroid"
        );
        assert_eq!(
            replayed.speakers[0].person_id.as_ref(),
            Some(&existing_person_id)
        );
        assert_eq!(
            replayed.speakers[0].auto_source,
            Some(AutoNameSource::UiActivity)
        );

        let dir = lib.meeting_dir(&m_mixed).unwrap();
        assert!(
            EvidenceReader::new(&lib)
                .for_meeting(&dir, &loaded)
                .unwrap()
                .contains_key(&spk.id)
        );
        let mut forgotten = loaded.clone();
        for p in &mut forgotten.participants {
            p.person_id = None;
        }
        assert!(
            EvidenceReader::new(&lib)
                .for_meeting(&dir, &forgotten)
                .unwrap()
                .is_empty()
        );
        // A syntactically valid but unverified replacement cannot supply evidence.
        let path = dir.join("captions.jsonl");
        let body = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{body}\n")).unwrap();
        assert!(
            EvidenceReader::new(&lib)
                .for_meeting(&dir, &loaded)
                .unwrap()
                .is_empty()
        );

        // 7. Republish (`preserve_review`) carries `"ui_activity"` participant
        //    links (both renamed and forgotten `person_id: None`) so a user
        //    rename or rename+forget between provisional and final passes is
        //    honoured instead of recreating the raw UI-activity name.
        let mut prior = loaded;
        prior
            .participants
            .push(broscribe_core::schema::Participant {
                name: Some("Ana S".into()),
                person_id: Some(existing_person_id.clone()),
                evidence: vec!["ui_activity".into()],
                ..Default::default()
            });
        prior
            .participants
            .push(broscribe_core::schema::Participant {
                name: Some("Forgotten Guest".into()),
                person_id: None,
                evidence: vec!["ui_activity".into()],
                ..Default::default()
            });
        let mut republished = Meeting::new(
            prior.id.clone(),
            Source::Import,
            broscribe_core::schema::now(),
        );
        crate::record::preserve_review(&prior, &mut republished);
        assert!(republished.participants.iter().any(|p| {
            p.name.as_deref() == Some("Ana S")
                && p.person_id.as_ref() == Some(&existing_person_id)
                && p.evidence.iter().any(|e| e == "ui_activity")
        }));
        assert!(republished.participants.iter().any(|p| {
            p.name.as_deref() == Some("Forgotten Guest")
                && p.person_id.is_none()
                && p.evidence.iter().any(|e| e == "ui_activity")
        }));
    }

    #[test]
    fn staged_and_direct_caption_embedding_receive_bit_exact_slices() {
        use std::sync::Mutex;

        struct RecordingEmbedder(Mutex<Vec<Vec<f32>>>);
        impl SpeakerEmbedder for RecordingEmbedder {
            fn model_id(&self) -> &str {
                "recording"
            }
            fn dim(&self) -> usize {
                4
            }
            fn embed(&self, samples: &[f32]) -> Result<Option<Vec<f32>>> {
                self.0.lock().unwrap().push(samples.to_vec());
                Ok(Some(vec![1.0, 0.0, 0.0, 0.0]))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let rate = f64::from(crate::audio::TARGET_RATE);
        let duration = 32_000_f64 / rate;
        // Include lengths whose `(n as f64 / 16000.0) * 16000.0` truncates below `n`
        // (e.g. 29 and 16_002) plus positive and negative offsets.
        let samples: Vec<f32> = (0..32_000).map(|i| (i as f32) * 1e-5).collect();
        let mut staged =
            crate::multitrack::StagedTrackPcm::write(dir.path(), 0.0, &samples).unwrap();
        let ranges = vec![
            [0.0_f32, (29.0 / rate) as f32],
            [0.0_f32, (16_002.0 / rate) as f32],
            [0.5_f32, (0.5 + 16_002.0 / rate) as f32],
        ];
        for offset in [-0.25_f64, 0.0, 0.375] {
            let direct_rec = RecordingEmbedder(Mutex::new(Vec::new()));
            let mut direct_out = super::RangeEmbeddings::new(direct_rec.model_id());
            super::embed_track_ranges(
                &mut direct_out,
                "system",
                ranges.clone(),
                &direct_rec,
                |range| {
                    let a = (f64::from(range[0]) - offset).max(0.0).min(duration);
                    let b = (f64::from(range[1]) - offset).max(a).min(duration);
                    let first = ((a * rate) as usize).min(samples.len());
                    let last = ((b * rate) as usize).min(samples.len());
                    Ok(std::borrow::Cow::Borrowed(&samples[first..last]))
                },
            )
            .unwrap();

            let staged_rec = RecordingEmbedder(Mutex::new(Vec::new()));
            let mut staged_out = super::RangeEmbeddings::new(staged_rec.model_id());
            super::embed_track_ranges(
                &mut staged_out,
                "system",
                ranges.clone(),
                &staged_rec,
                |range| {
                    let start_s = f64::from(range[0]) - offset;
                    let end_s = f64::from(range[1]) - offset;
                    staged
                        .read_range(start_s, end_s)
                        .map(std::borrow::Cow::Owned)
                },
            )
            .unwrap();

            assert_eq!(
                *direct_rec.0.lock().unwrap(),
                *staged_rec.0.lock().unwrap(),
                "staged vs direct slices diverged at offset={offset}"
            );
            for range in &ranges {
                assert_eq!(
                    direct_out.get("system", *range),
                    staged_out.get("system", *range),
                    "staged vs direct RangeEmbeddings diverged at offset={offset}, range={range:?}"
                );
            }
        }
    }
}
