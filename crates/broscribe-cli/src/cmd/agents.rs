//! AI agent access: `agents status|install|uninstall` (the
//! `~/.local/bin/broscribe` link and the BroScribe skill) and
//! `mcp enable|disable|status` (the `[mcp] enabled` gate plus registration
//! with detected agent CLIs through their own `mcp add` / `mcp remove`).
//!
//! Agents come from [`broscribe_core::agents`]. The skill's canonical copy is
//! `~/.agents/skills/broscribe`; every other agent's skill folder is a
//! directory link to it ([`DirLink`]: a symlink, or an NTFS junction on
//! Windows), or a marked copy where no link can be made.
//!
//! The `~/.local/bin` link exists only on Unix: elsewhere its state is
//! `unsupported` and install/uninstall report it skipped. Ownership rules:
//! the link is ours only when it is a symlink whose target, canonicalized,
//! is this CLI or a `broscribe` inside `…/BroScribe.app/Contents/MacOS/`; a
//! skill folder is ours only when it is a real folder whose `SKILL.md`
//! carries [`MARKER`] on a line of its own, or a directory link to the
//! canonical folder. Anything else is reported and never followed, changed
//! or removed. Vendor commands run with a cleared, allow-listed
//! environment, a temporary working folder and a timeout; argv holds only
//! BroScribe's name and this CLI's path.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use broscribe_core::agents::{AgentSpec, registry};
use broscribe_core::config::{Config, McpToolsConfig, McpToolsPreset};
use broscribe_core::lock::AgentsLock;
use broscribe_core::{Error, Result};
use broscribe_models::ExecutionContext;
use broscribe_models::llm::detect::agent_child_path;
use broscribe_models::llm::process::{RunSpec, Sandbox, child_env, run};
use broscribe_platform::about::LocationNote;
use broscribe_platform::links::{FILE_LINKS, set_unix_mode, symlink_file};
pub(super) use broscribe_platform::shell::{cli_arg_quote, shell_quote};
use broscribe_platform::{DirEntryKind, DirLink};
use serde_json::{Value, json};

use crate::cli::{McpToolsCmd, McpToolsPresetArg};
use crate::mcp::catalog;
use crate::{AgentEnv, Ctx};

/// The line that marks a `SKILL.md` as written by BroScribe.
pub(crate) const MARKER: &str = "<!-- broscribe-skill: managed -->";
const SKILL_TEMPLATE: &str = include_str!("../../assets/skill/SKILL.md");
/// The canonical skill folder, relative to the home folder.
const CANONICAL_SKILL: &str = ".agents/skills/broscribe";
/// Time allowed for one vendor `mcp add` / `mcp remove`.
const VENDOR_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest vendor message kept in a result.
const MESSAGE_MAX: usize = 300;

/// A relative path from `agents.toml` (`/`-separated) under `home`.
fn under(home: &Path, rel: &str) -> PathBuf {
    rel.split('/')
        .fold(home.to_path_buf(), |p, part| p.join(part))
}

/// A detected agent: its executable, or else the folder that shows it.
struct Agent {
    spec: &'static AgentSpec,
    binary: Option<PathBuf>,
    path: PathBuf,
}

fn detect(env: &AgentEnv) -> Vec<Agent> {
    registry()
        .iter()
        .filter_map(|spec| {
            let binary = spec.binaries.iter().find_map(|b| env.search.find(b));
            let path = binary.clone().or_else(|| {
                let home = env.home.as_deref()?;
                spec.dirs
                    .iter()
                    .map(|d| under(home, d))
                    .find(|d| d.is_dir())
            })?;
            Some(Agent { spec, binary, path })
        })
        .collect()
}

/// Detected agent CLIs BroScribe registers MCP with.
fn mcp_agents(env: &AgentEnv) -> Vec<Agent> {
    detect(env)
        .into_iter()
        .filter(|a| a.binary.is_some() && a.spec.mcp_add.is_some())
        .collect()
}

fn agents_json(agents: &[Agent]) -> Value {
    agents
        .iter()
        .map(|a| {
            json!({
                "name": a.spec.id, "display_name": a.spec.name,
                "path": text(&a.path), "binary_found": a.binary.is_some()
            })
        })
        .collect()
}

/// A path for JSON and messages (lossy: JSON strings are UTF-8).
fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn home(env: &AgentEnv) -> Result<&Path> {
    env.home
        .as_deref()
        .ok_or_else(|| Error::NotConfigured("the home folder is unknown (HOME is not set)".into()))
}

// ---- the link ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinkState {
    Missing,
    Ours,
    Other,
    /// Not a Unix system: no `~/.local/bin` link is made or read.
    Unsupported,
}

impl LinkState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Ours => "ours",
            Self::Other => "other",
            Self::Unsupported => "unsupported",
        }
    }
}

/// What an item's install or uninstall did when it did not fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ItemOutcome {
    /// Done, or already as asked.
    Done,
    /// Not available on this system; nothing was changed.
    Unsupported,
}

/// One `results` row of `agents install|uninstall`: `{item, path, ok,
/// error}`, plus `skipped: "unsupported"` (with `ok: true`) for an item
/// this system does not have.
fn item_row(item: &str, path: &Path, r: Result<ItemOutcome>) -> Value {
    match r {
        Ok(ItemOutcome::Done) => json!({
            "item": item, "path": text(path), "ok": true, "error": null,
        }),
        Ok(ItemOutcome::Unsupported) => json!({
            "item": item, "path": text(path), "ok": true, "skipped": "unsupported", "error": null,
        }),
        Err(e) => json!({
            "item": item, "path": text(path), "ok": false, "error": e.to_string(),
            "error_code": e.code(),
        }),
    }
}

/// The human line of a [`item_row`] row.
fn write_item(out: &mut dyn std::io::Write, row: &Value) -> std::io::Result<()> {
    let item = row["item"].as_str().unwrap_or_default();
    match (row["error"].as_str(), row["skipped"].as_str()) {
        (Some(e), _) => writeln!(out, "{item}: {e}"),
        (None, Some(_)) => writeln!(out, "{item}: not available on this system"),
        (None, None) => writeln!(out, "{item}: ok"),
    }
}

fn link_path(home: &Path) -> PathBuf {
    home.join(".local").join("bin").join("broscribe")
}

/// A `broscribe` file directly inside `…/BroScribe.app/Contents/MacOS/`.
fn is_bundled_cli(path: &Path) -> bool {
    let mut parts = path.components().rev().map(|c| c.as_os_str());
    path.is_file()
        && parts.next() == Some(OsStr::new("broscribe"))
        && parts.next() == Some(OsStr::new("MacOS"))
        && parts.next() == Some(OsStr::new("Contents"))
        && parts.next() == Some(OsStr::new("BroScribe.app"))
}

fn link_state(link: &Path, cli: &Path) -> LinkState {
    if !FILE_LINKS {
        return LinkState::Unsupported;
    }
    match std::fs::symlink_metadata(link) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => LinkState::Missing,
        Ok(m) if m.file_type().is_symlink() => match std::fs::canonicalize(link) {
            Ok(target)
                if is_bundled_cli(&target)
                    || std::fs::canonicalize(cli).is_ok_and(|c| c == target) =>
            {
                LinkState::Ours
            }
            _ => LinkState::Other,
        },
        _ => LinkState::Other,
    }
}

/// Creates the link, or points our existing link at this CLI (atomically,
/// through a temporary link renamed over it); skipped off Unix.
fn install_link(link: &Path, cli: &Path) -> Result<ItemOutcome> {
    if !FILE_LINKS {
        return Ok(ItemOutcome::Unsupported);
    }
    if !cli.is_file() {
        return Err(Error::NotFound(format!(
            "this CLI at {} is not a file",
            cli.display()
        )));
    }
    match link_state(link, cli) {
        LinkState::Unsupported => return Ok(ItemOutcome::Unsupported),
        LinkState::Other => Err(Error::AlreadyExists(format!(
            "{} exists and is not BroScribe's; left alone",
            link.display()
        ))),
        LinkState::Ours if std::fs::read_link(link).is_ok_and(|t| t == cli) => Ok(()),
        LinkState::Ours => replace_link(link, cli, temp_link_names(link)),
        LinkState::Missing => {
            let dir = link.parent().unwrap_or(Path::new("."));
            std::fs::create_dir_all(dir).map_err(|e| Error::io_at(dir, e))?;
            symlink_file(cli, link).map_err(|e| Error::io_at(link, e))
        }
    }
    .map(|()| ItemOutcome::Done)
}

/// Hidden names beside `link` for its replacement, unique to this call.
fn temp_link_names(link: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    (0..8u32).map(move |n| link.with_file_name(format!(".broscribe.tmp-{pid}-{nanos:08x}-{n}")))
}

