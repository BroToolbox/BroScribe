//! Error type with stable codes (used as `{"error":{"code",…}}` under `--json`).

use std::path::Path;

/// Result alias for BroScribe operations.
pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("daemon unavailable: {0}")]
    DaemonUnavailable(String),
    #[error("not configured: {0}")]
    NotConfigured(String),
    #[error("consent required: {0}")]
    ConsentRequired(String),
    #[error("sign-in required: {0}")]
    ReauthRequired(String),
    #[error("MCP is turned off in BroScribe: {0}")]
    McpDisabled(String),
    #[error("library busy: another process is writing to {0}")]
    LibraryBusy(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("already exists: {0}")]
    AlreadyExists(String),
    #[error("Microsoft account already exists: {account_id}; reconnect that account explicitly")]
    AccountExists {
        account_id: crate::calendar::AccountId,
    },
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("invalid manifest: {0}")]
    InvalidManifest(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("model missing: {0}")]
    ModelMissing(String),
    #[error("schema error: {0}")]
    Schema(String),
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
    #[error("decode error: {0}")]
    Decode(String),
    #[error("inference error: {0}")]
    Inference(String),
    #[error("lease lost: {0}")]
    LeaseLost(String),
    #[error("Voice samples for profile {person_id} changed or are unavailable since the preview.")]
    IdentityRepairPreviewChanged {
        person_id: crate::PersonId,
        person_name: Option<String>,
    },
    #[error("{}", .0.english())]
    RepairPreviewChanged(crate::confirmation::RepairPreviewReason),
    /// A known service failure whose stable code must survive CLI/IPC translation.
    #[error("{message}")]
    Service { code: &'static str, message: String },
    #[error("internal error: {0}")]
    Internal(String),
}

