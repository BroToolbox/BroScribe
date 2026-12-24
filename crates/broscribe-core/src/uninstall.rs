//! Structured identifiers shared between the uninstall CLI and Settings.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// Known uninstall preview and check steps that Settings localizes by ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UninstallAction {
    DiscoverLogin,
    DiscoverShortcuts,
    InspectProfile,
    CheckProfile,
    Retire,
    Stop,
    Credentials,
    Google,
    Tools,
    Desktop,
    Cache,
    Folder,
    RemoveLibrary,
    App,
    Profile,
    Receipts,
    KeepLock,
    KeepOther,
    KeepDirectory,
    KeepQuarantine,
    ListQuarantine,
    CheckApp,
    Runner,
    CheckUpdate,
    Recording,
    Targets,
    Terminal,
    Installation,
    Helper,
    ReadHelper,
    ReadUpdate,
    Profiles,
    Inventory,
    SecondaryUpdate,
    ValidateApp,
    ValidateCache,
    ValidateData,
    ValidateLibrary,
    ValidateClaims,
    ValidateOptions,
}

impl UninstallAction {
    pub const ALL: [Self; 40] = [
        Self::DiscoverLogin,
        Self::DiscoverShortcuts,
        Self::InspectProfile,
        Self::CheckProfile,
        Self::Retire,
        Self::Stop,
        Self::Credentials,
        Self::Google,
        Self::Tools,
        Self::Desktop,
        Self::Cache,
        Self::Folder,
        Self::RemoveLibrary,
        Self::App,
        Self::Profile,
        Self::Receipts,
        Self::KeepLock,
        Self::KeepOther,
        Self::KeepDirectory,
        Self::KeepQuarantine,
        Self::ListQuarantine,
        Self::CheckApp,
        Self::Runner,
        Self::CheckUpdate,
        Self::Recording,
        Self::Targets,
        Self::Terminal,
        Self::Installation,
        Self::Helper,
        Self::ReadHelper,
        Self::ReadUpdate,
        Self::Profiles,
        Self::Inventory,
        Self::SecondaryUpdate,
        Self::ValidateApp,
        Self::ValidateCache,
        Self::ValidateData,
        Self::ValidateLibrary,
        Self::ValidateClaims,
        Self::ValidateOptions,
    ];

    pub fn english(self) -> &'static str {
        match self {
            Self::DiscoverLogin => "Discover login profiles",
            Self::DiscoverShortcuts => "Discover shortcut profiles",
            Self::InspectProfile => "Inspect profile",
            Self::CheckProfile => "Check profile identity",
            Self::Retire => "Retire claims for removed profiles",
            Self::Stop => "Stop BroScribe Agent and remove its login registration",
            Self::Credentials => "Sign out of integrations and remove BroScribe credentials",
            Self::Google => "Revoke Google access",
            Self::Tools => "Remove AI tool registrations, CLI link and skills",
            Self::Desktop => "Remove desktop registrations and runtime files",
            Self::Cache => "Remove cache",
            Self::Folder => "Remove data folder",
            Self::RemoveLibrary => "Remove library",
            Self::App => "Remove BroScribe app",
            Self::Profile => "Clean up profile files",
            Self::Receipts => "Remove profile Activity receipts",
            Self::KeepLock => "Keep profile admission lock",
            Self::KeepOther => "Keep unrecognized entry",
            Self::KeepDirectory => "Keep nonempty directory",
            Self::KeepQuarantine => "Keep quarantined update staging",
            Self::ListQuarantine => "List quarantined update staging",
            Self::CheckApp => "Check desktop app",
            Self::Runner => "Check for an active update runner",
            Self::CheckUpdate => "Check for an update in progress",
            Self::Recording => "Check for recording and processing work",
            Self::Targets => "Check previewed removal targets",
            Self::Terminal => "Check the terminal's current folder",
            Self::Installation => "Inspect installation and launchers",
            Self::Helper => "Inspect previous after-exit helper",
            Self::ReadHelper => "Read after-exit cleanup details",
            Self::ReadUpdate => "Read current update state",
            Self::Profiles => "Read pending uninstall profiles",
            Self::Inventory => "Read release inventory",
            Self::SecondaryUpdate => "Read secondary update state",
            Self::ValidateApp => "Validate app removal",
            Self::ValidateCache => "Validate cache and runtime removal",
            Self::ValidateData => "Validate data removal",
            Self::ValidateLibrary => "Validate library removal",
            Self::ValidateClaims => "Validate profile claims removal",
            Self::ValidateOptions => "Validate removal selectors",
        }
    }
}

