//! Recording causes shared by the daemon's notifications and its clients.
use crate::IpcError;

/// Older agents only send the full English sentence for a detection ask.
pub const DETECTION_SUFFIX: &str = " is using the microphone.";
pub const UNTITLED_MEETING: &str = "Untitled meeting";
pub const MIN_FREE_BYTES: u64 = 500 * 1024 * 1024;
pub const MIN_HEADROOM_SECONDS: u64 = 15 * 60;

pub const JOURNAL_LIBRARY_UNKNOWN: &str = "journal_library_unknown";
pub const JOURNAL_LIBRARY_MISMATCH: &str = "journal_library_mismatch";
pub const JOURNAL_OPEN_CHUNK_MISSING: &str = "journal_open_chunk_missing";
pub const RECORDING_UPGRADE_EDITS_AMBIGUOUS: &str = "recording_upgrade_edits_ambiguous";
pub const PARTIAL_RESCUE_REGRESSION: &str = "partial_rescue_regression";
pub const SAVED_AUDIO_UNVERIFIED: &str = "saved_audio_unverified";

pub const RECORDING_FOLDER_CONFLICT: &str = "A meeting folder already uses this recording's ID. Move the conflicting folder out of the library, then try saving again.";
pub const RECORDING_REFERENCE_UNMATCHED: &str =
    "Restore the older recording job's original meeting reference, then try saving again.";
pub const RECORDING_SAVE_FAILED: &str = "Couldn't save recording";

/// A save conflict's public guidance, without any appended paths.
pub fn recording_save_conflict(error: Option<&str>) -> Option<&'static str> {
    let error = error?.trim();
    [RECORDING_FOLDER_CONFLICT, RECORDING_REFERENCE_UNMATCHED]
        .into_iter()
        .find(|cause| error.starts_with(cause))
}

/// Extracts newline-separated conflicting folder paths appended after
/// [`RECORDING_FOLDER_CONFLICT`], when present and non-empty.
pub fn conflicting_folders(error: Option<&str>) -> Option<&str> {
    let (_, paths) = error?
        .strip_prefix(RECORDING_FOLDER_CONFLICT)?
        .split_once('\n')?;
    (!paths.trim().is_empty()).then_some(paths)
}

/// Guidance for recording journals kept outside the open library's queue.
pub fn journal_library_issue(code: &str) -> Option<&'static str> {
    match code {
        JOURNAL_LIBRARY_UNKNOWN => Some(
            "This recording was made before BroScribe tracked its library, so BroScribe can't save it. You can discard the recording.",
        ),
        JOURNAL_LIBRARY_MISMATCH => {
            Some("This recording belongs to another library. Open that library to recover it.")
        }
        _ => None,
    }
}

/// Guidance when a created open recording chunk is missing on disk.
pub fn journal_open_chunk_missing_guidance() -> &'static str {
    "Part of this recording is missing on disk. Try again after restoring it, save the remaining audio (keeping the originals), or discard the recording."
}

pub fn meeting_title(title: Option<&str>) -> &str {
    visible_meeting_title(title, true).unwrap_or(UNTITLED_MEETING)
}

/// Redact before constructing either form of a notification. A saved title
/// literally equal to the English placeholder is still a user-supplied title.
pub fn visible_meeting_title(title: Option<&str>, show_title: bool) -> Option<&str> {
    title
        .map(str::trim)
        .filter(|title| show_title && !title.is_empty())
}

pub fn interrupted_stop(reason: Option<&str>) -> Option<&str> {
    let code = reason?.split(':').next()?;
    (!matches!(code, "" | "user" | "auto_stop")).then_some(code)
}

