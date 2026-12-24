//! Local dates, playback positions and durations for the desktop UI.

use chrono::{DateTime, Datelike, FixedOffset, Local, NaiveDate, TimeZone as _, Timelike, Weekday};

pub use broscribe_core::display_units::{bytes, estimate, length};

use crate::i18n::{self, Key, Locale, PluralKey};

#[cfg(test)]
pub(crate) fn spoken_length(seconds: f64) -> String {
    spoken_length_in(Locale::EnUs, seconds)
}

/// Voice numbers identify a speaker within a meeting. Keep the digits stable
/// across languages, just like the markers on the transcript and avatars.
pub(crate) fn voice_number_in(locale: Locale, number: u32) -> String {
    i18n::fmt_in(locale, Key::ReviewVoice, &[("number", &number.to_string())])
}

pub(crate) fn voice_label_in(locale: Locale, id: broscribe_core::SpeakerId) -> String {
    voice_number_in(locale, id.number())
}

/// The words the index writes a voice without a name with, as the meeting page does.
pub(crate) fn voice_words_in(locale: Locale) -> broscribe_core::render::VoiceWords {
    let unknown = i18n::t_in(locale, Key::MeetingVoiceUnknown);
    broscribe_core::render::VoiceWords {
        voice: i18n::t_in(locale, Key::ReviewVoice).to_owned(),
        microphone: i18n::fmt_in(locale, Key::MeetingVoiceMic, &[("voice", unknown)]),
    }
}

/// Numeric part only. Callers supply the localized voice similarity label.
pub(crate) fn voice_score_number_in(locale: Locale, score: impl Into<f64>) -> String {
    let score = score.into();
    let score = format!("{score:.2}");
    match locale {
        Locale::EnUs => score,
        Locale::PtBr | Locale::FrFr => score.replace('.', ","),
    }
}

pub(crate) fn closer_person_reason_in(name: &str, score: f32, cx: &gpui::App) -> String {
    let score = voice_score_number_in(i18n::locale(cx), score);
    i18n::fmt(
        Key::PeopleSectionCloser,
        &[("name", name), ("score", &score)],
        cx,
    )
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

pub(crate) fn progress_value(fraction: f64) -> Option<u8> {
    fraction
        .is_finite()
        .then(|| (fraction.clamp(0., 1.) * 100.).round() as u8)
}

/// Stable tags and autonyms in picker order. Localized glosses come from the catalogue.
pub(crate) const LANGUAGE_NAMES: &[(&str, (&str, Key))] = &[
    ("en", ("English", Key::LanguageNameEn)),
    ("pt", ("Português", Key::LanguageNamePt)),
    ("pt-BR", ("Português (Brasil)", Key::LanguageNamePtBr)),
    ("pt-PT", ("Português (Portugal)", Key::LanguageNamePtPt)),
    ("es", ("Español", Key::LanguageNameEs)),
    ("fr", ("Français", Key::LanguageNameFr)),
    ("de", ("Deutsch", Key::LanguageNameDe)),
    ("it", ("Italiano", Key::LanguageNameIt)),
    ("nl", ("Nederlands", Key::LanguageNameNl)),
    ("ja", ("日本語", Key::LanguageNameJa)),
    ("zh", ("中文", Key::LanguageNameZh)),
    ("ko", ("한국어", Key::LanguageNameKo)),
    ("ar", ("العربية", Key::LanguageNameAr)),
    ("hi", ("हिन्दी", Key::LanguageNameHi)),
    ("ru", ("Русский", Key::LanguageNameRu)),
    ("uk", ("Українська", Key::LanguageNameUk)),
    ("pl", ("Polski", Key::LanguageNamePl)),
    ("sv", ("Svenska", Key::LanguageNameSv)),
    ("da", ("Dansk", Key::LanguageNameDa)),
    ("nb", ("Norsk bokmål", Key::LanguageNameNb)),
    ("no", ("Norsk", Key::LanguageNameNo)),
    ("fi", ("Suomi", Key::LanguageNameFi)),
    ("el", ("Ελληνικά", Key::LanguageNameEl)),
    ("cs", ("Čeština", Key::LanguageNameCs)),
    ("sk", ("Slovenčina", Key::LanguageNameSk)),
    ("sl", ("Slovenščina", Key::LanguageNameSl)),
    ("hr", ("Hrvatski", Key::LanguageNameHr)),
    ("ro", ("Română", Key::LanguageNameRo)),
    ("bg", ("Български", Key::LanguageNameBg)),
    ("hu", ("Magyar", Key::LanguageNameHu)),
    ("et", ("Eesti", Key::LanguageNameEt)),
    ("lv", ("Latviešu", Key::LanguageNameLv)),
    ("lt", ("Lietuvių", Key::LanguageNameLt)),
    ("mt", ("Malti", Key::LanguageNameMt)),
    ("tr", ("Türkçe", Key::LanguageNameTr)),
    ("vi", ("Tiếng Việt", Key::LanguageNameVi)),
    ("id", ("Bahasa Indonesia", Key::LanguageNameId)),
    ("th", ("ไทย", Key::LanguageNameTh)),
    ("ca", ("Català", Key::LanguageNameCa)),
];

fn language_names(code: &str) -> Option<(&'static str, Key)> {
    LANGUAGE_NAMES
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(code))
        .map(|(_, names)| *names)
}

pub(crate) fn language_autonym(tag: &str) -> &str {
    language_names(tag)
        .or_else(|| {
            tag.split_once('-')
                .and_then(|(base, _)| language_names(base))
        })
        .map_or(tag, |(autonym, _)| autonym)
}

