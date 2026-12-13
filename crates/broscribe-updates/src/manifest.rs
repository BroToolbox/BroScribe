//! The signed release envelope and its manifest.
//!
//! Envelope (`application/json`, at most [`Limits::max_envelope_bytes`]):
//!
//! ```json
//! {
//!   "format": "broscribe-update-envelope",
//!   "schema": 1,
//!   "manifest": "<the manifest JSON text, as one JSON string>",
//!   "signatures": [{ "key_id": "<16 hex>", "ed25519": "<128 hex>" }]
//! }
//! ```
//!
//! Each signature is Ed25519 over [`SIGNING_CONTEXT`] followed by the UTF-8
//! bytes of `manifest` exactly as carried; nothing is re-serialized. At
//! least one signature must come from a pinned key and verify; a signature
//! naming a pinned key that does not verify rejects the whole envelope;
//! signatures by other keys are ignored.
//!
//! Manifest (unknown fields are refused; a new field needs a new schema):
//!
//! ```json
//! {
//!   "format": "broscribe-release-manifest",
//!   "schema": 2,
//!   "product": "BroScribe",
//!   "channel": "stable",
//!   "version": "1.4.0",
//!   "build": 57,
//!   "published_at": "2026-11-17T10:00:00Z",
//!   "expires_at": "2026-12-17T10:00:00Z",
//!   "release_notes": "- Faster local transcription\n",
//!   "release_notes_i18n": {
//!     "en": {
//!       "highlights": ["Faster local transcription"],
//!       "body": "- Faster local transcription"
//!     }
//!   },
//!   "artifacts": [{
//!     "target": "aarch64-apple-darwin",
//!     "app_id": "org.broscribe.BroScribe",
//!     "url": "https://downloads.example/BroScribe-1.4.0-57-macos-arm64.zip",
//!     "size": 123456789,
//!     "sha256": "<64 lowercase hex>",
//!     "archive": "zip",
//!     "root": "BroScribe.app",
//!     "entries": 812,
//!     "installed_size": 456789012
//!   }]
//! }
//! ```
//!
//! `entries` counts every archive entry (folders included); `installed_size`
//! sums the uncompressed sizes of files and link targets. Both are exact.
//! `app_id` is the code-signing identifier on macOS and the product name on
//! Linux and Windows.

use std::collections::BTreeMap;

use broscribe_core::Result;
use chrono::{DateTime, Duration, Utc};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, Serialize};

use crate::settings::{Limits, TrustAnchors, check_https_url, hex, unhex, valid_channel};
use crate::{KeyId, codes, fail};

pub const ENVELOPE_FORMAT: &str = "broscribe-update-envelope";
pub const MANIFEST_FORMAT: &str = "broscribe-release-manifest";
/// Domain separation prefix of every manifest signature.
pub const SIGNING_CONTEXT: &[u8] = b"broscribe-update-manifest-v1\n";
/// Clock skew tolerated for `published_at`.
const SKEW: Duration = Duration::minutes(10);
/// Maximum number of localized note entries carried by a schema 2 manifest.
const MAX_RELEASE_NOTE_LOCALES: usize = 16;
/// Maximum number of highlight bullets per locale.
const MAX_RELEASE_NOTE_HIGHLIGHTS: usize = 3;
/// Maximum UTF-8 byte length of a single highlight bullet.
const MAX_RELEASE_NOTE_HIGHLIGHT_BYTES: usize = 512;
/// Maximum UTF-8 byte length of a single locale's note body.
const MAX_RELEASE_NOTE_BODY_BYTES: usize = 16 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    format: String,
    schema: u32,
    manifest: String,
    signatures: Vec<EnvelopeSignature>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvelopeSignature {
    key_id: String,
    ed25519: String,
}

/// Archive formats the updater extracts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveFormat {
    Zip,
    #[serde(rename = "tar.gz")]
    TarGz,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub target: String,
    pub app_id: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
    pub archive: ArchiveFormat,
    pub root: String,
    pub entries: u64,
    pub installed_size: u64,
}

/// Localized release notes for a single locale in a schema 2 manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalizedReleaseNotes {
    pub highlights: Vec<String>,
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseManifest {
    pub format: String,
    pub schema: u32,
    pub product: String,
    pub channel: String,
    pub version: String,
    pub build: u64,
    pub published_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_notes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_notes_i18n: Option<BTreeMap<String, LocalizedReleaseNotes>>,
    pub artifacts: Vec<Artifact>,
}

impl ReleaseManifest {
    /// The parsed release version (validated by [`verify_envelope`]).
    pub fn semver(&self) -> semver::Version {
        semver::Version::parse(&self.version).expect("validated release version")
    }

    /// The artifact for `target`, if the release has one.
    pub fn artifact_for(&self, target: &str) -> Option<&Artifact> {
        self.artifacts.iter().find(|a| a.target == target)
    }
}

