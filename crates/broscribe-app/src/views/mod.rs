//! The views behind each [`crate::state::Route`]; the shell (`ui.rs`) mounts
//! them.

pub mod about;
pub mod actions;
pub mod activity;
mod activity_evidence;
pub mod delete_meeting;
pub mod dictation;
pub mod export;
pub mod generate;
pub mod import_sheet;
pub mod library;
pub mod live;
pub mod meeting;
pub mod panel;
pub mod people;
pub mod person_picker;
pub(crate) mod removal_result;
pub mod review;
pub mod search;
pub mod settings;
pub mod setup;
pub mod speaker_review;
mod template_catalog;
pub mod today;
pub use settings::{agents, integrations, providers, templates, update};

use broscribe_core::publication::TranscriptRevision;

/// Run retention after the edit has committed. Failures are best effort
/// and the recording agent will retry on its normal maintenance schedule.
fn apply_retention_after_edit<'a>(
    cli: &crate::jobs::CliRunner,
    publications: impl IntoIterator<Item = &'a TranscriptRevision>,
) {
    let publications: Vec<_> = publications
        .into_iter()
        .filter_map(TranscriptRevision::retention_target)
        .collect();
    if publications.is_empty() {
        return;
    }
    let revisions = match serde_json::to_vec(&publications) {
        Ok(revisions) => revisions,
        Err(error) => {
            tracing::warn!(%error, "could not encode the transcript revisions for retention");
            return;
        }
    };
    let args = settings::args(["retention", "apply-publications"]);
    if let Err(error) = cli.run_blocking_stdin(&args, crate::jobs::ChildKind::Command, revisions) {
        tracing::warn!(code = %error.code, "retention after a meeting edit failed");
    }
}

#[cfg(test)]
mod retention_fixtures {
    use std::path::{Path, PathBuf};

    use broscribe_core::publication::TranscriptRevision;
    use broscribe_core::schema::{
        self, Handling, Meeting, ProcessingStatus, Recording, RecordingState, RetentionOverride,
        Source,
    };
    use broscribe_core::{Library, MeetingId, ops};

    pub(super) fn due_recording(lib: &Library, id: &MeetingId) -> PathBuf {
        ops::with_index(lib, |tx, index| {
            let mut meeting = match tx.load_meeting(id) {
                Ok(meeting) => meeting,
                Err(broscribe_core::Error::NotFound(_)) => {
                    let meeting = Meeting::new(id.clone(), Source::Import, schema::now());
                    tx.create_meeting_dir(&meeting)?;
                    meeting
                }
                Err(error) => return Err(error),
            };
            meeting.processing.status = ProcessingStatus::Done;
            meeting.recording = Some(Recording {
                state: RecordingState::Available,
                handling: Handling::Copy,
                path: "audio.m4a".into(),
                original_path: None,
                sha256: schema::sha256_hex(id.as_str().as_bytes()),
                source_sha256: None,
                sources: Vec::new(),
                bytes: id.as_str().len() as u64,
                retention_override: Some(RetentionOverride::DeleteNow),
                delete_after: None,
            });
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        let audio = lib.meeting_dir(id).unwrap().join("audio.m4a");
        std::fs::write(&audio, id.as_str()).unwrap();
        audio
    }

    /// Capture the desktop's actual child argv and stdin.
    pub(super) fn retention_cli(dir: &Path) -> impl crate::test_support::FakeCliFn {
        let log = dir.join("retention-args");
        let input = dir.join("retention-input");
        move |req, _| {
            if req.words().first().is_none_or(|w| w != "retention") {
                return crate::test_support::cli_result_raw(9, b"");
            }
            crate::test_support::append_log_line(&log, &req.joined());
            std::fs::write(&input, req.stdin.unwrap_or_default())
                .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
            Ok(serde_json::json!({}))
        }
    }

    pub(super) fn retention_args(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("retention-args"))
            .unwrap_or_default()
            .replace("\r\n", "\n")
    }

    /// Replay the captured child request after a second writer changes the
    /// transcript. Both forms use the same retention engine as the real CLI.
    pub(super) fn assert_retention_skips_newer_transcript(
        dir: &Path,
        lib: &Library,
        meeting: &MeetingId,
        audio: &Path,
    ) {
        use broscribe_pipeline::retention::{self, RetentionOptions};

        assert!(audio.is_file());
        let published = TranscriptRevision::capture(&lib.load_meeting(meeting).unwrap()).unwrap();
        ops::with_index(lib, |tx, index| {
            let mut newer = tx.load_meeting(meeting)?;
            newer.segments[0].text.push_str(" A later transcript edit.");
            tx.save_meeting(&newer)?;
            index.upsert_meeting(tx, &newer)
        })
        .unwrap();

        let probe = broscribe_platform::fakes::FakeProcessProbe::new(std::process::id());
        let args = retention_args(dir);
        if args == format!("retention apply --meeting {meeting}\n") {
            retention::apply_current(
                lib,
                dir,
                &probe,
                &RetentionOptions {
                    meetings: Some(vec![meeting.clone()]),
                    ..Default::default()
                },
            )
            .unwrap();
        } else {
            assert_eq!(args, "retention apply-publications\n");
            let input = std::fs::read(dir.join("retention-input")).unwrap();
            let revisions: Vec<TranscriptRevision> = serde_json::from_slice(&input).unwrap();
            assert_eq!(revisions, [published]);
            retention::apply_publications(lib, dir, &probe, &revisions, &dir.join("cache"))
                .unwrap();
        }
        assert!(audio.is_file(), "the superseded edit deleted the recording");
    }
}

/// WRT-08: one pattern for failures, "Couldn't <do X>. <Cause>. <Fix>.",
/// with contractions, the cause from `CliError::user_text` (WRT-04) and no
/// code. One case per before → after pair of the item (and 3.4, which wins
/// where both changed a sentence).
#[cfg(test)]
mod error_copy_tests {
    use crate::generation::GenerationTarget;
    use crate::jobs::CliError;

