//! The MCP tool catalog (design §11): every tool's subject group, what it
//! does to the user's data, whether it is in Basic, and its token weight;
//! and the `[mcp] tools` selection resolved against it.
//!
//! A tool's weight is the size of its real `tools/list` entry: the bytes of
//! its serialized definition divided by four, rounded up.

use std::collections::BTreeSet;
use std::sync::OnceLock;

use broscribe_core::config::{Config, McpToolsConfig, McpToolsPreset};
use broscribe_core::{Error, Result};
use serde::Serialize;
use serde_json::{Value, json};

use super::Server;

/// The subject groups of Settings › AI tools › Choose tools, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Group {
    Meetings,
    People,
    Actions,
    Summaries,
    Calendars,
    Recording,
    SpeakerReview,
    Editing,
    Library,
    Models,
    Settings,
    System,
}

impl Group {
    pub(crate) const ALL: [Group; 12] = [
        Group::Meetings,
        Group::People,
        Group::Actions,
        Group::Summaries,
        Group::Calendars,
        Group::Recording,
        Group::SpeakerReview,
        Group::Editing,
        Group::Library,
        Group::Models,
        Group::Settings,
        Group::System,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Group::Meetings => "Meetings and transcripts",
            Group::People => "People and voices",
            Group::Actions => "Actions and decisions",
            Group::Summaries => "Summaries and templates",
            Group::Calendars => "Calendars",
            Group::Recording => "Recording and activity",
            Group::SpeakerReview => "Speaker review",
            Group::Editing => "Editing meetings",
            Group::Library => "Library and import",
            Group::Models => "Speech models and AI",
            Group::Settings => "Settings",
            Group::System => "System and diagnostics",
        }
    }
}

/// What a tool does to the user's data; matches its MCP annotations
/// (`reads`: read-only, `deletes`: destructive).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Access {
    Reads,
    Changes,
    Deletes,
}

/// The default set: everyday reads of meetings, people, actions, summaries,
/// calendars and the recording.
pub(crate) const BASIC: [&str; 12] = [
    "search_meetings",
    "get_meeting",
    "get_transcript",
    "search_utterances",
    "list_people",
    "get_person",
    "list_action_items",
    "list_decisions",
    "list_templates",
    "get_template_result",
    "list_upcoming_calendar_events",
    "get_recording_status",
];

/// Above this many tools, some clients use only the first 40 (*verify*).
const MANY_TOOLS: usize = 40;
/// Above this many tools, some model APIs reject the request (*verify*).
const TOO_MANY_TOOLS: usize = 128;

use Access::{Changes, Deletes, Reads};
use Group::{
    Actions, Calendars, Editing, Library, Meetings, Models, People, Recording, Settings,
    SpeakerReview, Summaries, System,
};

