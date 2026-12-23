//! The deterministic [`UpdatePlatform`] of the updater's tests.

use std::sync::Mutex;

use super::*;

/// A fault the fake raises instead of performing an operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FakeFault {
    /// Panics before the n-th (zero-based) directory-entry change, as if the
    /// process died: no error path runs, only unwinding.
    CrashBeforeChange(usize),
    /// Fails a rename of the installed root with the supplied OS error.
    RenameInstallation(i32),
}

#[derive(Default)]
struct FakeState {
    changes: usize,
    log: Vec<String>,
    processes: Vec<InstallationProcess>,
}

/// Deterministic [`UpdatePlatform`] over real directories.
///
/// A payload is a directory with `build-info.json` whose extra `app_id`
/// field supplies the application identifier, and a `signature` file
/// holding the simulated signer. Verification fails when the signature file
/// is missing or empty, when a `tampered` file exists, when the signer
/// differs from the pin or the installed signer, or when the payload's
/// target is not [`FakeUpdatePlatform::host_target`]. Directory changes are
/// real renames, logged; [`FakeFault`] simulates a crash between them.
pub struct FakeUpdatePlatform {
    pub installed_root: PathBuf,
    pub host_target: String,
    /// Whether [`UpdatePlatform::exchange`] is available.
    pub atomic_exchange: bool,
    /// What [`UpdatePlatform::replacement`] reports. [`Self::new`] sets
    /// [`Replacement::InPlace`] (the fake's renames are real and work on
    /// directories in use on Unix); tests of the Windows flow set
    /// [`Replacement::AfterExit`].
    pub replacement: Replacement,
    pub release_layout: Option<crate::release_layout::ReleaseLayout>,
    pub side_by_side: &'static [&'static str],
    fault: Mutex<Option<FakeFault>>,
    state: Mutex<FakeState>,
}

impl FakeUpdatePlatform {
    pub fn new(installed_root: PathBuf, host_target: &str) -> Self {
        Self {
            installed_root,
            host_target: host_target.to_owned(),
            atomic_exchange: true,
            replacement: Replacement::InPlace,
            release_layout: None,
            side_by_side: &[],
            fault: Mutex::new(None),
            state: Mutex::new(FakeState::default()),
        }
    }

    pub fn set_fault(&self, fault: Option<FakeFault>) {
        *self.fault.lock().unwrap() = fault;
    }

    /// The live processes [`UpdatePlatform::installation_processes`]
    /// considers; it lists those whose image lies inside the root asked about.
    pub fn set_processes(&self, processes: Vec<InstallationProcess>) {
        self.state.lock().unwrap().processes = processes;
    }

    /// Directory-entry changes performed so far, in order.
    pub fn log(&self) -> Vec<String> {
        self.state.lock().unwrap().log.clone()
    }

    /// Writes a fake payload at `root`.
    pub fn write_payload(root: &Path, identity: &PayloadIdentity, signer: &str) -> Result<()> {
        std::fs::create_dir_all(root).map_err(|e| Error::io_at(root, e))?;
        let info = serde_json::json!({
            "schema": 1,
            "product": identity.product,
            "app_id": identity.app_id,
            "version": identity.version,
            "build": identity.build,
            "target": identity.target,
        });
        let path = root.join(BUILD_INFO_FILE);
        std::fs::write(&path, info.to_string()).map_err(|e| Error::io_at(&path, e))?;
        let path = root.join("signature");
        std::fs::write(&path, signer).map_err(|e| Error::io_at(&path, e))
    }

    fn change(&self, what: String) {
        let fault = *self.fault.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        let index = state.changes;
        state.changes += 1;
        if fault == Some(FakeFault::CrashBeforeChange(index)) {
            // No lock is held while unwinding, so the fake stays usable.
            drop(state);
            panic!("simulated crash before change {index}: {what}");
        }
        state.log.push(what);
    }

    fn signer_at(&self, root: &Path) -> Option<String> {
        let file = if self.release_layout.is_some() {
            "NOTICE"
        } else {
            "signature"
        };
        std::fs::read_to_string(root.join(file))
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }
}

impl UpdatePlatform for FakeUpdatePlatform {
    fn installation(&self) -> Result<Installation> {
        let identity = self.inspect(&self.installed_root)?;
        Ok(Installation {
            root: self.installed_root.clone(),
            identity,
            signer: SignerIdentity {
                facility: SigningFacility::Simulated,
                signer: self.signer_at(&self.installed_root),
                requirement: None,
            },
        })
    }

