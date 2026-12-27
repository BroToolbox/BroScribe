//! `agents status|install|uninstall`, `mcp enable|disable|status` and
//! `app open-at-login` in process, with a temporary home, fake agent CLIs
//! (shell scripts that log their arguments) and an empty environment: the
//! user's real home and agent registrations are never touched.
#![cfg(unix)]

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use broscribe_cli::{AgentEnv, Deps, run_isolated as run, run_with_input};
use broscribe_models::llm::SearchPaths;
use broscribe_platform::about::{
    FakeAboutReader, InspectedInstallation, LocationNote, Packaging, PlatformAboutReader,
    SealState, SignatureFacts, SignatureKind, collect_about,
};
use broscribe_platform::fakes::FakeProcessProbe;
use serde_json::{Value, json};

const MARKER: &str = "<!-- broscribe-skill: managed -->";

/// The platform's About facts of a build running from where `notes` say.
fn about(notes: Vec<LocationNote>) -> Arc<dyn PlatformAboutReader> {
    Arc::new(FakeAboutReader::new(collect_about(
        "0.0.0-synthetic",
        InspectedInstallation {
            packaging: Packaging::Unbundled,
            resources: None,
            location_notes: notes,
            bundle: None,
            signature: SignatureFacts::without_notarization(
                SignatureKind::ManifestOnly,
                SealState::NotChecked,
            ),
            translated: None,
        },
    )))
}

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    deps: Deps,
}

#[test]
fn app_about_json_reports_platform_facts_and_missing_values_without_paths() {
    let mut fixture = Fixture::new(&[]);
    fixture.deps.agents.about = about(vec![LocationNote::Temporary]);
    let report = fixture.json(&["app", "about"]);
    assert_eq!(report["app_version"], "0.0.0-synthetic");
    assert_eq!(report["architecture"]["arch"], std::env::consts::ARCH);
    assert!(report["architecture"]["translated"].is_null());
    assert_eq!(report["packaging"], "unbundled");
    assert_eq!(report["location_notes"], json!(["temporary"]));
    assert_eq!(report["build"]["state"], "missing");
    assert_eq!(report["signature"]["notarization"], "not_applicable");
    assert_eq!(report["licences"]["state"], "missing");
    assert_eq!(report["mismatches"], json!([]));
    assert!(!report.to_string().contains(fixture.root.to_str().unwrap()));
}

impl Fixture {
    /// A home, this CLI at `root/bin/broscribe` and fake agents in
    /// `root/agents` (only the named ones).
    fn new(agents: &[(&str, &str)]) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        // Canonical, as `AgentEnv::from_process` makes it (macOS temp
        // folders sit behind a symlink).
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("broscribe"), b"#!/bin/sh\n").unwrap();
        let agent_dir = root.join("agents");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        for (name, body) in agents {
            let path = agent_dir.join(name);
            let log = root.join(format!("{name}.log"));
            let script = format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\nstate='{}'\n{body}\n",
                log.display(),
                root.join(format!("{name}.registered")).display(),
            );
            broscribe_platform::fakes::write_script(&path, script);
        }
        let deps = Deps {
            process: Box::new(FakeProcessProbe::new(1)),
            agents: AgentEnv {
                cli: bin.join("broscribe"),
                home: Some(root.join("home")),
                search: SearchPaths::new(vec![agent_dir]),
                vars: broscribe_cli::AgentVars::Explicit(Vec::new()),
                // An installed build: no location note.
                about: about(Vec::new()),
                uninstall: Arc::new(broscribe_platform::uninstall::FakeDesktopUninstall::default()),
                // Real symlinks in the temporary home.
                links: broscribe_platform_native::NativePlatform::dir_link(),
                handoff_timeout: broscribe_platform::shell::HANDOFF_TIMEOUT,
            },
            ..Deps::fake(&root)
        };
        Self {
            _tmp: tmp,
            root,
            deps,
        }
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn cli(&self) -> PathBuf {
        self.root.join("bin").join("broscribe")
    }

    fn link(&self) -> PathBuf {
        self.home().join(".local/bin/broscribe")
    }

    fn skill(&self, target: &str) -> PathBuf {
        self.home()
            .join(format!(".{target}/skills/broscribe/SKILL.md"))
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut argv: Vec<OsString> = vec![
            "broscribe".into(),
            "--json".into(),
            "--library".into(),
            self.root.join("library").into(),
        ];
        argv.extend(args.iter().map(OsString::from));
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(argv, &self.deps, &mut out, &mut err);
        let v: Value = serde_json::from_slice(&out).unwrap_or(Value::Null);
        assert_eq!(code, 0, "{args:?}: {v} {}", String::from_utf8_lossy(&err));
        v
    }

    fn log(&self, agent: &str) -> Vec<String> {
        std::fs::read_to_string(self.root.join(format!("{agent}.log")))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// `--json <args>` that must fail with exit code 1; the error envelope.
    fn fails(&self, args: &[&str]) -> Value {
        let mut argv: Vec<OsString> = vec!["broscribe".into(), "--json".into()];
        argv.extend(args.iter().map(OsString::from));
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(argv, &self.deps, &mut out, &mut err);
        let v: Value = serde_json::from_slice(&out).unwrap_or(Value::Null);
        assert_eq!(code, 1, "{args:?}: {v} {}", String::from_utf8_lossy(&err));
        v
    }

    fn text(&self, args: &[&str]) -> String {
        let mut argv: Vec<OsString> = vec!["broscribe".into()];
        argv.extend(args.iter().map(OsString::from));
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(argv, &self.deps, &mut out, &mut err);
        let s = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{args:?}: {s} {}", String::from_utf8_lossy(&err));
        s
    }

    fn stdin_json(&self, args: &[&str], input: &str) -> (i32, Value) {
        let mut argv: Vec<OsString> = vec!["broscribe".into(), "--json".into()];
        argv.extend(args.iter().map(OsString::from));
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_with_input(argv, &self.deps, Some(input.to_owned()), &mut out, &mut err);
        let v: Value = serde_json::from_slice(&out).unwrap_or(Value::Null);
        (code, v)
    }
}