/// Known uninstall step details and safety remedies that Settings localizes by ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UninstallDetail {
    ProfileDone,
    ProfileChanged,
    NoProfile,
    LockNote,
    Foreign,
    Updating,
    AgentUnknown,
    ProtectedProfile,
    ProtectedLibrary,
    ProtectedTarget,
    ProfileOpen,
    ProfileDirectory,
    ProfileConfig,
    NoConfig,
    Active,
    Job,
    Unsaved,
    SavedAudio,
    OrphanAudio,
    MissingHelper,
    JournalLink,
    VerifyAudio,
    VerifyLibrary,
}

impl UninstallDetail {
    pub const ALL: [Self; 23] = [
        Self::ProfileDone,
        Self::ProfileChanged,
        Self::NoProfile,
        Self::LockNote,
        Self::Foreign,
        Self::Updating,
        Self::AgentUnknown,
        Self::ProtectedProfile,
        Self::ProtectedLibrary,
        Self::ProtectedTarget,
        Self::ProfileOpen,
        Self::ProfileDirectory,
        Self::ProfileConfig,
        Self::NoConfig,
        Self::Active,
        Self::Job,
        Self::Unsaved,
        Self::SavedAudio,
        Self::OrphanAudio,
        Self::MissingHelper,
        Self::JournalLink,
        Self::VerifyAudio,
        Self::VerifyLibrary,
    ];

    pub fn needs_path(self) -> bool {
        matches!(
            self,
            Self::SavedAudio
                | Self::OrphanAudio
                | Self::MissingHelper
                | Self::JournalLink
                | Self::VerifyAudio
                | Self::VerifyLibrary
        )
    }

    pub fn english(self, path: Option<&Path>) -> String {
        let p = || path.map(|p| p.display().to_string()).unwrap_or_default();
        match self {
            Self::ProfileDone => "The after-exit helper finished profile cleanup.".into(),
            Self::ProfileChanged => {
                "The recorded profile directory or marker is missing or has changed.".into()
            }
            Self::NoProfile => {
                "No BroScribe profile marker was found. Only credentials are eligible for cleanup."
                    .into()
            }
            Self::LockNote => "Kept to coordinate future profile access.".into(),
            Self::Foreign => "not created by BroScribe".into(),
            Self::Updating => {
                "An update runner is active. Let it finish before uninstalling.".into()
            }
            Self::AgentUnknown => {
                "The BroScribe Agent login registration could not be verified.".into()
            }
            Self::ProtectedProfile => {
                "The profile path contains a protected user location.".into()
            }
            Self::ProtectedLibrary => "Another profile uses this library, or removal overlaps a protected BroScribe or user location.".into(),
            Self::ProtectedTarget => "The removal path overlaps BroScribe data, a library, a cache or a protected user location.".into(),
            Self::ProfileOpen => {
                "Quit the BroScribe window for this profile before uninstalling.".into()
            }
            Self::ProfileDirectory => "The profile path is not a regular directory.".into(),
            Self::ProfileConfig => "The profile configuration is not a regular file.".into(),
            Self::NoConfig => {
                "This folder has no BroScribe configuration or profile files.".into()
            }
            Self::Active => {
                "Recording, processing or update work is active. Let it finish before uninstalling."
                    .into()
            }
            Self::Job => {
                "The library has a running job. Let it finish before uninstalling.".into()
            }
            Self::Unsaved => "This profile holds unsaved or processing recordings. Save them first, or use --remove-data --discard-unsaved to permanently delete those journals.".into(),
            Self::SavedAudio => format!(
                "A saved recording's original audio is kept at {}. Removing BroScribe data would delete it. Move this folder away first, or uninstall without --remove-data to keep it.",
                p()
            ),
            Self::OrphanAudio => format!(
                "Unsaved or processing recordings may remain at {}. Move this folder away, or use --remove-data --discard-unsaved to delete its BroScribe journal files.",
                p()
            ),
            Self::MissingHelper => format!(
                "The helper folder {} is missing. Applying this plan clears the obsolete reference.",
                p()
            ),
            Self::JournalLink => {
                format!("Cannot verify journals at {} because the path is a link.", p())
            }
            Self::VerifyAudio => format!(
                "Cannot verify the recording audio at {}. Move this file away before removing BroScribe data.",
                p()
            ),
            Self::VerifyLibrary => format!(
                "BroScribe could not verify a meeting library at {}. Check the library path before retrying.",
                p()
            ),
        }
    }
}

/// Platform-specific follow-up steps shown after uninstall.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UninstallManualStep {
    ReviewPermissions,
    ReviewLoginItems,
}

impl UninstallManualStep {
    pub const ALL: [Self; 2] = [Self::ReviewPermissions, Self::ReviewLoginItems];

    pub fn english(self) -> &'static str {
        match self {
            Self::ReviewPermissions => {
                "Review BroScribe’s permissions in System Settings › Privacy & Security."
            }
            Self::ReviewLoginItems => {
                "Review BroScribe’s entry in System Settings › General › Login Items & Extensions."
            }
        }
    }
}