impl Error {
    /// Stable machine-readable code.
    pub fn code(&self) -> &'static str {
        match self {
            Error::DaemonUnavailable(_) => "daemon_unavailable",
            Error::NotConfigured(_) => "not_configured",
            Error::ConsentRequired(_) => "consent_required",
            Error::ReauthRequired(_) => "reauth_required",
            Error::McpDisabled(_) => "mcp_disabled",
            Error::LibraryBusy(_) => "library_busy",
            Error::NotFound(_) => "not_found",
            Error::AlreadyExists(_) => "already_exists",
            Error::AccountExists { .. } => "account_exists",
            Error::InvalidInput(_) => "invalid_input",
            Error::InvalidManifest(_) => "invalid_manifest",
            Error::Unsupported(_) => "unsupported",
            Error::ModelMissing(_) => "model_missing",
            Error::Schema(_) => "schema",
            Error::Io { .. } => "io",
            Error::Decode(_) => "decode",
            Error::Inference(_) => "inference",
            Error::LeaseLost(_) => "lease_lost",
            Error::IdentityRepairPreviewChanged { .. } | Error::RepairPreviewChanged(_) => {
                crate::confirmation::CHANGED_CODE
            }
            Error::Service { code, .. } => code,
            Error::Internal(_) => "internal",
        }
    }

    /// I/O error with a human context such as the path involved.
    pub fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        Error::Io {
            context: context.into(),
            source,
        }
    }

    /// I/O error about `path`.
    pub fn io_at(path: &Path, source: std::io::Error) -> Self {
        Error::io(path.display().to_string(), source)
    }

    /// Lossless copy of an [`Error`] for batched lookups that must preserve
    /// exact variants, codes and `io::ErrorKind`s across multiple queried keys
    /// without re-reading disk.
    pub(crate) fn copy_for_lookup(&self) -> Self {
        match self {
            Error::DaemonUnavailable(s) => Error::DaemonUnavailable(s.clone()),
            Error::NotConfigured(s) => Error::NotConfigured(s.clone()),
            Error::ConsentRequired(s) => Error::ConsentRequired(s.clone()),
            Error::ReauthRequired(s) => Error::ReauthRequired(s.clone()),
            Error::McpDisabled(s) => Error::McpDisabled(s.clone()),
            Error::LibraryBusy(s) => Error::LibraryBusy(s.clone()),
            Error::NotFound(s) => Error::NotFound(s.clone()),
            Error::AlreadyExists(s) => Error::AlreadyExists(s.clone()),
            Error::AccountExists { account_id } => Error::AccountExists {
                account_id: account_id.clone(),
            },
            Error::InvalidInput(s) => Error::InvalidInput(s.clone()),
            Error::InvalidManifest(s) => Error::InvalidManifest(s.clone()),
            Error::Unsupported(s) => Error::Unsupported(s.clone()),
            Error::ModelMissing(s) => Error::ModelMissing(s.clone()),
            Error::Schema(s) => Error::Schema(s.clone()),
            Error::Io { context, source } => Error::Io {
                context: context.clone(),
                source: std::io::Error::new(source.kind(), source.to_string()),
            },
            Error::Decode(s) => Error::Decode(s.clone()),
            Error::Inference(s) => Error::Inference(s.clone()),
            Error::LeaseLost(s) => Error::LeaseLost(s.clone()),
            Error::IdentityRepairPreviewChanged {
                person_id,
                person_name,
            } => Error::IdentityRepairPreviewChanged {
                person_id: person_id.clone(),
                person_name: person_name.clone(),
            },
            Error::RepairPreviewChanged(reason) => Error::RepairPreviewChanged(*reason),
            Error::Service { code, message } => Error::Service {
                code,
                message: message.clone(),
            },
            Error::Internal(s) => Error::Internal(s.clone()),
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(source: std::io::Error) -> Self {
        Error::io("I/O error", source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_stable() {
        assert_eq!(Error::LibraryBusy("x".into()).code(), "library_busy");
        assert_eq!(
            Error::DaemonUnavailable("x".into()).code(),
            "daemon_unavailable"
        );
        assert_eq!(Error::NotConfigured("x".into()).code(), "not_configured");
        assert_eq!(
            Error::ConsentRequired("x".into()).code(),
            "consent_required"
        );
        assert_eq!(Error::ReauthRequired("x".into()).code(), "reauth_required");
        assert_eq!(Error::ModelMissing("x".into()).code(), "model_missing");
        assert_eq!(Error::McpDisabled("x".into()).code(), "mcp_disabled");
        assert_eq!(Error::from(std::io::Error::other("x")).code(), "io");
        assert_eq!(
            Error::Service {
                code: crate::secret::TIMEOUT_CODE,
                message: "x".into()
            }
            .code(),
            "secret_store_timeout"
        );
    }

    #[test]
    fn copy_for_lookup_preserves_codes_messages_and_io_kind() {
        let io_err = Error::io(
            "/library/2026/01",
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
        );
        let copied_io = io_err.copy_for_lookup();
        assert_eq!(copied_io.code(), "io");
        assert_eq!(copied_io.to_string(), io_err.to_string());
        assert!(matches!(
            copied_io,
            Error::Io { ref context, ref source }
                if context == "/library/2026/01"
                    && source.kind() == std::io::ErrorKind::PermissionDenied
                    && source.to_string() == "denied"
        ));

        let svc = Error::Service {
            code: crate::secret::TIMEOUT_CODE,
            message: "timed out".into(),
        };
        let copied_svc = svc.copy_for_lookup();
        assert_eq!(copied_svc.code(), svc.code());
        assert_eq!(copied_svc.to_string(), svc.to_string());

        let preview = Error::IdentityRepairPreviewChanged {
            person_id: crate::PersonId::parse("p-000001").unwrap(),
            person_name: Some("Alex".into()),
        };
        let copied_preview = preview.copy_for_lookup();
        assert_eq!(copied_preview.code(), preview.code());
        assert_eq!(copied_preview.to_string(), preview.to_string());
        assert!(matches!(
            copied_preview,
            Error::IdentityRepairPreviewChanged { ref person_id, ref person_name }
                if person_id.as_str() == "p-000001" && person_name.as_deref() == Some("Alex")
        ));

        let reason = Error::RepairPreviewChanged(
            crate::confirmation::RepairPreviewReason::SavedMeetingsNeedRepair,
        );
        let copied_reason = reason.copy_for_lookup();
        assert_eq!(copied_reason.code(), crate::confirmation::CHANGED_CODE);
        assert_eq!(copied_reason.to_string(), reason.to_string());
        assert!(matches!(
            copied_reason,
            Error::RepairPreviewChanged(
                crate::confirmation::RepairPreviewReason::SavedMeetingsNeedRepair
            )
        ));
    }
}
