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
            Error::IdentityRepairPreviewChanged { .. } => crate::confirmation::CHANGED_CODE,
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
}

/// Lossless, cloneable snapshot of an [`Error`] for batched lookups that must
/// preserve exact error variants, codes and `io::ErrorKind`s across multiple
/// queried keys without re-reading disk.
#[derive(Clone, Debug)]
pub(crate) enum StoredError {
    DaemonUnavailable(String),
    NotConfigured(String),
    ConsentRequired(String),
    ReauthRequired(String),
    McpDisabled(String),
    LibraryBusy(String),
    NotFound(String),
    AlreadyExists(String),
    AccountExists {
        account_id: crate::calendar::AccountId,
    },
    InvalidInput(String),
    InvalidManifest(String),
    Unsupported(String),
    ModelMissing(String),
    Schema(String),
    Io {
        context: String,
        kind: std::io::ErrorKind,
        message: String,
    },
    Decode(String),
    Inference(String),
    LeaseLost(String),
    IdentityRepairPreviewChanged {
        person_id: crate::PersonId,
        person_name: Option<String>,
    },
    Service {
        code: &'static str,
        message: String,
    },
    Internal(String),
}

impl StoredError {
    pub(crate) fn from_error(error: &Error) -> Self {
        match error {
            Error::DaemonUnavailable(s) => Self::DaemonUnavailable(s.clone()),
            Error::NotConfigured(s) => Self::NotConfigured(s.clone()),
            Error::ConsentRequired(s) => Self::ConsentRequired(s.clone()),
            Error::ReauthRequired(s) => Self::ReauthRequired(s.clone()),
            Error::McpDisabled(s) => Self::McpDisabled(s.clone()),
            Error::LibraryBusy(s) => Self::LibraryBusy(s.clone()),
            Error::NotFound(s) => Self::NotFound(s.clone()),
            Error::AlreadyExists(s) => Self::AlreadyExists(s.clone()),
            Error::AccountExists { account_id } => Self::AccountExists {
                account_id: account_id.clone(),
            },
            Error::InvalidInput(s) => Self::InvalidInput(s.clone()),
            Error::InvalidManifest(s) => Self::InvalidManifest(s.clone()),
            Error::Unsupported(s) => Self::Unsupported(s.clone()),
            Error::ModelMissing(s) => Self::ModelMissing(s.clone()),
            Error::Schema(s) => Self::Schema(s.clone()),
            Error::Io { context, source } => Self::Io {
                context: context.clone(),
                kind: source.kind(),
                message: source.to_string(),
            },
            Error::Decode(s) => Self::Decode(s.clone()),
            Error::Inference(s) => Self::Inference(s.clone()),
            Error::LeaseLost(s) => Self::LeaseLost(s.clone()),
            Error::IdentityRepairPreviewChanged {
                person_id,
                person_name,
            } => Self::IdentityRepairPreviewChanged {
                person_id: person_id.clone(),
                person_name: person_name.clone(),
            },
            Error::Service { code, message } => Self::Service {
                code,
                message: message.clone(),
            },
            Error::Internal(s) => Self::Internal(s.clone()),
        }
    }

    pub(crate) fn to_error(&self) -> Error {
        match self {
            Self::DaemonUnavailable(s) => Error::DaemonUnavailable(s.clone()),
            Self::NotConfigured(s) => Error::NotConfigured(s.clone()),
            Self::ConsentRequired(s) => Error::ConsentRequired(s.clone()),
            Self::ReauthRequired(s) => Error::ReauthRequired(s.clone()),
            Self::McpDisabled(s) => Error::McpDisabled(s.clone()),
            Self::LibraryBusy(s) => Error::LibraryBusy(s.clone()),
            Self::NotFound(s) => Error::NotFound(s.clone()),
            Self::AlreadyExists(s) => Error::AlreadyExists(s.clone()),
            Self::AccountExists { account_id } => Error::AccountExists {
                account_id: account_id.clone(),
            },
            Self::InvalidInput(s) => Error::InvalidInput(s.clone()),
            Self::InvalidManifest(s) => Error::InvalidManifest(s.clone()),
            Self::Unsupported(s) => Error::Unsupported(s.clone()),
            Self::ModelMissing(s) => Error::ModelMissing(s.clone()),
            Self::Schema(s) => Error::Schema(s.clone()),
            Self::Io {
                context,
                kind,
                message,
            } => Error::Io {
                context: context.clone(),
                source: std::io::Error::new(*kind, message.clone()),
            },
            Self::Decode(s) => Error::Decode(s.clone()),
            Self::Inference(s) => Error::Inference(s.clone()),
            Self::LeaseLost(s) => Error::LeaseLost(s.clone()),
            Self::IdentityRepairPreviewChanged {
                person_id,
                person_name,
            } => Error::IdentityRepairPreviewChanged {
                person_id: person_id.clone(),
                person_name: person_name.clone(),
            },
            Self::Service { code, message } => Error::Service {
                code,
                message: message.clone(),
            },
            Self::Internal(s) => Error::Internal(s.clone()),
        }
    }
}

pub(crate) fn clone_lookup_error(error: &Error) -> StoredError {
    StoredError::from_error(error)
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
}
