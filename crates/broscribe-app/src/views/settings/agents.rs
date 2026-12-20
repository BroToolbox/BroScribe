//! AI tools section for Settings and Setup: BroScribe skill, MCP access, and `Choose tools`.
//!
//! Every action runs `broscribe` off the UI thread (`agents status|install|uninstall`,
//! `mcp enable|disable|register|unregister`, `mcp tools show|set --spec-stdin`).
//! Only one change runs at a time. Show the last confirmed selection until
//! the CLI returns the saved report, including the actual token counts.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::LazyLock;

use broscribe_core::config::{McpToolsConfig, McpToolsPreset as SavedPreset};
use broscribe_platform::{HostPlatform, shell::cli_arg_quote};
use broscribe_platform_native::NativePlatform;
use chrono::{DateTime, FixedOffset, Utc};
use gpui::component::button::ButtonVariants as _;
use gpui::component::input::InputState;
use gpui::component::{ActiveTheme as _, Disableable as _, Sizable as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, ClipboardItem, Context, Entity, FocusHandle, InteractiveElement as _,
    IntoElement, KeyDownEvent, ParentElement as _, Render, Role, SharedString, Styled as _,
    Subscription, Window, div, rems,
};
use serde_json::{Value, json};

use crate::i18n::{self, Key, Locale, PluralKey};
use crate::jobs::{ChildKind, CliError, failure_text};
use crate::state::AppState;
use crate::ui::format::{integer_in, local_date_time_in, token_count_in};
use crate::ui::icons;
use crate::ui::kit::{self, BadgeTone, Button, Checkbox, ChoiceGroup, Input, StatusKind, Switch};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{Spoken as _, heading, text_line};

use super::render::{settings_card, settings_card_row, settings_section, switch_setting};
use super::{args, muted, reload_config};

const AGENTS_TOML: &str = include_str!("../../../../broscribe-cli/assets/agents.toml");
const TOOLS_PRESET_CONTROL: &str = "mcp-tools";

const TARGET_AGENTS: &str = "agents";
const AGENT_GEMINI: &str = "gemini";

const ITEM_LINK: &str = "link";
const ITEM_SKILL_SETTING: &str = "setting:skill_enabled";
const SKILL_ITEM_PREFIX: &str = "skill:";

const LINK_OURS: &str = "ours";
const LINK_OTHER: &str = "other";
const LINK_UNSUPPORTED: &str = "unsupported";

const SKILL_CURRENT: &str = "current";
const SKILL_OUTDATED: &str = "outdated";
const SKILL_FOREIGN: &str = "foreign";
const SKILL_MISSING: &str = "missing";

const LAYOUT_LINK: &str = "link";
const LAYOUT_COPY: &str = "copy";

const WARN_40: &str = "more_than_40_tools";
const WARN_128: &str = "more_than_128_tools";

const ERR_ALREADY_EXISTS: &str = "already_exists";
const ERR_NOT_FOUND: &str = "not_found";
const ERR_AGENT_COMMAND_FAILED: &str = "agent_command_failed";
const ERR_TOOLS_CHANGED: &str = "mcp_tools_changed";
const ACTION_ENABLE: &str = "enable";
const ACTION_DISABLE: &str = "disable";
const ACTION_REGISTER: &str = "register";
const ACTION_UNREGISTER: &str = "unregister";
const TIMED_OUT_NEEDLE: &str = "timed out";
const SKIPPED_UNSUPPORTED: &str = "unsupported";

struct RegistryAgent {
    id: &'static str,
    name: &'static str,
    has_mcp_add: bool,
}

static AGENT_REGISTRY: LazyLock<Vec<RegistryAgent>> = LazyLock::new(parse_agent_registry);

fn parse_agent_registry() -> Vec<RegistryAgent> {
    let quoted = |line: &'static str, key: &str| -> Option<&'static str> {
        line.strip_prefix(key)?
            .trim_start()
            .strip_prefix('=')?
            .trim()
            .strip_prefix('"')?
            .strip_suffix('"')
    };
    let mut entries = Vec::new();
    let mut current_id: Option<&'static str> = None;
    let mut current_name: Option<&'static str> = None;
    let mut current_mcp = false;

    let flush = |entries: &mut Vec<RegistryAgent>,
                 id: &mut Option<&'static str>,
                 name: &mut Option<&'static str>,
                 mcp: &mut bool| {
        if let (Some(id_val), Some(name_val)) = (id.take(), name.take()) {
            entries.push(RegistryAgent {
                id: id_val,
                name: name_val,
                has_mcp_add: *mcp,
            });
        } else {
            *id = None;
            *name = None;
        }
        *mcp = false;
    };

    for line in AGENTS_TOML.lines().map(str::trim) {
        if line == "[[agent]]" {
            flush(
                &mut entries,
                &mut current_id,
                &mut current_name,
                &mut current_mcp,
            );
        } else if let Some(id) = quoted(line, "id") {
            current_id = Some(id);
        } else if let Some(name) = quoted(line, "name") {
            current_name = Some(name);
        } else if line.starts_with("mcp_add") && line.contains('=') {
            current_mcp = true;
        }
    }
    flush(
        &mut entries,
        &mut current_id,
        &mut current_name,
        &mut current_mcp,
    );
    entries
}

fn registry_name(id: &str) -> Option<&'static str> {
    AGENT_REGISTRY
        .iter()
        .find(|entry| entry.id == id)
        .map(|entry| entry.name)
}

fn mcp_capable_agent_ids() -> Vec<&'static str> {
    AGENT_REGISTRY
        .iter()
        .filter(|entry| entry.has_mcp_add)
        .map(|entry| entry.id)
        .collect()
}

fn tool_name(id: &str) -> Cow<'static, str> {
    registry_name(id).map_or_else(|| id.to_owned().into(), Cow::Borrowed)
}

fn agent_display_name<'a>(status: &'a AgentsStatus, id: &'a str) -> Cow<'a, str> {
    if let Some(agent) = status
        .agents
        .iter()
        .find(|a| a.name == id && !a.display_name.is_empty())
    {
        return Cow::Borrowed(agent.display_name.as_str());
    }
    tool_name(id)
}

fn is_escape_key(event: &KeyDownEvent) -> bool {
    event.keystroke.key == "escape" && !event.keystroke.modifiers.modified()
}

/// Summary of agent connection state for Settings › Privacy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AiToolsPrivacyState {
    Loading,
    Unknown,
    On,
    CommandAndSkill,
    CommandOnly,
    SkillOnly,
    Off,
}

/// A coding agent detected on this computer (`agents status`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectedAgent {
    pub name: String,
    pub display_name: String,
    pub binary_found: bool,
    pub path: String,
}

/// One skill folder (`agents` or `<agent_id>`) and its reported state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillTarget {
    pub target: String,
    pub path: String,
    /// `"missing"`, `"current"`, `"outdated"`, or `"foreign"`.
    pub state: String,
    /// `"canonical"`, `"link"`, `"copy"`, or `None`.
    pub layout: Option<String>,
}

/// Named preset or explicit list reported by `mcp tools` and `agents status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpToolsPreset {
    Basic,
    Read,
    All,
    Custom,
}

impl McpToolsPreset {
    fn from_wire(raw: &str) -> Self {
        match raw {
            "basic" => Self::Basic,
            "read" => Self::Read,
            "all" => Self::All,
            _ => Self::Custom,
        }
    }

    fn label_key(self) -> Key {
        match self {
            Self::Basic => Key::SettingsAiToolsChoosePresetBasic,
            Self::Read => Key::SettingsAiToolsChoosePresetRead,
            Self::All => Key::SettingsAiToolsChoosePresetAll,
            Self::Custom => Key::SettingsAiToolsChoosePresetCustom,
        }
    }
}

/// Effect level of one MCP tool in the catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpToolAccess {
    Reads,
    Changes,
    Deletes,
}

impl McpToolAccess {
    fn from_wire(raw: &str) -> Self {
        match raw {
            "changes" => Self::Changes,
            "deletes" => Self::Deletes,
            _ => Self::Reads,
        }
    }

    fn badge_tone(self) -> BadgeTone {
        match self {
            Self::Reads => BadgeTone::Quiet,
            Self::Changes => BadgeTone::Attention,
            Self::Deletes => BadgeTone::Failed,
        }
    }

    fn label_key(self) -> Key {
        match self {
            Self::Reads => Key::SettingsAiToolsChooseAccessReads,
            Self::Changes => Key::SettingsAiToolsChooseAccessChanges,
            Self::Deletes => Key::SettingsAiToolsChooseAccessDeletes,
        }
    }
}

/// Compact summary of `[mcp] tools` carried inside `agents status`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpToolsSummary {
    pub preset: McpToolsPreset,
    pub enabled_count: usize,
    pub total_count: usize,
    pub tokens: usize,
    pub defaulted_from_upgrade: bool,
}

/// Single MCP tool entry inside [`McpToolGroup`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpToolEntry {
    pub name: String,
    pub description: String,
    pub group: String,
    pub access: McpToolAccess,
    pub in_basic: bool,
    pub enabled: bool,
    pub tokens: usize,
}

/// Ordered subject group inside [`McpToolsReport`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpToolGroup {
    pub name: String,
    pub tools: Vec<McpToolEntry>,
}

/// Full report from `broscribe mcp tools [show|set]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpToolsReport {
    pub mcp_enabled: bool,
    pub preset: McpToolsPreset,
    pub defaulted_from_upgrade: bool,
    pub enabled_tools: Vec<String>,
    pub enabled_count: usize,
    pub total_count: usize,
    pub tokens: usize,
    pub warnings: Vec<String>,
    pub unknown_tools: Vec<String>,
    pub groups: Vec<McpToolGroup>,
}

/// Outcome recorded for one agent in `mcp.last` or `mcp enable|disable`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpRegistrationAgent {
    pub name: String,
    pub ok: bool,
    pub error: Option<String>,
    pub action: Option<String>,
}

/// Latest MCP registration snapshot reported by the CLI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpLastRegistration {
    pub action: String,
    pub at: DateTime<FixedOffset>,
    pub agents: Vec<McpRegistrationAgent>,
}

/// MCP access section of [`AgentsStatus`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpState {
    pub enabled: bool,
    pub tools: Option<McpToolsSummary>,
    pub last: Option<McpLastRegistration>,
}

/// Parsed snapshot from `broscribe agents status`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentsStatus {
    pub cli: String,
    pub link_path: String,
    /// `"missing"`, `"ours"`, `"other"`, or `"unsupported"`.
    pub link_state: String,
    pub agents: Vec<DetectedAgent>,
    pub skills: Vec<SkillTarget>,
    pub skill_enabled: bool,
    pub mcp: McpState,
}

/// Per-item outcome returned by `broscribe agents install|uninstall`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemResult {
    pub item: String,
    pub path: String,
    pub ok: bool,
    pub error: Option<String>,
    pub error_code: Option<String>,
    pub skipped: Option<String>,
}

/// Active CLI mutation in [`AgentsView`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentsAction {
    Install,
    Uninstall,
    EnableMcp,
    DisableMcp,
    RegisterAgent(String),
    UnregisterAgent(String),
}

impl AgentsAction {
    fn cli_args(&self) -> Vec<std::ffi::OsString> {
        match self {
            Self::Install => args(["agents", "install"]),
            Self::Uninstall => args(["agents", "uninstall"]),
            Self::EnableMcp => args(["mcp", ACTION_ENABLE]),
            Self::DisableMcp => args(["mcp", ACTION_DISABLE]),
            Self::RegisterAgent(agent) => args(["mcp", "register", agent.as_str()]),
            Self::UnregisterAgent(agent) => args(["mcp", "unregister", agent.as_str()]),
        }
    }