/// Points `link` at `cli` by creating a symlink under the first free name of
/// `candidates` and renaming it over `link`. Creating a symlink never
/// replaces anything, so a name already taken (by anyone) is skipped, and
/// only the entry created here is ever removed.
fn replace_link(
    link: &Path,
    cli: &Path,
    candidates: impl IntoIterator<Item = PathBuf>,
) -> Result<()> {
    for tmp in candidates {
        match symlink_file(cli, &tmp) {
            Ok(()) => {
                return std::fs::rename(&tmp, link).map_err(|e| {
                    let _ = std::fs::remove_file(&tmp);
                    Error::io_at(link, e)
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(Error::io_at(&tmp, e)),
        }
    }
    Err(Error::AlreadyExists(format!(
        "no free temporary name beside {}; nothing changed",
        link.display()
    )))
}

/// Removes our link; skipped off Unix.
fn uninstall_link(link: &Path, cli: &Path) -> Result<ItemOutcome> {
    if !FILE_LINKS {
        return Ok(ItemOutcome::Unsupported);
    }
    if link_state(link, cli) == LinkState::Ours {
        std::fs::remove_file(link).map_err(|e| Error::io_at(link, e))?;
    }
    Ok(ItemOutcome::Done)
}

// ---- the skill ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SkillState {
    Missing,
    Current,
    Outdated,
    Foreign,
}

impl SkillState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Current => "current",
            Self::Outdated => "outdated",
            Self::Foreign => "foreign",
        }
    }

    fn ours(self) -> bool {
        matches!(self, Self::Current | Self::Outdated)
    }
}

/// How an agent's skill folder holds the skill (`skills[].layout`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    /// The canonical folder itself.
    Canonical,
    /// A directory link to the canonical folder.
    Link,
    /// A marked copy (no link could be made, or files the user added).
    Copy,
}

impl Layout {
    fn as_str(self) -> &'static str {
        match self {
            Self::Canonical => "canonical",
            Self::Link => "link",
            Self::Copy => "copy",
        }
    }
}

/// The skill with this CLI's path; the same path always renders the same text.
pub(crate) fn render_skill(cli: &Path) -> String {
    SKILL_TEMPLATE.replace("{{cli}}", &shell_quote(&cli.to_string_lossy()))
}

/// A skill folder: the canonical one (`target` `agents`) or an agent's.
struct SkillTarget {
    target: &'static str,
    dir: PathBuf,
    canonical: bool,
}

/// The canonical folder first, then every agent's own skill folder when
/// the agent is detected or something is already there (so a skill left by
/// an agent removed since is still reported and removed). Agents sharing
/// the canonical folder add nothing: by name (Codex), or because their
/// skills folder already is the canonical one through a link.
fn skill_targets(home: &Path, links: &dyn DirLink, agents: &[Agent]) -> Vec<SkillTarget> {
    let canonical = under(home, CANONICAL_SKILL);
    let mut targets = vec![SkillTarget {
        target: "agents",
        dir: canonical.clone(),
        canonical: true,
    }];
    for spec in registry() {
        let dir = under(home, &spec.skill);
        if targets.iter().any(|t| t.dir == dir) || shares_canonical_folder(&dir, &canonical) {
            continue;
        }
        let present = !matches!(links.inspect(&dir), Ok(DirEntryKind::Missing));
        if present || agents.iter().any(|a| a.spec.id == spec.id) {
            targets.push(SkillTarget {
                target: &spec.id,
                dir,
                canonical: false,
            });
        }
    }
    targets
}

fn has_marker(text: &str) -> bool {
    text.lines().any(|l| l.trim() == MARKER)
}

/// The state of a real skill folder at `dir`.
fn folder_state(dir: &Path, rendered: &str) -> Result<SkillState> {
    let file = dir.join("SKILL.md");
    Ok(match std::fs::symlink_metadata(&file) {
        Ok(m) if m.is_file() => {
            let text = std::fs::read_to_string(&file).map_err(|e| Error::io_at(&file, e))?;
            if text == rendered {
                SkillState::Current
            } else if has_marker(&text) {
                SkillState::Outdated
            } else {
                SkillState::Foreign
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // An empty folder holds nothing to keep.
            let first = std::fs::read_dir(dir)
                .and_then(|mut entries| entries.next().transpose())
                .map_err(|e| Error::io_at(dir, e))?;
            if first.is_none() {
                SkillState::Missing
            } else {
                SkillState::Foreign
            }
        }
        Err(e) => return Err(Error::io_at(&file, e)),
        Ok(_) => SkillState::Foreign,
    })
}

/// Whether `a` and `b` resolve to the same existing folder.
fn same_folder(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Whether the agent skill folder `dir` sits in the canonical skills folder
/// itself (its parent links there, as when `~/.claude/skills` is a link to
/// `~/.agents/skills`): `dir` then is the canonical folder, never to be
/// migrated, linked or removed as the agent's.
fn shares_canonical_folder(dir: &Path, canonical: &Path) -> bool {
    match (dir.parent(), canonical.parent()) {
        (Some(a), Some(b)) => same_folder(a, b),
        _ => false,
    }
}

/// Whether the link at `link`, recorded as pointing at `target`, points at
/// the canonical folder (compared without following the link itself). The
/// recorded path must name the canonical folder exactly, or resolve on disk
/// to the same folder; `..` is never collapsed by text, since it may climb
/// out of a linked folder somewhere else. A dangling link matches only
/// when it records the canonical path itself.
fn links_to(link: &Path, target: &Path, canonical: &Path) -> bool {
    let target = match link.parent() {
        Some(parent) if target.is_relative() => parent.join(target),
        _ => target.to_path_buf(),
    };
    let exact = !target
        .components()
        .any(|c| matches!(c, Component::ParentDir))
        && (target == canonical || broscribe_platform::same_path(&target, canonical));
    exact || same_folder(&target, canonical)
}

/// A skill folder's state and, when it is ours, its layout.
fn skill_state(
    links: &dyn DirLink,
    t: &SkillTarget,
    canonical: &Path,
    rendered: &str,
) -> Result<(SkillState, Option<Layout>)> {
    let state = match links.inspect(&t.dir)? {
        DirEntryKind::Missing => return Ok((SkillState::Missing, None)),
        DirEntryKind::Link { target } if !t.canonical && links_to(&t.dir, &target, canonical) => {
            // The link is ours; what it shows is the canonical folder's.
            let shown = match links.inspect(canonical)? {
                DirEntryKind::Directory => folder_state(canonical, rendered)?,
                _ => SkillState::Foreign,
            };
            let state = if shown == SkillState::Current {
                SkillState::Current
            } else {
                SkillState::Outdated
            };
            return Ok((state, Some(Layout::Link)));
        }
        DirEntryKind::Directory => folder_state(&t.dir, rendered)?,
        _ => SkillState::Foreign,
    };
    let layout = if t.canonical {
        Layout::Canonical
    } else {
        Layout::Copy
    };
    Ok((state, state.ours().then_some(layout)))
}

/// Writes the marked copy into the real folder `dir`.
fn write_skill(dir: &Path, rendered: &str) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(|e| Error::io_at(dir, e))?;
    set_unix_mode(dir, 0o755)?;
    let file = dir.join("SKILL.md");
    broscribe_core::fsutil::write_atomic(&file, rendered.as_bytes())?;
    set_unix_mode(&file, 0o644)
}

/// Whether `SKILL.md` is the only entry of the folder `dir`; `false` when
/// any entry cannot be read.
fn only_skill_file(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries
            .map(|e| e.map(|e| e.file_name()))
            .collect::<std::io::Result<Vec<_>>>()
            .is_ok_and(|names| names == [OsStr::new("SKILL.md")])
    })
}

/// Replaces our copy alone in `dir` with a link to `canonical`. The copy is
/// first renamed aside (a free hidden name beside it), so it comes back
/// whole when no link can be made; `Ok(false)` then, and the copy stays.
fn copy_to_link(links: &dyn DirLink, dir: &Path, canonical: &Path) -> Result<bool> {
    let Some(aside) = temp_link_names(dir).find(|p| p.symlink_metadata().is_err()) else {
        return Ok(false);
    };
    if std::fs::rename(dir, &aside).is_err() {
        return Ok(false);
    }
    if links.create_dir_link(dir, canonical).is_err() {
        std::fs::rename(&aside, dir).map_err(|e| Error::io_at(dir, e))?;
        return Ok(false);
    }
    let file = aside.join("SKILL.md");
    std::fs::remove_file(&file).map_err(|e| Error::io_at(&file, e))?;
    let _ = std::fs::remove_dir(&aside);
    Ok(true)
}

/// Links `dir` to the canonical folder, or writes a marked copy there when
/// no link can be made. `dir` is missing or an empty real folder.
fn link_or_copy(
    links: &dyn DirLink,
    dir: &Path,
    canonical: Option<&Path>,
    rendered: &str,
) -> Result<()> {
    let _ = std::fs::remove_dir(dir);
    if let Some(canonical) = canonical {
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent).map_err(|e| Error::io_at(parent, e))?;
        }
        if links.create_dir_link(dir, canonical).is_ok() {
            return Ok(());
        }
    }
    write_skill(dir, rendered)
}

