//! Local dates, playback positions and durations for the desktop UI.

use chrono::{DateTime, Datelike, FixedOffset, Local, NaiveDate};

pub use broscribe_core::display_units::{bytes, estimate, length};

pub(crate) fn spoken_local_date(at: &DateTime<FixedOffset>) -> String {
    spoken_day(
        at.with_timezone(&Local).date_naive(),
        Local::now().date_naive(),
    )
}

pub fn local_date(at: &DateTime<FixedOffset>) -> String {
    date(
        at.with_timezone(&Local).date_naive(),
        Local::now().date_naive(),
    )
}

pub fn local_date_time(at: &DateTime<FixedOffset>) -> String {
    date_time(&at.with_timezone(&Local), Local::now().date_naive())
}

pub(crate) fn recording_from(at: &DateTime<FixedOffset>) -> String {
    format!(
        "Recording from {}",
        at.with_timezone(&Local).format("%b %-d, %Y at %H:%M")
    )
}

pub fn local_time(at: &DateTime<FixedOffset>) -> String {
    at.with_timezone(&Local).format("%H:%M").to_string()
}

pub(crate) fn spoken_date_time(at: &DateTime<FixedOffset>) -> String {
    let local = at.with_timezone(&Local);
    spoken_date_time_on(&local, Local::now().date_naive())
}

fn spoken_date_time_on<Tz: chrono::TimeZone>(at: &DateTime<Tz>, today: NaiveDate) -> String
where
    Tz::Offset: std::fmt::Display,
{
    format!(
        "{} at {}",
        spoken_day(at.date_naive(), today),
        at.format("%H:%M")
    )
}

fn spoken_day(day: NaiveDate, today: NaiveDate) -> String {
    if day == today || today.pred_opt() == Some(day) {
        date(day, today).to_ascii_lowercase()
    } else if day.year() == today.year() {
        day.format("%A %-d %B").to_string()
    } else {
        day.format("%A %-d %B %Y").to_string()
    }
}

fn date_time<Tz: chrono::TimeZone>(at: &DateTime<Tz>, today: NaiveDate) -> String
where
    Tz::Offset: std::fmt::Display,
{
    format!("{}, {}", date(at.date_naive(), today), at.format("%H:%M"))
}

fn date(day: NaiveDate, today: NaiveDate) -> String {
    if day == today {
        "Today".to_owned()
    } else if today.pred_opt() == Some(day) {
        "Yesterday".to_owned()
    } else if day.year() == today.year() {
        day.format("%a %-d %b").to_string()
    } else {
        day.format("%-d %b %Y").to_string()
    }
}

/// A due date is a calendar day, already in the user's local calendar.
pub(crate) fn due(day: NaiveDate, today: NaiveDate, overdue: bool) -> (String, String) {
    let (shown, spoken) = if today.succ_opt() == Some(day) {
        ("Tomorrow".to_owned(), "tomorrow".to_owned())
    } else {
        (date(day, today), spoken_day(day, today))
    };
    let suffix = if overdue { ", overdue" } else { "" };
    (shown, format!("Due {spoken}{suffix}"))
}

/// Group headings spell out the weekday and month.
pub(crate) fn date_heading(day: NaiveDate, today: NaiveDate) -> String {
    if day == today || today.pred_opt() == Some(day) {
        date(day, today)
    } else {
        spoken_day(day, today)
    }
}

pub(crate) fn spoken_estimate(seconds: f64) -> String {
    match broscribe_core::display_units::estimated_seconds(seconds) {
        0 => "under 1 minute".to_owned(),
        seconds => format!("about {}", spoken_duration(seconds)),
    }
}

pub(crate) fn spoken_length(seconds: f64) -> String {
    spoken_duration(broscribe_core::display_units::displayed_length_seconds(
        seconds,
    ))
}

pub(crate) fn voice_label(id: broscribe_core::SpeakerId) -> String {
    broscribe_core::render::voice_label(id.number())
}

pub(crate) fn identity_similarity_reason(below: usize, total: usize) -> String {
    format!(
        "Voice similarity was low against {below} of {}.",
        count(total as u64, "reference recording", "reference recordings")
    )
}

