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

/// A completed recording with two saved screen excerpts and no audio or speech.
pub fn saved_screen_text(lib: &Library) -> crate::MeetingId {
    use crate::{cleanup, ledger};
    let id = lib.new_meeting_id().unwrap();
    let session = "s-20261116-100000-abcd";
    let start = chrono::DateTime::parse_from_rfc3339("2026-11-16T10:00:00Z").unwrap();
    let mut m = Meeting::new(id.clone(), schema::Source::Recording, start);
    m.processing.status = schema::ProcessingStatus::Done;
    m.duration_s = 60.0;
    m.source_id = Some(format!("recording:{session}"));
    let end = chrono::DateTime::parse_from_rfc3339("2099-12-01T10:00:00Z").unwrap();
    let doc = serde_json::json!({
        "version": 1, "profile": lib.job_profile().unwrap(), "meeting": id,
        "session": session, "started_at": start, "capture_ms": 60000, "expires_at": end,
        "excerpts": [{
            "id": 1, "revision": 2, "app": "example.slides", "area": "region",
            "method": "local_ocr", "kind": "ticket", "first_ms": 3200, "last_ms": 3800,
            "text": "Status BUG-42"
        }, {
            "id": 2, "revision": 1, "app": "example.editor", "area": "window",
            "method": "accessibility", "kind": "code", "first_ms": 12000, "last_ms": 12800,
            "text": "Fix BUG-42"
        }]
    });
    crate::ops::with_index(lib, |tx, index| {
        let path = tx.create_meeting_dir(&m)?.join(cleanup::VISUAL_CONTEXT);
        tx.save_meeting(&m)?;
        index.upsert_meeting(tx, &m)?;
        let store = ledger::Store::library(tx.root());
        let owner = ledger::Owner::Meeting(id.clone());
        std::fs::write(&path, doc.to_string()).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        store.record_owned_mark(
            &owner,
            &path,
            ledger::Kind::Sidecar,
            ledger::full_file_mark(&path)?,
            cleanup::FileIdentity::from_file(&file).unwrap(),
        )?;
        store.update(&owner, |ledger| {
            let entry = ledger
                .entries
                .iter_mut()
                .find(|e| store.resolve(e) == path)
                .unwrap();
            entry.visual_lifetime = Some(ledger::visual::Lifetime::Until(end));
        })
    })
    .unwrap();
    id
}