    fn is_skill_action(&self) -> bool {
        matches!(self, Self::Install | Self::Uninstall)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AiToolsSubview {
    Main,
    ChooseTools,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CopiedKind {
    Command,
    Json,
}

/// Keep failures in their original form until the view knows the current language.
#[derive(Debug)]
pub enum AccessFailure {
    Command(CliError),
    Unexpected,
}

impl AccessFailure {
    fn text_in(&self, locale: Locale, action: Key) -> String {
        let cause = match self {
            Self::Command(error) if error.code == ERR_TOOLS_CHANGED => {
                i18n::t_in(locale, Key::SettingsAiToolsChooseChanged).to_owned()
            }
            Self::Command(error) => error.user_text_in(locale),
            Self::Unexpected => i18n::t_in(locale, Key::CommonUnexpectedAnswer).to_owned(),
        };
        failure_text(i18n::t_in(locale, action), &cause, "")
    }
}

/// Safe localized guidance for vendor MCP failures without echoing raw stdout or stderr.
fn registration_guidance_in(locale: Locale, cause: &str) -> String {
    let detail = if cause.contains(TIMED_OUT_NEEDLE) {
        i18n::t_in(locale, Key::SettingsAiToolsTimedOut)
    } else {
        ""
    };
    failure_text(
        "",
        detail,
        i18n::t_in(locale, Key::SettingsAiToolsCheckTool),
    )
}

fn mcp_agent_error_text(
    locale: Locale,
    status: Option<&AgentsStatus>,
    agent: &str,
    error: &CliError,
    headline_key: Key,
) -> String {
    let name = status
        .map(|s| agent_display_name(s, agent))
        .unwrap_or_else(|| tool_name(agent));
    let headline = i18n::fmt_in(locale, headline_key, &[("agent", name.as_ref())]);
    if error.code == ERR_NOT_FOUND {
        return failure_text(
            &headline,
            &i18n::fmt_in(
                locale,
                Key::SettingsAiToolsMcpAgentNotFoundCause,
                &[("agent", name.as_ref())],
            ),
            "",
        );
    }
    if error.code == ERR_AGENT_COMMAND_FAILED {
        let detail = if error.timed_out() {
            i18n::t_in(locale, Key::SettingsAiToolsTimedOut)
        } else {
            ""
        };
        return failure_text(
            &headline,
            detail,
            i18n::t_in(locale, Key::SettingsAiToolsCheckTool),
        );
    }
    failure_text(&headline, &error.user_text_in(locale), "")
}

#[derive(Debug)]
enum SkillNotice {
    ChangeFailed(AccessFailure),
    ItemFailed {
        item: String,
        cause: String,
        error_code: Option<String>,
    },
}

#[derive(Debug)]
enum McpNotice {
    Toggle(AccessFailure),
    Register { agent: String, error: CliError },
    Unregister { agent: String, error: CliError },
}

fn text_or_empty(v: &Value) -> String {
    v.as_str().unwrap_or("").to_owned()
}

fn error_of_agent(v: &Value) -> Option<String> {
    if v["ok"].as_bool() == Some(true) || v["skipped"].is_string() {
        None
    } else {
        Some(text_or_empty(&v["error"]))
    }
}

fn parse_tools_summary_value(v: &Value) -> Option<McpToolsSummary> {
    let tools = v.as_object()?;
    Some(McpToolsSummary {
        preset: tools
            .get("preset")
            .and_then(Value::as_str)
            .map(McpToolsPreset::from_wire)
            .unwrap_or(McpToolsPreset::Basic),
        enabled_count: tools
            .get("enabled_count")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize,
        total_count: tools
            .get("total_count")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize,
        tokens: tools.get("tokens").and_then(Value::as_u64).unwrap_or(0) as usize,
        defaulted_from_upgrade: tools
            .get("defaulted_from_upgrade")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn parse_mcp_agents_array(v: &Value) -> Vec<McpRegistrationAgent> {
    v.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|a| {
                    let name = a["name"].as_str()?;
                    let ok = a["ok"].as_bool().unwrap_or(true);
                    let error = error_of_agent(a);
                    let action = a["action"].as_str().map(str::to_owned);
                    Some(McpRegistrationAgent {
                        name: name.to_owned(),
                        ok,
                        error,
                        action,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_mcp_last(v: &Value) -> Option<McpLastRegistration> {
    let action = v["action"].as_str()?.to_owned();
    let at_raw = v["at"].as_str()?;
    let at = DateTime::parse_from_rfc3339(at_raw).ok()?;
    let agents = parse_mcp_agents_array(&v["agents"]);
    Some(McpLastRegistration { action, at, agents })
}

fn parse_mcp_toggle_last(v: &Value, enabling: bool) -> Option<McpLastRegistration> {
    let at_raw = v["at"].as_str()?;
    let at = DateTime::parse_from_rfc3339(at_raw).ok()?;
    let action = if enabling {
        ACTION_ENABLE
    } else {
        ACTION_DISABLE
    }
    .to_owned();
    let agents = parse_mcp_agents_array(&v["agents"]);
    Some(McpLastRegistration { action, at, agents })
}

/// Parses `broscribe agents status` output.
pub fn parse_status(v: &Value) -> Option<AgentsStatus> {
    let cli = v["cli"].as_object()?;
    let cli_path = cli.get("path")?.as_str()?.to_owned();
    let link = cli.get("link")?.as_object()?;
    let link_path = text_or_empty(link.get("path")?);
    let link_state = link.get("state")?.as_str()?.to_owned();

    let agents = v["agents"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|a| {
                    let id = a["name"].as_str()?;
                    let display = a["display_name"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map_or_else(|| tool_name(id).into_owned(), str::to_owned);
                    Some(DetectedAgent {
                        name: id.to_owned(),
                        display_name: display,
                        binary_found: a["binary_found"].as_bool().unwrap_or(true),
                        path: text_or_empty(&a["path"]),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let skills: Vec<SkillTarget> = v["skills"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|s| {
                    Some(SkillTarget {
                        target: s["target"].as_str()?.to_owned(),
                        path: text_or_empty(&s["path"]),
                        state: s["state"].as_str()?.to_owned(),
                        layout: s["layout"].as_str().map(str::to_owned),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let skill_enabled = v
        .get("skill_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let mcp_val = v.get("mcp");
    let enabled = mcp_val
        .and_then(|m| m["enabled"].as_bool())
        .unwrap_or(false);
    let tools = mcp_val.and_then(|m| parse_tools_summary_value(&m["tools"]));
    let last = mcp_val.and_then(|m| parse_mcp_last(&m["last"]));

    Some(AgentsStatus {
        cli: cli_path,
        link_path,
        link_state,
        agents,
        skills,
        skill_enabled,
        mcp: McpState {
            enabled,
            tools,
            last,
        },
    })
}

/// Parses `broscribe agents install|uninstall` output.
pub fn parse_items(v: &Value) -> (Vec<ItemResult>, Option<AgentsStatus>) {
    let items = v["results"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|r| {
                    let skipped = r["skipped"].as_str().map(str::to_owned);
                    let ok = r["ok"].as_bool()?;
                    let error = if ok || skipped.is_some() {
                        None
                    } else {
                        Some(text_or_empty(&r["error"]))
                    };
                    Some(ItemResult {
                        item: r["item"].as_str()?.to_owned(),
                        path: text_or_empty(&r["path"]),
                        ok,
                        error,
                        error_code: r["error_code"].as_str().map(str::to_owned),
                        skipped,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    (items, parse_status(&v["status"]))
}

/// Parses `broscribe mcp tools [show|set]` output.
pub fn parse_tools_report(v: &Value) -> Option<McpToolsReport> {
    let obj = v.as_object()?;
    let groups = obj
        .get("groups")?
        .as_array()?
        .iter()
        .filter_map(|group| {
            let g_name = group["name"].as_str()?.to_owned();
            let tools = group["tools"]
                .as_array()?
                .iter()
                .filter_map(|tool| {
                    Some(McpToolEntry {
                        name: tool["name"].as_str()?.to_owned(),
                        description: text_or_empty(&tool["description"]),
                        group: tool["group"].as_str().unwrap_or(&g_name).to_owned(),
                        access: tool["access"]
                            .as_str()
                            .map(McpToolAccess::from_wire)
                            .unwrap_or(McpToolAccess::Reads),
                        in_basic: tool["in_basic"].as_bool().unwrap_or(false),
                        enabled: tool["enabled"].as_bool().unwrap_or(false),
                        tokens: tool["tokens"].as_u64().unwrap_or(0) as usize,
                    })
                })
                .collect();
            Some(McpToolGroup {
                name: g_name,
                tools,
            })
        })
        .collect();

    let enabled_tools = obj
        .get("enabled_tools")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let warnings = obj
        .get("warnings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let unknown_tools = obj
        .get("unknown_tools")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    Some(McpToolsReport {
        mcp_enabled: obj
            .get("mcp_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        preset: obj
            .get("preset")
            .and_then(Value::as_str)
            .map(McpToolsPreset::from_wire)
            .unwrap_or(McpToolsPreset::Basic),
        defaulted_from_upgrade: obj
            .get("defaulted_from_upgrade")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        enabled_tools,
        enabled_count: obj
            .get("enabled_count")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize,
        total_count: obj.get("total_count").and_then(Value::as_u64).unwrap_or(0) as usize,
        tokens: obj.get("tokens").and_then(Value::as_u64).unwrap_or(0) as usize,
        warnings,
        unknown_tools,
        groups,
    })
}

fn parse_single_agent_registration(
    v: &Value,
) -> Option<(String, String, bool, DateTime<FixedOffset>)> {
    let agent = v["agent"].as_str()?.to_owned();
    let action = v["action"].as_str()?.to_owned();
    let ok = v["ok"].as_bool().unwrap_or(true);
    let at_raw = v["at"].as_str()?;
    let at = DateTime::parse_from_rfc3339(at_raw).ok()?;
    Some((agent, action, ok, at))
}

fn merge_registration_update(
    existing: Option<&McpLastRegistration>,
    agent_id: &str,
    action: &str,
    ok: bool,
    error: Option<String>,
    at: DateTime<FixedOffset>,
) -> McpLastRegistration {
    let mut agents = existing.map(|last| last.agents.clone()).unwrap_or_default();
    let updated = McpRegistrationAgent {
        name: agent_id.to_owned(),
        ok,
        error,
        action: Some(action.to_owned()),
    };
    if let Some(slot) = agents.iter_mut().find(|a| a.name == agent_id) {
        *slot = updated;
    } else {
        agents.push(updated);
    }
    McpLastRegistration {
        // Bulk results omit each agent’s action and inherit the original operation.
        action: existing.map_or(action, |last| &last.action).to_owned(),
        at,
        agents,
    }
}

fn mcp_tools_show_args() -> Vec<std::ffi::OsString> {
    args(["mcp", "tools", "show"])
}

fn mcp_tools_set_args() -> Vec<std::ffi::OsString> {
    args(["mcp", "tools", "set", "--spec-stdin"])
}

fn agents_status_args() -> Vec<std::ffi::OsString> {
    args(["agents", "status"])
}

fn mcp_last_action(status: &AgentsStatus) -> &str {
    status
        .mcp
        .last
        .as_ref()
        .map(|l| l.action.as_str())
        .unwrap_or(ACTION_DISABLE)
}

fn mcp_agent_selector(agent_id: &str) -> String {
    format!("mcp-agent-{agent_id}")
}

fn mcp_json(cli_path: &str) -> String {
    serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "broscribe": {
                "command": cli_path,
                "args": ["mcp"],
            }
        }
    }))
    .unwrap_or_default()
}

fn mcp_command(cli_path: &str, host: HostPlatform) -> String {
    let powershell = host == HostPlatform::Windows;
    let cli = cli_arg_quote(cli_path, powershell);
    // PowerShell treats a quoted executable as a string without its call operator.
    let invoke = if powershell && cli.starts_with('\'') {
        "& "
    } else {
        ""
    };
    format!("{invoke}{cli} mcp")
}

fn mcp_group_title_key(group_name: &str) -> Option<Key> {
    match group_name {
        "Meetings and transcripts" => Some(Key::SettingsAiToolsGroupMeetings),
        "People and voices" => Some(Key::SettingsAiToolsGroupPeople),
        "Actions and decisions" => Some(Key::SettingsAiToolsGroupActions),
        "Summaries and templates" => Some(Key::SettingsAiToolsGroupSummaries),
        "Calendars" => Some(Key::SettingsAiToolsGroupCalendars),
        "Recording and activity" => Some(Key::SettingsAiToolsGroupRecording),
        "Speaker review" => Some(Key::SettingsAiToolsGroupReview),
        "Editing meetings" => Some(Key::SettingsAiToolsGroupEditing),
        "Library and import" => Some(Key::SettingsAiToolsGroupLibrary),
        "Speech models and AI" => Some(Key::SettingsAiToolsGroupModels),
        "Settings" => Some(Key::SettingsAiToolsGroupSettings),
        "System and diagnostics" => Some(Key::SettingsAiToolsGroupSystem),
        _ => None,
    }
}

fn show_legacy_gemini(status: &AgentsStatus) -> bool {
    status.agents.iter().any(|a| a.name == AGENT_GEMINI)
        || status
            .skills
            .iter()
            .any(|s| s.target == AGENT_GEMINI && s.state != SKILL_MISSING)
        || status
            .mcp
            .last
            .as_ref()
            .is_some_and(|l| l.agents.iter().any(|a| a.name == AGENT_GEMINI))
}

fn visible_mcp_agents(status: &AgentsStatus) -> Vec<&'static str> {
    mcp_capable_agent_ids()
        .into_iter()
        .filter(|id| *id != AGENT_GEMINI || show_legacy_gemini(status))
        .collect()
}

fn registration_is_active(reg: Option<&McpRegistrationAgent>, fallback_action: &str) -> bool {
    reg.is_some_and(|entry| {
        if !entry.ok {
            return false;
        }
        let effective = entry.action.as_deref().unwrap_or(fallback_action);
        matches!(effective, ACTION_ENABLE | ACTION_REGISTER)
    })
}

fn any_skill_installed(status: &AgentsStatus) -> bool {
    status
        .skills
        .iter()
        .any(|s| matches!(s.state.as_str(), SKILL_CURRENT | SKILL_OUTDATED))
}

fn skill_needs_update(status: &AgentsStatus) -> bool {
    status.skills.iter().any(|s| s.state == SKILL_OUTDATED)
}

fn skill_switch_on(status: &AgentsStatus) -> bool {
    // Uninstall can fail to save the opt-out or to remove individual items.
    // In either case the next switch action must retry uninstall.
    status.skill_enabled || any_skill_installed(status) || status.link_state == LINK_OURS
}

fn foreign_item(status: &AgentsStatus, item: &str) -> bool {
    if item == ITEM_LINK {
        return status.link_state == LINK_OTHER;
    }
    item.strip_prefix(SKILL_ITEM_PREFIX).is_some_and(|target| {
        status
            .skills
            .iter()
            .any(|skill| skill.target == target && skill.state == SKILL_FOREIGN)
    })
}

fn skill_ready_agent_names(status: &AgentsStatus) -> Vec<String> {
    let mut names = Vec::new();
    let show_gemini = show_legacy_gemini(status);
    let canonical_current = status
        .skills
        .iter()
        .any(|s| s.target == TARGET_AGENTS && s.state == SKILL_CURRENT);

    for agent in &status.agents {
        if agent.name == AGENT_GEMINI && !show_gemini {
            continue;
        }
        let target_state = status
            .skills
            .iter()
            .find(|s| s.target == agent.name)
            .map(|s| s.state.as_str());
        if target_state == Some(SKILL_CURRENT) || (target_state.is_none() && canonical_current) {
            names.push(agent.display_name.clone());
        }
    }
    names
}

enum DetailsRowKind<'a> {
    OwnSkill(&'a SkillTarget),
    CanonicalReader { canonical_state: Option<&'a str> },
}

fn collect_details_agents<'a>(
    status: &'a AgentsStatus,
) -> Vec<(&'a str, bool, DetailsRowKind<'a>)> {
    let mut rows = Vec::new();
    let mut seen = BTreeSet::new();
    let show_gemini = show_legacy_gemini(status);
    let canonical_state = status
        .skills
        .iter()
        .find(|s| s.target == TARGET_AGENTS)
        .map(|s| s.state.as_str());

    for skill in &status.skills {
        if skill.target == TARGET_AGENTS || (skill.target == AGENT_GEMINI && !show_gemini) {
            continue;
        }
        let detected = status.agents.iter().any(|a| a.name == skill.target);
        if seen.insert(skill.target.as_str()) {
            rows.push((
                skill.target.as_str(),
                detected,
                DetailsRowKind::OwnSkill(skill),
            ));
        }
    }

    for agent in &status.agents {
        if agent.name == AGENT_GEMINI && !show_gemini {
            continue;
        }
        if seen.insert(agent.name.as_str()) {
            rows.push((
                agent.name.as_str(),
                true,
                DetailsRowKind::CanonicalReader { canonical_state },
            ));
        }
    }

    rows
}

impl McpToolsReport {
    fn to_summary(&self) -> McpToolsSummary {
        McpToolsSummary {
            preset: self.preset,
            enabled_count: self.enabled_count,
            total_count: self.total_count,
            tokens: self.tokens,
            defaulted_from_upgrade: self.defaulted_from_upgrade,
        }
    }
}

fn has_warning(report: &McpToolsReport, flag: &str) -> bool {
    report.warnings.iter().any(|w| w == flag)
}

/// Interactive view for the AI tools Settings pane and Setup Assistant step.
pub struct AgentsView {
    state: Entity<AppState>,
    in_setup: bool,
    status: Option<Result<AgentsStatus, AccessFailure>>,
    status_generation: u64,
    status_loading: bool,
    reload_pending: bool,
    running: Option<AgentsAction>,
    skill_notice: Option<SkillNotice>,
    mcp_notice: Option<McpNotice>,
    unsaved_registration: Option<(bool, McpLastRegistration)>,
    skill_details_open: bool,
    other_open: bool,
    copied: Option<CopiedKind>,
    subview: AiToolsSubview,

    // `Choose tools` inline sub-screen state.
    tools_report: Option<McpToolsReport>,
    tools_loading: bool,
    tools_load_error: Option<AccessFailure>,
    tools_load_generation: u64,
    tools_saving: bool,
    tools_save_error: Option<AccessFailure>,
    expanded_groups: BTreeSet<String>,
    expanded_initialized: bool,
    tools_search: Option<Entity<InputState>>,
    tools_search_locale: Option<Locale>,
    clear_tools_search_on_open: bool,
    _tools_search_sub: Option<Subscription>,
    view_focus: Option<FocusHandle>,
    choose_tools_focus: Option<FocusHandle>,
    tools_back_focus: Option<FocusHandle>,
}

impl AgentsView {
    /// Creates an AI tools view bound to `state`. Call [`AgentsView::reload`] when shown.
    pub fn new(state: Entity<AppState>) -> Self {
        Self {
            state,
            in_setup: false,
            status: None,
            status_generation: 0,
            status_loading: false,
            reload_pending: false,
            running: None,
            skill_notice: None,
            mcp_notice: None,
            unsaved_registration: None,
            skill_details_open: false,
            other_open: false,
            copied: None,
            subview: AiToolsSubview::Main,
            tools_report: None,
            tools_loading: false,
            tools_load_error: None,
            tools_load_generation: 0,
            tools_saving: false,
            tools_save_error: None,
            expanded_groups: BTreeSet::new(),
            expanded_initialized: false,
            tools_search: None,
            tools_search_locale: None,
            clear_tools_search_on_open: false,
            _tools_search_sub: None,
            view_focus: None,
            choose_tools_focus: None,
            tools_back_focus: None,
        }
    }

    /// Configures compact copy for the Setup Assistant step.
    pub(crate) fn in_setup(mut self) -> Self {
        self.in_setup = true;
        self
    }

    /// Starts or refreshes the `agents status` read without blanking existing controls.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        if self.running.is_some() || self.tools_saving {
            self.reload_pending = true;
            return;
        }
        self.reload_pending = false;
        self.status_generation += 1;
        let generation = self.status_generation;
        if self.status.as_ref().is_some_and(Result::is_err) {
            self.status = None;
        }
        if self.is_choosing_tools() {
            self.load_tools_picker(cx);
        }
        cx.notify();
        self.spawn_status_fetch(generation, cx);
    }

    /// Returns to the main `AI tools` screen when leaving Settings › AI tools.
    pub fn reset_subview(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        if self.subview != AiToolsSubview::Main {
            self.subview = AiToolsSubview::Main;
            self.tools_load_generation += 1;
            self.tools_loading = false;
            self.tools_load_error = None;
            self.clear_tools_search_on_open = true;
            changed = true;
        }
        if self.copied.take().is_some() {
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    /// Latest `agents status` snapshot.
    pub fn status(&self) -> Option<&Result<AgentsStatus, AccessFailure>> {
        self.status.as_ref()
    }

    /// Active CLI operation, if any.
    pub fn running(&self) -> Option<AgentsAction> {
        self.running.clone()
    }

    /// Whether the controls accept input.
    pub fn controls_enabled(&self) -> bool {
        self.running.is_none() && !self.tools_saving && !self.status_loading && !self.tools_loading
    }

    /// Whether the inline `Choose tools` sub-screen is currently shown.
    pub fn is_choosing_tools(&self) -> bool {
        self.subview == AiToolsSubview::ChooseTools
    }

    /// `agents install`: installs the Terminal command link and shared BroScribe skill.
    pub fn install(&mut self, cx: &mut Context<Self>) {
        self.run_action(AgentsAction::Install, cx);
    }

    /// `agents uninstall`: removes only what BroScribe manages.
    pub fn uninstall(&mut self, cx: &mut Context<Self>) {
        self.run_action(AgentsAction::Uninstall, cx);
    }

    /// Enables or disables MCP access if different from the current status.
    pub fn set_mcp(&mut self, on: bool, cx: &mut Context<Self>) {
        if self
            .status
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .is_none_or(|s| s.mcp.enabled == on)
        {
            return;
        }
        let action = if on {
            AgentsAction::EnableMcp
        } else {
            AgentsAction::DisableMcp
        };
        self.run_action(action, cx);
    }

    /// Summarises whether local AI tools (MCP and/or the command + skill) are enabled for Privacy.
    pub(crate) fn privacy_summary(&self) -> AiToolsPrivacyState {
        if self.status_loading || self.running.is_some() {
            return AiToolsPrivacyState::Loading;
        }
        match &self.status {
            None => AiToolsPrivacyState::Loading,
            Some(Err(_)) => AiToolsPrivacyState::Unknown,
            Some(Ok(status)) => {
                if status.mcp.enabled {
                    return AiToolsPrivacyState::On;
                }
                let has_link = status.link_state == LINK_OURS;
                let has_skill = any_skill_installed(status);
                match (has_link, has_skill) {
                    (true, true) => AiToolsPrivacyState::CommandAndSkill,
                    (true, false) => AiToolsPrivacyState::CommandOnly,
                    (false, true) => AiToolsPrivacyState::SkillOnly,
                    (false, false) => AiToolsPrivacyState::Off,
                }
            }
        }
    }

    fn cli_path(&self, cx: &App) -> String {
        match &self.status {
            Some(Ok(s)) if !s.cli.is_empty() => s.cli.clone(),
            _ => self.state.read(cx).cli().cli().display().to_string(),
        }
    }

    fn accept_status(&mut self, mut status: AgentsStatus) {
        // A failed write leaves a stale report on disk. Keep retries available until
        // a newer operation or a change to the access flag supersedes our result.
        if let Some((enabled, local)) = &self.unsaved_registration {
            if status.mcp.enabled == *enabled
                && status
                    .mcp
                    .last
                    .as_ref()
                    .is_none_or(|saved| saved.at <= local.at)
            {
                status.mcp.last = Some(local.clone());
            } else {
                self.unsaved_registration = None;
            }
        }
        self.status = Some(Ok(status));
    }

    fn spawn_status_fetch(&mut self, generation: u64, cx: &mut Context<Self>) {
        self.status_loading = true;
        let task = self
            .state
            .read(cx)
            .run_cli(agents_status_args(), ChildKind::Command, cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.status_generation != generation {
                    return;
                }
                this.status_loading = false;
                match result
                    .map_err(AccessFailure::Command)
                    .and_then(|v| parse_status(&v).ok_or(AccessFailure::Unexpected))
                {
                    Ok(status) => this.accept_status(status),
                    Err(error) => this.status = Some(Err(error)),
                }
                if this.is_choosing_tools() && matches!(&this.status, Some(Ok(s)) if !s.mcp.enabled)
                {
                    this.reset_subview(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_skill(&mut self, enable: bool, cx: &mut Context<Self>) {
        let action = if enable {
            AgentsAction::Install
        } else {
            AgentsAction::Uninstall
        };
        self.run_action(action, cx);
    }

    fn toggle_mcp(&mut self, enable: bool, cx: &mut Context<Self>) {
        let action = if enable {
            AgentsAction::EnableMcp
        } else {
            AgentsAction::DisableMcp
        };
        self.run_action(action, cx);
    }

    fn toggle_agent_registration(&mut self, agent: String, register: bool, cx: &mut Context<Self>) {
        let action = if register {
            AgentsAction::RegisterAgent(agent)
        } else {
            AgentsAction::UnregisterAgent(agent)
        };
        self.run_action(action, cx);
    }

    fn run_action(&mut self, action: AgentsAction, cx: &mut Context<Self>) {
        if !self.controls_enabled() {
            return;
        }
        if action.is_skill_action() {
            self.skill_notice = None;
        } else {
            self.mcp_notice = None;
        }
        self.copied = None;
        self.running = Some(action.clone());
        cx.notify();

        let state = self.state.clone();
        let task = self
            .state
            .read(cx)
            .run_cli(action.cli_args(), ChildKind::Command, cx);

        cx.spawn(async move |this, cx| {
            let result = task.await;
            if result.is_ok() {
                cx.update(|cx| reload_config(&state, cx)).await;
            }
            let _ = this.update(cx, |this, cx| {
                this.running = None;
                let mut need_refresh = this.reload_pending;
                let mut retain_registration = false;
                match action.clone() {
                    AgentsAction::Install | AgentsAction::Uninstall => match result {
                        Ok(v) => {
                            let (items, status) = parse_items(&v);
                            if let Some(s) = status {
                                this.accept_status(s);
                            } else {
                                need_refresh = true;
                            }
                            let current_status = this.status.as_ref().and_then(|r| r.as_ref().ok());
                            let failed = items.into_iter().find(|item| {
                                !item.ok
                                    && item.skipped.as_deref() != Some(SKIPPED_UNSUPPORTED)
                                    && !(item.error_code.as_deref() == Some(ERR_ALREADY_EXISTS)
                                        && current_status
                                            .is_some_and(|s| foreign_item(s, &item.item)))
                            });
                            this.skill_notice = failed.map(|item| SkillNotice::ItemFailed {
                                item: item.item,
                                cause: item.error.unwrap_or_default(),
                                error_code: item.error_code,
                            });
                        }
                        Err(e) => {
                            this.skill_notice =
                                Some(SkillNotice::ChangeFailed(AccessFailure::Command(e)));
                            need_refresh = true;
                        }
                    },
                    AgentsAction::EnableMcp | AgentsAction::DisableMcp => {
                        let enabling = matches!(action, AgentsAction::EnableMcp);
                        // Registration can take time. Its reply omits the current tool set.
                        need_refresh = true;
                        match result {
                            Ok(v) => {
                                let last = parse_mcp_toggle_last(&v, enabling);
                                this.unsaved_registration = None;
                                retain_registration = v["registration_saved"] == false;
                                this.tools_save_error = None;
                                if let Some(Ok(status)) = this.status.as_mut() {
                                    status.mcp.enabled = v["enabled"].as_bool().unwrap_or(enabling);
                                    if last.is_some() {
                                        status.mcp.last = last;
                                    }
                                    status.mcp.tools = None;
                                }
                            }
                            Err(e) => {
                                this.mcp_notice =
                                    Some(McpNotice::Toggle(AccessFailure::Command(e)));
                            }
                        }
                    }
                    AgentsAction::RegisterAgent(agent_id)
                    | AgentsAction::UnregisterAgent(agent_id) => match result {
                        Ok(v) => {
                            need_refresh = true;
                            if let Some((agent, action_str, ok, at)) =
                                parse_single_agent_registration(&v)
                                && let Some(Ok(status)) = this.status.as_mut()
                            {
                                if let Some(enabled) = v["enabled"].as_bool()
                                    && enabled != status.mcp.enabled
                                {
                                    status.mcp.enabled = enabled;
                                    status.mcp.tools = None;
                                    status.mcp.last = None;
                                    this.unsaved_registration = None;
                                }
                                status.mcp.last = Some(merge_registration_update(
                                    status.mcp.last.as_ref(),
                                    &agent,
                                    &action_str,
                                    ok,
                                    None,
                                    at,
                                ));
                                retain_registration = v["registration_saved"] == false
                                    || this.unsaved_registration.is_some();
                            }
                        }
                        Err(e) => {
                            let register = matches!(action, AgentsAction::RegisterAgent(_));
                            if e.code == ERR_AGENT_COMMAND_FAILED
                                && let Some(Ok(status)) = this.status.as_mut()
                            {
                                retain_registration = this.unsaved_registration.is_some();
                                let now: DateTime<FixedOffset> = Utc::now().into();
                                status.mcp.last = Some(merge_registration_update(
                                    status.mcp.last.as_ref(),
                                    &agent_id,
                                    if register {
                                        ACTION_REGISTER
                                    } else {
                                        ACTION_UNREGISTER
                                    },
                                    false,
                                    e.timed_out().then(|| TIMED_OUT_NEEDLE.to_owned()),
                                    now,
                                ));
                            }
                            this.mcp_notice = Some(if register {
                                McpNotice::Register {
                                    agent: agent_id,
                                    error: e,
                                }
                            } else {
                                McpNotice::Unregister {
                                    agent: agent_id,
                                    error: e,
                                }
                            });
                            need_refresh = true;
                        }
                    },
                }
                if retain_registration && let Some(Ok(status)) = &this.status {
                    this.unsaved_registration = status
                        .mcp
                        .last
                        .clone()
                        .map(|last| (status.mcp.enabled, last));
                }
                if need_refresh {
                    this.reload(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_tools_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.controls_enabled() {
            return;
        }
        self.subview = AiToolsSubview::ChooseTools;
        self.tools_save_error = None;
        self.tools_report = None;
        self.copied = None;
        self.tools_load_error = None;
        self.clear_tools_search_on_open = true;
        self.ensure_tools_search(window, cx);
        self.tools_back_focus
            .get_or_insert_with(|| cx.focus_handle())
            .focus(window, cx);
        self.load_tools_picker(cx);
        cx.notify();
    }

    fn close_tools_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.subview == AiToolsSubview::Main {
            return;
        }
        self.subview = AiToolsSubview::Main;
        self.tools_back_focus = None;
        self.tools_load_generation += 1;
        self.tools_loading = false;
        self.tools_load_error = None;
        self.clear_tools_search_on_open = false;
        if let Some(input) = &self.tools_search {
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
        if let Some(focus) = &self.choose_tools_focus {
            focus.focus(window, cx);
        }
        cx.notify();
    }

    fn load_tools_picker(&mut self, cx: &mut Context<Self>) {
        self.tools_load_generation += 1;
        let generation = self.tools_load_generation;
        // Keep focused rows mounted on reactivation. Edits wait for both reads.
        self.tools_loading = true;
        self.tools_load_error = None;
        let task = self
            .state
            .read(cx)
            .run_cli(mcp_tools_show_args(), ChildKind::Command, cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let parsed = match result {
                Ok(v) => parse_tools_report(&v).ok_or(AccessFailure::Unexpected),
                Err(e) => Err(AccessFailure::Command(e)),
            };
            let _ = this.update(cx, |this, cx| {
                if this.tools_load_generation != generation
                    || this.subview != AiToolsSubview::ChooseTools
                {
                    return;
                }
                this.tools_loading = false;
                match parsed {
                    Ok(report) if !report.mcp_enabled => {
                        this.reset_subview(cx);
                        this.reload(cx);
                    }
                    Ok(report) => {
                        if !this.expanded_initialized {
                            if let Some(first) = report.groups.first() {
                                this.expanded_groups.insert(first.name.clone());
                            }
                            this.expanded_initialized = true;
                        }
                        let summary = report.to_summary();
                        this.tools_report = Some(report);
                        this.tools_load_error = None;
                        if let Some(Ok(status)) = this.status.as_mut() {
                            status.mcp.tools = Some(summary);
                        }
                    }
                    Err(err) => {
                        this.tools_report = None;
                        this.tools_load_error = Some(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn ensure_tools_search(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let locale = i18n::locale(cx);
        let placeholder = i18n::t_in(locale, Key::SettingsAiToolsChooseSearchPlaceholder);
        if let Some(input) = &self.tools_search {
            let need_clear = std::mem::take(&mut self.clear_tools_search_on_open);
            let need_placeholder = self.tools_search_locale != Some(locale);
            if need_clear || need_placeholder {
                input.update(cx, |input, cx| {
                    if need_placeholder {
                        input.set_placeholder(placeholder, window, cx);
                    }
                    if need_clear {
                        input.set_value("", window, cx);
                    }
                });
                self.tools_search_locale = Some(locale);
            }
            return input.clone();
        }
        self.clear_tools_search_on_open = false;
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        self._tools_search_sub = Some(cx.observe(&input, |_, _, cx| cx.notify()));
        self.tools_search_locale = Some(locale);
        self.tools_search = Some(input.clone());
        input
    }

    fn toggle_tools(
        &mut self,
        matches: impl Fn(&McpToolEntry) -> bool,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(report) = &self.tools_report else {
            return;
        };
        // A hand-picked list must not grant access to new tools after an upgrade,
        // even when it happens to contain every tool in a named preset today.
        let names = report
            .groups
            .iter()
            .flat_map(|group| &group.tools)
            .filter(|tool| if matches(tool) { enabled } else { tool.enabled })
            .map(|tool| tool.name.clone())
            .collect();
        self.save_tools(McpToolsConfig::List(names), cx);
    }

    fn save_tools(&mut self, spec: McpToolsConfig, cx: &mut Context<Self>) {
        let Some(report) = &self.tools_report else {
            return;
        };
        if !self.controls_enabled() {
            return;
        }
        let edit = json!({"expected_enabled": report.enabled_tools, "tools": spec});
        self.tools_load_generation += 1;
        self.tools_saving = true;
        self.tools_save_error = None;
        cx.notify();
        let state = self.state.clone();
        let task = self.state.read(cx).run_cli_with_stdin(
            mcp_tools_set_args(),
            ChildKind::Command,
            edit.to_string().into_bytes(),
            cx,
        );
        cx.spawn(async move |this, cx| {
            let result = task.await;
            if result.is_ok() {
                cx.update(|cx| reload_config(&state, cx)).await;
            }
            let _ = this.update(cx, |this, cx| {
                this.tools_saving = false;
                let mut need_refresh = this.reload_pending;
                match result {
                    Ok(value) => {
                        if let Some(saved) = parse_tools_report(&value) {
                            if let Some(Ok(status)) = &mut this.status {
                                status.mcp.tools = Some(saved.to_summary());
                            }
                            this.tools_report = Some(saved);
                        } else {
                            // The write succeeded but the selection is unconfirmed.
                            this.tools_save_error = Some(AccessFailure::Unexpected);
                            if let Some(Ok(status)) = &mut this.status {
                                status.mcp.tools = None;
                            }
                            need_refresh = true;
                        }
                    }
                    Err(err) => {
                        need_refresh |= err.code == ERR_TOOLS_CHANGED;
                        this.tools_save_error = Some(AccessFailure::Command(err));
                    }
                }
                if need_refresh {
                    this.reload(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_group_expanded(&mut self, group_name: String, cx: &mut Context<Self>) {
        if !self.expanded_groups.insert(group_name.clone()) {
            self.expanded_groups.remove(&group_name);
        }
        cx.notify();
    }

    fn item_display_label(
        &self,
        locale: Locale,
        status: Option<&AgentsStatus>,
        item: &str,
    ) -> String {
        if item == ITEM_LINK {
            return i18n::t_in(locale, Key::SettingsAiToolsItemTerminalCommand).to_owned();
        }
        if item == ITEM_SKILL_SETTING {
            return i18n::t_in(locale, Key::SettingsAiToolsItemSkillSetting).to_owned();
        }
        if let Some(target) = item.strip_prefix(SKILL_ITEM_PREFIX) {
            if target == TARGET_AGENTS {
                return i18n::t_in(locale, Key::SettingsAiToolsDetailsSharedFolder).to_owned();
            }
            let display = status
                .map(|s| agent_display_name(s, target))
                .unwrap_or_else(|| tool_name(target));
            return i18n::fmt_in(
                locale,
                Key::SettingsAiToolsItemAgentSkill,
                &[("agent", display.as_ref())],
            );
        }
        item.to_owned()
    }

    fn skill_status_line(
        &self,
        locale: Locale,
        status: &AgentsStatus,
        cx: &App,
    ) -> gpui::Stateful<gpui::Div> {
        if matches!(self.running, Some(AgentsAction::Install)) {
            return kit::status_line_role(
                "agents-skill-status",
                StatusKind::Pending,
                Role::Status,
                i18n::t_in(locale, Key::SettingsAiToolsSkillInstalling),
                cx,
            );
        }
        if matches!(self.running, Some(AgentsAction::Uninstall)) {
            return kit::status_line_role(
                "agents-skill-status",
                StatusKind::Pending,
                Role::Status,
                i18n::t_in(locale, Key::SettingsAiToolsSkillRemoving),
                cx,
            );
        }
        if skill_switch_on(status) {
            if !status.skill_enabled {
                return kit::status_line_role(
                    "agents-skill-status",
                    StatusKind::Attention,
                    Role::Alert,
                    i18n::t_in(locale, Key::SettingsAiToolsSkillRemovalIncomplete),
                    cx,
                );
            }
            if !any_skill_installed(status) && status.link_state != LINK_OURS {
                return kit::status_line_role(
                    "agents-skill-status",
                    StatusKind::Attention,
                    Role::Alert,
                    i18n::t_in(locale, Key::SettingsAiToolsSkillInstallPending),
                    cx,
                );
            }
            if skill_needs_update(status) {
                return kit::status_line_role(
                    "agents-skill-status",
                    StatusKind::Attention,
                    Role::Status,
                    i18n::t_in(locale, Key::SettingsAiToolsSkillNeedsUpdate),
                    cx,
                );
            }
            let ready_agents = skill_ready_agent_names(status);
            if !ready_agents.is_empty() {
                let count_str = integer_in(locale, ready_agents.len());
                let joined = ready_agents.join(", ");
                let text = i18n::fmt_plural_in(
                    locale,
                    PluralKey::SettingsAiToolsSkillReady,
                    ready_agents.len() as u64,
                    &[("n", &count_str), ("agents", &joined)],
                );
                return kit::status_line_role(
                    "agents-skill-status",
                    StatusKind::Done,
                    Role::Status,
                    text,
                    cx,
                );
            }
            if any_skill_installed(status) {
                return kit::status_line_role(
                    "agents-skill-status",
                    StatusKind::Done,
                    Role::Status,
                    i18n::t_in(locale, Key::SettingsAiToolsSkillReadyNoAgents),
                    cx,
                );
            }
        }
        if status.link_state == LINK_OURS {
            return kit::status_line_role(
                "agents-skill-status",
                StatusKind::Info,
                Role::Status,
                i18n::t_in(locale, Key::SettingsAiToolsSkillCommandOnly),
                cx,
            );
        }
        let off_key = if status.link_state == LINK_UNSUPPORTED {
            Key::SettingsAiToolsSkillOffNoLink
        } else {
            Key::SettingsAiToolsSkillOff
        };
        kit::status_line_role(
            "agents-skill-status",
            StatusKind::Info,
            Role::Status,
            i18n::t_in(locale, off_key),
            cx,
        )
    }

    fn skill_conflict_lines(
        &self,
        locale: Locale,
        status: &AgentsStatus,
        cx: &App,
    ) -> Vec<gpui::Stateful<gpui::Div>> {
        let mut lines = Vec::new();
        let show_gemini = show_legacy_gemini(status);
        for (ix, target) in status.skills.iter().enumerate() {
            if target.state != SKILL_FOREIGN {
                continue;
            }
            if target.target == AGENT_GEMINI && !show_gemini {
                continue;
            }
            let text = if target.target == TARGET_AGENTS {
                i18n::t_in(locale, Key::SettingsAiToolsSkillConflictShared).to_owned()
            } else {
                let name = agent_display_name(status, &target.target);
                i18n::fmt_in(
                    locale,
                    Key::SettingsAiToolsSkillConflictAgent,
                    &[("agent", name.as_ref())],
                )
            };
            lines.push(kit::status_line_role(
                ("agents-skill-conflict", ix),
                StatusKind::Attention,
                Role::Note,
                text,
                cx,
            ));
        }
        if status.link_state == LINK_OTHER {
            lines.push(kit::status_line_role(
                "agents-link-conflict",
                StatusKind::Attention,
                Role::Note,
                i18n::t_in(locale, Key::SettingsAiToolsLinkConflict),
                cx,
            ));
        }
        lines
    }

    fn skill_target_badge(
        &self,
        locale: Locale,
        target: &SkillTarget,
        detected: bool,
    ) -> (BadgeTone, &'static str) {
        match target.state.as_str() {
            SKILL_CURRENT => match target.layout.as_deref() {
                Some(LAYOUT_LINK) if target.target != TARGET_AGENTS => (
                    BadgeTone::Strong,
                    i18n::t_in(locale, Key::SettingsAiToolsBadgeLink),
                ),
                Some(LAYOUT_COPY) if target.target != TARGET_AGENTS => (
                    BadgeTone::Strong,
                    i18n::t_in(locale, Key::SettingsAiToolsBadgeSkillCopy),
                ),
                _ => (
                    BadgeTone::Strong,
                    i18n::t_in(locale, Key::SettingsAiToolsBadgeInstalled),
                ),
            },
            SKILL_OUTDATED => (
                BadgeTone::Attention,
                i18n::t_in(locale, Key::SettingsAiToolsBadgeOutOfDate),
            ),
            SKILL_FOREIGN => (
                BadgeTone::Attention,
                i18n::t_in(locale, Key::SettingsAiToolsBadgeNameInUse),
            ),
            _ => {
                if target.target != TARGET_AGENTS && !detected {
                    (
                        BadgeTone::Quiet,
                        i18n::t_in(locale, Key::SettingsAiToolsBadgeNotFound),
                    )
                } else {
                    (
                        BadgeTone::Neutral,
                        i18n::t_in(locale, Key::SettingsAiToolsBadgeNotInstalled),
                    )
                }
            }
        }
    }

    fn canonical_reader_badge(
        &self,
        locale: Locale,
        canonical_state: Option<&str>,
    ) -> (BadgeTone, &'static str) {
        match canonical_state {
            Some(SKILL_CURRENT) => (
                BadgeTone::Strong,
                i18n::t_in(locale, Key::SettingsAiToolsBadgeReadsDirectly),
            ),
            Some(SKILL_OUTDATED) => (
                BadgeTone::Attention,
                i18n::t_in(locale, Key::SettingsAiToolsBadgeOutOfDate),
            ),
            Some(SKILL_FOREIGN) => (
                BadgeTone::Attention,
                i18n::t_in(locale, Key::SettingsAiToolsBadgeNameInUse),
            ),
            _ => (
                BadgeTone::Neutral,
                i18n::t_in(locale, Key::SettingsAiToolsBadgeNotInstalled),
            ),
        }
    }

    fn render_skill_details(
        &self,
        locale: Locale,
        status: &AgentsStatus,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let mut details = kit::stack()
            .id("agents-details-body")
            .items_stretch()
            .w_full()
            .min_w_0()
            .gap(kit::SPACE_2)
            .pt(kit::SPACE_2)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(kit::CONTROL_GAP)
                    .child(
                        muted(
                            "agents-details-intro",
                            i18n::t_in(locale, Key::SettingsAiToolsDetailsIntro),
                            cx,
                        )
                        .min_w_0()
                        .max_w_full(),
                    )
                    .when(status.skill_enabled && skill_needs_update(status), |row| {
                        let busy = !self.controls_enabled();
                        let update_btn = Button::new("agents-update-skill")
                            .debug_selector(|| "agents-update-skill".into())
                            .label(i18n::t_in(locale, Key::SettingsAiToolsDetailsUpdate))
                            .outline()
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.run_action(AgentsAction::Install, cx);
                            }));
                        let update_btn = kit::disable_with_reason(
                            update_btn,
                            busy,
                            i18n::t_in(locale, Key::SettingsAiToolsSkillInstalling),
                            cx,
                        );
                        row.child(kit::focus_target(update_btn))
                    }),
            );

        let mut list = kit::stack()
            .items_stretch()
            .w_full()
            .min_w_0()
            .gap(kit::SPACE_1);
        let mut row_ix = 0usize;

        if let Some(shared) = status.skills.iter().find(|s| s.target == TARGET_AGENTS) {
            let title = i18n::t_in(locale, Key::SettingsAiToolsDetailsSharedFolder);
            let (tone, badge_label) = self.skill_target_badge(locale, shared, true);
            let spoken = i18n::fmt_in(
                locale,
                Key::SettingsAiToolsRowSpoken,
                &[("name", title), ("status", badge_label)],
            );
            let mut row = settings_card_row(row_ix != 0, cx)
                .id(("agents-installed-state", row_ix))
                .spoken(Role::Group, spoken)
                .gap(kit::SPACE_1)
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(kit::CONTROL_GAP)
                        .child(text_line(
                            ("agents-installed-name", row_ix),
                            Role::Label,
                            title,
                        ))
                        .child(kit::badge(tone, badge_label, cx)),
                );
            if !shared.path.is_empty() {
                row = row.child(
                    div()
                        .id(("agents-installed-path", row_ix))
                        .spoken(Role::Label, shared.path.clone())
                        .text_role(TextRole::Mono)
                        .font_family(cx.theme().mono_font_family.clone())
                        .child(gpui::base::SelectableText::new(
                            ("agents-installed-path-text", row_ix),
                            shared.path.clone(),
                        )),
                );
            }
            list = list.child(row);
            row_ix += 1;
        }

        for (agent_id, detected, kind) in collect_details_agents(status) {
            let title = agent_display_name(status, agent_id).into_owned();
            let (tone, badge_label, path) = match kind {
                DetailsRowKind::OwnSkill(skill) => {
                    let (tone, badge_label) = self.skill_target_badge(locale, skill, detected);
                    (tone, badge_label, skill.path.as_str())
                }
                DetailsRowKind::CanonicalReader { canonical_state } => {
                    let (tone, badge_label) = self.canonical_reader_badge(locale, canonical_state);
                    (tone, badge_label, "")
                }
            };
            let spoken = i18n::fmt_in(
                locale,
                Key::SettingsAiToolsRowSpoken,
                &[("name", &title), ("status", badge_label)],
            );
            let mut row = settings_card_row(row_ix != 0, cx)
                .id(("agents-installed-state", row_ix))
                .spoken(Role::Group, spoken)
                .gap(kit::SPACE_1)
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(kit::CONTROL_GAP)
                        .child(text_line(
                            ("agents-installed-name", row_ix),
                            Role::Label,
                            title,
                        ))
                        .child(kit::badge(tone, badge_label, cx)),
                );
            if !path.is_empty() {
                row = row.child(
                    div()
                        .id(("agents-installed-path", row_ix))
                        .spoken(Role::Label, path.to_owned())
                        .text_role(TextRole::Mono)
                        .font_family(cx.theme().mono_font_family.clone())
                        .child(gpui::base::SelectableText::new(
                            ("agents-installed-path-text", row_ix),
                            path.to_owned(),
                        )),
                );
            }
            list = list.child(row);
            row_ix += 1;
        }

        if status.link_state != LINK_UNSUPPORTED && !status.link_path.is_empty() {
            let title = i18n::t_in(locale, Key::SettingsAiToolsItemTerminalCommand);
            let (tone, state_label) = match status.link_state.as_str() {
                LINK_OURS => (
                    BadgeTone::Strong,
                    i18n::t_in(locale, Key::SettingsAiToolsBadgeInstalled),
                ),
                LINK_OTHER => (
                    BadgeTone::Attention,
                    i18n::t_in(locale, Key::SettingsAiToolsBadgeNameInUse),
                ),
                _ => (
                    BadgeTone::Neutral,
                    i18n::t_in(locale, Key::SettingsAiToolsBadgeNotInstalled),
                ),
            };
            let spoken = i18n::fmt_in(
                locale,
                Key::SettingsAiToolsRowSpoken,
                &[("name", title), ("status", state_label)],
            );
            list = list.child(
                settings_card_row(row_ix != 0, cx)
                    .id(("agents-installed-state", row_ix))
                    .spoken(Role::Group, spoken)
                    .gap(kit::SPACE_1)
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap(kit::CONTROL_GAP)
                            .child(text_line(
                                ("agents-installed-name", row_ix),
                                Role::Label,
                                title,
                            ))
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(kit::CONTROL_GAP)
                                    .child(kit::badge(
                                        BadgeTone::Quiet,
                                        i18n::t_in(locale, Key::SettingsAiToolsBadgeLink),
                                        cx,
                                    ))
                                    .child(kit::badge(tone, state_label, cx)),
                            ),
                    )
                    .child(
                        div()
                            .id(("agents-installed-path", row_ix))
                            .spoken(Role::Label, status.link_path.clone())
                            .text_role(TextRole::Mono)
                            .font_family(cx.theme().mono_font_family.clone())
                            .child(gpui::base::SelectableText::new(
                                ("agents-installed-path-text", row_ix),
                                status.link_path.clone(),
                            )),
                    ),
            );
        }

        details = details.child(settings_card(cx).w_full().min_w_0().child(list));
        details
    }

    fn format_tools_summary(locale: Locale, summary: &McpToolsSummary) -> String {
        let preset_name = i18n::t_in(locale, summary.preset.label_key());
        let enabled = integer_in(locale, summary.enabled_count);
        let total = integer_in(locale, summary.total_count);
        let tokens = token_count_in(locale, summary.tokens);
        i18n::fmt_in(
            locale,
            Key::SettingsAiToolsChooseSummary,
            &[
                ("preset", preset_name),
                ("enabled", &enabled),
                ("total", &total),
                ("tokens", &tokens),
            ],
        )
    }

    fn render_skill_section(
        &mut self,
        locale: Locale,
        status: Option<&AgentsStatus>,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let mut switch_row = kit::stack().items_stretch();
        if let Some(status) = status {
            let enabled = skill_switch_on(status);
            let checking = self.status_loading
                && matches!(self.skill_notice, Some(SkillNotice::ChangeFailed(_)));
            let switch = Switch::new("agents-skill-switch")
                .checked(enabled)
                .disabled(!self.controls_enabled())
                .on_change(cx.listener(|this, on, _, cx| {
                    this.toggle_skill(*on, cx);
                }));

            switch_row = switch_setting(
                "agents-skill-label",
                "agents-skill-state",
                i18n::t_in(locale, Key::SettingsAiToolsSkillUse),
                (
                    "agents-skill-note",
                    i18n::t_in(locale, Key::SettingsAiToolsSkillSubtitle),
                ),
                (!checking).then_some(enabled),
                switch,
                cx,
            )
            .debug_selector(|| "agents-actions".into());
            if !checking {
                switch_row = switch_row.child(self.skill_status_line(locale, status, cx));
            }
            for conflict in self.skill_conflict_lines(locale, status, cx) {
                switch_row = switch_row.child(conflict);
            }
        }

        if let Some(notice) = &self.skill_notice {
            let msg = match notice {
                SkillNotice::ChangeFailed(err) => {
                    err.text_in(locale, Key::SettingsAiToolsSkillChangeFailed)
                }
                SkillNotice::ItemFailed {
                    item,
                    cause,
                    error_code,
                } => {
                    let label = self.item_display_label(locale, status, item);
                    let headline = i18n::fmt_in(
                        locale,
                        Key::SettingsAiToolsSkillItemFailed,
                        &[("item", &label)],
                    );
                    let detail = error_code.as_deref().map_or_else(String::new, |code| {
                        crate::jobs::answer_in(locale, code, cause)
                    });
                    failure_text(&headline, &detail, "")
                }
            };
            switch_row = switch_row.child(kit::status_line_role(
                "agents-skill-error",
                StatusKind::Failed,
                Role::Alert,
                msg,
                cx,
            ));
        }

        let details_label = if self.skill_details_open {
            i18n::t_in(locale, Key::SettingsAiToolsHideDetails)
        } else {
            i18n::t_in(locale, Key::SettingsAiToolsDetails)
        };

        let mut card = settings_card(cx)
            .w_full()
            .min_w_0()
            .child(settings_card_row(false, cx).child(switch_row));

        if let Some(status) = status {
            let details_row = settings_card_row(true, cx)
                .child(kit::focus_target(kit::disclosure(
                    "agents-skill-details",
                    details_label,
                    self.skill_details_open,
                    cx,
                    |this, _, cx| {
                        this.skill_details_open = !this.skill_details_open;
                        cx.notify();
                    },
                )))
                .when(self.skill_details_open, |row| {
                    row.child(self.render_skill_details(locale, status, cx))
                });
            card = card.child(details_row);
        }

        kit::stack()
            .items_stretch()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap(kit::SPACE_2)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::CONTROL_GAP)
                    .child(heading(
                        "agents-skill-heading",
                        i18n::t_in(locale, Key::SettingsAiToolsSkillHeading),
                    ))
                    .child(kit::badge(
                        BadgeTone::Strong,
                        i18n::t_in(locale, Key::SettingsAiToolsRecommended),
                        cx,
                    )),
            )
            .child(card)
    }

    fn render_mcp_section(
        &mut self,
        locale: Locale,
        status: Option<&AgentsStatus>,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let busy = !self.controls_enabled();
        // The CLI changes access before the agent registration commands finish.
        let pending = match self.running {
            Some(AgentsAction::EnableMcp) => Some(Key::SettingsAiToolsMcpEnabling),
            Some(AgentsAction::DisableMcp) => Some(Key::SettingsAiToolsMcpDisabling),
            _ if self.status_loading && matches!(self.mcp_notice, Some(McpNotice::Toggle(_))) => {
                Some(Key::SettingsAiToolsChecking)
            }
            _ => None,
        };
        let mcp_on = status.is_some_and(|s| s.mcp.enabled);
        let subtitle_key = if self.in_setup {
            Key::SettingsAiToolsMcpSubtitleSetup
        } else {
            Key::SettingsAiToolsMcpSubtitle
        };

        let mut switch_row = kit::stack().items_stretch();
        if status.is_some() {
            let checked = match self.running {
                Some(AgentsAction::EnableMcp) => true,
                Some(AgentsAction::DisableMcp) => false,
                _ => mcp_on,
            };
            let mcp_switch = Switch::new("mcp-switch")
                .checked(checked)
                .disabled(busy)
                .on_change(cx.listener(|this, on, _, cx| {
                    this.toggle_mcp(*on, cx);
                }));

            switch_row = switch_setting(
                "mcp-switch-label",
                "mcp-switch-state",
                i18n::t_in(locale, Key::SettingsAiToolsMcpSwitch),
                (
                    "mcp-scope",
                    i18n::t_in(locale, Key::SettingsAiToolsMcpScope),
                ),
                pending.is_none().then_some(mcp_on),
                mcp_switch,
                cx,
            )
            .debug_selector(|| "mcp-actions".into());
        }

        if let Some(key) = pending {
            switch_row = switch_row.child(kit::status_line(
                "mcp-access-pending",
                StatusKind::Pending,
                i18n::t_in(locale, key),
                cx,
            ));
        }
        let status = status.filter(|_| pending.is_none());
        if let Some(status) = status
            && !status.mcp.enabled
            && !self.status_loading
            && !self
                .running
                .as_ref()
                .is_some_and(AgentsAction::is_skill_action)
        {
            let off_key = if any_skill_installed(status) {
                Key::SettingsAiToolsMcpOffWithSkill
            } else if status.link_state == LINK_OURS {
                Key::SettingsAiToolsMcpOffWithCommand
            } else if status.skill_enabled {
                Key::SettingsAiToolsMcpOffInstallPending
            } else {
                Key::SettingsAiToolsMcpOffNone
            };
            switch_row = switch_row.child(kit::status_line_role(
                "mcp-off-note",
                StatusKind::Info,
                Role::Note,
                i18n::t_in(locale, off_key),
                cx,
            ));
        }

        if self.tools_saving {
            switch_row = switch_row.child(kit::status_line(
                "mcp-tools-saving",
                StatusKind::Pending,
                i18n::t_in(locale, Key::CommonSaving),
                cx,
            ));
        } else if let Some(error) = &self.tools_save_error {
            switch_row = switch_row.child(kit::banner(
                "mcp-tools-save-error",
                StatusKind::Failed,
                Role::Alert,
                error.text_in(locale, Key::SettingsAiToolsChooseSaveFailed),
                cx,
            ));
        }

        if let Some(notice) = &self.mcp_notice {
            let msg = match notice {
                McpNotice::Toggle(err) => err.text_in(locale, Key::SettingsAiToolsMcpChangeFailed),
                McpNotice::Register { agent, error } => mcp_agent_error_text(
                    locale,
                    status,
                    agent,
                    error,
                    Key::SettingsAiToolsMcpAgentRegisterFailed,
                ),
                McpNotice::Unregister { agent, error } => mcp_agent_error_text(
                    locale,
                    status,
                    agent,
                    error,
                    Key::SettingsAiToolsMcpAgentUnregisterFailed,
                ),
            };
            switch_row = switch_row.child(kit::status_line_role(
                "mcp-error",
                StatusKind::Failed,
                Role::Alert,
                msg,
                cx,
            ));
        }

        let mut card = settings_card(cx).child(settings_card_row(false, cx).child(switch_row));

        if let Some(status) = status.filter(|s| s.mcp.enabled) {
            if status
                .mcp
                .tools
                .as_ref()
                .is_some_and(|t| t.defaulted_from_upgrade)
            {
                card = card.child(settings_card_row(true, cx).child(kit::banner(
                    "mcp-upgrade-notice",
                    StatusKind::Info,
                    Role::Note,
                    i18n::t_in(locale, Key::SettingsAiToolsMcpUpgradeNotice),
                    cx,
                )));
            }

            let choose_focus = self
                .choose_tools_focus
                .get_or_insert_with(|| cx.focus_handle())
                .clone();
            let choose_btn = Button::new("mcp-choose-tools")
                .disabled(busy)
                .debug_selector(|| "mcp-choose-tools".into())
                .label(i18n::t_in(locale, Key::SettingsAiToolsMcpChooseTools))
                .track_focus(&choose_focus)
                .outline()
                .small()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_tools_picker(window, cx);
                }));

            let tools_summary_el = status.mcp.tools.as_ref().map(|summary| {
                muted(
                    "mcp-tools-summary",
                    Self::format_tools_summary(locale, summary),
                    cx,
                )
            });

            card = card.child(
                settings_card_row(true, cx).id("mcp-tools-row").child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(kit::CONTROL_GAP)
                        .child(
                            kit::stack()
                                .items_stretch()
                                .gap(kit::SPACE_1)
                                .flex_1()
                                .min_w_0()
                                .child(text_line(
                                    "mcp-tools-row-label",
                                    Role::Label,
                                    i18n::t_in(locale, Key::SettingsAiToolsMcpToolsRow),
                                ))
                                .when_some(tools_summary_el, |col, summary| col.child(summary)),
                        )
                        .child(kit::focus_target(choose_btn)),
                ),
            );
        }

        if let Some(status) = status {
            let last_action = mcp_last_action(status);

            for (agent_ix, agent_id) in visible_mcp_agents(status).into_iter().enumerate() {
                let name = agent_display_name(status, agent_id).into_owned();
                let detected = status
                    .agents
                    .iter()
                    .any(|a| a.name == agent_id && a.binary_found);
                let reg_entry = status
                    .mcp
                    .last
                    .as_ref()
                    .and_then(|l| l.agents.iter().find(|a| a.name == agent_id));
                let active = registration_is_active(reg_entry, last_action);
                let failed = reg_entry.is_some_and(|e| !e.ok);
                let retry_removal = failed
                    && matches!(
                        reg_entry
                            .and_then(|e| e.action.as_deref())
                            .unwrap_or(last_action),
                        ACTION_DISABLE | ACTION_UNREGISTER
                    );
                if !mcp_on && !retry_removal {
                    continue;
                }
                let remove = active || retry_removal;

                let (tone, badge_text) = if active {
                    (
                        BadgeTone::Strong,
                        i18n::t_in(locale, Key::SettingsAiToolsMcpAgentRegistered),
                    )
                } else if failed {
                    (
                        BadgeTone::Failed,
                        i18n::t_in(locale, Key::SettingsAiToolsMcpAgentFailed),
                    )
                } else if !detected {
                    (
                        BadgeTone::Quiet,
                        i18n::t_in(locale, Key::SettingsAiToolsMcpAgentCommandMissing),
                    )
                } else {
                    (
                        BadgeTone::Neutral,
                        i18n::t_in(locale, Key::SettingsAiToolsMcpAgentNotRegistered),
                    )
                };

                let note_text: Option<SharedString> = if active {
                    Some(SharedString::from(i18n::t_in(
                        locale,
                        Key::SettingsAiToolsMcpAgentSees,
                    )))
                } else if let Some(entry) = reg_entry.filter(|e| !e.ok) {
                    Some(SharedString::from(registration_guidance_in(
                        locale,
                        entry.error.as_deref().unwrap_or(""),
                    )))
                } else if detected {
                    Some(SharedString::from(i18n::t_in(
                        locale,
                        Key::SettingsAiToolsMcpAgentNotConnected,
                    )))
                } else {
                    None
                };

                let agent_working = matches!(
                    &self.running,
                    Some(AgentsAction::RegisterAgent(id) | AgentsAction::UnregisterAgent(id))
                        if id == agent_id
                );

                let btn_label: &str = if agent_working {
                    i18n::t_in(locale, Key::SettingsAiToolsMcpAgentWorking)
                } else if remove {
                    i18n::t_in(locale, Key::SettingsAiToolsMcpAgentRemove)
                } else {
                    i18n::t_in(locale, Key::SettingsAiToolsMcpAgentRegister)
                };

                let btn_a11y = if remove {
                    i18n::fmt_in(
                        locale,
                        Key::SettingsAiToolsMcpAgentRemoveA11y,
                        &[("agent", &name)],
                    )
                } else {
                    i18n::fmt_in(
                        locale,
                        Key::SettingsAiToolsMcpAgentRegisterA11y,
                        &[("agent", &name)],
                    )
                };

                let selector = mcp_agent_selector(agent_id);
                let action_btn = Button::new(("mcp-agent-action", agent_ix))
                    .debug_selector(move || selector.clone())
                    .label(btn_label)
                    .accessibility_label(btn_a11y)
                    .outline()
                    .small()
                    .on_click({
                        let id = agent_id.to_owned();
                        cx.listener(move |this, _, _, cx| {
                            this.toggle_agent_registration(id.clone(), !remove, cx);
                        })
                    });

                let disabled_reason = if busy {
                    Some(i18n::t_in(locale, Key::SettingsAiToolsMcpAgentWorking).to_owned())
                } else if !detected {
                    Some(i18n::fmt_in(
                        locale,
                        Key::SettingsAiToolsMcpAgentNotFoundCause,
                        &[("agent", &name)],
                    ))
                } else {
                    None
                };
                let action_el = if let Some(reason) = disabled_reason {
                    kit::focus_target(kit::disable_with_reason(action_btn, true, reason, cx))
                        .into_any_element()
                } else {
                    kit::focus_target(action_btn).into_any_element()
                };

                let spoken = i18n::fmt_in(
                    locale,
                    Key::SettingsAiToolsRowSpoken,
                    &[("name", &name), ("status", badge_text)],
                );

                card = card.child(
                    settings_card_row(true, cx)
                        .id(("mcp-agent-row", agent_ix))
                        .spoken(Role::Group, spoken)
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .justify_between()
                                .gap(kit::CONTROL_GAP)
                                .child(
                                    kit::stack()
                                        .items_stretch()
                                        .gap(kit::SPACE_1)
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .flex()
                                                .flex_wrap()
                                                .items_center()
                                                .gap(kit::CONTROL_GAP)
                                                .child(text_line(
                                                    ("mcp-agent-name", agent_ix),
                                                    Role::Label,
                                                    name.clone(),
                                                ))
                                                .child(kit::badge(tone, badge_text, cx)),
                                        )
                                        .when_some(note_text, |col, note| {
                                            col.child(muted(("mcp-agent-note", agent_ix), note, cx))
                                        }),
                                )
                                .child(action_el),
                        ),
                );
            }
        }

        if let Some(status) = status.filter(|s| s.mcp.enabled) {
            if let Some(last) = &status.mcp.last {
                let date = local_date_time_in(locale, &last.at);
                card = card.child(settings_card_row(true, cx).child(muted(
                    "mcp-last-change",
                    i18n::fmt_in(
                        locale,
                        Key::SettingsAiToolsMcpLastChange,
                        &[("date", &date)],
                    ),
                    cx,
                )));
            }

            let other_label = if self.other_open {
                i18n::t_in(locale, Key::SettingsAiToolsOtherHide)
            } else {
                i18n::t_in(locale, Key::SettingsAiToolsOtherApp)
            };

            let cli_path = self.cli_path(cx);
            let command_text = mcp_command(&cli_path, NativePlatform::host_platform());
            let json_text = mcp_json(&cli_path);
            let copied_cmd = self.copied == Some(CopiedKind::Command);
            let copied_json = self.copied == Some(CopiedKind::Json);

            card = card.child(
                settings_card_row(true, cx)
                    .child(kit::focus_target(kit::disclosure(
                        "mcp-other-disclosure",
                        other_label,
                        self.other_open,
                        cx,
                        |this, _, cx| {
                            this.other_open = !this.other_open;
                            if !this.other_open {
                                this.copied = None;
                            }
                            cx.notify();
                        },
                    )))
                    .when(self.other_open, |row| {
                        let copy_cmd_value = command_text.clone();
                        let copy_json_value = json_text.clone();
                        row.child(
                            kit::stack()
                                .id("mcp-other-body")
                                .items_stretch()
                                .w_full()
                                .min_w_0()
                                .gap(kit::SPACE_2)
                                .pt(kit::SPACE_2)
                                .child(muted(
                                    "mcp-other-command-note",
                                    i18n::t_in(locale, Key::SettingsAiToolsOtherCommandNote),
                                    cx,
                                ))
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .justify_between()
                                        .gap(kit::CONTROL_GAP)
                                        .child(
                                            div()
                                                .id("mcp-other-command-box")
                                                .spoken(
                                                    Role::Label,
                                                    i18n::fmt_in(
                                                        locale,
                                                        Key::SettingsAiToolsOtherCommandA11y,
                                                        &[("command", &command_text)],
                                                    ),
                                                )
                                                .text_role(TextRole::Mono)
                                                .font_family(cx.theme().mono_font_family.clone())
                                                .flex_1()
                                                .min_w(rems(12.))
                                                .child(gpui::base::SelectableText::new(
                                                    "mcp-other-command",
                                                    command_text.clone(),
                                                )),
                                        )
                                        .child(kit::focus_target(
                                            Button::new("mcp-copy-command")
                                                .debug_selector(|| "mcp-copy-command".into())
                                                .label(if copied_cmd {
                                                    i18n::t_in(
                                                        locale,
                                                        Key::SettingsAiToolsOtherCopied,
                                                    )
                                                } else {
                                                    i18n::t_in(
                                                        locale,
                                                        Key::SettingsAiToolsOtherCopy,
                                                    )
                                                })
                                                .outline()
                                                .small()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(
                                                            copy_cmd_value.clone(),
                                                        ),
                                                    );
                                                    this.copied = Some(CopiedKind::Command);
                                                    cx.notify();
                                                })),
                                        )),
                                )
                                .child(muted(
                                    "mcp-other-json-note",
                                    i18n::t_in(locale, Key::SettingsAiToolsOtherJsonNote),
                                    cx,
                                ))
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_start()
                                        .justify_between()
                                        .gap(kit::CONTROL_GAP)
                                        .child(
                                            div()
                                                .id("mcp-other-json-box")
                                                .spoken(Role::Label, json_text.clone())
                                                .text_role(TextRole::Mono)
                                                .font_family(cx.theme().mono_font_family.clone())
                                                .flex_1()
                                                .min_w(rems(12.))
                                                .child(gpui::base::SelectableText::new(
                                                    "mcp-other-json",
                                                    json_text.clone(),
                                                )),
                                        )
                                        .child(kit::focus_target(
                                            Button::new("mcp-copy-json")
                                                .debug_selector(|| "mcp-copy-json".into())
                                                .label(if copied_json {
                                                    i18n::t_in(
                                                        locale,
                                                        Key::SettingsAiToolsOtherCopied,
                                                    )
                                                } else {
                                                    i18n::t_in(
                                                        locale,
                                                        Key::SettingsAiToolsOtherCopyJson,
                                                    )
                                                })
                                                .outline()
                                                .small()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(
                                                            copy_json_value.clone(),
                                                        ),
                                                    );
                                                    this.copied = Some(CopiedKind::Json);
                                                    cx.notify();
                                                })),
                                        )),
                                ),
                        )
                    }),
            );
        }

        settings_section(
            "mcp-heading",
            i18n::t_in(locale, Key::SettingsAiToolsMcpHeading),
            Some((
                "mcp-subtitle",
                SharedString::from(i18n::t_in(locale, subtitle_key)),
            )),
            card,
            cx,
        )
    }

    fn render_choose_tools(
        &mut self,
        locale: Locale,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let back_focus = self
            .tools_back_focus
            .get_or_insert_with(|| cx.focus_handle())
            .clone();
        let search_input = self.ensure_tools_search(window, cx);

        let back_button = Button::new("mcp-tools-back")
            .debug_selector(|| "mcp-tools-back".into())
            .icon(icons::MOVE_EARLIER)
            .label(i18n::t_in(locale, Key::SettingsAiToolsChooseBack))
            .track_focus(&back_focus)
            .ghost()
            .small()
            .on_click(cx.listener(|this, _, window, cx| {
                this.close_tools_picker(window, cx);
            }));

        let mut root = kit::stack()
            .id("mcp-tools-view")
            .items_stretch()
            .w_full()
            .min_w_0()
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if is_escape_key(event) {
                    this.close_tools_picker(window, cx);
                    cx.stop_propagation();
                    window.prevent_default();
                }
            }))
            .flex_none()
            .gap(kit::SPACE_4)
            .child(
                kit::stack()
                    .items_stretch()
                    .w_full()
                    .min_w_0()
                    .gap(kit::SPACE_2)
                    .child(div().flex().child(kit::focus_target(back_button)))
                    .child(heading(
                        "mcp-tools-title",
                        i18n::t_in(locale, Key::SettingsAiToolsChooseTitle),
                    ))
                    .child(muted(
                        "mcp-tools-subtitle",
                        i18n::t_in(locale, Key::SettingsAiToolsChooseSubtitle),
                        cx,
                    )),
            );

        if self.tools_loading && self.tools_report.is_none() {
            return root.child(kit::status_line(
                "mcp-tools-loading",
                StatusKind::Pending,
                i18n::t_in(locale, Key::SettingsAiToolsChooseLoading),
                cx,
            ));
        }

        if let (Some(err), None) = (&self.tools_load_error, &self.tools_report) {
            return root.child(kit::retry_line(
                "mcp-tools-load-error",
                err.text_in(locale, Key::SettingsAiToolsChooseLoadFailed),
                cx,
                |this, _, cx| {
                    this.load_tools_picker(cx);
                },
            ));
        }

        let Some(report) = &self.tools_report else {
            return root;
        };

        if self.tools_saving {
            root = root.child(kit::status_line(
                "mcp-tools-saving",
                StatusKind::Pending,
                i18n::t_in(locale, Key::CommonSaving),
                cx,
            ));
        } else if let Some(save_err) = &self.tools_save_error {
            root = root.child(kit::banner(
                "mcp-tools-save-error",
                StatusKind::Failed,
                Role::Alert,
                save_err.text_in(locale, Key::SettingsAiToolsChooseSaveFailed),
                cx,
            ));
        }

        let editable = self.controls_enabled();
        let preset_group = ChoiceGroup::new(
            kit::choice_row(),
            TOOLS_PRESET_CONTROL,
            i18n::t_in(locale, Key::SettingsAiToolsChooseTitle),
        )
        .segmented()
        .option(
            kit::radio_option(
                "mcp-preset-basic",
                i18n::t_in(locale, Key::SettingsAiToolsChoosePresetBasic),
                report.preset == McpToolsPreset::Basic,
                editable,
                cx,
                |this, _, cx| {
                    this.save_tools(McpToolsConfig::Preset(SavedPreset::Basic), cx);
                },
            )
            .allow_reselect(report.defaulted_from_upgrade),
        )
        .option(kit::radio_option(
            "mcp-preset-read",
            i18n::t_in(locale, Key::SettingsAiToolsChoosePresetRead),
            report.preset == McpToolsPreset::Read,
            editable,
            cx,
            |this, _, cx| {
                this.save_tools(McpToolsConfig::Preset(SavedPreset::Read), cx);
            },
        ))
        .option(kit::radio_option(
            "mcp-preset-all",
            i18n::t_in(locale, Key::SettingsAiToolsChoosePresetAll),
            report.preset == McpToolsPreset::All,
            editable,
            cx,
            |this, _, cx| {
                this.save_tools(McpToolsConfig::Preset(SavedPreset::All), cx);
            },
        ))
        .option(kit::radio_option(
            "mcp-preset-custom",
            i18n::t_in(locale, Key::SettingsAiToolsChoosePresetCustom),
            report.preset == McpToolsPreset::Custom,
            editable && report.preset == McpToolsPreset::Custom,
            cx,
            |_, _, _| {},
        ));

        let summary_text = Self::format_tools_summary(locale, &report.to_summary());
        root = root.child(
            kit::stack()
                .items_stretch()
                .w_full()
                .min_w_0()
                .gap(kit::SPACE_2)
                .child(preset_group)
                .child(muted("mcp-tools-picker-summary", summary_text, cx)),
        );

        if report.defaulted_from_upgrade {
            root = root.child(kit::banner(
                "mcp-tools-upgrade-banner",
                StatusKind::Info,
                Role::Note,
                i18n::t_in(locale, Key::SettingsAiToolsMcpUpgradeNotice),
                cx,
            ));
        }

        if !report.unknown_tools.is_empty() {
            let count_str = integer_in(locale, report.unknown_tools.len());
            let msg = i18n::fmt_plural_in(
                locale,
                PluralKey::SettingsAiToolsChooseUnknownTools,
                report.unknown_tools.len() as u64,
                &[("n", &count_str)],
            );
            root = root.child(kit::banner(
                "mcp-tools-unknown-banner",
                StatusKind::Attention,
                Role::Note,
                msg,
                cx,
            ));
        }

        if report.enabled_count == 0 {
            root = root.child(kit::banner(
                "mcp-tools-zero-banner",
                StatusKind::Attention,
                Role::Note,
                i18n::t_in(locale, Key::SettingsAiToolsChooseWarnZero),
                cx,
            ));
        } else if report.enabled_count > 128 || has_warning(report, WARN_128) {
            root = root.child(kit::banner(
                "mcp-tools-limit-banner",
                StatusKind::Attention,
                Role::Note,
                i18n::t_in(locale, Key::SettingsAiToolsChooseWarn128),
                cx,
            ));
        } else if report.enabled_count > 40 || has_warning(report, WARN_40) {
            root = root.child(kit::banner(
                "mcp-tools-limit-banner",
                StatusKind::Info,
                Role::Note,
                i18n::t_in(locale, Key::SettingsAiToolsChooseWarn40),
                cx,
            ));
        }

        root = root.child(
            div().w_full().max_w(rems(22.)).child(kit::focus_target(
                Input::new(&search_input)
                    .aria_label(i18n::t_in(
                        locale,
                        Key::SettingsAiToolsChooseSearchPlaceholder,
                    ))
                    .prefix(icons::icon(icons::SEARCH))
                    .cleanable(true),
            )),
        );

        let query = search_input.read(cx).value().trim().to_lowercase();
        let searching = !query.is_empty();
        let mut groups_col = kit::stack()
            .items_stretch()
            .w_full()
            .min_w_0()
            .gap(kit::SPACE_3);
        let mut visible_groups = 0usize;
        let mut tool_ix = 0usize;

        for (group_ix, group) in report.groups.iter().enumerate() {
            let group_title = mcp_group_title_key(&group.name)
                .map(|k| i18n::t_in(locale, k))
                .unwrap_or(group.name.as_str());
            let group_matches = !searching || group_title.to_lowercase().contains(&query);
            let matching_tools: Vec<(usize, &McpToolEntry)> = group
                .tools
                .iter()
                .filter_map(|tool| {
                    let current_ix = tool_ix;
                    tool_ix += 1;
                    let matches = group_matches
                        || tool.name.to_ascii_lowercase().contains(&query)
                        || tool.description.to_ascii_lowercase().contains(&query);
                    matches.then_some((current_ix, tool))
                })
                .collect();

            if matching_tools.is_empty() {
                continue;
            }
            visible_groups += 1;

            let expanded = searching || self.expanded_groups.contains(&group.name);

            // Search reveals only matching rows. Never let a group action
            // change permissions that are hidden by the filter.
            let mut card = if searching {
                settings_card(cx).child(settings_card_row(false, cx).child(text_line(
                    ("mcp-group-title", group_ix),
                    Role::Label,
                    group_title.to_owned(),
                )))
            } else {
                let group_enabled = group.tools.iter().filter(|t| t.enabled).count();
                let group_total = group.tools.len();
                let all_on = group_total > 0 && group_enabled == group_total;
                let some_on = group_enabled > 0 && group_enabled < group_total;
                let enabled_str = integer_in(locale, group_enabled);
                let total_str = integer_in(locale, group_total);
                let group_count = i18n::fmt_in(
                    locale,
                    Key::SettingsAiToolsChooseGroupCount,
                    &[("enabled", &enabled_str), ("total", &total_str)],
                );

                let group_tokens = token_count_in(
                    locale,
                    group
                        .tools
                        .iter()
                        .filter(|t| t.enabled)
                        .map(|t| t.tokens)
                        .sum(),
                );
                let group_name_for_toggle = group.name.clone();
                let group_name_for_check = group.name.clone();
                let disclosure_btn = kit::disclosure(
                    ("mcp-tool-group-toggle", group_ix),
                    group_title,
                    expanded,
                    cx,
                    move |this, _, cx| {
                        this.toggle_group_expanded(group_name_for_toggle.clone(), cx);
                    },
                );

                let checkbox_a11y = i18n::fmt_in(
                    locale,
                    Key::SettingsAiToolsRowSpoken,
                    &[("name", group_title), ("status", &group_count)],
                );
                let group_checkbox = Checkbox::new(("mcp-tool-group", group_ix))
                    .accessibility_label(checkbox_a11y)
                    .disabled(!editable)
                    .checked(all_on)
                    .indeterminate(some_on)
                    .on_change(cx.listener(move |this, checked, _, cx| {
                        this.toggle_tools(|tool| tool.group == group_name_for_check, *checked, cx);
                    }));

                settings_card(cx).child(
                    settings_card_row(false, cx).child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap(kit::CONTROL_GAP)
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(kit::CONTROL_GAP)
                                    .child(kit::focus_target(disclosure_btn))
                                    .child(muted(
                                        ("mcp-tool-group-count", group_ix),
                                        group_count,
                                        cx,
                                    )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(kit::CONTROL_GAP)
                                    .child(muted(("mcp-group-tokens", group_ix), group_tokens, cx))
                                    .child(kit::focus_target(group_checkbox)),
                            ),
                    ),
                )
            };

            if expanded {
                for (entry_ix, tool) in matching_tools {
                    let tool_id = tool.name.clone();
                    let access_text = i18n::t_in(locale, tool.access.label_key());
                    let access_tone = tool.access.badge_tone();
                    let token_str = integer_in(locale, tool.tokens);
                    let token_badge_text = i18n::fmt_in(
                        locale,
                        Key::SettingsAiToolsChooseToolTokens,
                        &[("n", &token_str)],
                    );
                    let desc = tool.description.clone();
                    let checkbox = Checkbox::new(("mcp-tool", entry_ix))
                        .label(tool.name.clone())
                        .accessibility_label(i18n::fmt_in(
                            locale,
                            Key::SettingsAiToolsChooseToolSpoken,
                            &[
                                ("name", &tool.name),
                                ("access", access_text),
                                ("tokens", &token_count_in(locale, tool.tokens)),
                            ],
                        ))
                        .disabled(!editable)
                        .checked(tool.enabled)
                        .on_change(cx.listener(move |this, checked, _, cx| {
                            this.toggle_tools(|tool| tool.name == tool_id, *checked, cx);
                        }));

                    card = card.child(
                        settings_card_row(true, cx)
                            .id(("mcp-tool-row", entry_ix))
                            .gap(kit::SPACE_1)
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_between()
                                    .gap(kit::CONTROL_GAP)
                                    .child(kit::focus_target(checkbox))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .items_center()
                                            .gap(kit::SPACE_1)
                                            .child(kit::badge(access_tone, access_text, cx))
                                            .child(kit::badge(
                                                BadgeTone::Quiet,
                                                token_badge_text,
                                                cx,
                                            )),
                                    ),
                            )
                            .when(!desc.is_empty(), |row| {
                                row.child(muted(("mcp-tool-desc", entry_ix), desc, cx))
                            }),
                    );
                }
            }

            groups_col = groups_col.child(card);
        }

        if visible_groups == 0 {
            groups_col = groups_col.child(muted(
                "mcp-tools-empty",
                i18n::t_in(locale, Key::SettingsAiToolsChooseEmpty),
                cx,
            ));
        }

        root = root.child(groups_col).child(
            kit::stack()
                .items_stretch()
                .w_full()
                .min_w_0()
                .gap(kit::SPACE_1)
                .child(muted(
                    "mcp-tools-footer-live",
                    i18n::t_in(locale, Key::SettingsAiToolsChooseFooterLive),
                    cx,
                ))
                .child(muted(
                    "mcp-tools-footer-estimate",
                    i18n::t_in(locale, Key::SettingsAiToolsChooseFooterEstimate),
                    cx,
                )),
        );
        root
    }

    fn render_main(&mut self, locale: Locale, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let mut root = kit::stack()
            .id("agents-view")
            .items_stretch()
            .w_full()
            .min_w_0()
            .spoken(Role::Group, i18n::t_in(locale, Key::SettingsAiToolsAria))
            .flex_none()
            .gap(kit::SPACE_4);

        let status = match &self.status {
            None => {
                return root.child(kit::status_line(
                    "agents-loading",
                    StatusKind::Pending,
                    i18n::t_in(locale, Key::SettingsAiToolsChecking),
                    cx,
                ));
            }
            Some(Err(cause)) => {
                root = root.child(kit::retry_line(
                    "agents-status-error",
                    cause.text_in(locale, Key::SettingsAiToolsCheckFailed),
                    cx,
                    |this, _, cx| this.reload(cx),
                ));
                None
            }
            Some(Ok(status)) => Some(status.clone()),
        };
        // Keep action failures available even if the follow-up read failed.
        // Unknown access must never be shown or announced as off.
        if status.is_some() || self.skill_notice.is_some() {
            root = root.child(self.render_skill_section(locale, status.as_ref(), cx));
        }
        if status.is_some() || self.mcp_notice.is_some() || self.tools_save_error.is_some() {
            root = root.child(self.render_mcp_section(locale, status.as_ref(), cx));
        }
        root
    }
}

impl Render for AgentsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let focus = self
            .view_focus
            .get_or_insert_with(|| cx.focus_handle())
            .clone();
        let root = match self.subview {
            AiToolsSubview::Main => {
                // An external opt-out removes the Choose tools button. Return focus
                // to the pane only if it was still inside the disappearing picker.
                if let Some(back) = self.tools_back_focus.take()
                    && (back.is_focused(window) || focus.contains_focused(window, cx))
                {
                    focus.focus(window, cx);
                }
                self.render_main(locale, cx)
            }
            AiToolsSubview::ChooseTools => self.render_choose_tools(locale, window, cx),
        };
        root.track_focus(&focus)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use broscribe_core::Library;
    use broscribe_core::config::Config;
    use broscribe_platform::fakes::FakePaths;
    use broscribe_platform::resolve_paths;
    use gpui::{Entity, TestAppContext};
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    fn fake_catalog_tools() -> Vec<McpToolEntry> {
        vec![
            McpToolEntry {
                name: "search_meetings".into(),
                description: "Search meetings by keyword or meaning.".into(),
                group: "Meetings and transcripts".into(),
                access: McpToolAccess::Reads,
                in_basic: true,
                enabled: true,
                tokens: 180,
            },
            McpToolEntry {
                name: "get_meeting".into(),
                description: "Read one meeting's metadata and notes.".into(),
                group: "Meetings and transcripts".into(),
                access: McpToolAccess::Reads,
                in_basic: true,
                enabled: true,
                tokens: 160,
            },
            McpToolEntry {
                name: "get_transcript".into(),
                description: "Read timestamped lines from a transcript.".into(),
                group: "Meetings and transcripts".into(),
                access: McpToolAccess::Reads,
                in_basic: true,
                enabled: true,
                tokens: 210,
            },
            McpToolEntry {
                name: "export_meeting".into(),
                description: "Render a meeting to Markdown or text.".into(),
                group: "Meetings and transcripts".into(),
                access: McpToolAccess::Reads,
                in_basic: false,
                enabled: false,
                tokens: 190,
            },
            McpToolEntry {
                name: "tag_meeting".into(),
                description: "Add or remove tags on a meeting.".into(),
                group: "Editing meetings".into(),
                access: McpToolAccess::Changes,
                in_basic: false,
                enabled: false,
                tokens: 150,
            },
            McpToolEntry {
                name: "forget_person".into(),
                description: "Remove a person and their saved voice data.".into(),
                group: "People and voices".into(),
                access: McpToolAccess::Deletes,
                in_basic: false,
                enabled: false,
                tokens: 240,
            },
        ]
    }

    fn seed_tools_report(dir: &Path) {
        if dir.join("tools.json").is_file() {
            return;
        }
        let catalog = fake_catalog_tools();
        let enabled_tools: Vec<String> = catalog
            .iter()
            .filter(|t| t.in_basic)
            .map(|t| t.name.clone())
            .collect();
        let tokens: usize = catalog
            .iter()
            .filter(|t| t.in_basic)
            .map(|t| t.tokens)
            .sum();
        let mut groups_map: Vec<(&str, Vec<Value>)> = vec![
            ("Meetings and transcripts", Vec::new()),
            ("People and voices", Vec::new()),
            ("Editing meetings", Vec::new()),
        ];
        for tool in &catalog {
            let access = match tool.access {
                McpToolAccess::Reads => "reads",
                McpToolAccess::Changes => "changes",
                McpToolAccess::Deletes => "deletes",
            };
            let entry = json!({
                "name": tool.name,
                "description": tool.description,
                "group": tool.group,
                "access": access,
                "in_basic": tool.in_basic,
                "enabled": tool.enabled,
                "tokens": tool.tokens,
            });
            if let Some((_, list)) = groups_map.iter_mut().find(|(g, _)| *g == tool.group) {
                list.push(entry);
            }
        }
        let groups: Vec<Value> = groups_map
            .into_iter()
            .map(|(name, tools)| json!({ "name": name, "tools": tools }))
            .collect();
        let report = json!({
            "mcp_enabled": false,
            "preset": "basic",
            "defaulted_from_upgrade": false,
            "enabled_tools": enabled_tools,
            "enabled_count": enabled_tools.len(),
            "total_count": catalog.len(),
            "tokens": tokens,
            "warnings": [],
            "unknown_tools": [],
            "groups": groups,
        });
        std::fs::write(dir.join("tools.json"), report.to_string()).unwrap();
    }

    /// Writes default fixture files consumed by [`synthetic_agents_fake`].
    pub(crate) fn seed_agents_fixtures(dir: &Path) {
        let status = json!({
            "cli": {
                "path": "/synthetic/BroScribe.app/Contents/MacOS/broscribe",
                "link": { "path": "/synthetic/home/.local/bin/broscribe", "state": "missing" }
            },
            "agents": [
                { "name": "claude", "display_name": "Claude Code", "path": "/synthetic/bin/claude" },
                { "name": "codex", "display_name": "Codex", "path": "/synthetic/bin/codex" }
            ],
            "skills": [
                {
                    "target": "agents",
                    "path": "/synthetic/home/.agents/skills/broscribe/SKILL.md",
                    "state": "missing",
                    "layout": "canonical"
                },
                {
                    "target": "claude",
                    "path": "/synthetic/home/.claude/skills/broscribe/SKILL.md",
                    "state": "foreign"
                }
            ],
            "skill_enabled": false,
            "mcp": {
                "enabled": false,
                "tools": {
                    "preset": "basic",
                    "enabled_count": 3,
                    "total_count": 6,
                    "tokens": 550,
                    "defaulted_from_upgrade": false
                }
            }
        });
        let mut installed = status.clone();
        installed["cli"]["link"]["state"] = "ours".into();
        installed["skills"][0]["state"] = "current".into();
        installed["skill_enabled"] = true.into();
        let install = json!({
            "results": [
                { "item": "link", "path": "/synthetic/home/.local/bin/broscribe", "ok": true, "error": null },
                { "item": "skill:agents", "path": "/synthetic/home/.agents/skills/broscribe/SKILL.md", "ok": true, "error": null },
                { "item": "skill:claude", "path": "/synthetic/home/.claude/skills/broscribe/SKILL.md", "ok": false, "error": "synthetic foreign skill", "error_code": "already_exists" }
            ],
            "status": installed
        });
        let uninstall = json!({
            "results": [
                { "item": "link", "path": "/synthetic/home/.local/bin/broscribe", "ok": true, "error": null }
            ],
            "status": status
        });
        let mcp = |enabled: bool| {
            json!({
                "enabled": enabled,
                "at": "2026-11-16T12:00:00Z",
                "agents": [
                    { "name": "claude", "ok": true, "error": null },
                    { "name": "codex", "ok": false, "error": "synthetic vendor failure" }
                ]
            })
        };
        for (name, v) in [
            ("status.json", status),
            ("install.json", install),
            ("uninstall.json", uninstall),
            ("mcp-enable.json", mcp(true)),
            ("mcp-disable.json", mcp(false)),
        ] {
            std::fs::write(dir.join(name), v.to_string()).unwrap();
        }
        seed_tools_report(dir);
    }

    fn apply_tools_spec_to_file(
        dir: &Path,
        stdin: Option<&[u8]>,
    ) -> std::result::Result<Value, CliError> {
        if dir.join("fail-tools-set").is_file() {
            return Err(CliError::answered("config", "synthetic tools save failed"));
        }
        seed_tools_report(dir);
        let bytes = std::fs::read(dir.join("tools.json"))
            .map_err(|e| CliError::new("io", e.to_string()))?;
        let mut out: Value = serde_json::from_slice(&bytes).unwrap();
        let edit: Value = serde_json::from_slice(stdin.unwrap_or_default())
            .map_err(|e| CliError::answered("invalid_input", e.to_string()))?;
        let mut status: Value =
            serde_json::from_slice(&std::fs::read(dir.join("status.json")).unwrap()).unwrap();
        out["mcp_enabled"] = status["mcp"]["enabled"].clone();
        if out["mcp_enabled"] != true || edit["expected_enabled"] != out["enabled_tools"] {
            return Err(CliError::answered(ERR_TOOLS_CHANGED, "selection changed"));
        }
        let spec: McpToolsConfig = serde_json::from_value(edit["tools"].clone())
            .map_err(|e| CliError::answered("invalid_input", e.to_string()))?;
        let mut names = Vec::new();
        let mut tokens = 0;
        for group in out["groups"].as_array_mut().unwrap() {
            for tool in group["tools"].as_array_mut().unwrap() {
                let name = tool["name"].as_str().unwrap().to_owned();
                let enabled = match &spec {
                    McpToolsConfig::Preset(SavedPreset::Basic) => tool["in_basic"] == true,
                    McpToolsConfig::Preset(SavedPreset::Read) => tool["access"] == "reads",
                    McpToolsConfig::Preset(SavedPreset::All) => true,
                    McpToolsConfig::List(list) => list.contains(&name),
                };
                tool["enabled"] = enabled.into();
                if enabled {
                    names.push(name);
                    tokens += tool["tokens"].as_u64().unwrap();
                }
            }
        }
        out["preset"] = match spec {
            McpToolsConfig::Preset(preset) => preset.as_str().into(),
            McpToolsConfig::List(list) if list.iter().all(|n| names.contains(n)) => "custom".into(),
            _ => return Err(CliError::answered("invalid_input", "unknown tool")),
        };
        out["enabled_count"] = names.len().into();
        out["enabled_tools"] = json!(names);
        out["tokens"] = tokens.into();
        out["unknown_tools"] = json!([]);
        out["defaulted_from_upgrade"] = false.into();
        std::fs::write(dir.join("tools.json"), out.to_string()).unwrap();
        for key in [
            "preset",
            "enabled_count",
            "total_count",
            "tokens",
            "defaulted_from_upgrade",
        ] {
            status["mcp"]["tools"][key] = out[key].clone();
        }
        std::fs::write(dir.join("status.json"), status.to_string()).unwrap();
        Ok(out)
    }

    /// In-process fake `broscribe` (argv logged to `args.log`) answering
    /// `agents status|install|uninstall`, `mcp enable|disable|register|unregister|tools`,
    /// `app open-at-login on|off|status`, and `models list` with invented paths.
    pub(crate) fn synthetic_agents_fake(dir: &Path) -> impl crate::test_support::FakeCliFn {
        seed_agents_fixtures(dir);
        let dir = dir.to_path_buf();
        let reg_lock = Arc::new(Mutex::new(()));
        move |req, _| {
            if dir.join("fail-cli").is_file() {
                return Err(CliError::new("spawn", "synthetic CLI failed"));
            }
            crate::test_support::append_log_line(&dir.join("args.log"), &req.full_joined());
            let words = req.words();
            let first = words.first().map(|w| w.as_ref()).unwrap_or("");
            let second = words.get(1).map(|w| w.as_ref()).unwrap_or("");
            let third = words.get(2).map(|w| w.as_ref()).unwrap_or("");
            let read = |name: &str| {
                let bytes = std::fs::read(dir.join(name))
                    .map_err(|e| CliError::new("io", e.to_string()))?;
                crate::test_support::cli_result_raw(0, &bytes)
            };
            let update_status = |f: &dyn Fn(&mut Value)| {
                let path = dir.join("status.json");
                let Ok(bytes) = std::fs::read(&path) else {
                    return;
                };
                let Ok(mut status) = serde_json::from_slice::<Value>(&bytes) else {
                    return;
                };
                f(&mut status);
                std::fs::write(&path, status.to_string()).unwrap();
            };
            let registration_saved = !dir.join("fail-save-registration").exists();
            let persist_last_agent =
                |agent: &str, action: &str, ok: bool, error: Option<&str>, at: &str| {
                    if !registration_saved {
                        return;
                    }
                    update_status(&|status| {
                        let mut last = status["mcp"]["last"].clone();
                        if !last.is_object() {
                            last = json!({
                                "action": action,
                                "at": at,
                                "agents": [],
                            });
                        }
                        last["at"] = json!(at);
                        let mut agents = last["agents"].as_array().cloned().unwrap_or_default();
                        agents.retain(|a| a["name"].as_str() != Some(agent));
                        let mut entry = json!({
                            "name": agent,
                            "ok": ok,
                            "action": action,
                        });
                        if let Some(err) = error {
                            entry["error"] = json!(err);
                        }
                        agents.push(entry);
                        last["agents"] = Value::Array(agents);
                        status["mcp"]["last"] = last;
                    });
                };
            match (first, second, third) {
                ("agents", "status", _) => read("status.json"),
                ("agents", "install", _) => read("install.json"),
                ("agents", "uninstall", _) => read("uninstall.json"),
                ("mcp", "enable", _) => {
                    let _g = reg_lock.lock().unwrap();
                    let out = read("mcp-enable.json")?;
                    let enabled = out["enabled"].as_bool().unwrap_or(true);
                    update_status(&|status| {
                        status["mcp"]["enabled"] = json!(enabled);
                        if out["registration_saved"] != false
                            && (out.get("at").is_some() || out.get("agents").is_some())
                        {
                            status["mcp"]["last"] = json!({
                                "action": "enable",
                                "at": out["at"].clone(),
                                "agents": out["agents"].clone(),
                            });
                        }
                    });
                    Ok(out)
                }
                ("mcp", "disable", _) => {
                    let _g = reg_lock.lock().unwrap();
                    let out = read("mcp-disable.json")?;
                    let enabled = out["enabled"].as_bool().unwrap_or(false);
                    update_status(&|status| {
                        status["mcp"]["enabled"] = json!(enabled);
                        if out["registration_saved"] != false
                            && (out.get("at").is_some() || out.get("agents").is_some())
                        {
                            status["mcp"]["last"] = json!({
                                "action": "disable",
                                "at": out["at"].clone(),
                                "agents": out["agents"].clone(),
                            });
                        }
                    });
                    Ok(out)
                }
                ("mcp", "register", agent) => {
                    let _g = reg_lock.lock().unwrap();
                    if dir.join("fail-register-not-found").is_file() {
                        return Err(CliError::answered(ERR_NOT_FOUND, "missing binary"));
                    }
                    if dir.join("fail-register-vendor").is_file() {
                        let msg = "synthetic vendor refusal";
                        persist_last_agent(
                            agent,
                            ACTION_REGISTER,
                            false,
                            Some(msg),
                            "2026-12-16T10:35:00+00:00",
                        );
                        return Err(CliError::answered(ERR_AGENT_COMMAND_FAILED, msg));
                    }
                    if dir.join("fail-register-timeout").is_file() {
                        let msg = "codex mcp add timed out after 30s";
                        persist_last_agent(
                            agent,
                            ACTION_REGISTER,
                            false,
                            Some(msg),
                            "2026-12-16T10:35:00+00:00",
                        );
                        return Err(CliError::answered(ERR_AGENT_COMMAND_FAILED, msg));
                    }
                    persist_last_agent(
                        agent,
                        ACTION_REGISTER,
                        true,
                        None,
                        "2026-12-16T10:35:00+00:00",
                    );
                    Ok(json!({
                        "agent": agent,
                        "action": ACTION_REGISTER,
                        "ok": true,
                        "at": "2026-12-16T10:35:00+00:00",
                        "enabled": read("status.json")?["mcp"]["enabled"],
                        "registration_saved": registration_saved,
                    }))
                }
                ("mcp", "unregister", agent) => {
                    let _g = reg_lock.lock().unwrap();
                    if dir.join("fail-register-vendor").is_file() {
                        let msg = "synthetic vendor refusal";
                        persist_last_agent(
                            agent,
                            ACTION_UNREGISTER,
                            false,
                            Some(msg),
                            "2026-12-16T10:36:00+00:00",
                        );
                        return Err(CliError::answered(ERR_AGENT_COMMAND_FAILED, msg));
                    }
                    persist_last_agent(
                        agent,
                        ACTION_UNREGISTER,
                        true,
                        None,
                        "2026-12-16T10:36:00+00:00",
                    );
                    Ok(json!({
                        "agent": agent,
                        "action": ACTION_UNREGISTER,
                        "ok": true,
                        "at": "2026-12-16T10:36:00+00:00",
                        "enabled": read("status.json")?["mcp"]["enabled"],
                        "registration_saved": registration_saved,
                    }))
                }
                ("mcp", "tools", "show") => {
                    seed_tools_report(&dir);
                    let mut report = read("tools.json")?;
                    report["mcp_enabled"] = read("status.json")?["mcp"]["enabled"].clone();
                    Ok(report)
                }
                ("mcp", "tools", "set") => {
                    let _g = reg_lock.lock().unwrap();
                    apply_tools_spec_to_file(&dir, req.stdin)
                }
                ("app", "open-at-login", _) => Ok(json!({ "open_at_login": third != "off" })),
                ("models", "list", _) => {
                    if dir.join("models.json").is_file() {
                        read("models.json")
                    } else {
                        Ok(json!({ "models": [], "profiles": [] }))
                    }
                }
                _ => Ok(json!({})),
            }
        }
    }

    pub(crate) fn args_log(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("args.log")).unwrap_or_default()
    }

    /// The commands the synthetic CLI received, without the global flags.
    pub(crate) fn commands(dir: &Path) -> Vec<String> {
        args_log(dir)
            .lines()
            .filter_map(|l| l.split_once(" --json ").map(|(_, c)| c.to_owned()))
            .collect()
    }

    pub(crate) fn agents_state(cx: &mut TestAppContext, dir: &Path) -> Entity<AppState> {
        let paths = resolve_paths(&FakePaths::new(dir)).unwrap();
        let handler = synthetic_agents_fake(dir);
        let library = Library::open(dir.join("lib")).unwrap();
        cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(paths, Config::default(), library, handler),
                cx,
            )
        })
    }

    fn draw_twice(visual: &mut gpui::VisualTestContext) {
        visual.update(|window, cx| window.draw(cx).clear(cx));
        visual.update(|window, cx| window.draw(cx).clear(cx));
    }

    fn mount_agents(
        cx: &mut TestAppContext,
        state: Entity<AppState>,
    ) -> (Entity<AgentsView>, &mut gpui::VisualTestContext) {
        cx.update(gpui::init);
        cx.update(crate::ui::theme::init);
        let (view, visual) = cx.add_window_view(|_, _| AgentsView::new(state));
        visual.simulate_resize(gpui::size(gpui::px(900.), gpui::px(1400.)));
        view.update(visual, |this, cx| this.reload(cx));
        visual.run_until_parked();
        draw_twice(visual);
        (view, visual)
    }

    fn has_node(visual: &mut gpui::VisualTestContext, id: &str) -> bool {
        draw_twice(visual);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        tree.nodes
            .iter()
            .any(|node| node.element_id.as_deref() == Some(id))
    }

    fn snapshot_shown_id(debug: &str) -> String {
        let quoted = |s: &str| s.trim().trim_matches('"').to_owned();
        if let Some(inner) = debug
            .strip_prefix("Name(")
            .and_then(|s| s.strip_suffix(')'))
        {
            quoted(inner)
        } else if let Some(inner) = debug
            .strip_prefix("NamedInteger(")
            .and_then(|s| s.strip_suffix(')'))
            && let Some((name, ix)) = inner.rsplit_once(',')
        {
            format!("{}-{}", quoted(name), ix.trim())
        } else {
            debug.to_owned()
        }
    }

    fn click_id(visual: &mut gpui::VisualTestContext, id: &'static str) {
        draw_twice(visual);
        let center = visual
            .debug_bounds(id)
            .or_else(|| {
                visual.update(|window, _| {
                    gpui::base::test_support::snapshots(window)
                        .into_iter()
                        .find(|node| {
                            node.path().last().is_some_and(|part| {
                                let raw = part.to_string();
                                raw == id || snapshot_shown_id(&raw) == id
                            })
                        })
                        .map(|node| node.bounds())
                })
            })
            .unwrap_or_else(|| panic!("missing element bounds for `{id}`"))
            .center();
        visual.simulate_click(center, Default::default());
        visual.run_until_parked();
        draw_twice(visual);
    }

    #[test]
    fn agents_read_by_their_display_names() {
        let s = parse_status(&json!({
            "cli": { "path": "/x/broscribe", "link": { "path": "/l", "state": "ours" } },
            "agents": [
                { "name": "agy", "display_name": "Antigravity CLI", "path": "/b/agy" },
                { "name": "cursor", "path": "/h/.cursor" },
                { "name": "newcomer", "display_name": "", "path": "/b/newcomer" }
            ],
            "mcp": { "enabled": false }
        }))
        .unwrap();
        let names: Vec<&str> = s.agents.iter().map(|a| a.display_name.as_str()).collect();
        assert_eq!(names, ["Antigravity CLI", "Cursor", "newcomer"]);
    }

    #[test]
    fn tools_summary_formats_tokens_once_across_locales() {
        let summary = McpToolsSummary {
            preset: McpToolsPreset::Basic,
            enabled_count: 12,
            total_count: 197,
            tokens: 1800,
            defaulted_from_upgrade: false,
        };
        assert_eq!(
            AgentsView::format_tools_summary(Locale::EnUs, &summary),
            "Basic · 12 of 197 tools · about 1.8k tokens"
        );
        assert_eq!(
            AgentsView::format_tools_summary(Locale::FrFr, &summary),
            "De base · 12 sur 197 outils · environ 1,8\u{a0}k jetons"
        );
        assert_eq!(
            AgentsView::format_tools_summary(Locale::PtBr, &summary),
            "Básicas · 12 de 197 ferramentas · cerca de 1,8 mil tokens"
        );
    }

    #[test]
    fn mcp_command_quotes_the_executable_for_the_host_shell() {
        let path = r"C:\Program Files\Scribe's\broscribe.exe";
        assert_eq!(
            mcp_command(path, HostPlatform::Windows),
            r"& 'C:\Program Files\Scribe''s\broscribe.exe' mcp"
        );
        assert_eq!(
            mcp_command(r"C:\Scribe\broscribe.exe", HostPlatform::Windows),
            r"C:\Scribe\broscribe.exe mcp"
        );
        assert_eq!(
            mcp_command("/opt/Scribe's/bin/broscribe", HostPlatform::Linux),
            r"'/opt/Scribe'\''s/bin/broscribe' mcp"
        );
    }

    #[test]
    fn parse_status_reads_the_tools_summary_and_rejects_unrelated_payloads() {
        let full = parse_status(&json!({
            "cli": {
                "path": "/bin/broscribe",
                "link": { "path": "/local/bin/broscribe", "state": "ours" }
            },
            "agents": [{ "name": "agy", "display_name": "Antigravity CLI", "path": "/bin/agy" }],
            "skills": [{
                "target": "agents",
                "path": "/home/.agents/skills/broscribe/SKILL.md",
                "state": "current",
                "layout": "canonical"
            }],
            "skill_enabled": true,
            "mcp": {
                "enabled": true,
                "tools": {
                    "preset": "read",
                    "enabled_count": 48,
                    "total_count": 197,
                    "tokens": 6400,
                    "defaulted_from_upgrade": true
                },
                "last": {
                    "action": "register",
                    "at": "2026-12-16T09:00:00+00:00",
                    "agents": [{ "name": "claude", "ok": true, "action": "register" }]
                }
            }
        }))
        .expect("full status");
        assert!(full.skill_enabled);
        let tools = full.mcp.tools.as_ref().expect("tools summary");
        assert_eq!(tools.preset, McpToolsPreset::Read);
        assert_eq!(tools.enabled_count, 48);
        assert_eq!(tools.total_count, 197);
        assert_eq!(tools.tokens, 6400);
        assert!(tools.defaulted_from_upgrade);

        assert_eq!(parse_status(&json!({ "providers": [] })), None);
    }

    #[gpui::test]
    fn install_uninstall_details_and_legacy_gemini_hiding(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = agents_state(cx, dir.path());
        let (view, visual) = mount_agents(cx, state);

        // Initial: skill off, foreign claude conflict (skills[1]) shown cleanly without already_exists error noise.
        assert!(has_node(visual, "agents-skill-conflict-1"));
        click_id(visual, "agents-skill-switch");
        assert!(commands(dir.path()).iter().any(|c| c == "agents install"));
        assert!(view.read_with(visual, |v, _| {
            let s = v.status().unwrap().as_ref().unwrap();
            skill_switch_on(s)
        }));

        // Expand Details: Shared folder + Claude Code (Name in use) + Codex (Reads it directly) visible, Gemini hidden.
        click_id(visual, "agents-skill-details");
        assert!(has_node(visual, "agents-details-intro"));
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        let dump = tree
            .nodes
            .iter()
            .map(|n| n.name.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(dump.contains("Shared folder"), "{dump}");
        assert!(dump.contains("Claude Code"), "{dump}");
        assert!(dump.contains("Codex"), "{dump}");
        assert!(dump.contains("Reads it directly"), "{dump}");
        assert!(!dump.contains("Gemini CLI"), "{dump}");

        // Outdated skill shows Update skill button inside Details.
        let mut outdated: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("status.json")).unwrap())
                .unwrap();
        outdated["skills"][0]["state"] = "outdated".into();
        outdated["skill_enabled"] = true.into();
        std::fs::write(dir.path().join("status.json"), outdated.to_string()).unwrap();
        view.update(visual, |v, cx| v.reload(cx));
        visual.run_until_parked();
        assert!(has_node(visual, "agents-update-skill"));
        click_id(visual, "agents-update-skill");
        assert_eq!(
            commands(dir.path())
                .iter()
                .filter(|c| *c == "agents install")
                .count(),
            2
        );

        // Windows unsupported link hides Terminal command row and chooses skill-only off message.
        let win_status = json!({
            "cli": { "path": "C:\\broscribe.exe", "link": { "path": "", "state": "unsupported" } },
            "agents": [],
            "skills": [{ "target": "agents", "path": "C:\\skills\\SKILL.md", "state": "missing" }],
            "skill_enabled": false,
            "mcp": { "enabled": false }
        });
        std::fs::write(dir.path().join("status.json"), win_status.to_string()).unwrap();
        view.update(visual, |v, cx| v.reload(cx));
        visual.run_until_parked();
        draw_twice(visual);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        let dump = tree
            .nodes
            .iter()
            .map(|n| n.name.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(dump.contains("no agent has the BroScribe skill."), "{dump}");
        assert!(!dump.contains("Terminal command"), "{dump}");
    }

    #[gpui::test]
    fn partial_skill_removal_reports_access_and_retries_uninstall(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = agents_state(cx, dir.path());
        let path = dir.path().join("status.json");
        let mut status: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        // The CLI saved the opt-out, but failed to remove the terminal link.
        status["cli"]["link"]["state"] = LINK_OURS.into();
        std::fs::write(&path, status.to_string()).unwrap();
        let (view, visual) = mount_agents(cx, state);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree.nodes[tree.find("mcp-off-note")]
                .name
                .contains("terminal command")
        );
        assert!(
            tree.nodes[tree.find("agents-skill-status")]
                .name
                .contains("retry removal")
        );
        click_id(visual, "agents-skill-switch");
        assert_eq!(commands(dir.path()), ["agents status", "agents uninstall"]);
        assert_eq!(
            view.read_with(visual, |v, _| v.privacy_summary()),
            AiToolsPrivacyState::Off
        );

        // The inverse failure removes the link but leaves automatic installation on.
        status["cli"]["link"]["state"] = "missing".into();
        status["skill_enabled"] = true.into();
        std::fs::write(&path, status.to_string()).unwrap();
        view.update(visual, |v, cx| v.reload(cx));
        visual.run_until_parked();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree.nodes[tree.find("agents-skill-status")]
                .name
                .contains("prevent installation")
        );
        click_id(visual, "agents-skill-switch");
        assert_eq!(commands(dir.path()).last().unwrap(), "agents uninstall");
    }

    #[gpui::test]
    fn mcp_switch_keeps_keyboard_focus_while_access_changes(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = agents_state(cx, dir.path());
        let (view, visual) =
            kit::root_window(cx, 900., 1400., |_, cx| cx.new(|_| AgentsView::new(state)));
        view.update(visual, |v, cx| v.reload(cx));
        visual.run_until_parked();
        draw_twice(visual);
        assert!(kit::tab_to(visual, "Let apps connect"));
        let switch = visual.update(|w, cx| w.focused(cx).unwrap());
        view.update(visual, |v, cx| {
            v.running = Some(AgentsAction::EnableMcp);
            cx.notify();
        });
        assert!(has_node(visual, "mcp-access-pending"));
        assert!(!has_node(visual, "mcp-off-note"));
        assert!(!has_node(visual, "mcp-switch-state"));
        view.update(visual, |v, cx| {
            v.running = None;
            cx.notify();
        });
        draw_twice(visual);
        assert!(visual.update(|w, _| switch.is_focused(w)));
        let keystroke = gpui::Keystroke::parse("space").unwrap();
        visual.simulate_event(KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        visual.simulate_event(gpui::KeyUpEvent { keystroke });
        visual.run_until_parked();
        assert!(has_node(visual, "mcp-choose-tools"));
        assert!(visual.update(|w, _| switch.is_focused(w)));
    }

    #[gpui::test]
    fn removing_one_agent_preserves_bulk_results_and_failed_removals_are_retryable(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = agents_state(cx, dir.path());
        let path = dir.path().join("mcp-enable.json");
        let mut enabled: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        enabled["agents"][1] = json!({"name":"codex","ok":true});
        std::fs::write(path, enabled.to_string()).unwrap();
        // The status refresh after disabling still reads the older registration file.
        let path = dir.path().join("mcp-disable.json");
        let mut disabled: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        disabled["at"] = json!("2026-12-17T12:00:00Z");
        disabled["registration_saved"] = json!(false);
        std::fs::write(path, disabled.to_string()).unwrap();
        let (_, visual) = mount_agents(cx, state);
        click_id(visual, "mcp-switch");
        click_id(visual, "mcp-agent-claude");
        let failure = dir.path().join("fail-register-vendor");
        std::fs::write(&failure, b"").unwrap();
        click_id(visual, "mcp-agent-codex");
        std::fs::remove_file(failure).unwrap();
        click_id(visual, "mcp-agent-codex");
        click_id(visual, "mcp-switch");
        assert!(!has_node(visual, "mcp-choose-tools"));
        // The bulk disable failed for Codex. Retry without enabling MCP.
        click_id(visual, "mcp-agent-codex");
        let ops: Vec<_> = commands(dir.path())
            .into_iter()
            .filter(|c| c.starts_with("mcp "))
            .collect();
        assert_eq!(
            ops,
            [
                "mcp enable",
                "mcp unregister claude",
                "mcp unregister codex",
                "mcp unregister codex",
                "mcp disable",
                "mcp unregister codex"
            ]
        );
    }

    #[gpui::test]
    fn skill_setting_failure_maps_unreadable_config_to_user_text(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = agents_state(cx, dir.path());
        let status: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("status.json")).unwrap())
                .unwrap();
        std::fs::write(
            dir.path().join("install.json"),
            json!({
                "results": [{
                    "item": "setting:skill_enabled",
                    "path": "/private/profile/config.toml",
                    "ok": false,
                    "error": "read /private/profile/config.toml: invalid toml",
                    "error_code": "config"
                }],
                "status": status
            })
            .to_string(),
        )
        .unwrap();

        let (_view, visual) = mount_agents(cx, state);
        click_id(visual, "agents-skill-switch");
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        let err_node = &tree.nodes[tree.find("agents-skill-error")];
        assert!(
            err_node.name.contains("the saved skill setting"),
            "{}",
            err_node.name
        );
        assert!(
            !err_node.name.contains("/private/profile/config.toml"),
            "{}",
            err_node.name
        );
        assert!(!err_node.name.contains("(config)"), "{}", err_node.name);
    }

    #[gpui::test]
    fn mcp_switch_per_agent_registration_errors_and_copy(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = agents_state(cx, dir.path());
        let (view, visual) = mount_agents(cx, state);
        assert!(has_node(visual, "mcp-off-note"));
        assert!(!has_node(visual, "mcp-choose-tools"));

        // A refresh locks the switch. Enable must then pick up a CLI selection
        // made after this screen read Basic, even during vendor registration.
        view.update(visual, |v, cx| {
            v.reload(cx);
            v.toggle_mcp(true, cx);
            assert!(v.running().is_none());
        });
        visual.run_until_parked();
        let status_path = dir.path().join("status.json");
        let mut status: Value =
            serde_json::from_slice(&std::fs::read(&status_path).unwrap()).unwrap();
        status["mcp"]["tools"]["preset"] = "all".into();
        status["mcp"]["tools"]["enabled_count"] = 6.into();
        std::fs::write(status_path, status.to_string()).unwrap();
        click_id(visual, "mcp-switch");
        assert!(commands(dir.path()).iter().any(|c| c == "mcp enable"));
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree.nodes[tree.find("mcp-tools-summary")]
                .name
                .starts_with("All · 6 of 6")
        );
        assert!(!has_node(visual, "mcp-upgrade-notice"));
        assert!(has_node(visual, "mcp-choose-tools"));
        assert!(has_node(visual, "mcp-last-change"));
        assert!(has_node(visual, "mcp-other-disclosure"));

        // Claude registered initially by fake `mcp enable`: clicking its button unregisters it.
        click_id(visual, "mcp-agent-claude");
        assert!(
            commands(dir.path())
                .iter()
                .any(|c| c == "mcp unregister claude")
        );

        // Re-register Claude; simulate not_found error.
        std::fs::write(dir.path().join("fail-register-not-found"), b"").unwrap();
        click_id(visual, "mcp-agent-claude");
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        let err = &tree.nodes[tree.find("mcp-error")];
        assert!(err.name.contains("Claude Code command"), "{}", err.name);
        std::fs::remove_file(dir.path().join("fail-register-not-found")).unwrap();

        // Successful register clears error.
        click_id(visual, "mcp-agent-claude");
        assert!(!has_node(visual, "mcp-error"));
        assert!(
            commands(dir.path())
                .iter()
                .any(|c| c == "mcp register claude")
        );

        // Vendor refusal never echoes raw stderr and shows safe guidance.
        std::fs::write(dir.path().join("fail-register-vendor"), b"").unwrap();
        click_id(visual, "mcp-agent-codex");
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        let err = &tree.nodes[tree.find("mcp-error")];
        assert!(
            !err.name.contains("synthetic vendor refusal"),
            "{}",
            err.name
        );
        assert!(
            err.name
                .contains(i18n::t_in(Locale::EnUs, Key::SettingsAiToolsCheckTool)),
            "{}",
            err.name
        );
        std::fs::remove_file(dir.path().join("fail-register-vendor")).unwrap();

        // Vendor timeout adds localized timed-out sentence without raw stderr.
        std::fs::write(dir.path().join("fail-register-timeout"), b"").unwrap();
        click_id(visual, "mcp-agent-codex");
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        let err = &tree.nodes[tree.find("mcp-error")];
        assert!(!err.name.contains("codex mcp add"), "{}", err.name);
        assert!(
            err.name
                .contains(i18n::t_in(Locale::EnUs, Key::SettingsAiToolsTimedOut)),
            "{}",
            err.name
        );
        assert!(
            err.name
                .contains(i18n::t_in(Locale::EnUs, Key::SettingsAiToolsCheckTool)),
            "{}",
            err.name
        );
        std::fs::remove_file(dir.path().join("fail-register-timeout")).unwrap();

        // A successful registration survives the status refresh even if only
        // the older failure is on disk. Removing it still has to be possible.
        std::fs::write(dir.path().join("fail-save-registration"), b"").unwrap();
        click_id(visual, "mcp-agent-codex");
        assert!(!has_node(visual, "mcp-error"));
        std::fs::remove_file(dir.path().join("fail-save-registration")).unwrap();

        // Only the shell command quotes the executable path.
        let spaced = "/Applications/Synthetic Scribe.app/Contents/MacOS/broscribe";
        view.update(visual, |v, cx| {
            v.status.as_mut().unwrap().as_mut().unwrap().cli = spaced.into();
            cx.notify();
        });
        click_id(visual, "mcp-other-disclosure");
        assert!(has_node(visual, "mcp-copy-command"));
        click_id(visual, "mcp-copy-command");
        let expected_cmd = match NativePlatform::host_platform() {
            HostPlatform::Windows => format!("& '{spaced}' mcp"),
            _ => format!("'{spaced}' mcp"),
        };
        let clip_cmd = visual
            .update(|_, cx| cx.read_from_clipboard())
            .and_then(|item| item.text().map(|s| s.to_string()));
        assert_eq!(clip_cmd.as_deref(), Some(expected_cmd.as_str()));

        click_id(visual, "mcp-copy-json");
        let clip_json = visual
            .update(|_, cx| cx.read_from_clipboard())
            .and_then(|item| item.text().map(|s| s.to_string()));
        let copied: Value = serde_json::from_str(&clip_json.unwrap()).unwrap();
        assert_eq!(
            copied["mcpServers"]["broscribe"],
            json!({"command": spaced, "args": ["mcp"]})
        );

        // The global switch changed in another client before the removal.
        let path = dir.path().join("status.json");
        let mut status: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        status["mcp"]["enabled"] = false.into();
        std::fs::write(path, status.to_string()).unwrap();
        click_id(visual, "mcp-agent-codex");
        assert!(
            commands(dir.path())
                .iter()
                .any(|c| c == "mcp unregister codex")
        );
        assert!(has_node(visual, "mcp-off-note"));
        assert!(!has_node(visual, "mcp-choose-tools"));
    }

    #[gpui::test]
    fn choose_tools_presets_search_toggles_errors_and_locales(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = agents_state(cx, dir.path());
        let mut status: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("status.json")).unwrap())
                .unwrap();
        status["mcp"]["enabled"] = true.into();
        std::fs::write(dir.path().join("status.json"), status.to_string()).unwrap();

        seed_tools_report(dir.path());
        let mut tools: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("tools.json")).unwrap()).unwrap();
        tools["defaulted_from_upgrade"] = true.into();
        tools["unknown_tools"] = json!(["removed_legacy_tool"]);
        std::fs::write(dir.path().join("tools.json"), tools.to_string()).unwrap();

        let (view, visual) = mount_agents(cx, state);
        click_id(visual, "mcp-choose-tools");
        assert!(view.read_with(visual, |v, _| v.is_choosing_tools()));
        assert!(commands(dir.path()).iter().any(|c| c == "mcp tools show"));
        assert!(has_node(visual, "mcp-tools-upgrade-banner"));
        assert!(has_node(visual, "mcp-tools-unknown-banner"));

        view.update(visual, |v, cx| {
            v.reload(cx);
            assert!(v.tools_report.is_some() && !v.controls_enabled());
        });
        visual.run_until_parked();

        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree.nodes
                .iter()
                .any(|n| n.name == "get_transcript · reads · 210 tokens")
        );

