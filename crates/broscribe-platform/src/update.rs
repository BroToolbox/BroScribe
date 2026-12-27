//! Operating-system side of the signed, opt-in updater (SH23).
//!
//! `broscribe-updates` owns the release envelope, download, extraction,
//! journal and recovery; everything that touches the OS goes through
//! [`UpdatePlatform`]: locating and qualifying the running installation,
//! reading a payload's sealed identity, native signature verification and
//! the directory-entry operations replacement needs. Native backends live in
//! the platform crates; `FakeUpdatePlatform` is the deterministic double.
//!
//! Trust boundary: the Ed25519-signed release manifest (pinned keys from the
//! configuration) binds version, build, target, size and SHA-256 of every
//! artifact on every platform. On top of it, macOS requires the payload to
//! satisfy the installed app's designated requirement, the pinned team and
//! the expected identifier with strict nested validation
//! (Security.framework; this says nothing about notarization), Windows
//! requires valid Authenticode signatures on every executable image
//! (WinVerifyTrust) whose leaf signing certificate has the pinned SHA-256
//! fingerprint (never a display name), and Linux has no OS code-signing
//! facility: the signed manifest is the only signature, with native checks
//! limited to architecture, ownership and permission hygiene. A signer
//! change (certificate rotation, new team) needs an explicit change of the
//! configured pin; nothing follows a signer silently.

use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

#[cfg(any(test, feature = "test-support"))]
mod fake;
#[cfg(any(test, feature = "test-support"))]
pub use fake::{FakeFault, FakeUpdatePlatform};

/// Name of the build information file a payload carries
/// (`scripts/release-metadata.py build-info`).
pub const BUILD_INFO_FILE: &str = "build-info.json";
/// Upper bound on the build information file; it is a few hundred bytes.
pub const BUILD_INFO_MAX_BYTES: u64 = 64 * 1024;

/// What a payload says it is: product, application identifier and the
/// release coordinates from its build information.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayloadIdentity {
    /// `product` of the build information (`BroScribe`).
    pub product: String,
    /// macOS: the code-signing identifier (the bundle identifier). Linux and
    /// Windows: the product name; there is no other sealed identifier.
    pub app_id: String,
    /// `MAJOR.MINOR.PATCH`.
    pub version: String,
    /// Monotonic build number.
    pub build: u64,
    /// Rust target triple the payload was built for.
    pub target: String,
}

/// The OS facility that established a signer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SigningFacility {
    /// Security.framework static code validation. Says nothing about
    /// notarization or Gatekeeper assessment.
    AppleCodeSigning,
    /// WinVerifyTrust Authenticode validation.
    Authenticode,
    /// No OS code-signing facility: only the signed release manifest vouches
    /// for the payload.
    ManifestOnly,
    /// [`FakeUpdatePlatform`] only; no native backend reports it.
    Simulated,
}

/// Who signed a payload, as established by the platform.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignerIdentity {
    pub facility: SigningFacility,
    /// The pinnable signer: the Apple team identifier, or the lowercase hex
    /// SHA-256 fingerprint of the Authenticode leaf signing certificate.
    /// `None` for ad-hoc/unsigned code and [`SigningFacility::ManifestOnly`].
    pub signer: Option<String>,
    /// macOS: the designated requirement text a replacement must satisfy so
    /// that permissions granted to the installed app carry over.
    pub requirement: Option<String>,
}

/// The installation an update replaces as one unit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installation {
    /// The directory replaced as a whole: the `.app` bundle on macOS, the
    /// installation directory elsewhere. Canonical, not a symbolic link.
    pub root: PathBuf,
    pub identity: PayloadIdentity,
    pub signer: SignerIdentity,
}

/// A live process whose executable image lies inside an installation
/// ([`UpdatePlatform::installation_processes`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallationProcess {
    pub pid: u32,
    /// The image path as the OS reports it, canonical where it resolves;
    /// only the image's file name when the process could not be queried
    /// and is counted because an executable of that name ships inside.
    pub image: PathBuf,
}

/// How an installation can be replaced while BroScribe runs from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Replacement {
    /// The installation's directory entry can be exchanged or renamed while
    /// its executables run (macOS bundles, Linux folders): `update install`
    /// replaces it itself.
    InPlace,
    /// Files in use cannot be moved (Windows): every process running from
    /// the installation must exit first, so the replacement is made by the
    /// external update runner copied outside the installation, which names
    /// the original executable through `NativePlatform::updater_for`.
    AfterExit,
}

