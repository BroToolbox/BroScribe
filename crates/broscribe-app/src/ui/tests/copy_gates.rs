use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::{copy_shipping_literals, interface_sources, retired_words, shipping_text};
use crate::i18n::{ALL_ENTRIES, Locale};
use crate::ui::scroll_regions::test_only;
use proc_macro2::TokenTree;
use sha2::{Digest, Sha256};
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
                ("launch.rs", "broscribe maintenance disable")
                | ("views/settings/update.rs", "broscribe update settings set --spec-stdin")
                | ("views/settings/integrations.rs", "broscribe integrations setup google --client-secret-stdin")
                // A Rust compiler note.
                | ("jobs.rs", "await `finished` when cleanup must wait for the reaping")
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

fn is_british_spelling(word: &str) -> bool {
    matches!(
        word,
        "recognise"
            | "recognised"
            | "recognising"
            | "summarise"
            | "summarised"
            | "summarising"
            | "organisation"
            | "organisations"
            | "organise"
            | "organised"
            | "organising"
            | "authorise"
            | "authorised"
            | "authorising"
            | "optimise"
            | "optimised"
            | "optimising"
            | "realise"
            | "realised"
            | "realising"
            | "cancelled"
            | "cancelling"
            | "customise"
            | "customised"
            | "customising"
            | "colour"
            | "colours"
            | "colouring"
            | "behaviour"
            | "behaviours"
            | "centre"
            | "centres"
            | "centred"
            | "favour"
            | "favours"
            | "favoured"
            | "favourite"
            | "favourites"
            | "analyse"
            | "analysed"
            | "analysing"
            | "catalogue"
            | "catalogues"
            | "dialogue"
            | "dialogues"
            | "grey"
            | "labelled"
            | "labelling"
            | "synchronise"
            | "synchronised"
            | "synchronising"
            | "minimise"
            | "minimised"
            | "minimising"
            | "maximise"
            | "maximised"
            | "maximising"
            | "licence"
            | "licences"
    )
}

fn find_non_us_word(text: &str) -> Option<&str> {
    for token in text
        .split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '-'))
        .filter(|word| !word.is_empty())
    {
        if matches!(token, "e-mail" | "e-mails") {
            return Some(token);
        }
        if let Some(british) = token
            .split('-')
            .find(|part| !part.is_empty() && is_british_spelling(part))
        {
            return Some(british);
        }
    }
    None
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
        if let Some(word) = find_non_us_word(&lower) {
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
fn en_us_spelling_gate_catches_hyphenated_possessive_and_british_forms() {
    for bad in [
        "colour-coded",
        "colour's",
        "grey-blue",
        "e-mail",
        "recognise",
        "organise",
        "authorise",
        "optimise",
        "realise",
    ] {
        assert!(
            find_non_us_word(bad).is_some(),
            "expected non-US spelling {bad:?} to be flagged"
        );
    }
    for ok in ["color-coded", "email", "organized", "gray"] {
        assert_eq!(find_non_us_word(ok), None, "unexpected match for {ok:?}");
    }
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
const LOCALIZED_SOURCES: &[LocalizedScope] = &[
    LocalizedScope::WholeFile("views/mod.rs"),
    LocalizedScope::WholeFile("views/setup/mod.rs"),
    LocalizedScope::WholeFile("views/setup/render/access.rs"),
    LocalizedScope::WholeFile("views/setup/render/chrome.rs"),
    LocalizedScope::WholeFile("views/setup/render/landing.rs"),
    LocalizedScope::WholeFile("views/setup/render/mod.rs"),
    LocalizedScope::WholeFile("views/setup/render/models.rs"),
    LocalizedScope::WholeFile("views/setup/render/recommended.rs"),
    LocalizedScope::WholeFile("views/setup/render/step.rs"),
    LocalizedScope::WholeFile("views/setup/render/voice.rs"),
    LocalizedScope::WholeFile("views/setup/window.rs"),
    LocalizedScope::WholeFile("model_catalog.rs"),
    LocalizedScope::WholeFile("ui/keymap.rs"),
    LocalizedScope::WholeFile("ui/preferred_languages.rs"),
    LocalizedScope::WholeFile("ui/sidebar.rs"),
    LocalizedScope::WholeFile("views/interim.rs"),
    LocalizedScope::WholeFile("views/people/editor.rs"),
    LocalizedScope::WholeFile("views/people/mod.rs"),
    LocalizedScope::WholeFile("views/people/own_voice.rs"),
    LocalizedScope::WholeFile("views/people/render.rs"),
    LocalizedScope::WholeFile("views/people/sections.rs"),
    LocalizedScope::WholeFile("ui/kit.rs"),
    LocalizedScope::WholeFile("ui/kit/date_field.rs"),
    LocalizedScope::WholeFile("ui/kit/focus_scroll.rs"),
    LocalizedScope::WholeFile("ui/kit/layers.rs"),
    LocalizedScope::WholeFile("ui/kit/list_tab.rs"),
    LocalizedScope::WholeFile("ui/kit/menu.rs"),
    LocalizedScope::WholeFile("ui/kit/people.rs"),
    LocalizedScope::WholeFile("ui/select.rs"),
    LocalizedScope::WholeFile("views/import_sheet/render.rs"),
    LocalizedScope::WholeFile("views/import_sheet/flow.rs"),
    LocalizedScope::WholeFile("views/import_sheet.rs"),
    LocalizedScope::WholeFile("views/import_sheet/transcript.rs"),
    LocalizedScope::WholeFile("views/settings/about_page.rs"),
    LocalizedScope::WholeFile("views/settings/agents.rs"),
    LocalizedScope::WholeFile("views/settings/integrations.rs"),
    LocalizedScope::WholeFile("views/settings/calendars.rs"),
    LocalizedScope::WholeFile("views/settings/general.rs"),
    LocalizedScope::WholeFile("views/settings/notifications.rs"),
    LocalizedScope::WholeFile("views/settings/privacy.rs"),
    LocalizedScope::WholeFile("views/settings/recording.rs"),
    LocalizedScope::WholeFile("views/settings/speaker_grouping.rs"),
    LocalizedScope::WholeFile("views/settings/speech_and_voices.rs"),
    LocalizedScope::WholeFile("views/settings/speech_models.rs"),
    LocalizedScope::WholeFile("views/settings/storage.rs"),
    LocalizedScope::WholeFile("views/settings/summaries.rs"),
    LocalizedScope::WholeFile("views/settings/window.rs"),
    LocalizedScope::WholeFile("ui/record_control.rs"),
    LocalizedScope::Items(
        "daemon.rs",
        &["StartRefusal::cause_in", "StartRefusal::words_in"],
    ),
    LocalizedScope::Items(
        "ui/chrome.rs",
        &["framed", "framed_panel", "WindowBar::render", "control"],
    ),
    LocalizedScope::Items(
        "ui/windows.rs",
        &[
            "title_for",
            "title",
            "maintenance_title_in",
            "QuitPromptKind::build_spec",
            "quit_dialog",
        ],
    ),
    LocalizedScope::WholeFile("generation.rs"),
    LocalizedScope::WholeFile("notify/words.rs"),
    LocalizedScope::WholeFile("notify.rs"),
    LocalizedScope::Items(
        "launch.rs",
        &[
            "StartupFailure::title_in",
            "StartupFailure::detail_in",
            "StartupFailure::location_kind_in",
            "StartupFailure::support_report_in",
            "StartupFailure::guidance_in",
            "AgentRecovery::label_in",
            "AgentStartStatus::message_in",
            "start_failure_in",
        ],
    ),
    LocalizedScope::WholeFile("state.rs"),
    LocalizedScope::WholeFile("views/generate.rs"),
    LocalizedScope::WholeFile("views/meeting/mod.rs"),
    LocalizedScope::WholeFile("views/meeting/history.rs"),
    LocalizedScope::WholeFile("views/meeting/saved_transcript.rs"),
    LocalizedScope::WholeFile("views/meeting/speakers.rs"),
    LocalizedScope::WholeFile("views/settings/render.rs"),
    LocalizedScope::WholeFile("views/settings/speaker_naming.rs"),
    LocalizedScope::WholeFile("views/settings/render_maintenance.rs"),
    LocalizedScope::WholeFile("views/settings/maintenance.rs"),
    LocalizedScope::WholeFile("views/settings/uninstall.rs"),
    LocalizedScope::WholeFile("views/settings/update.rs"),
    LocalizedScope::Items(
        "entry.rs",
        &[
            "Shell::menu_refused",
            "already_running",
            "maintenance_started",
            "startup_failed",
        ],
    ),
    LocalizedScope::Items(
        "menu.rs",
        &[
            "install",
            "DockRecording::items",
            "install_dock_menu",
            "StatusPresentation::new",
            "sync_taskbar",
            "unavailable_command",
            "SelectionTarget::retired_reason",
            "apply_context_selection",
            "apply_window_selection",
            "UpdateMenu::label_in",
            "controls_label",
            "pause_label",
            "agent_label",
            "recording_menu",
            "status_look_in",
            "toolbar_menu",
            "popup_entries",
            "unavailable_reason",
            "show_shortcut_dialog",
            "meeting_shortcut_rows",
            "shortcut_rows",
            "show_menu_refusal",
            "command_menus",
            "update_label",
            "install_app_menu",
        ],
    ),
    LocalizedScope::Items(
        "ui.rs",
        &[
            "fixed_window_options",
            "sync_window_title",
            "TrayNoticeKind::key",
            "CommandNotice::render_texts",
            "MainWindow::new",
            "MainWindow::open_main_menu",
            "MainWindow::identify_toolbar",
            "MainWindow::sync_route",
            "MainWindow::window_title_text",
            "MainWindow::history_destination",
            "MainWindow::toolbar_title",
            "MainWindow::search_field",
            "MainWindow::main_menu_control",
            "MainWindow::toolbar",
            "MainWindow::app_banners",
            "MainWindow::history_button",
            "MainWindow::processing_notice",
            "MainWindow::render",
            "history_destination_in",
            "StartupErrorView::render",
            "MaintenanceView::render",
            "already_running_text_in",
            "AlreadyRunningView::render",
            "open_startup_window",
            "open_already_running_window",
            "open_startup_error_window",
            "open_maintenance_window",
            "main_window_options",
        ],
    ),
    LocalizedScope::WholeFile("views/settings/mod.rs"),
    LocalizedScope::WholeFile("views/settings/providers.rs"),
    LocalizedScope::WholeFile("views/settings/templates.rs"),
    LocalizedScope::WholeFile("views/about.rs"),
    LocalizedScope::WholeFile("views/search/mod.rs"),
    LocalizedScope::WholeFile("views/search/read.rs"),
    LocalizedScope::WholeFile("views/search/render.rs"),
    LocalizedScope::WholeFile("views/search/shell.rs"),
    LocalizedScope::WholeFile("views/template_catalog.rs"),
    LocalizedScope::WholeFile("views/meeting/templates.rs"),
    LocalizedScope::WholeFile("views/library/mod.rs"),
    LocalizedScope::WholeFile("views/library/pages.rs"),
    LocalizedScope::WholeFile("views/library/render.rs"),
    LocalizedScope::WholeFile("views/delete_meeting.rs"),
    LocalizedScope::WholeFile("views/export.rs"),
    LocalizedScope::WholeFile("views/removal_result.rs"),
    LocalizedScope::WholeFile("views/actions/render.rs"),
    LocalizedScope::WholeFile("views/actions/mod.rs"),
    LocalizedScope::WholeFile("views/actions/editor.rs"),
    LocalizedScope::WholeFile("views/actions/filter_picker.rs"),
    LocalizedScope::WholeFile("views/actions/data.rs"),
    LocalizedScope::WholeFile("views/meeting/recording_actions.rs"),
    LocalizedScope::WholeFile("views/meeting/header.rs"),
    LocalizedScope::WholeFile("views/meeting/overview.rs"),
    LocalizedScope::WholeFile("views/meeting/about.rs"),
    LocalizedScope::WholeFile("views/meeting/render.rs"),
    LocalizedScope::WholeFile("ui/kit/surfaces.rs"),
    LocalizedScope::WholeFile("views/today/data.rs"),
    LocalizedScope::WholeFile("views/today/mod.rs"),
    LocalizedScope::WholeFile("views/today/render.rs"),
    LocalizedScope::WholeFile("views/today/render/next.rs"),
    LocalizedScope::WholeFile("views/today/render/now.rs"),
    LocalizedScope::WholeFile("views/today/render/library.rs"),
    LocalizedScope::WholeFile("views/person_picker.rs"),
    LocalizedScope::Items(
        "views/speaker_review.rs",
        &[
            "playback_status_line",
            "sample_position",
            "sample_label",
            "sample_line_text",
            "sample_aria",
            "sample_number_in",
            "SampleControls::clip_caption",
        ],
    ),
    LocalizedScope::WholeFile("learning.rs"),
    LocalizedScope::WholeFile("views/review/focus.rs"),
    LocalizedScope::WholeFile("views/review/focus/decisions.rs"),
    LocalizedScope::WholeFile("views/review/focus/render.rs"),
    LocalizedScope::WholeFile("views/review/focus/waveform.rs"),
    LocalizedScope::WholeFile("views/review/identity.rs"),
    LocalizedScope::WholeFile("views/review/identity/render.rs"),
    LocalizedScope::WholeFile("views/review/identity_checks.rs"),
    LocalizedScope::WholeFile("views/review/identity_checks/render.rs"),
    LocalizedScope::WholeFile("views/review/live_conflicts.rs"),
    LocalizedScope::WholeFile("views/review/mod.rs"),
    LocalizedScope::WholeFile("views/review/render.rs"),
    LocalizedScope::WholeFile("views/review/render/list.rs"),
    LocalizedScope::WholeFile("views/review/render/row.rs"),
    LocalizedScope::WholeFile("views/review/short_reviews.rs"),
    LocalizedScope::WholeFile("views/review/short_reviews/render.rs"),
    LocalizedScope::WholeFile("ui/naming_popover.rs"),
    LocalizedScope::WholeFile("views/panel/mod.rs"),
    LocalizedScope::WholeFile("views/panel/view.rs"),
    LocalizedScope::WholeFile("views/panel/view/render.rs"),
    LocalizedScope::WholeFile("views/panel/dock.rs"),
    LocalizedScope::WholeFile("views/panel/dock_view.rs"),
    LocalizedScope::WholeFile("views/activity/render.rs"),
    LocalizedScope::WholeFile("jobs/activity.rs"),
    LocalizedScope::WholeFile("views/activity/cleanup.rs"),
    LocalizedScope::WholeFile("views/activity/mod.rs"),
    LocalizedScope::WholeFile("views/activity/actions.rs"),
    LocalizedScope::WholeFile("views/activity/model.rs"),
    LocalizedScope::WholeFile("views/activity/receipts.rs"),
];

#[test]
fn no_hardcoded_ui_strings_in_localized_views() {
    let findings = check_localized_scopes(interface_sources(), LOCALIZED_SOURCES);
    assert!(
        findings.is_empty(),
        "Hardcoded UI strings or unresolved items in localized sources:\n{}",
        findings.join("\n")
    );
}

/// Agent notices keep an English fallback for older clients. Every current
/// producer must also supply the operands needed by localized clients.
#[test]
fn agent_notices_include_display_data() {
    #[derive(Default)]
    struct Notices(usize);
    impl<'ast> Visit<'ast> for Notices {
        fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
            if !test_only(&item.attrs) {
                visit::visit_item_mod(self, item);
            }
        }
        fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
            if !test_only(&item.attrs) {
                visit::visit_item_fn(self, item);
            }
        }
        fn visit_expr_struct(&mut self, request: &'ast syn::ExprStruct) {
            if request
                .path
                .segments
                .last()
                .is_some_and(|s| s.ident == "NotificationRequest")
            {
                self.0 += 1;
                let data = request
                    .fields
                    .iter()
                    .find(|f| matches!(&f.member, syn::Member::Named(name) if name == "notice"));
                assert!(
                    data.is_some_and(|f| matches!(&f.expr,Expr::Call(call)
                    if matches!(call.func.as_ref(),Expr::Path(p) if p.path.is_ident("Some")))),
                    "agent notice at line {} needs a typed display payload",
                    request.brace_token.span.open().start().line
                );
            }
            visit::visit_expr_struct(self, request);
        }
    }
    let mut notices = Notices::default();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../broscribed/src");
    for (name, source) in super::rust_sources(&src) {
        if !source.contains("NotificationRequest") {
            continue;
        }
        let file = syn::parse_file(&source).unwrap_or_else(|e| panic!("{name}: {e}"));
        if !test_only(&file.attrs) {
            notices.visit_file(&file);
        }
    }
    assert!(notices.0 > 0);
}