/// Parses a release version: exactly `MAJOR.MINOR.PATCH`, no pre-release or
/// build metadata.
pub(crate) fn release_version(text: &str) -> Option<semver::Version> {
    let version = semver::Version::parse(text).ok()?;
    (version.pre.is_empty() && version.build.is_empty() && version.to_string() == text)
        .then_some(version)
}

/// Verifies `bytes` as a schema-1 envelope signed by `anchors` and validates
/// its schema-2 manifest at time `now`.
pub fn verify_envelope(
    bytes: &[u8],
    anchors: &TrustAnchors,
    limits: &Limits,
    now: DateTime<Utc>,
) -> Result<ReleaseManifest> {
    verify_release_envelope(bytes, anchors, limits, now, false)
}

/// Publisher verification for an existing baseline when `allow_expired` is
/// `true`: waives expiry and accepts a signed schema-1 baseline (without
/// `release_notes_i18n`) as well as schema 2 so CI rollover and refresh jobs
/// can authenticate an older live envelope. When `allow_expired` is `false`,
/// requires schema 2 and enforces expiry. Updater clients must use
/// [`verify_envelope`].
pub fn verify_release_envelope(
    bytes: &[u8],
    anchors: &TrustAnchors,
    limits: &Limits,
    now: DateTime<Utc>,
    allow_expired: bool,
) -> Result<ReleaseManifest> {
    let invalid = |why: String| fail(codes::MANIFEST_INVALID, why);
    if bytes.len() as u64 > limits.max_envelope_bytes {
        return Err(invalid("the envelope exceeds its size limit".into()));
    }
    let envelope: Envelope =
        serde_json::from_slice(bytes).map_err(|e| invalid(format!("envelope: {e}")))?;
    if envelope.format != ENVELOPE_FORMAT || envelope.schema != 1 {
        return Err(invalid("not a schema 1 BroScribe update envelope".into()));
    }
    if envelope.signatures.is_empty() || envelope.signatures.len() > limits.max_signatures {
        return Err(invalid(
            "the envelope carries no or too many signatures".into(),
        ));
    }
    let mut message = Vec::with_capacity(SIGNING_CONTEXT.len() + envelope.manifest.len());
    message.extend_from_slice(SIGNING_CONTEXT);
    message.extend_from_slice(envelope.manifest.as_bytes());
    let mut verified = false;
    for signature in &envelope.signatures {
        let id = unhex(&signature.key_id)
            .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
            .map(KeyId)
            .ok_or_else(|| invalid("a signature key_id is not 16 lowercase hex digits".into()))?;
        let Some(key) = anchors.get(&id) else {
            continue;
        };
        let sig = unhex(&signature.ed25519)
            .filter(|sig| sig.len() == 64)
            .ok_or_else(|| invalid("a signature is not 128 lowercase hex digits".into()))?;
        UnparsedPublicKey::new(&ED25519, key)
            .verify(&message, &sig)
            .map_err(|_| {
                fail(
                    codes::SIGNATURE_INVALID,
                    format!("the signature by pinned key {id} does not verify"),
                )
            })?;
        verified = true;
    }
    if !verified {
        return Err(fail(
            codes::SIGNATURE_INVALID,
            "the envelope is not signed by any pinned release key",
        ));
    }
    let manifest: ReleaseManifest =
        serde_json::from_str(&envelope.manifest).map_err(|e| invalid(format!("manifest: {e}")))?;
    validate(&manifest, limits, now, allow_expired)?;
    Ok(manifest)
}

