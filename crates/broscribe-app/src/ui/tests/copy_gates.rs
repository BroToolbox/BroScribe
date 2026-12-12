use super::{copy_shipping_literals, interface_sources, retired_words, shipping_text};
use crate::i18n::{ALL_ENTRIES, Locale};
use proc_macro2::TokenTree;
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{Expr, Item, Lit, Macro, Pat, Stmt, Token, Type};

fn check_literals(rule: &str, check: impl Fn(&str, &str) -> bool) {
    let findings: Vec<_> = copy_shipping_literals()
        .iter()
        .flat_map(|(path, literals)| {
            let check = &check;
            literals
                .iter()
                .filter(move |(_, words)| check(path, words))
                .map(move |(line, words)| format!("{path}:{line}: {words}"))
        })
        .collect();
    assert!(findings.is_empty(), "{rule}\n{}", findings.join("\n"));
}

fn tokens(words: &str) -> impl Iterator<Item = &str> {
    words
        .split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '\'' | '’'))
        .filter(|word| !word.is_empty())
}

#[test]
fn copy_uses_british_spelling_and_email() {
    check_literals(
        "Use British spelling and email in visible copy.",
        |_, words| {
            let lower = words.to_ascii_lowercase();
            tokens(&lower).any(|word| {
                matches!(
                    word,
                    "recognized"
                        | "recognizing"
                        | "summarize"
                        | "summarized"
                        | "summarizing"
                        | "organization"
                        | "organizations"
                        | "canceled"
                        | "canceling"
                        | "customize"
                        | "customized"
                        | "coloring"
                        | "behavior"
                        | "behaviors"
                )
            })
        },
    );
}

#[test]
fn field_hints_use_one_example_without_eg() {
    check_literals(
        "Use a single example without e.g. in field hints.",
        |_, words| words.to_ascii_lowercase().contains("e.g."),
    );
}

#[test]
fn voice_scores_are_labelled_and_never_percentages() {
    check_literals(
        "Use voice 0.74, spoken as voice similarity 0.74.",
        |path, words| {
            if !path.starts_with("views/") {
                return false;
            }
            let lower = words.to_ascii_lowercase();
            if lower == "voice similarity" || (lower.contains("similarity") && lower.contains('%'))
            {
                return true;
            }
            lower.match_indices(":.2}").any(|(at, _)| {
                let Some((label, _)) = lower[..at].rsplit_once('{') else {
                    return true;
                };
                !label.ends_with("voice ")
                    && !label.ends_with("voice similarity ")
                    && !(path == "views/setup/mod.rs"
                        && (label.ends_with(" · needed ") || label.ends_with(", needed ")))
            })
        },
    );
}

#[test]
fn prose_has_no_commands_variables_or_filenames() {
    check_literals(
        "Move troubleshooting syntax out of prose and into selectable details.",
        |path, words| {
            let lower = words.to_ascii_lowercase();
            let verbatim = matches!(
                (path, words),
                ("ui.rs", "broscribe maintenance disable")
                | ("views/settings/update.rs", "broscribe update settings set --spec-stdin")
                // A Rust compiler note and an export format's file extension.
                | ("jobs.rs", "await `finished` when cleanup must wait for the reaping")
                | ("views/export.rs", "JSON (.json)")
            );
            if verbatim {
                return false;
            }

            // A bare URI, filename, environment key or flag is also used by the
            // implementation. Look for those tokens embedded in human sentences.
            if !words.contains(' ') || words.contains("\\n") && words.contains("printf") {
                return false;
            }
            let command = [
                "agents",
                "app",
                "config",
                "daemon",
                "diagnostics",
                "integrations",
                "maintenance",
                "mcp",
                "providers",
                "setup",
                "update",
            ]
            .iter()
            .any(|verb| lower.contains(&format!("broscribe {verb} ")));
            let variable = words
                .split_whitespace()
                .any(|word| word.contains("BROSCRIBE_"));
            let filename = [".toml", ".json", ".yaml", ".plist", ".exe", ".ndjson"]
                .iter()
                .any(|suffix| lower.contains(suffix));
            command || variable || filename || words.contains('`')
        },
    );
}

#[test]
fn settings_paths_and_fact_lines_use_the_house_separator() {
    check_literals(
        "Use › for settings paths and middle dots for facts.",
        |_, words| {
            words.contains("Settings →")
                || words.contains("Settings >")
                || words.contains("Security →")
                || words.contains("Security >")
                || words.starts_with("Disk: {free}")
                || words.starts_with("Third-party licences: {} components")
        },
    );
}

#[test]
fn macos_permission_purpose_strings_match_in_app_and_agent() {
    let script = include_str!("../../../../../scripts/bundle-macos.sh");
    for (key, purpose) in [
        (
            "NSMicrophoneUsageDescription",
            "BroScribe records your side of meetings and your voice sample. Audio stays on this Mac.",
        ),
        (
            "NSAudioCaptureUsageDescription",
            "BroScribe records the other side of meetings using system audio. Audio stays on this Mac.",
        ),
        (
            "NSCalendarsFullAccessUsageDescription",
            "BroScribe reads only the calendars you select, to name meetings and participants. It never changes events.",
        ),
    ] {
        let field = format!("<key>{key}</key>\n    <string>{purpose}</string>");
        assert_eq!(script.matches(&field).count(), 2, "{key}");
        assert_eq!(
            script.matches(&format!("<key>{key}</key>")).count(),
            2,
            "{key}"
        );
    }
}

