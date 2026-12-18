//! Transport for the Transcribe file page. Run child operations on the
//! background executor. Only the small receipt crosses the stdout budget.

use super::{Handling, ImportKind, ImportOutcome, ImportRequest, handling_arg};
use crate::i18n::{self, Key, Locale};
use crate::jobs::{ChildKind, CliError, CliRunner};
use crate::ui::format::voice_label_in;
use broscribe_core::export::{ExportFormat, transcript_lines};
use broscribe_core::render::{self, NameStyle, PeopleLookup, Turn};
use broscribe_core::schema::Meeting;
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::BufReader;
use std::path::{Path, PathBuf};

/// A single owned temporary directory lives exactly as long as the result,
/// including any save/export in flight. Never add it to Activity or history.
pub struct TemporaryTranscript {
    directory: tempfile::TempDir,
    source: PathBuf,
    meeting: Meeting,
}

/// Keep the words separate from generated labels. Only the visible page
/// needs translating, and Copy always uses the original plain-text format.
pub(super) struct ResultLine {
    turn: Turn,
    meeting: bool,
    microphone: bool,
}

impl ResultLine {
    pub(super) fn timestamp(&self) -> String {
        render::format_hms(self.turn.start)
    }

    pub(super) fn words_in(&self, locale: Locale) -> String {
        let turn = &self.turn;
        if !self.meeting {
            return turn.text.clone();
        }
        let name = if turn.person_id.is_some() {
            NameStyle::Plain.apply(&turn.name)
        } else if turn.overlapping_speech {
            i18n::t_in(locale, Key::MeetingVoiceOverlap).to_owned()
        } else if let Some(id) = turn.speaker {
            let voice = voice_label_in(locale, id);
            if self.microphone {
                i18n::fmt_in(locale, Key::MeetingVoiceMic, &[("voice", &voice)])
            } else {
                voice
            }
        } else {
            i18n::t_in(locale, Key::MeetingVoiceUnknown).to_owned()
        };
        i18n::fmt_in(
            locale,
            Key::RetentionItem,
            &[("name", &name), ("words", &turn.text)],
        )
    }
}

fn io_error(_: std::io::Error) -> CliError {
    CliError::new("io", "Could not open the temporary transcript.")
}

fn invalid_result() -> CliError {
    CliError::new("invalid_output", "Could not read the temporary transcript.")
}

fn json_path(path: &Path) -> Result<&str, CliError> {
    path.to_str().ok_or_else(|| {
        CliError::new(
            "invalid_input",
            "Choose a path that can be used for a transcript.",
        )
    })
}

impl TemporaryTranscript {
    pub fn transcribe(
        cli: &CliRunner,
        request: &ImportRequest,
        kind: ImportKind,
    ) -> Result<Self, CliError> {
        Self::transcribe_cancellable(cli, request, kind, Default::default())
    }