/// Every tool of [`Server`]'s router; `catalog_covers_the_router` keeps the
/// two equal.
const CATALOG: &[(&str, Group, Access)] = &[
    // Meetings
    ("export_meeting", Meetings, Reads),
    ("preview_follow_up", Meetings, Reads),
    ("export_meeting_clip", Meetings, Changes),
    ("export_meeting_file", Meetings, Changes),
    ("ask_meeting", Meetings, Reads),
    ("find_transcript", Meetings, Reads),
    ("get_library_filters", Meetings, Reads),
    ("get_live_preview", Meetings, Reads),
    ("get_meeting", Meetings, Reads),
    ("get_meeting_passages", Meetings, Reads),
    ("get_meeting_timeline", Meetings, Reads),
    ("get_transcript", Meetings, Reads),
    ("list_library_meetings", Meetings, Reads),
    ("list_meeting_review_notes", Meetings, Reads),
    ("prepare_meeting_audio", Meetings, Changes),
    ("search_meetings", Meetings, Reads),
    ("search_utterances", Meetings, Reads),
    ("show_meeting_record", Meetings, Reads),
    // People
    ("add_person", People, Changes),
    ("apply_directory_email", People, Changes),
    ("cache_person_photo", People, Changes),
    ("edit_person", People, Changes),
    ("enroll_voice", People, Changes),
    ("export_person_clip", People, Changes),
    ("forget_person", People, Deletes),
    ("forget_voice", People, Deletes),
    ("get_person", People, Reads),
    ("get_speaker_samples", People, Reads),
    ("get_voice_enrollment_status", People, Reads),
    ("get_voice_passage", People, Reads),
    ("import_contacts", People, Changes),
    ("keep_sample_outlier", People, Changes),
    ("list_people", People, Reads),
    ("list_person_samples", People, Reads),
    ("remove_voice_sample", People, Deletes),
    ("search_directory", People, Reads),
    ("search_people", People, Reads),
    ("set_self_person", People, Changes),
    ("undo_person_edit", People, Changes),
    // Actions
    ("add_action_item", Actions, Changes),
    ("delete_action_item", Actions, Deletes),
    ("edit_action", Actions, Changes),
    ("list_action_items", Actions, Reads),
    ("list_decisions", Actions, Reads),
    ("update_action_status", Actions, Changes),
    // Summaries
    ("cancel_generation", Summaries, Changes),
    ("clear_summary_instructions", Summaries, Changes),
    ("create_template", Summaries, Changes),
    ("edit_template", Summaries, Changes),
    ("generation_status", Summaries, Reads),
    ("get_automatic_summaries", Summaries, Reads),
    ("get_summary_instructions", Summaries, Reads),
    ("get_template_definition", Summaries, Reads),
    ("get_template_result", Summaries, Reads),
    ("list_templates", Summaries, Reads),
    ("restore_generation", Summaries, Changes),
    ("search_summaries", Summaries, Reads),
    ("search_templates", Summaries, Reads),
    ("set_automatic_summaries", Summaries, Changes),
    ("set_default_summary_template", Summaries, Changes),
    ("set_summary_instructions", Summaries, Changes),
    ("set_template_automatic", Summaries, Changes),
    // Calendars
    ("cancel_calendar_login", Calendars, Changes),
    ("configure_google_calendar", Calendars, Changes),
    ("connect_system_calendar", Calendars, Changes),
    ("get_calendar_login_attempt", Calendars, Reads),
    ("get_calendar_settings", Calendars, Reads),
    ("get_calendar_status", Calendars, Reads),
    ("list_calendar_accounts", Calendars, Reads),
    ("list_calendars", Calendars, Reads),
    ("list_upcoming_calendar_events", Calendars, Reads),
    ("remove_selected_calendar", Calendars, Changes),
    ("select_calendars", Calendars, Changes),
    ("select_system_calendars", Calendars, Changes),
    ("set_calendar_invitee_suggestions", Calendars, Changes),
    ("sync_calendar_account", Calendars, Changes),
    ("sync_calendars", Calendars, Changes),
    // Recording
    ("answer_recording_prompt", Recording, Changes),
    ("bookmark_recording", Recording, Changes),
    ("check_recording_file", Recording, Changes),
    ("dismiss_failed_job", Recording, Changes),
    ("get_dictation_status", Recording, Reads),
    ("get_queue_status", Recording, Reads),
    ("get_recording_status", Recording, Reads),
    ("list_activity", Recording, Reads),
    ("list_recording_prompts", Recording, Reads),
    ("note_recording", Recording, Changes),
    ("pause_recording", Recording, Changes),
    ("poll_daemon_events", Recording, Reads),
    ("process_recording_now", Recording, Changes),
    ("resume_recording", Recording, Changes),
    ("retry_recording", Recording, Changes),
    ("set_recording_auto_stop", Recording, Changes),
    ("set_recording_language", Recording, Changes),
    ("set_recording_participant", Recording, Changes),
    ("set_recording_title", Recording, Changes),
    ("start_recording", Recording, Changes),
    ("stop_recording", Recording, Changes),
    ("tag_recording", Recording, Changes),
    // SpeakerReview
    ("attribute_live_turn", SpeakerReview, Changes),
    ("dismiss_live_speaker_review", SpeakerReview, Changes),
    ("dismiss_speaker_review", SpeakerReview, Changes),
    ("get_identity_status", SpeakerReview, Reads),
    ("keep_identification", SpeakerReview, Changes),
    ("list_live_speaker_reviews", SpeakerReview, Reads),
    ("list_speaker_reviews", SpeakerReview, Reads),
    ("name_speaker", SpeakerReview, Changes),
    ("people_review", SpeakerReview, Reads),
    ("preview_identity_reresolution", SpeakerReview, Reads),
    ("preview_short_speaker_reviews", SpeakerReview, Reads),
    ("recheck_identifications", SpeakerReview, Reads),
    ("reject_speaker", SpeakerReview, Changes),
    ("reopen_identification", SpeakerReview, Changes),
    ("restore_speaker_review", SpeakerReview, Changes),
    ("speaker_duplicates", SpeakerReview, Reads),
    ("speaker_voice_matches", SpeakerReview, Reads),
    ("unconfirm_speaker", SpeakerReview, Deletes),
    ("undo_live_speaker_name", SpeakerReview, Deletes),
    // Editing
    ("attribute_transcript_lines", Editing, Changes),
    ("check_review_note", Editing, Changes),
    ("edit_meeting_session", Editing, Deletes),
    ("edit_transcript_text", Editing, Changes),
    ("merge_transcript_lines", Editing, Changes),
    ("queue_reprocess_meeting", Editing, Changes),
    ("set_meeting_date", Editing, Changes),
    ("set_meeting_title", Editing, Changes),
    ("split_transcript_line", Editing, Changes),
    ("tag_meeting", Editing, Changes),
    // Library
    ("check_library", Library, Reads),
    ("get_import_handling", Library, Reads),
    ("get_library_disk_usage", Library, Reads),
    ("get_library_folder", Library, Reads),
    ("get_maintenance_status", Library, Reads),
    ("import_recording", Library, Changes),
    ("preview_import", Library, Reads),
    ("preview_index_repair", Library, Reads),
    ("repair_library_index", Library, Changes),
    ("set_import_handling", Library, Changes),
    // Models
    ("check_models", Models, Reads),
    ("configure_model_profile", Models, Changes),
    ("configure_provider", Models, Changes),
    ("disable_provider", Models, Changes),
    ("get_setup_model_check", Models, Reads),
    ("list_models", Models, Reads),
    ("list_provider_models", Models, Reads),
    ("list_providers", Models, Reads),
    ("prefer_provider", Models, Changes),
    ("pull_model", Models, Changes),
    ("set_provider_model", Models, Changes),
    ("test_provider", Models, Changes),
    ("use_model", Models, Changes),
    // Settings
    ("add_words", Settings, Changes),
    ("enable_consent_reminder", Settings, Changes),
    ("get_app_language", Settings, Reads),
    ("get_app_setting", Settings, Reads),
    ("get_consent_reminder", Settings, Reads),
    ("get_default_language", Settings, Reads),
    ("get_microphone_pin", Settings, Reads),
    ("get_notification_settings", Settings, Reads),
    ("get_preferred_languages", Settings, Reads),
    ("get_speaker_grouping", Settings, Reads),
    ("get_speaker_naming", Settings, Reads),
    ("get_text_size", Settings, Reads),
    ("get_theme", Settings, Reads),
    ("get_window_settings", Settings, Reads),
    ("get_word_list", Settings, Reads),
    ("remove_word", Settings, Deletes),
    ("replace_words", Settings, Deletes),
    ("set_app_language", Settings, Changes),
    ("set_app_setting", Settings, Changes),
    ("set_default_language", Settings, Changes),
    ("set_microphone_channel", Settings, Changes),
    ("set_microphone_pin", Settings, Changes),
    ("set_notification_settings", Settings, Changes),
    ("set_preferred_languages", Settings, Changes),
    ("set_speaker_grouping", Settings, Changes),
    ("set_speaker_naming", Settings, Changes),
    ("set_text_size", Settings, Changes),
    ("set_theme", Settings, Changes),
    // System
    ("answer_agent_notice", System, Changes),
    ("check_microphone", System, Changes),
    ("complete_setup_step", System, Changes),
    ("dump_reader_structure", System, Reads),
    ("get_about", System, Reads),
    ("get_agent_tools_status", System, Reads),
    ("get_app_permissions", System, Reads),
    ("get_audio_check_status", System, Reads),
    ("get_daemon_status", System, Reads),
    ("get_detection_status", System, Reads),
    ("get_diagnostics", System, Reads),
    ("get_mcp_status", System, Reads),
    ("get_setup_diagnostics", System, Reads),
    ("get_setup_status", System, Reads),
    ("get_version", System, Reads),
    ("install_daemon", System, Changes),
    ("list_audio_devices", System, Reads),
    ("request_app_permission", System, Changes),
    ("run_audio_check", System, Changes),
    ("set_setup_deferred", System, Changes),
    ("setup_recording_access", System, Changes),
    ("show_app", System, Changes),
    ("start_daemon", System, Changes),
    ("stop_daemon", System, Changes),
    ("try_setup_transcription", System, Changes),
];