    fn stopped() -> CliError {
        CliError::new("exit", "the CLI exited with exit status: 1")
    }

    const STOPPED: &str = "BroScribe's command-line tool stopped unexpectedly.";

    /// Every rewritten line starts with "Couldn't", carries no code and no
    /// colon before its cause.
    fn plain(line: &str) {
        assert!(line.starts_with("Couldn't "), "{line}");
        for leftover in [
            "(exit)",
            "(not_found)",
            "invalid input",
            "failed:",
            "Cannot",
            ": BroScribe",
        ] {
            assert!(!line.contains(leftover), "{line} contains {leftover}");
        }
    }

    #[test]
    fn people_download_rename_and_generation() {
        // "Cannot read people: {e}"
        let people =
            super::people::load_failure_in(&stopped().user_text(), crate::i18n::Locale::EnUs);
        assert_eq!(
            people,
            format!("Couldn't load people. {STOPPED} Try again.")
        );
        // "Download failed: {e}": the model by its registry name, the id
        // falls back to plain wording.
        let list = super::settings::parse_models_list(&serde_json::json!({
            "models": [{"id": "silero-vad", "display_name": "Silero VAD"}],
            "profiles": [{"id": "default", "description": "Parakeet TDT 0.6B v3",
                          "asr": "parakeet-tdt-0.6b-v3"}],
        }));
        assert_eq!(
            list.model_name_in(crate::i18n::Locale::EnUs, "parakeet-tdt-0.6b-v3"),
            "Parakeet TDT 0.6B v3"
        );
        assert_eq!(
            list.model_name_in(crate::i18n::Locale::EnUs, "silero-vad"),
            "Silero VAD"
        );
        let download = super::settings::download_failure(
            &list.model_name_in(crate::i18n::Locale::EnUs, "parakeet-tdt-0.6b-v3"),
            &CliError::answered("io", "checksum mismatch for /synthetic/models/x.onnx"),
        );
        assert_eq!(
            download,
            "Couldn't download Parakeet TDT 0.6B v3. The download didn't finish. Check your \
             connection, then try again."
        );
        let crashed = super::settings::download_failure(
            "silero-vad",
            &CliError::new("io", "the CLI timed out"),
        );
        assert_eq!(
            crashed,
            format!(
                "Couldn't download silero-vad. {STOPPED} Check your connection, then try again."
            )
        );
        let crowded = super::settings::download_failure(
            "Silero VAD",
            &CliError::answered(
                "model_cache_has_other_files",
                "BroScribe found an unrecognised entry in the model folder (notes.txt). Move it \
                 out before downloading again.",
            ),
        );
        assert!(
            crowded.starts_with("Couldn't download Silero VAD."),
            "{crowded}"
        );
        assert!(!crowded.contains("Check your connection"), "{crowded}");
        // "Renaming failed: {e}"
        let rename = super::meeting::rename_failure(
            &CliError::new("invalid_input", "invalid input: the title is empty").user_text(),
        );
        assert_eq!(
            rename,
            "Couldn't rename the meeting. The title is empty. Your title is still in the field."
        );
        // "Generation failed: {e}" (3.4: "generate", not "write")
        let summary = super::generate::generation_failure_in(
            crate::i18n::Locale::EnUs,
            &GenerationTarget::Summary,
            "synthetic provider refused the request",
        );
        assert_eq!(
            summary,
            "Couldn't generate the summary. Synthetic provider refused the request."
        );
        let template = super::generate::generation_failure_in(
            crate::i18n::Locale::EnUs,
            &GenerationTarget::Template {
                id: "notes".into(),
                name: "Meeting notes".into(),
            },
            "",
        );
        assert_eq!(template, "Couldn't run Meeting notes.");
        for line in [&people, &download, &crashed, &rename, &summary, &template] {
            plain(line);
        }
    }