/// Installs the skill at `t`. `canonical` is the canonical folder when it
/// holds our current skill: only then are other folders linked to it.
fn install_skill(
    links: &dyn DirLink,
    t: &SkillTarget,
    canonical: Option<&Path>,
    canonical_dir: &Path,
    rendered: &str,
) -> Result<()> {
    // Already the canonical folder, through a linked skills folder.
    if !t.canonical && shares_canonical_folder(&t.dir, canonical_dir) {
        return Ok(());
    }
    let (state, layout) = skill_state(links, t, canonical_dir, rendered)?;
    match (state, layout) {
        (SkillState::Foreign, _) => Err(Error::AlreadyExists(format!(
            "{} holds a skill BroScribe did not write; left alone",
            t.dir.display()
        ))),
        // The link is right; the canonical folder is installed on its own.
        (_, Some(Layout::Link)) => Ok(()),
        (_, _) if t.canonical => match state {
            SkillState::Current => Ok(()),
            _ => write_skill(&t.dir, rendered),
        },
        (SkillState::Missing, _) => link_or_copy(links, &t.dir, canonical, rendered),
        // Our copy alone in its folder (a legacy install, or a copy made
        // when linking failed) becomes a link; where none can be made it
        // stays and is brought up to date below.
        _ if let Some(canonical) = canonical
            && only_skill_file(&t.dir)
            && copy_to_link(links, &t.dir, canonical)? =>
        {
            Ok(())
        }
        // Files the user added stay; only our `SKILL.md` is brought up to date.
        (SkillState::Current, _) => Ok(()),
        _ => write_skill(&t.dir, rendered),
    }
}

fn uninstall_skill(
    links: &dyn DirLink,
    t: &SkillTarget,
    canonical_dir: &Path,
    rendered: &str,
) -> Result<()> {
    if !t.canonical && shares_canonical_folder(&t.dir, canonical_dir) {
        return Ok(());
    }
    match skill_state(links, t, canonical_dir, rendered)? {
        // Only the link itself; never what it points at.
        (_, Some(Layout::Link)) => links.remove_dir_link(&t.dir),
        (state, _) if state.ours() => {
            let file = t.dir.join("SKILL.md");
            std::fs::remove_file(&file).map_err(|e| Error::io_at(&file, e))?;
            // Only an empty folder goes; anything the user added stays.
            let _ = std::fs::remove_dir(&t.dir);
            Ok(())
        }
        _ => Ok(()),
    }
}

// ---- agents commands ----

fn status_value(ctx: &Ctx<'_>) -> Result<Value> {
    let env = &ctx.deps.agents;
    let home = home(env)?;
    let agents = detect(env);
    let link = link_path(home);
    let rendered = render_skill(&env.cli);
    let canonical = under(home, CANONICAL_SKILL);
    let skills: Vec<Value> = skill_targets(home, env.links.as_ref(), &agents)
        .into_iter()
        .map(|t| {
            let path = text(&t.dir.join("SKILL.md"));
            match skill_state(env.links.as_ref(), &t, &canonical, &rendered) {
                Ok((state, layout)) => json!({
                    "target": t.target, "path": path,
                    "state": state.as_str(), "layout": layout.map(Layout::as_str),
                }),
                Err(e) => json!({
                    "target": t.target, "path": path, "state": "unreadable",
                    "layout": null, "error_code": e.code(), "error": e.to_string(),
                }),
            }
        })
        .collect();
    let config = ctx.config()?;
    Ok(json!({
        "cli": {
            "path": text(&env.cli),
            "link": { "path": text(&link), "state": link_state(&link, &env.cli).as_str() },
        },
        "agents": agents_json(&agents),
        "skills": skills,
        "skill_enabled": config.agents.skill_enabled(),
        "mcp": {
            "enabled": config.mcp_enabled(),
            "tools": catalog::summary_json(&config),
            "last": load_last(ctx.data_dir(), &ctx.background_notes())?,
        },
    }))
}

fn write_status(out: &mut dyn std::io::Write, status: &Value) -> std::io::Result<()> {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    writeln!(out, "CLI: {}", text(&status["cli"]["path"]))?;
    let link = &status["cli"]["link"];
    if link["state"] == LinkState::Unsupported.as_str() {
        writeln!(out, "Link: not available on this system")?;
    } else {
        writeln!(
            out,
            "Link {}: {}",
            text(&link["path"]),
            text(&link["state"])
        )?;
    }
    if status["skill_enabled"] == false {
        writeln!(out, "Skill: turned off")?;
    }
    for s in status["skills"].as_array().into_iter().flatten() {
        if let Some(error) = s["error"].as_str() {
            writeln!(out, "Skill {}: {error}", text(&s["path"]))?;
            continue;
        }
        match s["layout"].as_str() {
            Some(layout @ ("link" | "copy")) => writeln!(
                out,
                "Skill {}: {} ({layout})",
                text(&s["path"]),
                text(&s["state"])
            )?,
            _ => writeln!(out, "Skill {}: {}", text(&s["path"]), text(&s["state"]))?,
        }
    }
    let agents = status["agents"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if agents.is_empty() {
        writeln!(out, "No AI agent found.")?;
    }
    for a in agents {
        writeln!(out, "Agent {}: {}", text(&a["name"]), text(&a["path"]))?;
    }
    let mcp = if status["mcp"]["enabled"] == true {
        "allowed"
    } else {
        "off"
    };
    writeln!(out, "MCP access: {mcp}")?;
    let last = serde_json::from_value(status["mcp"]["last"].clone()).ok();
    write_last(out, last.as_ref())
}

pub(super) fn status(ctx: &mut Ctx<'_>) -> Result<()> {
    let value = status_value(ctx)?;
    ctx.emit(value.clone(), |out| write_status(out, &value))
}

/// Refuses to register this CLI where the platform says its location does
/// not last (a copy macOS translocated, a read-only volume, a temporary
/// folder): a link, skill or MCP entry would point at a path that
/// disappears. Runs before anything is written; a location that cannot be
/// read refuses too. Status, uninstall and disable never call it.
fn check_location(env: &AgentEnv) -> Result<()> {
    let notes = env.about.read()?.location_notes;
    let problem = notes.iter().find_map(|note| match note {
        LocationNote::Translocated => Some("a copy macOS translocated from a download"),
        LocationNote::ReadOnlyVolume => Some("a read-only volume"),
        LocationNote::Temporary => Some("a temporary folder"),
        LocationNote::NetworkVolume => None,
    });
    match problem {
        Some(problem) => Err(Error::Unsupported(format!(
            "BroScribe runs from {problem}, so agents could not find it later; install it (Applications on macOS), open it from there and try again. Nothing was registered."
        ))),
        None => Ok(()),
    }
}

/// Installs (`install`) or removes the link and every skill folder; one
/// result row per item. Install checks this CLI's location first, then
/// makes the link, the canonical folder and the agents' folders. Removal
/// covers every agent in the registry, detected or not, in reverse: the
/// agents' links and copies, then the canonical folder, then the link.
pub(super) fn change_agent_tools(env: &AgentEnv, install: bool) -> Result<Vec<Value>> {
    let home = home(env)?;
    if install {
        check_location(env)?;
    }
    let links = env.links.as_ref();
    let agents = detect(env);
    let rendered = render_skill(&env.cli);
    let link = link_path(home);
    let canonical_dir = under(home, CANONICAL_SKILL);
    let mut results = Vec::new();
    if install {
        results.push(item_row("link", &link, install_link(&link, &env.cli)));
    }
    let mut targets = skill_targets(home, links, &agents);
    if !install {
        // The canonical folder goes last, after every link to it.
        targets.rotate_left(1);
    }
    let mut canonical = None;
    for t in targets {
        let r = if install {
            let r = install_skill(links, &t, canonical, &canonical_dir, &rendered);
            if t.canonical && r.is_ok() {
                canonical = Some(canonical_dir.as_path());
            }
            r
        } else {
            uninstall_skill(links, &t, &canonical_dir, &rendered)
        };
        let r = r.map(|()| ItemOutcome::Done);
        results.push(item_row(
            &format!("skill:{}", t.target),
            &t.dir.join("SKILL.md"),
            r,
        ));
    }
    if !install {
        results.push(item_row("link", &link, uninstall_link(&link, &env.cli)));
    }
    Ok(results)
}

pub(super) fn unregister_all(deps: &crate::Deps) -> Vec<(String, std::result::Result<(), String>)> {
    mcp_agents(&deps.agents)
        .iter()
        .map(|agent| {
            (
                agent.spec.id.clone(),
                unregister(&deps.agents, &deps.execution, agent),
            )
        })
        .collect()
}

/// What an `agents` command changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Change {
    /// `agents install`: saves `[agents] skill_enabled = true`.
    Install,
    /// `agents uninstall`: saves `[agents] skill_enabled = false`.
    Uninstall,
    /// `agents refresh` (the app at start): the link and the skill, unless
    /// turned off; saves nothing.
    Refresh,
}

