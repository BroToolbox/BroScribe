//! Agent access: the shared view of Settings' AI tools pane and the setup
//! assistant's AI tools step (design §4.1 step 11).
//!
//! Every action is a `broscribe` CLI child off the UI thread: `agents
//! status|install|uninstall` (the Terminal command link and the agent
//! skill) and `mcp enable|disable` (the MCP gate plus registration with the
//! detected agent CLIs). The MCP switch gates agent access through MCP only;
//! the installed CLI skill works without it. `mcp enable` always registers
//! again, so "Register again" runs it too. Controls are
//! disabled while a command runs; the view redraws only when an answer
//! arrives.
//!
//! Mounting: `cx.new(|_| AgentsView::new(state))`, then
//! [`AgentsView::reload`] whenever it is shown.

use std::borrow::Cow;
use std::ffi::OsString;

use crate::ui::kit::Button;
use crate::ui::kit::Switch;
use gpui::component::button::ButtonVariants as _;
use gpui::component::{ActiveTheme as _, Disableable as _, Sizable as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, ClickEvent, ClipboardItem, Context, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, Role, StatefulInteractiveElement as _, Styled as _, Window, div,
};
use serde_json::Value;

use crate::i18n::{self, Key, Locale};
use crate::jobs::{ChildKind, CliError, failure_text};
use crate::state::AppState;
use crate::ui::kit::{self, StatusKind};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{Spoken as _, text_line};
use crate::views::settings::{args, muted, reload_config, row};

/// An agent CLI `agents status` detected.
#[derive(Clone, Debug, PartialEq)]
pub struct DetectedAgent {
    /// The registry id (`claude`, `agy`).
    pub name: String,
    /// What people call it (`display_name`; else the registry's, else the id).
    pub display_name: String,
    pub path: String,
}

/// One agent-skill target (`agents`, `claude`) and its state (`missing`,
/// `current`, `outdated`, `foreign`).
#[derive(Clone, Debug, PartialEq)]
pub struct SkillTarget {
    pub target: String,
    pub path: String,
    pub state: String,
}

/// `broscribe agents status --json`.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentsStatus {
    /// The CLI the link, the skill and registrations point at.
    pub cli: String,
    pub link_path: String,
    /// `missing`, `ours`, `other` or `unsupported` (no link off macOS and
    /// Linux).
    pub link_state: String,
    pub agents: Vec<DetectedAgent>,
    pub skills: Vec<SkillTarget>,
    pub mcp_enabled: bool,
    /// The saved result of the last `mcp enable|disable|register|unregister`
    /// (`mcp.last`): what the vendor commands answered then, not live
    /// registration state.
    pub last_registration: Option<LastRegistration>,
}

/// `mcp.last` of `agents status`.
#[derive(Clone, Debug, PartialEq)]
pub struct LastRegistration {
    /// `enable`, `disable`, `register`, or `unregister`.
    pub action: String,
    /// RFC 3339.
    pub at: String,
    pub agents: Vec<AgentResult>,
}

/// One item of `agents install|uninstall` (`link`, `skill:agents`,
/// `skill:claude`).
#[derive(Clone, Debug, PartialEq)]
pub struct ItemResult {
    pub item: String,
    pub path: String,
    pub error: Option<String>,
    pub error_code: Option<String>,
    /// Why an item that did not fail was left out (`unsupported`: this
    /// system has no such item); `None` when it was done.
    pub skipped: Option<String>,
}

/// One agent's `mcp enable|disable|register|unregister` outcome.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentResult {
    pub name: String,
    pub error: Option<String>,
    pub action: Option<String>,
}

/// The last `mcp enable|disable` answer.
#[derive(Clone, Debug, PartialEq)]
pub struct McpOutcome {
    pub enabled: bool,
    pub at: Option<String>,
    pub agents: Vec<AgentResult>,
}

/// A command the view runs; one at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentsAction {
    Install,
    Uninstall,
    EnableMcp,
    DisableMcp,
}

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

impl AgentsAction {
    fn args(self) -> Vec<OsString> {
        match self {
            Self::Install => args(["agents", "install"]),
            Self::Uninstall => args(["agents", "uninstall"]),
            Self::EnableMcp => args(["mcp", "enable"]),
            Self::DisableMcp => args(["mcp", "disable"]),
        }
    }
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or("").to_owned()
}

/// A row's failure; `None` when `ok` (done or `skipped`).
fn error_of(v: &Value) -> Option<String> {
    if v["ok"].as_bool() == Some(true) {
        return None;
    }
    // Without words of its own the cause is left out, never "failed".
    Some(v["error"].as_str().unwrap_or("").trim().to_owned())
}

/// `agents status`; `None` when the answer is not one.
pub fn parse_status(v: &Value) -> Option<AgentsStatus> {
    let cli = v["cli"]["path"].as_str()?.to_owned();
    let link = &v["cli"]["link"];
    let list = |key: &str| v[key].as_array().cloned().unwrap_or_default();
    Some(AgentsStatus {
        cli,
        link_path: text(&link["path"]),
        link_state: text(&link["state"]),
        agents: list("agents")
            .iter()
            .filter_map(|a| {
                let name = a["name"].as_str()?.to_owned();
                Some(DetectedAgent {
                    display_name: a["display_name"]
                        .as_str()
                        .filter(|d| !d.trim().is_empty())
                        .map_or_else(|| tool_name(&name).into_owned(), str::to_owned),
                    name,
                    path: text(&a["path"]),
                })
            })
            .collect(),
        skills: list("skills")
            .iter()
            .filter_map(|s| {
                Some(SkillTarget {
                    target: s["target"].as_str()?.to_owned(),
                    path: text(&s["path"]),
                    state: text(&s["state"]),
                })
            })
            .collect(),
        mcp_enabled: v["mcp"]["enabled"].as_bool().unwrap_or(false),
        last_registration: parse_last(&v["mcp"]["last"]),
    })
}

/// `{action, at, agents}`; `None` when absent (`null`) or not one.
fn parse_last(v: &Value) -> Option<LastRegistration> {
    Some(LastRegistration {
        action: v["action"].as_str()?.to_owned(),
        at: text(&v["at"]),
        agents: agent_results(&v["agents"]),
    })
}

