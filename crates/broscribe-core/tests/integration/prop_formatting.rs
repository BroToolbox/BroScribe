//! Property-based tests for core text, display-unit, slug, name and rendering
//! pure functions (design §4.4, §7.1).
//!
//! Invariants:
//! - `display_units`: `displayed_length_seconds`, `length`, `estimated_seconds`,
//!   `estimate`, and `bytes` never panic for any `f64` (including `NaN`, `±Inf`,
//!   negatives, subnormals, `f64::MAX`) or any `u64`, match documented rounding
//!   and unit rules, and stay within compact lengths.
//! - `names`: `validate_name`, `normalize_name`, `folded_name`,
//!   `fold_search_text`, and `folded_match_ranges` never panic on arbitrary
//!   UTF-8; `validate_name` refuses and `normalize_name` strips every control/bidi
//!   char; `folded_match_ranges` finds every folded spelling and always returns
//!   sorted, non-overlapping valid UTF-8 byte ranges within bounds.
//! - `paths::slugify` and `meeting_dir_name` never panic, output only lowercase
//!   ASCII alphanumeric + `-`, never start/end with `-`, and stay `<= SLUG_MAX`.
//! - `render::NameStyle` never panics; `Plain` and `Markdown` never contain
//!   control/bidi chars or leading/trailing whitespace.

use broscribe_core::{
    MeetingId,
    display_units::{bytes, displayed_length_seconds, estimate, estimated_seconds, length},
    names::{
        NAME_MAX_CHARS, fold_search_text, folded_match_ranges, folded_name, is_name_control,
        normalize_name, validate_name,
    },
    paths::{SLUG_MAX, meeting_dir_name, slugify},
    render::{NameStyle, voice_label},
};
use chrono::DateTime;
use proptest::prelude::*;

fn prop_config(long_cases: u32) -> ProptestConfig {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or_else(|| {
            let long = std::env::var("BROSCRIBE_PROPTEST_LONG")
                .ok()
                .is_some_and(|v| !v.is_empty() && v != "0");
            if long { long_cases } else { 64 }
        });
    ProptestConfig {
        cases,
        source_file: Some(file!()),
        ..ProptestConfig::default()
    }
}

fn any_f64_including_specials() -> impl Strategy<Value = f64> {
    prop_oneof![
        Just(f64::NAN),
        Just(f64::INFINITY),
        Just(f64::NEG_INFINITY),
        Just(0.0),
        Just(-0.0),
        Just(-1.0),
        Just(59.4),
        Just(59.9),
        Just(60.0),
        Just(3599.9),
        Just(3600.0),
        Just(f64::MAX),
        Just(f64::MIN),
        any::<f64>(),
        0.0f64..=1_000_000.0f64,
    ]
}

/// Every character a name must never carry, listed apart from `is_name_control`
/// so the property does not check that predicate against itself.
fn name_controls() -> impl Iterator<Item = char> {
    [
        '\u{0}'..='\u{1F}',
        '\u{7F}'..='\u{9F}',
        '\u{61C}'..='\u{61C}',
        '\u{200E}'..='\u{200F}',
        '\u{2028}'..='\u{2029}',
        '\u{202A}'..='\u{202E}',
        '\u{2066}'..='\u{2069}',
    ]
    .into_iter()
    .flatten()
}

