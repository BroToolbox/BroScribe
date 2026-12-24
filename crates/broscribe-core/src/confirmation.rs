//! A disclosure and the token that authorizes exactly what it describes.

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

pub const CHANGED_CODE: &str = "preview_changed";

/// Why a library-repair preview is no longer valid when applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepairPreviewReason {
    SearchDestinationChanged,
    FullRebuildNeeded,
    UpgradeBackfillNeeded,
    SavedMeetingsNeedRepair,
    ManualActionsNeedRepair,
    MoreItemsNeedRepair,
    SkippedMeetingReadable,
    ManualActionsChanged,
    MeetingsAndPeopleChanged,
    MeetingsChanged,
    PeopleChanged,
}

impl RepairPreviewReason {
    pub const ALL: [Self; 11] = [
        Self::SearchDestinationChanged,
        Self::FullRebuildNeeded,
        Self::UpgradeBackfillNeeded,
        Self::SavedMeetingsNeedRepair,
        Self::ManualActionsNeedRepair,
        Self::MoreItemsNeedRepair,
        Self::SkippedMeetingReadable,
        Self::ManualActionsChanged,
        Self::MeetingsAndPeopleChanged,
        Self::MeetingsChanged,
        Self::PeopleChanged,
    ];

    pub fn english(self) -> &'static str {
        match self {
            Self::SearchDestinationChanged => {
                "The Search destination for speaker rechecks changed since the preview."
            }
            Self::FullRebuildNeeded => "The search index now needs a full rebuild.",
            Self::UpgradeBackfillNeeded => "The search index now needs an upgrade backfill.",
            Self::SavedMeetingsNeedRepair => "Saved meetings now need index repair.",
            Self::ManualActionsNeedRepair => "Manual actions now need index repair.",
            Self::MoreItemsNeedRepair => {
                "More meetings or people need index repair since the preview."
            }
            Self::SkippedMeetingReadable => "A meeting the preview would skip can now be read.",
            Self::ManualActionsChanged => "Manual actions changed since the preview.",
            Self::MeetingsAndPeopleChanged => "Meeting and person files changed since the preview.",
            Self::MeetingsChanged => "Meeting files changed since the preview.",
            Self::PeopleChanged => "Person files changed since the preview.",
        }
    }
}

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
