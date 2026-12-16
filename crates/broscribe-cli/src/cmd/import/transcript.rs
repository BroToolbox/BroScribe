//! One-shot transcription and private file transport for Save and Export.
//! Only Save proceeds to the ordinary library and import paths.

use std::path::{Path, PathBuf};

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
use crate::cmd::{export::export_path_text, write_new_private_file};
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

/// Resolve the existing parent even before the first library is created.
/// Publication also checks for an existing file atomically.
fn destination(ctx: &Ctx<'_>, config: &Config, out: &Path) -> Result<(PathBuf, PathBuf)> {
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
        || path.symlink_metadata().is_ok()
    {
        return Err(invalid());
    }
    Ok((parent, path))
}

pub(super) fn export(ctx: &mut Ctx<'_>) -> Result<()> {
    let spec: ExportSpec = ctx.input_json("import export-transcript")?;
    let format = ExportFormat::parse(&spec.format)?;
    let (parent, path) = destination(ctx, &ctx.raw_config()?, &spec.out)?;
    let prepared = read_prepared(&spec.transcript)?;
    let doc = render_export(
        &prepared.meeting,
        &PeopleLookup::default(),
        &[ExportSection::Transcript],
        format,
        spec.timestamps.unwrap_or(true),
    )?;
    write_new_private_file(&parent, &path, doc.content.as_bytes())?;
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
    if let Some((parent, path)) = destination {
        // The app owns this one file. Keep both stdin and stdout small even
        // for transcripts larger than the runner's output budget.
        let bytes = serde_json::to_vec(&prepared)
            .map_err(|_| Error::Internal("Could not encode the transcript.".into()))?;
        write_new_private_file(&parent, &path, &bytes)?;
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