    #[test]
    fn export_template_test_and_playback() {
        // "Export failed: {e}"
        let export = super::export::export_failure(&stopped());
        assert_eq!(
            export,
            format!("Couldn't export. {STOPPED} Choose another folder and try again.")
        );
        // "Failed: {e}" (template save; SET-64 adds "Your text is kept.")
        let template = super::templates::save_failure_in(
            crate::i18n::Locale::EnUs,
            "Meeting notes",
            &CliError::new("spawn", "/synthetic/broscribe: not found").user_text(),
            true,
        );
        assert_eq!(
            template,
            "Couldn't save Meeting notes. BroScribe's command-line tool couldn't start. Your \
             text is kept."
        );
        // "It did not work: {e}"
        let test = super::setup::try_failure(&stopped().user_text());
        assert_eq!(test, format!("Couldn't transcribe the test. {STOPPED}"));
        // "Playback failed: {error}" (3.4: "the recording")
        let playback = super::meeting::playback_failure("Audio playback isn't available.");
        assert_eq!(
            playback,
            "Couldn't play the recording. Audio playback isn't available."
        );
        for line in [&export, &template, &test, &playback] {
            plain(line);
        }
    }

    #[test]
    fn verification_search_and_settings() {
        // "Verification failed: {e}"
        let verify = super::settings::verify_failure(&stopped().user_text());
        assert_eq!(verify, format!("Couldn't check the models. {STOPPED}"));
        // "Search failed: {error}"
        let search = super::library::search_failure(
            &CliError::new("cancelled", "the command was cancelled").user_text(),
        );
        assert_eq!(search, "Couldn't search the library. It was canceled.");
        // SET-64: "Couldn't open that folder as a library: <reason>."
        let library = super::settings::library_open_failure(broscribe_core::Error::io(
            "/synthetic/private-folder",
            std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        ));
        assert_eq!(
            library,
            "Couldn't open that folder as a library. BroScribe isn't allowed to open it."
        );
        plain(&library);
        // SET-64: "The update could not continue: …"
        let update =
            super::update::refusal_text(&CliError::new("update_hash_mismatch", "bad hash"));
        assert_eq!(update, "Couldn't continue the update. Bad hash.");
        for line in [&verify, &search, &update] {
            plain(line);
        }
        // An unknown cause is left out, never "Unknown error".
        assert_eq!(
            super::library::search_failure(""),
            "Couldn't search the library."
        );
    }

    /// §4.2 Irreversible actions: refusals keep saying what did not change.
    #[test]
    fn refusals_keep_nothing_was_changed() {
        let delete = super::delete_meeting::delete_refusal(
            super::delete_meeting::DeleteStep::Delete,
            &CliError::new("library_busy", "another process is writing"),
        );
        assert!(delete.contains("Nothing was deleted"), "{delete}");
        let update = super::update::refusal_text(&CliError::new("update_changed", ""));
        assert!(update.contains("nothing was"), "{update}");
        let line = super::panel::control_error(&broscribe_ipc::IpcError::new(
            "stale_session",
            "session s1 is not active",
        ));
        assert!(line.contains("nothing was changed"), "{line}");
    }
}