pub(crate) fn language_label_in(locale: Locale, (autonym, key): (&str, Key)) -> String {
    let exonym = i18n::t_in(locale, key);
    if autonym == exonym {
        autonym.to_owned()
    } else {
        format!("{autonym} · {exonym}")
    }
}

fn known_language_name_in(locale: Locale, code: &str) -> Option<String> {
    language_names(code).map(|names| language_label_in(locale, names))
}

pub(crate) fn language_name_in(locale: Locale, tag: &str) -> String {
    if tag.is_empty() || tag.eq_ignore_ascii_case("auto") {
        return i18n::t_in(locale, Key::FormatLanguageDetectAutomatically).to_owned();
    }
    let base = tag.split('-').next().unwrap_or(tag);
    known_language_name_in(locale, tag)
        .or_else(|| known_language_name_in(locale, base))
        .unwrap_or_else(|| i18n::t_in(locale, Key::FormatLanguageOther).to_owned())
}

/// Human-readable display name for a language tag in pickers.
/// Known tags resolve from `LANGUAGE_NAMES`, unlisted regional variants preserve
/// their canonical tag (e.g. `"Français · French (fr-CA)"`), and unknown BCP 47
/// tags keep their canonical code instead of collapsing into `"Other language"`.
pub(crate) fn language_display_name_in(locale: Locale, tag: &str) -> String {
    let trimmed = tag.trim();
    let canonical = broscribe_core::config::normalize_language_tag(trimmed)
        .unwrap_or_else(|| trimmed.to_owned());
    if let Some(exact) = known_language_name_in(locale, &canonical)
        .or_else(|| known_language_name_in(locale, trimmed))
    {
        return exact;
    }
    if let Some((base, _)) = canonical.split_once('-')
        && let Some(base_name) = known_language_name_in(locale, base)
    {
        return format!("{base_name} ({canonical})");
    }
    canonical
}

const fn weekday_index(day: Weekday) -> usize {
    day.num_days_from_monday() as usize
}

pub(super) fn short_weekday(locale: Locale, day: Weekday) -> &'static str {
    const EN: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    const PT: [&str; 7] = ["seg.", "ter.", "qua.", "qui.", "sex.", "sáb.", "dom."];
    const FR: [&str; 7] = ["lun.", "mar.", "mer.", "jeu.", "ven.", "sam.", "dim."];
    let idx = weekday_index(day);
    match locale {
        Locale::EnUs => EN[idx],
        Locale::PtBr => PT[idx],
        Locale::FrFr => FR[idx],
    }
}

pub(super) fn full_weekday(locale: Locale, day: Weekday) -> &'static str {
    const EN: [&str; 7] = [
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
    ];
    const PT: [&str; 7] = [
        "segunda-feira",
        "terça-feira",
        "quarta-feira",
        "quinta-feira",
        "sexta-feira",
        "sábado",
        "domingo",
    ];
    const FR: [&str; 7] = [
        "lundi", "mardi", "mercredi", "jeudi", "vendredi", "samedi", "dimanche",
    ];
    let idx = weekday_index(day);
    match locale {
        Locale::EnUs => EN[idx],
        Locale::PtBr => PT[idx],
        Locale::FrFr => FR[idx],
    }
}

pub(super) fn short_month(locale: Locale, month0: usize) -> &'static str {
    const EN: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    const PT: [&str; 12] = [
        "jan.", "fev.", "mar.", "abr.", "mai.", "jun.", "jul.", "ago.", "set.", "out.", "nov.",
        "dez.",
    ];
    const FR: [&str; 12] = [
        "janv.", "févr.", "mars", "avr.", "mai", "juin", "juil.", "août", "sept.", "oct.", "nov.",
        "déc.",
    ];
    match locale {
        Locale::EnUs => EN[month0],
        Locale::PtBr => PT[month0],
        Locale::FrFr => FR[month0],
    }
}

pub(crate) fn full_month(locale: Locale, month0: usize) -> &'static str {
    const EN: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    const PT: [&str; 12] = [
        "janeiro",
        "fevereiro",
        "março",
        "abril",
        "maio",
        "junho",
        "julho",
        "agosto",
        "setembro",
        "outubro",
        "novembro",
        "dezembro",
    ];
    const FR: [&str; 12] = [
        "janvier",
        "février",
        "mars",
        "avril",
        "mai",
        "juin",
        "juillet",
        "août",
        "septembre",
        "octobre",
        "novembre",
        "décembre",
    ];
    match locale {
        Locale::EnUs => EN[month0],
        Locale::PtBr => PT[month0],
        Locale::FrFr => FR[month0],
    }
}

pub(crate) fn month_day_year(locale: Locale, day: NaiveDate) -> String {
    let m = short_month(locale, day.month0() as usize);
    let d = day.day();
    let y = day.year();
    match locale {
        Locale::EnUs => format!("{m} {d}, {y}"),
        Locale::PtBr => format!("{d} de {m} de {y}"),
        Locale::FrFr => format!("{d} {m} {y}"),
    }
}

/// Localized time: 12-hour with `U+00A0` NBSP in `en-US`, 24-hour in `pt-BR`/`fr-FR`.
pub(crate) fn time_in(locale: Locale, at: &impl Timelike) -> String {
    match locale {
        Locale::EnUs => {
            let (is_pm, hour12) = at.hour12();
            let suffix = if is_pm { "PM" } else { "AM" };
            format!("{hour12}:{:02}\u{00a0}{suffix}", at.minute())
        }
        Locale::PtBr | Locale::FrFr => format!("{:02}:{:02}", at.hour(), at.minute()),
    }
}

/// A date and wall-clock time as entered, without interpreting a time zone.
pub(crate) fn calendar_date_time_in(locale: Locale, value: chrono::NaiveDateTime) -> String {
    i18n::fmt_in(
        locale,
        Key::FormatDateCommaTime,
        &[
            ("date", &month_day_year(locale, value.date())),
            ("time", &time_in(locale, &value)),
        ],
    )
}

