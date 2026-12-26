//! One-shot transcription and private file transport for Save and Export.
//! Only Save proceeds to the ordinary library and import paths.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use broscribe_core::cleanup::CheckedExportDir;
use broscribe_core::config::Config;
use broscribe_core::export::{ExportFormat, ExportSection, render_export};
use broscribe_core::render::PeopleLookup;
use broscribe_core::schema::ImportKind;
use broscribe_core::{Error, Result};
use broscribe_pipeline::ImportOptions;
use broscribe_pipeline::import::{PreparedImport, transcribe_file_ephemeral};
use serde::Deserialize;
use serde_json::{Value, json};

use super::participants_from_args;
use crate::args::parse_start;
use crate::cli::ImportArgs;
use crate::cmd::export::export_path_text;
use crate::{Ctx, to_value};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveSpec {
    path: PathBuf,
    transcript: PathBuf,
    title: Option<String>,
    #[serde(default)]
    participants: Vec<String>,
}

pub(super) fn read_save_spec(ctx: &Ctx<'_>, a: &mut ImportArgs) -> Result<PreparedImport> {
    let spec: SaveSpec = ctx.input_json("import save-transcript")?;
    if !spec.path.is_file() {
        return Err(Error::InvalidInput(
            "Choose the original recording file.".into(),
        ));
    }
    a.path = Some(spec.path);
    a.title = spec.title;
    a.participants = spec.participants;
    read_prepared(&spec.transcript)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportSpec {
    transcript: PathBuf,
    out: PathBuf,
    format: String,
    timestamps: Option<bool>,
}

/// Read from the private file itself, never a library record or a symlink.
/// A decoder error may quote private text, so keep it out of the error envelope.
fn read_prepared(path: &Path) -> Result<PreparedImport> {
    let invalid = || {
        Error::InvalidInput("Choose a private transcript file created by --transcribe-only.".into())
    };
    let info = path.symlink_metadata().map_err(|e| Error::io_at(path, e))?;
    if !info.is_file() {
        return Err(invalid());
    }
    let file = std::fs::File::open(path).map_err(|e| Error::io_at(path, e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let opened = file.metadata().map_err(|e| Error::io_at(path, e))?;
        if opened.dev() != info.dev()
            || opened.ino() != info.ino()
            || opened.nlink() != 1
            || opened.mode() & 0o077 != 0
        {
            return Err(invalid());
        }
    }
    let prepared: PreparedImport =
        serde_json::from_reader(std::io::BufReader::new(file)).map_err(|_| invalid())?;
    prepared.validated()
}

/// Resolve and pin the existing parent even before the first library is created.
/// Publication re-verifies the pinned directory and checks no-clobber atomically.
fn destination(ctx: &Ctx<'_>, config: &Config, out: &Path) -> Result<(CheckedExportDir, OsString)> {
    let invalid = || {
        Error::InvalidInput(
            "Choose a new file in an existing folder outside the library and data folder.".into(),
        )
    };
    export_path_text(out)?;
    let name = out
        .file_name()
        .filter(|name| *name != "-" && !name.as_encoded_bytes().contains(&b':'))
        .ok_or_else(invalid)?;
    let parent = out.parent().ok_or_else(invalid)?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let parent = parent.canonicalize().map_err(|e| Error::io_at(parent, e))?;
    let path = parent.join(name);
    if !parent.is_dir()
        || broscribe_platform::paths_overlap(&path, &ctx.library_path(config).0)
        || broscribe_platform::paths_overlap(&path, ctx.data_dir())
    {
        return Err(invalid());
    }
    let checked = CheckedExportDir::open(parent)?;
    if checked.entry_exists(name)? {
        return Err(invalid());
    }
    Ok((checked, name.to_os_string()))
}

pub(super) fn export(ctx: &mut Ctx<'_>) -> Result<()> {
    let spec: ExportSpec = ctx.input_json("import export-transcript")?;
    let format = ExportFormat::parse(&spec.format)?;
    let (checked_dir, name) = destination(ctx, &ctx.raw_config()?, &spec.out)?;
    let prepared = read_prepared(&spec.transcript)?;
    let doc = render_export(
        &prepared.meeting,
        &PeopleLookup::default(),
        &[ExportSection::Transcript],
        format,
        spec.timestamps.unwrap_or(true),
    )?;
    checked_dir.write_new_private_file(&name, doc.content.as_bytes())?;
    ctx.emit(
        json!({"out": spec.out, "format": format.extension()}),
        |out| writeln!(out, "Exported transcript to {}", spec.out.display()),
    )
}

pub(super) fn transcribe(
    ctx: &mut Ctx<'_>,
    config: &Config,
    a: &ImportArgs,
    kind: ImportKind,
) -> Result<()> {
    let source = a
        .path
        .as_deref()
        .ok_or_else(|| Error::InvalidInput("Choose a recording.".into()))?;
    let destination = a
        .out
        .as_deref()
        .map(|out| destination(ctx, config, out))
        .transpose()?;
    let opts = ImportOptions {
        kind,
        language: a.lang.clone(),
        auto_language: a.auto_language,
        title: a.title.clone(),
        started_at: a.date.as_deref().map(parse_start).transpose()?,
        participants: participants_from_args(None, config, &a.participants, None)?,
        ..Default::default()
    };
    let prepared = transcribe_file_ephemeral(
        config,
        &ctx.deps.decoder,
        ctx.deps.models.as_ref(),
        source,
        &opts,
    )?;
    if let Some((checked_dir, name)) = destination {
        // The app owns this one file. Keep both stdin and stdout small even
        // for transcripts larger than the runner's output budget.
        let bytes = serde_json::to_vec(&prepared)
            .map_err(|_| Error::Internal("Could not encode the transcript.".into()))?;
        checked_dir.write_new_private_file(&name, &bytes)?;
        let path = checked_dir.path().join(&name);
        return ctx.emit(json!({
            "out": a.out, "import_kind": kind, "sha256": prepared.sha256, "bytes": prepared.bytes,
        }), |out| writeln!(out, "Transcribed to {}", path.display()));
    }
    if ctx.json {
        return ctx.emit_json(to_value(&prepared)?);
    }
    let doc = render_export(
        &prepared.meeting,
        &PeopleLookup::default(),
        &[ExportSection::Transcript],
        ExportFormat::Text,
        true,
    )?;
    ctx.emit(Value::Null, |out| write!(out, "{}", doc.content))
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    use broscribe_core::config::Config;
    use broscribe_core::schema::ImportKind;
    use broscribe_platform::media::{DecoderChain, MediaDecoder, MediaInfo, PcmSink, TrackInfo};

    use crate::cli::{Cli, Command};
    use crate::{Ctx, Deps};
    use clap::Parser as _;

    struct SwapParentDecoder {
        on_decode: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl MediaDecoder for SwapParentDecoder {
        fn name(&self) -> &str {
            "swap-parent-test"
        }

        fn probe(&self, _path: &Path) -> broscribe_platform::Result<MediaInfo> {
            Ok(MediaInfo {
                sample_rate: 16_000,
                channels: 1,
                duration_s: Some(1.0),
                created_at: None,
                audio_tracks: 1,
                tracks: vec![TrackInfo {
                    index: 0,
                    channels: 1,
                    sample_rate: 16_000,
                    language: None,
                    title: None,
                }],
                container: "wav".into(),
            })
        }

        fn decode(
            &self,
            path: &Path,
            sink: &mut dyn PcmSink,
        ) -> broscribe_platform::Result<MediaInfo> {
            if let Some(hook) = self.on_decode.lock().unwrap().take() {
                hook();
            }
            sink.format(16_000)?;
            sink.samples(&vec![0.05f32; 16_000])?;
            self.probe(path)
        }
    }

    #[test]
    fn transcribe_only_out_rejects_parent_swapped_into_protected_roots() {
        for target_root in ["library", "data"] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let data_dir = root.join("data");
            let lib_dir = root.join("library");
            let out_dir = root.join("exports");
            let moved_dir = root.join("exports-moved");
            let source = root.join("synthetic.wav");
            std::fs::create_dir_all(&data_dir).unwrap();
            std::fs::create_dir_all(&lib_dir).unwrap();
            std::fs::create_dir_all(&out_dir).unwrap();
            std::fs::write(&source, b"RIFF0000WAVE").unwrap();

            let protected = if target_root == "library" {
                lib_dir.clone()
            } else {
                data_dir.clone()
            };
            let swap_out = out_dir.clone();
            let swap_moved = moved_dir.clone();
            let swap_target = protected.clone();
            let decoder = SwapParentDecoder {
                on_decode: Mutex::new(Some(Box::new(move || {
                    std::fs::rename(&swap_out, &swap_moved).unwrap();
                    std::os::unix::fs::symlink(&swap_target, &swap_out).unwrap();
                }))),
            };
            let deps = Deps {
                decoder: DecoderChain::new(vec![Box::new(decoder)]),
                ..Deps::fake(root)
            };
            let mut paths =
                broscribe_platform::paths::resolve_paths_from(deps.paths.as_ref(), |_| None)
                    .unwrap();
            paths.data_dir = data_dir.clone();
            paths.cache_dir = root.join("cache");
            paths.default_library_dir = lib_dir.clone();

            let leaf = "private-transcript.json";
            let out_file: PathBuf = out_dir.join(leaf);
            let mut args = match Cli::try_parse_from([
                "broscribe",
                "import",
                "--transcribe-only",
                source.to_str().unwrap(),
            ])
            .unwrap()
            .command
            {
                Command::Import(a) => a,
                other => panic!("{other:?}"),
            };
            args.out = Some(out_file);
            let config = Config::default();
            let mut out = Vec::new();
            let mut err = Vec::new();
            let result = Ctx::scoped(&deps, true, None, paths, None, &mut out, &mut err, |ctx| {
                super::transcribe(ctx, &config, &args, ImportKind::Meeting)
            });
            let error = result.expect_err("parent swap during transcription must fail closed");
            assert_eq!(
                error.code(),
                "destination_changed",
                "{target_root}: {error}"
            );
            assert!(
                !lib_dir.join(leaf).exists(),
                "must not write transcript into library ({target_root})"
            );
            assert!(
                !data_dir.join(leaf).exists(),
                "must not write transcript into data_dir ({target_root})"
            );
            assert!(
                !moved_dir.join(leaf).exists(),
                "must not write transcript into moved directory ({target_root})"
            );
        }
    }
}