/// What [`UpdatePlatform::verify`] checks a candidate payload against.
#[derive(Clone, Copy, Debug)]
pub struct VerifyRequest<'a> {
    /// Identity the signed manifest promises (application identifier and target).
    pub expected: &'a PayloadIdentity,
    /// The signer of the running installation. macOS requires its
    /// designated requirement; elsewhere the pin alone decides, so a
    /// certificate rotation needs an explicit pin change.
    pub installed: &'a SignerIdentity,
    /// Signer pinned in the configuration ([`SignerIdentity::signer`] form),
    /// required wherever an OS signing facility exists.
    pub pin: Option<&'a str>,
    /// Previously installed third-party files, absent during verification of
    /// the download and exempted only from the post-swap publisher check.
    pub preserved_files: &'a [String],
}

/// The executable whose installation an [`UpdatePlatform`] qualifies,
/// canonical: the running executable, or `handed_off`, the original
/// executable that BroScribe's own `update install` hands to the external
/// update runner (which runs from a copy outside the installation, so its
/// own executable says nothing about it). A handed-off path must be
/// absolute and resolve to a regular file. Resolution is all it trusts:
/// links resolve to the real file, and every native location, ownership,
/// identity and signer check of [`UpdatePlatform::installation`] then
/// applies to it exactly as to the running executable.
pub fn installed_executable(handed_off: Option<&Path>) -> Result<PathBuf> {
    let Some(path) = handed_off else {
        return std::env::current_exe()
            .and_then(std::fs::canonicalize)
            .map_err(|e| Error::io("locating the running executable", e));
    };
    if !path.is_absolute() {
        return Err(Error::InvalidInput(format!(
            "the installed executable must be an absolute path, not {}",
            path.display()
        )));
    }
    let canonical = match std::fs::canonicalize(path) {
        Ok(canonical) => canonical,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::NotFound(path.display().to_string()));
        }
        Err(e) => return Err(Error::io_at(path, e)),
    };
    let meta = std::fs::metadata(&canonical).map_err(|e| Error::io_at(&canonical, e))?;
    if !meta.is_file() {
        return Err(Error::InvalidInput(format!(
            "{} is not an executable file",
            canonical.display()
        )));
    }
    Ok(canonical)
}

/// OS operations of the updater. Every method fails closed: a check that
/// cannot be performed is an error, never a pass.
pub trait UpdatePlatform: Send + Sync {
    /// Publisher pin compiled into this platform's updater.
    fn default_signer_pin(&self) -> Option<&'static str> {
        None
    }

    /// The installation an update replaces: that of the running executable,
    /// or of the handed-off original executable for a platform made for the
    /// external update runner ([`installed_executable`]). Refuses locations
    /// an update must not replace: development builds without build
    /// information, translocated, temporary, network or read-only
    /// locations, and trees the user does not own or cannot rename.
    fn installation(&self) -> Result<Installation>;

    /// Whether the installation can be replaced while BroScribe runs from
    /// it. A capability of the platform, never a guess: a platform that
    /// cannot move files in use reports [`Replacement::AfterExit`].
    /// Whether this exact file is the empty installation lock an old updater
    /// could leave next to a macOS rollback bundle.
    fn is_legacy_rollback_lock(&self, _path: &Path) -> bool {
        false
    }

    fn replacement(&self) -> Replacement;

    /// Check the native seal and, when there is no authenticated inventory,
    /// the known release layout. The caller checks any supplied inventory.
    fn validate_release_tree(
        &self,
        root: &Path,
        signer: &SignerIdentity,
        has_inventory: bool,
    ) -> Result<()>;

    fn directory_identity(
        &self,
        path: &Path,
    ) -> Result<Option<crate::uninstall::DirectoryIdentity>> {
        crate::uninstall::directory_identity(path)
    }

    fn inventory_exceptions(&self) -> &[&str] {
        &[]
    }

    fn ignores_finder_metadata(&self) -> bool {
        false
    }

    /// Third-party side-by-side files to carry into a verified update.
    /// Returns exact basenames of regular files at the installation root.
    fn preserved_files(&self, _root: &Path) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// The identity of the payload rooted at `root` (installed or staged),
    /// from its build information and, where one exists, its sealed
    /// identifier. A missing `root` is [`Error::NotFound`]. Inspection is not
    /// verification: call [`Self::verify`] before trusting the answer.
    fn inspect(&self, root: &Path) -> Result<PayloadIdentity>;

    /// Native verification of the payload at `root`: every signature the OS
    /// can check, the signer against `request.pin` and the installed signer,
    /// and that executables run on this machine's architecture.
    fn verify(&self, root: &Path, request: &VerifyRequest<'_>) -> Result<SignerIdentity>;

    /// Atomically exchanges two directory entries on one volume and makes it
    /// durable. `Ok(false)` only when the volume has no atomic exchange, in
    /// which case nothing changed.
    fn exchange(&self, a: &Path, b: &Path) -> Result<bool>;

    /// Renames `from` to `to` on one volume, refusing an existing `to`, and
    /// makes it durable.
    fn rename_new(&self, from: &Path, to: &Path) -> Result<()>;

    /// Syncs entries of directory `dir` where the platform supports directory sync.
    fn sync_dir(&self, dir: &Path) -> Result<()> {
        sync_dir(dir)
    }

    /// Gives an extracted regular file the archive's execute permission
    /// (owner read/write always; no set-ID, sticky or group/other write bits).
    fn set_executable(&self, file: &Path, executable: bool) -> Result<()>;

    /// Creates a relative symbolic link at `link`. Platforms whose payloads
    /// never contain links refuse with [`Error::Unsupported`].
    fn create_symlink(&self, link: &Path, target: &Path) -> Result<()>;

    /// The live processes, other than the caller, whose executable image
    /// lies inside `root` ([`Installation::root`]). Each call reads every
    /// process's image again, so a process ID reused by a program outside
    /// `root` never counts. A process whose image cannot be read counts when
    /// an executable of its name ships inside `root`; a process list that
    /// cannot be read is an error. [`Replacement::AfterExit`] platforms
    /// replace the installation only once this is empty. In-place platforms
    /// need no exit barrier and do not offer this query.
    fn installation_processes(&self, _root: &Path) -> Result<Vec<InstallationProcess>> {
        Err(Error::Unsupported(
            "this platform replaces installations in place without an exit barrier".into(),
        ))
    }
}

