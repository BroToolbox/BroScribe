//! Re-embedding after a speaker-embedding model switch (plan §13.9, §16.6).
//!
//! - Never runs diarization again: clean turns come from the stored analysis
//!   (each speaker's `ops::learnable_speech` ≥ 1.5 s, the 20 longest, without
//!   speech corrected to someone else or removed from the voice); speaker IDs
//!   stay.
//! - Only speakers whose `centroid` is `Some` and from another model are
//!   recomputed; a `None` centroid (a forgotten voice) is never filled.
//! - Voiceprints are recomputed from their exact stored clean-turn ranges
//!   (legacy samples fall back to their envelope), including SHA-addressed
//!   enrollment WAVs. Old-model data stays; matching remains per model.
//!
//! Inference runs outside the lock; each meeting is committed on its own. A
//! file that cannot be read is an error at the end, after everything else.

use std::collections::{BTreeMap, BTreeSet};

use broscribe_core::index::Index;
use broscribe_core::schema::{self, Meeting, Voiceprint, VoiceprintOrigin};
use broscribe_core::{Error, Library, MeetingId, PersonId, Result, SpeakerId, cleanup, ops};
use broscribe_models::SpeakerEmbedder;
use broscribe_platform::DecoderChain;
use serde::Serialize;

use crate::analyze::centroid_of;
use crate::audio::{
    CheckedFiles, TrackSource, decode_meeting_ranges, decode_ranges_16k, meeting_tracks,
};
use crate::confirm::speaker_centroid_turns;

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ReembedReport {
    /// The new embedding model.
    pub model: String,
    /// Meetings whose files changed.
    pub meetings_updated: usize,
    pub speakers_recomputed: usize,
    /// Speakers left with their old-model centroid (no audio, or no clean
    /// turn the model could embed).
    pub speakers_kept: usize,
    pub voiceprints_added: usize,
    /// Old-model voiceprints that could not be recomputed (no audio or no
    /// source meeting).
    pub voiceprints_kept: usize,
    /// Meetings that needed work but whose recording is not available.
    pub meetings_without_audio: usize,
    /// Meetings with a referenced file another recording was saved over: as
    /// with a missing file, their old voices are kept.
    pub recordings_replaced: usize,
}

/// Recomputes centroids and voiceprints with `embedder`'s model.
pub fn reembed(
    lib: &Library,
    decoders: &DecoderChain,
    embedder: &dyn SpeakerEmbedder,
) -> Result<ReembedReport> {
    reembed_in(lib, decoders, embedder, None)
}

/// [`reembed`] for `meetings` only: their centroids and the voiceprints
/// learned from them (enrollments are left to a library-wide pass). The
/// retry of a manifest whose meetings use another model runs this.
pub fn reembed_meetings(
    lib: &Library,
    decoders: &DecoderChain,
    embedder: &dyn SpeakerEmbedder,
    meetings: &BTreeSet<MeetingId>,
) -> Result<ReembedReport> {
    reembed_in(lib, decoders, embedder, Some(meetings))
}

