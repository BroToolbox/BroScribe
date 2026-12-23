//! Re-embedding after a speaker-embedding model switch (plan §13.9, §16.6).
//!
//! - Never runs diarization again: clean turns come from the stored segments
//!   (each speaker's runs of consecutive segments ≥ 1.5 s, the 20 longest,
//!   without speech corrected to someone else or removed from the voice);
//!   speaker IDs stay.
//! - Only speakers whose `centroid` is `Some` and from another model are
//!   recomputed; a `None` centroid (a forgotten voice) is never filled.
//! - Voiceprints are recomputed from their exact stored clean-turn ranges
//!   (legacy samples fall back to their envelope), including SHA-addressed
//!   enrollment WAVs. Old-model data stays; matching remains per model.
//!
//! Inference runs outside the lock; each meeting is committed on its own.

use std::collections::{BTreeMap, BTreeSet};

use broscribe_core::index::Index;
use broscribe_core::schema::{self, Meeting, Voiceprint, VoiceprintOrigin};
use broscribe_core::{Library, MeetingId, PersonId, Result, SpeakerId, cleanup, ops, paths};
use broscribe_models::SpeakerEmbedder;
use broscribe_platform::DecoderChain;
use serde::Serialize;

use crate::analyze::centroid_of;
use crate::audio::{decode_16k, decode_meeting_track, meeting_tracks};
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
        let path = if source.path.is_absolute() {
            source.path.clone()
        } else {
            dir.join(&source.path)
        };
        if cleanup::openable_file(&path)? {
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
    for person in lib.list_people()? {
        if !cleanup::is_file(&lib.person_dir(&person.id).join(paths::VOICEPRINTS_JSON))? {
            continue;
        }
        let vps = lib.load_voiceprints(&person.id)?;
        let have: BTreeSet<&str> = vps
            .embeddings
            .iter()
            .filter(|e| e.model == model)
            .map(|e| e.id.as_str())
            .collect();
        for vp in vps.embeddings.iter().filter(|e| e.model != model) {
            let Some(origin) = VoiceprintOrigin::of_source(&vp.source) else {
                report.voiceprints_kept += 1;
                continue;
            };
            if have.contains(new_id(&person.id, &model, vp, origin).as_str()) {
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

    let dirs = match only {
        Some(ids) => ids
            .iter()
            .map(|id| lib.meeting_dir(id))
            .collect::<Result<Vec<_>>>()?,
        None => lib.list_meeting_dirs()?,
    };
    if let Some(ids) = only {
        enrollments.clear();
        prints.retain(|meeting, _| ids.contains(meeting));
    }
    for dir in dirs {
        let meeting = lib.load_meeting_without_words_at(&dir)?;
        let speakers: Vec<SpeakerId> = meeting
            .speakers
            .iter()
            .filter(|s| s.centroid.as_ref().is_some_and(|c| c.model != model))
            .map(|s| s.id)
            .collect();
        let todo = prints.remove(&meeting.id).unwrap_or_default();
        if speakers.is_empty() && todo.is_empty() {
            continue;
        }
        let tracks = meeting_tracks(&meeting);
        // Only a sole original track can stand for a print without one.
        let single_track = match tracks.as_slice() {
            [only] => Some(only.track.clone()),
            _ => None,
        };
        let mut available_tracks = Vec::new();
        for source in tracks {
            // `join` keeps an absolute path as it is.
            if cleanup::is_file(&dir.join(&source.path))? {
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
            let selected = if let Some(line) = &vp.source.line {
                available_names
                    .contains(line.track.as_str())
                    .then_some(line.track.as_str())
            } else if let Some(track) = &vp.source.speaker_track {
                available_names
                    .contains(track.as_str())
                    .then_some(track.as_str())
            } else {
                // Only decode voiceprint + speaker centroids when legacy
                // voiceprints lack explicit line/track provenance.
                let old_vector = vp.vector()?;
                let inferred_track = meeting
                    .speakers
                    .iter()
                    .filter(|speaker| {
                        meeting.segments.iter().any(|s| {
                            s.speaker == Some(speaker.id)
                                && s.end > vp.source.start
                                && s.start < vp.source.end
                        })
                    })
                    .filter_map(|speaker| {
                        speaker
                            .centroid
                            .as_ref()
                            .filter(|c| c.model == vp.model)
                            .and_then(|c| c.vector().ok())
                            .map(|v| (speaker, broscribe_core::identity::cosine(&old_vector, &v)))
                    })
                    .max_by(|a, b| a.1.total_cmp(&b.1))
                    .map(|(s, _)| s.track.as_str());
                inferred_track
                    .or(single_track.as_deref())
                    .filter(|t| available_names.contains(t))
            };
            let Some(track) = selected else {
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
            let samples = decode_meeting_track(lib, decoders, &meeting, source)?;
            for &id in track_speakers {
                let turns = speaker_centroid_turns(lib, &meeting, id)?;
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
                let turns: Vec<_> = vp
                    .source
                    .audio_ranges()
                    .map(|[a, b]| {
                        (
                            f64::from(a) - source.offset_s,
                            f64::from(b) - source.offset_s,
                        )
                    })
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
            let mut meeting = tx.library().load_meeting(&snapshot.id)?;
            // Speaker IDs, turns and audio were read from `snapshot`: after a
            // reanalysis meanwhile (another speaker namespace or recording)
            // they belong to another analysis and nothing computed here
            // applies. The next run starts from the new analysis.
            let same_analysis = meeting.speaker_namespace == snapshot.speaker_namespace
                && meeting.recording.as_ref().map(|r| &r.sha256)
                    == snapshot.recording.as_ref().map(|r| &r.sha256);
            for (id, turns, c) in centroids.iter().filter(|_| same_analysis) {
                // Re-read under the lock: a voice forgotten (or recomputed, or
                // whose usable turns changed) meanwhile keeps what it has now.
                let unchanged = meeting.speaker(*id).map(|s| &s.centroid)
                    == snapshot.speaker(*id).map(|s| &s.centroid)
                    && speaker_centroid_turns(tx.library(), &meeting, *id)? == *turns;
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
                if !cleanup::is_file(&lib.person_dir(person).join(paths::VOICEPRINTS_JSON))? {
                    continue;
                }
                let mut vps = lib.load_voiceprints(person)?;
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
        if !cleanup::is_file(&path)? {
            report.voiceprints_kept += clip_vps.len();
            continue;
        }
        let samples = decode_16k(decoders, &path)?.samples;
        let mut produced: Vec<(Voiceprint, Voiceprint)> = Vec::with_capacity(clip_vps.len());
        for vp in clip_vps {
            let turns: Vec<_> = vp
                .source
                .audio_ranges()
                .map(|[a, b]| (f64::from(a), f64::from(b)))
                .collect();
            let Some(centroid) = centroid_of(&samples, &turns, embedder)? else {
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
            let mut prints = tx.library().load_voiceprints(&person)?;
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
    Ok(report)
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
        assert!(lib.load_voiceprints(&ana.id).unwrap().embeddings.is_empty());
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

    /// Audio that cannot be opened now is not missing: skipping it would
    /// report a finished pass that left voices on the old model.
    #[test]
    #[cfg(unix)]
    fn reembed_fails_on_audio_it_cannot_reach() {
        use std::os::unix::fs::PermissionsExt as _;
        let unreachable = |fx: &crate::testutil::Fixture, folder: &std::path::Path| {
            let mode = |mode| {
                std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            let embedder = ToneEmbedder::new("new", 8);
            mode(0o000);
            let blocked = reembed(&fx.lib, &fx.chain, &embedder);
            mode(0o700);
            assert_eq!(blocked.map_err(|e| e.code()).unwrap_err(), "io");
            reembed(&fx.lib, &fx.chain, &embedder).unwrap()
        };

        let fx = crate::testutil::Fixture::new();
        let file = fx.wav("m.wav", &[(Some(0), 4.0)]);
        let out = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
        fx.lib
            .write(|tx| {
                tx.update_meeting(&out.meeting_id, |m| {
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
        assert_eq!(unreachable(&fx, &fx.input).speakers_recomputed, 1);

        let fx = crate::testutil::Fixture::new();
        let sha = "a".repeat(64);
        let clip = source(VoiceprintKind::Enrollment, None, Some(sha.clone()));
        let person = save_prints(&fx, vec![old_print("clip", "old", &[1.0, 0.0], clip)]);
        let dir = fx.lib.person_dir(&person.id).join("enrollment");
        std::fs::create_dir_all(&dir).unwrap();
        write_wav(
            &dir.join(format!("{sha}.wav")),
            16_000,
            &conversation(&[(Some(0), 3.0)]),
        );
        assert_eq!(unreachable(&fx, &dir).voiceprints_added, 1);
    }

    /// Two people talk at once on separate tracks and the first track's file
    /// is gone. The track that is left holds the other person's voice.
    #[test]
    fn a_remaining_track_never_stands_in_for_a_missing_one() {
        let fx = crate::testutil::Fixture::new();
        let file = fx.wav("system.wav", &[(Some(1), 4.0)]);
        let out = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
        let old_model = fx.config.profile.speaker_embedding.as_str();
        let voice = [1.0, 0.0];
        let print = |id, model| {
            let source = source(VoiceprintKind::Hint, Some(out.meeting_id.clone()), None);
            old_print(id, model, &voice, source)
        };
        // One print matches the microphone's speaker, the other no speaker.
        let person = save_prints(&fx, vec![print("mic", old_model), print("older", "older")]);
        let single = fx.lib.load_meeting(&out.meeting_id).unwrap();
        fx.lib
            .write(|tx| {
                tx.update_meeting(&out.meeting_id, |m| {
                    let system = m.tracks[0].id.clone();
                    m.tracks.insert(
                        0,
                        schema::Track {
                            id: "mic".into(),
                            role: schema::TrackRole::Mic,
                        },
                    );
                    let id = SpeakerId::new(2).unwrap();
                    let mut speaker = schema::Speaker::new(id, "mic");
                    speaker.centroid = Some(schema::Centroid::new(old_model, &voice, 1));
                    m.speakers.push(speaker);
                    let mut segment = m.segments[0].clone();
                    assert_eq!(segment.track, system);
                    segment.id = m.segments.len() as u32;
                    segment.track = "mic".into();
                    segment.speaker = Some(id);
                    m.segments.push(segment);
                    let recording = m.recording.as_mut().unwrap();
                    recording.sources = [fx.input.join("gone.wav"), file.clone()]
                        .map(|path| schema::RecordingSource {
                            path,
                            track_index: 0,
                            offset_s: 0.0,
                            sha256: recording.sha256.clone(),
                        })
                        .into();
                    Ok(())
                })
            })
            .unwrap();
        let embedder = ToneEmbedder::new("new", 8);
        let r = reembed(&fx.lib, &fx.chain, &embedder).unwrap();
        assert_eq!((r.voiceprints_added, r.voiceprints_kept), (0, 2));
        let prints = || fx.lib.load_voiceprints(&person.id).unwrap().embeddings;
        assert_eq!(prints().len(), 2);

        // With a single original track there is nothing to mistake.
        fx.lib.write(|tx| tx.save_meeting(&single)).unwrap();
        let r = reembed(&fx.lib, &fx.chain, &embedder).unwrap();
        assert_eq!(r.voiceprints_added, 2);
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
            &conversation(&[(Some(0), 3.0), (Some(1), 3.0)]),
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
            .embed(&conversation(&[(Some(0), 3.0)]))
            .unwrap()
            .unwrap();
        assert!(broscribe_core::identity::cosine(&new.vector().unwrap(), &expected) > 0.999);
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
            let own = after
                .segments
                .iter()
                .filter(|seg| seg.speaker == Some(s.id));
            let (from, to) = own.fold((f64::MAX, f64::MIN), |(a, b), seg| {
                (a.min(seg.start), b.max(seg.end))
            });
            assert!(
                c.ranges
                    .iter()
                    .all(|r| f64::from(r[0]) >= from - 1e-3 && f64::from(r[1]) <= to + 1e-3),
                "{:?} outside {from}..{to}",
                c.ranges
            );
        }
    }
}