pub(crate) fn closer_person_reason(name: &str, score: f32) -> String {
    format!("Sounds closer to {name} · voice {score:.2}.")
}

/// Clock position: `m:ss` under one hour, `h:mm:ss` from one hour on (MTG-17).
pub fn format_clock(seconds: f64) -> String {
    let t = clock_seconds(seconds);
    if t >= 3600 {
        format!("{}:{:02}:{:02}", t / 3600, (t / 60) % 60, t % 60)
    } else {
        format!("{}:{:02}", t / 60, t % 60)
    }
}

fn clock_seconds(seconds: f64) -> u64 {
    if seconds.is_finite() {
        seconds.max(0.0) as u64
    } else {
        0
    }
}

pub(crate) fn spoken_position(seconds: f64) -> String {
    spoken_duration(clock_seconds(seconds))
}

pub(crate) fn plural<'a>(count: u64, one: &'a str, many: &'a str) -> &'a str {
    if count == 1 { one } else { many }
}

pub(crate) fn count(count: u64, one: &str, many: &str) -> String {
    format!("{count} {}", plural(count, one, many))
}

pub(crate) fn percent(value: u8) -> String {
    format!("{value}%")
}

/// A configured similarity threshold displayed as a percentage in Settings.
pub(crate) fn threshold_percent(fraction: f32) -> String {
    let number = format!("{:.2}", fraction * 100.0);
    format!("{}%", number.trim_end_matches('0').trim_end_matches('.'))
}

pub(crate) fn progress_percent(fraction: f64) -> Option<String> {
    progress_value(fraction).map(percent)
}

pub(crate) fn seconds(value: u64) -> String {
    format!("{value} s")
}

pub(crate) fn progress_value(fraction: f64) -> Option<u8> {
    fraction
        .is_finite()
        .then(|| (fraction.clamp(0., 1.) * 100.).round() as u8)
}

/// Language names are display data. The registry supplies model support.
pub(crate) const LANGUAGE_NAMES: &[(&str, &str)] = &[
    ("en", "English"),
    ("pt", "Português · Portuguese"),
    ("pt-BR", "Português (Brasil) · Portuguese (Brazil)"),
    ("pt-PT", "Português (Portugal) · Portuguese (Portugal)"),
    ("es", "Español · Spanish"),
    ("fr", "Français · French"),
    ("de", "Deutsch · German"),
    ("it", "Italiano · Italian"),
    ("nl", "Nederlands · Dutch"),
    ("ja", "日本語 · Japanese"),
    ("zh", "中文 · Chinese"),
    ("ko", "한국어 · Korean"),
    ("ar", "العربية · Arabic"),
    ("hi", "हिन्दी · Hindi"),
    ("ru", "Русский · Russian"),
    ("uk", "Українська · Ukrainian"),
    ("pl", "Polski · Polish"),
    ("sv", "Svenska · Swedish"),
    ("da", "Dansk · Danish"),
    ("nb", "Norsk bokmål · Norwegian Bokmål"),
    ("no", "Norsk · Norwegian"),
    ("fi", "Suomi · Finnish"),
    ("el", "Ελληνικά · Greek"),
    ("cs", "Čeština · Czech"),
    ("sk", "Slovenčina · Slovak"),
    ("sl", "Slovenščina · Slovenian"),
    ("hr", "Hrvatski · Croatian"),
    ("ro", "Română · Romanian"),
    ("bg", "Български · Bulgarian"),
    ("hu", "Magyar · Hungarian"),
    ("et", "Eesti · Estonian"),
    ("lv", "Latviešu · Latvian"),
    ("lt", "Lietuvių · Lithuanian"),
    ("mt", "Malti · Maltese"),
    ("tr", "Türkçe · Turkish"),
    ("vi", "Tiếng Việt · Vietnamese"),
    ("id", "Bahasa Indonesia · Indonesian"),
    ("th", "ไทย · Thai"),
    ("ca", "Català · Catalan"),
];