/// Whether `meeting` has a recording track a re-embedding can decode: one
/// that opens as a file (a deleted recording, a dangling link or a folder
/// does not). A failure to look is an error.
pub fn audio_to_reembed(lib: &Library, meeting: &Meeting) -> Result<bool> {
    let dir = lib.meeting_dir(&meeting.id)?;
    for source in meeting_tracks(meeting) {
        // `join` keeps an absolute path as it is.
        if cleanup::openable_file(&dir.join(&source.path))? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn reembed_in(
    lib: &Library,
    decoders: &DecoderChain,
    embedder: &dyn SpeakerEmbedder,
    only: Option<&BTreeSet<MeetingId>>,
) -> Result<ReembedReport> {
    let model = embedder.model_id().to_owned();
    let mut report = ReembedReport {
        model: model.clone(),
        ..ReembedReport::default()
    };

    // Old-model prints of people with a voiceprints file, by source meeting.
    let mut prints: BTreeMap<MeetingId, Vec<(PersonId, Voiceprint)>> = BTreeMap::new();
    let mut enrollments = Vec::new();
    // What earlier passes already made for this model.
    let mut have = BTreeSet::new();
    // One file that cannot be read must not hold back the others, nor let the
    // pass end as complete: its error is returned once the rest is done.
    let mut failed = None;
    let (people, skipped) = lib.list_people_with_skipped()?;
    for file in skipped {
        let error = std::io::Error::other(file.error);
        attempt::<()>(&mut failed, Err(Error::io_at(&file.path, error)));
    }
    for person in people {
        let Some(vps) = attempt(&mut failed, lib.load_voiceprints(&person.id)) else {
            continue;
        };
        if !ops::voiceprints_match(&person.id, &vps) {
            continue;
        }
        let current = vps.embeddings.iter().filter(|e| e.model == model);
        have.extend(current.map(|e| e.id.clone()));
        for vp in vps.embeddings.iter().filter(|e| e.model != model) {
            let Some(origin) = VoiceprintOrigin::of_source(&vp.source) else {
                report.voiceprints_kept += 1;
                continue;
            };
            if have.contains(&new_id(&person.id, &model, vp, origin)) {
                continue;
            }
            match &vp.source.meeting_id {
                Some(m) => prints
                    .entry(m.clone())
                    .or_default()
                    .push((person.id.clone(), vp.clone())),
                None if vp.source.kind == schema::VoiceprintKind::Enrollment => {
                    enrollments.push((person.id.clone(), vp.clone()));
                }
                None => report.voiceprints_kept += 1,
            }
        }
    }

    let load = Library::load_meeting_without_words_at;
    let homes: Box<dyn Iterator<Item = Result<_>>> = match only {
        Some(ids) => {
            let dirs = ids
                .iter()
                .map(|id| lib.meeting_dir(id))
                .collect::<Result<Vec<_>>>()?;
            Box::new(
                dirs.into_iter()
                    .map(|dir| load(lib, &dir).map(|m| (dir, m))),
            )
        }
        None => Box::new(lib.meeting_homes(load)?),
    };
    if let Some(ids) = only {
        enrollments.clear();
        prints.retain(|meeting, _| ids.contains(meeting));
    }
    let mut checked = CheckedFiles::default();
    for home in homes {
        let Some((dir, meeting)) = attempt(&mut failed, home) else {
            continue;
        };
        let speakers: Vec<SpeakerId> = meeting
            .speakers
            .iter()
            .filter(|s| s.centroid.as_ref().is_some_and(|c| c.model != model))
            .map(|s| s.id)
            .collect();
        let mut todo = prints.remove(&meeting.id).unwrap_or_default();
        // A print without a hash gets the recording's once it is recomputed.
        let recording = meeting.recording.as_ref().map(|r| r.sha256.as_str());
        todo.retain(|(person, vp)| {
            let sha256 = vp.source.sha256.as_deref().or(recording);
            let origin = VoiceprintOrigin::new(sha256, &meeting.id);
            !have.contains(&new_id(person, &model, vp, origin))
        });
        if speakers.is_empty() && todo.is_empty() {
            continue;
        }
        let tracks = meeting_tracks(&meeting);
        let mut available_tracks = Vec::new();
        for source in &tracks {
            let there = cleanup::is_file(&dir.join(&source.path));
            if attempt(&mut failed, there) == Some(true) {
                available_tracks.push(source);
            }
        }
        if available_tracks.is_empty() {
            report.meetings_without_audio += 1;
            report.speakers_kept += speakers.len();
            report.voiceprints_kept += todo.len();
            continue;
        }
        let available_names: std::collections::HashSet<&str> =
            available_tracks.iter().map(|s| s.track.as_str()).collect();
        let mut speakers_by_track: BTreeMap<&str, Vec<SpeakerId>> = BTreeMap::new();
        for id in speakers {
            let track = meeting.speaker(id).map(|s| s.track.as_str()).unwrap_or("");
            if available_names.contains(track) {
                speakers_by_track.entry(track).or_default().push(id);
            } else {
                report.speakers_kept += 1;
            }
        }
        let user = ops::UserSpeakerEvidence::of(&meeting);
        let mut prints_by_track: BTreeMap<String, Vec<(PersonId, Voiceprint)>> = BTreeMap::new();
        for (person, vp) in todo {
            if !user.allows_voiceprint(&meeting, &vp, &person) {
                report.voiceprints_kept += 1;
                continue;
            }
            let Some(track) = origin_track(&meeting, &vp, &tracks)
                .filter(|track| available_names.contains(track))
            else {
                report.voiceprints_kept += 1;
                continue;
            };
            prints_by_track
                .entry(track.to_owned())
                .or_default()
                .push((person, vp));
        }
        // Decode one audio track at a time and release its PCM before moving
        // to the next, avoiding holding every track in RAM simultaneously.
        let mut replaced = false;
        let mut centroids = Vec::new();
        let mut new_prints: BTreeMap<PersonId, Vec<(Voiceprint, Voiceprint)>> = BTreeMap::new();
        for source in &available_tracks {
            let track_speakers = speakers_by_track
                .get(source.track.as_str())
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let track_prints = prints_by_track.remove(&source.track).unwrap_or_default();
            if track_speakers.is_empty() && track_prints.is_empty() {
                continue;
            }
            let mut wanted: Vec<_> = track_prints
                .iter()
                .flat_map(|(_, vp)| turns_of(vp))
                .collect();
            let mut speaker_turns = Vec::new();
            for &id in track_speakers {
                let turns = speaker_centroid_turns(lib, &meeting, id);
                if let Some(turns) = attempt(&mut failed, turns) {
                    wanted.extend(&turns);
                    speaker_turns.push((id, turns));
                }
            }
            let decoded =
                decode_meeting_ranges(lib, decoders, &meeting, source, &wanted, &mut checked);
            if decoded.as_ref().is_err_and(ops::is_recording_changed) {
                replaced = true;
                report.speakers_kept += track_speakers.len();
                report.voiceprints_kept += track_prints.len();
                continue;
            }
            let Some(samples) = attempt(&mut failed, decoded) else {
                continue;
            };
            for (id, turns) in speaker_turns {
                let local: Vec<_> = turns
                    .iter()
                    .map(|(a, b)| ((a - source.offset_s).max(0.0), b - source.offset_s))
                    .filter(|(a, b)| b > a)
                    .collect();
                match centroid_of(&samples, &local, embedder)? {
                    Some(mut c) => {
                        // Provenance is meeting time, as `multitrack::append` keeps it.
                        for range in &mut c.ranges {
                            *range = range.map(|t| (f64::from(t) + source.offset_s) as f32);
                        }
                        centroids.push((id, turns, c));
                    }
                    None => report.speakers_kept += 1,
                }
            }
            for (person, vp) in track_prints {
                let turns: Vec<_> = turns_of(&vp)
                    .into_iter()
                    .map(|(a, b)| (a - source.offset_s, b - source.offset_s))
                    .collect();
                match centroid_of(&samples, &turns, embedder)?
                    .map(|c| c.vector())
                    .transpose()?
                {
                    Some(v) => {
                        // The audio is known now: key by the recording.
                        let mut vp_source = vp.source.clone();
                        if vp_source.sha256.is_none() {
                            vp_source.sha256 = meeting.recording.as_ref().map(|r| r.sha256.clone());
                        }
                        let origin =
                            VoiceprintOrigin::new(vp_source.sha256.as_deref(), &meeting.id);
                        let id = new_id(&person, &model, &vp, origin);
                        let fresh = Voiceprint {
                            id,
                            model: model.clone(),
                            dim: v.len(),
                            vector_b64: schema::encode_vector(&v),
                            source: vp_source,
                            device: vp.device.clone(),
                            strength: vp.strength,
                            created_at: schema::now(),
                        };
                        new_prints
                            .entry(person.clone())
                            .or_default()
                            .push((vp, fresh));
                    }
                    None => report.voiceprints_kept += 1,
                }
            }
        }

        let (changed, recomputed, added) = ops::with_index(lib, |tx, index: &mut Index| {
            let mut recomputed = 0;
            let snapshot = &meeting;
            let current = tx.library().load_meeting(&snapshot.id);
            let Some(mut meeting) = attempt(&mut failed, current) else {
                return Ok((false, 0, 0));
            };
            // Speaker IDs, turns and audio were read from `snapshot`: after a
            // reanalysis meanwhile (another speaker namespace or recording)
            // they belong to another analysis and nothing computed here
            // applies. The next run starts from the new analysis.
            let same_analysis = meeting.speaker_namespace == snapshot.speaker_namespace
                && meeting.recording.as_ref().map(|r| &r.sha256)
                    == snapshot.recording.as_ref().map(|r| &r.sha256);
            for (id, turns, c) in centroids.iter().filter(|_| same_analysis) {
                let now = speaker_centroid_turns(tx.library(), &meeting, *id);
                // Re-read under the lock: a voice forgotten (or recomputed, or
                // whose usable turns changed) meanwhile keeps what it has now.
                let unchanged = meeting.speaker(*id).map(|s| &s.centroid)
                    == snapshot.speaker(*id).map(|s| &s.centroid)
                    && attempt(&mut failed, now).as_ref() == Some(turns);
                if let Some(s) = meeting.speaker_mut(*id)
                    && unchanged
                    && s.centroid.as_ref().is_some_and(|old| old.model != model)
                {
                    s.centroid = Some(c.clone());
                    recomputed += 1;
                }
            }
            if recomputed > 0 {
                meeting.updated_at = schema::now();
                tx.save_meeting(&meeting)?;
                index.upsert_meeting(tx, &meeting)?;
            }
            let mut added = 0;
            let user = ops::UserSpeakerEvidence::of(&meeting);
            for (person, list) in new_prints.iter().filter(|_| same_analysis) {
                let lib = tx.library().clone();
                let Some(mut vps) = attempt(&mut failed, lib.load_voiceprints(person)) else {
                    continue;
                };
                if !ops::voiceprints_match(person, &vps) {
                    continue;
                }
                let known: BTreeSet<String> = vps.embeddings.iter().map(|e| e.id.clone()).collect();
                // A print corrected away (or changed) during inference must
                // not come back under the new model.
                let fresh: Vec<Voiceprint> = list
                    .iter()
                    .filter(|(old, new)| {
                        !known.contains(&new.id)
                            && !vps.explicitly_removed(new)
                            && vps.embeddings.iter().any(|e| e == old)
                            && user.allows_voiceprint(&meeting, old, person)
                    })
                    .map(|(_, new)| new.clone())
                    .collect();
                if !fresh.is_empty() {
                    added += fresh.len();
                    vps.upsert(fresh);
                    ops::cap_confirmed_voiceprints(&mut vps, &model)?;
                    tx.save_voiceprints(&vps)?;
                }
            }
            Ok((recomputed > 0 || added > 0, recomputed, added))
        })?;
        report.meetings_updated += usize::from(changed);
        report.recordings_replaced += usize::from(replaced);
        report.speakers_recomputed += recomputed;
        report.speakers_kept += centroids.len() - recomputed;
        report.voiceprints_added += added;
    }
    // Prints whose source meeting no longer exists.
    report.voiceprints_kept += prints.values().map(Vec::len).sum::<usize>();
    // Group enrollment voiceprints by `(person, sha)` so each enrollment WAV
    // clip is decoded once and committed in a single `WriteTx` per clip.
    let mut grouped_enrollments: BTreeMap<(PersonId, String), Vec<Voiceprint>> = BTreeMap::new();
    for (person, vp) in enrollments {
        let Some(sha) = vp
            .source
            .sha256
            .as_deref()
            .filter(|sha| sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        else {
            report.voiceprints_kept += 1;
            continue;
        };
        grouped_enrollments
            .entry((person, sha.to_owned()))
            .or_default()
            .push(vp);
    }
    for ((person, sha), clip_vps) in grouped_enrollments {
        let path = lib
            .person_dir(&person)
            .join("enrollment")
            .join(format!("{sha}.wav"));
        match attempt(&mut failed, cleanup::is_file(&path)) {
            Some(true) => {}
            Some(false) => {
                report.voiceprints_kept += clip_vps.len();
                continue;
            }
            None => continue,
        }
        let wanted: Vec<_> = clip_vps.iter().flat_map(turns_of).collect();
        let decoded = decode_ranges_16k(decoders, &path, &wanted);
        let Some(samples) = attempt(&mut failed, decoded) else {
            continue;
        };
        let mut produced: Vec<(Voiceprint, Voiceprint)> = Vec::with_capacity(clip_vps.len());
        for vp in clip_vps {
            let Some(centroid) = centroid_of(&samples, &turns_of(&vp), embedder)? else {
                report.voiceprints_kept += 1;
                continue;
            };
            let vector = centroid.vector()?;
            let fresh = Voiceprint {
                id: new_id(
                    &person,
                    &model,
                    &vp,
                    VoiceprintOrigin::Recording { sha256: &sha },
                ),
                model: model.clone(),
                dim: vector.len(),
                vector_b64: schema::encode_vector(&vector),
                source: vp.source.clone(),
                device: vp.device.clone(),
                strength: vp.strength,
                created_at: schema::now(),
            };
            produced.push((vp, fresh));
        }
        if produced.is_empty() {
            continue;
        }
        report.voiceprints_added += lib.write(|tx| {
            let prints = tx.library().load_voiceprints(&person);
            let Some(mut prints) = attempt(&mut failed, prints) else {
                return Ok(0);
            };
            if !ops::voiceprints_match(&person, &prints) {
                return Ok(0);
            }
            let mut to_upsert = Vec::new();
            for (vp, fresh) in produced {
                // Redo/forget during inference must not resurrect the old passage.
                if prints.embeddings.iter().any(|v| v == &vp)
                    && !prints.embeddings.iter().any(|v| v.id == fresh.id)
                    && !to_upsert.iter().any(|v: &Voiceprint| v.id == fresh.id)
                {
                    to_upsert.push(fresh);
                }
            }
            if to_upsert.is_empty() {
                return Ok(0);
            }
            let added = to_upsert.len();
            prints.upsert(to_upsert);
            ops::cap_confirmed_voiceprints(&mut prints, &model)?;
            tx.save_voiceprints(&prints)?;
            Ok(added)
        })?;
    }
    match failed {
        Some(error) => Err(error),
        None => Ok(report),
    }
}

/// The value, or `None` with the pass' first error kept in `failed`.
fn attempt<T>(failed: &mut Option<Error>, result: Result<T>) -> Option<T> {
    result
        .map_err(|error| {
            failed.get_or_insert(error);
        })
        .ok()
}

/// The track `vp` was learned from: the one it names, the only one, or its
/// speaker's while the analysis is the same. Otherwise `None`: with several
/// tracks a similar voice is no proof of the track.
fn origin_track<'a>(
    meeting: &'a Meeting,
    vp: &'a Voiceprint,
    tracks: &'a [TrackSource],
) -> Option<&'a str> {
    let source = &vp.source;
    if let Some(line) = &source.line {
        return Some(&line.track);
    }
    if let Some(track) = &source.speaker_track {
        return Some(track);
    }
    if let [only] = tracks
        && meeting.tracks.len() <= 1
    {
        return Some(&only.track);
    }
    source
        .speaker_id
        .filter(|_| source.speaker_namespace == meeting.speaker_namespace)
        .and_then(|id| meeting.speaker(id))
        .map(|speaker| speaker.track.as_str())
}

/// The stretches `vp` was learned from, in seconds.
fn turns_of(vp: &Voiceprint) -> Vec<(f64, f64)> {
    let ranges = vp.source.audio_ranges();
    ranges.map(|[a, b]| (a.into(), b.into())).collect()
}

/// The deterministic ID of `vp`'s new-model counterpart from `origin`.
fn new_id(person: &PersonId, model: &str, vp: &Voiceprint, origin: VoiceprintOrigin<'_>) -> String {
    vp.source.id_for(person, model, origin)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Env;
    use crate::import::{ImportOptions, import_file};
    use crate::testutil::{conversation, models, write_wav};
    use broscribe_core::config::Config;
    use broscribe_core::paths;
    use broscribe_core::schema::Person;
    use broscribe_core::schema::{
        Strength, VoiceprintKind, VoiceprintSource, Voiceprints, encode_vector,
    };
    use broscribe_models::fakes::ToneEmbedder;
    use broscribe_platform::fakes::FakeProcessProbe;
    use broscribe_platform::symphonia_decoder::SymphoniaDecoder;

    #[test]
    fn reembed_recomputes_centroids_and_prints_but_never_fills_forgotten_voices() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("lib")).unwrap();
        let chain = DecoderChain::new(vec![Box::new(SymphoniaDecoder::new())]);
        let probe = FakeProcessProbe::new(std::process::id());
        let config = Config::default();
        let execution = crate::testutil::execution();
        let env = Env {
            lib: &lib,
            config: &config,
            decoders: &chain,
            probe: &probe,
            execution: &execution,
            progress: None,
        };
        let file = tmp.path().join("talk.wav");
        write_wav(
            &file,
            16_000,
            &conversation(&[(Some(0), 4.0), (Some(1), 4.0)]),
        );
        let out = import_file(&env, &mut models(), &file, &ImportOptions::default()).unwrap();
        let m = lib.load_meeting(&out.meeting_id).unwrap();
        let (s1, s2) = (m.speakers[0].id, m.speakers[1].id);
        let sha = m.recording.as_ref().unwrap().sha256.clone();

        // A person with one old-model hint print from this meeting, and a
        // forgotten voice (centroid None) on S2.
        let ana = Person::new(lib.new_person_id(), "Ana Example");
        let old = Voiceprint {
            id: schema::voiceprint_id(
                &ana.id,
                "nemo-titanet-large",
                VoiceprintOrigin::Recording { sha256: &sha },
                0.5,
                3.5,
                VoiceprintKind::Hint,
            ),
            model: "nemo-titanet-large".into(),
            dim: 2,
            vector_b64: encode_vector(&[1.0, 0.0]),
            source: VoiceprintSource {
                kind: VoiceprintKind::Hint,
                meeting_id: Some(m.id.clone()),
                sha256: Some(sha.clone()),
                start: 0.5,
                end: 3.5,
                ranges: Vec::new(),
                speaker_id: None,
                speaker_track: None,
                speaker_namespace: String::new(),
                line: None,
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        };
        lib.write(|tx| {
            tx.save_person(&ana)?;
            let mut vps = Voiceprints::empty(ana.id.clone());
            vps.upsert(vec![old.clone()]);
            tx.save_voiceprints(&vps)?;
            tx.update_meeting(&m.id, |m| {
                m.speaker_mut(s2).unwrap().centroid = None;
                Ok(())
            })
            .map(|_| ())
        })
        .unwrap();

        // A copy without its audio that sorts first must not use up the prints.
        let dir = lib.meeting_dir(&m.id).unwrap();
        let copy = dir.with_file_name("0-backup");
        std::fs::create_dir(&copy).unwrap();
        std::fs::copy(
            dir.join(paths::MEETING_JSON),
            copy.join(paths::MEETING_JSON),
        )
        .unwrap();

        let mut small = ToneEmbedder::new("wespeaker-resnet34-lm", 8);
        small.max_samples = Some(2 * 16_000);
        let r = reembed(&lib, &chain, &small).unwrap();
        assert_eq!(r.speakers_recomputed, 1);
        assert_eq!(r.voiceprints_added, 1);
        let after = lib.load_meeting(&m.id).unwrap();
        assert_eq!(
            after.speaker(s1).unwrap().centroid.as_ref().unwrap().model,
            "wespeaker-resnet34-lm"
        );
        assert!(after.speaker(s2).unwrap().centroid.is_none());
        let vps = lib.load_voiceprints(&ana.id).unwrap();
        assert_eq!(vps.embeddings.len(), 2);
        let new = vps
            .embeddings
            .iter()
            .find(|e| e.model == "wespeaker-resnet34-lm")
            .unwrap();
        assert_eq!((new.source.start, new.source.end), (0.5, 3.5));
        assert_eq!(new.dim, 8);

        // Running again changes nothing.
        let r2 = reembed(&lib, &chain, &small).unwrap();
        assert_eq!(r2.speakers_recomputed + r2.voiceprints_added, 0);
    }

    /// Runs `hook` once, on the first embedding, then defers to `inner`.
    struct Hooked<'a> {
        inner: ToneEmbedder,
        hook: std::cell::Cell<Option<Box<dyn FnOnce() + 'a>>>,
    }

    impl SpeakerEmbedder for Hooked<'_> {
        fn model_id(&self) -> &str {
            self.inner.model_id()
        }
        fn dim(&self) -> usize {
            self.inner.dim()
        }
        fn embed(&self, samples: &[f32]) -> Result<Option<Vec<f32>>> {
            if let Some(hook) = self.hook.take() {
                hook();
            }
            self.inner.embed(samples)
        }
    }

    /// A print corrected away while the new model runs must not come back
    /// as its new-model counterpart.
    #[test]
    fn reembed_skips_a_print_removed_during_inference() {
        reembed_with_a_change_during_inference(false);
    }

    /// Nor does a file restored into the wrong profile meanwhile replace the
    /// samples of the person it names.
    #[test]
    fn reembed_skips_a_voice_file_misplaced_during_inference() {
        reembed_with_a_change_during_inference(true);
    }

    fn reembed_with_a_change_during_inference(misplaced: bool) {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("lib")).unwrap();
        let chain = DecoderChain::new(vec![Box::new(SymphoniaDecoder::new())]);
        let probe = FakeProcessProbe::new(std::process::id());
        let config = Config::default();
        let execution = crate::testutil::execution();
        let env = Env {
            lib: &lib,
            config: &config,
            decoders: &chain,
            probe: &probe,
            execution: &execution,
            progress: None,
        };
        let file = tmp.path().join("talk.wav");
        write_wav(
            &file,
            16_000,
            &conversation(&[(Some(0), 4.0), (Some(1), 4.0)]),
        );
        let out = import_file(&env, &mut models(), &file, &ImportOptions::default()).unwrap();
        let m = lib.load_meeting(&out.meeting_id).unwrap();
        let sha = m.recording.as_ref().unwrap().sha256.clone();
        let ana = Person::new(lib.new_person_id(), "Ana Example");
        let other = lib.new_person_id();
        let old = Voiceprint {
            id: schema::voiceprint_id(
                &ana.id,
                "nemo-titanet-large",
                VoiceprintOrigin::Recording { sha256: &sha },
                0.5,
                3.5,
                VoiceprintKind::Hint,
            ),
            model: "nemo-titanet-large".into(),
            dim: 2,
            vector_b64: encode_vector(&[1.0, 0.0]),
            source: VoiceprintSource {
                kind: VoiceprintKind::Hint,
                meeting_id: Some(m.id.clone()),
                sha256: Some(sha.clone()),
                start: 0.5,
                end: 3.5,
                ranges: Vec::new(),
                speaker_id: None,
                speaker_track: None,
                speaker_namespace: String::new(),
                line: None,
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        };
        lib.write(|tx| {
            tx.save_person(&ana)?;
            let mut vps = Voiceprints::empty(ana.id.clone());
            vps.upsert(vec![old.clone()]);
            tx.save_voiceprints(&vps)
        })
        .unwrap();

        let embedder = Hooked {
            inner: ToneEmbedder::new("wespeaker-resnet34-lm", 8),
            hook: std::cell::Cell::new(Some(Box::new(|| {
                if misplaced {
                    let mut vps = lib.load_voiceprints(&ana.id).unwrap();
                    vps.person_id = other.clone();
                    let file = lib.person_dir(&ana.id).join(paths::VOICEPRINTS_JSON);
                    std::fs::write(file, serde_json::to_vec(&vps).unwrap()).unwrap();
                    return;
                }
                // The user corrects the print away after the snapshot.
                lib.write(|tx| {
                    let mut vps = tx.library().load_voiceprints(&ana.id)?;
                    vps.embeddings.retain(|e| e.id != old.id);
                    tx.save_voiceprints(&vps)
                })
                .unwrap();
            }))),
        };
        let r = reembed(&lib, &chain, &embedder).unwrap();
        assert_eq!(r.voiceprints_added, 0);
        assert!(!lib.person_dir(&other).exists());
        assert_eq!(
            lib.load_voiceprints(&ana.id).unwrap().embeddings.len(),
            usize::from(misplaced)
        );
    }

    /// A reanalysis that renumbers the speakers while the new model runs
    /// makes this pass' speaker IDs and turns another analysis': no centroid
    /// or print computed from them lands on the new one.
    #[test]
    fn reembed_never_applies_to_a_meeting_reanalysed_during_inference() {
        let fx = crate::testutil::Fixture::new();
        let file = fx.wav("renumbered.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
        let out = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
        let m = fx.lib.load_meeting(&out.meeting_id).unwrap();
        let sha = m.recording.as_ref().unwrap().sha256.clone();
        let ana = Person::new(fx.lib.new_person_id(), "Ana Example");
        let old = Voiceprint {
            id: schema::voiceprint_id(
                &ana.id,
                "nemo-titanet-large",
                VoiceprintOrigin::Recording { sha256: &sha },
                0.5,
                3.5,
                VoiceprintKind::Hint,
            ),
            model: "nemo-titanet-large".into(),
            dim: 2,
            vector_b64: encode_vector(&[1.0, 0.0]),
            source: VoiceprintSource {
                kind: VoiceprintKind::Hint,
                meeting_id: Some(m.id.clone()),
                sha256: Some(sha.clone()),
                start: 0.5,
                end: 3.5,
                ranges: Vec::new(),
                speaker_id: None,
                speaker_track: None,
                speaker_namespace: String::new(),
                line: None,
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        };
        fx.lib
            .write(|tx| {
                tx.save_person(&ana)?;
                let mut vps = Voiceprints::empty(ana.id.clone());
                vps.upsert(vec![old.clone()]);
                tx.save_voiceprints(&vps)
            })
            .unwrap();
        let embedder = Hooked {
            inner: ToneEmbedder::new("wespeaker-resnet34-lm", 8),
            hook: std::cell::Cell::new(Some(Box::new(|| {
                // A reanalysis publishes another speaker numbering.
                fx.lib
                    .write(|tx| {
                        tx.update_meeting(&m.id, |m| {
                            m.speaker_namespace = "after-reanalysis".into();
                            Ok(())
                        })
                        .map(|_| ())
                    })
                    .unwrap();
            }))),
        };
        let r = reembed(&fx.lib, &fx.chain, &embedder).unwrap();
        assert_eq!((r.speakers_recomputed, r.voiceprints_added), (0, 0));
        let after = fx.lib.load_meeting(&m.id).unwrap();
        assert!(after.speakers.iter().all(|s| {
            s.centroid
                .as_ref()
                .is_none_or(|c| c.model == "nemo-titanet-large")
        }));
        assert_eq!(
            fx.lib.load_voiceprints(&ana.id).unwrap().embeddings,
            vec![old]
        );
    }

    fn old_print(id: &str, model: &str, vector: &[f32], source: VoiceprintSource) -> Voiceprint {
        Voiceprint {
            id: id.into(),
            model: model.into(),
            dim: vector.len(),
            vector_b64: encode_vector(vector),
            source,
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        }
    }

    fn source(
        kind: VoiceprintKind,
        meeting_id: Option<MeetingId>,
        sha256: Option<String>,
    ) -> VoiceprintSource {
        VoiceprintSource {
            kind,
            meeting_id,
            sha256,
            start: 0.0,
            end: 3.0,
            ranges: Vec::new(),
            speaker_id: None,
            speaker_track: None,
            speaker_namespace: String::new(),
            line: None,
        }
    }

    fn save_prints(fx: &crate::testutil::Fixture, prints: Vec<Voiceprint>) -> Person {
        let person = Person::new(fx.lib.new_person_id(), "Ari Example");
        fx.lib
            .write(|tx| {
                tx.save_person(&person)?;
                let mut vps = Voiceprints::empty(person.id.clone());
                vps.upsert(prints);
                tx.save_voiceprints(&vps)
            })
            .unwrap();
        person
    }

    /// A recording, a clip, a meeting or a profile that cannot be opened now is
    /// neither missing nor a reason to stop: the pass does the rest, then
    /// fails, and running it again finishes the work.
    #[test]
    #[cfg(unix)]
    fn a_file_reembed_cannot_reach_fails_the_pass_after_the_rest() {
        use std::os::unix::fs::PermissionsExt as _;
        // What is done in the blocked pass: the centroid of the speaker named
        // as the person, the other speaker's, the person's clip and their
        // sample from the meeting.
        for (blocked, during, expected) in [
            ("recording", false, [false, false, true, false]),
            ("meeting", false, [false, false, true, false]),
            ("clip", false, [true, true, false, true]),
            ("profile", false, [false, true, false, false]),
            ("profile", true, [false, true, false, false]),
        ] {
            let fx = crate::testutil::Fixture::new();
            let file = fx.wav("m.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
            let out =
                import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
            let id = &out.meeting_id;
            let sha = "a".repeat(64);
            let clip = source(VoiceprintKind::Enrollment, None, Some(sha.clone()));
            let sample = source(VoiceprintKind::Hint, Some(id.clone()), None);
            let person = save_prints(
                &fx,
                vec![
                    old_print("clip", "old", &[1.0, 0.0], clip),
                    old_print("sample", "old", &[1.0, 0.0], sample),
                ],
            );
            fx.lib
                .write(|tx| {
                    tx.update_meeting(id, |m| {
                        m.speakers[0].person_id = Some(person.id.clone());
                        m.speakers[0].assignment = schema::Assignment::Confirmed;
                        let recording = m.recording.as_mut().unwrap();
                        recording.sources = vec![schema::RecordingSource {
                            path: file.clone(),
                            track_index: 0,
                            offset_s: 0.0,
                            sha256: recording.sha256.clone(),
                        }];
                        Ok(())
                    })
                })
                .unwrap();
            let profile = fx.lib.person_dir(&person.id);
            let clips = profile.join("enrollment");
            std::fs::create_dir_all(&clips).unwrap();
            write_wav(
                &clips.join(format!("{sha}.wav")),
                16_000,
                &conversation(&[(Some(0), 3.0)]),
            );
            let folder = match blocked {
                "recording" => fx.input.clone(),
                "meeting" => fx.lib.meeting_dir(id).unwrap(),
                "clip" => clips,
                _ => profile,
            };
            let mode = |mode| {
                std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            let done = || {
                let meeting = fx.lib.load_meeting(id).unwrap();
                let prints = fx.lib.load_voiceprints(&person.id).unwrap().embeddings;
                let centroid =
                    |i: usize| meeting.speakers[i].centroid.as_ref().unwrap().model == "new";
                let print = |kind| {
                    let mut new = prints.iter().filter(|p| p.model == "new");
                    new.any(|p| p.source.kind == kind)
                };
                [
                    centroid(0),
                    centroid(1),
                    print(VoiceprintKind::Enrollment),
                    print(VoiceprintKind::Hint),
                ]
            };
            // The profile can also go between the inference and the save.
            let hook: Option<Box<dyn FnOnce()>> = if during {
                Some(Box::new(|| mode(0o000)))
            } else {
                mode(0o000);
                None
            };
            let embedder = Hooked {
                inner: ToneEmbedder::new("new", 8),
                hook: std::cell::Cell::new(hook),
            };
            let result = reembed(&fx.lib, &fx.chain, &embedder);
            mode(0o700);
            let case = format!("{blocked}, during inference: {during}");
            assert_eq!(result.map_err(|e| e.code()).unwrap_err(), "io", "{case}");
            assert_eq!(done(), expected, "{case}");
            reembed(&fx.lib, &fx.chain, &embedder).unwrap();
            assert_eq!(done(), [true; 4], "{case}");
        }
    }

    /// Two people talk at once, one on the microphone, one on the system
    /// track. A print that names neither its track nor a current speaker stays
    /// on the old model, however well a voice there matches it.
    #[test]
    fn a_print_is_never_learned_from_another_track() {
        let fx = crate::testutil::Fixture::new();
        let mic_file = fx.wav("mic.wav", &[(Some(0), 4.0)]);
        let file = fx.wav("system.wav", &[(Some(1), 4.0)]);
        let out = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
        let old_model = fx.config.profile.speaker_embedding.as_str();
        let voice = [1.0, 0.0];
        let mic = SpeakerId::new(2).unwrap();
        let embedder = ToneEmbedder::new("new", 8);
        let single = fx.lib.load_meeting(&out.meeting_id).unwrap();
        // Migrates one print of `mic` in the analysis `namespace`, or of no
        // speaker; `Some` is the voice the new one holds.
        let learned = |meeting: &Meeting, namespace: Option<&str>| {
            let mut source = source(VoiceprintKind::Hint, Some(meeting.id.clone()), None);
            source.speaker_id = namespace.map(|_| mic);
            source.speaker_namespace = namespace.unwrap_or_default().into();
            let person = save_prints(&fx, vec![old_print("old", old_model, &voice, source)]);
            fx.lib.write(|tx| tx.save_meeting(meeting)).unwrap();
            let report = reembed(&fx.lib, &fx.chain, &embedder).unwrap();
            let prints = fx.lib.load_voiceprints(&person.id).unwrap().embeddings;
            let new = prints.iter().find(|p| p.model == "new");
            let counts = (report.voiceprints_added, report.voiceprints_kept);
            assert_eq!(counts, if new.is_some() { (1, 0) } else { (0, 1) });
            let new = new.map(|p| p.vector().unwrap());
            fx.lib
                .write(|tx| tx.save_voiceprints(&Voiceprints::empty(person.id.clone())))
                .unwrap();
            new
        };
        let same = |learned: Option<Vec<f32>>, tone| {
            let audio = conversation(&[(Some(tone), 3.0)]);
            let expected = embedder.embed(&audio).unwrap().unwrap();
            broscribe_core::identity::cosine(&learned.unwrap(), &expected) > 0.999
        };

        let mut both = single.clone();
        both.tracks.insert(
            0,
            schema::Track {
                id: "mic".into(),
                role: schema::TrackRole::Mic,
            },
        );
        both.speakers.push(schema::Speaker::new(mic, "mic"));
        let mut line = both.segments[0].clone();
        line.id = both.segments.len() as u32;
        line.track = "mic".into();
        line.speaker = Some(mic);
        both.segments.push(line);
        let recording = both.recording.as_mut().unwrap();
        recording.sources = [mic_file, file]
            .map(|path| schema::RecordingSource {
                sha256: crate::audio::file_sha256(&path).unwrap().0,
                path,
                track_index: 0,
                offset_s: 0.0,
            })
            .into();
        let current = Some(both.speaker_namespace.as_str());

        assert!(same(learned(&both, current), 0));
        assert_eq!(learned(&both, None), None);
        assert_eq!(learned(&both, Some("an earlier analysis")), None);
        // The microphone's voice is known and matches exactly.
        let mut clear = both.clone();
        clear.speaker_mut(mic).unwrap().centroid =
            Some(schema::Centroid::new(old_model, &voice, 1));
        assert_eq!(learned(&clear, None), None);
        // The microphone's file is gone.
        let mut gone = both.clone();
        gone.recording.as_mut().unwrap().sources[0].path = fx.input.join("gone.wav");
        assert_eq!(learned(&gone, current), None);
        // With a single track there is nothing to mistake.
        assert!(same(learned(&single, None), 1));
    }

    /// The new model's centroid follows the same edits as the normal one:
    /// no line corrected to someone else, no sample removed in People, even
    /// when the removal lands during inference.
    #[test]
    fn reembedded_centroids_leave_out_corrected_and_removed_speech() {
        let fx = crate::testutil::Fixture::new();
        let file = fx.wav(
            "edited.wav",
            &[
                (Some(0), 7.0),
                (Some(1), 2.0),
                (Some(0), 3.0),
                (Some(1), 2.0),
                (Some(0), 4.0),
            ],
        );
        let mut set = models();
        let out = import_file(&fx.env(), &mut set, &file, &ImportOptions::default()).unwrap();
        let id = &out.meeting_id;
        let old_model = &fx.config.profile.speaker_embedding;
        let speaker = SpeakerId::new(1).unwrap();
        ops::with_index(&fx.lib, |tx, index| {
            let meeting = tx.update_meeting(id, |m| {
                let template = m.segments[0].clone();
                m.segments = [
                    (1, 0., 7.),
                    (2, 7., 9.),
                    (1, 9., 12.),
                    (2, 12., 14.),
                    (1, 14., 18.),
                ]
                .into_iter()
                .enumerate()
                .map(|(i, (voice, start, end))| schema::Segment {
                    id: i as u32,
                    speaker: SpeakerId::new(voice).ok(),
                    start,
                    end,
                    text: format!("Synthetic {i}"),
                    words: Vec::new(),
                    ..template.clone()
                })
                .collect();
                Ok(())
            })?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        let samples =
            crate::confirmation_samples(&fx.lib, &fx.chain, set.embedder.as_ref(), id, speaker)
                .unwrap();
        assert_eq!(samples.len(), 3);
        let person = ops::with_index(&fx.lib, |tx, index| {
            let named =
                ops::name_speaker(tx, index, id, speaker, "Ana Example", samples, old_model)?;
            let line = ops::segment_fingerprint(&tx.load_meeting(id)?.segments[0]);
            ops::set_utterance_people(tx, index, id, &[line], Some("Bea Example"), old_model)?;
            Ok(named.person_id)
        })
        .unwrap();
        let centroid = || {
            let meeting = fx.lib.load_meeting(id).unwrap();
            meeting.speaker(speaker).unwrap().centroid.clone().unwrap()
        };
        assert_eq!(&centroid().model, old_model);

        let embedder = Hooked {
            inner: ToneEmbedder::new("new", 8),
            hook: std::cell::Cell::new(Some(Box::new(|| {
                let prints = fx.lib.load_voiceprints(&person).unwrap().embeddings;
                let last = prints
                    .iter()
                    .find(|p| p.model == *old_model && p.source.start > 13.0)
                    .unwrap();
                fx.lib
                    .write(|tx| ops::remove_voice_sample(tx, &person, &last.id))
                    .unwrap();
            }))),
        };
        reembed(&fx.lib, &fx.chain, &embedder).unwrap();
        assert_eq!(&centroid().model, old_model);

        reembed(&fx.lib, &fx.chain, &embedder).unwrap();
        let new = centroid();
        assert_eq!(new.model, "new");
        assert!(
            new.ranges.iter().all(|&[a, b]| a > 8.5 && b < 12.5),
            "{:?}",
            new.ranges
        );
    }

    /// Hints and automatic samples leave no removal record, so the copy on
    /// the earlier model used to bring a removed one back, also one from
    /// before hints named their track.
    #[test]
    fn a_removed_hint_does_not_return_from_an_earlier_model() {
        let fx = crate::testutil::Fixture::new();
        let file = fx.wav("call.wav", &[(Some(0), 4.0)]);
        let out = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
        let old_model = fx.config.profile.speaker_embedding.as_str();
        let embedder = ToneEmbedder::new("new", 8);
        for kind in [VoiceprintKind::Hint, VoiceprintKind::Auto] {
            let source = source(kind, Some(out.meeting_id.clone()), None);
            let person = save_prints(&fx, vec![old_print("old", old_model, &[1.0, 0.0], source)]);
            let prints = || fx.lib.load_voiceprints(&person.id).unwrap().embeddings;
            reembed(&fx.lib, &fx.chain, &embedder).unwrap();
            let mut new = prints().into_iter().find(|p| p.model == "new").unwrap();
            new.source.speaker_track = Some("t0".into());
            fx.lib
                .write(|tx| tx.upsert_voiceprints(&person.id, vec![new.clone()]))
                .unwrap();
            // A later analysis found nobody. The track is still the only one.
            fx.lib
                .write(|tx| {
                    tx.update_meeting(&out.meeting_id, |m| {
                        m.speakers.clear();
                        m.segments.clear();
                        Ok(())
                    })
                })
                .unwrap();
            let preview = ops::remove_voice_sample_preview(&fx.lib, &person.id, &new.id);
            assert_eq!(preview.unwrap().copies, 1);
            let (_, undo) = ops::with_index(&fx.lib, |tx, index| {
                ops::record_review_edit(tx, index, "new", |tx, _| {
                    ops::remove_voice_sample(tx, &person.id, &new.id)
                })
            })
            .unwrap();
            reembed(&fx.lib, &fx.chain, &embedder).unwrap();
            assert!(prints().is_empty(), "{kind:?}");
            // An automatic sample returns only to a speaker with the name.
            let undone = undo.unwrap().replay(&fx.lib, false).is_ok();
            let returned = if kind == VoiceprintKind::Hint { 2 } else { 0 };
            assert_eq!((undone, prints().len()), (returned > 0, returned));
        }
    }

    /// A file kept in place can hold another recording later: its speech is
    /// never learned, or played, as this meeting's.
    #[test]
    fn a_replaced_reference_file_teaches_no_voice() {
        let fx = crate::testutil::Fixture::new();
        let file = fx.wav("call.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
        let other = fx.wav("other.wav", &[(Some(2), 4.0), (Some(3), 4.0)]);
        let options = ImportOptions {
            handling: Some(schema::Handling::Reference),
            ..Default::default()
        };
        let mut set = models();
        let id = import_file(&fx.env(), &mut set, &file, &options)
            .unwrap()
            .meeting_id;
        let speaker = SpeakerId::new(1).unwrap();
        let sample =
            || crate::confirmation_samples(&fx.lib, &fx.chain, set.embedder.as_ref(), &id, speaker);
        let samples = sample().unwrap();
        let model = &fx.config.profile.speaker_embedding;
        let person = ops::with_index(&fx.lib, |tx, index| {
            ops::name_speaker(tx, index, &id, speaker, "Ana Example", samples, model)
        })
        .unwrap()
        .person_id;
        let saved = || {
            let meeting = fx.lib.load_meeting(&id).unwrap();
            (meeting, fx.lib.load_voiceprints(&person).unwrap())
        };
        let before = saved();
        // Replaced while the samples are read, then before.
        let during = crate::testutil::ReplacedOnRead(other);
        let during = DecoderChain::new(vec![Box::new(during)]);
        for refused in [
            crate::confirmation_samples(&fx.lib, &during, set.embedder.as_ref(), &id, speaker)
                .map(drop),
            sample().map(drop),
            crate::audio::playback_mix(&fx.lib, &fx.chain, &before.0).map(drop),
            crate::audio::playback_clip(&fx.lib, &fx.chain, &before.0, 0..16_000).map(drop),
        ] {
            let error = refused.unwrap_err();
            assert!(ops::is_recording_changed(&error), "{error}");
        }
        // Later voice-model switches end like one with a missing file.
        let report = reembed(&fx.lib, &fx.chain, &ToneEmbedder::new("new", 8)).unwrap();
        assert_eq!((report.recordings_replaced, report.speakers_kept), (1, 2));
        assert_eq!(saved(), before);
    }

    #[test]
    fn enrollment_prints_reembed_from_sha_addressed_wav_ranges() {
        let fx = crate::testutil::Fixture::new();
        let person = Person::new(fx.lib.new_person_id(), "Ari Example");
        let sha = "a".repeat(64);
        let dir = fx.lib.person_dir(&person.id).join("enrollment");
        std::fs::create_dir_all(&dir).unwrap();
        write_wav(
            &dir.join(format!("{sha}.wav")),
            16_000,
            &conversation(&[(Some(0), 3.0), (None, 6.0), (Some(1), 3.0)]),
        );
        let vp = Voiceprint {
            id: "passage".into(),
            model: "old".into(),
            dim: 2,
            vector_b64: encode_vector(&[1.0, 0.0]),
            source: VoiceprintSource {
                kind: VoiceprintKind::Enrollment,
                meeting_id: None,
                sha256: Some(sha),
                start: 0.0,
                end: 3.0,
                ranges: Vec::new(),
                speaker_id: None,
                speaker_track: None,
                speaker_namespace: String::new(),
                line: None,
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        };
        let mut later = vp.clone();
        later.id = "later".into();
        (later.source.start, later.source.end) = (9.0, 12.0);
        fx.lib
            .write(|tx| {
                tx.save_person(&person)?;
                let mut vps = Voiceprints::empty(person.id.clone());
                vps.upsert(vec![vp, later]);
                tx.save_voiceprints(&vps)
            })
            .unwrap();
        let small = ToneEmbedder::new("new", 8);
        assert_eq!(
            reembed(&fx.lib, &fx.chain, &small)
                .unwrap()
                .voiceprints_added,
            2
        );
        let vps = fx.lib.load_voiceprints(&person.id).unwrap();
        for (voice, start) in [(0, 0.0), (1, 9.0)] {
            let mut new = vps.embeddings.iter().filter(|v| v.model == "new");
            let new = new.find(|v| v.source.start == start).unwrap();
            let expected = small
                .embed(&conversation(&[(Some(voice), 3.0)]))
                .unwrap()
                .unwrap();
            assert!(broscribe_core::identity::cosine(&new.vector().unwrap(), &expected) > 0.999);
        }
        assert_eq!(
            reembed(&fx.lib, &fx.chain, &small)
                .unwrap()
                .voiceprints_added,
            0
        );
    }

    #[test]
    fn weak_prints_reembed_only_stored_clean_turn_ranges() {
        let fx = crate::testutil::Fixture::new();
        let file = fx.wav(
            "gapped.wav",
            &[(Some(0), 2.0), (Some(1), 8.0), (Some(0), 2.0)],
        );
        let out = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
        let person = Person::new(fx.lib.new_person_id(), "Bea Example");
        let vp = Voiceprint {
            id: "weak".into(),
            model: "nemo-titanet-large".into(),
            dim: 2,
            vector_b64: encode_vector(&[1.0, 0.0]),
            source: VoiceprintSource {
                kind: VoiceprintKind::Auto,
                meeting_id: Some(out.meeting_id),
                sha256: None,
                start: 0.0,
                end: 12.0,
                ranges: vec![[0.0, 2.0], [10.0, 12.0]],
                speaker_id: None,
                speaker_track: None,
                speaker_namespace: String::new(),
                line: None,
            },
            device: None,
            strength: Strength::Weak,
            created_at: schema::now(),
        };
        fx.lib
            .write(|tx| {
                tx.save_person(&person)?;
                let mut vps = Voiceprints::empty(person.id.clone());
                vps.upsert(vec![vp]);
                tx.save_voiceprints(&vps)
            })
            .unwrap();
        let small = ToneEmbedder::new("new", 8);
        assert_eq!(
            reembed(&fx.lib, &fx.chain, &small)
                .unwrap()
                .voiceprints_added,
            1
        );
        let vps = fx.lib.load_voiceprints(&person.id).unwrap();
        let new = vps.embeddings.iter().find(|v| v.model == "new").unwrap();
        let expected = small
            .embed(&conversation(&[(Some(0), 2.0)]))
            .unwrap()
            .unwrap();
        assert!(broscribe_core::identity::cosine(&new.vector().unwrap(), &expected) > 0.999);
        assert_eq!(new.source.ranges, [[0.0, 2.0], [10.0, 12.0]]);
        // The next pass knows the print it made by the recording: nothing is
        // decoded again.
        let again = reembed(&fx.lib, &DecoderChain::default(), &small).unwrap();
        assert_eq!(again.voiceprints_added, 0);
    }

    #[test]
    fn reembedded_centroid_ranges_stay_in_meeting_time_for_offset_sources() {
        let fx = crate::testutil::Fixture::new();
        let file = fx.wav("late.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
        let out = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
        // The same audio as a referenced source starting 5 s into the meeting.
        let before = fx
            .lib
            .write(|tx| {
                tx.update_meeting(&out.meeting_id, |m| {
                    let rec = m.recording.as_mut().unwrap();
                    rec.sources = vec![schema::RecordingSource {
                        path: rec.path.clone(),
                        track_index: 0,
                        offset_s: 5.0,
                        sha256: rec.sha256.clone(),
                    }];
                    for s in &mut m.segments {
                        s.start += 5.0;
                        s.end += 5.0;
                    }
                    for s in &mut m.speakers {
                        for r in &mut s.clean_speech {
                            *r = r.map(|t| t + 5.0);
                        }
                        let c = s.centroid.as_mut().unwrap();
                        for r in &mut c.ranges {
                            *r = r.map(|t| t + 5.0);
                        }
                    }
                    Ok(())
                })
            })
            .unwrap();
        let small = ToneEmbedder::new("new", 8);
        assert_eq!(
            reembed(&fx.lib, &fx.chain, &small)
                .unwrap()
                .speakers_recomputed,
            2
        );
        let after = fx.lib.load_meeting(&out.meeting_id).unwrap();
        assert_eq!(before.speakers.len(), after.speakers.len());
        for s in &after.speakers {
            let c = s.centroid.as_ref().unwrap();
            assert_eq!(c.model, "new");
            assert!(!c.ranges.is_empty());
            // Every range lies in this speaker's speech on the meeting timeline.
            assert!(
                c.ranges.iter().all(|r| {
                    let [start, end] = r.map(f64::from);
                    s.clean_speech
                        .iter()
                        .any(|&[from, to]| start >= from - 1e-3 && end <= to + 1e-3)
                }),
                "{:?} outside {:?}",
                c.ranges,
                s.clean_speech
            );
        }
    }
}