#[test]
fn no_new_hardcoded_ui_copy_in_shipping_app() {
    let app = Path::new(env!("CARGO_MANIFEST_DIR"));
    let baseline = std::fs::read_to_string(app.join("src/ui/tests/copy_baseline.txt")).unwrap();
    let expected: BTreeMap<_, _> = baseline
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            line.split_once('\t')
                .expect("copy baseline row needs a path and signature")
        })
        .collect();
    let actual = app_copy_findings(&app.join("src"));
    let paths: BTreeSet<_> = expected
        .keys()
        .copied()
        .chain(actual.keys().map(String::as_str))
        .collect();
    let mut changes = Vec::new();
    for path in paths {
        let literals = actual.get(path);
        let signature = literals.map(|literals| copy_signature(literals));
        let previous = expected.get(path).copied();
        if signature.as_deref() == previous {
            continue;
        }
        if let Some(signature) = signature {
            changes.push(format!(
                "{path}: previous copy baseline was {}",
                previous.unwrap_or("absent")
            ));
            changes.push(format!("copy baseline row: {path}\t{signature}"));
            for (line, message) in literals.into_iter().flatten() {
                changes.push(format!("{path}:{line}: {message}"));
            }
        } else {
            changes.push(format!("remove the copy baseline row for {path}"));
        }
    }
    assert!(
        changes.is_empty(),
        "App copy changed. Translate new copy through the catalogue. Refresh a baseline row only to record removals.\n{}",
        changes.join("\n")
    );
}

fn copy_signature(literals: &[(usize, String)]) -> String {
    // Keep occurrences, including duplicates, while ignoring line numbers and source order.
    let mut messages: Vec<_> = literals
        .iter()
        .map(|(_, message)| message.as_str())
        .collect();
    messages.sort_unstable();
    let hash = Sha256::digest(messages.join("\n").as_bytes());
    let signature = u64::from_be_bytes(hash[..8].try_into().unwrap());
    format!("{}\t{signature:016x}", messages.len())
}

fn app_copy_findings(src: &Path) -> BTreeMap<String, Vec<(usize, String)>> {
    let src = src.canonicalize().unwrap();
    let mut pending = vec![src.join("lib.rs"), src.join("main.rs")];
    let mut seen = BTreeSet::new();
    let mut findings = BTreeMap::new();
    while let Some(file) = pending.pop() {
        let file = file
            .canonicalize()
            .unwrap_or_else(|err| panic!("{}: {err}", file.display()));
        if !seen.insert(file.clone()) {
            continue;
        }
        let path = file
            .strip_prefix(&src)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let raw = std::fs::read_to_string(&file).unwrap();
        let ast = syn::parse_file(&raw).unwrap_or_else(|err| panic!("{path}: {err}"));
        if test_only(&ast.attrs) {
            continue;
        }
        let parent = file.parent().unwrap();
        let module_dir =
            if matches!(path.as_str(), "lib.rs" | "main.rs") || file.ends_with("mod.rs") {
                parent.to_path_buf()
            } else {
                file.with_extension("")
            };
        shipping_modules(&ast.items, parent, &module_dir, &mut pending);

        let mut visitor = HardcodedUiVisitor::new(&path);
        visitor.app_wide = true;
        visitor.visit_file(&ast);
        let literals = visitor.findings;
        if !literals.is_empty() {
            findings.insert(path, literals);
        }
    }
    findings
}

// shortcut: follow Rust modules and plain #[path] attributes from the two app targets.
// Extend discovery if the app gains more targets or generated source modules.
fn shipping_modules(
    items: &[Item],
    path_dir: &Path,
    module_dir: &Path,
    pending: &mut Vec<PathBuf>,
) {
    for item in items {
        let Item::Mod(module) = item else { continue };
        if test_only(&module.attrs) {
            continue;
        }
        let name = module.ident.to_string();
        let directory = module_dir.join(&name);
        if let Some((_, items)) = &module.content {
            shipping_modules(items, &directory, &directory, pending);
        } else if let Some(path) = module.attrs.iter().find_map(|attr| {
            if attr.path().is_ident("path")
                && let syn::Meta::NameValue(value) = &attr.meta
                && let Expr::Lit(literal) = &value.value
                && let Lit::Str(path) = &literal.lit
            {
                Some(path.value())
            } else {
                None
            }
        }) {
            pending.push(path_dir.join(path));
        } else {
            let flat = module_dir.join(format!("{name}.rs"));
            pending.push(if flat.is_file() {
                flat
            } else {
                directory.join("mod.rs")
            });
        }
    }
}

#[test]
fn app_copy_signature_ignores_lines_and_flags_replacement_and_duplicates() {
    let first = "hardcoded UI string: \"Save\"".to_owned();
    let second = "hardcoded UI string: \"Try again\"".to_owned();
    assert_eq!(
        copy_signature(&[(1, first.clone()), (2, second.clone())]),
        copy_signature(&[(8, second.clone()), (10, first.clone())])
    );
    assert_ne!(
        copy_signature(&[(1, first.clone())]),
        copy_signature(&[(1, second)])
    );
    assert_ne!(
        copy_signature(&[(1, first.clone())]),
        copy_signature(&[(1, first.clone()), (2, first)])
    );
}

#[test]
fn app_copy_finds_new_shipping_modules_and_skips_test_modules() {
    let dir = tempfile::tempdir().unwrap();
    for (name, source) in [
        (
            "lib.rs",
            "#[path = \"new-view.rs\"] mod new_view; #[cfg(test)] mod fixture;",
        ),
        ("main.rs", ""),
        ("fixture.rs", "const TITLE: &str = \"Test copy\";"),
        (
            "new-view.rs",
            r#"
            #[cfg(test)] fn fixture() { label("Test label"); }
            fn render(meeting: Meeting) {
                button("button-id", "Save").tooltip(format!("Open {name}"));
                button("meeting-title", format!("{title}", title = meeting.title));
                div().id("meeting-container").child(meeting.title);
                let protocol_id = "meeting_update";
                if matches!(meeting.status, "in_progress") {
                    show(i18n::t(Key::FormatToday, cx));
                }
                match meeting.kind {
                    "conference" => show(meeting.title),
                    _ => {},
                }
            }
        "#,
        ),
    ] {
        std::fs::write(dir.path().join(name), source).unwrap();
    }
    let findings = app_copy_findings(dir.path());
    let literals = &findings["new-view.rs"];
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert_eq!(literals.len(), 2, "{literals:?}");
    assert!(literals[0].1.contains("Save"), "{literals:?}");
    assert!(literals[1].1.contains("Open"), "{literals:?}");
}

#[test]
fn localized_ast_gate_catches_hardcoded_text_and_allows_ids_and_keys() {
    let sources = vec![
        (
            "views/example.rs".to_owned(),
            r#"
        struct DemoView {
            saving: std::collections::HashSet<&'static str>,
            root_dir: std::path::PathBuf,
        }
        impl DemoView {
            fn render_general(&self, cx: &mut App) -> Result<(), ()> {
                let id_ok = button("demo-btn", i18n::t(Key::CommonCancel, cx))
                    .id("demo-btn-wrap")
                    .aria_id("demo-aria")
                    .debug_selector(|| "demo-debug".into())
                    .key_context("DemoContext");
                let idx = 1usize;
                let _dbg_fmt = div().debug_selector(move || format!("demo-debug-{idx}"));
                let _clear = input.set_value("");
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
                let _menu = i18n::fmt_menu_in(locale, MenuKey::NotifyUpdateAvailableTitle, true, &[("version", version)]);
                let _sep = format!("{} · {}", 1, 2);
                let _sep_named = format!("{a} · {b}");
                let mut buf = String::new();
                let _ = write!(&mut buf, "{a} · {b}");
                let _ = writeln!(&mut buf, "{a} / {b}");
                let _app = ("BroScribe", " - BroScribe", " — BroScribe", "");
                let _env = (
                    std::env::var("HOME"),
                    std::path::Path::new("locales").join("en"),
                    self.root_dir.join("child"),
                );
                let _saving = self.saving.contains("app-language");
                let _notice = self.setting_notice("app-language", cx);
                let _picker = Switch::new("sw-ctl");
                let _pk = Picker::new("pk-ctl");
                let _link = self.settings_link("link-id", i18n::t(Key::CommonClose, cx));
                let _dlg = dialog.scroll_text_body(
                    "dlg-body-id",
                    i18n::t(Key::ShellRegionNotices, cx),
                    None,
                    id_ok,
                );
                let _fr = kit::field_row(
                    "fr-label",
                    i18n::t(Key::CommonClose, cx),
                    Some(("fr-help".into(), i18n::t(Key::CommonCancel, cx).into())),
                    false,
                    |_| kit::design_button("fr-btn", i18n::t(Key::CommonClose, cx)),
                    cx,
                );
                let _cg = ChoiceGroup::new(layout, "cg-id", i18n::t(Key::CommonClose, cx)).option(
                    kit::radio_option(("ro-id", idx), i18n::t(Key::CommonCancel, cx)),
                );
                let _fh = kit::field_heading(
                    "fh-id",
                    i18n::t(Key::CommonClose, cx),
                    Some(("fh-help".into(), i18n::t(Key::CommonCancel, cx).into())),
                    |_| div(),
                    cx,
                );
                let _cs = kit::ConfirmSpec::new(
                    kit::confirm_line("cs-title", i18n::t(Key::CommonClose, cx)),
                    "cs-body",
                    "cs-footer",
                    "cs-cancel",
                    kit::confirm_line("cs-action", i18n::t(Key::CommonCancel, cx)),
                );
                let _sl = kit::status_line(("sl-id", idx), StatusKind::Done, i18n::t(Key::CommonClose, cx), cx);
                let _sw = kit::status_without_wait_clock("sl-wait-id", StatusKind::Done, i18n::t(Key::CommonClose, cx), cx);
                let _ab = kit::app_banner("ab-id", StatusKind::Done, i18n::t(Key::CommonClose, cx), "", [], cx);
                let _cd = kit::card("cd-id", cx);
                let _dh = kit::dialog_heading("dh-id", i18n::t(Key::CommonClose, cx));
                let _sr = kit::start_recovery_button("sr-id", refusal, &state, cx);
                let _dyn_id = div().id(SharedString::from(format!("sidebar-controls-{idx}-recording")));
                let _tip = btn.tooltip_with_action(i18n::t(Key::CommonClose, cx), &Act, Some("BroScribeMain"));
                let _ctx = window.context_stack().iter().any(|context| context.contains("Input"));
                if event.keystroke.key == "escape" {}
                match event.keystroke.key.as_str() {
                    "up" | "down" | "home" | "end" | "enter" | "space" => {}
                    _ => {}
                }
                let _cause = match error.code.as_str() {
                    "not_found" => Key::PeopleEditUndoGone,
                    _ => Key::PeopleEditUndoFailed,
                };
                let _icon = gpui::svg().path("icons/settings.svg");
                Err(()).inspect_err(|error| tracing::warn!(%error, "shortcut warn"))?;
                Ok(())
            }
            fn shortcuts() -> Vec<Shortcut> {
                let mac = true;
                let main = Some("BroScribeMain");
                let mut out = Vec::new();
                macro_rules! group {
                    ($group:expr; $(($label:expr, $action:expr, $keys:expr, $ctx:expr)),* $(,)?) => {};
                }
                group!(Key::CommonClose;
                    (Key::CommonCancel, Dummy, Some("ctrl-k"), main),
                    (Key::CommonClose, Dummy, mac.then_some("cmd-h"), main),
                    (Key::CommonClose, Dummy, (!mac).then_some("f10"), main),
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
                let _cause = match error.code.as_str() {
                    "not_found" => "Missing person",
                    _ => "Undo failed",
                };
                let _bad_btn = button("ok-id", "Hardcoded button");
                let _bad_fmt = format!("Hardcoded {} message", 1);
                let mut buf = String::new();
                let _ = write!(&mut buf, "Hardcoded write {}", 1);
                let _bad_concat = concat!("Hard", "coded concat");
                let _bad_join = names.join(" and ");
                let _bad_win = "Window";
                let _bad_body = dialog.scroll_text_body("ok-body", "Hardcoded region", None, buf);
                let _bad_i18n_val = i18n::fmt(Key::SettingsAppLanguageSystem, &[("language", "Hardcoded arg")], cx);
                let _bad_menu_arg = i18n::fmt_menu_in(locale, MenuKey::NotifyUpdateAvailableTitle, true, &[("version", "Hardcoded version")]);
                let _bad_sw = switch_setting("ok-1", "ok-2", "Hardcoded switch", ("ok-note", "Hardcoded note"));
                let _bad_macro = some_unknown_macro!("Hardcoded in unknown macro");
                let _bad_set_value = input.set_value("Hardcoded input text");
                let _bad_dbg_arg = div().debug_selector(|| format!("ok-{}", "Hardcoded debug arg"));
                let _bad_fr = kit::field_row(
                    "fr-id",
                    "Hardcoded field label",
                    Some(("fr-help".into(), "Hardcoded help text".into())),
                    false,
                    |_| div(),
                    cx,
                );
                let _bad_ro = kit::radio_option(("ro-id", 0), "Hardcoded radio");
                let _bad_cg = ChoiceGroup::new(div(), "cg-id", "Hardcoded group title");
                let _bad_cs = kit::ConfirmSpec::new(
                    ("t", "Hardcoded confirm title"),
                    "body",
                    "footer",
                    "cancel",
                    ("a", "Hardcoded confirm action"),
                );
                let _bad_dh = kit::dialog_heading("dh-id", "Hardcoded dialog heading");
                let _bad_ab = kit::app_banner("ab-id", StatusKind::Done, "Hardcoded banner title", "Hardcoded banner body", [], cx);
                let _bad_tip = btn.tooltip_with_action("Hardcoded tooltip", &Act, Some("BroScribeMain"));
                let _bad_id_words = div().id(SharedString::from(format!("Bad sentence {idx}")));
                let _bad_win_title = windows::title("Hardcoded window title");
                let _test_only_block = #[cfg(test)] {
                    "Ignored test expression literal"
                };
            }
            fn render_bad_shortcuts() {
                group!("Hardcoded group";
                    ("Hardcoded shortcut", Dummy, Some("cmd-1"), Some("BroScribeMain")),
                );
            }
        }
        #[cfg(test)]
        mod tests {
            const OK_IN_TEST: &str = "Test string only";
        }
        #[cfg(test)]
        fn ignored_test_helper() -> &'static str {
            "Test string only"
        }
        "#
            .to_owned(),
        ),
        (
            "menu.rs".to_owned(),
            r#"
        fn build_window_menu() {
            let _win = Menu::new("Window");
        }
        fn build_bad_menu() {
            let _help = Menu::new("Help");
        }
        "#
            .to_owned(),
        ),
    ];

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

    let clean_menu = check_localized_scopes(
        &sources,
        &[LocalizedScope::Items("menu.rs", &["build_window_menu"])],
    );
    assert!(
        clean_menu.is_empty(),
        "expected menu.rs Menu::new(\"Window\") to pass: {clean_menu:?}"
    );

    let bad = check_localized_scopes(
        &sources,
        &[
            LocalizedScope::Items(
                "views/example.rs",
                &["DemoView::render_bad", "DemoView::render_bad_shortcuts"],
            ),
            LocalizedScope::Items("menu.rs", &["build_bad_menu"]),
        ],
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded button")),
        "missing button label finding: {bad:?}"
    );
    assert!(bad.iter().any(|f| f.contains("Missing person")));
    assert!(
        bad.iter()
            .any(|f| f.contains("hardcoded format template") && f.contains("Hardcoded")),
        "missing format! finding: {bad:?}"
    );
    assert!(
        bad.iter()
            .any(|f| f.contains("hardcoded format template") && f.contains("write")),
        "missing write! finding: {bad:?}"
    );
    assert!(
        bad.iter().any(
            |f| f.contains("hardcoded string in macro `concat`!") && f.contains("coded concat")
        ),
        "missing concat! finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains(" and ")),
        "missing non-path .join finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("\"Window\"")),
        "missing non-menu Window literal finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("\"Help\"")),
        "missing Menu::new(\"Help\") finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded region")),
        "missing scroll_text_body name finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded arg"))
            && bad.iter().any(|f| f.contains("Hardcoded version")),
        "missing translated argument value finding: {bad:?}"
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
        bad.iter().any(|f| f.contains("Hardcoded input text")),
        "missing set_value hardcoded text finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded debug arg")),
        "missing debug_selector closure format arg finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded group")),
        "missing group! heading finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded field label")),
        "missing field_row label finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded help text")),
        "missing field_row help finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded radio")),
        "missing radio_option label finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded group title")),
        "missing ChoiceGroup::new title finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded confirm title"))
            && bad.iter().any(|f| f.contains("Hardcoded confirm action")),
        "missing ConfirmSpec::new title/action finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded dialog heading")),
        "missing dialog_heading title finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded banner title"))
            && bad.iter().any(|f| f.contains("Hardcoded banner body")),
        "missing app_banner title/body finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded tooltip")),
        "missing tooltip_with_action text finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("Bad sentence")),
        "missing whitespace format ID finding: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded window title")),
        "missing windows::title finding: {bad:?}"
    );
    assert!(
        !bad.iter()
            .any(|f| f.contains("Ignored test expression literal")),
        "expected #[cfg(test)] expression literal to be skipped: {bad:?}"
    );
    assert!(
        bad.iter().any(|f| f.contains("Hardcoded shortcut")),
        "missing group! shortcut label finding: {bad:?}"
    );
    assert!(
        !bad.iter().any(|f| f.contains("Test string only")),
        "expected #[cfg(test)] items to be skipped: {bad:?}"
    );

    let unresolved = check_localized_scopes(
        &sources,
        &[LocalizedScope::Items(
            "views/example.rs",
            &["DemoView::nonexistent_fn", "ignored_test_helper"],
        )],
    );
    assert_eq!(
        unresolved.len(),
        2,
        "expected both nonexistent and #[cfg(test)] items to be unresolved: {unresolved:?}"
    );

    let whole = check_localized_scopes(&sources, &[LocalizedScope::WholeFile("views/example.rs")]);
    assert!(
        whole.iter().any(|f| f.contains("Hardcoded button")),
        "expected WholeFile scan to catch hardcoded UI strings: {whole:?}"
    );
    assert!(
        !whole.iter().any(|f| f.contains("BroScribeMain")),
        "expected WholeFile scan to apply shortcuts impl context allowlist: {whole:?}"
    );
    assert!(
        !whole.iter().any(|f| f.contains("Test string only")),
        "expected WholeFile scan to skip #[cfg(test)]: {whole:?}"
    );
}