#[test]
fn corrupt_registration_warns_through_the_injected_error_stream() {
    let f = Fixture::new(&[]);
    let data = f.deps.paths.data_dir();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("mcp-registrations.json"), b"{not json").unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run(
        ["broscribe", "--json", "mcp", "status"]
            .map(OsString::from)
            .into(),
        &f.deps,
        &mut out,
        &mut err,
    );
    assert_eq!(code, 0);
    let status: Value = serde_json::from_slice(&out).unwrap();
    assert!(status["last"].is_null());
    assert!(
        String::from_utf8(err)
            .unwrap()
            .contains("mcp-registrations.json"),
        "the injected error stream must receive the warning"
    );
}

fn results(v: &Value) -> Vec<(String, bool)> {
    v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["item"].as_str().unwrap().to_owned(),
                r["ok"].as_bool().unwrap(),
            )
        })
        .collect()
}

fn skill_states(status: &Value) -> Vec<(String, String)> {
    status["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["target"].as_str().unwrap().to_owned(),
                s["state"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn pair(a: &str, b: &str) -> (String, String) {
    (a.to_owned(), b.to_owned())
}

#[test]
fn uninstall_reports_unreadable_skills_without_touching_them() {
    let f = Fixture::new(&[]);
    f.json(&["agents", "install"]);
    let file = f.skill("agents");
    let contents = [MARKER.as_bytes(), b"\n\xff"].concat();
    std::fs::write(&file, &contents).unwrap();
    // A non-directory parent also prevents inspection of this agent's skill.
    std::fs::write(f.home().join(".claude"), b"keep").unwrap();
    let status = f.json(&["agents", "status"]);
    assert_eq!(status["mcp"]["enabled"], false);
    assert_eq!(
        skill_states(&status),
        [pair("agents", "unreadable"), pair("claude", "unreadable")]
    );
    for row in status["skills"].as_array().unwrap() {
        assert_eq!(row["error_code"], "io");
        assert!(row["error"].is_string());
    }
    let removed = f.json(&["agents", "uninstall"]);
    assert_eq!(removed["status"]["skills"], status["skills"]);
    for item in ["skill:agents", "skill:claude"] {
        assert!(
            results(&removed).contains(&(item.to_owned(), false)),
            "{removed}"
        );
    }
    assert_eq!(std::fs::read(file).unwrap(), contents);
    assert_eq!(std::fs::read(f.home().join(".claude")).unwrap(), b"keep");
    assert!(!f.link().exists());
}

#[test]
fn install_and_uninstall_link_and_skills() {
    let f = Fixture::new(&[("claude", "exit 0"), ("codex", "exit 0")]);
    let status = f.json(&["agents", "status"]);
    assert_eq!(status["cli"]["path"], f.cli().to_str().unwrap());
    assert_eq!(status["cli"]["link"]["path"], f.link().to_str().unwrap());
    assert_eq!(status["cli"]["link"]["state"], "missing");
    let names: Vec<&str> = status["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["claude", "codex"]);
    assert_eq!(
        skill_states(&status),
        [pair("agents", "missing"), pair("claude", "missing")]
    );
    // No registration has run yet, so there is no last result.
    assert_eq!(
        status["mcp"],
        json!({
            "enabled": false,
            "tools": status["mcp"]["tools"].clone(),
            "last": null,
        })
    );
    assert_eq!(status["mcp"]["tools"]["preset"], "basic");
    assert_eq!(status["mcp"]["tools"]["enabled_count"], 12);

    let installed = f.json(&["agents", "install"]);
    assert_eq!(
        results(&installed),
        [
            ("link".to_owned(), true),
            ("skill:agents".to_owned(), true),
            ("skill:claude".to_owned(), true),
        ]
    );
    assert_eq!(installed["status"]["cli"]["link"]["state"], "ours");
    assert_eq!(std::fs::read_link(f.link()).unwrap(), f.cli());
    assert_eq!(
        skill_states(&installed["status"]),
        [pair("agents", "current"), pair("claude", "current")]
    );
    let text = std::fs::read_to_string(f.skill("agents")).unwrap();
    assert!(text.starts_with("---\nname: broscribe\n"));
    assert!(text.lines().any(|l| l == MARKER));
    assert!(text.contains(f.cli().to_str().unwrap()));
    assert!(!text.contains("{{cli}}"));
    assert_eq!(text, std::fs::read_to_string(f.skill("claude")).unwrap());
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&f.skill("agents")), 0o644);
    assert_eq!(mode(f.skill("agents").parent().unwrap()), 0o755);

    // Installing again changes nothing; an outdated skill of ours is
    // rewritten. Claude Code's link shows the canonical copy, so it reads
    // outdated too.
    std::fs::write(
        f.skill("agents"),
        format!("---\nname: broscribe\n---\n{MARKER}\nold\n"),
    )
    .unwrap();
    assert_eq!(
        skill_states(&f.json(&["agents", "status"])),
        [pair("agents", "outdated"), pair("claude", "outdated")]
    );
    let again = f.json(&["agents", "install"]);
    assert!(results(&again).iter().all(|(_, ok)| *ok));
    assert_eq!(std::fs::read_to_string(f.skill("agents")).unwrap(), text);

    let removed = f.json(&["agents", "uninstall"]);
    assert!(results(&removed).iter().all(|(_, ok)| *ok));
    assert_eq!(removed["status"]["cli"]["link"]["state"], "missing");
    assert!(f.link().symlink_metadata().is_err());
    assert!(!f.skill("agents").parent().unwrap().exists());
    assert!(!f.skill("claude").parent().unwrap().exists());
    // The `.claude` target stays listed while Claude Code is detected.
    assert_eq!(
        skill_states(&removed["status"]),
        [pair("agents", "missing"), pair("claude", "missing")]
    );
}

#[test]
fn foreign_link_and_skill_are_left_alone() {
    let f = Fixture::new(&[("claude", "exit 0")]);
    // Something else at the link path and a skill BroScribe did not write.
    std::fs::create_dir_all(f.link().parent().unwrap()).unwrap();
    std::fs::write(f.link(), b"someone else's script").unwrap();
    std::fs::create_dir_all(f.skill("claude").parent().unwrap()).unwrap();
    std::fs::write(
        f.skill("claude"),
        "---\nname: broscribe\n---\nhand-written\n",
    )
    .unwrap();
    let status = f.json(&["agents", "status"]);
    assert_eq!(status["cli"]["link"]["state"], "other");
    assert_eq!(
        skill_states(&status),
        [pair("agents", "missing"), pair("claude", "foreign")]
    );

    let installed = f.json(&["agents", "install"]);
    assert_eq!(
        results(&installed),
        [
            ("link".to_owned(), false),
            ("skill:agents".to_owned(), true),
            ("skill:claude".to_owned(), false),
        ]
    );
    for row in installed["results"].as_array().unwrap() {
        if row["ok"] == true {
            assert!(row["error"].is_null(), "{row}");
        } else {
            let error = row["error"].as_str().unwrap_or_default();
            assert!(error.contains("left alone"), "{row}");
        }
    }
    assert_eq!(std::fs::read(f.link()).unwrap(), b"someone else's script");
    assert!(
        std::fs::read_to_string(f.skill("claude"))
            .unwrap()
            .contains("hand-written")
    );

    let removed = f.json(&["agents", "uninstall"]);
    assert!(results(&removed).iter().all(|(_, ok)| *ok));
    assert_eq!(std::fs::read(f.link()).unwrap(), b"someone else's script");
    assert!(f.skill("claude").exists());
    assert!(!f.skill("agents").exists());

    // A symlink to another program is not ours either; one into a
    // BroScribe app bundle is.
    std::fs::remove_file(f.link()).unwrap();
    let other = f.root.join("other-tool");
    std::fs::write(&other, b"").unwrap();
    std::os::unix::fs::symlink(&other, f.link()).unwrap();
    assert_eq!(
        f.json(&["agents", "status"])["cli"]["link"]["state"],
        "other"
    );
    std::fs::remove_file(f.link()).unwrap();
    let bundled = f.root.join("Apps/BroScribe.app/Contents/MacOS");
    std::fs::create_dir_all(&bundled).unwrap();
    std::fs::write(bundled.join("broscribe"), b"").unwrap();
    std::os::unix::fs::symlink(bundled.join("broscribe"), f.link()).unwrap();
    assert_eq!(
        f.json(&["agents", "status"])["cli"]["link"]["state"],
        "ours"
    );
    // Install points our link at the running CLI, through a fresh temporary
    // name: a file at the old fixed temporary name survives.
    let old_tmp = f
        .link()
        .with_file_name(format!(".broscribe.tmp-{}", std::process::id()));
    std::fs::write(&old_tmp, b"unrelated file").unwrap();
    let installed = f.json(&["agents", "install"]);
    assert_eq!(results(&installed)[0], ("link".to_owned(), true));
    assert_eq!(std::fs::read_link(f.link()).unwrap(), f.cli());
    assert_eq!(std::fs::read(&old_tmp).unwrap(), b"unrelated file");
    let leftovers: Vec<String> = std::fs::read_dir(f.link().parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        leftovers.len(),
        2,
        "the link and the unrelated file: {leftovers:?}"
    );
}

/// A fake vendor that refuses a second `mcp add` as an existing entry.
const STATEFUL: &str = r#"case "$2" in
add) if [ -e "$state" ]; then echo "MCP server broscribe already exists in user config" >&2; exit 1; fi; : > "$state" ;;
remove) if [ -e "$state" ]; then /bin/rm "$state"; else echo "No MCP server named broscribe found" >&2; exit 1; fi ;;
esac"#;