        // Re-selecting the active Basic preset acknowledges the upgrade.
        click_id(visual, "mcp-preset-basic");
        assert!(!has_node(visual, "mcp-tools-upgrade-banner"));
        assert!(!has_node(visual, "mcp-tools-save-error"));
        click_id(visual, "mcp-preset-all");
        assert_eq!(
            view.read_with(visual, |v, _| v.tools_report.as_ref().unwrap().preset),
            McpToolsPreset::All
        );
        // A CLI change while the picker was open must survive the next edit.
        std::fs::remove_file(dir.path().join("tools.json")).unwrap();
        seed_tools_report(dir.path());
        click_id(visual, "mcp-tool-0");
        assert!(has_node(visual, "mcp-tools-save-error"));
        assert_eq!(
            view.read_with(visual, |v, _| v.tools_report.as_ref().unwrap().preset),
            McpToolsPreset::Basic
        );

        // Select Read only via JSON stdin.
        click_id(visual, "mcp-preset-read");
        assert!(
            commands(dir.path())
                .iter()
                .any(|c| c == "mcp tools set --spec-stdin")
        );
        assert_eq!(
            view.read_with(visual, |v, _| v.tools_report.as_ref().unwrap().preset),
            McpToolsPreset::Read
        );
        assert!(!has_node(visual, "mcp-tools-upgrade-banner"));