#[test]
fn copy_gate_distinguishes_commands_and_control_ids_from_labels() {
    let people = "views/people/mod.rs";
    let next = "views/today/render/next.rs";
    let now = "views/today/render/now.rs";
    let library = "views/today/render/library.rs";
    let actions = "views/actions/data.rs";
    let leaks = check_localized_scopes(
        &[
            (people.into(),r#"fn ui() {
                text("Visible name");
                line("Visible explanation");
            }"#.into()),
            (library.into(),r#"fn ui() {
                kit::meeting_card(format!("today-recent-card-{id}"),card,cx,open);
                caption((id,"context"), "Visible detail",cx);
                self.start_button("today-empty-start", "Visible start",cx);
            }"#.into()),
            (actions.into(),r#"fn edit() {
                let _ = Error::Service {code: "action_changed", message:"The action changed.".into()};
                let _ = Error::InvalidInput("Missing action meeting.".into());
                button.label("The action changed.");
                button.label("Missing action meeting.");
            }"#.into()),
            (
                next.into(),
                r#"fn ui() {
                let _ = ("auto", "Visible choice", policy);
                caption(("today-later-policy", i), "Visible policy", cx);
            }"#
                .into(),
            ),
            (
                now.into(),
                r#"fn ui() {
                visor_action(format!("today-controls-{id}"), "Visible action", cx);
                self.recording_button("today-stop", "Visible stop", cx);
            }"#
                .into(),
            ),
        ],
        &[
            LocalizedScope::WholeFile(people),
            LocalizedScope::WholeFile(library),
            LocalizedScope::WholeFile(actions),
            LocalizedScope::WholeFile(next),
            LocalizedScope::WholeFile(now),
        ],
    );
    assert_eq!(leaks.len(), 10, "{leaks:?}");
    assert!(
        leaks
            .iter()
            .all(|finding| finding.contains("Visible ") || finding.starts_with(actions)),
        "{leaks:?}"
    );
    for diagnostic in ["The action changed.", "Missing action meeting."] {
        assert_eq!(
            leaks
                .iter()
                .filter(|finding| finding.contains(diagnostic))
                .count(),
            1
        );
    }
    let overview = "views/meeting/overview.rs";
    let controls = r#"
        fn ui() {
            let _ = ("sort-action-due", "Visible heading", label);
            result_document("summary", 0, "Visible title", blocks, open, cx);
            kit::layered("action-editor-layer", "Visible layer", build);
            DateField::single("action-due-date", "Visible field", "Visible hint", window, cx);
            timestamp(("action-at", ix), at, cx);
            self.edit_line(target, ("action-status", ix), cx);
            Popover::new(format!("action-editor-{}", id));
        }"#;
    let leaks = check_localized_scopes(
        &[(overview.into(), controls.into())],
        &[LocalizedScope::WholeFile(overview)],
    );
    assert_eq!(leaks.len(), 5, "{leaks:?}");
    assert!(
        leaks.iter().all(|finding| finding.contains("Visible ")),
        "{leaks:?}"
    );
    let meeting = "views/meeting/mod.rs";
    let attributes = r#"
        fn attribute_args() { super::settings::args(["transcript", "attribute"]) }
        fn ui() {
            vec!["title"];
            json!({"model": "model"});
        }
    "#;
    let leaks = check_localized_scopes(
        &[(meeting.into(), attributes.into())],
        &[LocalizedScope::WholeFile(meeting)],
    );
    assert_eq!(leaks.len(), 2, "{leaks:?}");
    assert!(leaks[0].ends_with(r#""title""#) && leaks[1].ends_with(r#""model""#));
    let path = "views/review/render/row.rs";
    let source = r#"
        fn row() {
            kit::card_header("card-id", "Hardcoded heading", None, [], cx);
            kit::retry_line_with_id(("line-id", ix), ("retry-id", ix), "Hardcoded retry", cx, retry);
            self.decision_button(("action-id", ix), Decision::Accept, (&key, "Hardcoded target", fence), cx, apply);
        }
    "#;
    let generate = "views/generate.rs";
    let controls = r#"
        fn controls() {
            button(self.live_id("cancel"), "Hardcoded cancel", true, cx, cancel);
            args(["queue", "cancel", job.as_str(), "--run", token]);
            args([format!("Hardcoded expression")]);
        }
    "#;
    let panel = "views/panel/view/render.rs";
    let recording = r#"
        fn panel() {
            control("panel-stop", "Hardcoded stop label");
            LiveRowAction { id: "confirm", label: "Hardcoded accept", shortcut: "enter", description: "Hardcoded description" };
            let id = ("live-turn", "Hardcoded id neighbor");
            if reply["status"] == "saved" && labels["text"] == "Hardcoded label" { done() }
            match status { "saved" => "Hardcoded result", _ => label }
            format!("stop-{suffix}-{}-{}", id, "Hardcoded argument");
        }
    "#;
    let assistant = "views/setup/mod.rs";
    let assistant_controls = r#"
        impl Preview {
            fn id(self) -> &'static str { "Hardcoded caption" }
            fn render(self) {
                let args = [("Hardcoded action", true)];
                button.label(args[0].0);
            }
        }
    "#;
    let setup = "views/setup/render/voice.rs";
    let voice = r#"
        fn voice() {
            StepAction { id: "voice-stop", label: "Hardcoded stop" };
            error_line("voice-identity-save", "Hardcoded failure", cx);
            ("voice-confirm", "Hardcoded confirmation");
        }
    "#;
    let maintenance = "views/settings/maintenance.rs";
    let maintenance_controls = r#"
        fn preview() {
            args(["library", "repair", format!("Hardcoded nested command")]);
            text_line("settings-retention-warning", Role::Alert, "Hardcoded warning");
            json!({"total": "Hardcoded maintenance value"});
        }
    "#;
    let update = "views/settings/update.rs";
    let update_controls = r#"
        fn prompt() {
            match status { "failed" if label == "Hardcoded guard" => "Hardcoded update", _ => label }
            Button::new("updates-auto-state").label("Hardcoded channel");
        }
    "#;
    let calendars = "views/settings/integrations.rs";
    let calendar_controls = r#"
        fn calendar() {
            text_line(node_id(provider, "heading"), Role::Label, "Hardcoded calendar");
            text_line(account_node_id(id, account, "routes"), Role::Status, "Hardcoded routes");
            match role { "reader" => "Hardcoded role", _ => label }
            json!({"targets": ["Hardcoded nested text"]});
        }
    "#;
    let models = "views/settings/render.rs";
    let model_controls = r#"
        fn models() {
            let id = format!("model-{role}-{tag}");
            let missing = state == "missing";
            Button::new(id).label("Hardcoded download");
            format!("Hardcoded model {name}");
        }
    "#;
    let naming = "views/settings/speaker_naming.rs";
    let naming_controls = r#"
        fn naming() {
            args(["settings", "speaker-naming", "standard"]);
            text_line("speaker-naming-validation", Role::Alert, "Hardcoded validation");
        }
    "#;
    let agents = "views/settings/agents.rs";
    let agent_controls = r#"
        fn agents() {
            args(["mcp", "enable"]);
            lines_el("agents-item-line", vec![(false, "Hardcoded result")], None, cx);
            switch_with_words("agents-mcp-state", "Hardcoded switch", enabled, control, cx);
        }
    "#;
    let providers = "views/settings/providers.rs";
    let provider_controls = r#"
        fn providers() {
            args(["providers", "enable", id, "--accept"]);
            let refusal = raw.strip_prefix("invalid input: ");
            kit::confirm_line("provider-terms-text", "Hardcoded terms");
        }
    "#;
    let templates = "views/settings/templates.rs";
    let template_controls = r#"
        fn templates() {
            args(["templates", "edit", id, "--stdin"]);
            Button::new("template-save").label("Hardcoded save");
        }
    "#;
    let activity = "views/activity/model.rs";
    let activity_actions = "views/activity/actions.rs";
    let activity_rows = r#"
        fn ui() {
            ActivityAction::cli(ActivityVerb::Open, ["show", "Hardcoded argument"]);
            match words { "Done" => "Hardcoded status", _ => label }
            json!({"template_name": "Hardcoded template"});
        }
    "#;
    for (path, label) in [
        ("jobs/activity.rs", "queue:"),
        ("views/activity/receipts.rs", "profile-copy"),
        (activity, "Done"),
        (activity, "embedding split speakers"),
        (activity, "job-cancel"),
        (activity, "show"),
        (activity_actions, "pending"),
        (activity_actions, "activity-discard-audio"),
        (
            activity_actions,
            "The original generation instructions are unavailable.",
        ),
        ("ui/kit.rs", "tab"),
        ("ui/kit/date_field.rs", "pageup"),
        ("ui/kit/focus_scroll.rs", "reveal"),
        ("ui/kit/layers.rs", "panel"),
        ("ui/kit/list_tab.rs", "KitList"),
        ("ui/kit/menu.rs", "kit-menu"),
        ("ui/kit/people.rs", "static-person-chip-name"),
        ("ui/select.rs", "detect automatically"),
        (providers, "test"),
        (templates, "delete"),
        (generate, "other"),
        ("views/meeting/templates.rs", "template"),
        ("views/meeting/recording_actions.rs", "keep"),
        ("views/meeting/header.rs", "reprocess"),
        ("views/meeting/header.rs", "participant"),
        ("views/meeting/overview.rs", "summary"),
        (meeting, "title"),
        (meeting, "model"),
        ("views/meeting/history.rs", "The edited value changed."),
        ("views/meeting/saved_transcript.rs", "marker"),
        ("views/meeting/speakers.rs", "SpeakerList"),
        ("views/person_picker.rs", "ArrowUp ArrowDown Enter Escape"),
        ("learning.rs", "outcome"),
        ("views/review/mod.rs", "review-row"),
        ("views/review/focus.rs", "enter"),
        ("views/review/identity.rs", "invalid_input"),
        ("views/review/identity_checks.rs", "identity-check/kept"),
        ("views/review/short_reviews.rs", "library_busy"),
        ("views/people/editor.rs", "edit"),
        ("views/people/mod.rs", "The recording was deleted."),
        ("views/people/mod.rs", "query"),
        ("views/people/render.rs", "people-rows"),
        ("views/people/sections.rs", "reference"),
        ("views/people/own_voice.rs", "Save voice"),
        ("views/search/mod.rs", "home"),
        ("views/search/read.rs", "no text vectors yet"),
        ("views/search/read.rs", "cancelled"),
        ("views/search/render.rs", "search-people"),
        ("views/mod.rs", "apply-publications"),
        ("views/settings/mod.rs", "system-checks"),
        ("views/settings/mod.rs", "library"),
        ("views/settings/mod.rs", "bytes"),
        ("views/settings/mod.rs", "not_a_library"),
        ("model_catalog.rs", "installed"),
        ("model_catalog.rs", "models"),
        ("model_catalog.rs", "speaker_embedding"),
        ("model_catalog.rs", "no"),
        ("state.rs", "started"),
        ("state.rs", "Settings reload was cancelled."),
        ("state.rs", "imports"),
        ("views/setup/mod.rs", "voice"),
        ("views/setup/mod.rs", "microphone"),
        ("views/setup/mod.rs", "manifest"),
        ("views/setup/mod.rs", "Ocrs Tile OCR (Linux)"),
        ("views/about.rs", "Unresolved"),
        ("views/about.rs", "diagnostics"),
        ("views/delete_meeting.rs", "delete"),
        ("views/delete_meeting.rs", "deleted"),
        ("views/export.rs", "export"),
        ("views/removal_result.rs", "wav"),
        ("views/import_sheet.rs", "reference"),
        ("views/import_sheet.rs", "title"),
        ("views/import_sheet/transcript.rs", "import"),
        (
            "views/import_sheet/transcript.rs",
            "Could not read the temporary transcript.",
        ),
        ("views/library/mod.rs", "week"),
        ("views/library/pages.rs", "search"),
        ("views/library/pages.rs", "query"),
        ("views/library/render.rs", "oldest"),
        ("views/library/render.rs", "person"),
        ("views/library/render.rs", "library-search-error"),
        ("generation.rs", "worker crashed"),
        ("generation.rs", "provider"),
        ("generation.rs", "queue:"),
        ("notify.rs", "record"),
        ("notify.rs", "disk-low-"),
        ("notify.rs", "__denied"),
        ("notify.rs", "meeting_id"),
        ("jobs.rs", "the transcript changed; reload"),
    ] {
        let method = if path.starts_with("views/activity/") {
            "child"
        } else {
            "placeholder"
        };
        let snippet = format!(
            r#"fn ui() {{ Button::new("id").label("{label}"); input.{method}("{label}"); }}"#
        );
        let leaks = check_localized_scopes(
            &[(path.into(), snippet)],
            &[LocalizedScope::WholeFile(path)],
        );
        assert_eq!(
            leaks
                .iter()
                .filter(|finding| finding.ends_with(&format!(r#""{label}""#)))
                .count(),
            2,
            "{leaks:?}"
        );
    }
    let findings = check_localized_scopes(
        &[
            (activity.into(), activity_rows.into()),
            (maintenance.into(), maintenance_controls.into()),
            (update.into(), update_controls.into()),
            (calendars.into(), calendar_controls.into()),
            (models.into(), model_controls.into()),
            (naming.into(), naming_controls.into()),
            (agents.into(), agent_controls.into()),
            (providers.into(), provider_controls.into()),
            (templates.into(), template_controls.into()),
            (panel.into(), recording.into()),
            (assistant.into(), assistant_controls.into()),
            (setup.into(), voice.into()),
            (path.into(), source.into()),
            (generate.into(), controls.into()),
        ],
        &[
            LocalizedScope::WholeFile(activity),
            LocalizedScope::WholeFile(path),
            LocalizedScope::WholeFile(generate),
            LocalizedScope::WholeFile(panel),
            LocalizedScope::WholeFile(maintenance),
            LocalizedScope::WholeFile(update),
            LocalizedScope::WholeFile(calendars),
            LocalizedScope::WholeFile(models),
            LocalizedScope::WholeFile(naming),
            LocalizedScope::WholeFile(agents),
            LocalizedScope::WholeFile(providers),
            LocalizedScope::WholeFile(templates),
            LocalizedScope::WholeFile(assistant),
            LocalizedScope::WholeFile(setup),
        ],
    );
    assert_eq!(findings.len(), 37, "{findings:?}");
    assert!(
        findings
            .iter()
            .all(|finding| finding.contains("Hardcoded "))
    );
}

fn check_localized_scopes(sources: &[(String, String)], scopes: &[LocalizedScope]) -> Vec<String> {
    let mut findings = Vec::new();
    for scope in scopes {
        match scope {
            LocalizedScope::WholeFile(path) => {
                let Some((_, raw)) = sources.iter().find(|(p, _)| p == path) else {
                    findings.push(format!("{path}: localized source file not found"));
                    continue;
                };
                match syn::parse_file(raw) {
                    Ok(file) => {
                        let mut visitor = HardcodedUiVisitor::new(path);
                        visitor.visit_file(&file);
                        append_literal_findings(path, visitor, &mut findings);
                    }
                    Err(err) => findings.push(format!("{path}: failed to parse Rust AST: {err}")),
                }
            }
            LocalizedScope::Items(path, item_names) => {
                let Some((_, raw)) = sources.iter().find(|(p, _)| p == path) else {
                    findings.push(format!("{path}: localized source file not found"));
                    continue;
                };
                let file = match syn::parse_file(raw) {
                    Ok(file) => file,
                    Err(err) => {
                        findings.push(format!("{path}: failed to parse Rust AST: {err}"));
                        continue;
                    }
                };
                let mut visitor = HardcodedUiVisitor::new(path);
                for name in *item_names {
                    let matched = visit_named_items(&file.items, name, &mut visitor);
                    if matched == 0 {
                        findings.push(format!("{path}: unresolved localized item {name:?}"));
                    }
                }
                append_literal_findings(path, visitor, &mut findings);
            }
        }
    }
    findings
}

fn append_literal_findings(
    path: &str,
    visitor: HardcodedUiVisitor<'_>,
    findings: &mut Vec<String>,
) {
    findings.extend(
        visitor
            .findings
            .into_iter()
            .map(|(line, message)| format!("{path}:{line}: {message}")),
    );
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
            Item::Fn(func) if !test_only(&func.attrs) && func.sig.ident == target => {
                matched += 1;
                visitor.visit_item_fn(func);
            }
            Item::Const(c) if !test_only(&c.attrs) && c.ident == target => {
                matched += 1;
                visitor.visit_item_const(c);
            }
            Item::Static(s) if !test_only(&s.attrs) && s.ident == target => {
                matched += 1;
                visitor.visit_item_static(s);
            }
            Item::Impl(imp) if !test_only(&imp.attrs) => {
                let owner = type_name(&imp.self_ty);
                for impl_item in &imp.items {
                    match impl_item {
                        syn::ImplItem::Fn(method) if !test_only(&method.attrs) => {
                            let method_name = method.sig.ident.to_string();
                            let qualified = owner.as_deref().map(|o| format!("{o}::{method_name}"));
                            if method_name == target || qualified.as_deref() == Some(target) {
                                matched += 1;
                                visitor.visit_impl_item_fn(method);
                            }
                        }
                        syn::ImplItem::Const(c) if !test_only(&c.attrs) => {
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
            Item::Mod(m) if !test_only(&m.attrs) => {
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
    findings: Vec<(usize, String)>,
    in_shortcuts_fn: bool,
    app_wide: bool,
}

impl<'a> HardcodedUiVisitor<'a> {
    fn new(path: &'a str) -> Self {
        Self {
            path,
            findings: Vec::new(),
            in_shortcuts_fn: false,
            app_wide: false,
        }
    }

    fn flag_literal(&mut self, line: usize, value: &str, kind: &str) {
        self.findings.push((line, format!("{kind}: {value:?}")));
    }

    fn is_always_allowed_literal(value: &str) -> bool {
        matches!(value, "BroScribe" | " - BroScribe" | " — BroScribe")
            || matches!(value.trim(), "- BroScribe" | "— BroScribe")
            || !value.chars().any(char::is_alphabetic)
    }

    fn check_literal_str(&mut self, line: usize, value: &str, kind: &str) {
        // shortcut: skip common machine tokens in the app-wide scan. If these
        // become display copy, use typed UI APIs or extend the strict scope.
        let token = value.trim();
        let machine_token = self.app_wide
            && !token.contains(char::is_whitespace)
            && (token.starts_with("--")
                || token.starts_with('/')
                || token.contains("://")
                || (token.contains(['_', '-'])
                    && token.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-')
                    })));
        // Wire values from permissions, detection policies, recording checks
        // and model roles. None are the captions of the corresponding controls.
        let wire_token = match self.path {
            "views/import_sheet.rs" | "views/import_sheet/transcript.rs" => {
                import_protocol_literal(self.path, value, kind)
            }
            "views/people/mod.rs" => value == "Google",
            "views/people/sections.rs" => matches!(value, "Google" | "Microsoft"),
            path if path.starts_with("views/library/") => library_protocol_literal(path, value),
            // Exact CLI, key binding, option and panel identifiers only.
            "views/generate.rs" => {
                generation_protocol_literal(value)
                    || (kind == "hardcoded format template"
                        && matches!(
                            value,
                            "model: " | "generate-summary- " | "generate-template- - "
                        ))
            }
            // Document, link, list and table selectors from the Markdown renderer.
            "views/meeting/templates.rs" => {
                value == "template"
                    || (kind == "hardcoded format template"
                        && matches!(
                            value,
                            " -a- - "
                                | " -li- - "
                                | " -li-text- - "
                                | " -li- - - "
                                | " -tr- - "
                                | " -th- - "
                                | " -th-text- - "
                                | " -td- - - "
                                | " -td-text- - - "
                        ))
            }
            "views/meeting/recording_actions.rs" => recording_protocol_literal(value),
            "views/meeting/mod.rs" => {
                kind == "hardcoded format template"
                    && matches!(value, "speaker- " | "live-review- ")
            }
            "views/meeting/saved_transcript.rs" => {
                kind == "hardcoded format template" && value == "label: "
            }
            // These fixed selectors identify controls in the meeting pane.
            "views/meeting/about.rs" => matches!(
                value,
                "about-actions"
                    | "about-decisions"
                    | "about-details"
                    | "about-speakers"
                    | "about-summary"
                    | "about-templates"
                    | "about-timeline"
                    | "about-topics"
                    | "meeting-about"
                    | "meeting-about-focus-item"
                    | "meeting-recording-file"
            ),
            "views/meeting/render.rs" => matches!(
                value,
                "check-review-note-status"
                    | "live-review-status"
                    | "meeting-ai-stale"
                    | "meeting-identity-conflicts"
                    | "meeting-name-voices"
                    | "meeting-transcript-card"
                    | "settled-live-review"
                    | "settled-voice-review"
                    | "setup-calendars-tip"
                    | "setup-words-tip"
                    | "stacked-transcript-start"
                    | "voice-review-line-status"
                    | "voice-review-play-line"
                    | "voice-review-play-status"
                    | "voice-review-reference"
                    | "voice-review-reference-status"
                    | "voice-review-sample-line"
                    | "voice-review-status"
            ),
            "views/meeting/header.rs" => matches!(
                value,
                "meeting-retention-write"
                    | "meeting-tag-combobox"
                    | "meeting-tags-status"
                    | "meeting-title-status"
                    | "meeting-transcription-write"
                    | "meeting-voice-chip"
                    | "next-meeting"
                    | "playback-back"
                    | "playback-forward"
                    | "previous-meeting"
                    | "suggested-tag"
                    | "reprocess"
                    | "--queue"
                    | "--asr-only"
                    | "--profile"
                    | "--expect-speech-profile"
                    | "--expect-retention"
                    | "--expect-search"
            ),
            "views/template_catalog.rs" => matches!(
                value,
                "meeting-notes" | "meeting-outline" | "follow-up-email" | "meddic" | "bant"
            ),
            "views/settings/agents.rs"
            | "views/settings/integrations.rs"
            | "views/settings/providers.rs"
            | "views/settings/templates.rs" => settings_protocol_literal(self.path, value, kind),
            "views/settings/mod.rs" => {
                control_id(value, "retention-confirm-")
                    || matches!(
                        value,
                        "enrollment-confirm"
                            | "enrollment-confirm-changes"
                            | "enrollment-confirm-question"
                            | "enrollment-confirm-stays"
                            | "enrollment-delete-yes"
                    )
            }
            "views/settings/speaker_naming.rs" => {
                control_id(value, "speaker-naming-")
                    || matches!(
                        value,
                        "settings"
                            | "speaker-naming"
                            | "standard"
                            | "conservative"
                            | "custom"
                            | "--expected-model"
                            | "--minimum-lead"
                            | "--name-at"
                            | "--suggest-at"
                    )
            }
            "views/settings/render.rs" => {
                matches!(
                    value,
                    "text_embedding"
                        | "speaker_embedding"
                        | "asr"
                        | "missing"
                        | "corrupt:"
                        | "use"
                        | "download"
                        | "delete"
                        | "orphan-remove"
                        | "test-5s"
                        | "filter-all"
                        | "filter-recommended"
                        | "search-off"
                        | "settings-speaker-model"
                ) || (kind == "hardcoded format template"
                    && matches!(
                        value,
                        "speech-card- - "
                            | "model- - "
                            | " -details"
                            | " -use"
                            | " -delete"
                            | " -row"
                    ))
            }
            "views/settings/render_maintenance.rs" => {
                control_id(value, "settings-cleanup-")
                    || value == "settings-retention-copy"
                    || (kind == "hardcoded format template" && value == " -copy")
            }
            "views/settings/maintenance.rs" => maintenance_protocol_literal(value, kind),
            "views/settings/update.rs" => update_protocol_literal(value),
            "views/settings/uninstall.rs" => {
                matches!(
                    value,
                    "--yes"
                        | "--dry-run"
                        | "--from-settings"
                        | "--remove-data"
                        | "--remove-library"
                        | "uninstall-data"
                        | "uninstall-library"
                        | "{path}"
                        | "invalid_input"
                        | "invalid input: "
                        // Journal warnings received during uninstall preview.
                        | "A saved recording's original audio is kept at {path}. Removing BroScribe data would delete it. Move this folder away first, or uninstall without --remove-data to keep it."
                        | "Unsaved or processing recordings may remain at {path}. Move this folder away, or use --remove-data --discard-unsaved to delete its BroScribe journal files."
                        | "This profile holds unsaved or processing recordings. Save them first, or use --remove-data --discard-unsaved to permanently delete those journals."
                ) || super::glossary_protocol_literal(self.path, value)
            }
            "views/activity/receipts.rs" => value == "captions.jsonl",
            "views/activity/cleanup.rs" => matches!(value, "item " | "items "),
            "views/setup/render/access.rs" | "views/setup/render/landing.rs" => matches!(
                value,
                "microphone"
                    | "system_audio"
                    | "granted"
                    | "denied"
                    | "unsupported"
                    | "not_determined"
                    | "auto"
                    | "ask"
            ),
            "views/setup/render/models.rs" => value == "asr",
            "views/panel/view.rs" => matches!(value, "auto" | "stale_" | "not_found" | "at_s"),
            "views/panel/view/render.rs" => matches!(value, "visor-retry" | "attention" | "row"),
            "views/panel/dock_view.rs" => value == "Enter", // aria-keyshortcuts

            _ => false,
        };
        if !Self::is_always_allowed_literal(value) && !machine_token && !wire_token {
            self.flag_literal(line, value, kind);
        }
    }

    fn visit_allowlisted_string_expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Lit(lit) if matches!(lit.lit, Lit::Str(_)) => {}
            Expr::Tuple(tuple)
                if self.path == "ui/kit/layers.rs"
                    && tuple.elems.len() == 2
                    && matches!(
                        string_value(&tuple.elems[1]).as_deref(),
                        Some("dialog-text-scroll" | "panel" | "focus")
                    ) =>
            {
                self.visit_expr(&tuple.elems[0]);
            }
            Expr::Tuple(tuple)
                if tuple.elems.len() == 2
                    && path_last(&tuple.elems[0]).as_deref() == Some("id")
                    && matches!(
                        (self.path, string_value(&tuple.elems[1]).as_deref()),
                        ("views/today/render/library.rs", Some("context"))
                            | ("ui/kit/surfaces.rs", Some("caption"))
                    ) => {}
            Expr::Tuple(tuple) if !tuple.elems.is_empty() => {
                self.visit_allowlisted_string_expr(&tuple.elems[0]);
                for elem in tuple.elems.iter().skip(1) {
                    self.visit_expr(elem);
                }
            }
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
            Expr::MethodCall(call) if call.method == "then_some" && call.args.len() == 1 => {
                self.visit_expr(&call.receiver);
                self.visit_allowlisted_string_expr(&call.args[0]);
            }
            Expr::Call(call)
                if matches!(
                    path_tail_two(&call.func).as_deref(),
                    Some("Some" | "SharedString::from" | "SharedString::new")
                ) || path_last(&call.func).as_deref() == Some("Some")
                    && call.args.len() == 1 =>
            {
                if call.args.len() == 1 {
                    self.visit_allowlisted_string_expr(&call.args[0]);
                } else {
                    self.visit_expr_call(call);
                }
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
                            if let Expr::Lit(lit) = arg
                                && let Lit::Str(s) = &lit.lit
                                && (!s.value().contains(char::is_whitespace)
                                    || (self.path == "ui/kit.rs"
                                        && s.value() == "choice-label: {label}"))
                            {
                                continue;
                            }
                            self.visit_expr(arg);
                            continue;
                        }
                        self.visit_expr(arg);
                    }
                }
            }
            _ => self.visit_expr(expr),
        }
    }

    fn visit_allowlisted_debug_selector(&mut self, expr: &Expr) {
        match expr {
            Expr::Closure(closure) => self.visit_allowlisted_string_expr(&closure.body),
            Expr::Paren(p) => self.visit_allowlisted_debug_selector(&p.expr),
            _ => self.visit_allowlisted_string_expr(expr),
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
                        | "include"
                        | "include_str"
                        | "include_bytes"
                        | "env"
                        | "option_env"
                        | "cfg"
                        | "matches"
                        | "macro_rules"
                        | "actions"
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
                    let fmt_idx = match last.as_deref() {
                        Some("format") => Some(0usize),
                        Some("write" | "writeln") => Some(1usize),
                        _ => None,
                    };
                    for (idx, arg) in args.iter().enumerate() {
                        if fmt_idx == Some(idx)
                            && let Expr::Lit(lit) = arg
                            && let Lit::Str(s) = &lit.lit
                        {
                            // IDs built inside closures, selector comparisons and control keys.
                            // Row IDs and the original Copy details diagnostic.
                            if self.path == "generation.rs"
                                && matches!(
                                    s.value().as_str(),
                                    "generation-{}-summary" | "generation-{}-template-{id}"
                                )
                            {
                                continue;
                            }
                            if self.path == "jobs/activity.rs"
                                && matches!(
                                    s.value().as_str(),
                                    "removal-result:{}"
                                        | "discard-result:{session}"
                                        | "settings-download:{model}:"
                                        | "Recording session: {session}\n{details}"
                                )
                            {
                                continue;
                            }
                            if self.path == "views/activity/model.rs"
                                && s.value() == "local:{}"
                                && args.len() == 2
                                && matches!(&args[1], Expr::MethodCall(call) if call.method == "to_rfc3339")
                            {
                                continue;
                            }
                            if self.path == "views/meeting/render.rs"
                                && s.value() == "voice-review-play-line-{id}-{ix}"
                            {
                                continue;
                            }
                            if self.path.starts_with("views/panel/")
                                && matches!(
                                    s.value().as_str(),
                                    "dock-person-{person}"
                                        | "dock-person-{person}-{}"
                                        | "status-{:?}-{}-{}"
                                        | "stop-{suffix}-{}-{}"
                                        | "retry-{session}"
                                )
                            {
                                continue;
                            }
                            if self.path == "views/settings/integrations.rs"
                                && matches!(
                                    s.value().as_str(),
                                    "calendar-{}-{part}"
                                        | "calendar-{}-{}-{part}"
                                        | "calendar-status-{}"
                                        | "calendar-status-{}-{}"
                                        | "{status_id}-message"
                                        | "remote-{}-{index}"
                                        | "integration-login-{}"
                                        | "integration-login-{id}"
                                )
                            {
                                continue;
                            }
                            let outside = strip_placeholders(&s.value());
                            self.check_literal_str(
                                s.span().start().line,
                                &outside,
                                "hardcoded format template",
                            );
                            continue;
                        }
                        self.visit_expr(arg);
                    }
                    return;
                }
            }
            // Parse the statics so doc comments are not mistaken for labels.
            Some("thread_local") if let Ok(items) = mac.parse_body::<syn::File>() => {
                self.visit_file(&items);
                return;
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
        let mut tokens = stream.clone().into_iter().peekable();
        while let Some(tt) = tokens.next() {
            match tt {
                TokenTree::Group(g) => self.flag_token_stream_strings(&g.stream(), kind),
                TokenTree::Literal(lit) => {
                    if let Ok(s) = syn::parse_str::<syn::LitStr>(&lit.to_string()) {
                        // Only keys in the CLI payloads, never the values.
                        if kind == "hardcoded string in macro `json`!"
                            && matches!(tokens.peek(), Some(TokenTree::Punct(p)) if p.as_char() == ':')
                            && matches!(
                                (self.path, s.value().as_str()),
                                ("views/import_sheet.rs", "path" | "title" | "participants")
                                    | (
                                        "views/import_sheet/transcript.rs",
                                        "transcript" | "out" | "format" | "timestamps" | "path"
                                    )
                                    | ("views/setup/mod.rs", "emails" | "people_file" | "manifest")
                                    | ("views/library/pages.rs", "query" | "person")
                                    | ("views/activity/model.rs", "template_name")
                                    | ("views/people/mod.rs", "query")
                                    | (
                                        "views/meeting/mod.rs",
                                        "fingerprints"
                                            | "fence"
                                            | "meeting_id"
                                            | "speaker_id"
                                            | "person_id"
                                            | "model"
                                    )
                            )
                        {
                            continue;
                        }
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

fn receiver_looks_like_path(expr: &Expr) -> bool {
    let looks_path_ident = |ident: &str| {
        ident.ends_with("path")
            || ident.ends_with("dir")
            || ident.ends_with("root")
            || ident.ends_with("folder")
    };
    match expr {
        Expr::Call(call) => matches!(
            path_tail_two(&call.func).as_deref(),
            Some("Path::new" | "PathBuf::from")
        ),
        Expr::Path(p) => p
            .path
            .segments
            .last()
            .is_some_and(|s| looks_path_ident(&s.ident.to_string())),
        Expr::Field(f) => {
            matches!(&f.member, syn::Member::Named(id) if looks_path_ident(&id.to_string()))
        }
        Expr::MethodCall(call) => {
            matches!(
                call.method.to_string().as_str(),
                "join" | "to_path_buf" | "as_path" | "parent"
            ) && receiver_looks_like_path(&call.receiver)
        }
        Expr::Reference(r) => receiver_looks_like_path(&r.expr),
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

fn expr_is_keystroke_key(expr: &Expr) -> bool {
    match expr {
        Expr::MethodCall(call) if call.method == "as_str" && call.args.is_empty() => {
            expr_is_keystroke_key(&call.receiver)
        }
        Expr::Field(field) => {
            matches!(&field.member, syn::Member::Named(id) if id == "key")
                && matches!(
                    &*field.base,
                    Expr::Field(inner)
                        if matches!(&inner.member, syn::Member::Named(id) if id == "keystroke")
                )
        }
        _ => false,
    }
}

// Core errors expose code(), while CLI errors have a code field.
fn expr_is_error_code(expr: &Expr) -> bool {
    let Expr::MethodCall(call) = expr else {
        return false;
    };
    if !call.args.is_empty() {
        return false;
    }
    match (call.method.to_string().as_str(), call.receiver.as_ref()) {
        ("code", _) => true,
        ("as_str", Expr::Field(field)) => {
            matches!(&field.member, syn::Member::Named(id) if id == "code")
        }
        _ => false,
    }
}

fn control_id(value: &str, prefix: &str) -> bool {
    value.starts_with(prefix) && value.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
}

// Import arguments, file formats, activity IDs and exact matches against CLI notes.
#[rustfmt::skip]
fn import_protocol_literal(path: &str, value: &str, kind: &str) -> bool {
    match path {
        "views/import_sheet/transcript.rs" => matches!(value, "import" | "--spec-stdin"
            | "save-transcript" | "export-transcript" | "--handling" | "transcript.json" | "broscribe-"),
        "views/import_sheet.rs" => matches!(value,
            "%Y-%m-%d" | "%Y-%m-%d %H:%M" | "copy" | "reference" | "move"
            | "import" | "imported" | "show" | "--handling" | "--transcribe-only" | "--kind"
            | "other-audio" | "--lang" | "--auto-language" | "--date" | "--spec-stdin"
            | "mp4" | "mov" | "m4v" | "mkv" | "webm" | "json" | "\"format\""
            | "decode" | "reembed_meetings" | "reembed_unavailable" | "--lang "
            | "failed" | "issues" | "deleted" | "no_usable_speech" | "missing" | "closing" | "bad_path"
            | "its recording is not available to re-embed, so it was not resolved" | "meeting "
            | "hints changed in another manifest" | "the hint evidence of this batch kept changing"
            | "Entry " | " was copied into the library from BroScribe storage."
        ) || (kind == "hardcoded format template" && matches!(value, "import-sheet: " | "“ ” is not an email address")),
        _ => false,
    }
}

// Exact date, picker and command values, never the translated captions.
#[rustfmt::skip]
fn library_protocol_literal(path: &str, value: &str) -> bool {
    match path {
        "views/library/mod.rs" => matches!(value, "start_failed" | "index_repair" | "%Y"
            | "today" | "week" | "month" | "year"),
        "views/library/pages.rs" => matches!(value, "index_repair" | "library_changed" | "recording:"
            | "search" | "--query-stdin" | "--mode" | "auto" | "--page-size" | "--cursor" | "--app"
            | "--source" | "recorded" | "imported" | "--since" | "--until" | "--needs-names" | "--has-summary"),
        "views/library/render.rs" => matches!(value, "custom" | "recorded" | "imported" | "oldest"
            | "newest" | "index_repair" | "clear-library-filters"),
        _ => false,
    }
}

#[rustfmt::skip]
fn generation_protocol_literal(value: &str) -> bool {
    matches!(value, "--instructions-stdin" | "llm" | "none" | "consent_required"
        | "BroScribeGenerationOptions" | "secondary-enter" | "default" | "other" | "model:"
        | "providers-retry" | "generate-options" | "generate-options-layer" | "summary-no-provider-title"
        | "summary-empty" | "credit-instructions-popover" | "credit-instructions-layer" | "credit-instructions-run")
}

// Deletion preview and retry wire values, CLI arguments and stable control IDs.
#[rustfmt::skip]
fn recording_protocol_literal(value: &str) -> bool {
    matches!(value, "legacy_recording_kept" | "legacy_audio" | "already_absent" | "cannot_inspect" | "override"
        | "keep" | "deleted" | "library_busy" | "delete_now" | "available" | "retention" | "delete-now"
        | "--dry-run" | "--record-refusal" | "--yes" | "--expected-recording" | "models" | "list"
        | "details-delete-recording" | "popover-keep-recording" | "details-keep-recording"
        | "more-recording-retention" | "meeting-recording-retention" | "popover-retention-write"
        | "popover-delete-recording" | "--from-other-profile" | "confirm_recording" | "cleanup_not_pending")
}

// The maintenance report is a projection of CLI JSON. Keep the vocabulary
// explicit so adjacent text, including expressions in json!(), is checked.
#[rustfmt::skip]
fn maintenance_protocol_literal(value: &str, kind: &str) -> bool {
    if kind == "hardcoded string in macro `json`!" {
        return matches!(value, "enriched" | "queued" | "failed" | "first_error" | "message" | "skipped_existing"
            | "retention" | "total" | "meetings" | "people" | "vectors_pruned"
            | "skipped" | "error" | "vectors_error" | "vectors" | "checks" | "pending");
    }
    if kind == "hardcoded format template" {
        // Dynamic row id and the two verbatim Copy details templates.
        return matches!(value, "settings-repair-goes- " | "Recording  " | "Processed  .");
    }
    control_id(value, "settings-") || matches!(value, "Leftover cleanup"
            | "index" | "temps" | "deletions" | "identity" | "running" | "auto_named" | "suggested"
            | "demoted" | "cleared" | "skipped_busy" | "recordings"
            | "recordings_left_in_place" | "recordings_already_absent"
            | "recording_files" | "kept_for_live_jobs" | "leftovers_removed"
            | "enrollment_files_removed" | "due_dates_updated"
            | "remote_search_provider" | "unreadable" | "unreadable_jobs"
            | "search_confirmation" | "--expect-search" | "preview_confirmation"
            | "--expect-preview" | "orphan_temp_files" | "samples_to_remove"
            | "retention" | "left_in_place" | "check" | "state" | "required" | "clean"
            | "lifecycle" | "queue" | "error" | "legacy_recording_kept"
            | "interruption" | "title" | "recording_outcome" | "status"
            | "agent_notified" | "code" | "message" | "person_id" | "person_name"
            | "repaired" | "narrowed_since_preview" | "removed" | "samples_removed"
            | "rechecks_requested" | "readings:" | "library_busy" | "meetings"
            | "people" | "vectors_pruned" | "pending" | "embedded" | "stale"
            | "retention_policy_changed" | "pending_deletions" | "pending_discards"
            | "unpublished_meetings" | "unidentified_folders" | "unaccounted_staged"
            | "unreadable_deletion_markers" | "unusable_samples"
            | "unreadable_voiceprints" | "unreadable_live_sidecars" | "due_deletions"
            | "unreadable_meetings" | "partly_done" | "skipped" | "preview_changed"
            | "failed")
}

// CLI argv, JSON keys, diagnostic and the copyable administrator command.
#[rustfmt::skip]
fn update_protocol_literal(value: &str) -> bool {
    control_id(value, "updates-") || matches!(value, "main-update-hold" | "main-update-rollback"
            | "the updater's state couldn't be read"
            | "broscribe update settings set --spec-stdin" | "stable" | "nightly" | "from" | "to"
            | "internal" | "install" | "built_in" | "bad_output" | "en" | "progress"
            | "download" | "update" | "status" | "check" | "discard"
            | "--expectation-stdin" | "confirm" | "rollback" | "recover" | "settings"
            | "set" | "--enabled" | "true" | "false" | "--expect-revision"
            | "--channel" | "-darwin" | "--expect-feed-scope" | "not_configured"
            | "cancelled" | "handed_off" | "not_running" | "recording_active")
}

// Match only the wire values and control IDs in each Settings view.
// A label in the same expression still goes through the copy gate.
#[rustfmt::skip]
fn settings_protocol_literal(path: &str, value: &str, kind: &str) -> bool {
    if path == "views/settings/providers.rs" {
        return matches!(value, "agy-cli" | "gemini-cli" | " broscribe:default" | " broscribe:other"
            | "llm" | "text_embedding" | "none" | "providers" | "list" | "prefer" | "models"
            | "configure" | "enable" | "disable" | "test" | "set-key" | "delete-key" | "set-model"
            | "--model" | "--default" | "--base-url" | "--expect-origin" | "--accept"
            | "openai-compatible-http" | "local" | "cloud" | "cli"
            | "model" | "message" | "detail" | "inference" | "inference error: " | " returned "
            | "an unusable reply (" | "a vector of 0 values" | "internal" | "invalid_input" | "invalid input: "
            | "consent_required" | "consent required: " | "the provider server changed; review its consent again")
            || (kind == "hardcoded format template" && matches!(value, "provider-consent-result- " | "provider-key-result- " | "provider-result- "));
    }
    if path == "views/settings/templates.rs" {
        return matches!(value, "id" | "name" | "description" | "body" | "template_changed" | "already_exists"
            | "templates" | "edit" | "new" | "--stdin" | "auto" | "add" | "remove" | "--expect" | "template" | "reset" | "delete")
            || (kind == "hardcoded format template" && matches!(value," -copy" | " -copy- "));
    }
    let agents = path == "views/settings/agents.rs";
    if kind == "hardcoded string in macro `json`!" {
        return if agents {
            matches!(value, "mcpServers" | "broscribe" | "command" | "args" | "mcp")
        } else {
            matches!(value, "calendar_ids" | "targets" | "target")
        };
    }
    if agents {
        return matches!(value, "agents" | "skills" | "skill:" | "link" | "ours" | "other"
            | "foreign" | "unsupported" | "already_exists" | "[[agent]]" | "name" | "id"
            | "timed out") || (kind == "hardcoded format template" && value.trim() == "mcp");
    }
    matches!(value,
        "integrations" | "status" | "setup" | "calendars" | "select-calendars" | "add-account" | "login" | "cancel-login" | "logout"
        | "discard-legacy" | "grant-account" | "reconnect-account"
        | "--attempt" | "--generation" | "--selection-generation" | "--account" | "--permission"
        | "--yes" | "--spec-stdin" | "--revoke-at-google" | "--client-id" | "--client-secret-stdin"
        | "--clear-client-secret" | "sync" | "conditional_access_blocked" | "io" | "directory"
        | "people-read" | "shared_calendars" | "microsoft365_groups"
        | "https://myaccount.google.com/permissions" | "http://127.0.0.1" | "http://localhost"
        | "client_id" | "config.toml" | "workspace" | "broscribe integrations setup google --client-secret-stdin"
        | "native-disconnect" | "integration-revoke-open-google" | "discard-legacy-open-microsoft-graph"
        | "integration-login-google" | "integration-login-microsoft-graph" | "choose" | "more")
}

fn is_str_literal(expr: &Expr) -> bool {
    matches!(expr, Expr::Lit(lit) if matches!(lit.lit, Lit::Str(_)))
}

// Protocol data can be borrowed or converted to String/OsString at the call site.
fn string_value(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Lit(syn::ExprLit {
            lit: Lit::Str(s), ..
        }) => Some(s.value()),
        Expr::Reference(r) => string_value(&r.expr),
        Expr::MethodCall(call)
            if call.args.is_empty() && (call.method == "into" || call.method == "to_owned") =>
        {
            string_value(&call.receiver)
        }
        _ => None,
    }
}

// Accepted only as inputs to the named protocol operations, so the same
// words still fail the gate inside .child(), .label() and accessible names.
#[rustfmt::skip]
fn protocol_input(path: &str, operation: &str, arg: &Expr) -> bool {
    if !path.starts_with("views/activity/") && !path.starts_with("ui/kit/") && !matches!(path, "jobs/activity.rs" | "generation.rs" | "notify.rs" | "views/setup/mod.rs" | "views/settings/mod.rs" | "model_catalog.rs" | "state.rs") { return false; }
    // Optional codes arrive in comparisons or in the permission request.
    if let Expr::Call(call) = arg
        && matches!(operation, "compare" | "refresh_permissions")
        && path_last(&call.func).as_deref() == Some("Some") && call.args.len() == 1
    {
        return matches!((path, operation, string_value(&call.args[0]).as_deref()),
            ("views/setup/mod.rs", "compare", Some("confirmation_unconfirmed"))
            | ("views/setup/mod.rs", "refresh_permissions", Some("microphone" | "system_audio"))
            | ("views/settings/mod.rs", "compare", Some("speaker_embedding")));
    }
    let Some(value) = string_value(arg) else { return false };
    matches!((path, operation, value.as_str()),
        ("ui/kit/date_field.rs", "format", "%m/%d/%Y" | "%d/%m/%Y")
        | ("ui/kit/focus_scroll.rs", "aria_keyshortcuts", "ArrowUp ArrowDown PageUp PageDown Home End")
        | ("ui/kit/list_tab.rs", "compare", "tab")
        | ("model_catalog.rs", "compare", "cancelled" | "selection_changed" | "model_cache_has_other_files" | "ocr")
        | ("model_catalog.rs", "push", "--require-installed" | "--allow-unverified-license")
        | ("state.rs", "compare", "started" | "waiting")
        | ("state.rs", "get", "baseline")
        | ("views/settings/mod.rs", "compare", "asr" | "text_embedding" | "not_a_library")
        | ("views/settings/mod.rs", "remove", "retention" | "retention-days" | "library" | "word-list")
        | ("views/settings/mod.rs", "contains", "language")
        | ("views/settings/mod.rs", "count", "recordings" | "bytes" | "kept_for_live_jobs" | "kept_for_live_jobs_bytes"
            | "enrollment_files_removed" | "unreadable" | "unreadable_people" | "recordings_left_in_place" | "recording_files")
        | ("views/setup/mod.rs", "compare", "short_speech" | "low_level" | "sample.wav")
        | ("views/setup/mod.rs", "get", "confirmation")
        | ("views/setup/mod.rs", "permission_state", "microphone" | "system_audio")
        | ("views/setup/mod.rs", "push", "--confirm-file" | "--report-unconfirmed" | "--session"
            | "--keep-as-enrollment" | "--device" | "--spec-stdin" | "--lang" | "--save-as-meeting")
        | ("generation.rs", "strip_suffix", " (stale_transcript)")
        | ("generation.rs", "strip_prefix", "queue:")
        | ("generation.rs", "ends_with", " was interrupted; nothing was saved")
        | ("notify.rs", "compare", "__post_failed" | "__denied" | "not_found")
        | ("notify.rs", "starts_with", "failed-")
        | ("notify.rs", "get", "integration" | "recording_session" | "meeting_id")
        | ("views/activity/actions.rs", "compare", "--attempt" | "--yes" | "--instructions-stdin" | "pending" | "playback-cache")
        | ("views/activity/actions.rs", "starts_with", "queue:" | "setup-model-download:" | "setup-linux-ocr-download:")
        | ("jobs/activity.rs", "starts_with", "queue:")
        | ("views/activity/receipts.rs", "split_once", "{n}")
        | ("views/activity/actions.rs", "get", "pending")
        | ("views/activity/actions.rs" | "views/activity/model.rs", "starts_with", "daemon-recording:")
        | ("views/activity/actions.rs" | "views/activity/model.rs", "strip_prefix", "import-sheet:")
        | ("views/activity/model.rs", "compare", "--session" | "template" | "another language" | "In progress" | "and transcribing a recording"
            | "Waiting to retry" | "Waiting for the previous worker to release the job" | "Stopped" | "Done")
        | ("views/activity/model.rs", "starts_with", "cleanup-session:" | "discard-result:" | "daemon-discard:" | "daemon-issue:" | "retention after completion failed: ")
        | ("views/activity/model.rs", "strip_prefix", "Running " | "Translating to " | "Importing ")
        | ("views/activity/model.rs", "ends_with", "% complete"))
}

// Keep the exception on the declaration, including the wire text used to
// recognize stale edits. A matching sentence in a label is still a failure.
#[rustfmt::skip]
fn protocol_constant(path: &str, item: &syn::ItemConst) -> bool {
    matches!((path, item.ident.to_string().as_str(), string_value(&item.expr).as_deref()),
        ("ui/kit/list_tab.rs", "CONTEXT", Some("KitList"))
        | ("ui/kit/menu.rs", "CONTEXT", Some("KitMenu"))
        | ("ui/kit/menu.rs", "MENU_ID", Some("kit-menu"))
        | ("ui/select.rs", "AUTO_LANGUAGE_TAG", Some("auto"))
        | ("model_catalog.rs", "ROLE_VAD", Some("vad"))
        | ("model_catalog.rs", "ROLE_ASR", Some("asr"))
        | ("model_catalog.rs", "ROLE_DIARIZATION", Some("diarization"))
        | ("model_catalog.rs", "ROLE_SPEAKER_EMBEDDING", Some("speaker_embedding"))
        | ("model_catalog.rs", "ROLE_LIVE", Some("live"))
        | ("model_catalog.rs", "ROLE_TEXT_EMBEDDING", Some("text_embedding"))
        | ("model_catalog.rs", "INSTALLED", Some("installed"))
        | ("model_catalog.rs", "MISSING", Some("missing"))
        | ("model_catalog.rs", "CORRUPT_PREFIX", Some("corrupt:"))
        | ("views/settings/mod.rs", "SPEAKER_GROUPING_CONTROL", Some("speaker-grouping"))
        | ("views/settings/mod.rs", "PREFERRED_LANGUAGES_CONTROL", Some("preferred-languages"))
        | ("views/setup/mod.rs", "ASSISTANT_DONE", Some("assistant"))
        | ("views/setup/mod.rs", "CAPTURE_DIR", Some("setup-capture"))
        | ("views/setup/mod.rs", "LINUX_OCR_NAME", Some("Ocrs Tile OCR (Linux)"))
        | ("notify.rs", "RECORD", Some("record"))
        | ("notify.rs", "IGNORE", Some("ignore"))
        | ("notify.rs", "OPEN", Some("open"))
        | ("notify.rs", "DISMISS", Some("dismiss"))
        | ("notify.rs", "CAPTION_TIP", Some("caption-tip"))
        | ("notify.rs", "MENU_REFUSAL_PREFIX", Some("menu-command-unavailable-"))
        | ("notify.rs", "GENERATION_PREFIX", Some("generation-"))
        | ("notify.rs", "REAUTH_PREFIX", Some("integration-reauth-"))
        | ("notify.rs", "MAIN_WINDOW_CLOSED", Some("window-closed"))
        | ("notify.rs", "PANEL_CLOSED_WHILE_RECORDING", Some("still-recording"))
        | ("notify.rs", "UPDATE_AVAILABLE_PREFIX", Some("update-available-"))
        | ("notify.rs", "FINAL_PREFIX", Some("final-"))
        | ("jobs.rs", "TRANSCRIPT_EDIT_CHANGED", Some("the transcript changed; reload"))
        | ("views/review/mod.rs", "WAITING_ROW", Some("review-row"))
        | ("views/review/mod.rs", "DISMISSED_ROW", Some("review-dismissed"))
        | ("views/review/mod.rs", "PREVIEW_SAMPLE_PREFIX", Some("identify/"))
        | ("views/review/focus.rs", "REFERENCE_PREFIX", Some("identify-reference/"))
        | ("views/activity/model.rs", "CLEANUP_ROW", Some("cleanup-"))
        | ("views/activity/model.rs", "WORKER_STARTING_ROW", Some("worker-starting"))
        | ("views/review/focus/waveform.rs", "STOP", Some("review sample waveform complete"))
        | ("views/meeting/mod.rs", "VOICE_REVIEW_LINE_PREFIX", Some("voice-review-line-"))
        | ("views/meeting/mod.rs", "REFERENCE_VOICE_PREFIX", Some("reference-voice-"))
        | ("views/meeting/saved_transcript.rs", "EDIT_PREVIEW_KEY", Some("edit-preview-line"))
        | ("views/meeting/saved_transcript.rs", "SPLIT_PREVIEW_FIRST_KEY", Some("split-preview-first"))
        | ("views/meeting/saved_transcript.rs", "SPLIT_PREVIEW_SECOND_KEY", Some("split-preview-second")))
}

// Stable control IDs and service refusals classified by code before rendering.
#[rustfmt::skip]
fn protocol_field(path: &str, owner: Option<&str>, field: &syn::FieldValue) -> bool {
    let Some("Service" | "Marker" | "SampleKeyboard" | "SystemCheckSpec" | "UseModelRequest" | "Self") = owner else { return false };
    let syn::Member::Named(name) = &field.member else { return false };
    if path == "ui/kit.rs" && owner == Some("Self") && name == "headings"
        && let Expr::Array(ids) = &field.expr {
        return ids.elems.iter().all(|id| matches!(string_value(id).as_deref(), Some("what-goes" | "what-changes" | "what-stays")));
    }
    let Some(value) = string_value(&field.expr) else { return false };
    matches!((path, owner, name.to_string().as_str(), value.as_str()),
        ("ui/kit.rs", Some("Self"), "irreversible_id", "confirmation-irreversible")
        | ("state.rs", Some("Self"), "code", "cancelled")
        | ("state.rs", Some("Self"), "user_text", "Settings reload was cancelled.")
        | ("views/settings/mod.rs", Some("SystemCheckSpec"), "id", "microphone" | "system_audio" | "accessibility" | "notifications")
        | ("views/settings/mod.rs", Some("Service"), "code", "cancelled" | "not_a_library")
        | ("views/settings/mod.rs", Some("Service"), "message", "superseded")
        | ("views/setup/mod.rs", Some("UseModelRequest"), "role", "asr")
        | ("views/actions/data.rs", Some("Service"), "code", "actions_index_missing" | "action_changed")
        | ("views/actions/data.rs", Some("Service"), "message",
            "The library index is missing or incomplete." | "The action changed."
            | "This action item changed. Check its current status and try again.")
        | ("views/review/identity.rs", Some("Service"), "code",
            "review_selection_changed" | "review_pending_merge_changed" | "review_duplicate_changed")
        | ("views/review/mod.rs", Some("Service"), "code", "review_suggestion_changed")
        | ("views/meeting/history.rs", Some("Service"), "code", "meeting_edit_changed")
        | ("views/meeting/history.rs", Some("Service"), "message", "The edited value changed.")
        | ("views/meeting/mod.rs", Some("Service"), "code",
            "review_suggestion_changed" | "review_profile_changed" | "identity_edit_changed")
        | ("views/meeting/mod.rs", Some("Service"), "message",
            "The suggestion changed; review it again."
            | "Your profile changed. Choose the voice again."
            | "The identification changed. Check it again."
            | "the player was taken over")
        | ("views/meeting/saved_transcript.rs", Some("Marker"), "icon",
            "icons/bookmark.svg" | "icons/sticky-note.svg")
        | ("views/meeting/speakers.rs", Some("SampleKeyboard"), "context", "SpeakerList"))
}

fn is_keystroke_literal(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Lit(lit)
            if matches!(
                &lit.lit,
                Lit::Str(s) if !s.value().is_empty() && s.value().is_ascii() && !s.value().chars().any(char::is_whitespace)
            )
    )
}

fn expr_attrs(expr: &Expr) -> Option<&[syn::Attribute]> {
    match expr {
        Expr::Array(e) => Some(&e.attrs),
        Expr::Assign(e) => Some(&e.attrs),
        Expr::Async(e) => Some(&e.attrs),
        Expr::Binary(e) => Some(&e.attrs),
        Expr::Block(e) => Some(&e.attrs),
        Expr::Break(e) => Some(&e.attrs),
        Expr::Call(e) => Some(&e.attrs),
        Expr::Cast(e) => Some(&e.attrs),
        Expr::Closure(e) => Some(&e.attrs),
        Expr::Const(e) => Some(&e.attrs),
        Expr::Continue(e) => Some(&e.attrs),
        Expr::Field(e) => Some(&e.attrs),
        Expr::ForLoop(e) => Some(&e.attrs),
        Expr::Group(e) => Some(&e.attrs),
        Expr::If(e) => Some(&e.attrs),
        Expr::Index(e) => Some(&e.attrs),
        Expr::Let(e) => Some(&e.attrs),
        Expr::Lit(e) => Some(&e.attrs),
        Expr::Loop(e) => Some(&e.attrs),
        Expr::Macro(e) => Some(&e.attrs),
        Expr::Match(e) => Some(&e.attrs),
        Expr::MethodCall(e) => Some(&e.attrs),
        Expr::Paren(e) => Some(&e.attrs),
        Expr::Path(e) => Some(&e.attrs),
        Expr::Range(e) => Some(&e.attrs),
        Expr::Reference(e) => Some(&e.attrs),
        Expr::Repeat(e) => Some(&e.attrs),
        Expr::Return(e) => Some(&e.attrs),
        Expr::Struct(e) => Some(&e.attrs),
        Expr::Try(e) => Some(&e.attrs),
        Expr::Tuple(e) => Some(&e.attrs),
        Expr::Unary(e) => Some(&e.attrs),
        Expr::Unsafe(e) => Some(&e.attrs),
        Expr::While(e) => Some(&e.attrs),
        Expr::Yield(e) => Some(&e.attrs),
        _ => None,
    }
}

impl<'ast> Visit<'ast> for HardcodedUiVisitor<'_> {
    fn visit_attribute(&mut self, _: &'ast syn::Attribute) {}

    fn visit_abi(&mut self, _: &'ast syn::Abi) {}

    fn visit_expr(&mut self, expr: &'ast Expr) {
        if expr_attrs(expr).is_some_and(test_only) {
            return;
        }
        visit::visit_expr(self, expr);
    }

    fn visit_item(&mut self, item: &'ast Item) {
        let attrs = match item {
            Item::Const(i) => Some(&i.attrs),
            Item::Enum(i) => Some(&i.attrs),
            Item::ExternCrate(i) => Some(&i.attrs),
            Item::Fn(i) => Some(&i.attrs),
            Item::ForeignMod(i) => Some(&i.attrs),
            Item::Impl(i) => Some(&i.attrs),
            Item::Macro(i) => Some(&i.attrs),
            Item::Mod(i) => Some(&i.attrs),
            Item::Static(i) => Some(&i.attrs),
            Item::Struct(i) => Some(&i.attrs),
            Item::Trait(i) => Some(&i.attrs),
            Item::TraitAlias(i) => Some(&i.attrs),
            Item::Type(i) => Some(&i.attrs),
            Item::Union(i) => Some(&i.attrs),
            Item::Use(i) => Some(&i.attrs),
            _ => None,
        };
        if attrs.is_some_and(|a| test_only(a)) {
            return;
        }
        // Only Step::id returns the saved step names. Check every other method.
        if self.path == "views/setup/mod.rs"
            && let Item::Impl(block) = item
            && type_name(&block.self_ty).as_deref() == Some("Step")
        {
            for member in &block.items {
                if let syn::ImplItem::Fn(method) = member
                    && method.sig.ident == "id"
                {
                    self.visit_allowlisted_block(&method.block);
                } else {
                    self.visit_impl_item(member);
                }
            }
            return;
        }
        // Each entry is either a wire value or an ID followed by localized keys.
        if let Item::Const(c) = item
            && let Expr::Array(items) = c.expr.as_ref()
            && matches!(
                (self.path, c.ident.to_string().as_str()),
                ("ui/select.rs", "AUTOMATIC_SEARCH_TERMS")
                    | ("views/settings/mod.rs", "MODEL_ROLES")
                    | (
                        "views/setup/mod.rs",
                        "DETECT_POLICIES" | "VOICE_LANGUAGES" | "SETUP_LABELS" | "ECHO_HANDLINGS"
                    )
            )
        {
            for entry in &items.elems {
                self.visit_allowlisted_string_expr(entry);
            }
            return;
        }
        if let Item::Const(c) = item
            && protocol_constant(self.path, c)
        {
            return;
        }
        if self.path == "views/panel/mod.rs"
            && matches!(item, Item::Const(c) if c.ident == "OVERLAY_NOTICE_ID")
        {
            return;
        }
        if self.path == "ui/keymap.rs"
            && let Item::Const(c) = item
            && matches!(
                c.ident.to_string().as_str(),
                "STARTUP_ERROR" | "TRANSIENT_EDITORS" | "CANCELABLE_SURFACE"
            )
        {
            return;
        }
        visit::visit_item(self, item);
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        let attrs = match item {
            syn::ImplItem::Const(i) => Some(&i.attrs),
            syn::ImplItem::Fn(i) => Some(&i.attrs),
            syn::ImplItem::Type(i) => Some(&i.attrs),
            syn::ImplItem::Macro(i) => Some(&i.attrs),
            _ => None,
        };
        if attrs.is_some_and(|a| test_only(a)) {
            return;
        }
        visit::visit_impl_item(self, item);
    }

    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        match stmt {
            Stmt::Local(l) if test_only(&l.attrs) => return,
            Stmt::Macro(m) if test_only(&m.attrs) => return,
            _ => {}
        }
        visit::visit_stmt(self, stmt);
    }

    fn visit_item_fn(&mut self, func: &'ast syn::ItemFn) {
        if test_only(&func.attrs) {
            return;
        }
        if matches!(
            (self.path, func.sig.ident.to_string().as_str()),
            (
                "views/review/identity_checks.rs",
                "group_id" | "naming_id" | "check_prefix"
            ) | (
                "views/activity/model.rs",
                "group_band_id" | "button_element_id"
            ) | ("model_catalog.rs", "normalize_lang_tag")
        ) {
            self.visit_allowlisted_block(&func.block);
            return;
        }
        let prev = self.in_shortcuts_fn;
        if func.sig.ident == "shortcuts" {
            self.in_shortcuts_fn = true;
        }
        visit::visit_item_fn(self, func);
        self.in_shortcuts_fn = prev;
    }

    fn visit_impl_item_fn(&mut self, method: &'ast syn::ImplItemFn) {
        if test_only(&method.attrs) {
            return;
        }
        if matches!(
            (self.path, method.sig.ident.to_string().as_str()),
            ("ui/kit/date_field.rs" | "ui/kit/list_tab.rs", "id") | ("ui/kit.rs", "glyph_path")
        ) {
            self.visit_allowlisted_block(&method.block);
            return;
        }
        if (self.path == "ui/sidebar.rs" && method.sig.ident == "icon_selector")
            || (matches!(self.path, "ui/sidebar.rs" | "views/search/render.rs")
                && method.sig.ident == "id")
        {
            return;
        }
        let prev = self.in_shortcuts_fn;
        if method.sig.ident == "shortcuts" {
            self.in_shortcuts_fn = true;
        }
        visit::visit_impl_item_fn(self, method);
        self.in_shortcuts_fn = prev;
    }

    fn visit_item_macro(&mut self, mac: &'ast syn::ItemMacro) {
        if mac.mac.path.is_ident("macro_rules") || test_only(&mac.attrs) {
            return;
        }
        self.visit_macro(&mac.mac);
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        if let Some(init) = &local.init {
            match (self.path, pat_ident_name(&local.pat).as_deref()) {
                (
                    "views/people/own_voice.rs"
                    | "views/people/sections.rs"
                    | "views/review/live_conflicts.rs",
                    Some("key"),
                ) if matches!(init.expr.as_ref(), Expr::MethodCall(call)
                        if call.method == "into" && matches!(call.receiver.as_ref(), Expr::Macro(m) if m.mac.path.is_ident("format"))) =>
                {
                    // Stable sample playback keys, never the clip label.
                    self.visit_allowlisted_string_expr(&init.expr);
                    return;
                }
                ("views/people/mod.rs", Some("named")) => {
                    self.visit_i18n_fmt_args(&init.expr);
                    return;
                }
                _ => {}
            }
        }
        if test_only(&local.attrs) {
            return;
        }
        if self.path == "views/panel/view/render.rs"
            && let Some(init) = &local.init
            && pat_ident_name(&local.pat).is_some_and(|name| {
                matches!(
                    name.as_str(),
                    "id" | "selector"
                        | "row_id"
                        | "undo_group_id"
                        | "grace"
                        | "controls"
                        | "open_scope"
                )
            })
        {
            self.visit_allowlisted_string_expr(&init.expr);
            return;
        }
        if matches!(
            self.path,
            "views/search/render.rs" | "views/today/render/now.rs"
        ) && pat_ident_name(&local.pat).as_deref() == Some("id")
            && let Some(init) = &local.init
        {
            self.visit_allowlisted_string_expr(&init.expr);
            return;
        }
        if self.path == "views/actions/render.rs"
            && let Some(init) = &local.init
        {
            // Generated row identifiers share a tuple with the spoken label.
            // Only the identifier is exempt. Check the label as usual.
            if matches!(&local.pat, syn::Pat::Tuple(tuple) if tuple.elems.first().and_then(pat_ident_name).as_deref() == Some("id"))
                || pat_ident_name(&local.pat)
                    .is_some_and(|name| matches!(name.as_str(), "id" | "shortcuts"))
            {
                self.visit_allowlisted_string_expr(&init.expr);
                return;
            }
        }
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

    fn visit_expr_tuple(&mut self, tuple: &'ast syn::ExprTuple) {
        // Stable key bindings and element ID suffixes, never the text they accompany.
        if self.path.starts_with("ui/kit") && tuple.elems.len() == 2 {
            let first = &tuple.elems[0];
            let second = &tuple.elems[1];
            if self.path == "ui/kit.rs" {
                match (
                    string_value(first).as_deref(),
                    string_value(second).as_deref(),
                ) {
                    (Some("cmd-]"), Some("cmd-[")) | (Some("ctrl-]"), Some("ctrl-[")) => return,
                    (Some("tab" | "shift-tab"), _) => return self.visit_expr(second),
                    _ => {}
                }
            }
            if matches!(
                (self.path, string_value(second).as_deref()),
                ("ui/kit/focus_scroll.rs", Some("tab" | "reveal"))
                    | ("ui/kit/layers.rs", Some("layer"))
            ) {
                self.visit_expr(first);
                return;
            }
        }
        // Forget kind, button ID, note ID, then the two captions and focus handle.
        if self.path == "views/people/sections.rs"
            && tuple.elems.len() == 6
            && matches!(
                path_tail_two(&tuple.elems[0]).as_deref(),
                Some("ForgetKind::Voice" | "ForgetKind::Person")
            )
        {
            for arg in tuple.elems.iter().skip(3) {
                self.visit_expr(arg);
            }
            return;
        }
        // A control's ID may precede its name and sort hint. Check the
        // remaining members even when the first is a known selector.
        if let Some(Expr::Lit(l)) = tuple.elems.first()
            && let Lit::Str(s) = &l.lit
            && matches!(
                (self.path, s.value().as_str()),
                (
                    "views/meeting/overview.rs",
                    "sort-action-owner" | "sort-action-due"
                ) | ("views/meeting/mod.rs", "voice-review-other")
                    | (
                        "views/setup/mod.rs",
                        "setup-linux-ocr-download" | "setup-model-download" | "voice" | "needed"
                    )
                    | ("views/today/render/next.rs", "auto" | "ask" | "never")
                    | (
                        "views/library/render.rs",
                        "person" | "tag" | "app" | "source" | "date" | "count"
                    )
                    | (
                        "views/panel/view/render.rs",
                        "track-explanation" | "recording-details-scroll" | "live-page-scroll"
                    )
            )
        {
            for elem in tuple.elems.iter().skip(1) {
                self.visit_expr(elem);
            }
            return;
        }
        if self.path.starts_with("views/setup/render/")
            && matches!(tuple.elems.first(), Some(Expr::Lit(l)) if matches!(&l.lit, Lit::Str(s)
                if s.value().starts_with("setup-welcome-") || matches!(s.value().as_str(),
                    "setup-model-privacy" | "setup-model-later" | "voice-retry-confirm" | "voice-confirm")))
        {
            for elem in tuple.elems.iter().skip(1) {
                self.visit_expr(elem);
            }
            return;
        }
        visit::visit_expr_tuple(self, tuple);
    }

    fn visit_expr_struct(&mut self, st: &'ast syn::ExprStruct) {
        let struct_name = st.path.segments.last().map(|s| s.ident.to_string());
        for field in &st.fields {
            if protocol_field(self.path, struct_name.as_deref(), field) {
                continue;
            }
            let panel_id = self.path.starts_with("views/panel/")
                && match struct_name.as_deref() {
                    Some("DiscardItemIds") => true,
                    Some("LiveRowAction") => {
                        matches!(&field.member, syn::Member::Named(id) if id == "id" || id == "shortcut")
                    }
                    Some("CompactIconButton") => {
                        matches!(&field.member, syn::Member::Named(id) if id == "id")
                    }
                    Some("NotificationAction") => {
                        matches!(&field.member, syn::Member::Named(id) if id == "action")
                    }
                    _ => false,
                };
            let is_allowed = panel_id
                || (self.path == "views/setup/mod.rs"
                    && struct_name.as_deref() == Some("CaptureSample")
                    && matches!(&field.member, syn::Member::Named(id) if id == "purpose"))
                || (self.path == "views/activity/actions.rs"
                    && struct_name.as_deref() == Some("DiscardItemIds"))
                || (self.path == "views/activity/model.rs"
                    && struct_name.as_deref() == Some("ActivityItem")
                    && matches!(&field.member, syn::Member::Named(id) if id == "id"))
                || (self.path.starts_with("views/setup/render/")
                    && struct_name.as_deref() == Some("StepAction")
                    && matches!(&field.member, syn::Member::Named(id) if id == "id"))
                || (self.path.starts_with("views/review/")
                    && struct_name.as_deref() == Some("SampleKeyboard")
                    && matches!(&field.member, syn::Member::Named(id) if id == "context"))
                || (struct_name.as_deref() == Some("Shortcut")
                    && matches!(
                        &field.member,
                        syn::Member::Named(id) if id == "keys" || id == "context"
                    ))
                || (matches!(
                    struct_name.as_deref(),
                    Some("NotificationRequest" | "FilterPicker")
                ) && matches!(&field.member, syn::Member::Named(id) if id == "id"));
            if is_allowed {
                self.visit_allowlisted_string_expr(&field.expr);
            } else {
                self.visit_expr(&field.expr);
            }
        }
        if let Some(rest) = &st.rest {
            self.visit_expr(rest);
        }
    }

    fn visit_expr_match(&mut self, expr: &'ast syn::ExprMatch) {
        // Only the patterns are protocol values. Check guards and bodies.
        if self.app_wide
            || matches!(
                self.path,
                "ui/kit/date_field.rs"
                    | "generation.rs"
                    | "notify.rs"
                    | "state.rs"
                    | "model_catalog.rs"
                    | "views/setup/mod.rs"
                    | "views/settings/mod.rs"
                    | "views/today/mod.rs"
                    | "views/settings/maintenance.rs"
                    | "views/settings/update.rs"
                    | "views/settings/uninstall.rs"
                    | "views/activity/receipts.rs"
                    | "views/activity/cleanup.rs"
                    | "views/activity/actions.rs"
                    | "views/activity/model.rs"
                    | "views/settings/agents.rs"
                    | "views/settings/integrations.rs"
            )
            || matches!(
                self.path,
                "views/review/mod.rs" | "views/review/focus.rs" | "views/review/short_reviews.rs"
            )
            || self.path.starts_with("views/panel/")
            || (self.path == "views/about.rs"
                && path_last(&expr.expr).as_deref() == Some("license"))
            || (self.path == "views/people/mod.rs"
                && matches!(expr.expr.as_ref(), Expr::MethodCall(call)
                if call.method == "as_str" && (path_last(&call.receiver).as_deref() == Some("message")
                || matches!(call.receiver.as_ref(), Expr::Field(f) if matches!(&f.member, syn::Member::Named(n) if n == "key")))))
            || (self.path == "views/search/read.rs"
                && path_last(&expr.expr).as_deref() == Some("note"))
            || (self.path == "views/search/mod.rs"
                && matches!(expr.expr.as_ref(), Expr::Tuple(pair)
                    if pair.elems.first().and_then(path_last).as_deref() == Some("direction")))
            || expr_is_keystroke_key(&expr.expr)
            || expr_is_error_code(&expr.expr)
            || (self.path == "notify/words.rs"
                && matches!(expr.expr.as_ref(), Expr::Path(p) if p.path.is_ident("code")))
        {
            self.visit_expr(&expr.expr);
            for arm in &expr.arms {
                if self.app_wide && test_only(&arm.attrs) {
                    continue;
                }
                if let Some((_, guard)) = &arm.guard {
                    self.visit_expr(guard);
                }
                self.visit_expr(&arm.body);
            }
            return;
        }
        visit::visit_expr_match(self, expr);
    }

    fn visit_expr_index(&mut self, expr: &'ast syn::ExprIndex) {
        self.visit_expr(&expr.expr);
        if matches!(
            &*expr.index,
            Expr::Lit(lit)
                if matches!(
                    &lit.lit,
                    Lit::Str(s)
                        if !s.value().is_empty()
                            && s.value()
                                .bytes()
                                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                )
        ) {
            return;
        }
        self.visit_expr(&expr.index);
    }

    fn visit_expr_binary(&mut self, expr: &'ast syn::ExprBinary) {
        if matches!(expr.op, syn::BinOp::Eq(_) | syn::BinOp::Ne(_)) {
            if (self.path == "views/today/render/now.rs"
                && matches!(
                    (
                        path_last(&expr.left).as_deref(),
                        string_value(&expr.right).as_deref()
                    ),
                    (Some("record"), Some("record"))
                        | (Some("retry"), Some("retry"))
                        | (Some("flag"), Some("--session"))
                ))
                || protocol_input(self.path, "compare", &expr.right)
                || (self.path == "views/today/mod.rs"
                    && matches!(expr.left.as_ref(), Expr::Field(f) if matches!(&f.member, syn::Member::Named(n) if n == "code"))
                    && string_value(&expr.right).as_deref() == Some("library_changed"))
                || (self.path == "views/delete_meeting.rs"
                    && matches!(
                        string_value(&expr.right).as_deref(),
                        Some("deleted" | "dismissed" | "cleanup_pending" | "library_busy")
                    ))
                || (self.path == "views/removal_result.rs"
                    && string_value(&expr.right).as_deref() == Some("wav"))
                || (self.path == "views/review/identity.rs"
                    && expr_is_error_code(&expr.left)
                    && matches!(
                        string_value(&expr.right).as_deref(),
                        Some(
                            "review_selection_changed" | "invalid_input" | "identity_edit_changed"
                        )
                    ))
                || (self.path == "views/meeting/history.rs"
                    && expr_is_error_code(&expr.left)
                    && string_value(&expr.right).as_deref() == Some("meeting_edit_changed"))
                || (self.path == "views/meeting/speakers.rs"
                    && path_last(&expr.left).as_deref() == Some("key")
                    && string_value(&expr.right).as_deref() == Some("pagedown"))
                || (self.path == "views/people/mod.rs"
                    && matches!(expr.left.as_ref(), Expr::Field(f) if matches!(&f.member, syn::Member::Named(n) if n == "key"))
                    && string_value(&expr.right).as_deref() == Some("space"))
                || (self.path == "views/search/mod.rs"
                    && path_last(&expr.left).as_deref() == Some("direction")
                    && string_value(&expr.right).as_deref() == Some("home"))
                || (self.path == "views/search/read.rs"
                    && matches!(expr.left.as_ref(), Expr::Field(f)
                        if matches!(&f.member, syn::Member::Named(n) if n == "code"))
                    && string_value(&expr.right).as_deref() == Some("cancelled"))
            {
                self.visit_expr(&expr.left);
                return;
            }
            // The panel compares JSON status fields and dispatches keystrokes by name.
            if self.path.starts_with("views/panel/")
                && is_str_literal(&expr.right)
                && (matches!(expr.left.as_ref(), Expr::Index(field)
                    if matches!(field.index.as_ref(), Expr::Lit(literal)
                        if matches!(&literal.lit, Lit::Str(key) if matches!(key.value().as_str(), "status" | "cleanup"))))
                    || (self.path == "views/panel/view.rs"
                        && path_last(&expr.left).as_deref() == Some("key")))
            {
                self.visit_expr(&expr.left);
                return;
            }
            if expr_is_keystroke_key(&expr.left) && is_str_literal(&expr.right) {
                self.visit_expr(&expr.left);
                return;
            }
            if expr_is_keystroke_key(&expr.right) && is_str_literal(&expr.left) {
                self.visit_expr(&expr.right);
                return;
            }
        }
        visit::visit_expr_binary(self, expr);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        // The recording preview matches a closed list of notification ID prefixes.
        if self.path == "notify.rs"
            && call.method == "iter"
            && let Expr::Array(prefixes) = call.receiver.as_ref()
            && prefixes.elems.iter().all(|e| {
                matches!(
                    string_value(e).as_deref(),
                    Some(
                        "stopped-"
                            | "auto-stopped-"
                            | "failed-"
                            | "disk-low-"
                            | "autorecord-"
                            | "recording-"
                            | "still-recording"
                    )
                )
            })
        {
            return;
        }
        self.visit_expr(&call.receiver);
        let method = call.method.to_string();
        if call.args.len() == 1 && protocol_input(self.path, &method, &call.args[0]) {
            return;
        }
        if self.path == "ui/kit/menu.rs"
            && method == "unwrap_or_else"
            && let Some(Expr::Closure(fallback)) = call.args.first()
            && matches!(
                string_value(&fallback.body).as_deref(),
                Some("kit-menu-button" | "kit-context-menu")
            )
        {
            return;
        }
        if self.path == "state.rs"
            && method == "set_local_items"
            && call.args.first().and_then(string_value).as_deref() == Some("imports")
        {
            for arg in call.args.iter().skip(1) {
                self.visit_expr(arg);
            }
            return;
        }
        if self.path == "views/activity/actions.rs" && call.args.len() == 1 {
            if method == "push"
                && path_last(&call.receiver).as_deref() == Some("confirmed_command")
                && string_value(&call.args[0]).as_deref() == Some("--yes")
            {
                return;
            }
            if method == "extend"
                && path_last(&call.receiver).as_deref() == Some("command")
                && let Expr::Array(argv) = &call.args[0]
                && argv.elems.first().and_then(string_value).as_deref() == Some("--confirm-discard")
            {
                for arg in argv.elems.iter().skip(1) {
                    self.visit_expr(arg);
                }
                return;
            }
        }
        if self.path == "views/review/identity_checks.rs"
            && method == "starts_with"
            && call.args.len() == 1
            && string_value(&call.args[0]).as_deref() == Some("identity-check/")
        {
            return;
        }
        // A protocol verb in a visible button label is still UI copy.
        if matches!(
            method.as_str(),
            "label" | "accessibility_label" | "aria_label" | "placeholder"
        ) && let Some(Expr::Lit(syn::ExprLit {
            lit: Lit::Str(text),
            ..
        })) = call.args.first()
            && match self.path {
                "views/import_sheet.rs" | "views/import_sheet/transcript.rs" => {
                    import_protocol_literal(self.path, &text.value(), "hardcoded UI string")
                }
                "views/meeting/recording_actions.rs" => recording_protocol_literal(&text.value()),
                path if path.starts_with("views/library/") => {
                    library_protocol_literal(path, &text.value())
                }
                "views/generate.rs" => generation_protocol_literal(&text.value()),
                "views/meeting/templates.rs" => text.value() == "template",
                "views/meeting/header.rs" => text.value() == "reprocess",
                "views/settings/providers.rs" | "views/settings/templates.rs" => {
                    settings_protocol_literal(self.path, &text.value(), "hardcoded UI string")
                }
                _ => false,
            }
        {
            self.flag_literal(
                text.span().start().line,
                &text.value(),
                "hardcoded UI string",
            );
        }
        // Deletion appends a preview token and the selected disposition to argv.
        if self.path == "views/delete_meeting.rs"
            && method == "extend"
            && path_last(&call.receiver).as_deref() == Some("args")
            && let Some(Expr::Array(argv)) = call.args.first()
        {
            for arg in &argv.elems {
                self.visit_allowlisted_string_expr(arg);
            }
            return;
        }
        // Review's private helpers take an element ID first. The second
        // argument of identity_play is the playback key, never its caption.
        let review = self.path.starts_with("views/review/");
        let speaker = self.path == "views/meeting/speakers.rs";
        let transcript = self.path == "views/meeting/saved_transcript.rs";
        let clip_ids = self.path == "views/people/sections.rs" && method == "kept_clip_button";
        let allow_arg0 = clip_ids
            || (self.path == "views/settings/mod.rs"
                && (matches!(method.as_str(), "report_setting" | "begin_save" | "finish_save_cause")
                    || (method == "insert" && matches!(call.receiver.as_ref(), Expr::Field(f)
                        if matches!(&f.member, syn::Member::Named(n) if n == "setting_notices")))))
            || (method == "refresh_permissions" && call.args.first().is_some_and(|arg| protocol_input(self.path, &method, arg)))
            || (review
                && matches!(
                    method.as_str(),
                    "decision_button" | "identity_play" | "identify_list" | "aria_keyshortcuts"
                ))
            || ((review || speaker)
                && matches!(method.as_str(), "line" | "status")
                && path_last(&call.receiver).as_deref() == Some("samples"))
            || (self.path == "views/review/render/row.rs"
                && method == "render"
                && path_last(&call.receiver).as_deref() == Some("popover"))
            || (self.path == "views/actions/render.rs" && method == "person")
            || (self.path == "views/search/render.rs"
                && matches!(method.as_str(), "failure" | "action_row" | "aria_keyshortcuts"))
            // Search matches CLI fallback notes but displays only a local key.
            || (self.path == "views/search/read.rs"
                && method == "contains"
                && path_last(&call.receiver).as_deref() == Some("note"))
            || (self.path == "views/generate.rs" && method == "live_id")
            || ((speaker || transcript || self.path == "views/person_picker.rs")
                && method == "aria_keyshortcuts")
            || (speaker
                && matches!(
                    method.as_str(),
                    "sample_button" | "reference_voice_button" | "reference_voice_status"
                ))
            || (speaker
                && method == "buttons"
                && path_last(&call.receiver).as_deref() == Some("samples"))
            || (transcript && matches!(method.as_str(), "group" | "group_hover"))
            || (transcript
                && method == "content"
                && path_last(&call.receiver).as_deref() == Some("marker"))
            || (transcript
                && method == "contains"
                && matches!(call.receiver.as_ref(), Expr::Field(f) if matches!(&f.member, syn::Member::Named(n) if n == "followup_warnings"))
                && matches!(
                    call.args.first().and_then(string_value).as_deref(),
                    Some(
                        "meeting_save_incomplete"
                            | "index_refresh_failed"
                            | "voice_refresh_pending"
                    )
                ))
            || (self.path == "views/removal_result.rs" && method == "get"
                && path_last(&call.receiver).as_deref() == Some("report"))
            || (matches!(self.path, "views/delete_meeting.rs" | "views/export.rs" | "views/people/mod.rs")
                && method == "push"
                && path_last(&call.receiver).as_deref() == Some("args"))
            || (self.path == "views/meeting/mod.rs"
                && method == "push"
                && path_last(&call.receiver).as_deref() == Some("args")
                && call.args.first().and_then(string_value).as_deref() == Some("--clear"))
            || ((speaker || transcript || self.path.starts_with("views/panel/"))
                && method == "render"
                && (matches!(call.receiver.as_ref(),Expr::Field(f) if matches!(&f.member, syn::Member::Named(n) if n=="popover"))
                    || path_last(&call.receiver).as_deref() == Some("popover")))
            || (self.path.starts_with("views/panel/")
                && matches!(
                    method.as_str(),
                    "transcript_row_frame" | "retry_button" | "aria_keyshortcuts"
                ))
            || (self.path.starts_with("views/setup/render/")
                && matches!(
                    method.as_str(),
                    "open_system_setup_settings"
                        | "settings_error_line"
                        | "system_settings_button"
                        | "step_summary"
                        | "try_voice_status"
                        | "group"
                        | "group_hover"
                ))
            || (self.path == "views/today/render/next.rs"
                && ((method == "line" && path_last(&call.receiver).as_deref() == Some("feedback"))
                    || (method == "render" && matches!(call.receiver.as_ref(), Expr::Field(f)
                        if matches!(&f.member, syn::Member::Named(n) if n == "policy_popover")))))
            || (self.path == "views/today/render/library.rs"
                && (method == "start_button"
                    || (method == "line" && path_last(&call.receiver).as_deref() == Some("feedback"))))
            || (self.path == "views/today/render/now.rs" && matches!(method.as_str(), "recording_button" | "start_button"))
            || (self.path == "views/people/render.rs" && method == "render"
                && call.args.first().and_then(string_value).as_deref() == Some("person-more-popover"))
            || (matches!(self.path, "views/people/render.rs" | "views/people/sections.rs")
                && method == "record_voice_button")
            || (self.path == "views/library/render.rs" && method == "clear_filters_button")
            || matches!(
                method.as_str(),
                "id" | "aria_id"
                    | "focus_trap"
                    | "key_context"
                    | "scroll_body"
                    | "scroll_text_body"
                    | "settings_link"
                    | "apply_setting"
                    | "try_apply_setting"
                    | "setting_notice"
                    | "use_keyed_state"
                    | "arg"
                    | "args"
                    | "env"
                    | "expect"
            )
            || (matches!(method.as_str(), "contains" | "insert" | "remove")
                && receiver_looks_like_saving(&call.receiver))
            || (method == "contains"
                && path_last(&call.receiver)
                    .is_some_and(|ident| matches!(ident.as_str(), "context" | "ctx")))
            || (method == "join" && receiver_looks_like_path(&call.receiver));
        let allow_arg1 = clip_ids
            || (review && method == "identity_play")
            || ((speaker || transcript)
                && matches!(method.as_str(), "edit_line" | "naming_edit_line"))
            || (self.path == "views/meeting/overview.rs" && method == "edit_line")
            || matches!(method.as_str(), "binding_for" | "hold_banner");
        let allow_arg2 = clip_ids || method == "tooltip_with_action";
        let allow_icon_path = method == "path"
            && matches!(
                call.args.first(),
                Some(Expr::Lit(lit)) if matches!(&lit.lit, Lit::Str(s) if s.value().starts_with("icons/"))
            );

        for (idx, arg) in call.args.iter().enumerate() {
            if idx == 0 && method == "debug_selector" {
                self.visit_allowlisted_debug_selector(arg);
            } else if (idx == 0 && (allow_arg0 || allow_icon_path))
                || (idx == 1 && allow_arg1)
                || (idx == 2 && allow_arg2)
            {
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
        if self.path == "views/setup/mod.rs" && call.args.len() == 2 {
            match last.as_deref() {
                Some("unique_name") if is_str_literal(&call.args[0]) => {
                    self.visit_expr(&call.args[1]);
                    return;
                }
                Some("unsendable_path")
                    if string_value(&call.args[1]).as_deref() == Some("used") =>
                {
                    self.visit_expr(&call.args[0]);
                    return;
                }
                _ => {}
            }
        }
        if last.as_deref() == Some("count")
            && call.args.len() == 1
            && protocol_input(self.path, "count", &call.args[0])
        {
            return;
        }
        if self.path == "generation.rs"
            && last.as_deref() == Some("input_text")
            && call.args.len() == 2
            && matches!(
                string_value(&call.args[1]).as_deref(),
                Some("provider" | "model")
            )
        {
            self.visit_expr(&call.args[0]);
            return;
        }
        if self.path == "views/activity/actions.rs"
            && tail.as_deref() == Some("CliError::answered")
            && call.args.len() == 2
            && string_value(&call.args[0]).as_deref() == Some("not_found")
            && string_value(&call.args[1]).as_deref()
                == Some("The original generation instructions are unavailable.")
        {
            return;
        }
        if self.path == "views/activity/model.rs"
            && tail.as_deref() == Some("ActivityAction::cli")
            && call.args.len() == 2
            && let Expr::Array(argv) = &call.args[1]
            && argv.elems.first().and_then(string_value).as_deref() == Some("show")
        {
            self.visit_expr(&call.args[0]);
            for arg in argv.elems.iter().skip(1) {
                self.visit_expr(arg);
            }
            return;
        }

        if self.path == "learning.rs"
            && last.as_deref() == Some("id")
            && call.args.len() == 1
            && matches!(
                string_value(&call.args[0]).as_deref(),
                Some("outcome" | "line" | "error")
            )
        {
            return;
        }

        // Picker and parser diagnostics. The form translates the failure by field.
        if self.path == "views/import_sheet.rs"
            && last.as_deref() == Some("Err")
            && call.args.len() == 1
            && matches!(
                string_value(&call.args[0]).as_deref(),
                Some(
                    "Couldn’t open the file picker."
                        | "missing “>” after the email"
                        | "nothing may follow “<email>”"
                        | "missing “<” before the email"
                        | "give a name, an email or both"
                )
            )
        {
            return;
        }
        // Temporary transcript failures are mapped to localized keys before display.
        if self.path == "views/import_sheet/transcript.rs"
            && tail.as_deref() == Some("CliError::new")
            && call.args.len() == 2
            && matches!(
                string_value(&call.args[0]).as_deref(),
                Some("io" | "invalid_input" | "invalid_output")
            )
        {
            if !is_str_literal(&call.args[1]) {
                self.visit_expr(&call.args[1]);
            }
            return;
        }
        // These fallback diagnostics are never used as UI text.
        if matches!(
            self.path,
            "state.rs"
                | "views/settings/integrations.rs"
                | "views/settings/update.rs"
                | "views/meeting/mod.rs"
                | "views/people/mod.rs"
                | "views/people/editor.rs"
        ) && tail.as_deref() == Some("CliError::new")
            && call.args.len() == 2
            && matches!(&call.args[0], Expr::Lit(literal) if matches!(&literal.lit, Lit::Str(code) if code.value() == "bad_output"))
            && is_str_literal(&call.args[1])
        {
            return;
        }
        // These controls pass literal command words to settings::args.
        // Keep checking expressions inside argv and all of the button labels.
        let command = match self.path {
            "state.rs"
            | "views/mod.rs"
            | "views/meeting/mod.rs"
            | "views/library/mod.rs"
            | "views/people/editor.rs"
            | "views/people/mod.rs"
            | "views/today/mod.rs"
            | "views/about.rs"
            | "views/delete_meeting.rs"
            | "views/export.rs" => tail.as_deref() == Some("settings::args"),
            "model_catalog.rs"
            | "views/generate.rs"
            | "views/settings/mod.rs"
            | "views/setup/mod.rs"
            | "views/settings/agents.rs"
            | "views/settings/update.rs"
            | "views/settings/maintenance.rs"
            | "views/settings/uninstall.rs"
            | "views/activity/actions.rs" => last.as_deref() == Some("args"),
            _ => false,
        };
        if command
            && call.args.len() == 1
            && let Expr::Array(argv) = &call.args[0]
        {
            for arg in &argv.elems {
                if matches!(
                    self.path,
                    "views/delete_meeting.rs" | "views/settings/mod.rs"
                ) && matches!(arg, Expr::If(_))
                {
                    self.visit_allowlisted_string_expr(arg);
                } else if !is_str_literal(arg) {
                    self.visit_expr(arg);
                }
            }
            return;
        }

        if self.path == "menu.rs"
            && last.as_deref() == Some("keys")
            && call.args.len() == 1
            && let Expr::Reference(r) = &call.args[0]
            && let Expr::Array(arr) = &*r.expr
            && arr.elems.iter().all(is_keystroke_literal)
        {
            return;
        }

        if self.path == "menu.rs"
            && tail.as_deref() == Some("Menu::new")
            && let Some(arg0) = call.args.first()
            && matches!(arg0, Expr::Lit(lit) if matches!(&lit.lit, Lit::Str(s) if s.value() == "Window"))
        {
            for arg in call.args.iter().skip(1) {
                self.visit_expr(arg);
            }
            return;
        }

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

        if matches!(
            last.as_deref(),
            Some("field" | "field_row" | "field_heading" | "settings_section")
        ) {
            for (idx, arg) in call.args.iter().enumerate() {
                if idx == 0 {
                    self.visit_allowlisted_string_expr(arg);
                } else if idx == 2
                    && let Expr::Call(some_call) = arg
                    && path_last(&some_call.func).as_deref() == Some("Some")
                    && some_call.args.len() == 1
                    && let Expr::Tuple(tuple) = &some_call.args[0]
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
            Some("fmt_menu_in" | "fmt_plural_in") => Some(3usize),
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

        let path = self.path;
        let allow_idx = |idx: usize| -> bool {
            if path == "ui/kit.rs"
                && tail.as_deref() == Some("StyledText::new")
                && idx == 0
                && string_value(&call.args[0]).as_deref() == Some("Bro_")
            {
                return true; // The wordmark.
            }
            if matches!(
                (path, tail.as_deref(), idx),
                ("ui/kit.rs", Some("Tab::new" | "SelectableText::new"), 0)
                    | (
                        "ui/kit/menu.rs",
                        Some("ElementId::NamedInteger" | "ElementId::Name"),
                        0
                    )
            ) || matches!(
                (path, last.as_deref(), idx),
                ("ui/kit.rs", Some("retry_line_with_id"), 0 | 1)
                    | ("ui/kit/people.rs", Some("chip_content"), 1)
            ) {
                return true;
            }
            if matches!(
                (path, last.as_deref(), idx),
                ("views/people/editor.rs", Some("input"), 1 | 3)
                    | (
                        "views/people/sections.rs",
                        Some("play_clip" | "render_recheck"),
                        0
                    )
                    | ("views/people/render.rs", Some("claim"), 1)
            ) || matches!(
                (path, tail.as_deref(), idx),
                (
                    "views/people/render.rs" | "views/people/sections.rs",
                    Some("kit::retry_line_with_id"),
                    0 | 1
                ) | (
                    "views/people/render.rs",
                    Some(
                        "kit::virtual_list"
                            | "kit::empty_state"
                            | "kit::desk_card"
                            | "removal_result::copy_details"
                    ),
                    0
                ) | (
                    "views/people/sections.rs",
                    Some("kit::list_row" | "kit::layered" | "Popover::new"),
                    0
                )
            ) {
                return true;
            }
            if path == "views/library/render.rs"
                && matches!(
                    (tail.as_deref(), idx),
                    (Some("kit::virtual_rows"), 1) | (Some("kit::retry_line_with_id"), 0 | 1)
                )
            {
                return true;
            }
            if idx == 1
                && matches!(
                    (path, last.as_deref()),
                    ("views/delete_meeting.rs", Some("count" | "listed"))
                        | ("views/export.rs", Some("unsendable_path"))
                        | ("views/meeting/history.rs", Some("render"))
                        | ("views/meeting/mod.rs", Some("claim"))
                )
            {
                return true;
            }
            // The final node component is an ID. The account command is a CLI verb.
            if path == "views/settings/integrations.rs"
                && matches!(
                    (last.as_deref(), idx),
                    (Some("node"), 0)
                        | (Some("node_id"), 1)
                        | (Some("account_node_id" | "account_args"), 2)
                )
            {
                return true;
            }
            if idx == 0
                && match path {
                    "views/activity/actions.rs" => {
                        tail.as_deref() == Some("Error::NotFound")
                            && call.args.first().and_then(string_value).as_deref() == Some("job")
                    }
                    "views/actions/data.rs" => {
                        tail.as_deref() == Some("Error::InvalidInput")
                            && call.args.first().and_then(string_value).as_deref()
                                == Some("Missing action meeting.")
                    }
                    // Only the ID argument, never the document name, title or field label.
                    "views/about.rs" => {
                        matches!(
                            last.as_deref(),
                            Some("fact" | "alert" | "disclosure_button")
                        ) || tail.as_deref() == Some("CliError::new")
                    }
                    "views/meeting/mod.rs" => last.as_deref() == Some("show_folder"),
                    "views/meeting/speakers.rs" => matches!(
                        last.as_deref(),
                        Some("caption" | "render_recheck" | "scope_note")
                    ),
                    "views/meeting/saved_transcript.rs" => matches!(
                        tail.as_deref(),
                        Some(
                            "kit::list_row"
                                | "kit::virtual_list"
                                | "kit::focus_list_item"
                                | "InteractiveText::new"
                        )
                    ),
                    "views/person_picker.rs" => last.as_deref() == Some("option_group"),
                    "views/meeting/overview.rs" => {
                        matches!(
                            last.as_deref(),
                            Some("result_document" | "timestamp" | "layered")
                        ) || matches!(tail.as_deref(), Some("Popover::new" | "DateField::single"))
                    }
                    "views/settings/agents.rs" => {
                        matches!(last.as_deref(), Some("lines_el" | "switch_with_words"))
                            || tail.as_deref() == Some("SelectableText::new")
                    }
                    path if path.starts_with("views/panel/") => matches!(
                        last.as_deref(),
                        Some(
                            "track_bars"
                                | "layered"
                                | "control"
                                | "visor_status"
                                | "scope_note"
                                | "show_folder"
                                | "copy_details"
                                | "unconfirmed"
                                | "row"
                                | "id"
                                | "virtual_list"
                                | "notice_line"
                                | "announcement"
                                | "desk_card"
                                | "person_avatar"
                        )
                    ),
                    path if path.starts_with("views/setup/render/") => matches!(
                        last.as_deref(),
                        Some(
                            "error_line"
                                | "outcome_line"
                                | "level_meter"
                                | "inset_box"
                                | "speech_model_choices"
                                | "transcript_box"
                        )
                    ),
                    "views/actions/render.rs" => matches!(
                        last.as_deref(),
                        Some(
                            "empty_state"
                                | "tabs"
                                | "metadata"
                                | "caption_link"
                                | "notice_line"
                                | "virtual_list"
                        )
                    ),
                    "views/actions/mod.rs" | "views/library/mod.rs" => {
                        tail.as_deref() == Some("DateField::range")
                    }
                    "views/search/render.rs" => matches!(
                        tail.as_deref(),
                        Some(
                            "kit::desk_card"
                                | "kit::notice_line"
                                | "kit::meeting_row"
                                | "kit::empty_state"
                                | "kit::virtual_list"
                                | "kit::person_avatar"
                                | "group_heading"
                        )
                    ),
                    "views/library/render.rs" => {
                        matches!(
                            tail.as_deref(),
                            Some(
                                "kit::list_row"
                                    | "kit::empty_state"
                                    | "Popover::new"
                                    | "kit::layered"
                                    | "labelled_picker"
                                    | "removal_result::show_folder"
                                    | "removal_result::copy_details"
                            )
                        )
                    }
                    "views/today/render/next.rs" => matches!(
                        last.as_deref(),
                        Some(
                            "desk_card"
                                | "body"
                                | "person_chip"
                                | "row"
                                | "label"
                                | "caption"
                                | "policy_line"
                                | "event_date"
                        )
                    ),
                    "views/today/render/now.rs" => {
                        matches!(last.as_deref(), Some("visor_status" | "visor_action"))
                    }
                    "views/today/render/library.rs" => matches!(
                        last.as_deref(),
                        Some(
                            "need"
                                | "notice_line"
                                | "desk_card"
                                | "row"
                                | "body"
                                | "caption"
                                | "empty_state"
                                | "meeting_card"
                        )
                    ),
                    _ => false,
                }
            {
                return true;
            }
            if path == "views/person_picker.rs" && tail.as_deref() == Some("kit::list_row") {
                return idx == 0;
            }
            if path.starts_with("views/review/") {
                if last.as_deref() == Some("retry_line_with_id") {
                    return idx < 2;
                }
                if idx == 0
                    && (matches!(
                        last.as_deref(),
                        Some(
                            "card_header"
                                | "desk_card"
                                | "empty_state"
                                | "person_avatar"
                                | "scope_note"
                                | "section_disclosure"
                                | "playback_status_line"
                                | "render_recheck"
                                | "tabs_with_content"
                                | "virtual_list"
                                | "key_hint"
                        )
                    ) || (path == "views/review/identity/render.rs"
                        && last.as_deref() == Some("button_for"))
                        || (path == "views/review/identity_checks/render.rs"
                            && last.as_deref() == Some("id")))
                {
                    return true;
                }
            }
            if tail.as_deref() == Some("KeyBinding::new") {
                return idx == 0 || idx == 2;
            }
            if tail.as_deref() == Some("Kbd::binding_for_action")
                || tail.as_deref() == Some("ChoiceGroup::new")
            {
                return idx == 1;
            }
            if tail.as_deref() == Some("ConfirmSpec::new") {
                return matches!(idx, 1..=3);
            }
            if idx == 0
                && last.as_deref() == Some("title")
                && call.args.len() == 2
                && tail.as_deref() != Some("windows::title")
            {
                return true;
            }
            idx == 0
                && (matches!(
                    last.as_deref(),
                    Some(
                        "button"
                            | "text_action"
                            | "progress"
                            | "heading"
                            | "subheading"
                            | "state_badge"
                            | "section"
                            | "section_divider"
                            | "disclosure"
                            | "text_line"
                            | "timer_line"
                            | "banner"
                            | "muted"
                            | "status_line"
                            | "status_line_role"
                            | "status_without_wait_clock"
                            | "retry_line"
                            | "start_recovery_button"
                            | "dialog_heading"
                            | "app_banner"
                            | "card"
                            | "card_header"
                            | "card_header_with_caption"
                            | "person_card"
                            | "person_chip_button"
                            | "design_button"
                            | "fact_row"
                            | "confirm_line"
                            | "choice"
                            | "radio_option"
                            | "recording_file_choices"
                            | "scroll_y"
                            | "scroll_x"
                            | "scroll_both"
                            | "window_drag_strip"
                            | "a11y_host"
                            | "var"
                            | "var_os"
                    )
                ) || matches!(
                    tail.as_deref(),
                    Some(
                        "Switch::new"
                            | "Picker::new"
                            | "Picker::add_language"
                            | "Picker::languages"
                            | "DateField::date_time"
                            | "PreferredLanguagesEditor::new"
                            | "Button::new"
                            | "Checkbox::new"
                            | "OptionItem::new"
                            | "MenuItemSpec::new"
                            | "Command::new"
                            | "Path::new"
                            | "PathBuf::from"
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