/// Tools whose `open_world_hint` is `true` (network or remote directory access).
const OPEN_WORLD: &[&str] = &[
    "cache_person_photo",
    "configure_model_profile",
    "list_calendars",
    "list_provider_models",
    "pull_model",
    "search_directory",
    "sync_calendar_account",
    "sync_calendars",
    "test_provider",
];

/// Tools whose `idempotent_hint` is explicitly `true`.
const IDEMPOTENT: &[&str] = &[
    "dismiss_failed_job",
    "dismiss_speaker_review",
    "get_dictation_status",
    "keep_identification",
    "keep_sample_outlier",
    "name_speaker",
    "remove_word",
    "reopen_identification",
    "restore_speaker_review",
    "set_meeting_date",
    "set_meeting_title",
    "tag_meeting",
    "update_action_status",
];

/// Tools whose `idempotent_hint` is explicitly `false`.
const NON_IDEMPOTENT: &[&str] = &[
    "forget_person",
    "forget_voice",
    "reject_speaker",
    "remove_voice_sample",
    "unconfirm_speaker",
];

/// MCP annotations derived from [`CATALOG`] and the explicit hint lists.
pub(crate) fn annotations(name: &str) -> Option<rmcp::model::ToolAnnotations> {
    let &(_, _, access) = CATALOG.iter().find(|&&(tool, _, _)| tool == name)?;
    let (read_only, destructive) = match access {
        Reads => (
            Some(true),
            (name == "get_dictation_status").then_some(false),
        ),
        Changes => (Some(false), Some(false)),
        Deletes => (Some(false), Some(true)),
    };
    let idempotent = if IDEMPOTENT.contains(&name) {
        Some(true)
    } else if NON_IDEMPOTENT.contains(&name) {
        Some(false)
    } else {
        None
    };
    Some(rmcp::model::ToolAnnotations::from_raw(
        None,
        read_only,
        destructive,
        idempotent,
        Some(OPEN_WORLD.contains(&name)),
    ))
}