        // Expand "Editing meetings" and toggle tag_meeting (tool index 5) -> switches to Custom.
        click_id(visual, "mcp-tool-group-toggle-2");
        click_id(visual, "mcp-tool-5");
        assert_eq!(
            view.read_with(visual, |v, _| v.tools_report.as_ref().unwrap().preset),
            McpToolsPreset::Custom
        );

        // Removing the extra permission matches Read today, but stays an explicit list.
        click_id(visual, "mcp-tool-5");
        assert_eq!(
            view.read_with(visual, |v, _| v.tools_report.as_ref().unwrap().preset),
            McpToolsPreset::Custom
        );

        // A failed save keeps the last confirmed state and displays an alert.
        std::fs::write(dir.path().join("fail-tools-set"), b"").unwrap();
        click_id(visual, "mcp-preset-all");
        assert!(has_node(visual, "mcp-tools-save-error"));
        assert_eq!(
            view.read_with(visual, |v, _| v.tools_report.as_ref().unwrap().preset),
            McpToolsPreset::Custom
        );
        std::fs::remove_file(dir.path().join("fail-tools-set")).unwrap();

        click_id(visual, "mcp-tools-back");
        assert!(has_node(visual, "mcp-tools-save-error"));
        click_id(visual, "mcp-choose-tools");
        assert!(!has_node(visual, "mcp-tools-save-error"));