#[derive(Default)]
struct ControlLabels(Vec<(usize, String)>);

impl ControlLabels {
    fn literal(&mut self, expr: &Expr) {
        match expr {
            Expr::Lit(expr) => {
                if let Lit::Str(text) = &expr.lit {
                    self.0.push((text.span().start().line, text.value()));
                }
            }
            Expr::If(expr) => {
                self.branch(&expr.then_branch);
                if let Some((_, other)) = &expr.else_branch {
                    self.literal(other);
                }
            }
            Expr::Block(expr) => self.branch(&expr.block),
            Expr::Call(expr) if matches!(expr.func.as_ref(), Expr::Path(path) if path.path.segments.last().is_some_and(|segment| matches!(segment.ident.to_string().as_str(), "line" | "confirm_line"))) => {
                if let Some(text) = expr.args.iter().nth(1) {
                    self.literal(text);
                }
            }
            Expr::Match(expr) => {
                for arm in &expr.arms {
                    self.literal(&arm.body);
                }
            }
            Expr::MethodCall(expr)
                if matches!(expr.method.to_string().as_str(), "into" | "to_owned") =>
            {
                self.literal(&expr.receiver);
            }
            Expr::Macro(expr) if expr.mac.path.is_ident("format") => {
                if let Some(proc_macro2::TokenTree::Literal(token)) =
                    expr.mac.tokens.clone().into_iter().next()
                    && let Ok(text) = syn::parse_str::<syn::LitStr>(&token.to_string())
                {
                    self.0.push((token.span().start().line, text.value()));
                }
            }
            _ => {}
        }
    }

    fn branch(&mut self, block: &syn::Block) {
        if let Some(Stmt::Expr(expr, None)) = block.stmts.last() {
            self.literal(expr);
        }
    }
}

impl<'ast> Visit<'ast> for ControlLabels {
    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if matches!(
            call.method.to_string().as_str(),
            "label" | "accessibility_label" | "title"
        ) && let Some(label) = call.args.first()
        {
            self.literal(label);
        }
        visit::visit_expr_method_call(self, call);
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let Expr::Path(func) = call.func.as_ref()
            && let Some(segment) = func.path.segments.last()
        {
            let label = match segment.ident.to_string().as_str() {
                "heading" | "button" | "disclosure" | "section" | "settings_link" => {
                    call.args.iter().nth(1)
                }
                "new"
                    if func
                        .path
                        .segments
                        .iter()
                        .any(|segment| segment.ident == "ConfirmSpec") =>
                {
                    if let Some(label) = call.args.first() {
                        self.literal(label);
                    }
                    call.args.last()
                }
                _ => None,
            };
            if let Some(label) = label {
                self.literal(label);
            }
        }
        visit::visit_expr_call(self, call);
    }
}

fn control_words(label: &str) -> Vec<&str> {
    // Product names retain their spelling. Replace by token filtering
    // rather than permitting arbitrary title-case actions around a name.
    tokens(label)
        .filter(|word| {
            !matches!(
                *word,
                "BroScribe"
                    | "Agent"
                    | "Settings"
                    | "System"
                    | "Calendars"
                    | "People"
                    | "Library"
                    | "Transcription"
                    | "Recording"
                    | "Storage"
                    | "Templates"
                    | "Code"
                    | "Claude"
                    | "Microsoft"
                    | "Google"
                    | "Windows"
                    | "Linux"
                    | "Mac"
                    | "Zoom"
                    | "Review"
                    | "Finder"
                    | "File"
                    | "Explorer"
                    | "Permission"
                    | "Apple"
                    | "OpenAI"
                    | "Codex"
                    | "Setup"
                    | "Return"
                    | "Escape"
                    | "Me"
                    | "Others"
                    | "Standard"
                    | "Large"
                    | "Largest"
                    | "Slack"
                    | "Webex"
                    | "Teams"
                    | "Actions"
                    | "Documents"
                    | "Applications"
            ) && !word.chars().all(|c| c.is_uppercase() || c.is_ascii_digit())
        })
        .collect()
}

#[test]
fn in_window_controls_use_sentence_case_plain_glyph_free_labels_and_second_person() {
    let mut findings = Vec::new();
    for (path, source) in interface_sources() {
        let mut labels = ControlLabels::default();
        let shipping = shipping_text(source);
        let live_lines: Vec<_> = shipping
            .lines()
            .map(|line| !line.trim().is_empty())
            .collect();
        let parsed = syn::parse_file(source).unwrap_or_else(|e| panic!("{path}: {e}"));
        labels.visit_file(&parsed);
        for (line, label) in labels.0 {
            if !live_lines
                .get(line.saturating_sub(1))
                .copied()
                .unwrap_or(false)
            {
                continue;
            }
            let plain = label
                .split('}')
                .map(|piece| piece.split('{').next().unwrap_or_default())
                .collect::<Vec<_>>()
                .join(" ");
            let first_person = tokens(&plain).any(|word| {
                matches!(
                    word.to_ascii_lowercase().replace('’', "'").as_str(),
                    "i" | "i'm" | "i've" | "i'd" | "i'll" | "my" | "mine"
                )
            });
            let glyph = plain.contains([
                '✓', '✔', '✕', '×', '☑', '☐', '▸', '▾', '▶', '▼', '←', '→', '➜', '●', '○',
            ]);
            let title_case = control_words(&plain)
                .into_iter()
                .skip(1)
                .any(|word| word.starts_with(char::is_uppercase));
            // The People brief specifies this label as the user's explicit action.
            let requested_first_person =
                path == "views/people/own_voice.rs" && label == "Use my voice from a meeting";
            if (first_person && !requested_first_person) || glyph || title_case {
                findings.push(format!("{path}:{line}: {label} (first person {first_person}, glyph {glyph}, capitalisation {title_case})"));
            }
        }
    }
    assert!(
        findings.is_empty(),
        "Use plain sentence case for in-window controls.\n{}",
        findings.join("\n")
    );
}

