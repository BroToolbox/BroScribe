//! Config-only commands write only the data directory's config (a mistyped
//! `--library` is never created), a detection policy stays saved and is the
//! result when the running agent refuses to reload, and `queue status`
//! ranks every job from one snapshot. In process, with a temporary data
//! folder, a fake agent socket and synthetic jobs.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use broscribe_cli::{Deps, run_isolated};
use broscribe_core::Library;
use broscribe_core::config::{AutoEnrich, Config, ProviderConfig};
use broscribe_core::queue::{JobId, Queue};
use serde_json::{Value, json};

fn data_dir(deps: &Deps) -> PathBuf {
    broscribe_platform::paths::resolve_paths_from(deps.paths.as_ref(), |_| None)
        .unwrap()
        .data_dir
}

/// `broscribe --json <args>`: exit code, the JSON document on `out` and
/// the injected error stream.
fn command(deps: &Deps, args: &[&str]) -> (i32, Value, String) {
    let argv = ["broscribe", "--json"]
        .into_iter()
        .chain(args.iter().copied())
        .map(OsString::from)
        .collect();
    let (mut out, mut err) = (vec![], vec![]);
    let code = run_isolated(argv, deps, &mut out, &mut err);
    let value = serde_json::from_slice(&out)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out)));
    (code, value, String::from_utf8(err).unwrap())
}