/// Localized time in the local timezone.
pub fn local_time_in(locale: Locale, at: &DateTime<FixedOffset>) -> String {
    time_in(locale, &at.with_timezone(&Local))
}

/// Full weekday + day + month used in the Today header banner.
pub(crate) fn today_banner_date_in(locale: Locale, day: NaiveDate) -> String {
    let wd = full_weekday(locale, day.weekday());
    let m = full_month(locale, day.month0() as usize);
    let d = day.day();
    match locale {
        Locale::EnUs => format!("{wd}, {m} {d}"),
        Locale::PtBr => format!("{wd}, {d} de {m}"),
        Locale::FrFr => format!("{wd} {d} {m}"),
    }
}

fn date_for_in(locale: Locale, day: NaiveDate, today: NaiveDate) -> String {
    if day == today {
        i18n::t_in(locale, Key::FormatToday).to_owned()
    } else if today.pred_opt() == Some(day) {
        i18n::t_in(locale, Key::FormatYesterday).to_owned()
    } else if day.year() == today.year() {
        let wd = short_weekday(locale, day.weekday());
        let m = short_month(locale, day.month0() as usize);
        let d = day.day();
        match locale {
            Locale::EnUs => format!("{wd}, {m} {d}"),
            Locale::PtBr => format!("{wd}, {d} de {m}"),
            Locale::FrFr => format!("{wd} {d} {m}"),
        }
    } else {
        month_day_year(locale, day)
    }
}

/// The full calendar date for date pickers and deadlines outside this year.
pub(crate) fn calendar_day_in(locale: Locale, day: NaiveDate) -> String {
    let wd = full_weekday(locale, day.weekday());
    let m = full_month(locale, day.month0() as usize);
    let d = day.day();
    let y = day.year();
    match locale {
        Locale::EnUs => format!("{wd}, {m} {d}, {y}"),
        Locale::PtBr => format!("{wd}, {d} de {m} de {y}"),
        Locale::FrFr => format!("{wd} {d} {m} {y}"),
    }
}

/// Localized spoken relative/weekday date.
pub(crate) fn spoken_day_in(locale: Locale, day: NaiveDate, today: NaiveDate) -> String {
    if day == today {
        i18n::t_in(locale, Key::FormatTodayLower).to_owned()
    } else if today.pred_opt() == Some(day) {
        i18n::t_in(locale, Key::FormatYesterdayLower).to_owned()
    } else if day.year() == today.year() {
        today_banner_date_in(locale, day)
    } else {
        calendar_day_in(locale, day)
    }
}

/// Localized short relative date in the local timezone.
pub fn local_date_in(locale: Locale, at: &DateTime<FixedOffset>) -> String {
    date_for_in(
        locale,
        at.with_timezone(&Local).date_naive(),
        Local::now().date_naive(),
    )
}

/// Localized spoken date in the local timezone.
pub(crate) fn spoken_local_date_in(locale: Locale, at: &DateTime<FixedOffset>) -> String {
    spoken_day_in(
        locale,
        at.with_timezone(&Local).date_naive(),
        Local::now().date_naive(),
    )
}

pub(crate) fn date_time_in<Tz: chrono::TimeZone>(
    locale: Locale,
    at: &DateTime<Tz>,
    today: NaiveDate,
) -> String {
    let date_s = date_for_in(locale, at.date_naive(), today);
    let time_s = time_in(locale, at);
    i18n::fmt_in(
        locale,
        Key::FormatDateCommaTime,
        &[("date", &date_s), ("time", &time_s)],
    )
}

/// Localized date and time in the local timezone.
pub fn local_date_time_in(locale: Locale, at: &DateTime<FixedOffset>) -> String {
    date_time_in(locale, &at.with_timezone(&Local), Local::now().date_naive())
}

pub(crate) fn spoken_date_time_on_in<Tz: chrono::TimeZone>(
    locale: Locale,
    at: &DateTime<Tz>,
    today: NaiveDate,
) -> String {
    let date_s = spoken_day_in(locale, at.date_naive(), today);
    let time_s = time_in(locale, at);
    i18n::fmt_in(
        locale,
        Key::FormatDateAtTime,
        &[("date", &date_s), ("time", &time_s)],
    )
}

pub(crate) fn spoken_date_time_in(locale: Locale, at: &DateTime<FixedOffset>) -> String {
    let local = at.with_timezone(&Local);
    spoken_date_time_on_in(locale, &local, Local::now().date_naive())
}

pub(crate) fn recording_from_in(locale: Locale, at: &DateTime<FixedOffset>) -> String {
    recording_from_local_in(locale, at.with_timezone(&Local).naive_local())
}

/// A loaded job can have a blank title. Leave every saved name literal.
pub(crate) fn job_meeting_title_in(locale: Locale, title: &str) -> &str {
    if title.trim().is_empty() {
        i18n::t_in(locale, Key::CommonUntitledMeeting)
    } else {
        title
    }
}

/// A session ID already contains a local wall clock. Do not shift it again.
pub(crate) fn recording_from_local_in(locale: Locale, local: chrono::NaiveDateTime) -> String {
    let day = month_day_year(locale, local.date());
    let stamp = i18n::fmt_in(
        locale,
        Key::FormatDateAtTime,
        &[("date", &day), ("time", &time_in(locale, &local))],
    );
    i18n::fmt_in(locale, Key::FormatRecordingFrom, &[("date", &stamp)])
}