fn strip_placeholders(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '{' => {
                if chars.peek() == Some(&'{') {
                    chars.next();
                    out.push('{');
                    continue;
                }
                for inner in chars.by_ref() {
                    if inner == '}' {
                        break;
                    }
                }
                out.push(' ');
            }
            '}' => {
                if chars.peek() == Some(&'}') {
                    chars.next();
                    out.push('}');
                }
            }
            _ => out.push(ch),
        }
    }
    out
}

fn en_us_tokens(words: &str) -> impl Iterator<Item = &str> {
    words
        .split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '\'' | '’' | '-'))
        .filter(|word| !word.is_empty())
}

#[test]
fn catalog_en_us_uses_american_spelling_and_email() {
    let mut findings = Vec::new();
    for entry in ALL_ENTRIES {
        if entry.locale != Locale::EnUs {
            continue;
        }
        let plain = strip_placeholders(entry.text);
        let lower = plain.to_ascii_lowercase();
        let british = en_us_tokens(&lower).find(|word| {
            matches!(
                *word,
                "recognised"
                    | "recognising"
                    | "summarise"
                    | "summarised"
                    | "summarising"
                    | "organisation"
                    | "organisations"
                    | "cancelled"
                    | "cancelling"
                    | "customise"
                    | "customised"
                    | "colour"
                    | "colours"
                    | "colouring"
                    | "behaviour"
                    | "behaviours"
                    | "licence"
                    | "licences"
                    | "e-mail"
                    | "e-mails"
            )
        });
        if let Some(word) = british {
            findings.push(format!(
                "{} ({}): British/retired spelling {word:?}: {:?}",
                entry.key, entry.variant, entry.text
            ));
        }
        if lower.contains("e.g.") {
            findings.push(format!(
                "{} ({}): contains 'e.g.': {:?}",
                entry.key, entry.variant, entry.text
            ));
        }
        if let Some(retired) = retired_words(entry.text) {
            findings.push(format!(
                "{} ({}): retired glossary phrase {retired:?}: {:?}",
                entry.key, entry.variant, entry.text
            ));
        }
    }
    assert!(
        findings.is_empty(),
        "en-US catalog entries must use American spelling, glossary terms, and no e.g.:\n{}",
        findings.join("\n")
    );
}

#[test]
fn catalog_universal_checks_across_all_locales() {
    let mut findings = Vec::new();
    for entry in ALL_ENTRIES {
        let text = entry.text;
        let lower = text.to_ascii_lowercase();
        if text.contains('\u{202f}') {
            findings.push(format!(
                "{:?} {} ({}): contains U+202F narrow NBSP (missing in Manrope); use U+00A0",
                entry.locale, entry.key, entry.variant
            ));
        }
        for bad_arrow in [
            "Settings →",
            "Settings >",
            "Security →",
            "Security >",
            "Configurações →",
            "Configurações >",
            "Paramètres →",
            "Paramètres >",
            "Réglages →",
            "Réglages >",
        ] {
            if text.contains(bad_arrow) {
                findings.push(format!(
                    "{:?} {} ({}): use '›' instead of {bad_arrow:?}",
                    entry.locale, entry.key, entry.variant
                ));
            }
        }
        if lower.contains("e.g.") {
            findings.push(format!(
                "{:?} {} ({}): contains 'e.g.'",
                entry.locale, entry.key, entry.variant
            ));
        }
        if text.contains(' ') {
            let cli = [
                "agents",
                "app",
                "config",
                "daemon",
                "diagnostics",
                "integrations",
                "maintenance",
                "mcp",
                "providers",
                "setup",
                "update",
            ]
            .iter()
            .any(|verb| lower.contains(&format!("broscribe {verb} ")));
            let env_key = text.split_whitespace().any(|w| w.contains("BROSCRIBE_"));
            let file_ext = [".toml", ".json", ".yaml", ".plist", ".exe", ".ndjson"]
                .iter()
                .any(|ext| lower.contains(ext));
            if cli || env_key || file_ext || text.contains('`') {
                findings.push(format!(
                    "{:?} {} ({}): prose contains CLI syntax, env var, or filename: {text:?}",
                    entry.locale, entry.key, entry.variant
                ));
            }
        }
        if text.contains([
            '✓', '✔', '✕', '×', '☑', '☐', '▸', '▾', '▶', '▼', '←', '→', '➜', '●', '○',
        ]) {
            findings.push(format!(
                "{:?} {} ({}): contains forbidden glyph in {text:?}",
                entry.locale, entry.key, entry.variant
            ));
        }
        if text.contains("}%")
            || text.contains("} %")
            || text.contains("(s)")
            || text.contains(" MiB")
            || text.contains(" GiB")
        {
            findings.push(format!(
                "{:?} {} ({}): unformatted unit or '(s)' pattern in {text:?}",
                entry.locale, entry.key, entry.variant
            ));
        }
    }
    assert!(
        findings.is_empty(),
        "Catalog universal copy checks failed:\n{}",
        findings.join("\n")
    );
}