/// One catalogued tool with its definition's description and weight.
pub(crate) struct Entry {
    pub name: &'static str,
    pub group: Group,
    pub access: Access,
    pub description: String,
    pub tokens: usize,
}

impl Entry {
    pub(crate) fn in_basic(&self) -> bool {
        BASIC.contains(&self.name)
    }
}

/// The token weight of one `tools/list` entry.
pub(crate) fn tokens(tool: &rmcp::model::Tool) -> usize {
    serde_json::to_vec(tool).map_or(0, |bytes| bytes.len().div_ceil(4))
}

#[cfg(test)]
thread_local! {
    static ENTRIES_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The catalog joined with the router's definitions, in group order. A
/// catalogued name the router lacks is left out, so nothing unrouted is
/// ever offered; a routed tool the catalog lacks is never listed.
pub(crate) fn entries() -> &'static [Entry] {
    #[cfg(test)]
    ENTRIES_CALLS.with(|c| c.set(c.get() + 1));
    static ENTRIES: OnceLock<Vec<Entry>> = OnceLock::new();
    ENTRIES.get_or_init(|| {
        let router = Server::shared_router();
        CATALOG
            .iter()
            .filter_map(|&(name, group, access)| {
                let tool = router.get(name)?;
                Some(Entry {
                    name,
                    group,
                    access,
                    description: tool.description.as_deref().unwrap_or_default().to_owned(),
                    tokens: tokens(tool),
                })
            })
            .collect()
    })
}

fn catalog_item(name: &str) -> Option<(&'static str, Group, Access)> {
    CATALOG.iter().copied().find(|&(tool, _, _)| tool == name)
}

fn preset_contains(preset: McpToolsPreset, name: &str, access: Access) -> bool {
    match preset {
        McpToolsPreset::Basic => BASIC.contains(&name),
        McpToolsPreset::Read => access == Reads,
        McpToolsPreset::All => true,
    }
}

fn preset_tools(preset: McpToolsPreset) -> BTreeSet<&'static str> {
    CATALOG
        .iter()
        .filter(|&&(name, _, access)| preset_contains(preset, name, access))
        .map(|&(name, _, _)| name)
        .collect()
}

