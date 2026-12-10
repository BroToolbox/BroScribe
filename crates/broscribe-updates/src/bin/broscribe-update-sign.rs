//! Minimal update-envelope signing and verification tool for CI release and refresh jobs.
//!
//! Exposes the same `update sign-manifest --key-file <PATH> --manifest-stdin`
//! and `update verify-manifest --envelope-stdin [--allow-expired]` contract as
//! `broscribe`, using only `broscribe-updates` (no ML runtimes, CMake, GPUI,
//! Tokio, or MCP dependencies). Not shipped in desktop packages.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use broscribe_core::config::UpdateSettings;
use broscribe_core::{Error, Result};
use broscribe_updates::{
    Cancel, Limits, UpdateConfig, sign_manifest_file, verify_release_envelope,
};
use chrono::Utc;

fn main() -> ExitCode {
    match run(std::env::args_os().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn read_stdin(what: &str) -> Result<Vec<u8>> {
    let limit = Limits::default().max_envelope_bytes;
    let mut bytes = Vec::new();
    std::io::stdin()
        .lock()
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| Error::io(format!("reading the {what} from stdin"), e))?;
    if bytes.len() as u64 > limit {
        return Err(Error::InvalidInput(format!(
            "the {what} is larger than {limit} bytes"
        )));
    }
    Ok(bytes)
}

fn run(args: impl IntoIterator<Item = std::ffi::OsString>) -> Result<()> {
    let args: Vec<std::ffi::OsString> = args.into_iter().collect();
    let usage = "usage: broscribe-update-sign update <sign-manifest --key-file <PATH> --manifest-stdin | verify-manifest --envelope-stdin [--allow-expired]>";
    if args.first().and_then(|s| s.to_str()) != Some("update") {
        return Err(Error::InvalidInput(usage.into()));
    }
    match args.get(1).and_then(|s| s.to_str()) {
        Some("sign-manifest") => {
            let mut key_file: Option<PathBuf> = None;
            let mut manifest_stdin = false;
            let mut i = 2;
            while i < args.len() {
                match args[i].to_str() {
                    Some("--key-file") => {
                        let path = args
                            .get(i + 1)
                            .ok_or_else(|| Error::InvalidInput(usage.into()))?;
                        if path.to_str().is_some_and(|s| s.starts_with('-'))
                            || key_file.replace(PathBuf::from(path)).is_some()
                        {
                            return Err(Error::InvalidInput(usage.into()));
                        }
                        i += 2;
                    }
                    Some("--manifest-stdin") => {
                        manifest_stdin = true;
                        i += 1;
                    }
                    _ => return Err(Error::InvalidInput(usage.into())),
                }
            }
            let Some(key_file) = key_file.filter(|_| manifest_stdin) else {
                return Err(Error::InvalidInput(usage.into()));
            };
            let manifest = String::from_utf8(read_stdin("manifest")?)
                .map_err(|_| Error::InvalidInput("the manifest is not UTF-8 text".into()))?;
            let signed = sign_manifest_file(&key_file, &manifest, Utc::now(), &Cancel::new())?;
            for signer in &signed.signers {
                eprintln!(
                    "signed with {} (key ID {})",
                    signer.label.as_str(),
                    signer.key_id
                );
            }
            let mut stdout = std::io::stdout().lock();
            writeln!(stdout, "{}", signed.envelope).map_err(|e| Error::io("writing output", e))?;
            Ok(())
        }
        Some("verify-manifest") => {
            let mut envelope_stdin = false;
            let mut allow_expired = false;
            for arg in &args[2..] {
                match arg.to_str() {
                    Some("--envelope-stdin") => envelope_stdin = true,
                    Some("--allow-expired") => allow_expired = true,
                    _ => return Err(Error::InvalidInput(usage.into())),
                }
            }
            if !envelope_stdin {
                return Err(Error::InvalidInput(usage.into()));
            }
            let config = UpdateConfig::from_settings(&UpdateSettings::default())?;
            let manifest = verify_release_envelope(
                &read_stdin("envelope")?,
                &config.anchors,
                &config.limits,
                Utc::now(),
                allow_expired,
            )?;
            let mut stdout = std::io::stdout().lock();
            writeln!(
                stdout,
                "{}",
                serde_json::json!({ "version": manifest.version, "build": manifest.build })
            )
            .map_err(|e| Error::io("writing output", e))?;
            Ok(())
        }
        _ => Err(Error::InvalidInput(usage.into())),
    }
}