/// Local midnight can be skipped by a time-zone transition: the first
/// representable minute on that date (or the following one).
pub(crate) fn start_of_day(day: NaiveDate) -> Option<DateTime<FixedOffset>> {
    let midnight = day.and_hms_opt(0, 0, 0)?;
    (0..=1440).find_map(|minute| {
        let at = midnight.checked_add_signed(chrono::TimeDelta::minutes(minute))?;
        Local
            .from_local_datetime(&at)
            .earliest()
            .map(|at| at.fixed_offset())
    })
}

/// Today's date and the UTC offset of its midnight, which another time zone
/// can change on the same date.
pub(crate) type LocalDay = (NaiveDate, Option<FixedOffset>);

pub(crate) fn local_day() -> LocalDay {
    let today = Local::now().date_naive();
    (today, start_of_day(today).map(|at| *at.offset()))
}

pub(crate) fn date_heading_in(locale: Locale, day: NaiveDate, today: NaiveDate) -> String {
    if day == today || today.pred_opt() == Some(day) {
        date_for_in(locale, day, today)
    } else {
        spoken_day_in(locale, day, today)
    }
}

/// A due date is a calendar day, already in the user's local calendar.
pub(crate) fn due_in(
    locale: Locale,
    day: NaiveDate,
    today: NaiveDate,
    overdue: bool,
) -> (String, String) {
    due_labels_in(locale, day, today, overdue, None)
}

/// A caption such as “Due today” uses the spoken form of relative dates.
/// Absolute dates stay abbreviated on screen, even inside a caption.
pub(crate) fn due_labels_in(
    locale: Locale,
    day: NaiveDate,
    today: NaiveDate,
    overdue: bool,
    caption: Option<Key>,
) -> (String, String) {
    let offset = (day - today).num_days();
    let (shown, spoken) = if offset == 1 {
        (
            i18n::t_in(locale, Key::FormatTomorrow).to_owned(),
            i18n::t_in(locale, Key::FormatTomorrowLower).to_owned(),
        )
    } else {
        (
            date_for_in(locale, day, today),
            spoken_day_in(locale, day, today),
        )
    };
    let shown = if let Some(key) = caption {
        let date = if offset.abs() <= 1 { &spoken } else { &shown };
        i18n::fmt_in(locale, key, &[("date", date)])
    } else {
        shown
    };
    let key = if overdue {
        Key::FormatDueOverdue
    } else {
        Key::FormatDueOn
    };
    let aria = i18n::fmt_in(locale, key, &[("date", &spoken)]);
    (shown, aria)
}

/// Decimal storage units localized (`o/ko/Mo/Go/To` and `,` in `fr-FR`, `,` in `pt-BR`).
pub fn bytes_in(locale: Locale, bytes: u64) -> String {
    use broscribe_core::display_units::{ByteUnit, byte_parts};

    let (mut number, unit) = byte_parts(bytes);
    if locale != Locale::EnUs {
        number = number.replace('.', ",");
    }
    if locale == Locale::FrFr {
        let suffix = match unit {
            ByteUnit::Byte => "o",
            ByteUnit::Kilobyte => "ko",
            ByteUnit::Megabyte => "Mo",
            ByteUnit::Gigabyte => "Go",
            ByteUnit::Terabyte => "To",
        };
        format!("{number}\u{00a0}{suffix}")
    } else {
        format!("{number} {}", unit.symbol())
    }
}

/// Compact localized duration (`s`, `min`, `h`, using `U+00A0` in `fr-FR`).
pub fn length_in(locale: Locale, seconds: f64) -> String {
    let seconds = broscribe_core::display_units::displayed_length_seconds(seconds);
    let minutes = seconds / 60;
    let sep = if locale == Locale::FrFr {
        "\u{00a0}"
    } else {
        " "
    };
    match minutes {
        0 => format!("{seconds}{sep}s"),
        1..=59 => format!("{minutes}{sep}min"),
        _ if minutes.is_multiple_of(60) => format!("{}{sep}h", minutes / 60),
        _ => format!("{}{sep}h {:02}{sep}min", minutes / 60, minutes % 60),
    }
}

/// Conservative localized estimate rounded down to the minute.
pub fn estimate_in(locale: Locale, seconds: f64) -> String {
    match broscribe_core::display_units::estimated_seconds(seconds) {
        0 => i18n::t_in(locale, Key::FormatUnderOneMin).to_owned(),
        secs => {
            let duration = length_in(locale, secs as f64);
            i18n::fmt_in(locale, Key::FormatAboutDuration, &[("duration", &duration)])
        }
    }
}

pub(crate) fn spoken_seconds_in(locale: Locale, seconds: u64) -> String {
    i18n::plural_in(locale, PluralKey::FormatSeconds, seconds)
}

pub(crate) fn spoken_duration_in(locale: Locale, seconds: u64) -> String {
    let hours = seconds / 3600;
    let minutes = (seconds / 60) % 60;
    let secs = seconds % 60;
    let mut parts = Vec::new();
    if hours > 0 {
        parts.push(i18n::plural_in(locale, PluralKey::FormatHours, hours));
    }
    if minutes > 0 {
        parts.push(i18n::plural_in(locale, PluralKey::FormatMinutes, minutes));
    }
    if secs > 0 || parts.is_empty() {
        parts.push(spoken_seconds_in(locale, secs));
    }
    parts.join(" ")
}

pub(crate) fn spoken_length_in(locale: Locale, seconds: f64) -> String {
    spoken_duration_in(
        locale,
        broscribe_core::display_units::displayed_length_seconds(seconds),
    )
}

pub(crate) fn spoken_estimate_in(locale: Locale, seconds: f64) -> String {
    match broscribe_core::display_units::estimated_seconds(seconds) {
        0 => i18n::t_in(locale, Key::FormatUnderOneMinute).to_owned(),
        secs => {
            let duration = spoken_duration_in(locale, secs);
            i18n::fmt_in(locale, Key::FormatAboutDuration, &[("duration", &duration)])
        }
    }
}

