use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;

use super::{retired_words, sources};
use crate::i18n::{ALL_ENTRIES, Locale};
use crate::ui::scroll_regions::{rust_sources, shipping, test_only};
use proc_macro2::{TokenStream, TokenTree};
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{BinOp, Expr, Lit, Pat, Stmt, Token, Type};

fn tokens(words: &str) -> impl Iterator<Item = &str> {
    words
        .split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '\'' | '’'))
        .filter(|word| !word.is_empty())
}

#[test]
fn macos_permission_purpose_strings_match_in_app_and_agent() {
    let script = include_str!("../../../../../scripts/bundle-macos.sh");
    for (key, purpose) in [
        (
            "NSMicrophoneUsageDescription",
            "BroScribe records your side of meetings and your voice sample. Audio stays on this computer.",
        ),
        (
            "NSAudioCaptureUsageDescription",
            "BroScribe records the other side of meetings using system audio. Audio stays on this computer.",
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

/// The en-US texts of each catalogue key by its path in the code
/// (`Key::CommonCancel`), without the title-case form of native macOS menus.
static ENGLISH: LazyLock<BTreeMap<&str, Vec<&str>>> = LazyLock::new(|| {
    let mut texts = BTreeMap::<_, Vec<_>>::new();
    for entry in ALL_ENTRIES {
        if entry.locale == Locale::EnUs && entry.variant != "mac" {
            texts.entry(entry.path).or_default().push(entry.text);
        }
    }
    texts
});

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
                    | "General"
                    | "Speech"
                    | "Meetings"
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
                    | "Reminders"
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

/// Why `label` is no wording for a control inside a window.
fn control_problem(label: &str) -> Option<&'static str> {
    let plain = strip_placeholders(label);
    let first_person = tokens(&plain).any(|word| {
        matches!(
            word.to_ascii_lowercase().replace('’', "'").as_str(),
            "i" | "i'm" | "i've" | "i'd" | "i'll" | "my" | "mine"
        )
    });
    // Deliberately worded as the user's own action or choice.
    let requested = matches!(
        label,
        "Use my voice from a meeting"
            | "Use my voice from a meeting…"
            | "Remember my choice"
            | "Remind me when I reopen BroScribe"
    );
    let title_case = control_words(&plain)
        .into_iter()
        .skip(1)
        .any(|word| word.starts_with(char::is_uppercase));
    if first_person && !requested {
        Some("first person")
    } else {
        title_case.then_some("title case")
    }
}

#[test]
fn in_window_controls_use_sentence_case_and_second_person() {
    assert_eq!(control_problem("Change my languages"), Some("first person"));
    assert_eq!(control_problem("Change Languages"), Some("title case"));
    let mut findings = Vec::new();
    for copy in &*APP_COPY {
        let path = &copy.path;
        for (line, key) in &copy.control_keys {
            for label in &ENGLISH[key.as_str()] {
                if let Some(problem) = control_problem(label) {
                    findings.push(format!("{path}:{line}: {problem}: {label}"));
                }
            }
        }
    }
    assert!(
        findings.is_empty(),
        "Use plain sentence case for in-window controls.\n{}",
        findings.join("\n")
    );
}

/// A settings path written with an arrow; the house separator is "›".
fn settings_arrow(text: &str) -> Option<&'static str> {
    [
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
    ]
    .into_iter()
    .find(|arrow| text.contains(arrow))
}

/// A command, variable or file name inside a sentence. It belongs in
/// selectable details.
fn troubleshooting_syntax(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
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
    let filename = [".toml", ".json", ".yaml", ".plist", ".exe", ".ndjson"]
        .iter()
        .any(|suffix| lower.contains(suffix));
    text.contains(' ') && (command || filename || text.contains("BROSCRIBE_") || text.contains('`'))
}

/// The agent's and the platform crates' English texts are outside the
/// catalogue: older clients and system prompts show them as they are.
#[test]
fn agent_and_platform_texts_follow_the_copy_rules() {
    let mut findings = Vec::new();
    for source in sources().iter().filter(|source| source.raw.is_none()) {
        let path = &source.name;
        for (line, words) in &source.literals {
            // A session purpose and two flags on disk and on the command line.
            let protocol = path == "broscribed/sample.rs"
                && matches!(
                    words.as_str(),
                    "enrollment" | "--delete-enrollment" | "--keep-as-enrollment"
                );
            // A shell script, not a sentence.
            let script = words.contains("\\n") && words.contains("printf");
            let problem = if let Some(retired) = retired_words(words)
                && !protocol
            {
                retired
            } else if let Some(arrow) = settings_arrow(words) {
                arrow
            } else if words.to_ascii_lowercase().contains("e.g.") {
                "e.g."
            } else if troubleshooting_syntax(words) && !script {
                "a command, variable or file name in a sentence"
            } else {
                continue;
            };
            findings.push(format!("{path}:{line}: {problem}: {words}"));
        }
    }
    assert!(
        findings.is_empty(),
        "Use the words in docs/design.md §4.4:\n{}",
        findings.join("\n")
    );
}

/// A voice score that isn't written "voice 0.74", spoken "voice similarity
/// 0.74". It is never a percentage.
fn unlabelled_voice_score(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    // Setup compares the {voice} score with the one {needed}. Elsewhere
    // {voice} is a speaker.
    let score = if lower.contains("{needed}") {
        "{voice}"
    } else {
        "{score}"
    };
    lower == "voice similarity"
        || (lower.contains("similarity") && lower.contains('%'))
        || lower.match_indices(score).any(|(at, _)| {
            !lower[..at].ends_with("voice ") && !lower[..at].ends_with("voice similarity ")
        })
}

#[test]
fn catalog_voice_scores_are_labelled_and_never_percentages() {
    for bad in [
        "{name} {score}",
        "{voice} · needed {needed}",
        "Similarity {score}%",
        "Voice similarity",
    ] {
        assert!(unlabelled_voice_score(bad), "{bad}");
    }
    for entry in ALL_ENTRIES {
        // A speech model's {score} is its rating out of five.
        if entry.locale == Locale::EnUs && !entry.key.starts_with("speech_models.") {
            assert!(
                !unlabelled_voice_score(entry.text),
                "{}: use voice 0.74, spoken as voice similarity 0.74: {:?}",
                entry.key,
                entry.text
            );
        }
    }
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
        if let Some(arrow) = settings_arrow(text) {
            findings.push(format!(
                "{:?} {} ({}): use '›' instead of {arrow:?}",
                entry.locale, entry.key, entry.variant
            ));
        }
        for forbidden in ["...", "!", "this mac", "este mac", "ce mac"] {
            if lower.contains(forbidden) {
                findings.push(format!(
                    "{:?} {} ({}): avoid {forbidden:?} in desktop copy",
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
        if troubleshooting_syntax(text) {
            findings.push(format!(
                "{:?} {} ({}): prose contains CLI syntax, env var, or filename: {text:?}",
                entry.locale, entry.key, entry.variant
            ));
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
    for (name, source) in rust_sources(&src) {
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

/// Text the toolkit shows or reads out: a call and the position of the text.
const TOOLKIT_TEXT: &[(&str, usize)] = &[
    (".accessibility_label", 0),
    (".aria_description", 0),
    (".aria_label", 0),
    (".aria_value", 0),
    (".child", 0),
    (".description", 0),
    (".label", 0),
    (".placeholder", 0),
    (".set_placeholder", 0),
    (".title", 0),
    (".tooltip", 0),
    (".tooltip_with_action", 0),
    ("Label::new", 0),
    ("Menu::new", 0),
    ("MenuItem::action", 0),
    ("MenuItem::os_action", 0),
    ("StyledText::new", 0),
    ("Tooltip::new", 0),
];

/// Text that names a control, whose wording has its own rules.
const CONTROLS: &[(&str, usize)] = &[
    (".accessibility_label", 0),
    (".label", 0),
    (".settings_link", 1),
    (".title", 0),
    ("ConfirmSpec::new", 0),
    ("ConfirmSpec::new", 4),
    ("button", 1),
    ("choice", 1),
    ("design_button", 1),
    ("dialog_heading", 1),
    ("disclosure", 1),
    ("heading", 1),
    ("radio_option", 1),
    ("section", 1),
    ("text_action", 1),
    ("wrapping_action", 1),
];

/// Calls and macros that match or log a literal and never show it.
const INPUT_METHODS: &[&str] = &[
    "contains",
    "ends_with",
    "expect",
    "find",
    "replace",
    "split_once",
    "starts_with",
    "strip_prefix",
    "strip_suffix",
];
const INPUT_MACROS: &[&str] = &[
    "assert",
    "assert_eq",
    "debug",
    "debug_assert",
    "debug_assert_eq",
    "error",
    "info",
    "matches",
    "panic",
    "unreachable",
    "warn",
];

/// What a display call may show as it is written: a name, a command to type,
/// and the menu title AppKit looks for.
const SHOWN_AS_WRITTEN: &[(&str, &str)] = &[
    ("menu.rs", "Window"),
    ("ui/kit.rs", "Bro_"),
    (
        "views/settings/update.rs",
        "broscribe update settings set --spec-stdin",
    ),
];

/// Sentences that no display call shows: names, and texts that the log,
/// Details or a comparison take while the screen shows a catalogue text.
#[rustfmt::skip]
const INTERNAL_SENTENCES: &[(&str, &str)] = &[
    ("ui/format.rs", "Norsk bokmål"),
    ("ui/theme.rs", "BroScribe Light (more contrast)"),
    ("ui/theme.rs", "BroScribe Dark (more contrast)"),
    ("daemon.rs", "BroScribe Agent isn't running"),
    ("daemon.rs", "Agent protocol {protocol}"),
    ("daemon.rs", "BroScribe Agent isn't ready to record yet."),
    ("daemon.rs", "The connection to BroScribe Agent closed"),
    ("jobs.rs", "BroScribe's settings file can't be read. Fix or remove it, then try again."),
    ("jobs.rs", "MCP is turned off in BroScribe:"),
    ("jobs.rs", "CLI profile does not match startup admission"),
    ("jobs/activity.rs", "Recording session: {session} {details}"),
    ("launch.rs", "Unknown BroScribe taskbar action"),
    ("launch.rs", "Agent protocol: {}"),
    ("launch.rs", "Agent connection timed out after 20 seconds."),
    ("launch.rs", "Agent startup failed."),
    ("state.rs", "Settings reload was cancelled."),
    ("views/actions/data.rs", "Missing action meeting."),
    ("views/import_sheet.rs", "Couldn’t open the file picker."),
    ("views/settings/maintenance.rs", "Leftover cleanup"),
    // The CLI's plan texts, matched to word them in the app's language.
    ("views/settings/uninstall.rs", "A saved recording's original audio is kept at {path}. Removing BroScribe data would delete it. Move this folder away first, or uninstall without --remove-data to keep it."),
    ("views/settings/uninstall.rs", "Unsaved or processing recordings may remain at {path}. Move this folder away, or use --remove-data --discard-unsaved to delete its BroScribe journal files."),
    ("views/settings/uninstall.rs", "This profile holds unsaved or processing recordings. Save them first, or use --remove-data --discard-unsaved to permanently delete those journals."),
    ("views/settings/uninstall.rs", "The helper folder {path} is missing. Applying this plan clears the obsolete reference."),
];

/// Reads which app functions, methods (`.name`) and associated functions
/// (`Type::name`) take text, from their signatures: a `SharedString` that is
/// not an ID, or a string named `title` or `label` after the first argument.
/// Each is kept by name and number of arguments.
#[derive(Default)]
struct TextParameters {
    owner: String,
    found: BTreeMap<(String, usize), BTreeSet<usize>>,
}

/// Whether `ty` is `SharedString`, or an `Option`, an `impl Into` or an
/// `impl IntoIterator` of it.
fn takes_text(ty: &Type) -> bool {
    let holds_text = |path: &syn::Path, holders: &[&str]| {
        path.segments.last().is_some_and(|last| {
            holders.iter().any(|holder| last.ident == holder)
                && matches!(&last.arguments, syn::PathArguments::AngleBracketed(generic)
                    if matches!(generic.args.first(), Some(
                        syn::GenericArgument::Type(ty)
                        | syn::GenericArgument::AssocType(syn::AssocType { ty, .. })
                    ) if takes_text(ty)))
        })
    };
    match ty {
        Type::Path(ty) => {
            let last = ty.path.segments.last();
            last.is_some_and(|last| last.ident == "SharedString")
                || holds_text(&ty.path, &["Option"])
        }
        Type::ImplTrait(ty) => ty.bounds.iter().any(|bound| {
            matches!(bound, syn::TypeParamBound::Trait(bound)
                if holds_text(&bound.path, &["Into", "IntoIterator"]))
        }),
        _ => false,
    }
}

impl Visit<'_> for TextParameters {
    fn visit_item_impl(&mut self, item: &syn::ItemImpl) {
        if let Type::Path(ty) = &*item.self_ty
            && let Some(name) = ty.path.segments.last()
        {
            self.owner = name.ident.to_string();
        }
        visit::visit_item_impl(self, item);
        self.owner.clear();
    }

    fn visit_signature(&mut self, sig: &syn::Signature) {
        let typed = sig.inputs.iter().filter_map(|input| match input {
            syn::FnArg::Typed(parameter) => Some(parameter),
            syn::FnArg::Receiver(_) => None,
        });
        let count = typed.clone().count();
        let name = if count < sig.inputs.len() {
            format!(".{}", sig.ident)
        } else if self.owner.is_empty() {
            sig.ident.to_string()
        } else {
            format!("{}::{}", self.owner, sig.ident)
        };
        for (at, parameter) in typed.enumerate() {
            let Pat::Ident(parameter_name) = &*parameter.pat else {
                continue;
            };
            let word = parameter_name.ident.to_string();
            let id = word == "id" || word == "key" || word.ends_with("_id");
            let titled = at > 0
                && matches!(word.as_str(), "title" | "label")
                && matches!(*parameter.ty, Type::Reference(_));
            if titled || (!id && takes_text(&parameter.ty)) {
                let found = self.found.entry((name.clone(), count)).or_default();
                found.insert(at);
            }
        }
    }
}

/// What one app source says outside the catalogue, and the catalogue keys its
/// controls show, each with its line.
///
/// A literal is reported when it reaches a text argument of a display call
/// (through `if`, `match`, `+`, `format!`, lists, closures, conversions,
/// constants and names bound in the same function), or when it reads as a
/// sentence, wherever it is. Not reported: text that is no sentence (one word,
/// lowercase or Title Case) when another function returns it, when a field, a
/// tuple or a mapped list holds it, or when an app function takes it as a plain
/// string.
struct AppCopy<'a> {
    parameters: &'a TextParameters,
    /// What the constants, and the names bound in this function, stand for.
    values: Vec<(String, Expr)>,
    /// The literals a display call shows, then those that read as a sentence.
    shown: BTreeSet<(usize, String)>,
    sentences: BTreeSet<(usize, String)>,
    control_keys: Found,
}

/// The string literals in a macro's tokens, without those in attributes and
/// doc comments.
fn token_literals(tokens: TokenStream) -> Vec<syn::LitStr> {
    let mut found = Vec::new();
    let mut attribute = false;
    for token in tokens {
        match token {
            TokenTree::Group(group) if !attribute => found.extend(token_literals(group.stream())),
            TokenTree::Literal(token) => {
                if let Ok(mut text) = syn::parse_str::<syn::LitStr>(&token.to_string()) {
                    text.set_span(token.span());
                    found.push(text);
                }
            }
            TokenTree::Punct(token) if token.as_char() == '#' => {
                attribute = true;
                continue;
            }
            _ => {}
        }
        attribute = false;
    }
    found
}

fn macro_args(mac: &syn::Macro) -> syn::Result<Punctuated<Expr, Token![,]>> {
    mac.parse_body_with(Punctuated::parse_terminated)
}

/// The line of `text`, and its words.
fn place(text: &syn::LitStr) -> (usize, String) {
    let value = text.value();
    let words: Vec<_> = value.split_whitespace().collect();
    (text.span().start().line, words.join(" "))
}

/// `name` or `Type::name`, whatever module comes before.
fn call_name(function: &Expr) -> Option<String> {
    let Expr::Path(function) = function else {
        return None;
    };
    let mut names = function
        .path
        .segments
        .iter()
        .rev()
        .map(|s| s.ident.to_string());
    let last = names.next()?;
    Some(match names.next() {
        Some(owner) if owner.starts_with(char::is_uppercase) => format!("{owner}::{last}"),
        _ => last,
    })
}

impl AppCopy<'_> {
    /// Reports the literals `expr` can show.
    fn shown(&mut self, expr: &Expr) {
        match expr {
            Expr::Lit(expr) => {
                if let Lit::Str(text) = &expr.lit {
                    self.shown_literal(text);
                }
            }
            Expr::Macro(expr)
                if expr.mac.path.is_ident("format") || expr.mac.path.is_ident("vec") =>
            {
                if let Ok(args) = macro_args(&expr.mac) {
                    args.iter().for_each(|arg| match arg {
                        Expr::Assign(named) if expr.mac.path.is_ident("format") => {
                            self.shown(&named.right);
                        }
                        arg => self.shown(arg),
                    });
                }
            }
            Expr::Array(expr) => expr.elems.iter().for_each(|text| self.shown(text)),
            Expr::Reference(expr) => self.shown(&expr.expr),
            Expr::Paren(expr) => self.shown(&expr.expr),
            Expr::Closure(expr) => self.shown(&expr.body),
            Expr::Block(expr) => self.last_shown(&expr.block),
            Expr::If(expr) => {
                self.last_shown(&expr.then_branch);
                if let Some((_, other)) = &expr.else_branch {
                    self.shown(other);
                }
            }
            Expr::Match(expr) => expr.arms.iter().for_each(|arm| self.shown(&arm.body)),
            Expr::Binary(expr) if matches!(expr.op, BinOp::Add(_) | BinOp::AddAssign(_)) => {
                self.shown(&expr.left);
                self.shown(&expr.right);
            }
            Expr::Call(call) => {
                if let Some("SharedString::from" | "SharedString::new" | "String::from" | "Some") =
                    call_name(&call.func).as_deref()
                {
                    call.args.iter().for_each(|arg| self.shown(arg));
                }
            }
            Expr::MethodCall(call) => {
                match call.method.to_string().as_str() {
                    // A condition.
                    "then" | "then_some" => {}
                    "and_then" | "clone" | "into" | "map" | "map_or" | "map_or_else" | "or"
                    | "or_else" | "to_owned" | "to_string" | "unwrap_or" | "unwrap_or_else" => {
                        self.shown(&call.receiver);
                    }
                    _ => return,
                }
                call.args.iter().for_each(|arg| self.shown(arg));
            }
            Expr::Path(path) => {
                if let Some(at) = bound(&self.values, &path.path) {
                    // Only what was bound before: `let name = name.into();`.
                    let later = self.values.split_off(at);
                    self.shown(&later[0].1);
                    self.values.extend(later);
                }
            }
            _ => {}
        }
    }

    fn shown_literal(&mut self, text: &syn::LitStr) {
        let words = strip_placeholders(&text.value());
        if words.contains(char::is_alphabetic) && words.trim_matches([' ', '-', '—']) != "BroScribe"
        {
            self.shown.insert(place(text));
        }
    }

    fn last_shown(&mut self, block: &syn::Block) {
        let outer = self.values.len();
        for stmt in &block.stmts {
            match stmt {
                Stmt::Local(local) => self.bind(local),
                Stmt::Expr(expr, None) => self.shown(expr),
                _ => {}
            }
        }
        self.values.truncate(outer);
    }

    fn bind(&mut self, local: &syn::Local) {
        let pat = match &local.pat {
            Pat::Type(typed) => &typed.pat,
            pat => pat,
        };
        if let (Pat::Ident(name), Some(init)) = (pat, &local.init) {
            self.values
                .push((name.ident.to_string(), (*init.expr).clone()));
        }
    }

    fn call(&mut self, name: &str, args: &Punctuated<Expr, Token![,]>) {
        let own = self.parameters.found.get(&(name.to_owned(), args.len()));
        for (at, arg) in args.iter().enumerate() {
            if own.is_some_and(|own| own.contains(&at)) || TOOLKIT_TEXT.contains(&(name, at)) {
                self.shown(arg);
            }
            if CONTROLS.contains(&(name, at)) {
                let (mut label, mut values) = (arg, &self.values[..]);
                while let Some(at) = variable(label).and_then(|name| bound(values, name)) {
                    (label, values) = (&values[at].1, &values[..at]);
                }
                ControlKeys(&mut self.control_keys).visit_expr(label);
            }
        }
    }
}

impl<'ast> Visit<'ast> for AppCopy<'_> {
    fn visit_attribute(&mut self, _: &'ast syn::Attribute) {}

    /// The constants come first, twice: one can stand below its use, or name a
    /// later one.
    fn visit_file(&mut self, file: &'ast syn::File) {
        let constant = |item: &&syn::Item| matches!(item, syn::Item::Const(_));
        let (constants, rest): (Vec<_>, Vec<_>) = file.items.iter().partition(constant);
        constants
            .clone()
            .into_iter()
            .chain(constants)
            .chain(rest)
            .for_each(|item| self.visit_item(item));
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if !test_only(&item.attrs) {
            visit::visit_item_mod(self, item);
        }
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if !test_only(&item.attrs) {
            visit::visit_item_impl(self, item);
        }
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if !test_only(&item.attrs) {
            visit::visit_item_fn(self, item);
        }
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if !test_only(&item.attrs) {
            visit::visit_impl_item_fn(self, item);
        }
    }

    /// Forgets the names bound in the block.
    fn visit_block(&mut self, block: &'ast syn::Block) {
        let outer = self.values.len();
        visit::visit_block(self, block);
        self.values.truncate(outer);
    }

    fn visit_item_const(&mut self, item: &'ast syn::ItemConst) {
        if !test_only(&item.attrs) {
            visit::visit_item_const(self, item);
            self.values
                .push((item.ident.to_string(), (*item.expr).clone()));
        }
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        visit::visit_local(self, local);
        self.bind(local);
    }

    /// A pattern matches a literal; it never shows it.
    fn visit_pat(&mut self, pat: &'ast Pat) {
        if !matches!(pat, Pat::Lit(_)) {
            visit::visit_pat(self, pat);
        }
    }

    /// A comparison reads a literal; `+` joins it to a text.
    fn visit_expr_binary(&mut self, expr: &'ast syn::ExprBinary) {
        let joined = matches!(expr.op, BinOp::Add(_) | BinOp::AddAssign(_));
        for side in [&expr.left, &expr.right] {
            if joined || !matches!(**side, Expr::Lit(_)) {
                self.visit_expr(side);
            }
        }
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let Some(name) = call_name(&call.func) {
            if name.starts_with("CliError::") {
                return;
            }
            self.call(&name, &call.args);
        }
        visit::visit_expr_call(self, call);
    }

    /// The screen words an error by its code; its message is for the log and
    /// Details, as in `CliError` above.
    fn visit_expr_struct(&mut self, expr: &'ast syn::ExprStruct) {
        if !expr
            .path
            .segments
            .last()
            .is_some_and(|last| last.ident == "Service")
        {
            visit::visit_expr_struct(self, expr);
        }
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        self.call(&format!(".{}", call.method), &call.args);
        if INPUT_METHODS.contains(&call.method.to_string().as_str()) {
            self.visit_expr(&call.receiver);
        } else {
            visit::visit_expr_method_call(self, call);
        }
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        let name = mac.path.segments.last().unwrap().ident.to_string();
        if INPUT_MACROS.contains(&name.as_str()) {
            return;
        }
        if let Ok(args) = macro_args(mac) {
            args.iter().for_each(|arg| self.visit_expr(arg));
        } else {
            for text in token_literals(mac.tokens.clone()) {
                self.visit_lit_str(&text);
            }
        }
    }

    /// A capital, then a word in lowercase: a sentence.
    fn visit_lit_str(&mut self, text: &'ast syn::LitStr) {
        let words = strip_placeholders(&text.value());
        let mut words = words.split_whitespace();
        if words
            .next()
            .is_some_and(|word| word.starts_with(char::is_uppercase))
            && words.any(|word| word.starts_with(char::is_lowercase))
        {
            self.sentences.insert(place(text));
        }
    }
}

/// Collects the catalogue keys in an expression.
struct ControlKeys<'a>(&'a mut Found);

impl<'ast> Visit<'ast> for ControlKeys<'_> {
    fn visit_path(&mut self, path: &'ast syn::Path) {
        let mut names = path.segments.iter().rev().map(|segment| &segment.ident);
        if let (Some(key), Some(kind)) = (names.next(), names.next())
            && (kind == "Key" || kind == "PluralKey" || kind == "MenuKey")
        {
            let line = key.span().start().line;
            self.0.push((line, format!("{kind}::{key}")));
        }
        visit::visit_path(self, path);
    }
}

/// The variable that `expr` passes on: `label`, `&label` or `label.clone()`.
fn variable(expr: &Expr) -> Option<&syn::Path> {
    match expr {
        Expr::Path(expr) => Some(&expr.path),
        Expr::Reference(expr) => variable(&expr.expr),
        Expr::MethodCall(call) if call.args.is_empty() => variable(&call.receiver),
        _ => None,
    }
}

/// Where the name `path` was last bound.
fn bound(values: &[(String, Expr)], path: &syn::Path) -> Option<usize> {
    values.iter().rposition(|(name, _)| path.is_ident(name))
}

type Found = Vec<(usize, String)>;

/// What [`AppCopy`] finds in one app source.
struct FileCopy {
    path: String,
    shown: Found,
    sentences: Found,
    control_keys: Found,
}

fn app_copy<'a>(sources: impl IntoIterator<Item = &'a (String, String)>) -> Vec<FileCopy> {
    let files: Vec<_> = sources
        .into_iter()
        .map(|(path, source)| {
            let file = syn::parse_file(source).unwrap_or_else(|err| panic!("{path}: {err}"));
            (path, file)
        })
        .filter(|(_, file)| !test_only(&file.attrs))
        .collect();
    let mut parameters = TextParameters::default();
    files
        .iter()
        .for_each(|(_, file)| parameters.visit_file(file));
    files
        .iter()
        .map(|(path, file)| {
            let mut copy = AppCopy {
                parameters: &parameters,
                values: Vec::new(),
                shown: BTreeSet::new(),
                sentences: BTreeSet::new(),
                control_keys: Vec::new(),
            };
            copy.visit_file(file);
            FileCopy {
                path: (*path).clone(),
                shown: copy.shown.into_iter().collect(),
                sentences: copy.sentences.into_iter().collect(),
                control_keys: copy.control_keys,
            }
        })
        .collect()
}

static APP_COPY: LazyLock<Vec<FileCopy>> = LazyLock::new(|| app_copy(shipping()));

#[test]
fn app_texts_come_from_the_catalogue() {
    let accepted = [SHOWN_AS_WRITTEN, INTERNAL_SENTENCES];
    let mut unused: BTreeSet<_> = accepted.concat().into_iter().collect();
    let mut findings = BTreeSet::new();
    for copy in &*APP_COPY {
        let path = &copy.path;
        for (found, accepted) in [&copy.shown, &copy.sentences].into_iter().zip(accepted) {
            for (line, words) in found {
                let text = (path.as_str(), words.as_str());
                unused.remove(&text);
                if !accepted.contains(&text) {
                    findings.insert(format!("{path}:{line}: {words}"));
                }
            }
        }
    }
    assert!(
        findings.is_empty(),
        "Translate user-facing text through the catalogue.\n{}",
        findings.into_iter().collect::<Vec<_>>().join("\n")
    );
    assert!(unused.is_empty(), "no longer in the app: {unused:?}");
}

#[test]
fn the_copy_gate_finds_shown_text_and_spares_what_only_the_code_reads() {
    let found = |source: &str| {
        let kit = r#"
            fn design_button(id: impl Into<ElementId>, label: impl Into<SharedString>) {}
            fn section(id: &'static str, title: &'static str) {}
            fn tabs(id: impl Into<ElementId>, labels: impl IntoIterator<Item = SharedString>) {}
            impl Editor { fn row(&self, row_id: SharedString, name: Option<SharedString>) {} }
        "#;
        let sources = [kit, source].map(|source| ("view.rs".to_owned(), source.to_owned()));
        let copy = app_copy(&sources).pop().unwrap();
        [copy.shown, copy.sentences, copy.control_keys]
            .map(|found| found.into_iter().map(|(_, words)| words).collect())
    };
    let bad = r#"
        const TITLE: &str = "Title";
        fn render(&self) {
            div().child("child").aria_label(format!("Open {name}")).child(TITLE);
            kit::design_button("save", if saved { "Saved" } else { "Save" });
            self.row("id".into(), Some("Row".into()));
            section("needs", "Needs");
            let tip = match kind { Kind::A => "tip", _ => { "other".into() } };
            button.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx));
            vec![div().placeholder(hint.unwrap_or("Search"))];
            button.tooltip_with_action("Find", &Find, Some("FindBar"));
            Menu::new("Captions").items([MenuItem::action("Show Live", ShowLive)]);
            MenuItem::os_action("Copy", Copy, OsAction::Copy);
            div().child("By ".to_owned() + name);
            div().child("The file changed.");
            text += " Was removed from this computer";
            let text = name + "Something went wrong";
            kit::tabs("pages", ["Overview".into(), "Notes".into()]);
            div().child(format!("{}: {a}", "Speaker", a = "Named"));
            div().child({ let label = "Block"; label });
            div().child({ let mut text = name.to_string(); if live { text += " Live" } text });
            div().child(BELOW);
        }
        const BELOW: &str = LATER;
        const LATER: &str = "Below";
        fn failure() -> String { "The file changed.".to_owned() }
        fn retry(name: &str) -> String { format!("Couldn't read {name}") }
    "#;
    let [shown, sentences, _]: [Vec<String>; 3] = found(bad);
    assert_eq!(
        shown,
        [
            "Title",
            "Open {name}",
            "child",
            "Save",
            "Saved",
            "Row",
            "Needs",
            "other",
            "tip",
            "Search",
            "Find",
            "Captions",
            "Show Live",
            "Copy",
            "By",
            "The file changed.",
            "Notes",
            "Overview",
            "Named",
            "Speaker",
            "Block",
            "Live",
            "Below",
        ]
    );
    assert_eq!(
        sentences,
        [
            "The file changed.",
            "Was removed from this computer",
            "Something went wrong",
            "The file changed.",
            "Couldn't read {name}",
        ]
    );
    let good = r#"
        /// Never a sentence here.
        const KEYS: &str = "ArrowUp Home";
        fn render(&self) {
            div().id("save-row").key_context("SaveRow").child(" · ").aria_label("BroScribe");
            kit::design_button("close", i18n::t(Key::CommonClose, cx));
            self.row("row".into(), Some(i18n::t(Key::CommonCancel, cx).into()));
            div().child(format!("{a} / {b}")).child(name.clone());
            button.tooltip_with_action(i18n::t(Key::CommonSearch, cx), &Find, Some("FindBar"));
            let label = i18n::t(Key::CommonSave, cx);
            { let label = "row"; div().id(label); }
            let label = label.clone();
            Switch::new("save").accessibility_label(label);
            kit::wrapping_action("discard", i18n::t(Key::CommonDiscard, cx));
            div().child((mode == "live").then_some(name.clone()));
            div().child((mode == "live").to_string());
            div().child(Some("live").map_or(false, |m| m == mode).then_some(name.clone()));
            div().child(format!("{:?}", vec![tag = "alpha"]));
            button.label((mode != "busy").then(|| i18n::t(Key::CommonStop, cx)).unwrap_or(close));
            div().child({ match kind { Kind::A => tag = "alpha", _ => {} } name.clone() });
            self.settings_link("settings", i18n::t(Key::CommonSettings, cx));
            tracing::warn!("Couldn't read the file");
            let failure = CliError::new("io", "Couldn't read the file");
            if text == "The file changed." || text.contains("The file moved") {}
            match text { "The file is gone." => {} _ => {} }
        }
        #[cfg(test)]
        fn fixture() { div().child("Test label"); }
    "#;
    let [shown, sentences, keys]: [Vec<String>; 3] = found(good);
    assert_eq!((shown, sentences), (vec![], vec![]));
    assert_eq!(
        keys,
        [
            "Key::CommonClose",
            "Key::CommonSave",
            "Key::CommonDiscard",
            "Key::CommonStop",
            "Key::CommonSettings",
        ]
    );
}