    fn replacement(&self) -> Replacement {
        self.replacement
    }

    fn validate_release_tree(
        &self,
        root: &Path,
        _: &SignerIdentity,
        has_inventory: bool,
    ) -> Result<()> {
        if has_inventory {
            return Ok(());
        }
        self.release_layout
            .map_or(Ok(()), |layout| layout.validate(root, false))
    }

    fn inventory_exceptions(&self) -> &[&str] {
        self.side_by_side
    }

    fn preserved_files(&self, root: &Path) -> Result<Vec<String>> {
        Ok(self
            .side_by_side
            .iter()
            .copied()
            .filter(|file| {
                std::fs::symlink_metadata(root.join(file)).is_ok_and(|meta| meta.is_file())
            })
            .map(str::to_owned)
            .collect())
    }

    fn inspect(&self, root: &Path) -> Result<PayloadIdentity> {
        if !root.exists() {
            return Err(Error::NotFound(root.display().to_string()));
        }
        let file = root.join(BUILD_INFO_FILE);
        let app_id = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|value| value.get("app_id")?.as_str().map(str::to_owned))
            .ok_or_else(|| Error::InvalidManifest(format!("{}: no app_id", file.display())))?;
        read_build_info(&file, app_id)
    }

    fn verify(&self, root: &Path, request: &VerifyRequest<'_>) -> Result<SignerIdentity> {
        let refuse = |why: String| Error::Service {
            code: "update_signature_invalid",
            message: why,
        };
        if root.join("tampered").exists() {
            return Err(refuse(
                "the payload's signature does not seal its contents".into(),
            ));
        }
        let signer = self
            .signer_at(root)
            .ok_or_else(|| refuse("the payload is not signed".into()))?;
        if request.pin != Some(signer.as_str())
            || request.installed.signer.as_deref() != Some(signer.as_str())
        {
            return Err(Error::Service {
                code: "update_signer_mismatch",
                message: format!("the payload is signed by {signer}, not the pinned signer"),
            });
        }
        let identity = self.inspect(root)?;
        if identity.target != self.host_target {
            return Err(Error::Service {
                code: "update_wrong_target",
                message: format!("the payload is built for {}", identity.target),
            });
        }
        if identity.app_id != request.expected.app_id {
            return Err(Error::Service {
                code: "update_wrong_app",
                message: format!("the payload is {}", identity.app_id),
            });
        }
        Ok(SignerIdentity {
            facility: SigningFacility::Simulated,
            signer: Some(signer),
            requirement: None,
        })
    }

    fn exchange(&self, a: &Path, b: &Path) -> Result<bool> {
        if !self.atomic_exchange {
            return Ok(false);
        }
        self.change(format!("exchange {} {}", a.display(), b.display()));
        let parked = a.with_extension("fake-exchange");
        let io = |e| Error::io("simulated exchange", e);
        std::fs::rename(a, &parked).map_err(io)?;
        std::fs::rename(b, a).map_err(io)?;
        std::fs::rename(&parked, b).map_err(io)?;
        Ok(true)
    }

    fn rename_new(&self, from: &Path, to: &Path) -> Result<()> {
        if from == self.installed_root
            && let Some(FakeFault::RenameInstallation(code)) = *self.fault.lock().unwrap()
        {
            return Err(Error::io_at(from, std::io::Error::from_raw_os_error(code)));
        }
        if std::fs::symlink_metadata(to).is_ok() {
            return Err(Error::AlreadyExists(to.display().to_string()));
        }
        self.change(format!("rename {} {}", from.display(), to.display()));
        std::fs::rename(from, to).map_err(|e| Error::io_at(from, e))
    }

    fn sync_dir(&self, _dir: &Path) -> Result<()> {
        Ok(())
    }

    fn set_executable(&self, file: &Path, executable: bool) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(mode))
                .map_err(|e| Error::io_at(file, e))
        }
        #[cfg(not(unix))]
        {
            let _ = (file, executable);
            Ok(())
        }
    }

    fn create_symlink(&self, link: &Path, target: &Path) -> Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).map_err(|e| Error::io_at(link, e))
        }
        #[cfg(not(unix))]
        {
            let _ = (link, target);
            Err(Error::Unsupported(
                "the fake creates symbolic links on Unix only".into(),
            ))
        }
    }

    fn installation_processes(&self, root: &Path) -> Result<Vec<InstallationProcess>> {
        let state = self.state.lock().unwrap();
        Ok(state
            .processes
            .iter()
            .filter(|process| process.image.starts_with(root))
            .cloned()
            .collect())
    }
}