/// Whether `[mcp] tools` in `config` enables `name` (ignoring `[mcp] enabled`),
/// without allocating a set or serializing tool schemas.
pub(crate) fn is_enabled(config: &Config, name: &str) -> bool {
    let Some((canonical, _, access)) = catalog_item(name) else {
        return false;
    };
    match config.mcp.tools.as_ref() {
        None => preset_contains(McpToolsPreset::Basic, canonical, access),
        Some(McpToolsConfig::Preset(preset)) => preset_contains(*preset, canonical, access),
        Some(McpToolsConfig::List(names)) => names.iter().any(|saved| saved == canonical),
    }
}

/// Whether a running server serves `name` now (false while MCP is off).
pub(crate) fn is_served(config: &Config, name: &str) -> bool {
    config.mcp_enabled() && is_enabled(config, name)
}

/// `[mcp] tools` resolved against the catalog.
pub(crate) struct Selection {
    /// `basic`, `read`, `all`, or `custom` for an explicit list.
    pub preset: &'static str,
    /// MCP was turned on before tools could be chosen and no choice was
    /// saved since: the set is Basic until the user saves one.
    pub defaulted_from_upgrade: bool,
    pub enabled: BTreeSet<&'static str>,
    /// Saved names this version does not have (ignored).
    pub unknown: Vec<String>,
}

/// The selection `config` saves; Basic when unset.
pub(crate) fn selection(config: &Config) -> Selection {
    let defaulted_from_upgrade = config.mcp.enabled == Some(true) && config.mcp.tools.is_none();
    match config.mcp.tools.as_ref() {
        None => Selection {
            preset: McpToolsPreset::Basic.as_str(),
            defaulted_from_upgrade,
            enabled: preset_tools(McpToolsPreset::Basic),
            unknown: Vec::new(),
        },
        Some(McpToolsConfig::Preset(preset)) => Selection {
            preset: preset.as_str(),
            defaulted_from_upgrade,
            enabled: preset_tools(*preset),
            unknown: Vec::new(),
        },
        Some(McpToolsConfig::List(names)) => {
            let mut enabled = BTreeSet::new();
            let mut unknown = Vec::new();
            for name in names {
                match catalog_item(name) {
                    Some((canonical, _, _)) => {
                        enabled.insert(canonical);
                    }
                    None => unknown.push(name.clone()),
                }
            }
            Selection {
                preset: "custom",
                defaulted_from_upgrade,
                enabled,
                unknown,
            }
        }
    }
}

/// The tools a running server lists and accepts now: none while MCP is off.
pub(crate) fn served(config: &Config) -> BTreeSet<&'static str> {
    if config.mcp_enabled() {
        selection(config).enabled
    } else {
        BTreeSet::new()
    }
}

/// A selection to save: presets as they are, a list checked against the
/// catalog, without duplicates, in name order.
pub(crate) fn validate(spec: McpToolsConfig) -> Result<McpToolsConfig> {
    let McpToolsConfig::List(names) = spec else {
        return Ok(spec);
    };
    let unknown: Vec<&str> = names
        .iter()
        .map(|name| name.trim())
        .filter(|name| catalog_item(name).is_none())
        .collect();
    if !unknown.is_empty() {
        let formatted: Vec<String> = unknown.iter().map(|name| format!("{name:?}")).collect();
        return Err(Error::InvalidInput(format!(
            "unknown MCP tool{} {}; `broscribe mcp tools` lists them",
            if unknown.len() == 1 { "" } else { "s" },
            formatted.join(", ")
        )));
    }
    let names: BTreeSet<String> = names.iter().map(|n| n.trim().to_owned()).collect();
    Ok(McpToolsConfig::List(names.into_iter().collect()))
}

fn total_tokens(enabled: &BTreeSet<&str>) -> usize {
    entries()
        .iter()
        .filter(|e| enabled.contains(e.name))
        .map(|e| e.tokens)
        .sum()
}

/// `tools` in `mcp status` and `agents status`.
pub(crate) fn summary_json(config: &Config) -> Value {
    let selection = selection(config);
    json!({
        "preset": selection.preset,
        "enabled_count": selection.enabled.len(),
        "total_count": entries().len(),
        "tokens": total_tokens(&selection.enabled),
        "defaulted_from_upgrade": selection.defaulted_from_upgrade,
    })
}