/// The public stop code and its fallback wording. Drop diagnostic suffixes
/// and use an empty code for an unrecognized reason.
pub fn stop_notice(reason: &str) -> (&str, &'static str) {
    let code = interrupted_stop(Some(reason)).unwrap_or_default();
    let text = match code {
        "disk_low" => {
            "The disk is almost full, so recording stopped to protect what was already recorded. Free some space to record again."
        }
        "disk_check_failed" => {
            "BroScribe couldn't check free disk space, so recording stopped to protect what was already recorded."
        }
        "capture_device_unavailable" => {
            "The microphone or audio output was disconnected. What was recorded until then is kept."
        }
        "capture_incomplete" => {
            "Some audio may be missing at the end of the recording. The audio received was saved."
        }
        "journal_error" => {
            "BroScribe couldn't write the recording to disk. What was written until then is kept. Check that the library folder is still available."
        }
        "start_failed" => {
            "The audio devices didn't start, so nothing was recorded. Try again, or choose another microphone in Settings."
        }
        _ => {
            return (
                "",
                "Recording stopped unexpectedly. What was recorded until then is kept.",
            );
        }
    };
    (code, text)
}

/// Known final-job causes, with any filenames or pipeline messages removed.
pub fn transcription_cause(error: Option<&str>) -> Option<&'static str> {
    let error = error?.trim();
    broscribe_core::activity::failed_job_cause(
        broscribe_core::queue::RECORD_FINAL_KIND,
        Some(error),
    )
    .or_else(|| recording_save_conflict(Some(error)))
    .or_else(|| broscribe_core::activity::final_save_recovery(Some(error)).map(|(_, cause)| cause))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartRecovery {
    Storage,
    Setup,
    Updates,
    Recording,
    MicrophonePrivacy,
    CopyDetails,
}