#[derive(Deserialize)]
struct BuildInfo {
    schema: u32,
    product: String,
    version: String,
    build: u64,
    target: String,
}

/// Reads `file` as build information and pairs it with `app_id`. The file
/// must be a regular file (not a link) of at most [`BUILD_INFO_MAX_BYTES`].
pub fn read_build_info(file: &Path, app_id: String) -> Result<PayloadIdentity> {
    let meta = std::fs::symlink_metadata(file).map_err(|e| Error::io_at(file, e))?;
    if !meta.file_type().is_file() {
        return Err(Error::InvalidManifest(format!(
            "{} is not a regular file",
            file.display()
        )));
    }
    let mut text = Vec::new();
    std::fs::File::open(file)
        .map_err(|e| Error::io_at(file, e))?
        .take(BUILD_INFO_MAX_BYTES + 1)
        .read_to_end(&mut text)
        .map_err(|e| Error::io_at(file, e))?;
    if text.len() as u64 > BUILD_INFO_MAX_BYTES {
        return Err(Error::InvalidManifest(format!(
            "{} is larger than {BUILD_INFO_MAX_BYTES} bytes",
            file.display()
        )));
    }
    let info: BuildInfo = serde_json::from_slice(&text)
        .map_err(|e| Error::InvalidManifest(format!("{}: {e}", file.display())))?;
    if info.schema != 1 {
        return Err(Error::InvalidManifest(format!(
            "{}: unsupported build information schema {}",
            file.display(),
            info.schema
        )));
    }
    if info.product.is_empty() || info.target.is_empty() || info.version.is_empty() {
        return Err(Error::InvalidManifest(format!(
            "{}: empty product, version or target",
            file.display()
        )));
    }
    Ok(PayloadIdentity {
        product: info.product,
        app_id,
        version: info.version,
        build: info.build,
        target: info.target,
    })
}

/// Syncs the entries of `dir` and reports every failure. Unlike
/// [`broscribe_core::fsutil::sync_dir`] it accepts no refusal: an update never
/// goes on over a change that may not be on disk.
fn sync_dir(dir: &Path) -> Result<()> {
    std::fs::File::open(dir)
        .and_then(|file| file.sync_all())
        .map_err(|e| Error::io_at(dir, e))
}

/// [`UpdatePlatform::sync_dir`] for the folders that hold `a` and `b`.
pub fn sync_parents(a: &Path, b: &Path) -> Result<()> {
    [a, b]
        .into_iter()
        .filter_map(Path::parent)
        .try_for_each(sync_dir)
}

/// The identity of the installation or payload folder `root`: a real folder,
/// never a link, that names its product in its build information.
pub fn inspect_folder(root: &Path) -> Result<PayloadIdentity> {
    match std::fs::symlink_metadata(root) {
        Ok(meta) if meta.is_dir() && !crate::release_layout::is_reparse(&meta) => {}
        Ok(_) => {
            return Err(Error::InvalidInput(format!(
                "{} is not a folder",
                root.display()
            )));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::NotFound(root.display().to_string()));
        }
        Err(e) => return Err(Error::io_at(root, e)),
    }
    let mut identity = read_build_info(&root.join(BUILD_INFO_FILE), String::new())?;
    identity.app_id = identity.product.clone();
    Ok(identity)
}