/// Review/speaker duration string, clamping sub-second non-zero speech to
/// `<1s` (visual) or the localized subsecond phrase (spoken).
pub(crate) fn review_duration_in(locale: Locale, seconds: f64, spoken: bool) -> String {
    if seconds > 0.0 && seconds < 1.0 {
        if spoken {
            i18n::t_in(locale, Key::ReviewSubsecond).to_owned()
        } else {
            format!("<{}", length_in(locale, 1.))
        }
    } else if spoken {
        spoken_length_in(locale, seconds)
    } else {
        length_in(locale, seconds)
    }
}

pub(crate) fn spoken_position_in(locale: Locale, seconds: f64) -> String {
    spoken_duration_in(locale, clock_seconds(seconds))
}

pub(crate) fn percent_in(locale: Locale, value: u8) -> String {
    match locale {
        Locale::EnUs | Locale::PtBr => format!("{value}%"),
        Locale::FrFr => format!("{value}\u{00a0}%"),
    }
}

/// A configured similarity threshold displayed as a percentage in `locale`.
pub(crate) fn threshold_percent_in(locale: Locale, fraction: f32) -> String {
    let number = format!("{:.2}", fraction * 100.0);
    let trimmed = number.trim_end_matches('0').trim_end_matches('.');
    match locale {
        Locale::EnUs => format!("{trimmed}%"),
        Locale::PtBr => format!("{}%", trimmed.replace('.', ",")),
        Locale::FrFr => format!("{}\u{00a0}%", trimmed.replace('.', ",")),
    }
}

pub(crate) fn progress_percent_in(locale: Locale, fraction: f64) -> Option<String> {
    progress_value(fraction).map(|value| percent_in(locale, value))
}

pub(crate) fn seconds_in(locale: Locale, value: u64) -> String {
    match locale {
        Locale::EnUs | Locale::PtBr => format!("{value} s"),
        Locale::FrFr => format!("{value}\u{00a0}s"),
    }
}

/// Format a non-negative integer with locale thousands grouping (`,` in en-US,
/// `.` in pt-BR, `U+00A0` in fr-FR).
pub fn integer_in(locale: Locale, value: usize) -> String {
    count_in(locale, value as u64)
}

pub(crate) fn count_in(locale: Locale, value: u64) -> String {
    let sep = match locale {
        Locale::EnUs => ',',
        Locale::PtBr => '.',
        Locale::FrFr => '\u{00a0}',
    };
    let digits = value.to_string();
    if digits.len() <= 3 {
        return digits;
    }
    let mut out = String::with_capacity(digits.len() + (digits.len() - 1) / 3);
    for (idx, ch) in digits.chars().enumerate() {
        let remaining = digits.len() - idx;
        if idx > 0 && remaining.is_multiple_of(3) {
            out.push(sep);
        }
        out.push(ch);
    }
    out
}