#[test]
fn af_library_switch_reserves_app_startup_until_config_is_saved() {
    use broscribe_core::config::CONFIG_LOCK_FILE;
    use broscribe_core::lock::AppInstanceLock;
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    let deps = Deps::fake(dir.path());
    let data = dir.path().join("data");
    let next = dir.path().join("next-library");
    Config::update(&data, |_| Ok(())).unwrap();
    let config_lock = std::fs::OpenOptions::new()
        .write(true)
        .open(data.join(CONFIG_LOCK_FILE))
        .unwrap();
    config_lock.try_lock().unwrap();
    let switch = std::thread::spawn({
        let next = next.clone();
        move || command(&deps, &["library", "switch", next.to_str().unwrap()])
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    while !next.join(broscribe_core::paths::INDEX_DIR).is_dir() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(next.is_dir(), "the switch reached the config write");
    assert_eq!(Config::load(&data).unwrap().library, None);
    let app_was_blocked = AppInstanceLock::try_acquire(&data).unwrap().is_none();
    config_lock.unlock().unwrap();
    let (code, result, _) = switch.join().unwrap();
    assert_eq!(code, 0, "{result}");
    assert!(app_was_blocked, "an app could start with the old config");
    let _app = AppInstanceLock::try_acquire(&data).unwrap().unwrap();
    assert_eq!(
        Config::load(&data).unwrap().library,
        Some(broscribe_platform::plain_verbatim(
            &next.canonicalize().unwrap()
        ))
    );
}

#[test]
fn visual_context_requests_are_independent_and_never_granted_by_participant_settings() {
    let dir = tempfile::tempdir().unwrap();
    let deps = Deps::fake(dir.path());
    let data = data_dir(&deps);
    let path = Config::path(&data);
    let status = || command(&deps, &["settings", "visual-context"]);
    for fallback in ["on", "off"] {
        assert_eq!(
            command(&deps, &["settings", "visual-fallback", fallback]).0,
            0
        );
        let before = std::fs::read(&path).unwrap();
        let (code, value, _) = status();
        assert_eq!(code, 0);
        assert_eq!(
            value,
            json!({
                "visual_context": {"dictation": false, "meetings": false},
                "reader_available": false
            })
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
    for (flag, value, dictation, meetings) in [
        ("--dictation", "on", true, false),
        ("--meetings", "on", true, true),
        ("--dictation", "off", false, true),
    ] {
        let (code, saved, _) = command(&deps, &["settings", "visual-context", flag, value]);
        assert_eq!(code, 0);
        assert_eq!(saved, status().1);
        assert_eq!(
            saved["visual_context"],
            json!({"dictation": dictation, "meetings": meetings})
        );
        assert!(
            !Config::load(&data)
                .unwrap()
                .readers
                .visual_fallback_enabled()
        );
    }
    std::fs::write(
        &path,
        "[visual_context]\nmeetings = true\ndictate = true\nfuture_mode = 'preview'\n",
    )
    .unwrap();
    assert_eq!(
        status().1["visual_context"],
        json!({"dictation":false, "meetings":true})
    );
    for bad in [
        "[visual_context]\ndictation = true\nmeetings = 'on'\n",
        "[visual_context]\ndictation = 1\n",
        "visual_context = [true, true]\n",
        "[visual_context]\nmeetings = true\nexcluded_apps = 'example.slides'\n",
        "[visual_context]\ndictation = true\nexcluded_apps = ['example.slides', '']\n",
        "[visual_context]\nexcluded_apps = ['example.slides', 2]\n",
        "[visual_context]\nexcluded_apps = ['example.slides',,]\n",
    ] {
        std::fs::write(&path, bad).unwrap();
        let (code, response, stderr) = status();
        assert_ne!(code, 0, "{bad}");
        assert!(!response.to_string().contains("example.slides"));
        assert!(!stderr.contains("example.slides"));
    }
}

#[test]
fn visual_context_exclusions_edit_one_id_and_keep_identifiers_out_of_shared_status() {
    let dir = tempfile::tempdir().unwrap();
    let deps = Deps::fake(dir.path());
    let path = Config::path(&data_dir(&deps));
    let edit = |input: Value| {
        let args = [
            "broscribe",
            "--json",
            "settings",
            "visual-exclusions",
            "--spec-stdin",
        ];
        broscribe_cli::run_with_input(
            args.map(OsString::from).into(),
            &deps,
            Some(input.to_string()),
            &mut Vec::new(),
            &mut Vec::new(),
        )
    };
    let list = || command(&deps, &["settings", "visual-exclusions"]).1;
    assert_eq!(list(), json!({"excluded_apps":[]}));
    assert!(!path.exists());
    let status = command(&deps, &["settings", "visual-context", "--meetings", "on"]).1;
    for app in ["Example.Slides", "example.slides", "Notes App.exe"] {
        assert_eq!(edit(json!({"exclude":app})), 0);
    }
    assert_eq!(
        list(),
        json!({"excluded_apps":["example.slides", "notes app.exe"]})
    );
    assert_eq!(command(&deps, &["settings", "visual-context"]).1, status);
    let before = std::fs::read(&path).unwrap();
    for invalid in [
        json!({"exclude":"a/b"}),
        json!({"remove":"example.slides","exclude":"example.notes"}),
    ] {
        assert_ne!(edit(invalid), 0);
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
    assert_eq!(edit(json!({"remove":"EXAMPLE.SLIDES"})), 0);
    assert_eq!(list(), json!({"excluded_apps":["notes app.exe"]}));
}

#[test]
fn speaker_grouping_settings_share_presets_and_validate_custom_percentages() {
    let dir = tempfile::tempdir().unwrap();
    let deps = Deps::fake(dir.path());
    let (code, standard, _) = command(&deps, &["settings", "speaker-grouping", "standard"]);
    assert_eq!(code, 0);
    assert_eq!(standard["preset"], "standard");
    assert_eq!(standard["suggest_at"].as_f64(), Some(50.0));
    assert_eq!(standard["auto_merge_at"].as_f64(), Some(80.0));
    let set_custom = |suggest, automatic| {
        command(
            &deps,
            &[
                "settings",
                "speaker-grouping",
                "custom",
                "--suggest-at",
                suggest,
                "--auto-merge-at",
                automatic,
            ],
        )
    };
    assert_ne!(set_custom("65", "60").0, 0);
    assert_eq!(
        command(&deps, &["settings", "speaker-grouping"]).1,
        standard
    );
    let (code, custom, _) = set_custom("62.5", "85");
    assert_eq!(code, 0);
    assert_eq!(custom["preset"], "custom");
    assert_eq!(custom["suggest_at"].as_f64(), Some(62.5));
    assert_eq!(custom["auto_merge_at"].as_f64(), Some(85.0));
    assert_eq!(command(&deps, &["settings", "speaker-grouping"]).1, custom);
}

#[test]
fn speaker_naming_settings_report_defaults_and_queue_a_library_recheck() {
    let dir = tempfile::tempdir().unwrap();
    let deps = Deps::fake(dir.path());
    let (_, standard, _) = command(&deps, &["settings", "speaker-naming"]);
    assert_eq!(standard["preset"], "standard");
    assert_eq!(standard["name_at"], 80.0);
    assert_eq!(standard["suggest_at"], 70.0);
    assert_eq!(standard["minimum_lead"], 10.0);

    let root = dir.path().join("naming-library");
    let library = Library::open(&root).unwrap();
    let root = root.to_str().unwrap();
    let path = ["--library", root, "settings", "speaker-naming"];
    let mut invalid = path.to_vec();
    invalid.extend(["custom", "--name-at", "70", "--suggest-at", "80"]);
    assert_ne!(command(&deps, &invalid).0, 0);
    let mut stale = path.to_vec();
    stale.extend(["--expected-model", "other-model", "conservative"]);
    assert_ne!(command(&deps, &stale).0, 0);
    assert_eq!(command(&deps, &path).1, standard);

    let mut set = path.to_vec();
    set.push("conservative");
    let (code, conservative, _) = command(&deps, &set);
    assert_eq!(code, 0, "{conservative}");
    assert_eq!(conservative["preset"], "conservative");
    assert_eq!(conservative["name_at"], 90.0);
    assert_eq!(conservative["suggest_at"], 80.0);
    assert!((conservative["minimum_lead"].as_f64().unwrap() - 15.0).abs() < 0.00001);
    let job = Queue::open(library.root())
        .unwrap()
        .list(broscribe_core::learning::REIDENTIFY_KIND)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        job.id.as_str(),
        conservative["recheck"]["job_id"].as_str().unwrap()
    );
    assert_eq!(job.input["requested"], 1);
}

#[test]
fn setup_deferral_is_reported_without_changing_completed_steps() {
    let dir = tempfile::tempdir().unwrap();
    let deps = Deps::fake(dir.path());
    let (_, setup, _) = command(&deps, &["setup", "--lang", "en"]);
    assert_eq!(setup["deferred"], false);
    assert_eq!(setup["completed_steps"], json!(["languages"]));
    let (code, deferred, _) = command(&deps, &["setup", "defer"]);
    assert_eq!(code, 0);
    assert_eq!(deferred["deferred"], true);
    let (_, setup, _) = command(&deps, &["setup"]);
    let (_, doctor, _) = command(&deps, &["doctor"]);
    assert_eq!(setup["deferred"], true);
    assert_eq!(setup["completed_steps"], json!(["languages"]));
    assert_eq!(doctor["setup"]["deferred"], true);
    assert_eq!(doctor["setup"]["completed_steps"], json!(["languages"]));
    let (_, resume, _) = command(&deps, &["setup", "resume"]);
    assert_eq!(resume["deferred"], false);
    let (_, setup, _) = command(&deps, &["setup"]);
    assert_eq!(setup["completed_steps"], json!(["languages"]));
}

#[test]
fn setup_json_keeps_ids_and_completes_only_the_steps_taken() {
    let dir = tempfile::tempdir().unwrap();
    let deps = Deps::fake(dir.path());
    let (code, setup, _) = command(&deps, &["setup", "--auto-language", "--profile", "default"]);
    assert_eq!(code, 0);
    assert_eq!(setup["language"], Value::Null);
    assert_eq!(setup["completed_steps"], json!(["languages"]));

    let (code, _, _) = command(&deps, &["setup", "recording-access"]);
    assert_ne!(code, 0, "recording access requires a running agent");
    let (code, setup, _) = command(&deps, &["setup", "summaries"]);
    assert_eq!(code, 0);
    assert_eq!(setup["completed_steps"], json!(["languages", "summaries"]));
    let (code, setup, _) = command(&deps, &["setup", "meeting-apps"]);
    assert_eq!(code, 0);
    assert_eq!(
        setup["completed_steps"],
        json!(["languages", "summaries", "meeting_apps"])
    );
    let (code, setup, _) = command(&deps, &["setup", "finish"]);
    assert_eq!(code, 0);
    assert_eq!(
        setup["completed_steps"],
        json!(["languages", "summaries", "meeting_apps", "assistant"])
    );
}

#[test]
fn text_size_is_reported_and_persisted_with_json() {
    let dir = tempfile::tempdir().unwrap();
    let deps = Deps::fake(dir.path());
    let steps = json!(["small", "standard", "large", "larger", "largest"]);
    let (code, initial, _) = command(&deps, &["settings", "text-size"]);
    assert_eq!(code, 0);
    assert_eq!(initial["reading_size"], "standard");
    assert_eq!(initial["scale"], 1.0);
    assert_eq!(initial["steps"], steps);
    assert_eq!(initial["changed"], false);
    assert_eq!(command(&deps, &["app", "reading-size"]).1, initial);

    for (step, scale) in [
        ("small", 0.875),
        ("standard", 1.0),
        ("large", 1.25),
        ("larger", 1.5),
        ("largest", 2.0),
    ] {
        let (code, saved, _) = command(&deps, &["settings", "text-size", step]);
        assert_eq!(code, 0);
        assert_eq!(saved["reading_size"], step);
        assert_eq!(saved["scale"], scale);
        assert_eq!(saved["steps"], steps);
        assert_eq!(saved["changed"], true);
        let (code, read, _) = command(&deps, &["settings", "text-size"]);
        assert_eq!(code, 0);
        assert_eq!(read["reading_size"], step);
        assert_eq!(read["scale"], scale);
        assert_eq!(read["steps"], steps);
        assert_eq!(read["changed"], false);
        assert_eq!(read["revision"], saved["revision"]);
        assert_eq!(command(&deps, &["app", "reading-size"]).1, read);
    }
}

#[test]
fn theme_defaults_to_system_and_is_persisted_with_json() {
    let dir = tempfile::tempdir().unwrap();
    let deps = Deps::fake(dir.path());
    let (code, initial, _) = command(&deps, &["settings", "theme"]);
    assert_eq!(code, 0);
    assert_eq!(initial, json!({"theme": "system"}));
    for choice in ["dark", "light", "system"] {
        let (code, saved, _) = command(&deps, &["settings", "theme", choice]);
        assert_eq!(code, 0);
        assert_eq!(saved, json!({"theme": choice}));
        let (_, read, _) = command(&deps, &["settings", "theme"]);
        assert_eq!(read, json!({"theme": choice}));
    }
    let (code, _, _) = command(&deps, &["settings", "theme", "sepia"]);
    assert_ne!(code, 0, "only system, light and dark are offered");
}

#[test]
fn notification_and_calendar_settings_round_trip_with_json() {
    let dir = tempfile::tempdir().unwrap();
    let deps = Deps::fake(dir.path());
    let (code, initial, _) = command(&deps, &["settings", "notifications"]);
    assert_eq!(code, 0);
    assert_eq!(
        initial,
        json!({
            "meeting_started_ask": true, "calendar_lead_minutes": 1,
            "long_recording_reminder": true, "transcript_ready": true,
            "summary_ready": true, "voices_waiting": true, "actions_due_today": true,
            "sound": true, "show_meeting_title": true, "low_disk_while_recording": true,
        })
    );
    let (code, saved, _) = command(
        &deps,
        &[
            "settings",
            "notifications",
            "set",
            "--calendar-lead-minutes",
            "off",
            "--sound",
            "false",
            "--show-meeting-title",
            "false",
        ],
    );
    assert_eq!(code, 0);
    assert_eq!(saved["calendar_lead_minutes"], "off");
    assert_eq!(saved["sound"], false);
    assert_eq!(saved["show_meeting_title"], false);
    assert_eq!(
        saved["transcript_ready"], true,
        "unnamed settings keep their value"
    );
    let (_, shown, _) = command(&deps, &["settings", "notifications", "show"]);
    assert_eq!(shown, saved);
    let (_, lead, _) = command(
        &deps,
        &[
            "settings",
            "notifications",
            "set",
            "--calendar-lead-minutes",
            "5",
        ],
    );
    assert_eq!(lead["calendar_lead_minutes"], 5);
    for refused in [
        &["settings", "notifications", "set"][..],
        &[
            "settings",
            "notifications",
            "set",
            "--calendar-lead-minutes",
            "2",
        ],
    ] {
        assert_ne!(command(&deps, refused).0, 0, "{refused:?}");
    }

    let (_, calendar, _) = command(&deps, &["settings", "calendar"]);
    assert_eq!(calendar, json!({"use_invitees_for_suggestions": true}));
    let (code, off, _) = command(
        &deps,
        &[
            "settings",
            "calendar",
            "set",
            "--use-invitees-for-suggestions",
            "false",
        ],
    );
    assert_eq!(code, 0);
    assert_eq!(off, json!({"use_invitees_for_suggestions": false}));
    assert_eq!(command(&deps, &["settings", "calendar", "show"]).1, off);
}

#[test]
fn settings_preferences_and_window_state_have_json_parity() {
    let dir = tempfile::tempdir().unwrap();
    let deps = Deps::fake(dir.path());
    let (_, import, _) = command(&deps, &["settings", "import-handling", "reference"]);
    let (_, consent, _) = command(&deps, &["settings", "consent-reminder", "on"]);
    assert_eq!(import["import_handling"], "reference");
    assert_eq!(consent["consent_reminder"], true);
    let browser_calls = &["settings", "browser-calls"];
    assert_eq!(command(&deps, browser_calls).1["browser_calls"], true);
    let off = &["settings", "browser-calls", "off"];
    assert_eq!(command(&deps, off).1["browser_calls"], false);
    assert_eq!(command(&deps, browser_calls).1["browser_calls"], false);
    let (_, defaults, _) = command(&deps, &["settings", "window"]);
    assert_eq!(defaults, json!({"pane": "general", "window": null}));
    let data = data_dir(&deps);
    let position =
        json!({"mode": "windowed", "frame": {"x": 100, "y": 120, "width": 760, "height": 600}});
    let main = json!({"sidebar_visible": false, "sidebar_width": 214., "library_width": 326., "section": "people"});
    std::fs::write(
        data.join("ui-state.json"),
        json!({
            "settings_page": "calendars", "settings_window": position, "main_window": main
        })
        .to_string(),
    )
    .unwrap();
    let (_, settings, _) = command(&deps, &["settings", "window"]);
    assert_eq!(
        settings,
        json!({"pane": "calendars", "window": position, "main_window": main})
    );
}

#[test]
fn macos_status_item_preference_round_trips_with_json() {
    let dir = tempfile::tempdir().unwrap();
    let deps = Deps::fake(dir.path());
    assert_eq!(
        command(&deps, &["app", "status-item", "status"]).1["show_status_item"],
        true
    );

    let (_, item, _) = command(&deps, &["app", "status-item", "off"]);
    assert_eq!(item["show_status_item"], false);
    let data = data_dir(&deps);
    let saved = Config::load(&data).unwrap();
    assert!(!saved.show_status_item());

    assert_eq!(
        command(&deps, &["app", "status-item", "off"]).1["changed"],
        false
    );
    assert_eq!(
        command(&deps, &["app", "status-item", "on"]).1["show_status_item"],
        true
    );
}

/// A fake agent answering one `expected` call with `reply`, one request
/// per connection (connections that send nothing are skipped).
#[cfg(unix)]
fn fake_agent(
    deps: &Deps,
    expected: broscribe_ipc::Call,
    reply: Result<Value, broscribe_ipc::IpcError>,
) -> std::thread::JoinHandle<()> {
    use std::io::{BufRead, Write};
    let data = data_dir(deps);
    let endpoint = broscribe_platform_native::ipc::Endpoint::new(&data);
    let loc = endpoint.socket_location().unwrap();
    broscribe_platform_native::ipc::ensure_private_dir(&loc.dir).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(&loc.path).unwrap();
    std::thread::spawn(move || {
        loop {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            if std::io::BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap()
                == 0
            {
                continue;
            }
            let request = broscribe_ipc::Request::parse(&line).unwrap();
            assert_eq!(request.call, expected);
            let response = broscribe_ipc::Response {
                id: request.id,
                outcome: reply,
            };
            writeln!(stream, "{}", response.to_line().unwrap()).unwrap();
            return;
        }
    })
}

#[test]
fn missing_option_values_keep_json_errors_without_reinterpreting_literals() {
    let tmp = tempfile::tempdir().unwrap();
    let deps = Deps::fake(tmp.path());
    let data = data_dir(&deps);
    for args in [
        vec!["broscribe", "--library", "--json", "version"],
        vec![
            "broscribe",
            "record",
            "tag",
            "+synthetic",
            "--session",
            "--json",
        ],
    ] {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_isolated(
            args.into_iter().map(OsString::from).collect(),
            &deps,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 2);
        let value: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["error"]["code"], "invalid_input");
        assert!(err.is_empty(), "JSON refusals do not write human usage");
        assert!(!data.join("config.toml").exists());
    }
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_isolated(
        ["broscribe", "--library", "--", "--json"]
            .into_iter()
            .map(OsString::from)
            .collect(),
        &deps,
        &mut out,
        &mut err,
    );
    assert_eq!(code, 2);
    assert!(
        out.is_empty(),
        "literal --json does not request JSON output"
    );
    assert!(!err.is_empty());
}

#[test]
fn config_only_commands_never_create_a_mistyped_library() {
    #[cfg(unix)]
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    #[cfg(not(unix))]
    let tmp = tempfile::tempdir().unwrap();
    let deps = Deps::fake(tmp.path());
    let data = data_dir(&deps);
    let typo = tmp.path().join("typo-library");
    let t = typo.to_str().unwrap();
    for args in [
        vec!["--library", t, "detect", "policy", "zoom", "off"],
        vec!["--library", t, "mcp", "disable"],
        vec!["--library", t, "mcp", "enable"],
        vec![
            "--library",
            t,
            "providers",
            "enable",
            "claude-cli",
            "--accept",
        ],
        vec!["--library", t, "providers", "disable", "claude-cli"],
        vec!["--library", t, "templates", "auto", "add", "bant"],
        vec!["--library", t, "templates", "reset", "bant"],
        vec!["--library", t, "templates", "auto", "remove", "bant"],
        vec!["--library", t, "audio", "pin", "--clear"],
        vec!["--library", t, "enrich", "instructions", "clear"],
    ] {
        let (code, value, err) = command(&deps, &args);
        assert_eq!(code, 0, "{args:?}: {value} {err}");
        assert!(!typo.exists(), "{args:?} created the library");
    }
    let config = Config::load(&data).unwrap();
    assert_eq!(config.detect.policies["zoom"], "off");
    assert!(config.mcp_enabled());
    assert!(config.templates.auto.is_empty());
}

/// The policy is saved before the reload; a refusing agent leaves it saved
/// and reported, never a failed command.
#[cfg(unix)]
#[test]
fn a_refused_detection_reload_keeps_the_saved_policy() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let deps = Deps::fake(tmp.path());
    let data = data_dir(&deps);
    let server = fake_agent(
        &deps,
        broscribe_ipc::Call::DetectReload,
        Err(broscribe_ipc::IpcError::new(
            "internal",
            "synthetic refusal",
        )),
    );
    let (code, value, err) = command(&deps, &["detect", "policy", "zoom", "off"]);
    server.join().unwrap();
    assert_eq!(code, 0, "{value} {err}");
    assert_eq!(
        value,
        json!({ "app": "zoom", "policy": "off", "daemon_reloaded": false })
    );
    assert!(
        err.contains("internal"),
        "the note names the refusal: {err}"
    );
    assert_eq!(Config::load(&data).unwrap().detect.policies["zoom"], "off");
}

/// Three waiting jobs and one failed for good: places in line 0, 1, 2 in
/// scheduler order, the failed one 0 and not runnable, as the core
/// snapshot ranks them.
#[test]
fn queue_status_ranks_every_job_from_one_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let deps = Deps::fake(tmp.path());
    let lib_dir = tmp.path().join("library");
    let lib = Library::open(&lib_dir).unwrap();
    let queue = Queue::open(&lib_dir).unwrap();
    let ids: Vec<JobId> = lib
        .write(|tx| {
            (0..4)
                .map(|n| {
                    broscribe_core::queue::request_vectors(
                        tx,
                        &format!("m-{n:06x}").parse().unwrap(),
                        None,
                    )
                })
                .collect()
        })
        .unwrap();
    lib.write(|tx| queue.revoke(tx, &ids[1], deps.process.as_ref()))
        .unwrap();

    let (code, status, err) = command(
        &deps,
        &["--library", lib_dir.to_str().unwrap(), "queue", "status"],
    );
    assert_eq!(code, 0, "{status} {err}");
    let rows = status["jobs"].as_array().unwrap();
    assert_eq!(rows.len(), 4, "{status}");
    let ranks = queue.snapshot().unwrap().ranks();
    let mut waiting = Vec::new();
    for row in rows {
        let id = JobId::parse(row["id"].as_str().unwrap()).unwrap();
        let ahead = row["jobs_ahead"].as_u64().unwrap();
        assert_eq!(
            ahead,
            ranks.get(&id).copied().unwrap_or(0) as u64,
            "{status}"
        );
        if id == ids[1] {
            assert_eq!(row["state"], "failed", "{status}");
            assert_eq!(row["runnable"], false, "{status}");
            assert_eq!(ahead, 0, "{status}");
        } else {
            waiting.push(ahead);
        }
    }
    assert_eq!(waiting, [0, 1, 2], "{status}");
    assert_eq!(status["counts"], json!({ "failed": 1, "queued": 3 }));
}

#[test]
fn settings_lane_configuration_round_trips_through_json() {
    let root = tempfile::tempdir().unwrap();
    let deps = Deps::fake(root.path());
    let folder = root.path().join("another-library");
    let folder = folder.to_str().unwrap();
    assert_eq!(
        command(&deps, &["settings", "library-folder", folder]).1["library_folder"],
        folder
    );
    assert_eq!(
        command(&deps, &["settings", "library-folder"]).1["library_folder"],
        folder
    );
    assert_eq!(
        command(&deps, &["settings", "default-language", "pt-BR"]).1["default_language"],
        "pt-BR"
    );
    assert_eq!(
        command(&deps, &["settings", "default-language", "auto"]).0,
        0
    );
    assert!(command(&deps, &["settings", "default-language"]).1["default_language"].is_null());
    assert_ne!(
        command(&deps, &["settings", "default-language", "not a language"]).0,
        0
    );

    assert_eq!(
        command(&deps, &["settings", "automatic-summaries", "off"]).0,
        0
    );
    assert_eq!(
        command(&deps, &["settings", "automatic-summaries"]).1["automatic_summaries"],
        false
    );
    // Recorded meetings have a switch of their own, off until asked for.
    let (_, both, _) = command(&deps, &["settings", "automatic-summaries", "on"]);
    assert_eq!(
        (&both["automatic_summaries"], &both["recorded_meetings"]),
        (&json!(true), &json!(false))
    );
    // It goes on only when it is known who receives them; a refusal saves
    // nothing, and off always works.
    let data = data_dir(&deps);
    let recorded = |state| {
        let args = [
            "settings",
            "automatic-summaries",
            "off",
            "--recorded",
            state,
        ];
        let (code, answer, _) = command(&deps, &args);
        let saved = Config::load(&data).unwrap();
        (code, answer, saved)
    };
    let (code, _, saved) = recorded("on");
    assert_ne!(code, 0, "no provider");
    assert!(saved.recorded_opt_in().is_none() && saved.auto_enrich == AutoEnrich::New);
    Config::update(&data, |config| {
        config.providers.insert(
            "openai-http".into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some(broscribe_core::schema::now()),
                model: Some("synthetic-model".into()),
                base_url: Some("http://127.0.0.1:9/v1".into()),
                ..Default::default()
            },
        );
        Ok(())
    })
    .unwrap();
    let registry = data.join(broscribe_models::registry::USER_REGISTRY_FILE);
    std::fs::write(&registry, "not a registry").unwrap();
    let (code, _, saved) = recorded("on");
    assert_ne!(code, 0, "unreadable registry");
    assert!(saved.recorded_opt_in().is_none() && saved.auto_enrich == AutoEnrich::New);
    std::fs::remove_file(&registry).unwrap();
    // The providers the user was shown, or none saved.
    let expect = |shown: &str| {
        let shown = format!("--expect-providers={shown}");
        let args = [
            "settings",
            "automatic-summaries",
            "--recorded",
            "on",
            &shown,
        ];
        command(&deps, &args)
    };
    let (code, answer, _) = expect("another-list");
    assert_eq!(
        (code, &answer["error"]["code"]),
        (1, &json!("consent_required"))
    );
    assert_eq!(Config::load(&data).unwrap().recorded_opt_in(), None);
    let shown = command(&deps, &["settings", "automatic-summaries"]).1;
    let shown = shown["provider_confirmation"].as_str().unwrap();
    assert_eq!(expect(shown).1["recorded_meetings"], true);
    let first = Config::load(&data).unwrap().recorded_opt_in();
    let (code, answer, saved) = recorded("on");
    assert_eq!((code, &answer["recorded_meetings"]), (0, &json!(true)));
    assert_eq!(answer["automatic_summaries"], false);
    assert!(
        answer["providers"][0]
            .as_str()
            .unwrap()
            .contains("127.0.0.1")
    );
    assert!(
        first.is_some() && saved.recorded_opt_in() == first,
        "on already"
    );
    // Unreadable, nobody knows who receives them: not that nobody does.
    std::fs::write(&registry, "not a registry").unwrap();
    let unread = command(&deps, &["settings", "automatic-summaries"]).1;
    assert!(answer["providers_error"].is_null() && unread["providers_error"].is_string());
    let (code, answer, saved) = recorded("off");
    assert_eq!((code, &answer["recorded_meetings"]), (0, &json!(false)));
    assert!(saved.recorded_opt_in().is_none());
    std::fs::remove_file(&registry).unwrap();

    let words = root.path().join("synthetic-words.txt");
    std::fs::write(&words, "Acorn release\n").unwrap();
    assert_eq!(
        command(
            &deps,
            &[
                "setup",
                "--non-interactive",
                "--words-file",
                words.to_str().unwrap()
            ]
        )
        .0,
        0
    );
    assert_eq!(
        command(&deps, &["settings", "word-list"]).1["words"],
        json!(["Acorn release"])
    );
}