/// Whether target triple `target` names this process's architecture and
/// operating system (`aarch64-apple-darwin` on Apple silicon Macs).
pub fn target_matches_host(target: &str) -> bool {
    let mut parts = target.split('-');
    if parts.next() != Some(std::env::consts::ARCH) {
        return false;
    }
    // Desktop targets use arch-vendor-os[-abi]. In arch-linux-android,
    // `linux` is not the OS component.
    matches!(
        (std::env::consts::OS, parts.next(), parts.next()),
        ("macos", Some("apple"), Some("darwin"))
            | ("linux", Some(_), Some("linux"))
            | ("windows", Some(_), Some("windows"))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_target_matching_needs_arch_and_os() {
        let arch = std::env::consts::ARCH;
        let os = match std::env::consts::OS {
            "macos" => "apple-darwin",
            "linux" => "unknown-linux-gnu",
            "windows" => "pc-windows-msvc",
            other => other,
        };
        assert!(target_matches_host(&format!("{arch}-{os}")));
        assert!(!target_matches_host(&format!("{arch}x-{os}")));
        assert!(!target_matches_host(&format!("{arch}-linux-android")));
        assert!(!target_matches_host(&format!("{arch}-unknown-notlinux")));
        assert!(!target_matches_host(&format!("{arch}-pc-notwindows-msvc")));
        assert!(!target_matches_host(&format!("{arch}-apple-darwinx")));
        assert!(!target_matches_host("riscv64gc-unknown-none-elf"));
        assert!(!target_matches_host(arch));
    }

    #[test]
    fn build_info_must_be_a_bounded_regular_file_of_schema_one() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(BUILD_INFO_FILE);
        std::fs::write(
            &file,
            r#"{"schema":2,"product":"BroScribe","version":"1.0.0","build":1,"target":"t"}"#,
        )
        .unwrap();
        assert!(read_build_info(&file, "a".into()).is_err());
        std::fs::write(&file, vec![b' '; BUILD_INFO_MAX_BYTES as usize + 1]).unwrap();
        assert!(read_build_info(&file, "a".into()).is_err());
        std::fs::write(
            &file,
            r#"{"schema":1,"product":"BroScribe","version":"1.0.0","build":7,"target":"t","extra":1}"#,
        )
        .unwrap();
        let identity = read_build_info(&file, "a".into()).unwrap();
        assert_eq!((identity.build, identity.app_id.as_str()), (7, "a"));
    }

    #[test]
    fn the_running_executable_is_the_default_installed_executable() {
        let running = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        assert_eq!(installed_executable(None).unwrap(), running);
    }

    #[test]
    fn handed_off_executables_must_be_absolute_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("broscribe");
        std::fs::write(&exe, b"synthetic").unwrap();
        let canonical = std::fs::canonicalize(&exe).unwrap();
        assert_eq!(installed_executable(Some(&exe)).unwrap(), canonical);

        let relative = Path::new("bin").join("broscribe");
        let error = installed_executable(Some(&relative)).unwrap_err();
        assert_eq!(error.code(), "invalid_input");
        let error = installed_executable(Some(&dir.path().join("missing"))).unwrap_err();
        assert_eq!(error.code(), "not_found");
        let error = installed_executable(Some(dir.path())).unwrap_err();
        assert_eq!(error.code(), "invalid_input");
    }

    #[cfg(unix)]
    #[test]
    fn handed_off_links_resolve_to_the_real_installation() {
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path().join("install");
        std::fs::create_dir(&install).unwrap();
        let exe = install.join("broscribe");
        std::fs::write(&exe, b"synthetic").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&exe, &link).unwrap();
        assert_eq!(
            installed_executable(Some(&link)).unwrap(),
            std::fs::canonicalize(&exe).unwrap()
        );
        let dangling = dir.path().join("dangling");
        std::os::unix::fs::symlink(install.join("gone"), &dangling).unwrap();
        assert_eq!(
            installed_executable(Some(&dangling)).unwrap_err().code(),
            "not_found"
        );
    }

    #[test]
    fn the_fake_reports_its_configured_replacement_capability() {
        let dir = tempfile::tempdir().unwrap();
        let mut fake = FakeUpdatePlatform::new(dir.path().to_path_buf(), "t");
        assert_eq!(fake.replacement(), Replacement::InPlace);
        fake.replacement = Replacement::AfterExit;
        assert_eq!(fake.replacement(), Replacement::AfterExit);
        assert_eq!(
            serde_json::to_string(&Replacement::AfterExit).unwrap(),
            "\"after_exit\""
        );
    }
}