        // A search result never grants access to hidden tools in the same group.
        visual.update(|w, cx| {
            let input = view.read(cx).tools_search.clone().unwrap();
            input.update(cx, |input, cx| input.set_value("get_transcript", w, cx));
        });
        visual.run_until_parked();
        assert!(has_node(visual, "mcp-group-title-0"));
        assert!(!has_node(visual, "mcp-tool-group-0"));

        // An unknown query shows the empty state.
        visual.update(|w, cx| {
            let input = view.read(cx).tools_search.clone().unwrap();
            input.update(cx, |input, cx| input.set_value("nonexistent_tool", w, cx));
        });
        visual.run_until_parked();
        assert!(has_node(visual, "mcp-tools-empty"));

        // Clearing search via Back/close leaves search empty on next open.
        click_id(visual, "mcp-tools-back");
        assert!(!view.read_with(visual, |v, _| v.is_choosing_tools()));
        click_id(visual, "mcp-choose-tools");
        assert!(!has_node(visual, "mcp-tools-empty"));

        for (locale, spoken) in [
            (Locale::FrFr, "get_transcript · lit · 210 jetons"),
            (Locale::PtBr, "get_transcript · lê · 210 tokens"),
        ] {
            visual.update(|_, cx| {
                let _ = i18n::apply_locale(locale, cx);
            });
            visual.run_until_parked();
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            assert!(tree.nodes.iter().any(|n| n.name == spoken), "{spoken}");
        }