/// `[{name, ok, error, action?}]` rows; rows without a name are skipped.
fn agent_results(v: &Value) -> Vec<AgentResult> {
    v.as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|r| {
                    Some(AgentResult {
                        name: r["name"].as_str()?.to_owned(),
                        error: error_of(r),
                        action: r["action"].as_str().map(str::to_owned),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `agents install|uninstall`: per-item results and the status after them.
pub fn parse_items(v: &Value) -> (Vec<ItemResult>, Option<AgentsStatus>) {
    let items = v["results"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|r| {
                    Some(ItemResult {
                        item: r["item"].as_str()?.to_owned(),
                        path: text(&r["path"]),
                        error: error_of(r),
                        error_code: r["error_code"].as_str().map(str::to_owned),
                        skipped: r["skipped"].as_str().map(str::to_owned),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    (items, parse_status(&v["status"]))
}

/// `mcp enable|disable`; `None` when the answer has no `enabled` flag.
pub fn parse_mcp(v: &Value) -> Option<McpOutcome> {
    Some(McpOutcome {
        enabled: v["enabled"].as_bool()?,
        at: v["at"].as_str().map(str::to_owned),
        agents: agent_results(&v["agents"]),
    })
}

/// `'…'`-quotes `s` for a POSIX shell when needed.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+:@,".contains(c))
    {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// An `agents install|uninstall` item (`link`, `skill:<target>`,
/// `setting:skill_enabled`) as people read it.
fn item_label_in(locale: Locale, item: &str) -> Cow<'static, str> {
    match item {
        "link" => i18n::t_in(locale, Key::FeedbackSettingsTerminal).into(),
        "skill:agents" => i18n::t_in(locale, Key::FeedbackSettingsSkill).into(),
        "setting:skill_enabled" => i18n::t_in(locale, Key::FeedbackSettingsSavedSkill).into(),
        other => match other.strip_prefix("skill:") {
            Some(id) => i18n::fmt_in(
                locale,
                Key::FeedbackSettingsToolSkill,
                &[("tool", &tool_name(id))],
            )
            .into(),
            None => other.to_owned().into(),
        },
    }
}

/// A skill folder (`agents` or an agent id) as people read it.
fn skill_label_in(locale: Locale, target: &str) -> Cow<'static, str> {
    match target {
        "agents" => i18n::t_in(locale, Key::FeedbackSettingsSkill).into(),
        id => i18n::fmt_in(locale, Key::AiToolsSkillFor, &[("tool", &tool_name(id))]).into(),
    }
}

/// BroScribe's agent registry, the one the CLI embeds.
const AGENTS_TOML: &str = include_str!("../../../../broscribe-cli/assets/agents.toml");

/// The `name` of the `[[agent]]` whose `id` is `id` in [`AGENTS_TOML`]
/// (each `id = "…"` line comes before its `name = "…"` line).
fn registry_name(id: &str) -> Option<&'static str> {
    let quoted = |line: &'static str, key: &str| {
        line.strip_prefix(key)?
            .trim_start()
            .strip_prefix('=')?
            .trim()
            .strip_prefix('"')?
            .strip_suffix('"')
    };
    let mut current = None;
    for line in AGENTS_TOML.lines().map(str::trim) {
        if line == "[[agent]]" {
            current = None;
        } else if let Some(found) = quoted(line, "id") {
            current = Some(found);
        } else if let Some(name) = quoted(line, "name")
            && current == Some(id)
        {
            return Some(name);
        }
    }
    None
}

/// An agent id's display name from BroScribe's agent registry; the id
/// itself when the registry does not know it.
fn tool_name(id: &str) -> Cow<'static, str> {
    registry_name(id).map_or_else(|| id.to_owned().into(), Cow::Borrowed)
}

fn item_state(state: &str) -> (StatusKind, Key) {
    match state {
        "ours" | "current" => (StatusKind::Done, Key::AiToolsInstalled),
        "outdated" => (StatusKind::Attention, Key::AiToolsOutdated),
        "other" | "foreign" => (StatusKind::Attention, Key::AiToolsForeign),
        _ => (StatusKind::Info, Key::AiToolsMissing),
    }
}

fn installed_item(id: usize, title: &str, state: &str, path: &str, cx: &App) -> gpui::Div {
    let (kind, key) = item_state(state);
    let words = i18n::t(key, cx);
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(kit::status_line(
            ("agents-installed-state", id),
            kind,
            format!("{title} · {words}"),
            cx,
        ))
        .when(!path.is_empty(), |el| {
            el.child(
                div()
                    .id(("agents-installed-path", id))
                    .spoken(Role::Label, path.to_owned())
                    .text_role(TextRole::Mono)
                    .font_family(cx.theme().mono_font_family.clone())
                    .child(gpui::base::SelectableText::new(
                        ("agents-path-text", id),
                        path.to_owned(),
                    )),
            )
        })
}

fn last_change_in(locale: Locale, at: &str) -> Option<String> {
    let at = chrono::DateTime::parse_from_rfc3339(at).ok()?;
    let label = i18n::t_in(locale, Key::FeedbackSettingsLast);
    let when = crate::ui::format::local_date_time_in(locale, &at);
    Some(format!("{label} · {when}"))
}

/// A vendor's MCP reply may quote arbitrary stdout or stderr. Render only
/// recognized causes and safe guidance, including for saved registrations.
fn registration_failure(locale: Locale, what: &str, cause: &str) -> Line {
    let detail = if cause.contains("timed out") {
        i18n::t_in(locale, Key::AiToolsTimedOut)
    } else {
        ""
    };
    (
        true,
        failure_text(what, detail, i18n::t_in(locale, Key::AiToolsCheckTool)),
    )
}

fn mcp_json(cli: &str) -> String {
    serde_json::to_string_pretty(&serde_json::json!({
        "mcpServers": {
            "broscribe": { "command": cli, "args": ["mcp"] }
        }
    }))
    .expect("MCP configuration contains only strings")
}

/// A line of the view: `(is_error, text)`.
pub type Line = (bool, String);

/// Keep failures in their original form until the view knows the current language.
#[derive(Debug)]
pub enum AccessFailure {
    Command(CliError),
    Unexpected,
}

impl AccessFailure {
    fn text_in(&self, locale: Locale, action: Key) -> String {
        let cause = match self {
            Self::Command(error) => error.user_text_in(locale),
            Self::Unexpected => i18n::t_in(locale, Key::CommonUnexpectedAnswer).to_owned(),
        };
        failure_text(i18n::t_in(locale, action), &cause, "")
    }
}

pub struct AgentsView {
    state: gpui::Entity<AppState>,
    status: Option<Result<AgentsStatus, AccessFailure>>,
    in_setup: bool,
    /// Bumped by every status load and command; an older answer is dropped.
    generation: u64,
    running: Option<AgentsAction>,
    items: Option<Result<Vec<ItemResult>, AccessFailure>>,
    mcp: Option<Result<McpOutcome, AccessFailure>>,
    copied: bool,
}

impl AgentsView {
    pub fn new(state: gpui::Entity<AppState>) -> Self {
        Self {
            state,
            status: None,
            in_setup: false,
            generation: 0,
            running: None,
            items: None,
            mcp: None,
            copied: false,
        }
    }

    pub(crate) fn in_setup(mut self) -> Self {
        self.in_setup = true;
        self
    }

    pub fn status(&self) -> Option<&Result<AgentsStatus, AccessFailure>> {
        self.status.as_ref()
    }

    /// The command running, if any.
    pub fn running(&self) -> Option<AgentsAction> {
        self.running
    }

    /// Summary of agent connection state for Settings › Privacy.
    pub(crate) fn privacy_summary(&self) -> AiToolsPrivacyState {
        match &self.status {
            None => AiToolsPrivacyState::Loading,
            Some(Err(_)) => AiToolsPrivacyState::Unknown,
            Some(Ok(status)) => {
                if status.mcp_enabled {
                    return AiToolsPrivacyState::On;
                }
                let has_link = status.link_state == "ours";
                let has_skill = status
                    .skills
                    .iter()
                    .any(|skill| matches!(skill.state.as_str(), "current" | "outdated"));
                match (has_link, has_skill) {
                    (true, true) => AiToolsPrivacyState::CommandAndSkill,
                    (true, false) => AiToolsPrivacyState::CommandOnly,
                    (false, true) => AiToolsPrivacyState::SkillOnly,
                    (false, false) => AiToolsPrivacyState::Off,
                }
            }
        }
    }

    /// Whether the buttons and the switch accept a click.
    pub fn controls_enabled(&self) -> bool {
        self.running.is_none()
    }

    /// The MCP flag from the last answer (`None`: unknown).
    pub fn mcp_enabled(&self) -> Option<bool> {
        match &self.status {
            Some(Ok(s)) => Some(s.mcp_enabled),
            _ => None,
        }
    }

    fn mcp_switch(&self, cx: &Context<Self>) -> Switch {
        let enabled = self.mcp_enabled();
        Switch::new("mcp-switch")
            .accessibility_label(i18n::t(Key::AiToolsMcpLabel, cx))
            .small()
            .checked(enabled.unwrap_or(false))
            .disabled(enabled.is_none() || !self.controls_enabled())
            .on_click(cx.listener(|this, on: &bool, _, cx| this.set_mcp(*on, cx)))
    }

    fn install_label_in(&self, locale: Locale) -> &'static str {
        let key = if self.running == Some(AgentsAction::Install) {
            Key::AiToolsInstalling
        } else if self.link_unsupported() {
            Key::AiToolsInstallSkill
        } else {
            Key::AiToolsInstallBoth
        };
        i18n::t_in(locale, key)
    }

    fn link_unsupported(&self) -> bool {
        matches!(&self.status, Some(Ok(s)) if s.link_state == "unsupported")
    }

    fn can_uninstall(&self) -> bool {
        matches!(&self.status, Some(Ok(s)) if s.link_state == "ours" ||
            s.skills.iter().any(|skill| matches!(skill.state.as_str(), "current" | "outdated")))
    }

    /// Lists the link, skill, agent and MCP state again.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        if self.running.is_some() {
            // The command's own answer brings the state.
            return;
        }
        self.copied = false;
        if matches!(&self.status, Some(Err(_))) {
            self.status = None;
            cx.notify();
        }
        self.generation += 1;
        let generation = self.generation;
        let task = self
            .state
            .read(cx)
            .run_cli(args(["agents", "status"]), ChildKind::Command, cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.status = Some(match result {
                    Ok(v) => parse_status(&v).ok_or(AccessFailure::Unexpected),
                    Err(e) => Err(AccessFailure::Command(e)),
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// `agents install`: the Terminal command link and the agent skill.
    pub fn install(&mut self, cx: &mut Context<Self>) {
        self.run(AgentsAction::Install, cx);
    }

    /// `agents uninstall`: removes only what BroScribe installed.
    pub fn uninstall(&mut self, cx: &mut Context<Self>) {
        if self.can_uninstall() {
            self.run(AgentsAction::Uninstall, cx);
        }
    }

    /// The MCP switch: `mcp enable` or `mcp disable`; nothing when the flag
    /// already reads `on`.
    pub fn set_mcp(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.mcp_enabled().is_none_or(|current| current == on) {
            return;
        }
        self.run(
            if on {
                AgentsAction::EnableMcp
            } else {
                AgentsAction::DisableMcp
            },
            cx,
        );
    }

    /// `mcp enable`, which (re)registers with every detected agent CLI.
    pub fn register(&mut self, cx: &mut Context<Self>) {
        if self.mcp_enabled() == Some(true) {
            self.run(AgentsAction::EnableMcp, cx);
        }
    }

    fn run(&mut self, action: AgentsAction, cx: &mut Context<Self>) {
        if self.running.is_some() {
            return;
        }
        self.running = Some(action);
        self.copied = false;
        self.generation += 1;
        cx.notify();
        let task = self
            .state
            .read(cx)
            .run_cli(action.args(), ChildKind::Command, cx);
        let state = self.state.clone();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            if matches!(action, AgentsAction::EnableMcp | AgentsAction::DisableMcp) {
                // The child saved `[mcp] enabled`.
                cx.update(|cx| reload_config(&state, cx)).await;
            }
            this.update(cx, |this, cx| {
                this.running = None;
                let mut stale = false;
                match action {
                    AgentsAction::Install | AgentsAction::Uninstall => {
                        this.items = Some(match result {
                            Ok(v) => {
                                let (items, status) = parse_items(&v);
                                match status {
                                    Some(status) => this.status = Some(Ok(status)),
                                    None => stale = true,
                                }
                                Ok(items)
                            }
                            Err(e) => {
                                stale = true;
                                Err(AccessFailure::Command(e))
                            }
                        });
                    }
                    AgentsAction::EnableMcp | AgentsAction::DisableMcp => {
                        this.mcp = Some(match result.map(|v| parse_mcp(&v)) {
                            Ok(Some(outcome)) => {
                                match &mut this.status {
                                    Some(Ok(s)) => s.mcp_enabled = outcome.enabled,
                                    _ => stale = true,
                                }
                                Ok(outcome)
                            }
                            Ok(None) => {
                                stale = true;
                                Err(AccessFailure::Unexpected)
                            }
                            Err(e) => {
                                stale = true;
                                Err(AccessFailure::Command(e))
                            }
                        });
                    }
                }
                if stale {
                    this.reload(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The CLI path the status reported, else the one the app runs.
    fn cli_path(&self, cx: &App) -> String {
        match &self.status {
            Some(Ok(s)) if !s.cli.is_empty() => s.cli.clone(),
            _ => self.state.read(cx).cli().cli().display().to_string(),
        }
    }

    fn installed_items(&self, s: &AgentsStatus, cx: &App) -> gpui::Div {
        let locale = i18n::locale(cx);
        let installed_tools = if s.agents.is_empty() {
            i18n::t_in(locale, Key::AiToolsNoneFound).to_owned()
        } else {
            s.agents
                .iter()
                .map(|agent| agent.display_name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        div()
            .flex()
            .flex_col()
            .gap_3()
            .when(!self.link_unsupported(), |el| {
                el.child(installed_item(
                    0,
                    i18n::t_in(locale, Key::FeedbackSettingsTerminal),
                    &s.link_state,
                    &s.link_path,
                    cx,
                ))
            })
            .children(s.skills.iter().enumerate().map(|(i, skill)| {
                installed_item(
                    i + 1,
                    &skill_label_in(locale, &skill.target),
                    &skill.state,
                    &skill.path,
                    cx,
                )
            }))
            .child(kit::fact_row(
                "agents-detected",
                i18n::t_in(locale, Key::AiToolsDetected),
                installed_tools,
                cx,
            ))
    }

    fn foreign_item(&self, item: &str) -> bool {
        let Some(Ok(status)) = &self.status else {
            return false;
        };
        match item {
            "link" => status.link_state == "other",
            skill => skill.strip_prefix("skill:").is_some_and(|target| {
                status
                    .skills
                    .iter()
                    .any(|skill| skill.target == target && skill.state == "foreign")
            }),
        }
    }

    /// The last install or uninstall, one line per item.
    pub fn item_lines_in(&self, locale: Locale) -> Vec<Line> {
        match &self.items {
            None => Vec::new(),
            Some(Err(e)) => vec![(true, e.text_in(locale, Key::FeedbackSettingsAgentAccess))],
            Some(Ok(items)) => items
                .iter()
                .filter(|item| {
                    item.skipped.as_deref() != Some("unsupported")
                        && !(item.error_code.as_deref() == Some("already_exists")
                            && self.foreign_item(&item.item))
                })
                .map(|item| {
                    let label = item_label_in(locale, &item.item);
                    if let Some(cause) = &item.error {
                        // An older CLI may return an unclassified system error.
                        // Report the failed item without echoing that detail.
                        let detail = item.error_code.as_deref().map_or_else(String::new, |code| {
                            crate::jobs::answer_in(locale, code, cause)
                        });
                        return (
                            true,
                            failure_text(
                                &i18n::fmt_in(
                                    locale,
                                    Key::FeedbackSettingsChangeTool,
                                    &[("item", &label)],
                                ),
                                &detail,
                                "",
                            ),
                        );
                    }
                    let message = if item.skipped.is_some() {
                        i18n::fmt_in(locale, Key::AiToolsItemUnavailable, &[("item", &label)])
                    } else {
                        i18n::fmt_in(
                            locale,
                            Key::AiToolsItemDone,
                            &[("item", &label), ("path", &item.path)],
                        )
                    };
                    (false, message)
                })
                .collect(),
        }
    }

    /// The `mcp enable|disable` run here, one line per agent; before one
    /// runs, the saved result of the last one (from `agents status`).
    pub fn mcp_lines_in(&self, locale: Locale) -> Vec<Line> {
        match &self.mcp {
            None => self.last_registration_lines_in(locale),
            Some(Err(e)) => vec![(true, e.text_in(locale, Key::FeedbackSettingsMcpAccess))],
            Some(Ok(outcome)) if outcome.agents.is_empty() => {
                let key = if outcome.enabled {
                    Key::AiToolsMcpEmpty
                } else {
                    Key::AiToolsMcpOff
                };
                vec![(false, i18n::t_in(locale, key).to_owned())]
            }
            Some(Ok(outcome)) => outcome
                .agents
                .iter()
                .map(|a| {
                    let name = tool_name(&a.name);
                    let words = |key| i18n::fmt_in(locale, key, &[("tool", name.as_ref())]);
                    match &a.error {
                        None => {
                            let key = if outcome.enabled {
                                Key::AiToolsRegistered
                            } else {
                                Key::AiToolsUnregistered
                            };
                            (false, words(key))
                        }
                        Some(cause) => {
                            let key = if outcome.enabled {
                                Key::FeedbackSettingsRegister
                            } else {
                                Key::FeedbackSettingsUnregister
                            };
                            registration_failure(locale, &words(key), cause)
                        }
                    }
                })
                .collect(),
        }
    }

    fn last_registration_lines_in(&self, locale: Locale) -> Vec<Line> {
        let Some(Ok(AgentsStatus {
            last_registration: Some(last),
            ..
        })) = &self.status
        else {
            return Vec::new();
        };
        let record_head = match last.action.as_str() {
            "enable" => i18n::t_in(locale, Key::FeedbackSettingsLastOn),
            "disable" => i18n::t_in(locale, Key::FeedbackSettingsLastOff),
            _ => i18n::t_in(locale, Key::FeedbackSettingsLast),
        };
        if last.agents.is_empty() {
            return vec![(
                false,
                i18n::fmt_in(locale, Key::AiToolsLastEmpty, &[("action", record_head)]),
            )];
        }
        last.agents
            .iter()
            .map(|a| {
                let name = tool_name(&a.name);
                let row_head = if a.action.is_some() {
                    i18n::t_in(locale, Key::FeedbackSettingsLast)
                } else {
                    record_head
                };
                let words = |key| {
                    i18n::fmt_in(
                        locale,
                        key,
                        &[("action", row_head), ("tool", name.as_ref())],
                    )
                };
                match &a.error {
                    None => {
                        let key = match a.action.as_deref().unwrap_or(&last.action) {
                            "enable" | "register" => Key::AiToolsLastRegistered,
                            "disable" | "unregister" => Key::AiToolsLastUnregistered,
                            _ => Key::AiToolsLastUpdated,
                        };
                        (false, words(key))
                    }
                    Some(cause) => {
                        registration_failure(locale, &words(Key::FeedbackSettingsToolFailed), cause)
                    }
                }
            })
            .collect()
    }
}

/// `lines` as one named node each, identified as (`prefix`, index): an
/// error is a Failed status line (announced as an alert); the others are
/// status lines of kind `ok`, or labels read in place when `ok` is `None`.
fn lines_el(prefix: &'static str, lines: Vec<Line>, ok: Option<StatusKind>, cx: &App) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .children(
            lines
                .into_iter()
                .enumerate()
                .map(|(i, (error, t))| match (error, ok) {
                    (true, _) => kit::status_line((prefix, i), StatusKind::Failed, t, cx),
                    (false, Some(kind)) => kit::status_line((prefix, i), kind, t, cx),
                    (false, None) => muted((prefix, i), t, cx),
                }),
        )
}

impl Render for AgentsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let mcp_label = i18n::t_in(locale, Key::AiToolsMcpLabel);
        let busy = i18n::t_in(locale, Key::AiToolsBusy);
        let idle = self.controls_enabled();
        let cli = self.cli_path(cx);
        let generic = format!("{} mcp", shell_quote(&cli));
        let copy = generic.clone();
        let group = || {
            if self.in_setup {
                kit::stack()
            } else {
                super::render::settings_group(cx)
            }
        };
        let installation = group()
            .when(!self.in_setup, |el| {
                el.child(crate::ui::heading(
                    "agents-install-heading",
                    i18n::t(Key::AiToolsInstallHeading, cx),
                ))
            })
            // Before the first answer the one line is a wait; afterwards each
            // item's state is read in place, its failures as alerts.
            .map(|el| match &self.status {
                Some(Err(cause)) => el.child(kit::retry_line(
                    "agents-status-error",
                    cause.text_in(locale, Key::FeedbackSettingsTools),
                    cx,
                    |this, _, cx| this.reload(cx),
                )),
                None => el.child(kit::status_line(
                    "agents-status-line-0",
                    StatusKind::Pending,
                    i18n::t(Key::AiToolsChecking, cx),
                    cx,
                )),
                Some(Ok(status)) => el.child(self.installed_items(status, cx)),
            })
            .child(muted(
                "agents-skill-note",
                i18n::t(Key::AiToolsSkillNote, cx),
                cx,
            ))
            .child(
                row()
                    .debug_selector(|| "agents-actions".into())
                    .child(
                        kit::wrapping_action(
                            Button::new("agents-install"),
                            self.install_label_in(locale),
                            kit::CONTROL_MD,
                        )
                        .when(self.in_setup, Button::outline)
                        .when(!self.in_setup, Button::primary)
                        .map(|button| {
                            crate::ui::kit::disable_with_reason(
                                button,
                                !idle || !matches!(&self.status, Some(Ok(_))),
                                if idle {
                                    i18n::t(Key::AiToolsWaitCheck, cx)
                                } else {
                                    busy
                                },
                                cx,
                            )
                        })
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.install(cx))),
                    )
                    .child(
                        kit::wrapping_action(
                            Button::new("agents-uninstall"),
                            i18n::t(
                                if self.link_unsupported() {
                                    Key::AiToolsRemoveSkill
                                } else {
                                    Key::AiToolsRemoveBoth
                                },
                                cx,
                            ),
                            kit::CONTROL_MD,
                        )
                        .outline()
                        .map(|button| {
                            crate::ui::kit::disable_with_reason(
                                button,
                                !idle || !self.can_uninstall(),
                                if idle {
                                    i18n::t(Key::AiToolsNothingToRemove, cx)
                                } else {
                                    busy
                                },
                                cx,
                            )
                        })
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.uninstall(cx))),
                    ),
            )
            .child(lines_el(
                "agents-item-line",
                self.item_lines_in(locale),
                Some(StatusKind::Done),
                cx,
            ));
        let connections = group()
            .when(!self.in_setup, |card| {
                card.child(crate::ui::heading(
                    "agents-connections-heading",
                    i18n::t(Key::AiToolsConnections, cx),
                ))
            })
            .child(
                row()
                    .debug_selector(|| "mcp-actions".into())
                    .child(
                        text_line("agents-mcp-title", Role::Label, mcp_label)
                            .min_w_0()
                            .max_w_full()
                            .whitespace_normal(),
                    )
                    .when_some(self.mcp_enabled(), |row, enabled| {
                        row.child(super::render::switch_with_words(
                            "agents-mcp-state",
                            mcp_label,
                            enabled,
                            self.mcp_switch(cx),
                            cx,
                        ))
                    }),
            )
            .child(muted(
                "agents-mcp-note",
                i18n::t(Key::AiToolsMcpScope, cx),
                cx,
            ))
            .when(self.mcp_enabled() == Some(true), |el| {
                el.child(
                    kit::wrapping_action(
                        Button::new("mcp-register").ghost(),
                        i18n::t(
                            if self.running == Some(AgentsAction::EnableMcp) {
                                Key::AiToolsRegistering
                            } else {
                                Key::AiToolsRegisterAgain
                            },
                            cx,
                        ),
                        kit::CONTROL_MD,
                    )
                    .map(|button| kit::disable_with_reason(button, !idle, busy, cx))
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.register(cx))),
                )
            })
            .child(lines_el(
                "agents-mcp-line",
                self.mcp_lines_in(locale),
                Some(StatusKind::Done),
                cx,
            ))
            .when_some(
                match &self.mcp {
                    Some(Ok(outcome)) => outcome.at.as_deref(),
                    _ => self
                        .status
                        .as_ref()
                        .and_then(|status| status.as_ref().ok())
                        .and_then(|status| status.last_registration.as_ref())
                        .map(|last| last.at.as_str()),
                }
                .and_then(|at| last_change_in(locale, at)),
                |el, when| el.child(muted("agents-mcp-last-change", when, cx)),
            );
        let clients = group()
            .child(crate::ui::heading(
                "agents-mcp-generic-note",
                i18n::t(Key::AiToolsOtherClients, cx),
            ))
            .child(
                div()
                    .id("mcp-generic")
                    .spoken(
                        Role::Code,
                        i18n::fmt(Key::AiToolsMcpCommand, &[("command", &generic)], cx),
                    )
                    .px_2()
                    .py_1()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(cx.theme().border)
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_role(TextRole::Mono)
                    .child(generic),
            )
            .child(
                row()
                    .child(
                        Button::new("mcp-generic-copy")
                            .debug_selector(|| "mcp-generic-copy".into())
                            .label(i18n::t(Key::MenuEditCopy, cx))
                            .outline()
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                                this.copied = true;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("mcp-json-copy")
                            .debug_selector(|| "mcp-json-copy".into())
                            .label(i18n::t(Key::AiToolsCopyJson, cx))
                            .outline()
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(mcp_json(&cli)));
                                this.copied = true;
                                cx.notify();
                            })),
                    )
                    .when(self.copied, |el| {
                        el.child(kit::status_line(
                            "mcp-generic-copied",
                            StatusKind::Done,
                            i18n::t(Key::TemplatesCopied, cx),
                            cx,
                        ))
                    }),
            );
        div()
            .id("agents")
            .role(Role::Group)
            .aria_label(i18n::t(Key::AiToolsAccess, cx))
            .flex()
            .flex_col()
            .gap(if self.in_setup {
                kit::SPACE_2
            } else {
                kit::SPACE_6
            })
            .child(installation)
            .child(connections)
            .child(clients)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::Path;

    use broscribe_core::Library;
    use broscribe_core::config::Config;
    use broscribe_platform::fakes::FakePaths;
    use broscribe_platform::resolve_paths;
    use gpui::{AppContext as _, Entity, TestAppContext};

    use super::*;

    const MCP_LABEL: &str = "Let AI tools connect (MCP)";

    fn seed_agents_fixtures(dir: &Path) {
        let status = serde_json::json!({
            "cli": {"path": "/synthetic/BroScribe.app/Contents/MacOS/broscribe",
                    "link": {"path": "/synthetic/home/.local/bin/broscribe", "state": "missing"}},
            "agents": [{"name": "claude", "path": "/synthetic/bin/claude"},
                       {"name": "codex", "path": "/synthetic/bin/codex"}],
            "skills": [{"target": "agents", "path": "/synthetic/home/.agents/skills/broscribe",
                        "state": "missing"},
                       {"target": "claude", "path": "/synthetic/home/.claude/skills/broscribe",
                        "state": "foreign"}],
            "mcp": {"enabled": false}
        });
        let mut installed = status.clone();
        installed["cli"]["link"]["state"] = "ours".into();
        installed["skills"][0]["state"] = "current".into();
        let install = serde_json::json!({
            "results": [
                {"item": "link", "path": "/synthetic/home/.local/bin/broscribe", "ok": true,
                 "error": null},
                {"item": "skill:agents", "path": "/synthetic/home/.agents/skills/broscribe",
                 "ok": true, "error": null},
                {"item": "skill:claude", "path": "/synthetic/home/.claude/skills/broscribe",
                 "ok": false, "error_code": "io", "error": "/synthetic/private/file: synthetic failure"}
            ],
            "status": installed
        });
        let uninstall = serde_json::json!({
            "results": [{"item": "link", "path": "/synthetic/home/.local/bin/broscribe",
                         "ok": true, "error": null}],
            "status": status
        });
        let mcp = |enabled: bool| {
            serde_json::json!({"enabled": enabled, "at": "2026-11-16T12:00:00Z", "agents": [
                {"name": "claude", "ok": true, "error": null},
                {"name": "codex", "ok": false, "error": "synthetic vendor failure /synthetic/private/tool"}
            ]})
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
    }

    /// In-process fake `broscribe` (argv logged to `args.log`) answering
    /// `agents status|install|uninstall`, `mcp enable|disable`, `app
    /// open-at-login on|off|status` and `models list` (`models.json` in
    /// `dir` when present) with invented paths. Create `fail-cli` in `dir` to
    /// simulate a spawn failure. Nothing reaches an agent CLI.
    pub(crate) fn synthetic_agents_fake(dir: &Path) -> impl crate::test_support::FakeCliFn {
        seed_agents_fixtures(dir);
        let dir = dir.to_path_buf();
        move |req, _| {
            if dir.join("fail-cli").is_file() {
                return Err(crate::jobs::CliError::new("spawn", "synthetic CLI failed"));
            }
            crate::test_support::append_log_line(&dir.join("args.log"), &req.full_joined());
            let words = req.words();
            let first = words.first().map(|w| w.as_ref()).unwrap_or("");
            let second = words.get(1).map(|w| w.as_ref()).unwrap_or("");
            let third = words.get(2).map(|w| w.as_ref()).unwrap_or("");
            let read = |name: &str| {
                let bytes = std::fs::read(dir.join(name))
                    .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
                crate::test_support::cli_result_raw(0, &bytes)
            };
            match (first, second) {
                ("agents", "status") => read("status.json"),
                ("agents", "install") => read("install.json"),
                ("agents", "uninstall") => read("uninstall.json"),
                ("mcp", "enable") => read("mcp-enable.json"),
                ("mcp", "disable") => read("mcp-disable.json"),
                ("app", "open-at-login") => {
                    Ok(serde_json::json!({"open_at_login": third != "off"}))
                }
                ("models", "list") => {
                    if dir.join("models.json").is_file() {
                        read("models.json")
                    } else {
                        Ok(serde_json::json!({"models": [], "profiles": []}))
                    }
                }
                _ => Ok(serde_json::json!({})),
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

    #[test]
    fn agents_read_by_their_display_names() {
        let s = parse_status(&serde_json::json!({
            "cli": {"path": "/x/broscribe", "link": {"path": "/l", "state": "ours"}},
            "agents": [
                {"name": "agy", "display_name": "Antigravity CLI", "path": "/b/agy"},
                {"name": "cursor", "path": "/h/.cursor"},
                {"name": "newcomer", "display_name": "", "path": "/b/newcomer"}
            ],
            "mcp": {"enabled": false}
        }))
        .unwrap();
        let names: Vec<&str> = s.agents.iter().map(|a| a.display_name.as_str()).collect();
        assert_eq!(names, ["Antigravity CLI", "Cursor", "newcomer"]);
        // Every registry agent has its name, never its id.
        for (id, name) in [
            ("claude", "Claude Code"),
            ("codex", "Codex"),
            ("gemini", "Gemini CLI"),
            ("agy", "Antigravity CLI"),
            ("cursor", "Cursor"),
            ("copilot", "GitHub Copilot"),
            ("opencode", "OpenCode"),
            ("windsurf", "Windsurf"),
        ] {
            assert_eq!(tool_name(id), name);
        }
        let ids = AGENTS_TOML
            .lines()
            .filter(|l| l.trim() == "[[agent]]")
            .count();
        assert_eq!(ids, 8, "a new registry agent needs a line above");
        assert_eq!(
            skill_label_in(Locale::EnUs, "agy"),
            "Skill for Antigravity CLI"
        );
        assert_eq!(skill_label_in(Locale::EnUs, "agents"), "BroScribe skill");
        assert_eq!(
            item_label_in(Locale::EnUs, "skill:copilot"),
            "GitHub Copilot skill"
        );
        assert_eq!(
            item_label_in(Locale::EnUs, "skill:agents"),
            "BroScribe skill"
        );
        assert_eq!(item_label_in(Locale::EnUs, "link"), "Terminal command");
        assert_eq!(
            item_label_in(Locale::EnUs, "setting:skill_enabled"),
            "the saved skill setting"
        );
    }

    #[test]
    fn answers_parse_leniently() {
        assert_eq!(parse_status(&serde_json::json!({"providers": []})), None);
        let s = parse_status(&serde_json::json!({
            "cli": {"path": "/x/broscribe", "link": {"path": "/l", "state": "ours"}},
            "agents": [{"name": "codex", "path": "/b/codex"}, {"path": "/no-name"}],
            "skills": [{"target": "agents", "path": "/s", "state": "outdated"}],
            "mcp": {"enabled": true}
        }))
        .unwrap();
        assert_eq!(s.link_state, "ours");
        assert_eq!(s.agents.len(), 1);
        assert_eq!(s.skills[0].state, "outdated");
        assert!(s.mcp_enabled);
        assert_eq!(s.last_registration, None, "no `mcp.last`");
        let s = parse_status(&serde_json::json!({
            "cli": {"path": "/x/broscribe", "link": {"path": "/l", "state": "ours"}},
            "mcp": {"enabled": true, "last": {"action": "disable", "at": "2026-11-15T12:00:00Z",
                    "agents": [{"name": "gemini", "ok": false, "error": "x"}, {"ok": true}]}}
        }))
        .unwrap();
        let last = s.last_registration.unwrap();
        assert_eq!(last.action, "disable");
        assert_eq!(last.at, "2026-11-15T12:00:00Z");
        assert_eq!(
            last.agents,
            [AgentResult {
                name: "gemini".into(),
                error: Some("x".into()),
                action: None,
            }]
        );
        let (items, status) = parse_items(&serde_json::json!({"results": [
            {"item": "link", "path": "/l", "ok": true, "error": null},
            {"item": "skill:claude", "path": "/c", "ok": false, "error": "x"},
            {"item": "skill:agents", "path": "/a", "ok": false, "error": null},
            {"item": "link", "path": "/l", "ok": true, "skipped": "unsupported", "error": null}
        ]}));
        assert_eq!(status, None);
        assert_eq!(items[0].error, None);
        assert_eq!(items[0].skipped, None);
        assert_eq!(items[1].error.as_deref(), Some("x"));
        assert!(
            items[2].error.is_some(),
            "a failure without text is still one"
        );
        assert_eq!(items[3].error, None, "a skipped item is not a failure");
        assert_eq!(items[3].skipped.as_deref(), Some("unsupported"));
        assert_eq!(parse_mcp(&serde_json::json!({"agents": []})), None);
        let m = parse_mcp(&serde_json::json!({"enabled": false, "agents": [
            {"name": "gemini", "ok": true, "error": null}]}))
        .unwrap();
        assert!(!m.enabled && m.agents[0].error.is_none());
        assert_eq!(
            shell_quote("/Apps/BroScribe.app/x"),
            "/Apps/BroScribe.app/x"
        );
        assert_eq!(shell_quote("/a b/it's"), r"'/a b/it'\''s'");
    }

    fn agents_window<'a>(
        cx: &'a mut TestAppContext,
        dir: &Path,
    ) -> (Entity<AgentsView>, &'a mut gpui::VisualTestContext) {
        let state = agents_state(cx, dir);
        cx.update(gpui::init);
        let (view, cx) = cx.add_window_view(move |_, _| AgentsView::new(state));
        view.update(cx, |this, cx| this.reload(cx));
        cx.run_until_parked();
        (view, cx)
    }

    fn has_error(lines: &[Line], needle: &str) -> bool {
        lines.iter().any(|(e, t)| *e && t.contains(needle))
    }

    fn has_ok(lines: &[Line], needle: &str) -> bool {
        lines.iter().any(|(e, t)| !*e && t.contains(needle))
    }

    #[gpui::test]
    fn install_and_uninstall_run_the_cli_and_show_each_item(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = agents_window(cx, dir.path());
        assert_eq!(commands(dir.path()), ["agents status"]);
        view.read_with(cx, |this, _| {
            let s = this.status().unwrap().as_ref().unwrap();
            assert_eq!(s.link_state, "missing");
            assert_eq!(s.agents[0].name, "claude");
            assert_eq!(s.skills[1].state, "foreign");
            assert!(!this.can_uninstall());
        });
        // The shared controls are drawn.
        cx.simulate_resize(gpui::size(gpui::px(800.), gpui::px(600.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.debug_bounds("agents-actions").is_some());
        assert!(cx.debug_bounds("mcp-actions").is_some());

        // Children run on the background executor: until it is driven, the
        // install is still running.
        view.update(cx, |this, cx| {
            this.install(cx);
            assert_eq!(this.running(), Some(AgentsAction::Install));
            assert!(!this.controls_enabled());
            // Nothing else starts while it runs.
            this.uninstall(cx);
            this.set_mcp(true, cx);
            this.register(cx);
            this.reload(cx);
            assert_eq!(this.running(), Some(AgentsAction::Install));
        });
        cx.run_until_parked();
        assert_eq!(commands(dir.path()), ["agents status", "agents install"]);
        view.read_with(cx, |this, _| {
            assert!(this.controls_enabled());
            let s = this.status().unwrap().as_ref().unwrap();
            assert_eq!(s.link_state, "ours", "the answer's status is taken in");
            let items = this.item_lines_in(Locale::EnUs);
            assert_eq!(items.len(), 3, "{items:?}");
            assert!(has_ok(&items, "/synthetic/home/.local/bin/broscribe"));
            assert!(has_ok(&items, "/synthetic/home/.agents/skills/broscribe"));
            // The cause is a separate sentence without the private file path (WRT-08).
            assert!(
                has_error(&items, ". BroScribe couldn't read or write a file."),
                "{items:?}"
            );
        });
        view.update(cx, |this, cx| this.uninstall(cx));
        cx.run_until_parked();
        assert_eq!(
            commands(dir.path()),
            ["agents status", "agents install", "agents uninstall"]
        );
        view.read_with(cx, |this, _| {
            assert_eq!(
                this.status().unwrap().as_ref().unwrap().link_state,
                "missing"
            );
            assert_eq!(this.item_lines_in(Locale::EnUs).len(), 1);
        });
    }

    #[gpui::test]
    fn mcp_switch_and_register_run_the_cli_and_show_each_agent(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = agents_window(cx, dir.path());
        view.update(cx, |this, cx| {
            assert_eq!(this.mcp_enabled(), Some(false));
            // Already off: nothing runs.
            this.set_mcp(false, cx);
            assert_eq!(this.running(), None);
            this.set_mcp(true, cx);
            assert_eq!(this.running(), Some(AgentsAction::EnableMcp));
            assert!(!this.controls_enabled());
        });
        cx.run_until_parked();
        view.read_with(cx, |this, _| {
            assert_eq!(this.mcp_enabled(), Some(true));
            let lines = this.mcp_lines_in(Locale::EnUs);
            assert!(has_ok(&lines, "Claude Code"), "{lines:?}");
            assert!(
                has_error(&lines, "Check the tool’s MCP settings and try again."),
                "{lines:?}"
            );
        });
        // Registering again always runs `mcp enable`.
        view.update(cx, |this, cx| this.register(cx));
        cx.run_until_parked();
        view.update(cx, |this, cx| this.set_mcp(false, cx));
        cx.run_until_parked();
        assert_eq!(
            commands(dir.path()),
            ["agents status", "mcp enable", "mcp enable", "mcp disable"]
        );
        view.read_with(cx, |this, _| {
            assert_eq!(this.mcp_enabled(), Some(false));
            assert!(has_ok(&this.mcp_lines_in(Locale::EnUs), "Claude Code"));
            assert!(this.controls_enabled());
        });
    }

    #[gpui::test]
    fn mixed_install_and_mcp_results_follow_the_language_without_running_again(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = agents_window(cx, dir.path());
        view.update(cx, |this, cx| this.install(cx));
        cx.run_until_parked();
        view.update(cx, |this, cx| this.set_mcp(true, cx));
        cx.run_until_parked();

        for (locale, registered, profiles, events) in [
            (
                Locale::PtBr,
                "Claude Code: registro concluído",
                "todos os perfis da biblioteca",
                "próximos eventos",
            ),
            (
                Locale::FrFr,
                "Claude Code : enregistrement effectué",
                "tous les profils de la bibliothèque",
                "événements à venir",
            ),
            (
                Locale::EnUs,
                "Claude Code: registered",
                "all profiles in your library",
                "upcoming calendar events",
            ),
        ] {
            cx.update(|_, cx| i18n::apply_locale(locale, cx));
            cx.run_until_parked();
            let tree = cx.update(crate::ui::a11y_tree::draw_and_read);
            let name = |id| tree.nodes[tree.find(id)].name.as_str();
            assert_eq!(name("mcp-switch"), i18n::t_in(locale, Key::AiToolsMcpLabel));
            let scope = name("agents-mcp-note");
            assert!(
                scope.contains(profiles) && scope.contains(events),
                "{scope}"
            );
            assert_eq!(name("agents-mcp-line-0"), registered);
            assert!(name("agents-mcp-line-1").contains("Codex"));
            assert!(name("agents-mcp-line-1").ends_with(i18n::t_in(locale, Key::AiToolsCheckTool)));
            assert_eq!(
                name("agents-mcp-last-change"),
                last_change_in(locale, "2026-11-16T12:00:00Z").unwrap()
            );
            assert!(
                name("agents-installed-state-2").ends_with(i18n::t_in(locale, Key::AiToolsForeign))
            );
            assert!(name("agents-item-line-0").contains("/synthetic/home/.local/bin/broscribe"));
            assert!(
                name("agents-item-line-2").ends_with(i18n::t_in(locale, Key::FeedbackCauseFile))
            );
            assert!(
                tree.nodes
                    .iter()
                    .all(|node| !node.name.contains("/synthetic/private")
                        && !node.name.contains("vendor failure"))
            );
        }
        assert_eq!(
            commands(dir.path()),
            ["agents status", "agents install", "mcp enable"]
        );
    }

    /// SET-05 and §4.2 Agent access: every line of the section is a named
    /// node. The wait before the first answer is a status; each item's state
    /// is a label read in place (a foreign item a status); a finished action's
    /// lines are statuses and its failures alerts, one per item and agent.
    #[gpui::test]
    fn agent_access_lines_are_named_by_role(cx: &mut TestAppContext) {
        use crate::ui::spoken_log::{self, assert_distinct, node};

        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = agents_window(cx, dir.path());
        let named = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                view.update(cx, |this, cx| {
                    spoken_log::while_building(|| Render::render(this, window, cx)).1
                })
            })
        };

        view.update(cx, |this, _| this.status = None);
        let waiting = named(cx);
        assert_eq!(
            node(&waiting, "agents-status-line-0"),
            (Role::Status, "Checking AI tools…")
        );

        view.update(cx, |this, cx| this.reload(cx));
        cx.run_until_parked();
        let loaded = named(cx);
        assert_distinct(&loaded, &[]);
        assert_eq!(node(&loaded, "agents-mcp-title"), (Role::Label, MCP_LABEL));
        assert_eq!(
            node(&loaded, "agents-installed-state-0"),
            (Role::Status, "Terminal command · Not installed")
        );
        assert_eq!(
            node(&loaded, "agents-installed-path-0"),
            (Role::Label, "/synthetic/home/.local/bin/broscribe")
        );
        let state = loaded
            .iter()
            .position(|(id, ..)| id == "agents-installed-state-0")
            .unwrap();
        let path = loaded
            .iter()
            .position(|(id, ..)| id == "agents-installed-path-0")
            .unwrap();
        assert!(state < path);
        assert_eq!(
            node(&loaded, "agents-installed-state-2"),
            (
                Role::Status,
                "Skill for Claude Code · Another program uses this name. BroScribe leaves it alone."
            )
        );
        assert_eq!(
            node(&loaded, "agents-detected").1,
            "Installed AI tools: Claude Code, Codex"
        );
        view.update(cx, |this, cx| this.install(cx));
        cx.run_until_parked();
        let installed = named(cx);
        assert_distinct(&installed, &[]);
        assert_eq!(
            node(&installed, "agents-item-line-0"),
            (
                Role::Status,
                "Terminal command: /synthetic/home/.local/bin/broscribe done."
            )
        );
        assert_eq!(
            node(&installed, "agents-item-line-2"),
            (
                Role::Alert,
                "Couldn't change Claude Code skill. BroScribe couldn't read or write a file."
            )
        );

        view.update(cx, |this, cx| this.set_mcp(true, cx));
        cx.run_until_parked();
        let registered = named(cx);
        assert_eq!(
            node(&registered, "agents-mcp-line-0"),
            (Role::Status, "Claude Code: registered")
        );
        assert_eq!(
            node(&registered, "agents-mcp-line-1"),
            (
                Role::Alert,
                "Couldn't register MCP access with Codex. Check the tool’s MCP settings and try again."
            )
        );
    }

    /// SET-05: the generic MCP server command is read by the exact text Copy
    /// puts on the clipboard, quoting included when the CLI's path has a space.
    #[gpui::test]
    fn leaving_a_foreign_skill_alone_uses_the_attention_row(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = agents_window(cx, dir.path());
        let reply = dir.path().join("install.json");
        let mut result: Value = serde_json::from_slice(&std::fs::read(&reply).unwrap()).unwrap();
        result["results"][2]["error_code"] = "already_exists".into();
        std::fs::write(reply, result.to_string()).unwrap();
        view.update(cx, |this, cx| this.install(cx));
        cx.run_until_parked();
        let tree = cx.update(crate::ui::a11y_tree::draw_and_read);
        let attention = &tree.nodes[tree.find("agents-installed-state-2")];
        assert_eq!(attention.role, "Status");
        assert!(attention.name.ends_with("BroScribe leaves it alone."));
        assert!(tree.nodes.iter().all(|node| node.role != "Alert"));
    }

    #[gpui::test]
    fn the_mcp_command_reads_as_what_copy_copies(cx: &mut TestAppContext) {
        use crate::ui::spoken_log::{self, assert_distinct, node};

        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = agents_window(cx, dir.path());
        let spaced = "/Applications/Synthetic Scribe.app/Contents/MacOS/broscribe";
        view.update(cx, |this, cx| {
            let Some(Ok(status)) = &mut this.status else {
                panic!("the synthetic status is read");
            };
            status.cli = spaced.into();
            cx.notify();
        });
        let named = cx.update(|window, cx| {
            view.update(cx, |this, cx| {
                spoken_log::while_building(|| Render::render(this, window, cx)).1
            })
        });
        assert_distinct(&named, &[]);
        let (role, name) = node(&named, "mcp-generic");
        assert_eq!(role, Role::Code);
        let name = name.to_owned();

        cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(2400.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let copy = cx.debug_bounds("mcp-generic-copy").unwrap();
        cx.simulate_click(copy.center(), gpui::Modifiers::none());
        let copied = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .expect("Copy wrote the command");
        assert_eq!(copied, format!("'{spaced}' mcp"));
        assert_eq!(name, format!("MCP server command: {copied}"));
        let json_button = cx.debug_bounds("mcp-json-copy").unwrap();
        cx.simulate_click(json_button.center(), gpui::Modifiers::none());
        let json = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap();
        let decoded: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            decoded["mcpServers"]["broscribe"],
            serde_json::json!({"command": spaced, "args": ["mcp"]})
        );

        // A live language change should relabel the copy receipt, leaving the
        // quoted command in the accessible name and clipboard JSON intact.
        for locale in [Locale::PtBr, Locale::FrFr] {
            cx.update(|_, cx| i18n::apply_locale(locale, cx));
            let tree = cx.update(crate::ui::a11y_tree::draw_and_read);
            assert_eq!(
                tree.nodes[tree.find("mcp-generic")].name,
                i18n::fmt_in(locale, Key::AiToolsMcpCommand, &[("command", &copied)])
            );
            assert_eq!(
                tree.nodes[tree.find("mcp-generic-copied")].name,
                i18n::t_in(locale, Key::TemplatesCopied)
            );
            assert_eq!(
                cx.read_from_clipboard()
                    .and_then(|item| item.text())
                    .as_deref(),
                Some(json.as_str())
            );
        }
    }

    #[gpui::test]
    fn mcp_switch_and_disclosure_are_in_the_accessibility_tree(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = agents_window(cx, dir.path());
        let read =
            |cx: &mut gpui::VisualTestContext| cx.update(crate::ui::a11y_tree::draw_and_read);
        let tree = read(cx);
        let switch = &tree.nodes[tree.find("mcp-switch")];
        assert_eq!(
            (switch.role.as_str(), switch.name.as_str()),
            ("Switch", MCP_LABEL)
        );
        let scope = &tree.nodes[tree.find("agents-mcp-note")].name;
        assert!(scope.contains("transcripts") && scope.contains("summaries"));
        assert!(scope.contains("email addresses") && scope.contains("AI service"));
        assert!(
            tree.nodes
                .iter()
                .all(|node| node.element_id.as_deref() != Some("mcp-register"))
        );
        view.update(cx, |this, cx| this.set_mcp(true, cx));
        cx.run_until_parked();
        let tree = read(cx);
        assert_eq!(tree.nodes[tree.find("mcp-register")].name, "Register again");
    }

    #[gpui::test]
    fn the_saved_last_registration_is_shown_until_one_runs(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = agents_window(cx, dir.path());
        view.read_with(cx, |this, _| {
            assert!(this.mcp_lines_in(Locale::EnUs).is_empty())
        });
        let mut status: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("status.json")).unwrap())
                .unwrap();
        status["mcp"]["last"] = serde_json::json!({
            "action": "enable", "at": "2026-11-15T12:00:00Z",
            "agents": [{"name": "claude", "ok": true, "error": null},
                       {"name": "codex", "ok": false, "error": "synthetic vendor outage"}]
        });
        std::fs::write(dir.path().join("status.json"), status.to_string()).unwrap();
        view.update(cx, |this, cx| this.reload(cx));
        cx.run_until_parked();
        view.read_with(cx, |this, _| {
            let lines = this.mcp_lines_in(Locale::EnUs);
            assert!(
                has_ok(&lines, "Last change (turned on): Claude Code registered"),
                "{lines:?}"
            );
            assert!(
                has_error(
                    &lines,
                    "Last change (turned on): Codex didn't finish. Check the tool’s MCP settings and try again."
                ),
                "{lines:?}"
            );
        });
        let tree = cx.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.nodes[tree.find("agents-mcp-last-change")].name,
            last_change_in(Locale::EnUs, "2026-11-15T12:00:00Z").unwrap()
        );
        // An explicit change here replaces the previous registration result.
        view.update(cx, |this, cx| this.set_mcp(true, cx));
        cx.run_until_parked();
        view.read_with(cx, |this, _| {
            let lines = this.mcp_lines_in(Locale::EnUs);
            assert!(lines.iter().all(|(_, t)| !t.contains("Last change")));
            assert!(
                has_error(&lines, "Check the tool’s MCP settings and try again."),
                "{lines:?}"
            );
        });
    }

    #[gpui::test]
    fn a_failed_command_is_shown_and_the_status_reloaded(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = agents_window(cx, dir.path());
        // The CLI answers `mcp enable` without its flag.
        std::fs::write(dir.path().join("mcp-enable.json"), "{}").unwrap();
        view.update(cx, |this, cx| this.set_mcp(true, cx));
        cx.run_until_parked();
        assert_eq!(
            commands(dir.path()),
            ["agents status", "mcp enable", "agents status"]
        );
        // Preserve the malformed reply while a subsequent install and
        // status reload both fail. None of these failures freeze English.
        std::fs::write(dir.path().join("fail-cli"), "").unwrap();
        view.update(cx, |this, cx| this.install(cx));
        cx.run_until_parked();
        assert!(view.read_with(cx, |this, _| this.controls_enabled()));
        for locale in Locale::ALL {
            cx.update(|_, cx| i18n::apply_locale(locale, cx));
            let tree = cx.update(crate::ui::a11y_tree::draw_and_read);
            for (id, what, cause) in [
                (
                    "agents-status-error",
                    Key::FeedbackSettingsTools,
                    Key::FeedbackCauseToolFailed,
                ),
                (
                    "agents-item-line-0",
                    Key::FeedbackSettingsAgentAccess,
                    Key::FeedbackCauseToolFailed,
                ),
                (
                    "agents-mcp-line-0",
                    Key::FeedbackSettingsMcpAccess,
                    Key::CommonUnexpectedAnswer,
                ),
            ] {
                let node = &tree.nodes[tree.find(id)];
                assert_eq!(node.role, "Alert");
                assert_eq!(
                    node.name,
                    failure_text(i18n::t_in(locale, what), i18n::t_in(locale, cause), "")
                );
            }
        }
    }

    /// Off macOS and Linux the CLI reports no link: status and install say
    /// the Terminal command is not available instead of a path or "done".
    #[gpui::test]
    fn an_unsupported_link_is_hidden_and_only_owned_items_enable_remove(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = agents_window(cx, dir.path());
        let read = |name: &str| -> Value {
            serde_json::from_slice(&std::fs::read(dir.path().join(name)).unwrap()).unwrap()
        };
        let mut status = read("status.json");
        status["cli"]["link"]["state"] = "unsupported".into();
        std::fs::write(dir.path().join("status.json"), status.to_string()).unwrap();
        let mut install = read("install.json");
        install["results"][0] = serde_json::json!({"item": "link",
            "path": "/synthetic/home/.local/bin/broscribe",
            "ok": true, "skipped": "unsupported", "error": null});
        install["status"] = status;
        std::fs::write(dir.path().join("install.json"), install.to_string()).unwrap();
        view.update(cx, |this, cx| this.reload(cx));
        cx.run_until_parked();

        let tree = cx.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.nodes[tree.find("agents-install")].name,
            "Install skill"
        );
        assert!(
            tree.nodes
                .iter()
                .all(|node| node.element_id.as_deref() != Some("agents-installed-state-0"))
        );
        view.update(cx, |this, cx| {
            assert!(!this.can_uninstall());
            this.uninstall(cx);
        });
        assert!(
            !commands(dir.path())
                .iter()
                .any(|command| command == "agents uninstall")
        );
        view.update(cx, |this, cx| this.install(cx));
        cx.run_until_parked();
        view.read_with(cx, |this, _| {
            let items = this.item_lines_in(Locale::EnUs);
            assert!(
                items
                    .iter()
                    .all(|(_, line)| !line.contains("Terminal command")),
                "{items:?}"
            );
            assert!(has_ok(&items, "/synthetic/home/.agents/skills/broscribe"));
            assert!(!this.can_uninstall());
            assert_eq!(this.install_label_in(Locale::EnUs), "Install skill");
        });
    }

    #[gpui::test]
    fn skill_setting_failure_maps_unreadable_config_to_user_text(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = agents_window(cx, dir.path());
        let reply = dir.path().join("uninstall.json");
        let mut result: Value = serde_json::from_slice(&std::fs::read(&reply).unwrap()).unwrap();
        result["results"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "item": "setting:skill_enabled",
                "path": "/tmp/synthetic-secret/config.toml",
                "ok": false,
                "error_code": "invalid_input",
                "error": "/tmp/synthetic-secret/config.toml: TOML parse error at line 1",
                "skipped": null
            }));
        std::fs::write(reply, result.to_string()).unwrap();
        view.update(cx, |this, cx| this.install(cx));
        cx.run_until_parked();
        view.update(cx, |this, cx| this.uninstall(cx));
        cx.run_until_parked();
        view.read_with(cx, |this, _| {
            let items = this.item_lines_in(Locale::EnUs);
            let (_, line) = items
                .iter()
                .find(|(err, line)| *err && line.contains("the saved skill setting"))
                .expect("mapped setting error row");
            assert!(
                line.contains(crate::jobs::SETTINGS_FILE_UNREADABLE),
                "{line}"
            );
            assert!(!line.contains("synthetic-secret"), "{line}");
            assert!(!line.contains("TOML parse error"), "{line}");
        });
    }

    #[gpui::test]
    fn parse_status_and_render_respect_per_agent_registration_actions(cx: &mut TestAppContext) {
        let s = parse_status(&serde_json::json!({
            "cli": {"path": "/x/broscribe", "link": {"path": "/l", "state": "ours"}},
            "mcp": {"enabled": true, "last": {
                "action": "enable",
                "at": "2026-11-15T12:00:00Z",
                "agents": [
                    {"name": "codex", "ok": true, "error": null},
                    {"name": "claude", "ok": true, "error": null, "action": "unregister"},
                    {"name": "gemini", "ok": false, "error": "x", "action": "register"}
                ]
            }}
        }))
        .unwrap();
        let last = s.last_registration.unwrap();
        assert_eq!(last.agents[0].action, None);
        assert_eq!(last.agents[1].action.as_deref(), Some("unregister"));
        assert_eq!(last.agents[2].action.as_deref(), Some("register"));

        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = agents_window(cx, dir.path());

        // First-ever `mcp register codex` with no prior global enable/disable record.
        std::fs::write(
            dir.path().join("status.json"),
            serde_json::json!({
                "cli": {"path": "/x/broscribe", "link": {"path": "/l", "state": "ours"}},
                "agents": [],
                "skills": [],
                "mcp": {"enabled": false, "last": {
                    "action": "register",
                    "at": "2026-11-15T12:01:00Z",
                    "agents": [{"name": "codex", "ok": true, "error": null, "action": "register"}]
                }}
            })
            .to_string(),
        )
        .unwrap();
        view.update(cx, |this, cx| this.reload(cx));
        cx.run_until_parked();
        view.read_with(cx, |this, _| {
            let lines = this.last_registration_lines_in(Locale::EnUs);
            assert_eq!(lines, [(false, "Last change: Codex registered".to_owned())]);
        });

        // `mcp enable` followed by `mcp unregister claude` and a failed `mcp register gemini`.
        std::fs::write(
            dir.path().join("status.json"),
            serde_json::json!({
                "cli": {"path": "/x/broscribe", "link": {"path": "/l", "state": "ours"}},
                "agents": [],
                "skills": [],
                "mcp": {"enabled": true, "last": {
                    "action": "enable",
                    "at": "2026-11-15T12:02:00Z",
                    "agents": [
                        {"name": "codex", "ok": true, "error": null},
                        {"name": "claude", "ok": true, "error": null, "action": "unregister"},
                        {"name": "gemini", "ok": false, "error": "timed out", "action": "register"}
                    ]
                }}
            })
            .to_string(),
        )
        .unwrap();
        view.update(cx, |this, cx| this.reload(cx));
        cx.run_until_parked();
        view.read_with(cx, |this, _| {
            let lines = this.last_registration_lines_in(Locale::EnUs);
            assert_eq!(
                lines[0],
                (
                    false,
                    "Last change (turned on): Codex registered".to_owned()
                )
            );
            assert_eq!(
                lines[1],
                (
                    false,
                    "Last change: Claude Code registration removed".to_owned()
                )
            );
            assert!(lines[2].0, "{:?}", lines[2]);
            assert!(
                lines[2]
                    .1
                    .starts_with("Last change: Gemini CLI didn't finish."),
                "{:?}",
                lines[2]
            );
            assert!(lines[2].1.contains("Timed out."), "{:?}", lines[2]);
            for locale in [Locale::PtBr, Locale::FrFr] {
                let lines = this.mcp_lines_in(locale);
                let heading = i18n::t_in(locale, Key::FeedbackSettingsLast);
                let action = i18n::t_in(locale, Key::FeedbackSettingsLastOn);
                assert_eq!(
                    lines[0].1,
                    i18n::fmt_in(
                        locale,
                        Key::AiToolsLastRegistered,
                        &[("action", action), ("tool", "Codex")]
                    )
                );
                assert_eq!(
                    lines[1].1,
                    i18n::fmt_in(
                        locale,
                        Key::AiToolsLastUnregistered,
                        &[("action", heading), ("tool", "Claude Code")]
                    )
                );
                assert!(
                    lines[2]
                        .1
                        .contains(i18n::t_in(locale, Key::AiToolsTimedOut))
                );
            }
        });
    }

    #[gpui::test]
    fn privacy_summary_distinguishes_mcp_command_and_skill_states(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = agents_state(cx, dir.path());
        let view = cx.new(|_| AgentsView::new(state));

        view.read_with(cx, |this, _| {
            assert_eq!(this.privacy_summary(), AiToolsPrivacyState::Loading);
        });

        view.update(cx, |this, _| {
            this.status = Some(Err(AccessFailure::Unexpected));
        });
        view.read_with(cx, |this, _| {
            assert_eq!(this.privacy_summary(), AiToolsPrivacyState::Unknown);
        });

        let set_status = |view: &Entity<AgentsView>,
                          cx: &mut TestAppContext,
                          mcp_enabled: bool,
                          link_state: &str,
                          skill_state: Option<&str>| {
            view.update(cx, |this, _| {
                this.status = Some(Ok(AgentsStatus {
                    cli: "/synthetic/broscribe".into(),
                    link_path: "/synthetic/bin/broscribe".into(),
                    link_state: link_state.into(),
                    agents: Vec::new(),
                    skills: skill_state
                        .map(|s| SkillTarget {
                            target: "claude".into(),
                            path: "/synthetic/.claude".into(),
                            state: s.into(),
                        })
                        .into_iter()
                        .collect(),
                    mcp_enabled,
                    last_registration: None,
                }));
            });
        };

        set_status(&view, cx, true, "missing", None);
        view.read_with(cx, |this, _| {
            assert_eq!(this.privacy_summary(), AiToolsPrivacyState::On);
        });

        set_status(&view, cx, false, "ours", Some("current"));
        view.read_with(cx, |this, _| {
            assert_eq!(this.privacy_summary(), AiToolsPrivacyState::CommandAndSkill);
        });

        set_status(&view, cx, false, "ours", Some("missing"));
        view.read_with(cx, |this, _| {
            assert_eq!(this.privacy_summary(), AiToolsPrivacyState::CommandOnly);
        });

        set_status(&view, cx, false, "missing", Some("outdated"));
        view.read_with(cx, |this, _| {
            assert_eq!(this.privacy_summary(), AiToolsPrivacyState::SkillOnly);
        });

        set_status(&view, cx, false, "other", Some("foreign"));
        view.read_with(cx, |this, _| {
            assert_eq!(this.privacy_summary(), AiToolsPrivacyState::Off);
        });
    }
}