pub(crate) fn language_name(tag: &str) -> &'static str {
    if tag.is_empty() || tag.eq_ignore_ascii_case("auto") {
        return "Detect automatically";
    }
    let base = tag.split('-').next().unwrap_or(tag);
    let name = |code: &str| {
        LANGUAGE_NAMES
            .iter()
            .find(|(known, _)| known.eq_ignore_ascii_case(code))
            .map(|(_, name)| *name)
    };
    name(tag).or_else(|| name(base)).unwrap_or("Other language")
}

/// Spoken countdown value in seconds (`"1 second"`, `"8 seconds"`).
pub(crate) fn spoken_seconds(seconds: u64) -> String {
    format!("{seconds} {}", plural(seconds, "second", "seconds"))
}

/// Spoken elapsed duration in words (`"45 seconds"`, `"1 minute 23 seconds"`).
pub(crate) fn spoken_duration(seconds: u64) -> String {
    let hours = seconds / 3600;
    let minutes = (seconds / 60) % 60;
    let secs = seconds % 60;
    let mut parts = Vec::new();
    if hours > 0 {
        parts.push(format!("{hours} {}", plural(hours, "hour", "hours")));
    }
    if minutes > 0 {
        parts.push(format!(
            "{minutes} {}",
            plural(minutes, "minute", "minutes")
        ));
    }
    if secs > 0 || parts.is_empty() {
        parts.push(spoken_seconds(secs));
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_dates_use_relative_days_and_include_a_different_year() {
        let today = NaiveDate::from_ymd_opt(2026, 11, 22).unwrap();
        let show = |iso| date_time(&DateTime::parse_from_rfc3339(iso).unwrap(), today);
        assert_eq!(show("2026-11-22T10:30:00+01:00"), "Today, 10:30");
        assert_eq!(show("2026-11-21T08:00:00+01:00"), "Yesterday, 08:00");
        assert_eq!(show("2026-11-19T08:37:00+01:00"), "Thu 19 Nov, 08:37");
        assert_eq!(show("2025-11-19T08:37:00+01:00"), "19 Nov 2025, 08:37");
        assert_eq!(spoken_length(427.), "7 minutes");
        assert_eq!(spoken_length(3900.), "1 hour 5 minutes");
    }

    #[test]
    fn due_dates_follow_the_calendar_and_speak_overdue() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        let due_on = |iso: &str, overdue| due(iso.parse().unwrap(), today, overdue);
        assert_eq!(
            due_on("2026-12-31", false),
            ("Today".into(), "Due today".into())
        );
        assert_eq!(
            due_on("2027-01-01", false),
            ("Tomorrow".into(), "Due tomorrow".into())
        );
        assert_eq!(
            due_on("2027-01-02", false),
            ("2 Jan 2027".into(), "Due Saturday 2 January 2027".into())
        );
        assert_eq!(
            due_on("2026-12-29", true),
            (
                "Tue 29 Dec".into(),
                "Due Tuesday 29 December, overdue".into()
            )
        );
    }

    #[test]
    fn spoken_positions_match_the_clock_precision() {
        assert_eq!(spoken_position(3.9), "3 seconds");
        assert_eq!(spoken_position(61.9), "1 minute 1 second");
        assert_eq!(spoken_position(3723.), "1 hour 2 minutes 3 seconds");
        assert_eq!(spoken_position(f64::INFINITY), "0 seconds");
        assert_eq!(spoken_position(-1.), "0 seconds");
    }

    #[test]
    fn spoken_dates_name_the_day_and_time() {
        let today = NaiveDate::from_ymd_opt(2026, 11, 22).unwrap();
        let speak = |iso| spoken_date_time_on(&DateTime::parse_from_rfc3339(iso).unwrap(), today);
        assert_eq!(speak("2026-11-22T10:30:00+01:00"), "today at 10:30");
        assert_eq!(speak("2026-11-21T08:00:00+01:00"), "yesterday at 08:00");
        assert_eq!(
            speak("2026-11-19T08:37:00+01:00"),
            "Thursday 19 November at 08:37"
        );
        assert_eq!(
            speak("2025-11-19T08:37:00+01:00"),
            "Wednesday 19 November 2025 at 08:37"
        );
    }

    #[test]
    fn counts_and_progress_follow_the_desktop_copy() {
        assert_eq!(plural(0, "event", "events"), "events");
        assert_eq!(plural(1, "event", "events"), "event");
        assert_eq!(plural(2, "event", "events"), "events");
        assert_eq!(progress_percent(0.425).as_deref(), Some("43%"));
        assert_eq!(progress_percent(1.2).as_deref(), Some("100%"));
        assert_eq!(progress_percent(f64::NAN), None);
    }
}