fn validate(
    manifest: &ReleaseManifest,
    limits: &Limits,
    now: DateTime<Utc>,
    allow_expired: bool,
) -> Result<()> {
    let invalid = |why: String| Err(fail(codes::MANIFEST_INVALID, why));
    if manifest.format != MANIFEST_FORMAT {
        return invalid("not a BroScribe release manifest".into());
    }
    match manifest.schema {
        2 => {}
        1 if allow_expired => {
            if manifest.release_notes_i18n.is_some() {
                return invalid(
                    "schema 1 release manifests must not contain release_notes_i18n".into(),
                );
            }
        }
        _ => {
            return invalid(if allow_expired {
                "not a schema 1 or 2 BroScribe release manifest".into()
            } else {
                "not a schema 2 BroScribe release manifest".into()
            });
        }
    }
    if manifest.product.is_empty() || manifest.product.len() > 64 {
        return invalid("bad product".into());
    }
    if !valid_channel(&manifest.channel) {
        return invalid("bad channel".into());
    }
    if release_version(&manifest.version).is_none() {
        return invalid(format!(
            "version {:?} is not MAJOR.MINOR.PATCH",
            manifest.version
        ));
    }
    if manifest.build == 0 {
        return invalid("build must be positive".into());
    }
    if manifest.expires_at <= manifest.published_at {
        return invalid("expires_at is not after published_at".into());
    }
    if manifest.published_at > now + SKEW {
        return Err(fail(
            codes::EXPIRED,
            "the manifest is published in the future",
        ));
    }
    if !allow_expired && manifest.expires_at <= now {
        return Err(fail(codes::EXPIRED, "the manifest has expired"));
    }
    if manifest.schema != 1 || !allow_expired {
        validate_release_notes(manifest, limits)?;
    }
    if manifest.artifacts.is_empty() || manifest.artifacts.len() > limits.max_artifacts {
        return invalid("no or too many artifacts".into());
    }
    for (i, artifact) in manifest.artifacts.iter().enumerate() {
        if manifest.artifacts[..i]
            .iter()
            .any(|other| other.target == artifact.target)
        {
            return invalid(format!("two artifacts for {}", artifact.target));
        }
        if artifact.target.is_empty()
            || artifact.target.len() > 64
            || !artifact
                .target
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return invalid("bad artifact target".into());
        }
        if artifact.app_id.is_empty() || artifact.app_id.len() > 255 {
            return invalid("bad artifact app_id".into());
        }
        check_https_url(&artifact.url).map_err(|e| fail(codes::MANIFEST_INVALID, e.to_string()))?;
        if artifact.size == 0 || artifact.size > limits.max_artifact_bytes {
            return Err(fail(
                codes::ARCHIVE_TOO_LARGE,
                format!("artifact size {} is outside the limit", artifact.size),
            ));
        }
        if artifact.installed_size > limits.max_installed_bytes
            || artifact.entries == 0
            || artifact.entries > limits.max_entries
        {
            return Err(fail(
                codes::ARCHIVE_TOO_LARGE,
                "the artifact's installed size or entry count is outside the limits",
            ));
        }
        if unhex(&artifact.sha256).is_none_or(|digest| digest.len() != 32) {
            return invalid("artifact sha256 is not 64 lowercase hex digits".into());
        }
        if !valid_root(&artifact.root) {
            return invalid(format!(
                "artifact root {:?} is not one plain name",
                artifact.root
            ));
        }
    }
    Ok(())
}

fn validate_release_notes(manifest: &ReleaseManifest, limits: &Limits) -> Result<()> {
    let invalid = |why: String| Err(fail(codes::MANIFEST_INVALID, why));
    let mut total_bytes: usize = 0;
    if let Some(notes) = &manifest.release_notes {
        total_bytes = total_bytes.saturating_add(notes.len());
    }
    if let Some(i18n) = &manifest.release_notes_i18n {
        if i18n.is_empty() || i18n.len() > MAX_RELEASE_NOTE_LOCALES {
            return invalid("release_notes_i18n has no or too many locales".into());
        }
        for (locale, entry) in i18n {
            if !valid_locale_tag(locale) {
                return invalid(format!("bad release_notes_i18n locale tag {locale:?}"));
            }
            if entry.highlights.is_empty() || entry.highlights.len() > MAX_RELEASE_NOTE_HIGHLIGHTS {
                return invalid(format!(
                    "release_notes_i18n[{locale:?}] must have 1-{MAX_RELEASE_NOTE_HIGHLIGHTS} highlights"
                ));
            }
            for highlight in &entry.highlights {
                if highlight.trim().is_empty()
                    || highlight.len() > MAX_RELEASE_NOTE_HIGHLIGHT_BYTES
                    || highlight.chars().any(char::is_control)
                {
                    return invalid(format!(
                        "release_notes_i18n[{locale:?}] contains an invalid highlight"
                    ));
                }
                total_bytes = total_bytes.saturating_add(highlight.len());
            }
            if entry.body.trim().is_empty()
                || entry.body.len() > MAX_RELEASE_NOTE_BODY_BYTES
                || entry
                    .body
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
            {
                return invalid(format!(
                    "release_notes_i18n[{locale:?}] contains an invalid body"
                ));
            }
            total_bytes = total_bytes
                .saturating_add(locale.len())
                .saturating_add(entry.body.len());
        }
    }
    if total_bytes > limits.max_release_notes_bytes {
        return invalid("release notes exceed the size limit".into());
    }
    Ok(())
}