#[test]
fn library_folder_write_reports_the_new_path_with_a_library_override() {
    let root = tempfile::tempdir().unwrap();
    let deps = Deps::fake(root.path());
    let old = root.path().join("previous-library");
    let next = root.path().join("new-library");
    let (code, result, _) = command(
        &deps,
        &[
            "--library",
            old.to_str().unwrap(),
            "settings",
            "library-folder",
            next.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "{result}");
    assert_eq!(result["library_folder"], next.to_str().unwrap());
    assert_eq!(
        command(&deps, &["settings", "library-folder"]).1["library_folder"],
        next.to_str().unwrap()
    );
    assert!(!old.exists());
}

#[test]
fn provider_configuration_does_not_enable_and_preference_requires_terms() {
    let root = tempfile::tempdir().unwrap();
    let deps = Deps::fake(root.path());
    let configure = |id, address| {
        command(
            &deps,
            &[
                "providers",
                "configure",
                id,
                "--base-url",
                address,
                "--model",
                "synthetic-model",
            ],
        )
    };
    assert_ne!(configure("openai-http", "http://example.invalid/v1").0, 0);
    assert_ne!(
        configure("openai-http", "https://example.invalid/v1?private=value").0,
        0
    );
    assert_ne!(configure("claude-cli", "https://example.invalid/v1").0, 0);
    let (code, config, _) = configure("openai-http", "http://localhost:11434/v1/");
    assert_eq!(code, 0, "{config}");
    assert_eq!(config["base_url"], "http://localhost:11434/v1");
    let data_dir = data_dir(&deps);
    let cfg = || Config::load(&data_dir).unwrap();
    assert!(!cfg().provider("openai-http").unwrap().is_consented());
    assert_ne!(command(&deps, &["providers", "prefer", "openai-http"]).0, 0);
    assert_eq!(
        command(&deps, &["providers", "enable", "openai-http", "--accept"]).0,
        0
    );
    assert_eq!(
        command(&deps, &["providers", "prefer", "openai-http"]).1["llm"],
        json!(["openai-http"])
    );
    let lookup = command(&deps, &["providers", "list"]).1;
    let entry = lookup["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "openai-http")
        .unwrap();
    assert_eq!(entry["summary_priority"], 0);
    assert_eq!(entry["model"], "synthetic-model");

    let secret = broscribe_models::llm::api_key_secret("openai-http");
    deps.secrets.set(&secret, "synthetic-key").unwrap();
    assert_ne!(configure("openai-http", "https://example.invalid/v1").0, 0);
    assert_eq!(
        deps.secrets.get(&secret).unwrap().as_deref(),
        Some("synthetic-key")
    );
    assert_eq!(
        command(&deps, &["providers", "delete-key", "openai-http"]).0,
        0
    );
    assert_eq!(configure("openai-http", "https://example.invalid/v1").0, 0);
    assert!(!cfg().provider("openai-http").unwrap().is_consented());

    assert_eq!(
        configure("openai-embeddings", "http://127.0.0.1:11434/v1").0,
        0
    );
    assert_eq!(
        command(
            &deps,
            &["providers", "enable", "openai-embeddings", "--accept"]
        )
        .0,
        0
    );
    let (code, model, _) = command(
        &deps,
        &["models", "use", "text_embedding", "openai-embeddings"],
    );
    assert_eq!(code, 0, "{model}");
    assert_eq!(cfg().profile.text_embedding, "openai-embeddings");
    assert_eq!(model["kind"], "provider");
}

#[test]
fn parity_library_switch_saves_the_new_root_when_offline() {
    let temp = tempfile::tempdir().unwrap();
    let deps = Deps::fake(temp.path());
    let target = temp.path().join("synthetic-library-target");
    let (code, value, err) = command(&deps, &["library", "switch", target.to_str().unwrap()]);
    assert_eq!(code, 0, "{value} {err}");
    assert_eq!(value["app_switched"], false);
    assert_eq!(value["agent_switched"], false);
    let target = broscribe_platform::plain_verbatim(&target.canonicalize().unwrap());
    assert_eq!(value["library_folder"], target.to_str().unwrap());
    let data = data_dir(&deps);
    assert_eq!(Config::load(&data).unwrap().library, Some(target));
}

#[test]
fn offline_library_switch_fences_startup_and_refuses_a_held_instance() {
    use broscribe_core::lock::DaemonStartupLock;
    use broscribe_platform::{AgentInstanceProbe, fakes::FakeAgentInstanceProbe};

    struct CheckStartupLock(FakeAgentInstanceProbe);
    impl AgentInstanceProbe for CheckStartupLock {
        fn is_held(&self, data_dir: &Path) -> std::io::Result<bool> {
            assert!(DaemonStartupLock::try_acquire(data_dir).unwrap().is_none());
            self.0.is_held(data_dir)
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let mut deps = Deps::fake(temp.path());
    deps.agent_instance = Box::new(CheckStartupLock(FakeAgentInstanceProbe {
        held: true.into(),
    }));
    let target = temp.path().join("synthetic-library-target");
    let args = [
        "library",
        "switch",
        target.to_str().unwrap(),
        "--timeout",
        "1",
    ];
    let data = data_dir(&deps);
    std::fs::create_dir_all(&data).unwrap();
    let guard = DaemonStartupLock::try_acquire(&data).unwrap().unwrap();
    let (code, value, err) = command(&deps, &args);
    assert_eq!(code, 1, "{value} {err}");
    assert_eq!(value["error"]["code"], "busy");
    drop(guard);

    let (code, value, err) = command(&deps, &args);
    assert_eq!(code, 1, "{value} {err}");
    assert_eq!(value["error"]["code"], "agent_unreachable");
    assert!(!target.exists());
    assert!(Config::load(&data).unwrap().library.is_none());
}

#[test]
fn parity_job_fraction_is_tied_to_a_standalone_worker_lease() {
    let temp = tempfile::tempdir().unwrap();
    let deps = Deps::fake(temp.path());
    let root = temp.path().join("synthetic-library");
    let lib = Library::open(&root).unwrap();
    let queue = Queue::open(&root).unwrap();
    let mid = "m-000001";
    let id = lib
        .write(|tx| broscribe_core::queue::request_vectors(tx, &mid.parse().unwrap(), None))
        .unwrap();
    let lease = queue
        .clone()
        .with_heartbeat(std::time::Duration::from_millis(5))
        .claim(&lib, &id, deps.process.as_ref())
        .unwrap()
        .unwrap();
    let (sender, stored) = std::sync::mpsc::channel();
    let listener = std::sync::Arc::new(sender);
    lease.report_to(&listener);
    lease.advance(42);
    stored
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    let status = || {
        command(
            &deps,
            &["--library", root.to_str().unwrap(), "queue", "status"],
        )
        .1
    };
    assert_eq!(status()["jobs"][0]["fraction"], 0.42);
    assert_eq!(status()["jobs"][0]["meeting_id"], mid);
    lease.release(&lib).unwrap();
    let _new_lease = queue
        .claim(&lib, &id, deps.process.as_ref())
        .unwrap()
        .unwrap();
    assert!(status()["jobs"][0]["fraction"].is_null());
}

#[test]
fn parity_about_exposes_the_same_notices_file_as_the_app() {
    use broscribe_platform::about::{
        FakeAboutReader, InspectedInstallation, NOTICES_FILE, Packaging, SealState, SignatureFacts,
        SignatureKind, collect_about,
    };
    let temp = tempfile::tempdir().unwrap();
    let mut deps = Deps::fake(temp.path());
    let notices = temp.path().join(NOTICES_FILE);
    std::fs::write(&notices, "Synthetic notices").unwrap();
    deps.agents.about = std::sync::Arc::new(FakeAboutReader::new(collect_about(
        "0.0.0",
        InspectedInstallation {
            packaging: Packaging::InstallFolder,
            resources: Some(temp.path().to_path_buf()),
            location_notes: vec![],
            bundle: None,
            translated: None,
            signature: SignatureFacts::without_notarization(
                SignatureKind::ManifestOnly,
                SealState::NotChecked,
            ),
        },
    )));
    let (code, value, _) = command(&deps, &["app", "about"]);
    assert_eq!(code, 0);
    assert_eq!(value["third_party_notices_path"], notices.to_str().unwrap());
}

#[test]
fn app_language_defaults_persists_with_json_preserves_unknown_and_honours_maintenance() {
    let dir = tempfile::tempdir().unwrap();
    let deps = Deps::fake(dir.path());

    let (code, initial, _) = command(&deps, &["settings", "app-language"]);
    assert_eq!(code, 0);
    assert_eq!(initial, json!({"language": "system"}));

    for tag in ["en-US", "pt-BR", "fr-FR", "system"] {
        let (code, saved, _) = command(&deps, &["settings", "app-language", tag]);
        assert_eq!(code, 0, "{saved}");
        assert_eq!(saved, json!({"language": tag}));
        let (_, read, _) = command(&deps, &["settings", "app-language"]);
        assert_eq!(read, json!({"language": tag}));
    }

    for bad in ["de-DE", "en-us"] {
        let argv = ["broscribe", "settings", "app-language", bad]
            .into_iter()
            .map(OsString::from)
            .collect();
        let (mut out, mut err) = (vec![], vec![]);
        let code = run_isolated(argv, &deps, &mut out, &mut err);
        assert_ne!(code, 0, "expected {bad:?} to be rejected by clap");
    }

    let data = data_dir(&deps);
    std::fs::write(Config::path(&data), "[app]\nlanguage = \"de-DE\"\n").unwrap();
    let (code, unknown, _) = command(&deps, &["settings", "app-language"]);
    assert_eq!(code, 0);
    assert_eq!(unknown, json!({"language": "system", "stored": "de-DE"}));

    // Escapes control bytes in human output while preserving the raw tag in JSON.
    std::fs::write(
        Config::path(&data),
        "[app]\nlanguage = \"de-DE\\n\\u001b[31m\"\n",
    )
    .unwrap();
    let (code, unknown_ctrl, _) = command(&deps, &["settings", "app-language"]);
    assert_eq!(code, 0);
    assert_eq!(
        unknown_ctrl,
        json!({"language": "system", "stored": "de-DE\n\u{1b}[31m"})
    );
    let plain_language = || {
        let argv = ["broscribe", "settings", "app-language"]
            .into_iter()
            .map(OsString::from)
            .collect();
        let (mut out, mut err) = (vec![], vec![]);
        let code = run_isolated(argv, &deps, &mut out, &mut err);
        assert_eq!(code, 0);
        assert!(err.is_empty());
        String::from_utf8(out).unwrap()
    };
    assert_eq!(
        plain_language(),
        "App language: system (unrecognized stored value: de-DE\\n\\u{1b}[31m)\n"
    );

    let (code, _, _) = command(&deps, &["settings", "theme", "dark"]);
    assert_eq!(code, 0);
    let (_, still_unknown, _) = command(&deps, &["settings", "app-language"]);
    assert_eq!(
        still_unknown,
        json!({"language": "system", "stored": "de-DE\n\u{1b}[31m"})
    );

    let (code, _, _) = command(&deps, &["maintenance", "enable"]);
    assert_eq!(code, 0);
    let (code, denied, _) = command(&deps, &["settings", "app-language", "pt-BR"]);
    assert_eq!(code, 1);
    assert_eq!(denied["error"]["code"], "maintenance");
    let (code, _, _) = command(&deps, &["maintenance", "disable"]);
    assert_eq!(code, 0);

    let (code, overwritten, _) = command(&deps, &["settings", "app-language", "pt-BR"]);
    assert_eq!(code, 0);
    assert_eq!(overwritten, json!({"language": "pt-BR"}));

    assert_eq!(plain_language(), "App language: pt-BR\n");
}

#[test]
fn settings_preferred_languages_normalizes_falls_back_and_rejects_invalid() {
    let root = tempfile::tempdir().unwrap();
    let deps = Deps::fake(root.path());
    let data = root.path().join("data");

    let (code, value, err) = command(&deps, &["settings", "preferred-languages"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        value,
        json!({"preferred_languages": ["en"], "configured": false})
    );

    assert_eq!(
        command(&deps, &["settings", "default-language", "pt-br"]).0,
        0
    );
    let (code, value, err) = command(&deps, &["settings", "preferred-languages"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        value,
        json!({"preferred_languages": ["pt-BR"], "configured": false})
    );

    let (code, value, err) = command(
        &deps,
        &["settings", "preferred-languages", "pt-br", "en", "fr"],
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        value,
        json!({"preferred_languages": ["pt-BR", "en", "fr"], "configured": true})
    );
    assert_eq!(
        command(&deps, &["settings", "preferred-languages"]).1,
        json!({"preferred_languages": ["pt-BR", "en", "fr"], "configured": true})
    );

    let (code, value, err) = command(
        &deps,
        &["settings", "preferred-languages", "FR,PT-br,pt-BR,es"],
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        value,
        json!({"preferred_languages": ["fr", "pt-BR", "es"], "configured": true})
    );

    for bad in ["auto", "und", "und-Latn", "not a lang"] {
        let (code, err_val, _) = command(&deps, &["settings", "preferred-languages", bad]);
        assert_ne!(code, 0, "expected error for {bad}");
        assert_eq!(err_val["error"]["code"], "invalid_input", "{bad}");
    }

    let too_many: String = (0..=broscribe_core::config::MAX_PREFERRED_LANGUAGES)
        .map(|i| {
            let a = (b'a' + (i / 26) as u8) as char;
            let b = (b'a' + (i % 26) as u8) as char;
            format!("{a}{b}")
        })
        .collect::<Vec<_>>()
        .join(",");
    let (code, err_val, _) = command(&deps, &["settings", "preferred-languages", &too_many]);
    assert_ne!(code, 0);
    assert_eq!(err_val["error"]["code"], "invalid_input");

    let repeated_en = vec!["en"; broscribe_core::config::MAX_PREFERRED_LANGUAGES + 1].join(",");
    let (code, err_val, _) = command(&deps, &["settings", "preferred-languages", &repeated_en]);
    assert_ne!(code, 0);
    assert_eq!(err_val["error"]["code"], "invalid_input");

    assert_eq!(
        broscribe_core::config::Config::load(&data)
            .unwrap()
            .preferred_languages(),
        &["fr", "pt-BR", "es"]
    );
}

#[test]
fn setup_preferred_languages_completes_languages_step_and_feeds_voice_passage() {
    let root = tempfile::tempdir().unwrap();
    let deps = Deps::fake(root.path());
    let data = root.path().join("data");

    let (code, value, _) = command(
        &deps,
        &[
            "setup",
            "--non-interactive",
            "--preferred-languages",
            "pt,bad tag",
        ],
    );
    assert_ne!(code, 0);
    assert_eq!(value["error"]["code"], "invalid_input");
    assert!(!broscribe_core::config::Config::path(&data).exists());

    let (code, setup, err) = command(
        &deps,
        &[
            "setup",
            "--non-interactive",
            "--preferred-languages",
            "pt-pt,en,fr",
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(setup["preferred_languages"], json!(["pt-PT", "en", "fr"]));
    assert_eq!(setup["completed_steps"], json!(["languages"]));
    let next = setup["next"].as_array().unwrap();
    assert!(!next.iter().any(|item| item == "--preferred-languages"));

    let cfg = broscribe_core::config::Config::load(&data).unwrap();
    assert_eq!(cfg.default_language, None);
    assert_eq!(cfg.preferred_languages(), &["pt-PT", "en", "fr"]);

    let (code, passage, err) = command(&deps, &["setup", "voice", "--show-passage"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(passage["lang"], "pt-PT");

    assert_eq!(
        command(&deps, &["settings", "default-language", "und"]).0,
        0
    );
    let (code, passage, err) = command(&deps, &["setup", "voice", "--show-passage"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(passage["lang"], "pt-PT");

    assert_eq!(command(&deps, &["settings", "default-language", "en"]).0, 0);
    let (code, passage, err) = command(&deps, &["setup", "voice", "--show-passage"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(passage["lang"], "en");

    let (code, passage, err) = command(
        &deps,
        &["setup", "voice", "--show-passage", "--lang", "pt-BR"],
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(passage["lang"], "pt-BR");

    let (code, setup, err) = command(
        &deps,
        &[
            "setup",
            "--non-interactive",
            "--preferred-languages",
            "fr,en",
            "--lang",
            "en",
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(setup["preferred_languages"], json!(["fr", "en"]));
    assert_eq!(setup["language"], "en");
    let cfg = broscribe_core::config::Config::load(&data).unwrap();
    assert_eq!(cfg.default_language.as_deref(), Some("en"));
    assert_eq!(cfg.preferred_languages(), &["fr", "en"]);

    let root2 = tempfile::tempdir().unwrap();
    let deps2 = Deps::fake(root2.path());
    assert_eq!(
        command(&deps2, &["settings", "preferred-languages", "es,en"]).0,
        0
    );
    let (code, done, err) = command(&deps2, &["setup", "languages"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(done["completed_steps"], json!(["languages"]));
    assert_eq!(
        broscribe_core::config::Config::load(&root2.path().join("data"))
            .unwrap()
            .preferred_languages(),
        &["es", "en"]
    );
}

/// Saves synthetic dictations, each with kept audio, as the agent does.
fn dictations(data: &Path, count: usize) -> broscribe_core::dictation::DictationStore {
    use broscribe_core::dictation::*;
    let store = DictationStore::new(data);
    Config::update(data, |config| {
        config.dictation.keep_audio =
            broscribe_core::dictation_config::DictationAudioRetention::Months3;
        Ok(())
    })
    .unwrap();
    let now = broscribe_cli::system_clock().now().fixed_offset();
    for n in 0..count {
        let entry = DictationEntry {
            schema_version: DictationEntry::SCHEMA_VERSION,
            id: DictationId::generate(),
            created_at: now,
            target_app: None,
            text: format!("Synthetic dictation {n}."),
            original_text: None,
            source_language: None,
            target_language: None,
            ai_rewritten: false,
            stage: None,
            audio_file: None,
            audio_expires_at: None,
            rewrite_review: None,
            audio_sha256: None,
            outcome: DictationDeliveryRecord::Pasted,
        };
        store.append(entry, Some(b"RIFF synthetic"), now).unwrap();
    }
    store
}

#[test]
fn dictate_recents_list_reads_the_saved_file_without_the_agent() {
    let dir = tempfile::tempdir().unwrap();
    let deps = Deps::fake(dir.path());
    let list = ["dictate", "recents", "list"];
    assert_eq!(command(&deps, &list).1, json!([]));
    let data = dir.path().join("data");
    let store = dictations(&data, 3);
    let (code, listed, _) = command(&deps, &list);
    assert_eq!(code, 0, "{listed}");
    assert_eq!(listed, json!(store.list().unwrap()));
    std::fs::write(data.join("dictation/recents.json"), "[{").unwrap();
    let (code, damaged, _) = command(&deps, &list);
    assert_ne!(code, 0);
    assert_eq!(damaged["error"]["code"], "schema");
}

#[test]
fn dictation_retention_asks_before_removing_and_reports_a_failed_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let deps = Deps::fake(dir.path());
    let data = dir.path().join("data");
    let run = |args: &[&str]| {
        let mut argv = vec!["settings", "dictation-retention"];
        argv.extend(args);
        command(&deps, &argv)
    };
    let defaults = json!({"history_max": 10, "keep_audio": "never"});
    assert_eq!(run(&[]).1, defaults);
    // Nothing is saved yet, so a change needs no confirmation.
    let (code, set, _) = run(&["set", "--keep-audio", "months3"]);
    assert_eq!((code, &set["changed"]), (0, &json!(true)), "{set}");
    assert_ne!(run(&["set", "--history-max", "7", "--yes"]).0, 0);

    let store = dictations(&data, 7);
    let (code, asked, _) = run(&["set", "--history-max", "5"]);
    assert_eq!(code, 0);
    assert_eq!(
        asked,
        json!({
            "history_max": 10,
            "keep_audio": "months3",
            "changed": false,
            "confirmation_required": true,
            "removes": {"dictations": 2, "audio": 2},
        })
    );
    assert_eq!(store.list().unwrap().len(), 7);
    let (code, _, _) = run(&["set", "--history-max", "5", "--yes"]);
    assert_eq!(code, 0);
    let kept = store.list().unwrap();
    assert_eq!(kept.len(), 5);

    // Something other than a file under an audio name: it cannot be removed.
    let audio = store.audio_path(&kept[0]).unwrap().unwrap();
    std::fs::remove_file(&audio).unwrap();
    std::fs::create_dir(&audio).unwrap();
    let (_, asked, _) = run(&["set", "--keep-audio", "never"]);
    assert_eq!(asked["confirmation_required"], true);
    assert_eq!(asked["removes"], Value::Null);
    let (code, failed, note) = run(&["set", "--keep-audio", "never", "--yes"]);
    assert_eq!(code, 1);
    assert_eq!(
        failed,
        json!({
            "history_max": 5,
            "keep_audio": "never",
            "changed": true,
            "confirmation_required": false,
            "cleanup_error": "invalid_input",
        })
    );
    assert!(note.contains("may still be on this computer"), "{note}");
    assert!(!note.contains(kept[0].id.as_str()), "{note}");
}

#[test]
fn default_language_enforces_recording_byte_limit() {
    let dir = tempfile::tempdir().unwrap();
    let deps = Deps::fake(dir.path());
    let max_len = format!("en{}-abcde", "-abcdefg".repeat(7));
    let too_long = format!("en{}", "-abcdefgh".repeat(7));
    assert_eq!(max_len.len(), broscribe_core::config::MAX_LANGUAGE_BYTES);
    assert_eq!(
        too_long.len(),
        broscribe_core::config::MAX_LANGUAGE_BYTES + 1
    );

    let (code, value, _) = command(&deps, &["settings", "default-language", &max_len]);
    assert_eq!(code, 0, "{value}");
    assert_eq!(value["default_language"], max_len);

    let (code, _, _) = command(&deps, &["settings", "default-language", &too_long]);
    assert_ne!(code, 0, "65-byte default language must be rejected");
    assert_eq!(
        command(&deps, &["settings", "default-language"]).1["default_language"],
        max_len
    );

    // Rejecting invalid --lang in a fresh data dir must not create the library.
    let fresh = tempfile::tempdir().unwrap();
    let fresh_deps = Deps::fake(fresh.path());
    let (code, _, _) = command(
        &fresh_deps,
        &["setup", "--non-interactive", "--lang", &too_long],
    );
    assert_ne!(code, 0, "65-byte setup --lang must be rejected");
    assert!(
        !fresh.path().join("library").exists(),
        "invalid setup --lang must fail before creating the library"
    );

    let (code, _, _) = command(&deps, &["setup", "--non-interactive", "--lang", &too_long]);
    assert_ne!(code, 0, "65-byte setup --lang must be rejected");
    assert_eq!(
        command(&deps, &["settings", "default-language"]).1["default_language"],
        max_len
    );

    let (code, value, _) = command(&deps, &["setup", "--non-interactive", "--lang", &max_len]);
    assert_eq!(code, 0, "{value}");
    assert_eq!(value["language"], max_len);

    // v0.6.0 compatibility: `--lang auto` (any case) maps to auto-detect.
    let (code, value, _) = command(&deps, &["setup", "--non-interactive", "--lang", "AUTO"]);
    assert_eq!(code, 0, "{value}");
    assert!(value["language"].is_null(), "{value}");
    assert!(command(&deps, &["settings", "default-language"]).1["default_language"].is_null());
}
