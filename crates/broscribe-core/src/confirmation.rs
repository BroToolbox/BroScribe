//! A disclosure and the token that authorizes exactly what it describes.

use serde::Serialize;

use crate::{Error, Result};

pub const CHANGED_CODE: &str = "preview_changed";

#[derive(Clone, Debug)]
pub struct Preview<L, T = String> {
    pub label: L,
    pub token: T,
}

impl<L, T> Preview<L, T> {
    /// Build both outputs from one resolved value. Neither closure should
    /// reread the source of the consequence.
    pub fn from_resolved<R>(
        resolved: &R,
        label: impl FnOnce(&R) -> L,
        token: impl FnOnce(&R) -> Result<T>,
    ) -> Result<Self> {
        Ok(Self {
            label: label(resolved),
            token: token(resolved)?,
        })
    }
}

/// A digest for passing an opaque confirmation between frontends and writers.
pub fn digest(value: &impl Serialize) -> Result<String> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| Error::Internal(format!("encoding a confirmation: {error}")))?;
    Ok(crate::schema::sha256_hex(&bytes))
}

/// Run inside the writer lock, before any effects, with a freshly resolved
/// consequence. The operation must carry forward the value returned here.
pub fn admit<L, T: PartialEq + ?Sized, Token: std::borrow::Borrow<T>>(
    expected: Option<&T>,
    current: impl FnOnce() -> Result<Preview<L, Token>>,
) -> Result<Preview<L, Token>> {
    let current = current()?;
    if expected.is_some_and(|expected| expected != current.token.borrow()) {
        return Err(changed());
    }
    Ok(current)
}

pub fn changed() -> Error {
    Error::Service {
        code: CHANGED_CODE,
        message: "The preview changed. Review it before confirming again.".into(),
    }
}