fn fr_high_punctuation_error(text: &str) -> Option<String> {
    let mut cleaned = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(pos) = ["https://", "http://", "file://"]
            .iter()
            .filter_map(|scheme| rest.find(scheme))
            .min()
        {
            cleaned.push_str(&rest[..pos]);
            let after = &rest[pos..];
            let end = after
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '>' | ')'))
                .unwrap_or(after.len());
            cleaned.push('X');
            rest = &after[end..];
        } else {
            cleaned.push_str(rest);
            break;
        }
    }

    let mut masked = String::with_capacity(cleaned.len());
    let mut chars = cleaned.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '{' => {
                if chars.peek() == Some(&'{') {
                    chars.next();
                    masked.push('{');
                    continue;
                }
                for inner in chars.by_ref() {
                    if inner == '}' {
                        break;
                    }
                }
                masked.push('X');
            }
            '}' => {
                if chars.peek() == Some(&'}') {
                    chars.next();
                    masked.push('}');
                }
            }
            _ => masked.push(ch),
        }
    }

    let items: Vec<char> = masked.chars().collect();
    for (idx, &ch) in items.iter().enumerate() {
        let prev = idx.checked_sub(1).map(|i| items[i]);
        let next = items.get(idx + 1).copied();
        if ch == '«' && next != Some('\u{00a0}') {
            return Some(format!("expected U+00A0 after '«', got {next:?}"));
        }
        if matches!(ch, '»' | '?' | '!' | '%' | ';' | ':') {
            if ch == ':'
                && prev.is_some_and(|c| c.is_ascii_digit())
                && next.is_some_and(|c| c.is_ascii_digit())
            {
                continue;
            }
            if prev != Some('\u{00a0}') {
                return Some(format!("expected U+00A0 before {ch:?}, got {prev:?}"));
            }
        }
    }
    None
}

#[test]
fn catalog_fr_fr_uses_nbsp_before_high_punctuation() {
    let mut findings = Vec::new();
    for entry in ALL_ENTRIES {
        if entry.locale != Locale::FrFr {
            continue;
        }
        if let Some(reason) = fr_high_punctuation_error(entry.text) {
            findings.push(format!(
                "{} ({}): {reason} in {:?}",
                entry.key, entry.variant, entry.text
            ));
        }
    }
    assert!(
        findings.is_empty(),
        "fr-FR high punctuation must use U+00A0 NBSP:\n{}",
        findings.join("\n")
    );
}

#[test]
fn french_punctuation_checker_accepts_nbsp_and_rejects_missing_or_ascii_space() {
    assert!(fr_high_punctuation_error("Échéance\u{00a0}: {date}").is_none());
    assert!(fr_high_punctuation_error("«\u{00a0}Bonjour\u{00a0}»").is_none());
    assert!(fr_high_punctuation_error("{pct}\u{00a0}% terminé\u{00a0}!").is_none());
    assert!(fr_high_punctuation_error("Voir https://example.org/a?x=1").is_none());
    assert!(fr_high_punctuation_error("À 14:00").is_none());

    assert!(fr_high_punctuation_error("Échéance : {date}").is_some());
    assert!(fr_high_punctuation_error("Échéance: {date}").is_some());
    assert!(fr_high_punctuation_error("Échéance\u{202f}: {date}").is_some());
    assert!(fr_high_punctuation_error("{pct} %").is_some());
    assert!(fr_high_punctuation_error("« Bonjour »").is_some());
    assert!(fr_high_punctuation_error("Bonjour ?").is_some());
}