#[cfg(test)]
mod prop_tests {
    use super::*;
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

    fn naive_date_strategy() -> impl Strategy<Value = NaiveDate> {
        // Range covering leap years, century boundaries, normal years, and extremes.
        prop_oneof![
            Just(NaiveDate::MIN),
            Just(NaiveDate::MAX),
            Just(NaiveDate::from_ymd_opt(2026, 12, 31).unwrap()),
            Just(NaiveDate::from_ymd_opt(2027, 1, 1).unwrap()),
            Just(NaiveDate::from_ymd_opt(2024, 2, 29).unwrap()),
            (1970i32..=2100i32, 1u32..=366u32).prop_filter_map("valid ordinal date", |(y, ord)| {
                NaiveDate::from_yo_opt(y, ord)
            }),
        ]
    }

    fn any_f64_special() -> impl Strategy<Value = f64> {
        prop_oneof![
            Just(f64::NAN),
            Just(f64::INFINITY),
            Just(f64::NEG_INFINITY),
            Just(0.0),
            Just(-0.0),
            Just(-42.5),
            Just(0.9),
            Just(59.9),
            Just(60.0),
            Just(3599.9),
            Just(3600.0),
            Just(f64::MAX),
            Just(f64::MIN),
            0.0f64..=100_000.0f64,
            any::<f64>(),
        ]
    }