/// `mcp tools`: the selection and the whole catalog by group.
pub(crate) fn report_json(config: &Config) -> Value {
    let selection = selection(config);
    let count = selection.enabled.len();
    let mut warnings = Vec::new();
    if count > MANY_TOOLS {
        warnings.push("more_than_40_tools");
    }
    if count > TOO_MANY_TOOLS {
        warnings.push("more_than_128_tools");
    }
    if !selection.unknown.is_empty() {
        warnings.push("unknown_tools_ignored");
    }
    let groups: Vec<Value> = Group::ALL
        .iter()
        .map(|&group| {
            let tools: Vec<Value> = entries()
                .iter()
                .filter(|e| e.group == group)
                .map(|e| {
                    json!({
                        "name": e.name,
                        "description": e.description,
                        "group": group.label(),
                        "access": e.access,
                        "in_basic": e.in_basic(),
                        "enabled": selection.enabled.contains(e.name),
                        "tokens": e.tokens,
                    })
                })
                .collect();
            json!({ "name": group.label(), "tools": tools })
        })
        .collect();
    json!({
        "mcp_enabled": config.mcp_enabled(),
        "preset": selection.preset,
        "defaulted_from_upgrade": selection.defaulted_from_upgrade,
        "enabled_tools": selection.enabled,
        "enabled_count": count,
        "total_count": entries().len(),
        "tokens": total_tokens(&selection.enabled),
        "warnings": warnings,
        "unknown_tools": selection.unknown,
        "groups": groups,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn catalog_covers_the_router() {
        let router = Server::read_tools() + Server::write_tools();
        let routed: BTreeSet<String> = router
            .list_all()
            .into_iter()
            .map(|t| t.name.into_owned())
            .collect();
        let mut catalogued = BTreeMap::new();
        for &(name, group, access) in CATALOG {
            assert!(
                catalogued
                    .insert(name.to_owned(), (group, access))
                    .is_none(),
                "{name} is catalogued twice"
            );
        }
        let names: BTreeSet<String> = catalogued.keys().cloned().collect();
        assert_eq!(
            routed.difference(&names).collect::<Vec<_>>(),
            Vec::<&String>::new(),
            "routed tools missing from the catalog"
        );
        assert_eq!(
            names.difference(&routed).collect::<Vec<_>>(),
            Vec::<&String>::new(),
            "catalogued tools the router lacks"
        );
        assert_eq!(entries().len(), routed.len());
        assert!(!routed.contains("install_agent_tools"));

        for tool in router.list_all() {
            let (_, access) = catalogued[tool.name.as_ref()];
            let hints = tool.annotations.clone().unwrap_or_default();
            let reads = hints.read_only_hint == Some(true);
            let deletes = hints.destructive_hint == Some(true);
            assert_eq!(
                access == Reads,
                reads,
                "{}: access vs read_only_hint",
                tool.name
            );
            assert_eq!(
                access == Deletes,
                deletes,
                "{}: access vs destructive_hint",
                tool.name
            );
            if access == Changes {
                // MCP reads a missing destructive hint as destructive.
                assert_eq!(hints.read_only_hint, Some(false), "{}", tool.name);
                assert_eq!(hints.destructive_hint, Some(false), "{}", tool.name);
            }
        }
        for group in Group::ALL {
            assert!(
                entries().iter().any(|e| e.group == group),
                "{group:?} is empty"
            );
        }
        for (list_name, list) in [
            ("OPEN_WORLD", OPEN_WORLD),
            ("IDEMPOTENT", IDEMPOTENT),
            ("NON_IDEMPOTENT", NON_IDEMPOTENT),
        ] {
            let mut seen = BTreeSet::new();
            for &name in list {
                assert!(
                    catalogued.contains_key(name),
                    "{list_name} names unknown tool {name}"
                );
                assert!(seen.insert(name), "{list_name} lists {name} twice");
            }
        }
        for &name in IDEMPOTENT {
            assert!(
                !NON_IDEMPOTENT.contains(&name),
                "{name} is in both IDEMPOTENT and NON_IDEMPOTENT"
            );
        }
    }

    #[test]
    fn presets_hold_the_expected_tools() {
        let basic = preset_tools(McpToolsPreset::Basic);
        assert_eq!(basic.len(), 12);
        assert_eq!(basic, BASIC.into_iter().collect());
        for name in BASIC {
            let e = entries()
                .iter()
                .find(|e| e.name == name)
                .unwrap_or_else(|| panic!("{name} is not routed"));
            assert_eq!(e.access, Reads, "{name}");
        }
        let read = preset_tools(McpToolsPreset::Read);
        assert!(basic.is_subset(&read));
        for e in entries() {
            assert_eq!(read.contains(e.name), e.access == Reads, "{}", e.name);
        }
        assert_eq!(preset_tools(McpToolsPreset::All).len(), entries().len());
        assert!(entries().iter().all(|e| e.tokens > 0));
    }

    #[test]
    fn selection_defaults_to_basic_and_flags_upgrades() {
        let mut config = Config::default();
        let fresh = selection(&config);
        assert_eq!(fresh.preset, "basic");
        assert!(!fresh.defaulted_from_upgrade);
        assert!(served(&config).is_empty(), "MCP is off by default");

        config.mcp.enabled = Some(true);
        let upgraded = selection(&config);
        assert_eq!(upgraded.enabled.len(), 12);
        assert!(upgraded.defaulted_from_upgrade);
        assert_eq!(served(&config).len(), 12);

        config.mcp.tools = Some(McpToolsConfig::Preset(McpToolsPreset::Basic));
        assert!(!selection(&config).defaulted_from_upgrade);

        config.mcp.tools = Some(McpToolsConfig::List(vec![
            "get_meeting".into(),
            "gone_tool".into(),
        ]));
        let custom = selection(&config);
        assert_eq!(custom.preset, "custom");
        assert_eq!(custom.enabled, BTreeSet::from(["get_meeting"]));
        assert_eq!(custom.unknown, ["gone_tool"]);
        let report = report_json(&config);
        assert_eq!(report["warnings"], json!(["unknown_tools_ignored"]));

        config.mcp.tools = Some(McpToolsConfig::Preset(McpToolsPreset::All));
        let report = report_json(&config);
        assert_eq!(report["preset"], "all");
        assert_eq!(
            report["warnings"],
            json!(["more_than_40_tools", "more_than_128_tools"])
        );
        let groups = report["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 12);
        assert_eq!(groups[0]["name"], "Meetings and transcripts");
        assert_eq!(groups[11]["name"], "System and diagnostics");
    }

    #[test]
    fn validate_rejects_unknown_names_and_normalises_lists() {
        let err = validate(McpToolsConfig::List(vec!["nope".into()])).unwrap_err();
        assert_eq!(err.code(), "invalid_input");
        assert_eq!(
            validate(McpToolsConfig::List(vec![
                "list_people".into(),
                " get_meeting".into(),
                "list_people".into(),
            ]))
            .unwrap(),
            McpToolsConfig::List(vec!["get_meeting".into(), "list_people".into()])
        );
    }

    #[test]
    fn catalog_selection_and_validation_skip_schema_serialization() {
        ENTRIES_CALLS.with(|c| c.set(0));
        let mut config = Config::default();
        for enabled in [None, Some(false), Some(true)] {
            config.mcp.enabled = enabled;
            for tools in [
                None,
                Some(McpToolsConfig::Preset(McpToolsPreset::Basic)),
                Some(McpToolsConfig::Preset(McpToolsPreset::Read)),
                Some(McpToolsConfig::Preset(McpToolsPreset::All)),
                Some(McpToolsConfig::List(vec![
                    "get_meeting".into(),
                    "gone_tool".into(),
                    "get_meeting".into(),
                ])),
            ] {
                config.mcp.tools = tools;
                let selected = selection(&config);
                let live = served(&config);
                for &(name, _, _) in CATALOG {
                    assert_eq!(
                        is_enabled(&config, name),
                        selected.enabled.contains(name),
                        "{name}"
                    );
                    assert_eq!(is_served(&config, name), live.contains(name), "{name}");
                }
                assert!(!is_enabled(&config, "gone_tool"));
                assert!(!is_served(&config, "gone_tool"));
                assert!(!is_enabled(&config, "not_a_real_tool"));
                assert!(!is_served(&config, "not_a_real_tool"));
            }
        }
        let _ = validate(McpToolsConfig::List(vec!["get_meeting".into()])).unwrap();
        assert_eq!(
            ENTRIES_CALLS.with(|c| c.get()),
            0,
            "selection, served, is_enabled, is_served, and validate must not trigger entries() schema serialization"
        );
    }
}
