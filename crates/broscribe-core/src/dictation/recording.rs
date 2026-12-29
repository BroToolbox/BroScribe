//! Only replay the bounded mono WAV produced by the dictation agent.
//! The recording itself never crosses the client/agent connection.

use std::io::Read as _;

use super::*;
use crate::schema::{now, sha256_hex};

pub const MAX_CAPTURE_SECONDS: u64 = 300;
const RATE: u32 = 16_000;
const HEADER: usize = 44;
const MAX_SIZE: u64 = HEADER as u64 + MAX_CAPTURE_SECONDS * RATE as u64 * 4;

/// Snapshot of the authorized source. The token binds the profile, entire
/// entry and exact audio, including on histories predating audio checksums.
pub struct DictationRecording {
    pub entry: DictationEntry,
    pub revision: String,
    pub wav: Vec<u8>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DictationRecognition {
    pub source_language: Option<String>,
}

impl DictationEntry {
    pub fn recording_expiry(
        &self,
        keep: DictationAudioRetention,
        at: DateTime<FixedOffset>,
    ) -> Result<Option<DateTime<FixedOffset>>> {
        Ok(retention_expiry(self.created_at.min(at), keep)?
            .zip(self.audio_expires_at)
            .map(|(policy, saved)| policy.min(saved))
            .filter(|expiry| *expiry > at))
    }
}

impl DictationStore {
    /// Inspect only headers when loading the list. Never read up to 100
    /// entire recordings to render a page. Validate all samples on use.
    pub fn replay_candidates(&self, entries: &[DictationEntry]) -> HashSet<DictationId> {
        if !entries.iter().any(|entry| entry.audio_file.is_some()) {
            return HashSet::new();
        }
        let Ok(policy) = self.policy() else {
            return HashSet::new();
        };
        entries
            .iter()
            .take(policy.history_max.into())
            .filter(|entry| {
                entry.audio_file.is_some() && self.open_recording(entry, policy.keep_audio).is_ok()
            })
            .map(|entry| entry.id.clone())
            .collect()
    }

    fn open_recording(
        &self,
        entry: &DictationEntry,
        keep: DictationAudioRetention,
    ) -> Result<(File, usize)> {
        if entry.recording_expiry(keep, now())?.is_none()
            || !matches!(entry.stage, Some(DictationStage::Finished) | None)
        {
            return Err(confirmation::changed());
        }
        let path = self.audio_path(entry)?.ok_or_else(confirmation::changed)?;
        let mut file = open_regular(&path, OpenOptions::new().read(true))?
            .ok_or_else(confirmation::changed)?;
        let size = file.metadata().map_err(|e| Error::io_at(&path, e))?.len();
        let mut header = [0; HEADER];
        if !(HEADER as u64 + 4..=MAX_SIZE).contains(&size)
            || !size.is_multiple_of(4)
            || file.read_exact(&mut header).is_err()
            || header != crate::audio::float_wav_header(size as u32 - HEADER as u32, RATE)
        {
            return Err(confirmation::changed());
        }
        Ok((file, size as usize))
    }

    fn recording_locked(&self, entry: &DictationEntry) -> Result<DictationRecording> {
        let keep = self.policy()?.keep_audio;
        let (file, size) = self.open_recording(entry, keep)?;
        let mut wav = Vec::with_capacity(size + 1);
        wav.extend_from_slice(&crate::audio::float_wav_header(
            size as u32 - HEADER as u32,
            RATE,
        ));
        file.take((size - HEADER + 1) as u64)
            .read_to_end(&mut wav)
            .map_err(|_| confirmation::changed())?;
        if wav.len() != size
            || wav[HEADER..]
                .as_chunks::<4>()
                .0
                .iter()
                .any(|s| !f32::from_le_bytes(*s).is_finite())
        {
            return Err(confirmation::changed());
        }
        let digest = sha256_hex(&wav);
        if entry
            .audio_sha256
            .as_ref()
            .is_some_and(|saved| *saved != digest)
            || entry.recording_expiry(keep, now())?.is_none()
        {
            return Err(confirmation::changed());
        }
        Ok(DictationRecording {
            // The client and the agent can reach one profile by different
            // paths (for example /tmp and /private/tmp on macOS).
            revision: confirmation::digest(&(
                "dictation-recording-v1",
                crate::fsutil::stable_path(&self.root)
                    .as_os_str()
                    .as_encoded_bytes(),
                entry,
                digest,
            ))?,
            entry: entry.clone(),
            wav,
        })
    }

    pub fn recording(&self, id: &DictationId) -> Result<DictationRecording> {
        if !self.root_exists()? {
            return Err(confirmation::changed());
        }
        let _lock = self.lock()?;
        let entries = self.list()?;
        let index = self
            .retry_index(&entries, id)?
            .ok_or_else(confirmation::changed)?;
        self.recording_locked(&entries[index])
    }

    pub fn preview_recognition(
        &self,
        id: &DictationId,
        text: &str,
        language: Option<String>,
    ) -> Result<DictationRetryPreview> {
        self.recording(id)?.proposal(self, text, language)
    }

    pub(super) fn check_recognition(
        &self,
        entry: &DictationEntry,
        preview: &DictationRetryPreview,
        recognition: &DictationRecognition,
    ) -> Result<()> {
        let recording = self.recording_locked(entry)?;
        if recording.proposal(self, &preview.after, recognition.source_language.clone())?
            != *preview
        {
            return Err(confirmation::changed());
        }
        Ok(())
    }
}

impl DictationRecording {
    pub fn proposal(
        &self,
        store: &DictationStore,
        text: &str,
        source_language: Option<String>,
    ) -> Result<DictationRetryPreview> {
        let mut preview = store.proposal(&self.entry, text)?;
        preview.confirmation = confirmation::digest(&(
            "dictation-replay-v1",
            &self.revision,
            &preview.confirmation,
            &source_language,
        ))?;
        preview.recognition = Some(DictationRecognition { source_language });
        Ok(preview)
    }
}