proptest! {
    #![proptest_config(prop_config(4000))]

    #[test]
    fn prop_display_units_length_never_panics_and_matches_rounding(seconds in any_f64_including_specials()) {
        let secs = displayed_length_seconds(seconds);
        let text = length(seconds);
        prop_assert!(!text.is_empty());
        if !seconds.is_finite() || seconds < 0.0 {
            prop_assert_eq!(secs, 0);
            prop_assert_eq!(text, "0 s");
        } else if seconds < 60.0 {
            prop_assert_eq!(secs, seconds as u64);
            prop_assert_eq!(text, format!("{secs} s"));
        } else {
            prop_assert_eq!(secs % 60, 0, "durations >= 60 s must round to whole minutes");
            let mins = secs / 60;
            if mins < 60 {
                prop_assert_eq!(text, format!("{mins} min"));
            } else if mins.is_multiple_of(60) {
                prop_assert_eq!(text, format!("{} h", mins / 60));
            } else {
                prop_assert_eq!(text, format!("{} h {:02} min", mins / 60, mins % 60));
            }
        }
    }

    #[test]
    fn prop_display_units_estimate_never_rounds_up(seconds in any_f64_including_specials()) {
        let est = estimated_seconds(seconds);
        let text = estimate(seconds);
        prop_assert_eq!(est % 60, 0);
        if !seconds.is_finite() || seconds < 60.0 {
            prop_assert_eq!(est, 0);
            prop_assert_eq!(text, "under 1 min");
        } else {
            if seconds <= u64::MAX as f64 {
                prop_assert!(
                    (est as f64) <= seconds,
                    "estimate {est} must never round up above {seconds}"
                );
            }
            prop_assert!(text.starts_with("about "));
        }
    }

    #[test]
    fn prop_display_units_bytes_uses_decimal_units_and_documented_precision(n in any::<u64>()) {
        let out = bytes(n);
        prop_assert!(!out.is_empty());
        prop_assert!(out.len() <= 16, "bytes label unexpectedly long: {out:?}");
        let parts: Vec<&str> = out.split(' ').collect();
        prop_assert_eq!(parts.len(), 2, "expected '<num> <unit>', got {:?}", out);
        let (num, unit) = (parts[0], parts[1]);
        prop_assert!(matches!(unit, "B" | "KB" | "MB" | "GB" | "TB"));
        if n < 1_000 {
            prop_assert_eq!(unit, "B");
            prop_assert!(!num.contains('.'));
            prop_assert_eq!(num, n.to_string());
        } else {
            let divisor: u64 = match unit {
                "KB" => 1_000,
                "MB" => 1_000_000,
                "GB" => 1_000_000_000,
                "TB" => 1_000_000_000_000,
                _ => unreachable!(),
            };
            let val = n as f64 / divisor as f64;
            if val < 9.95 {
                prop_assert!(num.contains('.'), "values < 9.95 in {unit} must show 1 decimal: {out:?}");
                prop_assert_eq!(num.split('.').nth(1).unwrap().len(), 1);
            } else {
                prop_assert!(!num.contains('.'), "values >= 9.95 in {unit} must be whole: {out:?}");
            }
        }
    }

    #[test]
    fn prop_slugify_bounded_and_safe(s in "\\PC{0,160}") {
        let slug = slugify(&s);
        prop_assert!(slug.len() <= SLUG_MAX, "slug exceeded SLUG_MAX: {slug:?}");
        prop_assert!(!slug.starts_with('-') && !slug.ends_with('-'), "dangling dash: {slug:?}");
        prop_assert!(!slug.contains("--"), "double dash in slug: {slug:?}");
        prop_assert!(
            slug.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "invalid char in slug: {slug:?}"
        );

        let started = DateTime::parse_from_rfc3339("2026-11-15T14:05:00+00:00").unwrap();
        let id = MeetingId::parse("m-7f3a2c").unwrap();
        let dir = meeting_dir_name(&started, Some(&s), &id);
        prop_assert!(dir.starts_with("2026-11-15-1405-"));
        prop_assert!(dir.ends_with("-7f3a2c"));
        prop_assert!(!dir.contains('/') && !dir.contains('\\') && !dir.contains(".."));
    }

    #[test]
    fn prop_name_validation_and_normalization_never_panic_and_strip_controls(
        s in "\\PC{0,260}",
        before in "\\p{L}{1,20}",
        after in "\\p{L}{1,20}",
    ) {
        let normalized = normalize_name(&s);
        prop_assert!(
            !normalized.chars().any(is_name_control),
            "normalize_name left control char in {normalized:?}"
        );
        prop_assert_eq!(normalized.trim(), normalized.as_str());

        let folded = folded_name(&s);
        prop_assert!(!folded.chars().any(is_name_control));

        match validate_name(&s) {
            Ok(valid) => {
                prop_assert!(!valid.is_empty());
                prop_assert!(valid.chars().count() <= NAME_MAX_CHARS);
                prop_assert!(!valid.chars().any(is_name_control));
                prop_assert_eq!(valid, s.trim());
            }
            Err(e) => {
                prop_assert_eq!(e.code(), "invalid_input");
            }
        }

        let plain = NameStyle::Plain.apply(&s);
        prop_assert!(!plain.chars().any(is_name_control));
        prop_assert_eq!(plain.trim(), plain.as_str());
        let md = NameStyle::Markdown.apply(&s);
        prop_assert!(!md.chars().any(is_name_control));

        for control in name_controls() {
            let name = format!("{before}{control}{after}");
            prop_assert!(validate_name(&name).is_err(), "accepted {control:?}");
            prop_assert_eq!(normalize_name(&name), format!("{before} {after}"));
            for shown in [
                folded_name(&name),
                NameStyle::Plain.apply(&name),
                NameStyle::Markdown.apply(&name),
            ] {
                prop_assert!(!shown.contains(control), "{control:?} left in {shown:?}");
            }
        }
    }

    #[test]
    fn prop_folded_match_ranges_are_valid_sorted_non_overlapping_boundaries(
        text in "\\PC{0,120}",
        query_raw in "\\PC{0,24}",
    ) {
        let query = fold_search_text(&query_raw);
        let ranges = folded_match_ranges(&text, &query);
        for range in &ranges {
            prop_assert!(range.start <= range.end);
            prop_assert!(range.end <= text.len());
            prop_assert!(
                text.is_char_boundary(range.start),
                "non-char boundary start {} in {:?}",
                range.start,
                text
            );
            prop_assert!(
                text.is_char_boundary(range.end),
                "non-char boundary end {} in {:?}",
                range.end,
                text
            );
        }
        for pair in ranges.windows(2) {
            prop_assert!(
                pair[0].end <= pair[1].start,
                "overlapping or unsorted ranges: {:?} then {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn prop_folded_match_ranges_find_both_embedded_spellings(
        (spellings, query) in prop::sample::select(vec![
            (["cafe", "CaFe", "CAF\u{C9}", "cafe\u{301}"], "cafe"),
            (["fin", "FiN", "\u{FB01}n", "fin\u{303}"], "fin"),
        ]),
        first in 0usize..4,
        second in 0usize..4,
        // No separator folds to a letter, so the two spellings are the only matches.
        [before, between, after] in prop::array::uniform3("[ 0-9.,\u{2014}\u{65E5}]{1,12}"),
    ) {
        let (first, second) = (spellings[first], spellings[second]);
        let text = format!("{before}{first}{between}{second}{after}");
        let start = before.len();
        let next = start + first.len() + between.len();
        prop_assert_eq!(
            folded_match_ranges(&text, query),
            vec![start..start + first.len(), next..next + second.len()],
            "{:?}",
            text
        );
        for nothing in ["", "\u{301}\u{308}"] {
            prop_assert_eq!(folded_match_ranges(&text, &fold_search_text(nothing)), vec![]);
        }
    }

    #[test]
    fn prop_voice_label_format(num in 1u32..=10_000u32) {
        prop_assert_eq!(voice_label(num), format!("Voice {num}"));
    }
}