    pub(super) fn transcribe_cancellable(
        cli: &CliRunner,
        request: &ImportRequest,
        kind: ImportKind,
        cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<Self, CliError> {
        if request.manifest || !request.path.is_file() {
            return Err(CliError::new(
                "invalid_input",
                "Choose one recording to transcribe.",
            ));
        }
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let directory = builder.prefix("broscribe-").tempdir().map_err(io_error)?;
        let out = directory.path().join("transcript.json");
        let mut spec: Value = serde_json::from_slice(
            &request
                .spec()
                .map_err(|why| CliError::new("invalid_input", why))?,
        )
        .map_err(|_| invalid_result())?;
        spec["out"] = json!(json_path(&out)?);
        let receipt = cli.run_blocking_cancellable_stdin(
            &request.media_args(kind, true),
            ChildKind::Command,
            spec.to_string().into_bytes(),
            cancelled,
        )?;
        #[derive(Deserialize)]
        struct ResultFile {
            meeting: Meeting,
            sha256: String,
            bytes: u64,
        }
        let file = std::fs::File::open(&out).map_err(io_error)?;
        let result: ResultFile =
            serde_json::from_reader(BufReader::new(file)).map_err(|_| invalid_result())?;
        if receipt["out"] != spec["out"]
            || receipt["bytes"] != result.bytes
            || receipt["sha256"] != result.sha256
            || result.meeting.import_kind != kind
            || result.meeting.recording.is_some()
            || result
                .meeting
                .speakers
                .iter()
                .any(|s| s.centroid.is_some() || s.person_id.is_some())
        {
            return Err(invalid_result());
        }
        Ok(Self {
            directory,
            source: request.path.clone(),
            meeting: result.meeting,
        })
    }

    pub fn meeting(&self) -> &Meeting {
        &self.meeting
    }

    pub fn copy_text(&self, timestamps: bool) -> String {
        transcript_lines(
            &self.meeting,
            &PeopleLookup::default(),
            timestamps,
            NameStyle::Plain,
        )
        .join("\n")
    }

    pub(super) fn lines(&self) -> Vec<ResultLine> {
        let attribution = broscribe_core::ops::effective_attribution(&self.meeting);
        render::transcript_turns(&self.meeting, &attribution, &PeopleLookup::default())
            .into_iter()
            .map(|turn| ResultLine {
                meeting: self.meeting.import_kind.is_meeting(),
                microphone: turn
                    .speaker
                    .is_some_and(|id| render::is_unnamed_microphone(&self.meeting, id)),
                turn,
            })
            .collect()
    }

    pub fn export(
        &self,
        cli: &CliRunner,
        path: &Path,
        format: ExportFormat,
        timestamps: bool,
    ) -> Result<(), CliError> {
        let spec = json!({
            "transcript": self.directory.path().join("transcript.json"),
            "out": json_path(path)?, "format": format.extension(), "timestamps": timestamps,
        });
        cli.run_blocking_stdin(
            &[
                "import".into(),
                "export-transcript".into(),
                "--spec-stdin".into(),
            ],
            ChildKind::Command,
            spec.to_string().into_bytes(),
        )?;
        Ok(())
    }

    pub fn save(&self, cli: &CliRunner, handling: Handling) -> Result<ImportOutcome, CliError> {
        let spec = json!({
            "transcript": self.directory.path().join("transcript.json"),
            "path": json_path(&self.source)?,
        });
        cli.run_blocking_cooperative_spec(
            &[
                "import".into(),
                "save-transcript".into(),
                "--spec-stdin".into(),
                "--handling".into(),
                handling_arg(handling).into(),
            ],
            spec.to_string().as_bytes(),
        )
        .map(ImportOutcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_core::{
        MeetingId,
        schema::{Segment, Source, now},
    };

    #[test]
    fn temporary_result_reuses_one_file_for_copy_export_and_cooperative_save() {
        let home = tempfile::tempdir().unwrap();
        let recording = home.path().join("private-recording.wav");
        std::fs::write(&recording, []).unwrap();
        let cli = crate::test_support::fake_runner(home.path().join("library"), |req, _| {
            assert!(!req.joined().contains("private-"));
            let spec: Value = serde_json::from_slice(req.stdin.unwrap()).unwrap();
            let args = req.joined();
            if args.contains("--transcribe-only") {
                assert!(args.contains("--kind other-audio"));
                assert!(!args.contains("--handling"));
                assert_eq!(spec["title"], "private-title");
                let mut m = Meeting::new(MeetingId::random(), Source::Import, now());
                m.import_kind = ImportKind::OtherAudio;
                m.segments.push(Segment {
                    id: 0,
                    track: "t0".into(),
                    speaker: None,
                    start: 0.0,
                    end: 1.0,
                    text: "private-words".into(),
                    original_text: None,
                    words: vec![],
                    speech_overlap: vec![],
                });
                let result = json!({"meeting":m, "sha256":"abc", "bytes":42});
                std::fs::write(spec["out"].as_str().unwrap(), result.to_string()).unwrap();
                Ok(json!({"out":spec["out"], "sha256":"abc", "bytes":42}))
            } else {
                assert!(Path::new(spec["transcript"].as_str().unwrap()).is_file());
                if args.contains("save-transcript") {
                    assert!(args.contains("--handling move"));
                    assert!(
                        spec["path"]
                            .as_str()
                            .unwrap()
                            .ends_with("private-recording.wav")
                    );
                } else {
                    assert!(args.contains("export-transcript"));
                    assert_eq!(spec["format"], "srt");
                }
                Ok(json!({}))
            }
        });
        let request = ImportRequest {
            kind: broscribe_core::schema::ImportKind::Meeting,
            path: recording,
            handling: Handling::Move,
            language: None,
            title: Some("private-title".into()),
            date: None,
            participants: vec![],
            manifest: false,
        };
        let result =
            TemporaryTranscript::transcribe(&cli, &request, ImportKind::OtherAudio).unwrap();
        let dir = result.directory.path().to_owned();
        assert_eq!(result.copy_text(false), "private-words");
        result
            .export(
                &cli,
                &home.path().join("private-export.srt"),
                ExportFormat::Srt,
                true,
            )
            .unwrap();
        result.save(&cli, Handling::Move).unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        drop(result);
        assert!(!dir.exists());
    }
}