/// A notification has no setup window context, so its caller passes false.
pub fn start_refusal(
    error: &IpcError,
    setup_capturing: bool,
) -> Option<(String, Option<StartRecovery>)> {
    use StartRecovery::*;
    let (reason, recovery) = match error.code.as_str() {
        IpcError::DISK_LOW => {
            return Some((
                format!(
                    "The disk is almost full: recording needs {} MB free and room for {} minutes. Free some space, then try again.",
                    MIN_FREE_BYTES / (1024 * 1024),
                    MIN_HEADROOM_SECONDS / 60
                ),
                Some(Storage),
            ));
        }
        IpcError::BUSY if setup_capturing => (
            "The setup assistant is using the microphone for a test. Finish or cancel the test, then try again.",
            Some(Setup),
        ),
        IpcError::BUSY => (
            "BroScribe Agent is still getting ready. Try again in a moment.",
            None,
        ),
        IpcError::INSTALLING => (
            "Recording is off until you keep or roll back the BroScribe update.",
            Some(Updates),
        ),
        IpcError::ADMISSION_DAMAGED => (
            "BroScribe can't read its update record, so recording stays off until it's repaired.",
            Some(CopyDetails),
        ),
        IpcError::SHUTTING_DOWN => (
            "BroScribe Agent is restarting. Try again in a moment.",
            None,
        ),
        IpcError::MICROPHONE_PRIVACY => (
            "Allow microphone access in Settings › Privacy & security › Microphone, then try again.",
            Some(MicrophonePrivacy),
        ),
        "not_found"
        | "unsupported"
        | "platform"
        | "capture_failed"
        | "capture_device_unavailable" => (
            "The microphone or audio output didn't start. Check the devices in Recording settings, then try again.",
            Some(Recording),
        ),
        _ => return None,
    };
    Some((reason.into(), recovery))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_refusal_codes_explain_the_cause_and_offer_the_matching_recovery() {
        use StartRecovery::*;
        for (code, setup, snippet, recovery) in [
            (
                IpcError::DISK_LOW,
                false,
                "500 MB free and room for 15 minutes",
                Some(Storage),
            ),
            (
                IpcError::BUSY,
                true,
                "using the microphone for a test",
                Some(Setup),
            ),
            (IpcError::BUSY, false, "is still getting ready", None),
            (
                IpcError::INSTALLING,
                false,
                "keep or roll back",
                Some(Updates),
            ),
            (
                IpcError::ADMISSION_DAMAGED,
                false,
                "can't read its update record",
                Some(CopyDetails),
            ),
            (IpcError::SHUTTING_DOWN, false, "is restarting", None),
            (
                IpcError::MICROPHONE_PRIVACY,
                false,
                "Privacy & security › Microphone",
                Some(MicrophonePrivacy),
            ),
            (
                "not_found",
                false,
                "microphone or audio output didn't start",
                Some(Recording),
            ),
            (
                "unsupported",
                false,
                "microphone or audio output didn't start",
                Some(Recording),
            ),
            (
                "platform",
                false,
                "microphone or audio output didn't start",
                Some(Recording),
            ),
            (
                "capture_failed",
                false,
                "microphone or audio output didn't start",
                Some(Recording),
            ),
        ] {
            let (cause, action) =
                start_refusal(&IpcError::new(code, "synthetic raw message"), setup).unwrap();
            assert!(
                cause.contains(snippet) && !cause.contains("synthetic"),
                "{cause}"
            );
            assert_eq!(action, recovery);
        }
        assert!(start_refusal(&IpcError::new("unknown", "synthetic refusal"), false).is_none());
    }

    #[test]
    fn r75_final_save_provides_safe_recovery_words() {
        let cause = broscribe_core::activity::FINAL_SAVE_AUDIO_MISSING;
        let message = format!(
            "{} {cause}",
            broscribe_core::activity::FINAL_SAVE_KEPT_CAPTURE
        );
        assert_eq!(transcription_cause(Some(&message)), Some(cause));
        assert!(
            transcription_cause(Some(&format!("{message} /synthetic/private")))
                .is_none_or(|words| !words.contains("/synthetic/private"))
        );
    }

    #[test]
    fn r75_final_save_without_capture_provides_safe_recovery_words() {
        let cause = broscribe_core::activity::FINAL_SAVE_AUDIO_MISSING;
        assert!(
            cause.contains(
                "after the final save finishes or BroScribe stops retrying, choose Delete recording"
            ),
            "{cause}"
        );
        let old = "The original capture is not present. The published audio is missing or could not be verified. Move any replacement file aside first. Restore the saved audio and try again, or choose Delete recording in the meeting while the recording is still missing to keep only the transcript.";
        assert_eq!(transcription_cause(Some(old)), Some(cause));
        let message = format!(
            "{} {cause}",
            broscribe_core::activity::FINAL_SAVE_MISSING_CAPTURE
        );
        assert_eq!(transcription_cause(Some(&message)), Some(cause));
        assert_eq!(
            transcription_cause(Some(&format!("{message} /synthetic/private"))),
            Some(
                "The saved recording could not be verified. Check the meeting folder and try again."
            )
        );
    }

    #[test]
    fn one_display_title_and_no_raw_transcription_cause() {
        assert_eq!(meeting_title(None), "Untitled meeting");
        assert_eq!(meeting_title(Some("   ")), "Untitled meeting");
        assert_eq!(meeting_title(Some(" Synthetic sync ")), "Synthetic sync");
        assert_eq!(
            transcription_cause(Some("decode error: /synthetic/private")),
            Some("Its saved data couldn't be read.")
        );
        assert!(transcription_cause(Some("/synthetic/private")).is_none());
        for guidance in [RECORDING_FOLDER_CONFLICT, RECORDING_REFERENCE_UNMATCHED] {
            let stored = format!("{guidance} The recording audio was kept.\n/synthetic/private");
            assert_eq!(transcription_cause(Some(&stored)), Some(guidance));
        }
        assert_eq!(
            transcription_cause(Some(
                "loading the models failed: model missing: parakeet-tdt"
            )),
            Some("A speech model it needs isn't installed.")
        );
        assert_eq!(
            transcription_cause(Some("inference error: runtime failed")),
            Some("A speech model on this computer couldn't finish.")
        );
        let conflict =
            format!("{RECORDING_FOLDER_CONFLICT}\n2026/01/conflict-a\n2026/01/conflict-b");
        assert_eq!(
            conflicting_folders(Some(&conflict)),
            Some("2026/01/conflict-a\n2026/01/conflict-b")
        );
        assert_eq!(conflicting_folders(Some(RECORDING_FOLDER_CONFLICT)), None);
    }
}