#[test]
fn mcp_enable_and_disable_register_with_detected_agents() {
    let f = Fixture::new(&[
        ("claude", STATEFUL),
        ("codex", STATEFUL),
        ("gemini", "echo 'boom: config unreadable' >&2\nexit 3"),
    ]);
    // Claude already has an entry (for example from an older install).
    std::fs::write(f.root.join("claude.registered"), b"").unwrap();
    let cli = f.cli();
    let cli = cli.to_str().unwrap();

    let on = f.json(&["mcp", "enable"]);
    assert_eq!(on["enabled"], true);
    assert_eq!(
        on["agents"],
        json!([
            { "name": "claude", "ok": true, "error": null },
            { "name": "codex", "ok": true, "error": null },
            { "name": "gemini", "ok": false, "error": "boom: config unreadable" },
        ])
    );
    // Existing entry: add, remove, add again with the current path.
    assert_eq!(
        f.log("claude"),
        [
            format!("mcp add --scope user broscribe -- {cli} mcp"),
            "mcp remove --scope user broscribe".to_owned(),
            format!("mcp add --scope user broscribe -- {cli} mcp"),
        ]
    );
    assert_eq!(f.log("codex"), [format!("mcp add broscribe -- {cli} mcp")]);
    assert_eq!(
        f.log("gemini"),
        [format!("mcp add --scope user broscribe {cli} mcp")]
    );

    // Enabling again re-runs registration.
    let again = f.json(&["mcp", "enable"]);
    assert_eq!(
        again["agents"][1],
        json!({ "name": "codex", "ok": true, "error": null })
    );
    // Cumulative log: the first enable's add, then add (exists), remove, add.
    assert_eq!(
        f.log("codex")[1..],
        [
            format!("mcp add broscribe -- {cli} mcp"),
            "mcp remove broscribe".to_owned(),
            format!("mcp add broscribe -- {cli} mcp"),
        ]
    );

    let status = f.json(&["mcp", "status"]);
    assert_eq!(status["enabled"], true);
    let agents = status["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 3);
    assert_eq!(
        agents[0]["path"],
        f.root.join("agents/claude").to_str().unwrap()
    );

    let off = f.json(&["mcp", "disable"]);
    assert_eq!(off["enabled"], false);
    assert_eq!(
        off["agents"][0],
        json!({ "name": "claude", "ok": true, "error": null })
    );
    assert_eq!(
        off["agents"][1],
        json!({ "name": "codex", "ok": true, "error": null })
    );
    // The vendor failure is reported; the flag stays off regardless.
    assert_eq!(off["agents"][2]["ok"], false);
    assert_eq!(f.log("codex").last().unwrap(), "mcp remove broscribe");
    assert_eq!(
        f.log("gemini").last().unwrap(),
        "mcp remove --scope user broscribe"
    );
    // Removing an entry that is not there counts as removed.
    let off = f.json(&["mcp", "disable"]);
    assert_eq!(off["agents"][0]["ok"], true);
    assert_eq!(off["agents"][1]["ok"], true);
    assert_eq!(f.json(&["mcp", "status"])["enabled"], false);
    assert_eq!(f.json(&["agents", "status"])["mcp"]["enabled"], false);
}

#[test]
fn disable_only_accepts_a_missing_mcp_registration() {
    let f = Fixture::new(&[
        ("claude", "echo 'node: command not found' >&2; exit 1"),
        (
            "codex",
            "echo 'MCP server broscribe: configuration file does not exist' >&2; exit 1",
        ),
        (
            "gemini",
            "echo \"MCP server 'broscribe' not found\" >&2; exit 1",
        ),
    ]);
    let off = f.json(&["mcp", "disable"]);
    assert_eq!(off["agents"][0]["ok"], false, "{off}");
    assert_eq!(off["agents"][1]["ok"], false, "{off}");
    assert_eq!(off["agents"][2]["ok"], true, "{off}");
}

#[test]
fn disable_reports_unsaved_removals_without_rolling_back_access() {
    let f = Fixture::new(&[("codex", "echo 'synthetic vendor failure' >&2; exit 2")]);
    f.json(&["mcp", "enable"]);
    let file = f.root.join("data/mcp-registrations.json");
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    let off = f.json(&["mcp", "disable"]);
    assert_eq!(off["enabled"], false);
    assert_eq!(off["registration_saved"], false);
    assert_eq!(off["agents"][0]["ok"], false);
}

#[test]
fn the_last_registration_result_is_kept_between_invocations() {
    // Codex fails while `<state>.fail` exists.
    let f = Fixture::new(&[
        ("claude", "exit 0"),
        (
            "codex",
            "if [ -e \"$state.fail\" ]; then echo 'synthetic vendor outage' >&2; exit 2; fi",
        ),
    ]);
    assert_eq!(f.json(&["mcp", "status"])["last"], Value::Null);
    assert_eq!(f.json(&["agents", "status"])["mcp"]["last"], Value::Null);
    let fail = f.root.join("codex.registered.fail");
    std::fs::write(&fail, b"").unwrap();

    let on = f.json(&["mcp", "enable"]);
    assert_eq!(on["registration_saved"], true);
    assert_eq!(on["agents"][1]["ok"], false);
    // A separate invocation reports the saved result.
    let status = f.json(&["mcp", "status"]);
    let last = &status["last"];
    assert_eq!(last["action"], "enable");
    assert!(
        chrono::DateTime::parse_from_rfc3339(last["at"].as_str().unwrap()).is_ok(),
        "{last}"
    );
    assert_eq!(
        last["agents"],
        json!([
            { "name": "claude", "ok": true, "error": null },
            { "name": "codex", "ok": false, "error": "synthetic vendor outage" },
        ])
    );
    // Live state is still only the flag and the detected agents.
    assert_eq!(status["enabled"], true);
    assert_eq!(status["agents"].as_array().unwrap().len(), 2);
    assert_eq!(f.json(&["agents", "status"])["mcp"]["last"], *last);
    let file = f.root.join("data/mcp-registrations.json");
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // A later successful enable replaces it; a disable records its action.
    std::fs::remove_file(&fail).unwrap();
    f.json(&["mcp", "enable"]);
    let last = f.json(&["mcp", "status"])["last"].clone();
    assert_eq!(last["action"], "enable");
    assert_eq!(
        last["agents"][1],
        json!({ "name": "codex", "ok": true, "error": null })
    );
    f.json(&["mcp", "disable"]);
    let last = f.json(&["agents", "status"])["mcp"]["last"].clone();
    assert_eq!(last["action"], "disable");
    assert!(
        last["agents"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["ok"] == true)
    );
}

#[test]
fn vendors_get_only_allow_listed_environment() {
    let mut f = Fixture::new(&[("codex", "export -p > \"$state\"")]);
    f.deps.agents.vars = broscribe_cli::AgentVars::Explicit(vec![
        ("HOME".into(), f.home().into()),
        ("CODEX_HOME".into(), f.root.join("codex-home").into()),
        ("BROSCRIBE_LIBRARY".into(), "/elsewhere".into()),
        ("SECRET_TOKEN".into(), "synthetic".into()),
    ]);
    f.json(&["mcp", "enable"]);
    let env = std::fs::read_to_string(f.root.join("codex.registered")).unwrap();
    // `export -p` quotes values differently per shell.
    assert!(env.contains(" HOME="), "{env}");
    assert!(env.contains(&f.home().display().to_string()), "{env}");
    assert!(env.contains("CODEX_HOME="), "{env}");
    assert!(!env.contains("BROSCRIBE_LIBRARY"));
    assert!(!env.contains("SECRET_TOKEN"));
}

/// The switch reports the setting as saved, whether this command changed
/// it and the config revision: an unchanged switch writes nothing, and a
/// setting saved meanwhile by another command survives the switch.
#[test]
fn open_at_login_switch() {
    let f = Fixture::new(&[]);
    let status = f.json(&["app", "open-at-login", "status"]);
    assert_eq!(status["open_at_login"], true);
    assert_eq!(status["changed"], false);
    let unset = status["revision"].as_u64().unwrap();

    let off = f.json(&["app", "open-at-login", "off"]);
    assert_eq!(off["open_at_login"], false);
    assert_eq!(off["changed"], true);
    let saved = off["revision"].as_u64().unwrap();
    assert!(saved > unset, "{off}");

    let again = f.json(&["app", "open-at-login", "off"]);
    assert_eq!(again["open_at_login"], false);
    assert_eq!(again["changed"], false);
    assert_eq!(again["revision"], saved);

    let size = f.json(&["app", "reading-size", "large"]);
    assert_eq!(size["changed"], true);
    let status = f.json(&["app", "open-at-login", "status"]);
    assert_eq!(status["open_at_login"], false);
    assert_eq!(status["changed"], false);
    assert_eq!(status["revision"], size["revision"]);

    let on = f.json(&["app", "open-at-login", "on"]);
    assert_eq!(on["open_at_login"], true);
    assert_eq!(on["changed"], true);
    assert!(on["revision"].as_u64().unwrap() > size["revision"].as_u64().unwrap());
    assert_eq!(f.json(&["app", "reading-size"])["reading_size"], "large");
}

#[test]
fn hide_controls_from_screen_sharing_switch_persists_and_reports_json() {
    let f = Fixture::new(&[]);
    let state = |value| f.json(&["app", "hide-controls-from-screen-sharing", value]);
    assert_eq!(state("status")["hide_controls_from_screen_sharing"], false);
    assert_eq!(state("on")["changed"], true);
    assert_eq!(state("status")["hide_controls_from_screen_sharing"], true);
    assert_eq!(state("on")["changed"], false);
    assert_eq!(state("off")["hide_controls_from_screen_sharing"], false);
}

/// A build the platform places in a translocated copy, on a read-only
/// volume or in a temporary folder (or whose location cannot be read) never
/// registers itself: no link, skill, vendor command, MCP flag or record is
/// written. Status, uninstall and disable stay available, a network volume
/// is not a reason to refuse, and the `--library` the fixture names is
/// never created by these commands.
#[test]
fn an_unsuitable_location_registers_nothing() {
    let readers: [Arc<dyn PlatformAboutReader>; 4] = [
        about(vec![LocationNote::Translocated]),
        about(vec![LocationNote::ReadOnlyVolume]),
        about(vec![LocationNote::NetworkVolume, LocationNote::Temporary]),
        Arc::new(FakeAboutReader::failing("synthetic: executable not found")),
    ];
    for (n, reader) in readers.into_iter().enumerate() {
        let mut f = Fixture::new(&[("claude", STATEFUL), ("codex", STATEFUL)]);
        f.deps.agents.about = reader;
        let data = f.deps.paths.data_dir();
        for args in [["agents", "install"], ["mcp", "enable"]] {
            let v = f.fails(&args);
            if n < 3 {
                assert_eq!(v["error"]["code"], "unsupported", "{args:?}: {v}");
            }
        }
        assert!(f.link().symlink_metadata().is_err(), "case {n}: link");
        assert!(!f.home().join(".agents").exists(), "case {n}: skill");
        assert!(!f.home().join(".claude").exists(), "case {n}: skill");
        assert!(f.log("claude").is_empty() && f.log("codex").is_empty());
        assert!(!data.join("mcp-registrations.json").exists(), "case {n}");
        assert_eq!(
            broscribe_core::config::Config::load(&data)
                .unwrap()
                .mcp
                .enabled,
            None,
            "case {n}: the MCP flag"
        );

        f.json(&["agents", "status"]);
        f.json(&["mcp", "status"]);
        f.json(&["agents", "uninstall"]);
        assert_eq!(f.json(&["mcp", "disable"])["enabled"], false);
        assert_eq!(f.log("codex"), ["mcp remove broscribe"]);
        assert!(!f.root.join("library").exists(), "case {n}: library");
    }

    let mut f = Fixture::new(&[("codex", STATEFUL)]);
    f.deps.agents.about = about(vec![LocationNote::NetworkVolume]);
    let installed = f.json(&["agents", "install"]);
    assert!(results(&installed).iter().all(|(_, ok)| *ok), "{installed}");
    assert_eq!(std::fs::read_link(f.link()).unwrap(), f.cli());
    assert_eq!(f.json(&["mcp", "enable"])["agents"][0]["ok"], true);
    assert!(!f.root.join("library").exists());
}

/// Agent skill folders are symlinks to the canonical copy; a legacy marked
/// copy alone in its folder becomes one, and uninstall removes the skills
/// of every agent in the registry, detected or not, and only the links.
#[test]
fn agent_skill_folders_link_to_the_canonical_copy() {
    let f = Fixture::new(&[("claude", "exit 0"), ("agy", "exit 0")]);
    let canonical = f.home().join(".agents/skills/broscribe");
    // A legacy copy for Claude Code, and a skill left by Gemini CLI, which
    // is not detected: no `gemini` on the search path, and the registry
    // gives it no folder to detect it by.
    let claude = f.home().join(".claude/skills/broscribe");
    std::fs::create_dir_all(&claude).unwrap();
    std::fs::write(claude.join("SKILL.md"), format!("---\n{MARKER}\nold\n")).unwrap();
    let gemini = f.home().join(".gemini/skills/broscribe");
    std::fs::create_dir_all(gemini.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&canonical, &gemini).unwrap();
    let status = f.json(&["agents", "status"]);
    let detected: Vec<&str> = status["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    assert_eq!(detected, ["claude", "agy"]);

    let installed = f.json(&["agents", "install"]);
    assert!(results(&installed).iter().all(|(_, ok)| *ok), "{installed}");
    let agy = f.home().join(".gemini/config/skills/broscribe");
    for dir in [&claude, &agy, &gemini] {
        assert_eq!(std::fs::read_link(dir).unwrap(), canonical, "{dir:?}");
    }
    let layouts: Vec<(String, String)> = installed["status"]["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["target"].as_str().unwrap().to_owned(),
                s["layout"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        layouts,
        [
            pair("agents", "canonical"),
            pair("claude", "link"),
            pair("gemini", "link"),
            pair("agy", "link"),
        ]
    );
    assert_eq!(installed["status"]["skill_enabled"], true);

    let removed = f.json(&["agents", "uninstall"]);
    assert!(results(&removed).iter().all(|(_, ok)| *ok), "{removed}");
    // Every link before the canonical folder they point at, then the link.
    let items: Vec<String> = results(&removed).into_iter().map(|(i, _)| i).collect();
    assert_eq!(
        items,
        [
            "skill:claude",
            "skill:gemini",
            "skill:agy",
            "skill:agents",
            "link"
        ]
    );
    for dir in [&claude, &agy, &gemini, &canonical] {
        assert!(dir.symlink_metadata().is_err(), "{dir:?}");
    }
    assert_eq!(removed["status"]["skill_enabled"], false);
}

/// A link to somewhere else and a folder with files the user added are
/// never followed or removed: the link is foreign, the user's file stays.
#[test]
fn foreign_skill_links_and_user_files_stay() {
    let f = Fixture::new(&[("claude", "exit 0")]);
    let elsewhere = f.root.join("my-skill");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("SKILL.md"), format!("{MARKER}\n")).unwrap();
    let claude = f.home().join(".claude/skills/broscribe");
    std::fs::create_dir_all(claude.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &claude).unwrap();
    let opencode = f.home().join(".config/opencode/skills/broscribe");
    std::fs::create_dir_all(&opencode).unwrap();
    std::fs::write(opencode.join("SKILL.md"), format!("{MARKER}\nold\n")).unwrap();
    std::fs::write(opencode.join("notes.md"), b"mine").unwrap();

    let installed = f.json(&["agents", "install"]);
    assert_eq!(
        skill_states(&installed["status"]),
        [
            pair("agents", "current"),
            pair("claude", "foreign"),
            pair("opencode", "current"),
        ]
    );
    assert_eq!(std::fs::read_link(&claude).unwrap(), elsewhere);
    assert!(
        !opencode
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink()
    );

    f.json(&["agents", "uninstall"]);
    assert_eq!(std::fs::read_link(&claude).unwrap(), elsewhere);
    assert!(elsewhere.join("SKILL.md").exists());
    assert!(!opencode.join("SKILL.md").exists());
    assert_eq!(std::fs::read(opencode.join("notes.md")).unwrap(), b"mine");
}

/// `agents refresh` (the app at start) brings the skill and the
/// `~/.local/bin/broscribe` link up to date and never undoes `agents
/// uninstall`.
#[test]
fn refresh_respects_the_opt_out() {
    let f = Fixture::new(&[("claude", "exit 0")]);
    let refreshed = f.json(&["agents", "refresh"]);
    assert_eq!(
        results(&refreshed),
        [
            ("link".to_owned(), true),
            ("skill:agents".to_owned(), true),
            ("skill:claude".to_owned(), true),
        ]
    );
    assert_eq!(std::fs::read_link(f.link()).unwrap(), f.cli());
    assert!(f.skill("agents").exists());
    let config = broscribe_core::config::Config::load(&f.deps.paths.data_dir()).unwrap();
    assert_eq!(config.agents.skill_enabled, None, "refresh saves nothing");

    f.json(&["agents", "uninstall"]);
    let skipped = f.json(&["agents", "refresh"]);
    assert_eq!(skipped["skipped"], "disabled");
    assert_eq!(skipped["results"], json!([]));
    assert!(
        f.link().symlink_metadata().is_err(),
        "the link stays removed"
    );
    assert!(!f.skill("agents").exists());
    assert!(
        f.home()
            .join(".claude/skills/broscribe")
            .symlink_metadata()
            .is_err()
    );

    f.json(&["agents", "install"]);
    assert!(f.skill("agents").exists());
}

/// An opt-out that cannot be saved is reported as a failed item, never as a
/// clean uninstall the app's refresh would quietly undo.
#[test]
fn an_unsaved_opt_out_is_a_failed_item() {
    let f = Fixture::new(&[("claude", "exit 0")]);
    f.json(&["agents", "install"]);
    // A folder where `config.toml` belongs: nothing can save to it.
    let data = f.deps.paths.data_dir();
    std::fs::remove_file(data.join("config.toml")).unwrap();
    std::fs::create_dir(data.join("config.toml")).unwrap();
    let removed = f.json(&["agents", "uninstall"]);
    let rows = results(&removed);
    assert_eq!(
        rows.last().unwrap(),
        &("setting:skill_enabled".to_owned(), false),
        "{removed}"
    );
    assert!(
        rows[..rows.len() - 1].iter().all(|(_, ok)| *ok),
        "{removed}"
    );
    assert!(!f.skill("agents").exists());
}

#[test]
fn mcp_registers_with_antigravity_without_a_scope() {
    let f = Fixture::new(&[("agy", STATEFUL)]);
    let cli = f.cli();
    let on = f.json(&["mcp", "enable"]);
    assert_eq!(
        on["agents"],
        json!([{ "name": "agy", "ok": true, "error": null }])
    );
    let off = f.json(&["mcp", "disable"]);
    assert_eq!(off["agents"][0]["ok"], true);
    assert_eq!(
        f.log("agy"),
        [
            format!("mcp add broscribe -- {} mcp", cli.display()),
            "mcp remove broscribe".to_owned(),
        ]
    );
}

#[test]
fn mcp_tools_can_be_chosen_while_mcp_is_off() {
    let f = Fixture::new(&[]);
    let tools = f.json(&["mcp", "tools"]);
    assert_eq!(tools["mcp_enabled"], false);
    assert_eq!(tools["preset"], "basic");
    assert_eq!(tools["defaulted_from_upgrade"], false);
    assert_eq!(tools["enabled_count"], 12);
    assert_eq!(tools["enabled_tools"].as_array().unwrap().len(), 12);
    assert_eq!(tools["warnings"], json!([]));
    let total = tools["total_count"].as_u64().unwrap();
    let groups = tools["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 12);
    let listed: u64 = groups
        .iter()
        .map(|g| g["tools"].as_array().unwrap().len() as u64)
        .sum();
    assert_eq!(listed, total);
    let tool = &groups[0]["tools"][0];
    for key in [
        "name",
        "description",
        "group",
        "access",
        "in_basic",
        "enabled",
        "tokens",
    ] {
        assert!(tool.get(key).is_some(), "{key}: {tool}");
    }
    let enabled_tokens: u64 = groups
        .iter()
        .flat_map(|g| g["tools"].as_array().unwrap())
        .filter(|t| t["enabled"] == true)
        .map(|t| t["tokens"].as_u64().unwrap())
        .sum();
    assert_eq!(tools["tokens"], enabled_tokens);
    assert_eq!(f.json(&["mcp", "tools", "show"]), tools);

    let all = f.json(&["mcp", "tools", "set", "--preset", "all"]);
    assert_eq!(all["preset"], "all");
    assert_eq!(all["enabled_count"], total);
    assert_eq!(
        all["warnings"],
        json!(["more_than_40_tools", "more_than_128_tools"])
    );
    let read = f.json(&["mcp", "tools", "set", "--preset", "read"]);
    assert_eq!(read["preset"], "read");
    let custom = f.json(&[
        "mcp",
        "tools",
        "set",
        "--tools",
        "list_people,get_meeting,list_people",
    ]);
    assert_eq!(custom["preset"], "custom");
    assert_eq!(
        custom["enabled_tools"],
        json!(["get_meeting", "list_people"])
    );
    let status = f.json(&["mcp", "status"]);
    assert_eq!(status["enabled"], false);
    assert_eq!(status["tools"]["preset"], "custom");
    assert_eq!(status["tools"]["enabled_count"], 2);
    assert_eq!(status["tools"]["tokens"], custom["tokens"]);
    assert_eq!(
        f.json(&["agents", "status"])["mcp"]["tools"],
        status["tools"]
    );

    let unknown = f.fails(&["mcp", "tools", "set", "--tools", "get_meeting,nope"]);
    assert_eq!(unknown["error"]["code"], "invalid_input");
    assert!(
        unknown["error"]["message"]
            .as_str()
            .unwrap()
            .contains("nope"),
        "{unknown}"
    );
    // The failed save left the selection alone.
    assert_eq!(f.json(&["mcp", "tools"])["enabled_count"], 2);
    let saved = std::fs::read_to_string(f.root.join("data/config.toml")).unwrap();
    assert!(saved.contains("tools = ["), "{saved}");
    assert!(!saved.contains("enabled"), "{saved}");
}

#[test]
fn mcp_tools_set_takes_exactly_one_source() {
    let f = Fixture::new(&[]);
    let mut out = Vec::new();
    let mut err = Vec::new();
    for args in [
        &["mcp", "tools", "set"][..],
        &[
            "mcp",
            "tools",
            "set",
            "--preset",
            "all",
            "--tools",
            "get_meeting",
        ],
        &["mcp", "tools", "set", "--preset", "basic", "--spec-stdin"],
        &["mcp", "tools", "set", "--preset", "most"],
    ] {
        let argv: Vec<OsString> = ["broscribe", "--json"]
            .iter()
            .chain(args)
            .map(OsString::from)
            .collect();
        let code = run(argv, &f.deps, &mut out, &mut err);
        assert_ne!(code, 0, "{args:?}");
    }
}

#[test]
fn enabling_mcp_saves_basic_and_an_upgrade_reports_its_default() {
    let f = Fixture::new(&[]);
    let data = f.root.join("data");
    // On before tools could be chosen: stays on, Basic, flagged.
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("config.toml"), "[mcp]\nenabled = true\n").unwrap();
    let upgraded = f.json(&["mcp", "tools"]);
    assert_eq!(upgraded["mcp_enabled"], true);
    assert_eq!(upgraded["preset"], "basic");
    assert_eq!(upgraded["defaulted_from_upgrade"], true);
    assert_eq!(
        f.json(&["mcp", "status"])["tools"]["defaulted_from_upgrade"],
        true
    );
    // Saving any choice ends the notice.
    let chosen = f.json(&["mcp", "tools", "set", "--preset", "basic"]);
    assert_eq!(chosen["defaulted_from_upgrade"], false);

    // A fresh enable saves Basic explicitly.
    std::fs::write(data.join("config.toml"), "").unwrap();
    assert_eq!(f.json(&["mcp", "enable"])["enabled"], true);
    let saved = std::fs::read_to_string(data.join("config.toml")).unwrap();
    assert!(saved.contains("tools = \"basic\""), "{saved}");
    let tools = f.json(&["mcp", "tools"]);
    assert_eq!(tools["defaulted_from_upgrade"], false);
    assert_eq!(tools["enabled_count"], 12);
    // A saved choice survives disable and enable.
    f.json(&["mcp", "tools", "set", "--preset", "read"]);
    f.json(&["mcp", "disable"]);
    f.json(&["mcp", "enable"]);
    assert_eq!(f.json(&["mcp", "tools"])["preset"], "read");
}

#[test]
fn mcp_register_and_unregister_one_agent() {
    let f = Fixture::new(&[("claude", STATEFUL), ("codex", STATEFUL)]);
    let cli = f.cli();
    let cli = cli.to_str().unwrap();

    let on = f.json(&["mcp", "register", "codex"]);
    assert_eq!(on["agent"], "codex");
    assert_eq!(on["action"], "register");
    assert_eq!(on["ok"], true);
    assert_eq!(on["enabled"], false, "the MCP switch is unchanged");
    assert_eq!(on["registration_saved"], true);
    assert_eq!(f.log("codex"), [format!("mcp add broscribe -- {cli} mcp")]);
    assert!(f.log("claude").is_empty(), "other agents are untouched");
    let last = f.json(&["mcp", "status"])["last"].clone();
    assert_eq!(
        last["agents"],
        json!([{ "name": "codex", "ok": true, "error": null, "action": "register" }])
    );

    let off = f.json(&["mcp", "unregister", "codex"]);
    assert_eq!(off["action"], "unregister");
    assert_eq!(f.log("codex").last().unwrap(), "mcp remove broscribe");
    let last = f.json(&["agents", "status"])["mcp"]["last"].clone();
    assert_eq!(last["agents"].as_array().unwrap().len(), 1);
    assert_eq!(last["agents"][0]["action"], "unregister");

    let record = f.root.join("data/mcp-registrations.json");
    std::fs::remove_file(&record).unwrap();
    std::fs::create_dir(record).unwrap();
    let unsaved = f.json(&["mcp", "register", "codex"]);
    assert_eq!(unsaved["ok"], true);
    assert_eq!(unsaved["registration_saved"], false);

    let unknown = f.fails(&["mcp", "register", "nobody"]);
    assert_eq!(unknown["error"]["code"], "invalid_input");
    assert!(
        unknown["error"]["message"]
            .as_str()
            .unwrap()
            .contains("claude"),
        "{unknown}"
    );
    let missing = f.fails(&["mcp", "register", "gemini"]);
    assert_eq!(missing["error"]["code"], "not_found");

    // Agent in the registry without an automatic MCP registration command.
    let manual = f.fails(&["mcp", "register", "cursor"]);
    assert_eq!(manual["error"]["code"], "invalid_input");

    // Translocated location refuses registration before spawning an agent.
    let mut moved = Fixture::new(&[("codex", STATEFUL)]);
    moved.deps.agents.about = about(vec![LocationNote::Translocated]);
    let refused = moved.fails(&["mcp", "register", "codex"]);
    assert_eq!(refused["error"]["code"], "unsupported");
    assert!(moved.log("codex").is_empty());
}

#[test]
fn mcp_enable_then_unregister_preserves_siblings_and_renders_per_agent_actions() {
    let f = Fixture::new(&[("claude", STATEFUL), ("codex", STATEFUL)]);
    f.json(&["mcp", "enable"]);
    f.json(&["mcp", "unregister", "claude"]);

    let status = f.json(&["mcp", "status"]);
    let agents = status["last"]["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 2);
    let codex = agents.iter().find(|a| a["name"] == "codex").unwrap();
    let claude = agents.iter().find(|a| a["name"] == "claude").unwrap();
    assert_eq!(codex["ok"], true);
    assert!(codex["action"].is_null());
    assert_eq!(claude["ok"], true);
    assert_eq!(claude["action"], "unregister");

    let text = f.text(&["mcp", "status"]);
    assert!(text.contains("Last registration result ("), "{text}");
    assert!(!text.contains("(enable, "), "{text}");
    assert!(text.contains("  codex: ok\n"), "{text}");
    assert!(text.contains("  claude (unregister): ok\n"), "{text}");

    // Vendor failure returns `agent_command_failed` and persists the failed row.
    let fail = Fixture::new(&[("codex", "echo 'synthetic vendor failure' >&2; exit 2")]);
    let err = fail.fails(&["mcp", "register", "codex"]);
    assert_eq!(err["error"]["code"], "agent_command_failed");
    let last = fail.json(&["mcp", "status"])["last"].clone();
    assert_eq!(last["agents"].as_array().unwrap().len(), 1);
    assert_eq!(last["agents"][0]["name"], "codex");
    assert_eq!(last["agents"][0]["ok"], false);
    assert_eq!(last["agents"][0]["action"], "register");
    assert!(
        last["agents"][0]["error"]
            .as_str()
            .unwrap()
            .contains("synthetic vendor failure"),
        "{last}"
    );
}

#[test]
fn mcp_tools_set_accepts_spec_stdin_and_quotes_empty_tool_error() {
    let f = Fixture::new(&[]);

    let (code, preset) = f.stdin_json(&["mcp", "tools", "set", "--spec-stdin"], "\"read\"");
    assert_eq!(code, 0, "{preset}");
    assert_eq!(preset["preset"], "read");

    let (code, list) = f.stdin_json(
        &["mcp", "tools", "set", "--spec-stdin"],
        r#"["get_meeting", "search_meetings"]"#,
    );
    assert_eq!(code, 0, "{list}");
    assert_eq!(list["preset"], "custom");
    assert_eq!(list["enabled_count"], 2);

    let (code, empty) = f.stdin_json(&["mcp", "tools", "set", "--spec-stdin"], "[]");
    assert_eq!(code, 0, "{empty}");
    assert_eq!(empty["preset"], "custom");
    assert_eq!(empty["enabled_count"], 0);
    assert_eq!(empty["enabled_tools"], json!([]));

    let (code, bad_json) = f.stdin_json(&["mcp", "tools", "set", "--spec-stdin"], "{not json");
    assert_eq!(code, 1, "{bad_json}");
    assert_eq!(bad_json["error"]["code"], "invalid_input");

    let empty_name = f.fails(&["mcp", "tools", "set", "--tools", ""]);
    assert_eq!(empty_name["error"]["code"], "invalid_input");
    assert!(
        empty_name["error"]["message"]
            .as_str()
            .unwrap()
            .contains("\"\""),
        "{empty_name}"
    );
}

#[test]
fn picker_cannot_restore_revoked_mcp_tools() {
    let f = Fixture::new(&[]);
    let set = &["mcp", "tools", "set", "--spec-stdin"];
    f.json(&["mcp", "enable"]);
    let current = f.json(&["mcp", "tools"]);
    let edit = json!({"expected_enabled": current["enabled_tools"], "tools": ["get_meeting"]});
    let (code, saved) = f.stdin_json(set, &edit.to_string());
    assert_eq!(code, 0, "{saved}");
    f.json(&["mcp", "tools", "set", "--tools", "search_meetings"]);
    let stale = json!({"expected_enabled": saved["enabled_tools"], "tools": "all"});
    let (code, err) = f.stdin_json(set, &stale.to_string());
    assert_eq!(code, 1);
    assert_eq!(err["error"]["code"], "mcp_tools_changed");
    assert_eq!(
        f.json(&["mcp", "tools"])["enabled_tools"],
        json!(["search_meetings"])
    );
}

#[test]
fn mcp_register_refuses_malformed_config_before_running_vendor_command() {
    let f = Fixture::new(&[("codex", STATEFUL)]);
    let data = f.deps.paths.data_dir();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("config.toml"), "[not valid toml").unwrap();

    let err = f.fails(&["mcp", "register", "codex"]);
    assert_eq!(err["error"]["code"], "invalid_input");
    assert!(f.log("codex").is_empty(), "vendor CLI must not run");
    assert!(!data.join("mcp-registrations.json").exists());
}