enum LocalizedScope {
    #[allow(dead_code)]
    WholeFile(&'static str),
    #[allow(dead_code)]
    Items(&'static str, &'static [&'static str]),
}

/// Sources governed by the default-deny UI string AST gate.
/// Populated as views migrate in P0-3+.
const LOCALIZED_SOURCES: &[LocalizedScope] = &[];

#[test]
fn no_hardcoded_ui_strings_in_localized_views() {
    let sources: Vec<(String, String)> = interface_sources()
        .iter()
        .map(|(path, src)| (path.clone(), shipping_text(src)))
        .collect();
    let findings = check_localized_scopes(&sources, LOCALIZED_SOURCES);
    assert!(
        findings.is_empty(),
        "Hardcoded UI strings or unresolved items in localized sources:\n{}",
        findings.join("\n")
    );
}

#[test]
fn localized_ast_gate_catches_hardcoded_text_and_allows_ids_and_keys() {
    let sources = vec![(
        "views/example.rs".to_owned(),
        r#"
        struct DemoView { saving: std::collections::HashSet<&'static str> }
        impl DemoView {
            fn render_general(&self, cx: &mut App) {
                let id_ok = button("demo-btn", i18n::t(Key::CommonCancel, cx))
                    .id("demo-btn-wrap")
                    .aria_id("demo-aria")
                    .debug_selector("demo-debug")
                    .key_context("DemoContext")
                    .set_value("app-language");
                let _sw = switch_setting(
                    "sw-title",
                    "sw-state",
                    i18n::t(Key::CommonClose, cx),
                    ("sw-note", i18n::t(Key::FormatToday, cx)),
                );
                let _fmt = i18n::fmt(
                    Key::SettingsAppLanguageSystem,
                    &[("language", Locale::PtBr.autonym())],
                    cx,
                );
                let _sep = format!("{} · {}", 1, 2);
                let _sep_named = format!("{a} · {b}");
                let _app = ("BroScribe", " - BroScribe", " — BroScribe", "Window", "");
                let _env = (std::env::var("HOME"), std::path::Path::new("locales").join("en"));
                let _saving = self.saving.contains("app-language");
                let _picker = Switch::new("sw-ctl");
                let _pk = Picker::new("pk-ctl");
            }
            fn shortcuts() -> Vec<Shortcut> {
                let main = Some("BroScribeMain");
                let mut out = Vec::new();
                macro_rules! group {
                    ($group:expr; $(($label:expr, $action:expr, $keys:expr, $ctx:expr)),* $(,)?) => {};
                }
                group!(Key::CommonClose;
                    (Key::CommonCancel, Dummy, Some("ctrl-k"), main),
                );
                out.push(Shortcut {
                    group: Key::CommonClose,
                    label: Key::CommonCancel,
                    keys: "cmd-w",
                    action: Box::new(Dummy),
                    context: Some("BroScribeMain"),
                });
                out
            }
            fn render_bad(&self, cx: &mut App) {
                let _bad_btn = button("ok-id", "Hardcoded button");
                let _bad_fmt = format!("Hardcoded {} message", 1);
                let _bad_i18n_val = i18n::fmt(Key::SettingsAppLanguageSystem, &[("language", "Hardcoded arg")], cx);
                let _bad_sw = switch_setting("ok-1", "ok-2", "Hardcoded switch", ("ok-note", "Hardcoded note"));
                let _bad_macro = some_unknown_macro!("Hardcoded in unknown macro");
            }
            fn render_bad_shortcuts() {
                group!("Hardcoded group";
                    ("Hardcoded shortcut", Dummy, Some("cmd-1"), Some("BroScribeMain")),
                );
            }
        }
        "#
        .to_owned(),
    )];

    let clean = check_localized_scopes(
        &sources,
        &[LocalizedScope::Items(
            "views/example.rs",
            &["DemoView::render_general", "DemoView::shortcuts"],
        )],
    );
    assert!(
        clean.is_empty(),
        "expected allowlisted scope to pass: {clean:?}"
    );

    let bad = check_localized_scopes(
        &sources,
        &[LocalizedScope::Items(
            "views/example.rs",
            &["DemoView::render_bad", "DemoView::render_bad_shortcuts"],
        )],
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded button")),
        "missing button label finding: {bad:?}"
    );
    assert!(
        bad.iter()
            .any(|f| f.contains("hardcoded format! template") && f.contains("Hardcoded")),
        "missing format! finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded arg")),
        "missing fmt arg value finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded switch")),
        "missing switch label finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded note")),
        "missing switch note text finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded in unknown macro")),
        "missing unknown macro finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded group")),
        "missing group! heading finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded shortcut")),
        "missing group! shortcut label finding: {bad:?}"
    );

    let unresolved = check_localized_scopes(
        &sources,
        &[LocalizedScope::Items(
            "views/example.rs",
            &["DemoView::nonexistent_fn"],
        )],
    );
    assert!(
        unresolved
            .iter()
            .any(|f| f.contains("unresolved localized item")),
        "missing unresolved item finding: {unresolved:?}"
    );

    let whole = check_localized_scopes(&sources, &[LocalizedScope::WholeFile("views/example.rs")]);
    assert!(
        whole.iter().any(|f| f.contains("Hardcoded button")),
        "expected WholeFile scan to catch hardcoded UI strings: {whole:?}"
    );
}

fn check_localized_scopes(sources: &[(String, String)], scopes: &[LocalizedScope]) -> Vec<String> {
    let mut findings = Vec::new();
    for scope in scopes {
        match scope {
            LocalizedScope::WholeFile(path) => {
                let Some((_, shipping)) = sources.iter().find(|(p, _)| p == path) else {
                    findings.push(format!("{path}: localized source file not found"));
                    continue;
                };
                match syn::parse_file(shipping) {
                    Ok(file) => {
                        let mut visitor = HardcodedUiVisitor::new(path, &mut findings);
                        visitor.visit_file(&file);
                    }
                    Err(err) => findings.push(format!("{path}: failed to parse Rust AST: {err}")),
                }
            }
            LocalizedScope::Items(path, item_names) => {
                let Some((_, shipping)) = sources.iter().find(|(p, _)| p == path) else {
                    findings.push(format!("{path}: localized source file not found"));
                    continue;
                };
                let Ok(file) = syn::parse_file(shipping) else {
                    findings.push(format!("{path}: failed to parse Rust AST"));
                    continue;
                };
                let mut visitor = HardcodedUiVisitor::new(path, &mut findings);
                for name in *item_names {
                    let matched = visit_named_items(&file.items, name, &mut visitor);
                    if matched == 0 {
                        visitor
                            .findings
                            .push(format!("{path}: unresolved localized item {name:?}"));
                    }
                }
            }
        }
    }
    findings
}