    proptest! {
        #![proptest_config(prop_config(4000))]

        #[test]
        fn prop_plural_and_count_follow_singular_for_one_only(n in any::<u64>()) {
            let w = plural(n, "item", "items");
            if n == 1 {
                prop_assert_eq!(w, "item");
                prop_assert_eq!(count(n, "item", "items"), "1 item");
                prop_assert_eq!(spoken_seconds(n), "1 second");
            } else {
                prop_assert_eq!(w, "items");
                prop_assert_eq!(count(n, "item", "items"), format!("{n} items"));
                prop_assert_eq!(spoken_seconds(n), format!("{n} seconds"));
            }
        }

        #[test]
        fn prop_format_clock_and_spoken_position_match_precision(secs in any_f64_special()) {
            let clock = format_clock(secs);
            let spoken = spoken_position(secs);
            prop_assert!(!clock.is_empty() && !spoken.is_empty());
            let t = clock_seconds(secs);
            let parts: Vec<&str> = clock.split(':').collect();
            if t >= 3600 {
                prop_assert_eq!(parts.len(), 3, "clock >= 1h must be h:mm:ss, got {:?}", clock);
                prop_assert_eq!(parts[1].len(), 2);
                prop_assert_eq!(parts[2].len(), 2);
            } else {
                prop_assert_eq!(parts.len(), 2, "clock < 1h must be m:ss, got {:?}", clock);
                prop_assert_eq!(parts[1].len(), 2);
            }
            // Spoken duration singular/plural checks.
            prop_assert!(!spoken.contains(" 1 hours") && !spoken.starts_with("1 hours"));
            prop_assert!(!spoken.contains(" 1 minutes") && !spoken.starts_with("1 minutes"));
            prop_assert!(!spoken.contains(" 1 seconds") && !spoken.starts_with("1 seconds"));
            prop_assert!(!spoken.contains("0 second "));
        }

        #[test]
        fn prop_spoken_length_and_estimate_never_panic_and_match_units(secs in any_f64_special()) {
            let len_s = spoken_length(secs);
            let est_s = spoken_estimate(secs);
            prop_assert!(!len_s.is_empty());
            prop_assert!(!est_s.is_empty());
            if broscribe_core::display_units::estimated_seconds(secs) == 0 {
                prop_assert_eq!(est_s, "under 1 minute");
            } else {
                prop_assert!(est_s.starts_with("about "));
            }
        }

        #[test]
        fn prop_dates_and_due_dates_follow_design_words(
            day in naive_date_strategy(),
            today in naive_date_strategy(),
            overdue in any::<bool>(),
        ) {
            let short = date(day, today);
            let spoken = spoken_day(day, today);
            let heading = date_heading(day, today);
            let (due_shown, due_spoken) = due(day, today, overdue);

            prop_assert!(!short.is_empty() && !spoken.is_empty() && !heading.is_empty());
            prop_assert!(due_spoken.starts_with("Due "));
            prop_assert_eq!(due_spoken.ends_with(", overdue"), overdue);

            if day == today {
                prop_assert_eq!(short, "Today");
                prop_assert_eq!(spoken, "today");
                prop_assert_eq!(heading, "Today");
                prop_assert_eq!(due_shown, "Today");
            } else if today.pred_opt() == Some(day) {
                prop_assert_eq!(short, "Yesterday");
                prop_assert_eq!(spoken, "yesterday");
                prop_assert_eq!(heading, "Yesterday");
                prop_assert_eq!(due_shown, "Yesterday");
            } else {
                let year = day.year().to_string();
                if day.year() == today.year() {
                    prop_assert!(!short.contains(&year), "same-year short date must omit year: {short:?}");
                    prop_assert!(!spoken.contains(&year), "same-year spoken date must omit year: {spoken:?}");
                } else {
                    prop_assert!(short.contains(&year), "other-year short date must include year: {short:?}");
                    prop_assert!(spoken.contains(&year), "other-year spoken date must include year: {spoken:?}");
                }
                if today.succ_opt() == Some(day) {
                    prop_assert_eq!(due_shown, "Tomorrow");
                    prop_assert!(due_spoken.starts_with("Due tomorrow"));
                }
            }
        }

        #[test]
        fn prop_progress_percent_and_threshold_never_panic(
            fraction in any_f64_special(),
            thresh in prop_oneof![Just(f32::NAN), Just(f32::INFINITY), 0.0f32..=1.0f32, any::<f32>()],
        ) {
            match progress_value(fraction) {
                None => {
                    prop_assert!(!fraction.is_finite());
                    prop_assert_eq!(progress_percent(fraction), None);
                }
                Some(pct) => {
                    prop_assert!(fraction.is_finite());
                    prop_assert!(pct <= 100);
                    prop_assert_eq!(progress_percent(fraction), Some(format!("{pct}%")));
                }
            }
            let tp = threshold_percent(thresh);
            prop_assert!(tp.ends_with('%'));
        }

        #[test]
        fn prop_language_name_handles_arbitrary_tags(tag in "\\PC{0,40}") {
            let name = language_name(&tag);
            prop_assert!(!name.is_empty());
            if tag.is_empty() || tag.eq_ignore_ascii_case("auto") {
                prop_assert_eq!(name, "Detect automatically");
            }
        }

        #[test]
        fn prop_refusal_text_never_panics_and_strips_paths(
            prefix in "[a-zA-Z0-9 ,.-]{0,30}",
            dir in "[a-z0-9_-]{1,12}",
            subdir in "[a-z0-9_-]{1,12}",
            file in "[a-z0-9_-]{1,12}\\.toml",
            raw in "\\PC{0,100}",
        ) {
            // Arbitrary UTF-8 never panics.
            let _ = crate::jobs::refusal_text(&raw);

            // Absolute Unix, home, and Windows paths are shortened so private parent directories never leak.
            let secret_dir = format!("private_{dir}_{subdir}");
            for path in [
                format!("/{secret_dir}/{file}"),
                format!("~/{secret_dir}/{file}"),
                format!("C:\\{secret_dir}\\{file}"),
            ] {
                let msg = format!("{prefix} {path} failed");
                let sanitized = crate::jobs::refusal_text(&msg);
                prop_assert!(
                    !sanitized.contains(&secret_dir),
                    "refusal_text leaked private directory {:?} from {:?} in {:?}",
                    secret_dir,
                    path,
                    sanitized
                );
            }
        }
    }
}