/// `agents install|uninstall|refresh`: one result per item; an item's
/// failure is reported beside the others, never aborting them. Install and
/// refresh first check this CLI's location ([`check_location`]). Each runs
/// under [`AgentsLock`], and refresh rereads `[agents] skill_enabled` under
/// it, so it never undoes an opt-out saved meanwhile.
pub(super) fn install(ctx: &mut Ctx<'_>, change_kind: Change) -> Result<()> {
    let install = change_kind != Change::Uninstall;
    if install {
        check_location(&ctx.deps.agents)?;
    }
    let data_dir = ctx.data_dir().to_path_buf();
    let _lock = AgentsLock::acquire(&data_dir, AgentsLock::WAIT)?;
    // A failure to save `[agents] skill_enabled` is an item of its own: an
    // uninstall that could not save the opt-out must not read as clean,
    // since the app's refresh would install the skill again.
    let mut setting = None;
    if change_kind == Change::Refresh {
        if !Config::load(&data_dir)?.agents.skill_enabled() {
            let value = json!({ "results": [], "skipped": "disabled" });
            return ctx.emit(value, |out| {
                writeln!(out, "The BroScribe skill is turned off.")
            });
        }
    } else {
        if let Err(e) = Config::update(&data_dir, |c| {
            c.agents.skill_enabled = Some(install);
            Ok(())
        }) {
            setting = Some(item_row(
                "setting:skill_enabled",
                &data_dir.join("config.toml"),
                Err(e),
            ));
        }
    }
    let mut results = change_agent_tools(&ctx.deps.agents, install)?;
    results.extend(setting);
    // The items above already changed the disk: a status that cannot be
    // read (an unreadable config or registration record) is reported beside
    // them, never in their place.
    let status = status_value(ctx);
    let mut value = json!({ "results": results });
    match &status {
        Ok(status) => value["status"] = status.clone(),
        Err(e) => {
            value["status_error"] = json!({ "code": e.code(), "message": e.to_string() });
        }
    }
    ctx.emit(value, |out| {
        for r in &results {
            write_item(out, r)?;
        }
        match &status {
            Ok(status) => write_status(out, status),
            Err(e) => writeln!(out, "Status unavailable: {e}"),
        }
    })
}

// ---- MCP registration ----

/// The agent's `mcp add` argv with this CLI's path (`agents.toml`).
fn add_args(spec: &AgentSpec, cli: &str) -> Vec<String> {
    let args = spec.mcp_add.as_deref().unwrap_or_default();
    args.iter().map(|a| a.replace("{cli}", cli)).collect()
}

/// The agent's `mcp remove` argv (`agents.toml`).
fn remove_args(spec: &AgentSpec) -> Vec<String> {
    spec.mcp_remove.clone().unwrap_or_default()
}

/// A failed vendor command: its first output line (stderr first), capped.
struct VendorFailure {
    message: String,
    /// Lowercased stdout and stderr, to recognise known outcomes.
    output: String,
}

/// Builds the allow-listed child environment for a vendor CLI on demand.
fn vendor_env(env: &AgentEnv, program: &Path) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let path = agent_child_path(program, &env.search);
    match &env.vars {
        crate::AgentVars::Process => child_env(std::env::vars_os(), &path),
        crate::AgentVars::Explicit(entries) => child_env(entries.iter().cloned(), &path),
    }
}