fn type_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Path(p) => p.path.segments.last().map(|s| s.ident.to_string()),
        Type::Reference(r) => type_name(&r.elem),
        _ => None,
    }
}

fn visit_named_items(items: &[Item], target: &str, visitor: &mut HardcodedUiVisitor<'_>) -> usize {
    let mut matched = 0;
    for item in items {
        match item {
            Item::Fn(func) if func.sig.ident == target => {
                matched += 1;
                visitor.visit_item_fn(func);
            }
            Item::Const(c) if c.ident == target => {
                matched += 1;
                visitor.visit_item_const(c);
            }
            Item::Static(s) if s.ident == target => {
                matched += 1;
                visitor.visit_item_static(s);
            }
            Item::Impl(imp) => {
                let owner = type_name(&imp.self_ty);
                for impl_item in &imp.items {
                    match impl_item {
                        syn::ImplItem::Fn(method) => {
                            let method_name = method.sig.ident.to_string();
                            let qualified = owner.as_deref().map(|o| format!("{o}::{method_name}"));
                            if method_name == target || qualified.as_deref() == Some(target) {
                                matched += 1;
                                let was_shortcuts = visitor.in_shortcuts_fn;
                                visitor.in_shortcuts_fn = method_name == "shortcuts";
                                visitor.visit_impl_item_fn(method);
                                visitor.in_shortcuts_fn = was_shortcuts;
                            }
                        }
                        syn::ImplItem::Const(c) => {
                            let cname = c.ident.to_string();
                            let qualified = owner.as_deref().map(|o| format!("{o}::{cname}"));
                            if cname == target || qualified.as_deref() == Some(target) {
                                matched += 1;
                                visitor.visit_impl_item_const(c);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    matched += visit_named_items(inner, target, visitor);
                }
            }
            _ => {}
        }
    }
    matched
}

struct HardcodedUiVisitor<'a> {
    path: &'a str,
    findings: &'a mut Vec<String>,
    in_shortcuts_fn: bool,
}

impl<'a> HardcodedUiVisitor<'a> {
    fn new(path: &'a str, findings: &'a mut Vec<String>) -> Self {
        Self {
            path,
            findings,
            in_shortcuts_fn: false,
        }
    }

    fn flag_literal(&mut self, line: usize, value: &str, kind: &str) {
        self.findings
            .push(format!("{}:{line}: {kind}: {:?}", self.path, value));
    }

    fn is_always_allowed_literal(value: &str) -> bool {
        matches!(
            value,
            "BroScribe" | " - BroScribe" | " — BroScribe" | "Window"
        ) || !value.chars().any(char::is_alphabetic)
    }

    fn check_literal_str(&mut self, line: usize, value: &str, kind: &str) {
        if !Self::is_always_allowed_literal(value) {
            self.flag_literal(line, value, kind);
        }
    }

    fn visit_allowlisted_string_expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Lit(lit) if matches!(lit.lit, Lit::Str(_)) => {}
            Expr::Reference(r) => self.visit_allowlisted_string_expr(&r.expr),
            Expr::Paren(p) => self.visit_allowlisted_string_expr(&p.expr),
            Expr::MethodCall(call)
                if matches!(
                    call.method.to_string().as_str(),
                    "into" | "to_owned" | "as_str" | "clone" | "to_string"
                ) && call.args.is_empty() =>
            {
                self.visit_allowlisted_string_expr(&call.receiver);
            }
            Expr::Call(call)
                if path_last(&call.func).as_deref() == Some("Some") && call.args.len() == 1 =>
            {
                self.visit_allowlisted_string_expr(&call.args[0]);
            }
            Expr::If(if_expr) => {
                self.visit_expr(&if_expr.cond);
                self.visit_allowlisted_block(&if_expr.then_branch);
                if let Some((_, else_expr)) = &if_expr.else_branch {
                    self.visit_allowlisted_string_expr(else_expr);
                }
            }
            Expr::Match(m) => {
                self.visit_expr(&m.expr);
                for arm in &m.arms {
                    self.visit_allowlisted_string_expr(&arm.body);
                }
            }
            Expr::Block(b) => self.visit_allowlisted_block(&b.block),
            Expr::Macro(mac) if mac.mac.path.is_ident("format") => {
                if let Ok(args) = mac
                    .mac
                    .parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated)
                {
                    for (idx, arg) in args.iter().enumerate() {
                        if idx == 0 {
                            continue;
                        }
                        self.visit_expr(arg);
                    }
                }
            }
            _ => self.visit_expr(expr),
        }
    }

    fn visit_allowlisted_block(&mut self, block: &syn::Block) {
        for (idx, stmt) in block.stmts.iter().enumerate() {
            if idx + 1 == block.stmts.len()
                && let Stmt::Expr(expr, None) = stmt
            {
                self.visit_allowlisted_string_expr(expr);
            } else {
                self.visit_stmt(stmt);
            }
        }
    }

    fn visit_i18n_fmt_args(&mut self, expr: &Expr) {
        match expr {
            Expr::Reference(r) => self.visit_i18n_fmt_args(&r.expr),
            Expr::Array(arr) => {
                for elem in &arr.elems {
                    if let Expr::Tuple(pair) = elem
                        && pair.elems.len() == 2
                    {
                        self.visit_allowlisted_string_expr(&pair.elems[0]);
                        self.visit_expr(&pair.elems[1]);
                    } else {
                        self.visit_expr(elem);
                    }
                }
            }
            _ => self.visit_expr(expr),
        }
    }

    fn visit_macro(&mut self, mac: &Macro) {
        let last = mac.path.segments.last().map(|s| s.ident.to_string());
        let first = mac.path.segments.first().map(|s| s.ident.to_string());
        if matches!(first.as_deref(), Some("tracing" | "log"))
            || matches!(
                last.as_deref(),
                Some(
                    "debug"
                        | "info"
                        | "warn"
                        | "error"
                        | "trace"
                        | "assert"
                        | "assert_eq"
                        | "assert_ne"
                        | "debug_assert"
                        | "debug_assert_eq"
                        | "debug_assert_ne"
                        | "panic"
                        | "unreachable"
                        | "todo"
                        | "unimplemented"
                        | "include_str"
                        | "include_bytes"
                        | "env"
                        | "option_env"
                        | "concat"
                        | "cfg"
                        | "matches"
                        | "stringify"
                        | "macro_rules"
                )
            )
        {
            return;
        }

        match last.as_deref() {
            Some("format" | "vec" | "write" | "writeln") => {
                if let Ok(args) =
                    mac.parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated)
                {
                    let is_format = last.as_deref() == Some("format");
                    for (idx, arg) in args.iter().enumerate() {
                        if is_format
                            && idx == 0
                            && let Expr::Lit(lit) = arg
                            && let Lit::Str(s) = &lit.lit
                        {
                            let outside = strip_placeholders(&s.value());
                            self.check_literal_str(
                                s.span().start().line,
                                &outside,
                                "hardcoded format! template",
                            );
                            continue;
                        }
                        self.visit_expr(arg);
                    }
                    return;
                }
            }
            Some("group") if self.visit_keymap_group_macro(mac) => {
                return;
            }
            _ => {}
        }

        self.flag_token_stream_strings(
            &mac.tokens,
            &format!(
                "hardcoded string in macro `{}`!",
                last.as_deref().unwrap_or("unknown")
            ),
        );
    }

    fn visit_keymap_group_macro(&mut self, mac: &Macro) -> bool {
        let Ok((group_expr, entries)) = mac.parse_body_with(|input: syn::parse::ParseStream| {
            let group_expr: Expr = input.parse()?;
            let _: Token![;] = input.parse()?;
            let entries = Punctuated::<Expr, Token![,]>::parse_terminated(input)?;
            Ok((group_expr, entries))
        }) else {
            return false;
        };

        self.visit_expr(&group_expr);
        for entry in &entries {
            if let Expr::Tuple(tuple) = entry
                && tuple.elems.len() == 4
            {
                self.visit_expr(&tuple.elems[0]);
                self.visit_expr(&tuple.elems[1]);
                self.visit_allowlisted_string_expr(&tuple.elems[2]);
                self.visit_allowlisted_string_expr(&tuple.elems[3]);
                continue;
            }
            self.visit_expr(entry);
        }
        true
    }

    fn flag_token_stream_strings(&mut self, stream: &proc_macro2::TokenStream, kind: &str) {
        for tt in stream.clone() {
            match tt {
                TokenTree::Group(g) => self.flag_token_stream_strings(&g.stream(), kind),
                TokenTree::Literal(lit) => {
                    if let Ok(s) = syn::parse_str::<syn::LitStr>(&lit.to_string()) {
                        self.check_literal_str(lit.span().start().line, &s.value(), kind);
                    }
                }
                _ => {}
            }
        }
    }
}