        // MCP can be disabled by a different client before opening the picker.
        click_id(visual, "mcp-tools-back");
        status["mcp"]["enabled"] = false.into();
        std::fs::write(dir.path().join("status.json"), status.to_string()).unwrap();
        click_id(visual, "mcp-choose-tools");
        assert!(has_node(visual, "mcp-off-note"));
        assert!(!has_node(visual, "mcp-choose-tools"));
        assert!(visual.update(|w, cx| view.read(cx).view_focus.as_ref().unwrap().is_focused(w)));
    }

    #[gpui::test]
    fn privacy_summary_distinguishes_mcp_command_and_skill_states(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = agents_state(cx, dir.path());
        cx.update(crate::ui::theme::init);
        let (view, visual) = cx.add_window_view(|_, _| AgentsView::new(state));

        view.update(visual, |this, _| {
            assert_eq!(this.privacy_summary(), AiToolsPrivacyState::Loading);
            this.status = Some(Err(AccessFailure::Unexpected));
            assert_eq!(this.privacy_summary(), AiToolsPrivacyState::Unknown);
        });

        let set_status = |view: &Entity<AgentsView>,
                          visual: &mut gpui::VisualTestContext,
                          mcp_enabled: bool,
                          link_state: &str,
                          skill_state: &str| {
            view.update(visual, |this, _| {
                this.status = Some(Ok(AgentsStatus {
                    cli: "/synthetic/broscribe".into(),
                    link_path: "/synthetic/.local/bin/broscribe".into(),
                    link_state: link_state.into(),
                    agents: Vec::new(),
                    skills: vec![SkillTarget {
                        target: "agents".into(),
                        path: "/synthetic/.agents/skills/broscribe/SKILL.md".into(),
                        state: skill_state.into(),
                        layout: Some("canonical".into()),
                    }],
                    skill_enabled: skill_state != SKILL_MISSING,
                    mcp: McpState {
                        enabled: mcp_enabled,
                        tools: None,
                        last: None,
                    },
                }));
            });
        };

        set_status(&view, visual, true, "missing", SKILL_MISSING);
        assert_eq!(
            view.read_with(visual, |this, _| this.privacy_summary()),
            AiToolsPrivacyState::On
        );

        set_status(&view, visual, false, LINK_OURS, SKILL_CURRENT);
        assert_eq!(
            view.read_with(visual, |this, _| this.privacy_summary()),
            AiToolsPrivacyState::CommandAndSkill
        );

        set_status(&view, visual, false, LINK_OURS, SKILL_MISSING);
        assert_eq!(
            view.read_with(visual, |this, _| this.privacy_summary()),
            AiToolsPrivacyState::CommandOnly
        );

        set_status(&view, visual, false, "missing", SKILL_CURRENT);
        assert_eq!(
            view.read_with(visual, |this, _| this.privacy_summary()),
            AiToolsPrivacyState::SkillOnly
        );

        set_status(&view, visual, false, "missing", SKILL_MISSING);
        assert_eq!(
            view.read_with(visual, |this, _| this.privacy_summary()),
            AiToolsPrivacyState::Off
        );
    }

    #[gpui::test]
    fn retained_errors_and_results_follow_language_changes_without_rerunning(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = agents_state(cx, dir.path());
        let mut status: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("status.json")).unwrap())
                .unwrap();
        status["mcp"]["enabled"] = true.into();
        status["mcp"]["last"] = json!({
            "action": "enable",
            "at": "2026-12-16T10:30:00+00:00",
            "agents": [
                {
                    "name": "codex",
                    "ok": false,
                    "error": "synthetic vendor refusal timed out"
                }
            ]
        });
        std::fs::write(dir.path().join("status.json"), status.to_string()).unwrap();

        let (view, visual) = mount_agents(cx, state);
        visual.update(|_, cx| {
            let _ = i18n::apply_locale(Locale::EnUs, cx);
        });
        visual.run_until_parked();

        // Trigger skill item failure (unclassified error must not echo raw text).
        std::fs::write(
            dir.path().join("install.json"),
            json!({
                "results": [{
                    "item": "skill:agents",
                    "path": "/private/skill",
                    "ok": false,
                    "error": "raw filesystem detail"
                }],
                "status": status
            })
            .to_string(),
        )
        .unwrap();
        click_id(visual, "agents-skill-switch");

        // Trigger MCP vendor timeout error.
        std::fs::write(dir.path().join("fail-register-timeout"), b"").unwrap();
        click_id(visual, "mcp-agent-codex");
        std::fs::remove_file(dir.path().join("fail-register-timeout")).unwrap();

        // Trigger MCP not_found error on a separate saved notice via direct state update
        // after checking vendor timeout across locales.
        let before_cmds = commands(dir.path()).len();

        let check_locale = |visual: &mut gpui::VisualTestContext, locale: Locale| {
            visual.update(|_, cx| {
                let _ = i18n::apply_locale(locale, cx);
            });
            visual.run_until_parked();
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            let skill_err = &tree.nodes[tree.find("agents-skill-error")].name;
            assert!(
                !skill_err.contains("raw filesystem detail"),
                "{locale:?}: {skill_err}"
            );
            let mcp_err = &tree.nodes[tree.find("mcp-error")].name;
            assert!(!mcp_err.contains("codex mcp add"), "{locale:?}: {mcp_err}");
            assert!(
                mcp_err.contains(i18n::t_in(locale, Key::SettingsAiToolsTimedOut)),
                "{locale:?}: {mcp_err}"
            );
            assert!(
                mcp_err.contains(i18n::t_in(locale, Key::SettingsAiToolsCheckTool)),
                "{locale:?}: {mcp_err}"
            );
            let row_note = &tree.nodes[tree.find("mcp-agent-note-1")].name;
            assert!(
                !row_note.contains("synthetic vendor refusal"),
                "{locale:?}: {row_note}"
            );
            assert!(
                row_note.contains(i18n::t_in(locale, Key::SettingsAiToolsCheckTool)),
                "{locale:?}: {row_note}"
            );
        };

        check_locale(visual, Locale::EnUs);
        check_locale(visual, Locale::FrFr);
        check_locale(visual, Locale::PtBr);
        assert_eq!(commands(dir.path()).len(), before_cmds);

        // Verify Choose tools save error and status error also switch languages without rerunning.
        seed_tools_report(dir.path());
        click_id(visual, "mcp-choose-tools");
        std::fs::write(dir.path().join("fail-tools-set"), b"").unwrap();
        click_id(visual, "mcp-preset-all");
        std::fs::remove_file(dir.path().join("fail-tools-set")).unwrap();
        let before_tools_cmds = commands(dir.path()).len();

        for locale in [Locale::EnUs, Locale::FrFr, Locale::PtBr] {
            visual.update(|_, cx| {
                let _ = i18n::apply_locale(locale, cx);
            });
            visual.run_until_parked();
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            let save_err = &tree.nodes[tree.find("mcp-tools-save-error")].name;
            assert!(
                save_err.contains(i18n::t_in(locale, Key::SettingsAiToolsChooseSaveFailed)),
                "{locale:?}: {save_err}"
            );
        }
        assert_eq!(commands(dir.path()).len(), before_tools_cmds);

        // Verify status load error and MCP not_found notice switch languages.
        click_id(visual, "mcp-tools-back");
        view.update(visual, |this, cx| {
            this.status = Some(Err(AccessFailure::Unexpected));
            this.mcp_notice = Some(McpNotice::Register {
                agent: "claude".into(),
                error: CliError::answered(ERR_NOT_FOUND, "missing"),
            });
            cx.notify();
        });
        let before_status_cmds = commands(dir.path()).len();
        for locale in [Locale::EnUs, Locale::FrFr, Locale::PtBr] {
            visual.update(|_, cx| {
                let _ = i18n::apply_locale(locale, cx);
            });
            visual.run_until_parked();
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            assert!(!tree.nodes.iter().any(|node| matches!(
                node.element_id.as_deref(),
                Some("agents-skill-state" | "mcp-switch-state")
            )));
            let status_err = &tree.nodes[tree.find("agents-status-error")].name;
            assert!(
                status_err.contains(i18n::t_in(locale, Key::SettingsAiToolsCheckFailed)),
                "{locale:?}: {status_err}"
            );
            assert!(
                status_err.contains(i18n::t_in(locale, Key::CommonUnexpectedAnswer)),
                "{locale:?}: {status_err}"
            );
            let mcp_err = &tree.nodes[tree.find("mcp-error")].name;
            assert!(
                mcp_err.contains(&i18n::fmt_in(
                    locale,
                    Key::SettingsAiToolsMcpAgentNotFoundCause,
                    &[("agent", "Claude Code")],
                )),
                "{locale:?}: {mcp_err}"
            );
        }
        assert_eq!(commands(dir.path()).len(), before_status_cmds);
    }
}