/// Validates a canonical BCP 47 locale tag (`language[-Script][-Region]`):
/// - `language`: 2–3 lowercase ASCII letters (`en`, `pt`, `fr`, `fil`)
/// - optional `Script`: 4 Title-case ASCII letters (`Hans`, `Hant`, `Latn`)
/// - optional `Region`: 2 uppercase ASCII letters (`BR`, `US`) or 3 ASCII digits (`419`)
fn valid_locale_tag(tag: &str) -> bool {
    let mut parts = tag.split('-');
    let Some(lang) = parts.next() else {
        return false;
    };
    if !(2..=3).contains(&lang.len()) || !lang.bytes().all(|b| b.is_ascii_lowercase()) {
        return false;
    }
    let Some(next) = parts.next() else {
        return true;
    };
    let is_script = |subtag: &str| {
        let bytes = subtag.as_bytes();
        bytes.len() == 4
            && bytes[0].is_ascii_uppercase()
            && bytes[1..].iter().all(u8::is_ascii_lowercase)
    };
    let is_region = |subtag: &str| {
        let bytes = subtag.as_bytes();
        (bytes.len() == 2 && bytes.iter().all(u8::is_ascii_uppercase))
            || (bytes.len() == 3 && bytes.iter().all(u8::is_ascii_digit))
    };
    if is_script(next) {
        match parts.next() {
            None => true,
            Some(region) => is_region(region) && parts.next().is_none(),
        }
    } else {
        is_region(next) && parts.next().is_none()
    }
}

/// One plain path component, safe on every platform.
pub(crate) fn valid_root(root: &str) -> bool {
    !root.is_empty()
        && root.len() <= 255
        && root != "."
        && root != ".."
        && !root.starts_with("._")
        && root != "__MACOSX"
        && !root.chars().any(|c| {
            c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
}

/// The artifact's SHA-256 as bytes (validated).
pub(crate) fn digest_of(artifact: &Artifact) -> [u8; 32] {
    unhex(&artifact.sha256)
        .and_then(|bytes| bytes.try_into().ok())
        .expect("validated artifact digest")
}

pub(crate) fn hex_digest(digest: &[u8]) -> String {
    hex(digest)
}

#[cfg(test)]
mod tests {
    use super::valid_locale_tag;

    #[test]
    fn valid_locale_tag_enforces_canonical_bcp47_shape() {
        for valid in [
            "en",
            "pt-BR",
            "fr",
            "fil",
            "es-419",
            "zh-Hans",
            "zh-Hant-TW",
            "zh-Hans-419",
            "sr-Cyrl-RS",
        ] {
            assert!(valid_locale_tag(valid), "expected valid tag {valid:?}");
        }
        for invalid in [
            "",
            "e",
            "engl",
            "EN",
            "en-",
            "-en",
            "en_US",
            "en/US",
            "en--US",
            "en-x",
            "en-1",
            "en-12",
            "en-1234",
            "en-us",
            "en-US-US",
            "zh-hans",
            "zh-HANS",
            "zh-Hans-Hant",
            "zh-TW-Hans",
            "en-US-x-priv",
            "en-123456789",
        ] {
            assert!(
                !valid_locale_tag(invalid),
                "expected invalid tag {invalid:?}"
            );
        }
    }

    #[test]
    fn schema_1_baseline_accepts_legacy_notes_larger_than_64kib_during_rollover() {
        use chrono::{DateTime, Utc};
        use ring::signature::{Ed25519KeyPair, KeyPair};

        let pair = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let pub_bytes = pair.public_key().as_ref();
        let key_id = crate::KeyId::of(pub_bytes).to_string();
        let anchors = crate::TrustAnchors::from_hex(&[super::hex(pub_bytes)]).unwrap();
        let manifest = serde_json::json!({
            "format": super::MANIFEST_FORMAT,
            "schema": 1,
            "product": "BroScribe",
            "channel": "stable",
            "version": "0.3.0",
            "build": 30,
            "published_at": "2026-01-01T00:00:00Z",
            "expires_at": "2026-02-01T00:00:00Z",
            "release_notes": "n".repeat(65_537),
            "artifacts": [{
                "target": "aarch64-apple-darwin",
                "app_id": "org.broscribe.BroScribe",
                "url": "https://downloads.example/app.zip",
                "size": 100,
                "sha256": "a".repeat(64),
                "archive": "zip",
                "root": "BroScribe.app",
                "entries": 1,
                "installed_size": 100
            }]
        })
        .to_string();
        let mut msg = Vec::with_capacity(super::SIGNING_CONTEXT.len() + manifest.len());
        msg.extend_from_slice(super::SIGNING_CONTEXT);
        msg.extend_from_slice(manifest.as_bytes());
        let sig = pair.sign(&msg);
        let envelope = serde_json::json!({
            "format": super::ENVELOPE_FORMAT,
            "schema": 1,
            "manifest": manifest,
            "signatures": [{ "key_id": key_id, "ed25519": super::hex(sig.as_ref()) }]
        })
        .to_string();
        let now = DateTime::parse_from_rfc3339("2026-12-13T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let parsed = super::verify_release_envelope(
            envelope.as_bytes(),
            &anchors,
            &crate::Limits::default(),
            now,
            true,
        )
        .unwrap();
        assert_eq!(parsed.schema, 1);
        assert_eq!(parsed.release_notes.as_deref().map(str::len), Some(65_537));
    }
}