fn path_last(expr: &Expr) -> Option<String> {
    if let Expr::Path(p) = expr {
        p.path.segments.last().map(|s| s.ident.to_string())
    } else {
        None
    }
}

fn path_tail_two(expr: &Expr) -> Option<String> {
    let Expr::Path(p) = expr else {
        return None;
    };
    let segs: Vec<String> = p
        .path
        .segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect();
    match segs.as_slice() {
        [.., a, b] => Some(format!("{a}::{b}")),
        [a] => Some(a.clone()),
        _ => None,
    }
}

fn receiver_looks_like_saving(expr: &Expr) -> bool {
    match expr {
        Expr::Field(f) => matches!(&f.member, syn::Member::Named(id) if id == "saving"),
        Expr::Path(p) => p.path.segments.last().is_some_and(|s| s.ident == "saving"),
        Expr::Reference(r) => receiver_looks_like_saving(&r.expr),
        _ => false,
    }
}

fn pat_ident_name(pat: &Pat) -> Option<String> {
    match pat {
        Pat::Ident(id) => Some(id.ident.to_string()),
        Pat::Type(t) => pat_ident_name(&t.pat),
        _ => None,
    }
}

impl<'ast> Visit<'ast> for HardcodedUiVisitor<'_> {
    fn visit_attribute(&mut self, _: &'ast syn::Attribute) {}

    fn visit_abi(&mut self, _: &'ast syn::Abi) {}

    fn visit_item_fn(&mut self, func: &'ast syn::ItemFn) {
        let prev = self.in_shortcuts_fn;
        if func.sig.ident == "shortcuts" {
            self.in_shortcuts_fn = true;
        }
        visit::visit_item_fn(self, func);
        self.in_shortcuts_fn = prev;
    }

    fn visit_item_macro(&mut self, mac: &'ast syn::ItemMacro) {
        if mac.mac.path.is_ident("macro_rules") {
            return;
        }
        self.visit_macro(&mac.mac);
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        if self.in_shortcuts_fn
            && let Some(ident) = pat_ident_name(&local.pat)
            && matches!(
                ident.as_str(),
                "main" | "outside_input" | "playback" | "delete_meeting"
            )
            && let Some(init) = &local.init
        {
            self.visit_allowlisted_string_expr(&init.expr);
            return;
        }
        visit::visit_local(self, local);
    }

    fn visit_expr_struct(&mut self, st: &'ast syn::ExprStruct) {
        let is_shortcut = st
            .path
            .segments
            .last()
            .is_some_and(|s| s.ident == "Shortcut");
        for field in &st.fields {
            if is_shortcut
                && matches!(
                    &field.member,
                    syn::Member::Named(id) if id == "keys" || id == "context"
                )
            {
                self.visit_allowlisted_string_expr(&field.expr);
            } else {
                self.visit_expr(&field.expr);
            }
        }
        if let Some(rest) = &st.rest {
            self.visit_expr(rest);
        }
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        self.visit_expr(&call.receiver);
        let method = call.method.to_string();
        let allow_arg0 = matches!(
            method.as_str(),
            "id" | "aria_id"
                | "debug_selector"
                | "key_context"
                | "set_value"
                | "apply_setting"
                | "setting_notice"
                | "save_control"
                | "arg"
                | "args"
                | "env"
                | "join"
        ) || (matches!(method.as_str(), "contains" | "insert" | "remove")
            && receiver_looks_like_saving(&call.receiver));
        let allow_arg1 = method == "binding_for";

        for (idx, arg) in call.args.iter().enumerate() {
            if (idx == 0 && allow_arg0) || (idx == 1 && allow_arg1) {
                self.visit_allowlisted_string_expr(arg);
            } else {
                self.visit_expr(arg);
            }
        }
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        self.visit_expr(&call.func);
        let last = path_last(&call.func);
        let tail = path_tail_two(&call.func);

        if last.as_deref() == Some("switch_setting") {
            for (idx, arg) in call.args.iter().enumerate() {
                if idx == 0 || idx == 1 {
                    self.visit_allowlisted_string_expr(arg);
                } else if idx == 3
                    && let Expr::Tuple(tuple) = arg
                    && tuple.elems.len() >= 2
                {
                    self.visit_allowlisted_string_expr(&tuple.elems[0]);
                    for elem in tuple.elems.iter().skip(1) {
                        self.visit_expr(elem);
                    }
                } else {
                    self.visit_expr(arg);
                }
            }
            return;
        }

        if let Some(slice_idx) = match last.as_deref() {
            Some("fmt") => Some(1usize),
            Some("fmt_in" | "fmt_plural") => Some(2usize),
            Some("fmt_plural_in") => Some(3usize),
            _ => None,
        } {
            for (idx, arg) in call.args.iter().enumerate() {
                if idx == slice_idx {
                    self.visit_i18n_fmt_args(arg);
                } else {
                    self.visit_expr(arg);
                }
            }
            return;
        }

        let allow_idx = |idx: usize| -> bool {
            if tail.as_deref() == Some("KeyBinding::new") {
                return idx == 0 || idx == 2;
            }
            if matches!(last.as_deref(), Some("binding_for_action" | "binding_for")) {
                return idx == 1;
            }
            idx == 0
                && (matches!(
                    last.as_deref(),
                    Some(
                        "button"
                            | "heading"
                            | "section"
                            | "disclosure"
                            | "settings_link"
                            | "text_line"
                            | "text_region"
                            | "scroll_text_body"
                            | "banner"
                            | "confirm_dialog"
                            | "apply_setting"
                            | "setting_notice"
                            | "save_control"
                            | "var"
                            | "var_os"
                    )
                ) || matches!(
                    tail.as_deref(),
                    Some(
                        "Switch::new"
                            | "Picker::new"
                            | "Command::new"
                            | "Path::new"
                            | "Keystroke::parse"
                    )
                ))
        };

        for (idx, arg) in call.args.iter().enumerate() {
            if allow_idx(idx) {
                self.visit_allowlisted_string_expr(arg);
            } else {
                self.visit_expr(arg);
            }
        }
    }

    fn visit_expr_macro(&mut self, expr_mac: &'ast syn::ExprMacro) {
        self.visit_macro(&expr_mac.mac);
    }

    fn visit_stmt_macro(&mut self, stmt_mac: &'ast syn::StmtMacro) {
        self.visit_macro(&stmt_mac.mac);
    }

    fn visit_lit_str(&mut self, s: &'ast syn::LitStr) {
        self.check_literal_str(s.span().start().line, &s.value(), "hardcoded UI string");
    }
}