/// One vendor command, its process tree contained by `execution` (ended
/// with the call on success, failure and timeout).
fn vendor(
    env: &AgentEnv,
    execution: &ExecutionContext,
    program: &Path,
    args: &[String],
) -> std::result::Result<(), VendorFailure> {
    let fail = |message: String| VendorFailure {
        output: message.to_lowercase(),
        message,
    };
    let sandbox = Sandbox::new().map_err(|e| fail(e.to_string()))?;
    // Script launchers (`#!/usr/bin/env node`, Windows `.cmd` shims) find
    // their runtime beside the CLI or in the usual install folders.
    let vars = vendor_env(env, program);
    let out = run(
        &RunSpec {
            program,
            args,
            cwd: sandbox.path(),
            env: &vars,
            stdin: None,
            timeout: VENDOR_TIMEOUT,
        },
        execution,
    )
    .map_err(|e| fail(e.to_string()))?;
    if out.status.success() {
        return Ok(());
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first = out
        .stderr_head
        .lines()
        .chain(stdout.lines())
        .map(str::trim)
        .find(|l| !l.is_empty());
    let mut message = match first {
        Some(line) => line.to_owned(),
        None => format!("exited with {}", out.status),
    };
    if message.len() > MESSAGE_MAX {
        message.truncate(message.floor_char_boundary(MESSAGE_MAX));
        message.push('…');
    }
    Err(VendorFailure {
        output: format!("{}\n{stdout}", out.stderr_head).to_lowercase(),
        message,
    })
}

/// `mcp add`; when the vendor reports an existing entry, `mcp remove` then
/// `mcp add` once, so the entry records this CLI's current path.
fn register(
    env: &AgentEnv,
    execution: &ExecutionContext,
    agent: &Agent,
) -> std::result::Result<(), String> {
    let cli = env
        .cli
        .to_str()
        .ok_or_else(|| format!("this CLI's path is not UTF-8: {}", env.cli.display()))?;
    let program = agent.binary.as_deref().unwrap_or(&agent.path);
    let add = add_args(agent.spec, cli);
    match vendor(env, execution, program, &add) {
        Ok(()) => Ok(()),
        Err(f) if f.output.contains("already exists") => {
            vendor(env, execution, program, &remove_args(agent.spec)).map_err(|f| f.message)?;
            vendor(env, execution, program, &add).map_err(|f| f.message)
        }
        Err(f) => Err(f.message),
    }
}

/// A missing runtime or config file is a failure, even if another line
/// of the vendor output names the server we tried to remove.
fn registration_absent(output: &str) -> bool {
    output.lines().any(|line| {
        let line = line.replace(['\'', '"', '`', ':'], "");
        [
            "no mcp server named broscribe found",
            "no mcp server found with name broscribe",
            "mcp server broscribe not found",
            "mcp server broscribe does not exist",
        ]
        .iter()
        .any(|&message| {
            line.split_once(message)
                .is_some_and(|(_, tail)| tail.is_empty() || tail.starts_with([' ', '.']))
        })
    })
}

/// `mcp remove`; an entry that is not there counts as removed.
fn unregister(
    env: &AgentEnv,
    execution: &ExecutionContext,
    agent: &Agent,
) -> std::result::Result<(), String> {
    let program = agent.binary.as_deref().unwrap_or(&agent.path);
    match vendor(env, execution, program, &remove_args(agent.spec)) {
        Ok(()) => Ok(()),
        Err(f) if registration_absent(&f.output) => Ok(()),
        Err(f) => Err(f.message),
    }
}

/// File in the data folder holding the result of the last `mcp
/// enable|disable`.
const LAST_FILE: &str = "mcp-registrations.json";

/// The result of the last `mcp enable|disable|register|unregister` (`last` in
/// `mcp status` and `agents status`): what each vendor command answered then,
/// not what each agent's own config holds now. Holds no transcript text.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct LastRegistration {
    /// `enable`, `disable`, `register`, or `unregister`.
    action: String,
    /// RFC 3339, UTC.
    at: String,
    agents: Vec<RegistrationResult>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct RegistrationResult {
    name: String,
    ok: bool,
    error: Option<String>,
    /// `register` or `unregister` when `mcp register|unregister` changed
    /// only this agent after the record's `action`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    action: Option<String>,
}

/// The saved last result; `None` before the first `mcp enable|disable`. An
/// unreadable record (corrupt, or from an incompatible version) is only a
/// past report, so it reads as absent with a warning instead of failing the
/// status commands; the next `mcp enable|disable` replaces it.
fn load_last(data_dir: &Path, notes: &crate::BackgroundNotes) -> Result<Option<LastRegistration>> {
    match broscribe_core::fsutil::read_json(&data_dir.join(LAST_FILE)) {
        Ok(last) => Ok(Some(last)),
        Err(Error::NotFound(_)) => Ok(None),
        Err(Error::Schema(e)) => {
            notes.push(format!("warning: ignoring an unreadable {LAST_FILE}: {e}"));
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Replaces the saved last result atomically; the file is mode 0600 from
/// before its first byte is written.
fn save_last(data_dir: &Path, last: &LastRegistration) -> Result<()> {
    std::fs::create_dir_all(data_dir).map_err(|e| Error::io_at(data_dir, e))?;
    let path = data_dir.join(LAST_FILE);
    let mut bytes = serde_json::to_vec_pretty(last)
        .map_err(|e| Error::Internal(format!("serialising {}: {e}", path.display())))?;
    bytes.push(b'\n');
    broscribe_core::fsutil::write_atomic_with_mode(&path, &bytes, Some(0o600))
}

fn write_last(
    out: &mut dyn std::io::Write,
    last: Option<&LastRegistration>,
) -> std::io::Result<()> {
    let Some(last) = last else {
        return Ok(());
    };
    let mixed = last
        .agents
        .iter()
        .any(|a| a.action.as_deref().is_some_and(|act| act != last.action));
    if mixed {
        writeln!(out, "Last registration result ({}):", last.at)?;
    } else {
        writeln!(
            out,
            "Last registration result ({}, {}):",
            last.action, last.at
        )?;
    }
    if last.agents.is_empty() {
        writeln!(out, "  no agent CLI was found")?;
    }
    for a in &last.agents {
        let label = match a.action.as_deref() {
            Some(act) => format!("{} ({act})", a.name),
            None => a.name.clone(),
        };
        match &a.error {
            None => writeln!(out, "  {label}: ok")?,
            Some(e) => writeln!(out, "  {label}: failed: {e}")?,
        }
    }
    Ok(())
}

/// `mcp enable` / `mcp disable`: saves the flag in the data directory's
/// config (authoritative: a vendor failure never rolls it back; no library
/// is opened or created), then (re)registers with or unregisters from
/// every detected agent CLI, and saves the per-agent results as the last
/// registration result. Enable first checks this CLI's location
/// ([`check_location`]): an unsuitable one changes nothing.
pub(super) fn mcp_switch(ctx: &mut Ctx<'_>, enable: bool) -> Result<()> {
    if enable {
        check_location(&ctx.deps.agents)?;
    }
    let _lock = AgentsLock::acquire(ctx.data_dir(), AgentsLock::WAIT)?;
    let (config, ()) = Config::update(ctx.data_dir(), |c| {
        c.mcp.enabled = Some(enable);
        // Turning MCP on saves the default Basic set, so only an install
        // that was on before tools could be chosen reports it as defaulted.
        if enable && c.mcp.tools.is_none() {
            c.mcp.tools = Some(McpToolsConfig::Preset(McpToolsPreset::Basic));
        }
        Ok(())
    })?;
    let enabled = config.mcp_enabled();
    let deps = ctx.deps;
    let env = &deps.agents;
    let results: Vec<RegistrationResult> = mcp_agents(env)
        .iter()
        .map(|agent| {
            let r = if enable {
                register(env, &deps.execution, agent)
            } else {
                unregister(env, &deps.execution, agent)
            };
            RegistrationResult {
                name: agent.spec.id.clone(),
                ok: r.is_ok(),
                error: r.err(),
                action: None,
            }
        })
        .collect();
    let last = LastRegistration {
        action: if enable { "enable" } else { "disable" }.to_owned(),
        at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        agents: results,
    };
    // The commands already ran: report them even if the record is not saved.
    let saved = save_last(ctx.data_dir(), &last);
    if let Err(e) = &saved {
        ctx.note(format!(
            "warning: the registration result was not saved: {e}"
        ));
    }
    let results = &last.agents;
    let value = json!({
        "enabled": enabled,
        "at": last.at,
        "registration_saved": saved.is_ok(),
        "agents": crate::to_value(results)?,
    });
    ctx.emit(value, |out| {
        writeln!(
            out,
            "MCP access: {}",
            if enabled { "allowed" } else { "off" }
        )?;
        if results.is_empty() {
            writeln!(out, "No agent CLI found.")?;
        }
        let verb = if enable { "registered" } else { "unregistered" };
        for r in results {
            match &r.error {
                None => writeln!(out, "{}: {verb}", r.name)?,
                Some(e) => writeln!(out, "{}: {e}", r.name)?,
            }
        }
        Ok(())
    })
}

/// `mcp status`: the flag, the detected agent CLIs and the last registration
/// result. Registration in each agent's own config is not read back.
pub(super) fn mcp_status(ctx: &mut Ctx<'_>) -> Result<()> {
    let config = ctx.config()?;
    let enabled = config.mcp_enabled();
    let tools = catalog::summary_json(&config);
    let agents = mcp_agents(&ctx.deps.agents);
    let last = load_last(ctx.data_dir(), &ctx.background_notes())?;
    let value = json!({
        "enabled": enabled,
        "tools": tools,
        "agents": agents_json(&agents),
        "last": last,
    });
    ctx.emit(value, |out| {
        writeln!(
            out,
            "MCP access: {}",
            if enabled { "allowed" } else { "off" }
        )?;
        writeln!(out, "Tools: {}", tools_line(&tools))?;
        for a in &agents {
            writeln!(out, "Agent {}: {}", a.spec.id, a.path.display())?;
        }
        write_last(out, last.as_ref())
    })
}

/// `Basic · 12 of 192 tools · about 2.1k tokens`.
fn tools_line(summary: &Value) -> String {
    let preset = match summary["preset"].as_str().unwrap_or_default() {
        "basic" => "Basic",
        "read" => "Read only",
        "all" => "All",
        _ => "Custom",
    };
    let tokens = summary["tokens"].as_u64().unwrap_or_default();
    let tokens = if tokens >= 1000 {
        format!("{:.1}k", tokens as f64 / 1000.0)
    } else {
        tokens.to_string()
    };
    format!(
        "{preset} · {} of {} tools · about {tokens} tokens",
        summary["enabled_count"], summary["total_count"]
    )
}

#[derive(serde::Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum ToolsInput {
    Set(McpToolsConfig),
    Edit {
        expected_enabled: Vec<String>,
        tools: McpToolsConfig,
    },
}

/// `mcp tools [show|set]`: the tools agents see. Reads and saves
/// `[mcp] tools` whether or not MCP is on, so they can be chosen first.
pub(super) fn mcp_tools(ctx: &mut Ctx<'_>, action: Option<McpToolsCmd>) -> Result<()> {
    let config = match action.unwrap_or(McpToolsCmd::Show) {
        McpToolsCmd::Show => ctx.config()?,
        McpToolsCmd::Set {
            preset,
            tools,
            spec_stdin,
        } => {
            let mut expected = None;
            let spec = match (preset, tools, spec_stdin) {
                (Some(preset), None, false) => McpToolsConfig::Preset(match preset {
                    McpToolsPresetArg::Basic => McpToolsPreset::Basic,
                    McpToolsPresetArg::Read => McpToolsPreset::Read,
                    McpToolsPresetArg::All => McpToolsPreset::All,
                }),
                (None, Some(tools), false) => McpToolsConfig::List(tools),
                (None, None, true) => match ctx.input_json("mcp tools set")? {
                    ToolsInput::Set(spec) => spec,
                    ToolsInput::Edit {
                        expected_enabled,
                        tools,
                    } => {
                        expected = Some(expected_enabled);
                        tools
                    }
                },
                _ => {
                    return Err(Error::InvalidInput(
                        "give one of --preset, --tools or --spec-stdin".into(),
                    ));
                }
            };
            let spec = catalog::validate(spec)?;
            Config::update(ctx.data_dir(), |c| {
                // Compare under the write lock. A picker opened before a CLI
                // restriction must never restore the old permissions.
                if let Some(names) = expected
                    && (!c.mcp_enabled() || catalog::selection(c).enabled.into_iter().ne(names))
                {
                    return Err(Error::Service {
                        code: "mcp_tools_changed",
                        message: "MCP access changed. Check the current tools and try again."
                            .into(),
                    });
                }
                c.mcp.tools = Some(spec);
                Ok(())
            })?
            .0
        }
    };
    let report = catalog::report_json(&config);
    ctx.emit(report.clone(), |out| {
        writeln!(out, "Tools: {}", tools_line(&report))?;
        if report["defaulted_from_upgrade"] == true {
            writeln!(
                out,
                "MCP was on before tools could be chosen: agents see Basic until you choose."
            )?;
        }
        for warning in report["warnings"].as_array().into_iter().flatten() {
            match warning.as_str() {
                Some("more_than_40_tools") => {
                    writeln!(out, "Warning: some apps use only the first 40 tools.")?
                }
                Some("more_than_128_tools") => writeln!(
                    out,
                    "Warning: some models reject requests with more than 128 tools."
                )?,
                _ => writeln!(
                    out,
                    "Warning: ignoring unknown saved tools: {}",
                    report["unknown_tools"]
                )?,
            }
        }
        for group in report["groups"].as_array().into_iter().flatten() {
            writeln!(out, "{}:", group["name"].as_str().unwrap_or_default())?;
            for tool in group["tools"].as_array().into_iter().flatten() {
                writeln!(
                    out,
                    "  [{}] {} ({}, {} tokens)",
                    if tool["enabled"] == true { "x" } else { " " },
                    tool["name"].as_str().unwrap_or_default(),
                    tool["access"].as_str().unwrap_or_default(),
                    tool["tokens"],
                )?;
            }
        }
        Ok(())
    })
}

/// `mcp register|unregister <AGENT>`: one agent CLI's `mcp add` or `mcp
/// remove`, recorded in the last registration result under that agent.
/// The `[mcp] enabled` flag is not changed.
pub(super) fn mcp_register(ctx: &mut Ctx<'_>, id: &str, register_it: bool) -> Result<()> {
    let Some(spec) = registry().iter().find(|spec| spec.id == id) else {
        let known: Vec<&str> = registry().iter().map(|s| s.id.as_str()).collect();
        return Err(Error::InvalidInput(format!(
            "unknown agent {id:?}; known agents: {}",
            known.join(", ")
        )));
    };
    if spec.mcp_add.is_none() {
        return Err(Error::InvalidInput(format!(
            "{} has no MCP registration command; connect it by hand (see `broscribe mcp`)",
            spec.name
        )));
    }
    let deps = ctx.deps;
    let env = &deps.agents;
    if register_it {
        check_location(env)?;
    }
    let agent = mcp_agents(env)
        .into_iter()
        .find(|agent| agent.spec.id == spec.id)
        .ok_or_else(|| Error::NotFound(format!("{} was not found on this computer", spec.name)))?;
    let _lock = AgentsLock::acquire(ctx.data_dir(), AgentsLock::WAIT)?;
    let enabled = ctx.config()?.mcp_enabled();
    let outcome = if register_it {
        register(env, &deps.execution, &agent)
    } else {
        unregister(env, &deps.execution, &agent)
    };
    let action = if register_it {
        "register"
    } else {
        "unregister"
    };
    let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let result = RegistrationResult {
        name: spec.id.clone(),
        ok: outcome.is_ok(),
        error: outcome.as_ref().err().cloned(),
        action: Some(action.to_owned()),
    };
    let saved = load_last(ctx.data_dir(), &ctx.background_notes()).and_then(|existing| {
        let mut last = existing.unwrap_or_else(|| LastRegistration {
            action: action.to_owned(),
            at: at.clone(),
            agents: Vec::new(),
        });
        last.at = at.clone();
        last.agents.retain(|a| a.name != spec.id);
        last.agents.push(result);
        save_last(ctx.data_dir(), &last)
    });
    if let Err(e) = &saved {
        ctx.note(format!(
            "warning: the registration result was not saved: {e}"
        ));
    }
    if let Err(message) = outcome {
        return Err(Error::Service {
            code: "agent_command_failed",
            message: format!("{}: {message}", spec.name),
        });
    }
    let value = json!({
        "agent": spec.id,
        "action": action,
        "ok": true,
        "at": at,
        "enabled": enabled,
        "registration_saved": saved.is_ok(),
    });
    ctx.emit(value, |out| {
        writeln!(out, "{}: {action}ed", spec.name)?;
        if !enabled {
            writeln!(
                out,
                "MCP access is off; `broscribe mcp enable` lets the agent connect."
            )?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::cli::Cli;

    /// Splits a command line the way a POSIX shell would for the simple
    /// quoting the skill uses (`'…'`, `"…"`), stopping at `<`, `>` or `|`.
    fn shell_words(line: &str) -> Vec<String> {
        let mut words = Vec::new();
        let mut word = String::new();
        let mut in_word = false;
        let mut chars = line.chars();
        while let Some(c) = chars.next() {
            match c {
                '\'' | '"' => {
                    in_word = true;
                    for q in chars.by_ref() {
                        if q == c {
                            break;
                        }
                        word.push(q);
                    }
                }
                '<' | '>' | '|' => break,
                c if c.is_whitespace() => {
                    if in_word {
                        words.push(std::mem::take(&mut word));
                        in_word = false;
                    }
                }
                c => {
                    in_word = true;
                    word.push(c);
                }
            }
        }
        if in_word {
            words.push(word);
        }
        words
    }

    #[test]
    fn every_skill_command_parses() {
        let mut in_block = false;
        let mut checked = 0;
        for line in SKILL_TEMPLATE.lines() {
            if line.trim_start().starts_with("```") {
                in_block = !in_block;
                continue;
            }
            if !in_block || !line.trim_start().starts_with("broscribe ") {
                continue;
            }
            let words = shell_words(line);
            if let Err(e) = Cli::try_parse_from(&words) {
                panic!("skill line does not parse: {line}\n{e}");
            }
            assert!(words.iter().any(|w| w == "--json"), "{line} lacks --json");
            checked += 1;
        }
        assert!(!in_block, "unclosed code block");
        assert!(checked >= 15, "only {checked} commands found");
    }

    #[test]
    fn skill_frontmatter_marker_and_render() {
        assert!(SKILL_TEMPLATE.starts_with("---\nname: broscribe\ndescription: "));
        assert!(has_marker(SKILL_TEMPLATE));
        let a = render_skill(Path::new(
            "/Applications/BroScribe.app/Contents/MacOS/broscribe",
        ));
        assert_eq!(
            a,
            render_skill(Path::new(
                "/Applications/BroScribe.app/Contents/MacOS/broscribe"
            ))
        );
        assert!(a.contains("`/Applications/BroScribe.app/Contents/MacOS/broscribe`"));
        assert!(!a.contains("{{cli}}"));
        let spaced = render_skill(Path::new("/Users/x/My Apps/broscribe"));
        assert!(spaced.contains("`'/Users/x/My Apps/broscribe'`"));
    }

    #[test]
    fn bundled_cli_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let macos = tmp.path().join("BroScribe.app/Contents/MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::write(macos.join("broscribe"), b"").unwrap();
        std::fs::write(macos.join("other"), b"").unwrap();
        assert!(is_bundled_cli(&macos.join("broscribe")));
        assert!(!is_bundled_cli(&macos.join("other")));
        assert!(!is_bundled_cli(&macos.join("missing")));
    }

    #[test]
    fn item_rows_and_their_lines() {
        let path = Path::new("/synthetic/home/.local/bin/broscribe");
        let line = |row: &Value| {
            let mut out = Vec::new();
            write_item(&mut out, row).unwrap();
            String::from_utf8(out).unwrap()
        };
        let done = item_row("link", path, Ok(ItemOutcome::Done));
        assert_eq!(
            done,
            json!({"item": "link", "path": "/synthetic/home/.local/bin/broscribe",
                   "ok": true, "error": null})
        );
        assert_eq!(line(&done), "link: ok\n");
        let skipped = item_row("link", path, Ok(ItemOutcome::Unsupported));
        assert_eq!(
            skipped,
            json!({"item": "link", "path": "/synthetic/home/.local/bin/broscribe",
                   "ok": true, "skipped": "unsupported", "error": null})
        );
        assert_eq!(line(&skipped), "link: not available on this system\n");
        let failed = item_row(
            "skill:claude",
            path,
            Err(Error::AlreadyExists("synthetic".into())),
        );
        assert_eq!(failed["ok"], false);
        assert!(failed.get("skipped").is_none());
        let message = failed["error"].as_str().unwrap();
        assert_eq!(line(&failed), format!("skill:claude: {message}\n"));

        let status = |state: LinkState| {
            let mut out = Vec::new();
            let value = json!({"cli": {"path": "/x/broscribe",
                "link": {"path": "/l/broscribe", "state": state.as_str()}}});
            write_status(&mut out, &value).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert!(status(LinkState::Unsupported).contains("Link: not available on this system\n"));
        assert!(status(LinkState::Missing).contains("Link /l/broscribe: missing\n"));
    }

    /// Off Unix the link is neither read nor made: status says so and
    /// install/uninstall skip it, even beside a real file at its path.
    #[test]
    fn the_link_is_unsupported_off_unix() {
        if FILE_LINKS {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let cli = tmp.path().join("broscribe.exe");
        std::fs::write(&cli, b"").unwrap();
        let link = tmp.path().join(".local").join("bin").join("broscribe");
        assert_eq!(link_state(&link, &cli), LinkState::Unsupported);
        assert_eq!(install_link(&link, &cli).unwrap(), ItemOutcome::Unsupported);
        assert!(link.symlink_metadata().is_err(), "nothing was created");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::fs::write(&link, b"someone else's").unwrap();
        assert_eq!(link_state(&link, &cli), LinkState::Unsupported);
        assert_eq!(
            uninstall_link(&link, &cli).unwrap(),
            ItemOutcome::Unsupported
        );
        assert_eq!(std::fs::read(&link).unwrap(), b"someone else's");
    }

    #[test]
    fn replacing_the_link_never_touches_taken_temporary_names() {
        if !FILE_LINKS {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (old, cli) = (dir.join("old-cli"), dir.join("new-cli"));
        std::fs::write(&old, b"").unwrap();
        std::fs::write(&cli, b"").unwrap();
        let link = dir.join("broscribe");
        symlink_file(&old, &link).unwrap();
        // Someone else's file and dangling symlink under the first names.
        let taken = [dir.join("t0"), dir.join("t1")];
        std::fs::write(&taken[0], b"keep me").unwrap();
        symlink_file(&dir.join("nowhere"), &taken[1]).unwrap();
        let free = dir.join("t2");
        let candidates = || taken.iter().cloned().chain([free.clone()]);

        replace_link(&link, &cli, candidates()).unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), cli);
        assert_eq!(std::fs::read(&taken[0]).unwrap(), b"keep me");
        assert_eq!(std::fs::read_link(&taken[1]).unwrap(), dir.join("nowhere"));
        assert!(free.symlink_metadata().is_err(), "renamed over the link");

        // Every name taken: nothing changes and nothing is removed.
        let err = replace_link(&link, &old, taken.iter().cloned()).unwrap_err();
        assert_eq!(err.code(), "already_exists");
        assert_eq!(std::fs::read_link(&link).unwrap(), cli);
        assert_eq!(std::fs::read(&taken[0]).unwrap(), b"keep me");
        assert!(taken[1].symlink_metadata().is_ok());

        // The real names are unique per call and hidden beside the link.
        let names: Vec<PathBuf> = temp_link_names(&link).collect();
        assert!(names.len() > 1);
        let mut unique = std::collections::HashSet::new();
        let legacy = link.with_file_name(format!(".broscribe.tmp-{}", std::process::id()));
        for name in &names {
            assert_ne!(name, &legacy);
            assert_eq!(name.parent(), Some(dir));
            assert!(
                name.file_name().unwrap().to_string_lossy().starts_with('.'),
                "{name:?}"
            );
            assert!(unique.insert(name), "duplicate temporary name {name:?}");
        }
    }

    #[test]
    fn last_registration_round_trips_privately() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        assert!(
            load_last(&data, &crate::BackgroundNotes::new())
                .unwrap()
                .is_none()
        );
        let last = LastRegistration {
            action: "enable".into(),
            at: "2026-11-15T12:00:00Z".into(),
            agents: vec![RegistrationResult {
                name: "codex".into(),
                ok: false,
                error: Some("synthetic failure".into()),
                action: None,
            }],
        };
        save_last(&data, &last).unwrap();
        let path = data.join(LAST_FILE);
        if FILE_LINKS {
            assert_eq!(broscribe_platform::links::unix_mode(&path), Some(0o600));
        }
        let back = load_last(&data, &crate::BackgroundNotes::new())
            .unwrap()
            .unwrap();
        assert_eq!(back.action, "enable");
        assert_eq!(back.agents[0].error.as_deref(), Some("synthetic failure"));
        // Only the record is left in the folder.
        let names: Vec<_> = std::fs::read_dir(&data).unwrap().flatten().collect();
        assert_eq!(names.len(), 1);
    }

    #[test]
    fn an_unreadable_last_registration_reads_as_absent() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(LAST_FILE), b"{not json").unwrap();
        assert!(
            load_last(tmp.path(), &crate::BackgroundNotes::new())
                .unwrap()
                .is_none()
        );
    }

    fn spec(id: &str) -> &'static AgentSpec {
        registry().iter().find(|s| s.id == id).unwrap()
    }

    #[test]
    fn the_shared_skill_folder_and_agy_match_the_registry() {
        assert_eq!(spec("codex").skill, CANONICAL_SKILL);
        assert_eq!(spec("agy").name, "Antigravity CLI");
        assert_eq!(spec("agy").skill, ".gemini/config/skills/broscribe");
    }

    #[test]
    fn vendor_argv() {
        let cli = "/x/broscribe";
        assert_eq!(
            add_args(spec("claude"), cli).join(" "),
            "mcp add --scope user broscribe -- /x/broscribe mcp"
        );
        assert_eq!(
            add_args(spec("codex"), cli).join(" "),
            "mcp add broscribe -- /x/broscribe mcp"
        );
        assert_eq!(
            add_args(spec("gemini"), cli).join(" "),
            "mcp add --scope user broscribe /x/broscribe mcp"
        );
        // agy 1.5.8 has no `--scope`.
        assert_eq!(
            add_args(spec("agy"), cli).join(" "),
            "mcp add broscribe -- /x/broscribe mcp"
        );
        assert_eq!(
            remove_args(spec("claude")).join(" "),
            "mcp remove --scope user broscribe"
        );
        assert_eq!(remove_args(spec("codex")).join(" "), "mcp remove broscribe");
        assert_eq!(
            remove_args(spec("gemini")).join(" "),
            "mcp remove --scope user broscribe"
        );
        assert_eq!(remove_args(spec("agy")).join(" "), "mcp remove broscribe");
        assert!(add_args(spec("cursor"), cli).is_empty());
    }

    /// A home with the canonical skill installed, for the fake-link tests.
    struct Skills {
        _tmp: tempfile::TempDir,
        home: PathBuf,
        rendered: String,
    }

    impl Skills {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let home = tmp.path().join("home");
            let rendered = render_skill(Path::new("/synthetic/bin/broscribe"));
            write_skill(&under(&home, CANONICAL_SKILL), &rendered).unwrap();
            Self {
                _tmp: tmp,
                home,
                rendered,
            }
        }

        fn canonical(&self) -> PathBuf {
            under(&self.home, CANONICAL_SKILL)
        }

        fn claude(&self) -> SkillTarget {
            SkillTarget {
                target: "claude",
                dir: under(&self.home, ".claude/skills/broscribe"),
                canonical: false,
            }
        }

        fn state(&self, links: &dyn DirLink, t: &SkillTarget) -> (SkillState, Option<Layout>) {
            skill_state(links, t, &self.canonical(), &self.rendered).unwrap()
        }

        fn install(&self, links: &dyn DirLink, t: &SkillTarget) -> Result<()> {
            let canonical = self.canonical();
            install_skill(links, t, Some(&canonical), &canonical, &self.rendered)
        }

        fn uninstall(&self, links: &dyn DirLink, t: &SkillTarget) -> Result<()> {
            uninstall_skill(links, t, &self.canonical(), &self.rendered)
        }
    }

    #[test]
    fn agent_skill_folders_link_to_the_canonical_copy() {
        let s = Skills::new();
        let links = broscribe_platform::fakes::FakeDirLink::default();
        let t = s.claude();
        assert_eq!(s.state(&links, &t), (SkillState::Missing, None));
        s.install(&links, &t).unwrap();
        assert_eq!(links.links().get(&t.dir), Some(&s.canonical()));
        assert_eq!(
            s.state(&links, &t),
            (SkillState::Current, Some(Layout::Link))
        );
        s.install(&links, &t).unwrap();
        s.uninstall(&links, &t).unwrap();
        assert!(links.links().is_empty());
        // Only the link went; the canonical copy is untouched.
        assert_eq!(
            std::fs::read_to_string(s.canonical().join("SKILL.md")).unwrap(),
            s.rendered
        );
    }

    #[test]
    fn a_legacy_copy_becomes_a_link_unless_the_user_added_files() {
        let s = Skills::new();
        let links = broscribe_platform::fakes::FakeDirLink::default();
        let t = s.claude();
        write_skill(&t.dir, &format!("---\n{MARKER}\nold\n")).unwrap();
        assert_eq!(
            s.state(&links, &t),
            (SkillState::Outdated, Some(Layout::Copy))
        );
        s.install(&links, &t).unwrap();
        assert!(!t.dir.exists(), "the copy's folder was replaced");
        assert_eq!(links.links().get(&t.dir), Some(&s.canonical()));
        assert_eq!(siblings(&t.dir), Vec::<String>::new(), "nothing left aside");

        // A copy beside a file the user added stays a copy, brought up to date.
        let s = Skills::new();
        let links = broscribe_platform::fakes::FakeDirLink::default();
        let t = s.claude();
        write_skill(&t.dir, &format!("---\n{MARKER}\nold\n")).unwrap();
        std::fs::write(t.dir.join("notes.md"), b"mine").unwrap();
        s.install(&links, &t).unwrap();
        assert!(links.links().is_empty());
        assert_eq!(
            std::fs::read_to_string(t.dir.join("SKILL.md")).unwrap(),
            s.rendered
        );
        s.uninstall(&links, &t).unwrap();
        assert!(!t.dir.join("SKILL.md").exists());
        assert_eq!(std::fs::read(t.dir.join("notes.md")).unwrap(), b"mine");
    }

    #[test]
    fn a_failed_link_falls_back_to_a_marked_copy() {
        let s = Skills::new();
        let links = broscribe_platform::fakes::FakeDirLink::failing();
        let t = s.claude();
        s.install(&links, &t).unwrap();
        assert_eq!(
            s.state(&links, &t),
            (SkillState::Current, Some(Layout::Copy))
        );
        // A new CLI path re-renders the copy.
        let moved = render_skill(Path::new("/synthetic/moved/broscribe"));
        assert_eq!(
            skill_state(&links, &t, &s.canonical(), &moved).unwrap().0,
            SkillState::Outdated
        );
        let canonical = s.canonical();
        install_skill(&links, &t, Some(&canonical), &canonical, &moved).unwrap();
        assert_eq!(
            std::fs::read_to_string(t.dir.join("SKILL.md")).unwrap(),
            moved
        );
        s.uninstall(&links, &t).unwrap();
        assert!(!t.dir.exists());
    }

    #[test]
    fn foreign_links_and_folders_are_never_followed_or_removed() {
        let s = Skills::new();
        let t = s.claude();
        let elsewhere = s.home.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("SKILL.md"), MARKER).unwrap();
        let links = broscribe_platform::fakes::FakeDirLink::default().with_link(&t.dir, &elsewhere);
        assert_eq!(s.state(&links, &t), (SkillState::Foreign, None));
        assert_eq!(s.install(&links, &t).unwrap_err().code(), "already_exists");
        s.uninstall(&links, &t).unwrap();
        assert_eq!(links.links().get(&t.dir), Some(&elsewhere));
        assert!(elsewhere.join("SKILL.md").exists());

        // A relative link to the canonical folder is ours.
        std::fs::create_dir_all(t.dir.parent().unwrap()).unwrap();
        let links = broscribe_platform::fakes::FakeDirLink::default()
            .with_link(&t.dir, "../../.agents/skills/broscribe");
        assert_eq!(s.state(&links, &t).1, Some(Layout::Link));

        // A link at the canonical path is not ours.
        let canonical = SkillTarget {
            target: "agents",
            dir: s.home.join("other-canonical"),
            canonical: true,
        };
        let links = broscribe_platform::fakes::FakeDirLink::default()
            .with_link(&canonical.dir, s.canonical());
        assert_eq!(s.state(&links, &canonical), (SkillState::Foreign, None));
    }

    /// The names beside `dir` in its parent folder, `dir` itself left out.
    fn siblings(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| Some(OsStr::new(n)) != dir.file_name())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_copy_that_cannot_become_a_link_stays_in_place() {
        let s = Skills::new();
        let links = broscribe_platform::fakes::FakeDirLink::failing();
        let t = s.claude();
        write_skill(&t.dir, &format!("---\n{MARKER}\nold\n")).unwrap();
        s.install(&links, &t).unwrap();
        assert_eq!(
            s.state(&links, &t),
            (SkillState::Current, Some(Layout::Copy))
        );
        assert_eq!(
            std::fs::read_to_string(t.dir.join("SKILL.md")).unwrap(),
            s.rendered
        );
        assert_eq!(siblings(&t.dir), Vec::<String>::new(), "nothing left aside");
        // A current copy stays as it is.
        s.install(&links, &t).unwrap();
        assert_eq!(
            s.state(&links, &t),
            (SkillState::Current, Some(Layout::Copy))
        );
        assert_eq!(siblings(&t.dir), Vec::<String>::new());
    }

    #[test]
    fn only_skill_file_needs_every_entry_read() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(!only_skill_file(tmp.path()));
        std::fs::write(tmp.path().join("SKILL.md"), b"x").unwrap();
        assert!(only_skill_file(tmp.path()));
        std::fs::write(tmp.path().join("notes.md"), b"x").unwrap();
        assert!(!only_skill_file(tmp.path()));
        assert!(!only_skill_file(&tmp.path().join("missing")));
    }

    #[test]
    fn a_link_reports_the_canonical_folder_state() {
        let s = Skills::new();
        let t = s.claude();
        let links =
            broscribe_platform::fakes::FakeDirLink::default().with_link(&t.dir, s.canonical());
        assert_eq!(
            s.state(&links, &t),
            (SkillState::Current, Some(Layout::Link))
        );
        let file = s.canonical().join("SKILL.md");
        std::fs::write(&file, format!("{MARKER}\nold\n")).unwrap();
        assert_eq!(
            s.state(&links, &t),
            (SkillState::Outdated, Some(Layout::Link))
        );
        std::fs::write(&file, b"someone else's").unwrap();
        assert_eq!(
            s.state(&links, &t),
            (SkillState::Outdated, Some(Layout::Link))
        );
        std::fs::remove_file(&file).unwrap();
        std::fs::remove_dir(s.canonical()).unwrap();
        assert_eq!(
            s.state(&links, &t),
            (SkillState::Outdated, Some(Layout::Link))
        );
        // Install leaves the link as it is; uninstall removes only it.
        let canonical = s.canonical();
        install_skill(&links, &t, None, &canonical, &s.rendered).unwrap();
        assert_eq!(links.links().get(&t.dir), Some(&canonical));
        s.uninstall(&links, &t).unwrap();
        assert!(links.links().is_empty());
    }

    /// `~/.claude/skills` linked to `~/.agents/skills`: Claude Code's skill
    /// folder is the canonical one, never migrated, linked or removed.
    #[cfg(unix)]
    #[test]
    fn an_agent_skills_folder_linked_to_the_canonical_one_is_left_alone() {
        let s = Skills::new();
        let t = s.claude();
        let skills = t.dir.parent().unwrap();
        std::fs::create_dir_all(skills.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(s.canonical().parent().unwrap(), skills).unwrap();
        let links = broscribe_platform::fakes::FakeDirLink::default();
        assert!(shares_canonical_folder(&t.dir, &s.canonical()));
        let targets: Vec<&str> = skill_targets(&s.home, &links, &[])
            .iter()
            .map(|t| t.target)
            .collect();
        assert_eq!(targets, ["agents"]);
        s.install(&links, &t).unwrap();
        s.uninstall(&links, &t).unwrap();
        assert!(links.links().is_empty());
        assert_eq!(
            std::fs::read_to_string(s.canonical().join("SKILL.md")).unwrap(),
            s.rendered
        );
        assert!(s.canonical().is_dir());
    }

    /// A relative link whose `..` climbs out of a linked folder lands
    /// elsewhere on disk, even though its text collapses to the canonical
    /// path: it is foreign and uninstall leaves it.
    #[cfg(unix)]
    #[test]
    fn a_link_climbing_out_of_a_linked_folder_is_foreign() {
        let s = Skills::new();
        let t = s.claude();
        let elsewhere = s.home.join("elsewhere");
        std::fs::create_dir_all(elsewhere.join("a/b")).unwrap();
        write_skill(&elsewhere.join("a/.agents/skills/broscribe"), &s.rendered).unwrap();
        let skills = t.dir.parent().unwrap();
        std::fs::create_dir_all(skills.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("a/b"), skills).unwrap();
        let recorded = Path::new("../../.agents/skills/broscribe");
        let links = broscribe_platform::fakes::FakeDirLink::default().with_link(&t.dir, recorded);
        assert!(!links_to(&t.dir, recorded, &s.canonical()));
        assert_eq!(s.state(&links, &t), (SkillState::Foreign, None));
        s.uninstall(&links, &t).unwrap();
        assert_eq!(
            links.links().get(&t.dir).map(PathBuf::as_path),
            Some(recorded)
        );

        // The same text as a dangling link is not trusted either.
        let dangling = s.home.join(".gemini/skills/broscribe");
        assert!(!links_to(&dangling, recorded, &s.canonical()));
        // A dangling link recording the canonical path itself is ours.
        assert!(links_to(&dangling, &s.canonical(), &s.canonical()));
    }

    #[test]
    fn vendor_env_reads_process_lazily_and_keeps_empty_explicit_isolated() {
        let tmp = tempfile::tempdir().unwrap();
        let program = tmp.path().join("bin").join("codex");

        let from_proc = AgentEnv::from_process(tmp.path().join("broscribe"));
        assert_eq!(from_proc.vars, crate::AgentVars::Process);

        let isolated = AgentEnv::isolated(tmp.path());
        assert_eq!(isolated.vars, crate::AgentVars::Explicit(Vec::new()));
        let empty_vars = vendor_env(&isolated, &program);
        assert!(
            !empty_vars
                .iter()
                .any(|(k, _)| k == "HOME" || k == "USERPROFILE"),
            "empty explicit vars must never inherit host environment: {empty_vars:?}"
        );

        let mut explicit = isolated;
        explicit.vars = crate::AgentVars::Explicit(vec![
            ("HOME".into(), tmp.path().into()),
            ("CODEX_HOME".into(), tmp.path().join("codex").into()),
            ("SECRET_TOKEN".into(), "do-not-pass".into()),
        ]);
        let filtered = vendor_env(&explicit, &program);
        assert!(filtered.iter().any(|(k, _)| k == "HOME"));
        assert!(filtered.iter().any(|(k, _)| k == "CODEX_HOME"));
        assert!(!filtered.iter().any(|(k, _)| k == "SECRET_TOKEN"));
    }
}