/// Format an estimated MCP token budget (`695 tokens`, `1.5k tokens`, `16k tokens`)
/// according to `locale`.
pub fn token_count_in(locale: Locale, tokens: usize) -> String {
    if tokens >= 1000 {
        let tenths_total = (tokens + 50) / 100;
        let whole = tenths_total / 10;
        let frac = tenths_total % 10;
        let sep = match locale {
            Locale::EnUs => '.',
            Locale::PtBr | Locale::FrFr => ',',
        };
        let num = if frac == 0 {
            integer_in(locale, whole)
        } else {
            format!("{}{sep}{frac}", integer_in(locale, whole))
        };
        i18n::fmt_in(locale, Key::SettingsAiToolsChooseTokensK, &[("n", &num)])
    } else {
        i18n::plural_in(
            locale,
            i18n::PluralKey::SettingsAiToolsChooseTokensSmall,
            tokens as u64,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_dates_use_relative_days_and_include_a_different_year() {
        let today = NaiveDate::from_ymd_opt(2026, 11, 22).unwrap();
        let show = |iso| {
            date_time_in(
                Locale::EnUs,
                &DateTime::parse_from_rfc3339(iso).unwrap(),
                today,
            )
        };
        assert_eq!(show("2026-11-22T10:30:00+01:00"), "Today, 10:30\u{00a0}AM");
        assert_eq!(
            show("2026-11-21T08:00:00+01:00"),
            "Yesterday, 8:00\u{00a0}AM"
        );
        assert_eq!(
            show("2026-11-19T08:37:00+01:00"),
            "Thu, Nov 19, 8:37\u{00a0}AM"
        );
        assert_eq!(
            show("2025-11-19T08:37:00+01:00"),
            "Nov 19, 2025, 8:37\u{00a0}AM"
        );
        assert_eq!(spoken_length(427.), "7 minutes");
        assert_eq!(spoken_length(3900.), "1 hour 5 minutes");
    }

    #[test]
    fn due_dates_follow_the_calendar_and_speak_overdue() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        let due_on =
            |iso: &str, overdue| due_in(Locale::EnUs, iso.parse().unwrap(), today, overdue);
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
            ("Jan 2, 2027".into(), "Due Saturday, January 2, 2027".into())
        );
        assert_eq!(
            due_on("2026-12-29", true),
            (
                "Tue, Dec 29".into(),
                "Due Tuesday, December 29, overdue".into()
            )
        );
    }

    #[test]
    fn spoken_positions_match_the_clock_precision() {
        assert_eq!(spoken_position_in(Locale::EnUs, 3.9), "3 seconds");
        assert_eq!(spoken_position_in(Locale::EnUs, 61.9), "1 minute 1 second");
        assert_eq!(
            spoken_position_in(Locale::EnUs, 3723.),
            "1 hour 2 minutes 3 seconds"
        );
        assert_eq!(spoken_position_in(Locale::EnUs, f64::INFINITY), "0 seconds");
        assert_eq!(spoken_position_in(Locale::EnUs, -1.), "0 seconds");
    }

    #[test]
    fn spoken_dates_name_the_day_and_time() {
        let today = NaiveDate::from_ymd_opt(2026, 11, 22).unwrap();
        let speak = |iso| {
            spoken_date_time_on_in(
                Locale::EnUs,
                &DateTime::parse_from_rfc3339(iso).unwrap(),
                today,
            )
        };
        assert_eq!(
            speak("2026-11-22T10:30:00+01:00"),
            "today at 10:30\u{00a0}AM"
        );
        assert_eq!(
            speak("2026-11-21T08:00:00+01:00"),
            "yesterday at 8:00\u{00a0}AM"
        );
        assert_eq!(
            speak("2026-11-19T08:37:00+01:00"),
            "Thursday, November 19 at 8:37\u{00a0}AM"
        );
        assert_eq!(
            speak("2025-11-19T08:37:00+01:00"),
            "Wednesday, November 19, 2025 at 8:37\u{00a0}AM"
        );
    }

    #[test]
    fn progress_follows_the_desktop_copy() {
        assert_eq!(
            progress_percent_in(Locale::EnUs, 0.425).as_deref(),
            Some("43%")
        );
        assert_eq!(
            progress_percent_in(Locale::EnUs, 1.2).as_deref(),
            Some("100%")
        );
        assert_eq!(progress_percent_in(Locale::EnUs, f64::NAN), None);
        for (value, en, pt, fr) in [
            (0, "0", "0", "0"),
            (999, "999", "999", "999"),
            (4000, "4,000", "4.000", "4\u{00a0}000"),
            (8000, "8,000", "8.000", "8\u{00a0}000"),
        ] {
            assert_eq!(integer_in(Locale::EnUs, value), en);
            assert_eq!(integer_in(Locale::PtBr, value), pt);
            assert_eq!(integer_in(Locale::FrFr, value), fr);
        }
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
        fn prop_english_spoken_seconds_use_singular_for_one_only(n in any::<u64>()) {
            if n == 1 {
                prop_assert_eq!(spoken_seconds_in(Locale::EnUs, n), "1 second");
            } else {
                prop_assert_eq!(spoken_seconds_in(Locale::EnUs, n), format!("{} seconds", count_in(Locale::EnUs, n)));
            }
        }

        #[test]
        fn prop_format_clock_and_spoken_position_match_precision(secs in any_f64_special()) {
            let clock = format_clock(secs);
            let spoken = spoken_position_in(Locale::EnUs, secs);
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
            let est_s = spoken_estimate_in(Locale::EnUs, secs);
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
            let short = date_for_in(Locale::EnUs, day, today);
            let spoken = spoken_day_in(Locale::EnUs, day, today);
            let heading = date_heading_in(Locale::EnUs, day, today);
            let (due_shown, due_spoken) = due_in(Locale::EnUs, day, today, overdue);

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
                    prop_assert_eq!(progress_percent_in(Locale::EnUs, fraction), None);
                }
                Some(pct) => {
                    prop_assert!(fraction.is_finite());
                    prop_assert!(pct <= 100);
                    prop_assert_eq!(progress_percent_in(Locale::EnUs, fraction), Some(format!("{pct}%")));
                }
            }
            let tp = threshold_percent_in(Locale::EnUs, thresh);
            prop_assert!(tp.ends_with('%'));
        }

        #[test]
        fn prop_language_name_handles_arbitrary_tags(tag in "\\PC{0,40}") {
            let name = language_name_in(Locale::EnUs, &tag);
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

#[cfg(test)]
mod localized_tests {
    use super::*;

    #[test]
    fn localized_times_follow_12h_nbsp_for_en_and_24h_for_pt_and_fr() {
        let midnight = DateTime::parse_from_rfc3339("2026-11-19T00:05:00+00:00").unwrap();
        let noon = DateTime::parse_from_rfc3339("2026-11-19T12:30:00+00:00").unwrap();
        let afternoon = DateTime::parse_from_rfc3339("2026-11-19T13:45:00+00:00").unwrap();

        assert_eq!(time_in(Locale::EnUs, &midnight), "12:05\u{00a0}AM");
        assert_eq!(time_in(Locale::EnUs, &noon), "12:30\u{00a0}PM");
        assert_eq!(time_in(Locale::EnUs, &afternoon), "1:45\u{00a0}PM");

        assert_eq!(time_in(Locale::PtBr, &midnight), "00:05");
        assert_eq!(time_in(Locale::PtBr, &noon), "12:30");
        assert_eq!(time_in(Locale::PtBr, &afternoon), "13:45");

        assert_eq!(time_in(Locale::FrFr, &midnight), "00:05");
        assert_eq!(time_in(Locale::FrFr, &afternoon), "13:45");

        for s in [
            time_in(Locale::EnUs, &midnight),
            time_in(Locale::EnUs, &afternoon),
        ] {
            assert!(!s.contains('\u{202f}'));
        }
    }

    #[test]
    fn localized_dates_headings_and_due_dates_match_locales() {
        let today = NaiveDate::from_ymd_opt(2026, 11, 22).unwrap();
        let thu = NaiveDate::from_ymd_opt(2026, 11, 19).unwrap();
        let tomorrow = NaiveDate::from_ymd_opt(2026, 11, 23).unwrap();
        let past_year = NaiveDate::from_ymd_opt(2025, 11, 19).unwrap();

        assert_eq!(
            today_banner_date_in(Locale::EnUs, thu),
            "Thursday, November 19"
        );
        assert_eq!(
            today_banner_date_in(Locale::PtBr, thu),
            "quinta-feira, 19 de novembro"
        );
        assert_eq!(today_banner_date_in(Locale::FrFr, thu), "jeudi 19 novembre");

        assert_eq!(date_heading_in(Locale::EnUs, today, today), "Today");
        assert_eq!(date_heading_in(Locale::PtBr, today, today), "Hoje");
        assert_eq!(date_heading_in(Locale::FrFr, today, today), "Aujourd’hui");

        let dt = DateTime::parse_from_rfc3339("2026-11-19T13:45:00+00:00").unwrap();
        assert_eq!(
            date_time_in(Locale::EnUs, &dt, today),
            "Thu, Nov 19, 1:45\u{00a0}PM"
        );
        assert_eq!(
            date_time_in(Locale::PtBr, &dt, today),
            "qui., 19 de nov., 13:45"
        );
        assert_eq!(
            date_time_in(Locale::FrFr, &dt, today),
            "jeu. 19 nov., 13:45"
        );
        assert_eq!(
            spoken_date_time_on_in(Locale::FrFr, &dt, today),
            "jeudi 19 novembre à 13:45"
        );

        assert_eq!(
            due_in(Locale::FrFr, tomorrow, today, false),
            ("Demain".into(), "Échéance\u{00a0}: demain".into())
        );
        let yesterday = today.pred_opt().unwrap();
        assert_eq!(
            due_in(Locale::PtBr, yesterday, today, true),
            ("Ontem".into(), "Prazo: ontem, em atraso".into())
        );
        assert_eq!(
            due_in(Locale::PtBr, yesterday, today, false).1,
            "Prazo: ontem"
        );
        assert_eq!(
            due_in(Locale::PtBr, past_year, today, true),
            (
                "19 de nov. de 2025".into(),
                "Prazo: quarta-feira, 19 de novembro de 2025, em atraso".into()
            )
        );
        assert_eq!(
            due_in(Locale::EnUs, thu, today, true),
            (
                "Thu, Nov 19".into(),
                "Due Thursday, November 19, overdue".into()
            )
        );
    }

    #[test]
    fn due_captions_use_sentence_case_and_keep_absolute_dates_short() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        let caption =
            |locale, day, key| due_labels_in(locale, day, today, day < today, Some(key)).0;
        assert_eq!(
            caption(
                Locale::PtBr,
                today.pred_opt().unwrap(),
                Key::ActionsOverdueDate
            ),
            "Em atraso · prazo: ontem"
        );
        assert_eq!(caption(Locale::EnUs, today, Key::FormatDueOn), "Due today");
        assert_eq!(
            caption(Locale::FrFr, today.succ_opt().unwrap(), Key::FormatDueOn),
            "Échéance\u{00a0}: demain"
        );
        assert_eq!(
            caption(
                Locale::EnUs,
                NaiveDate::from_ymd_opt(2027, 1, 2).unwrap(),
                Key::FormatDueOn
            ),
            "Due Jan 2, 2027"
        );
    }

    #[test]
    fn localized_bytes_durations_percent_and_seconds_match_conventions() {
        for size in [0, 999, 1_000, 9_949, 9_950, 999_999, u64::MAX] {
            assert_eq!(bytes_in(Locale::EnUs, size), bytes(size));
        }
        assert_eq!(bytes_in(Locale::PtBr, 9_949), "9,9 KB");
        assert_eq!(bytes_in(Locale::FrFr, 9_950), "10\u{00a0}ko");
        assert_eq!(bytes_in(Locale::EnUs, 1_500), "1.5 KB");
        assert_eq!(bytes_in(Locale::PtBr, 1_500), "1,5 KB");
        assert_eq!(bytes_in(Locale::FrFr, 1_500), "1,5\u{00a0}ko");
        assert_eq!(bytes_in(Locale::FrFr, 999), "999\u{00a0}o");
        assert_eq!(bytes_in(Locale::FrFr, 512_000_000), "512\u{00a0}Mo");
        assert_eq!(bytes_in(Locale::FrFr, 1_200_000_000), "1,2\u{00a0}Go");
        assert_eq!(bytes_in(Locale::FrFr, 1_000_000_000_000), "1,0\u{00a0}To");

        assert_eq!(spoken_seconds_in(Locale::FrFr, 0), "0 seconde");
        assert_eq!(spoken_seconds_in(Locale::EnUs, 0), "0 seconds");
        assert_eq!(spoken_seconds_in(Locale::PtBr, 1), "1 segundo");
        assert_eq!(
            spoken_duration_in(Locale::PtBr, 3723),
            "1 hora 2 minutos 3 segundos"
        );
        assert_eq!(spoken_estimate_in(Locale::FrFr, 30.), "moins d’une minute");
        assert_eq!(estimate_in(Locale::FrFr, 30.), "moins d’1\u{00a0}min");
        assert_eq!(length_in(Locale::FrFr, 3900.), "1\u{00a0}h 05\u{00a0}min");
        assert_eq!(spoken_length_in(Locale::EnUs, 3900.), "1 hour 5 minutes");
        assert_eq!(
            spoken_position_in(Locale::FrFr, 3723.),
            "1 heure 2 minutes 3 secondes"
        );

        let now_sample = DateTime::parse_from_rfc3339("2026-11-19T13:45:00+00:00").unwrap();
        assert!(!spoken_local_date_in(Locale::PtBr, &now_sample).is_empty());
        assert!(!spoken_date_time_in(Locale::FrFr, &now_sample).is_empty());

        assert_eq!(percent_in(Locale::EnUs, 43), "43%");
        assert_eq!(percent_in(Locale::PtBr, 43), "43%");
        assert_eq!(percent_in(Locale::FrFr, 43), "43\u{00a0}%");
        assert_eq!(threshold_percent_in(Locale::EnUs, 0.5), "50%");
        assert_eq!(threshold_percent_in(Locale::EnUs, 0.5401943), "54.02%");
        assert_eq!(threshold_percent_in(Locale::PtBr, 0.5401943), "54,02%");
        assert_eq!(
            threshold_percent_in(Locale::FrFr, 0.5401943),
            "54,02\u{00a0}%"
        );
        assert_eq!(threshold_percent_in(Locale::FrFr, 0.9), "90\u{00a0}%");
        assert_eq!(
            progress_percent_in(Locale::FrFr, 0.425).as_deref(),
            Some("43\u{00a0}%")
        );

        assert_eq!(seconds_in(Locale::EnUs, 5), "5 s");
        assert_eq!(seconds_in(Locale::PtBr, 5), "5 s");
        assert_eq!(seconds_in(Locale::FrFr, 5), "5\u{00a0}s");
    }

    #[test]
    fn recording_from_in_formats_local_timestamp_cleanly() {
        let at = DateTime::parse_from_rfc3339("2026-11-19T13:45:00+00:00").unwrap();
        let en = recording_from_in(Locale::EnUs, &at);
        let pt = recording_from_in(Locale::PtBr, &at);
        let fr = recording_from_in(Locale::FrFr, &at);
        assert!(en.starts_with("Recording from "));
        assert!(pt.starts_with("Gravação de "));
        assert!(fr.starts_with("Enregistrement du "));
        assert!(!fr.contains('\u{202f}'));
    }

    #[test]
    fn language_display_name_preserves_variants_and_custom_tags() {
        let en = Locale::EnUs;
        assert_eq!(language_display_name_in(en, "en"), "English");
        assert_eq!(
            language_display_name_in(en, "pt-BR"),
            "Português (Brasil) · Portuguese (Brazil)"
        );
        assert_eq!(
            language_display_name_in(en, "pt-br"),
            "Português (Brasil) · Portuguese (Brazil)"
        );
        assert_eq!(
            language_display_name_in(en, "fr-CA"),
            "Français · French (fr-CA)"
        );
        assert_eq!(language_display_name_in(en, "yue-hant"), "yue-Hant");
        assert_eq!(language_display_name_in(en, "yue-Hant"), "yue-Hant");
    }

    #[test]
    fn speech_language_names_localize_glosses_and_keep_autonyms() {
        let pt = Locale::PtBr;
        let fr = Locale::FrFr;
        assert_eq!(language_display_name_in(pt, "pt"), "Português");
        assert_eq!(
            language_display_name_in(pt, " pt-br "),
            "Português (Brasil)"
        );
        assert_eq!(language_display_name_in(pt, "it"), "Italiano");
        assert_eq!(language_display_name_in(pt, "ja"), "日本語 · Japonês");
        assert_eq!(language_display_name_in(fr, "ja"), "日本語 · Japonais");
        assert_eq!(language_display_name_in(fr, "FR-ca"), "Français (fr-CA)");
        assert_eq!(
            language_display_name_in(fr, "pt-BR"),
            "Português (Brasil) · Portugais (Brésil)"
        );
        assert_eq!(language_display_name_in(fr, "yue-hant"), "yue-Hant");
        assert_eq!(language_display_name_in(pt, "und"), "und");
        assert_eq!(language_autonym("pt-BR"), "Português (Brasil)");
        assert_eq!(language_autonym("fr-FR"), "Français");
    }

    #[test]
    fn speech_language_summary_localizes_base_names_and_fallbacks() {
        assert_eq!(language_name_in(Locale::FrFr, "fr-CA"), "Français");
        assert_eq!(language_name_in(Locale::PtBr, "ja-JP"), "日本語 · Japonês");
        assert_eq!(
            language_name_in(Locale::PtBr, "auto"),
            "Detectar automaticamente"
        );
        assert_eq!(
            language_name_in(Locale::FrFr, ""),
            "Détecter automatiquement"
        );
        assert_eq!(language_name_in(Locale::PtBr, "und"), "Outro idioma");
        assert_eq!(language_name_in(Locale::FrFr, "und"), "Autre langue");
    }

    #[test]
    fn token_count_formats_per_locale() {
        assert_eq!(token_count_in(Locale::EnUs, 0), "0 tokens");
        assert_eq!(token_count_in(Locale::PtBr, 0), "0 tokens");
        assert_eq!(token_count_in(Locale::FrFr, 0), "0 jeton");

        assert_eq!(token_count_in(Locale::EnUs, 1), "1 token");
        assert_eq!(token_count_in(Locale::PtBr, 1), "1 token");
        assert_eq!(token_count_in(Locale::FrFr, 1), "1 jeton");

        assert_eq!(token_count_in(Locale::EnUs, 695), "695 tokens");
        assert_eq!(token_count_in(Locale::PtBr, 695), "695 tokens");
        assert_eq!(token_count_in(Locale::FrFr, 695), "695 jetons");

        assert_eq!(token_count_in(Locale::EnUs, 1000), "1k tokens");
        assert_eq!(token_count_in(Locale::PtBr, 1000), "1 mil tokens");
        assert_eq!(token_count_in(Locale::FrFr, 1000), "1\u{00a0}k jetons");

        assert_eq!(token_count_in(Locale::EnUs, 1540), "1.5k tokens");
        assert_eq!(token_count_in(Locale::PtBr, 1540), "1,5 mil tokens");
        assert_eq!(token_count_in(Locale::FrFr, 1540), "1,5\u{00a0}k jetons");
    }
}
