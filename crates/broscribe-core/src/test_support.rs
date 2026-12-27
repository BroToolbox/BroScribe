//! Synthetic fixtures shared by workspace tests.

use std::path::{Path, PathBuf};

use crate::schema::{
    self, Assignment, Handling, Meeting, Recording, RecordingState, Segment, Speaker, Strength,
    Voiceprint, VoiceprintKind, VoiceprintSource, encode_vector,
};
use crate::{Library, PersonId, Result, SpeakerId};

/// An explicit case count takes precedence over long-running mode.
pub fn proptest_cases(default_cases: u32, long_cases: u32) -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| {
            let long =
                std::env::var("BROSCRIBE_PROPTEST_LONG").is_ok_and(|v| !v.is_empty() && v != "0");
            if long { long_cases } else { default_cases }
        })
}

/// Write the source files used to synthesize a migrated recording ledger.
pub fn write_legacy_recording(
    lib: &Library,
    meeting: &mut Meeting,
    write_fast_wav: impl FnOnce(&Path),
) -> Result<PathBuf> {
    lib.write(|tx| {
        let dir = tx.create_meeting_dir(meeting)?;
        let audio_path = dir.join("audio.wav");
        write_fast_wav(&audio_path);
        let bytes = std::fs::read(&audio_path)?;
        let sha = schema::sha256_hex(&bytes);
        meeting.recording = Some(Recording {
            state: RecordingState::Available,
            handling: Handling::Copy,
            path: PathBuf::from("audio.wav"),
            original_path: None,
            sha256: sha,
            source_sha256: None,
            sources: Vec::new(),
            bytes: bytes.len() as u64,
            retention_override: None,
            delete_after: None,
        });
        tx.save_meeting(meeting)?;
        Ok(dir)
    })
}

/// Add a system speaker and a two-second segment, returning its confirmed caption sample.
pub fn confirmed_caption_sample(
    meeting: &mut Meeting,
    person: &PersonId,
    sample_id: &str,
    text: &str,
) -> Voiceprint {
    let id = SpeakerId::new(1).unwrap();
    let mut speaker = Speaker::new(id, "system");
    speaker.assignment = Assignment::Auto;
    speaker.person_id = Some(person.clone());
    speaker.clean_speech = vec![[0.0, 2.0]];
    meeting.speakers.push(speaker);
    meeting
        .segments
        .push(Segment::new(0, "system", Some(id), 0.0, 2.0, text));
    let mut sample = Voiceprint {
        id: sample_id.into(),
        model: "tone".into(),
        dim: 2,
        vector_b64: encode_vector(&[1.0, 0.0]),
        source: VoiceprintSource {
            meeting_id: Some(meeting.id.clone()),
            ..VoiceprintSource::new(VoiceprintKind::Captions, 0.0, 2.0)
        },
        device: None,
        strength: Strength::Confirmed,
        created_at: schema::now(),
    };
    sample.source.set_speaker(meeting, id);
    sample
}
