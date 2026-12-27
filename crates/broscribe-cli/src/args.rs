//! Parsers for command-line values: time bounds, ages, clock times, ranges.

use chrono::{DateTime, Duration, FixedOffset, Local, NaiveDate, NaiveDateTime, TimeZone};

use broscribe_core::{Error, Result};

/// An age (`12h`, `30d`, `2w`): `queue prune --older-than`.
pub(crate) fn parse_age(s: &str) -> Result<std::time::Duration> {
    let s = s.trim();
    relative_age(s)
        .flatten()
        .and_then(|d| d.to_std().ok())
        .ok_or_else(|| Error::InvalidInput(format!("not an age (expected 12h, 30d or 2w): {s:?}")))
}

/// `<n>h`, `<n>d` or `<n>w`, `n >= 0`: `None` when `s` is not a number
/// followed by one letter, `Some(None)` when it is one but no valid age.
fn relative_age(s: &str) -> Option<Option<Duration>> {
    let unit = s.chars().last().filter(char::is_ascii_alphabetic)?;
    let n = s[..s.len() - 1].parse::<i64>().ok()?;
    let age = match unit {
        'h' => Duration::try_hours(n),
        'd' => Duration::try_days(n),
        'w' => Duration::try_weeks(n),
        _ => None,
    };
    Some(age.filter(|_| n >= 0))
}

/// A `--since` / `--until` bound: a relative age (`30d`, `12h`, `2w`)
/// counted back from `now`, or an [`absolute_time`]. Paged reads pass their
/// first page's anchor as `now` (`query::resolve_at`).
pub(crate) fn parse_time_bound_at(
    s: &str,
    end_of_day: bool,
    now: DateTime<FixedOffset>,
) -> Result<DateTime<FixedOffset>> {
    let s = s.trim();
    match relative_age(s) {
        Some(age) => age.and_then(|d| now.checked_sub_signed(d)),
        None => absolute_time(s, end_of_day),
    }
    .ok_or_else(|| {
        Error::InvalidInput(format!(
            "not a time (expected 30d, 12h, 2w, YYYY-MM-DD or RFC 3339): {s:?}"
        ))
    })
}

/// A date (`YYYY-MM-DD`, earliest local time on that day; with `end_of_day`
/// the earliest local time on the next day, so the day is included),
/// `YYYY-MM-DD HH:MM` (local) or RFC 3339.
fn absolute_time(s: &str, end_of_day: bool) -> Option<DateTime<FixedOffset>> {
    absolute_time_in(s, end_of_day, &Local)
}

fn absolute_time_in<Tz: TimeZone>(
    s: &str,
    end_of_day: bool,
    tz: &Tz,
) -> Option<DateTime<FixedOffset>> {
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Some(t);
    }
    if let Ok(date) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        let date = if end_of_day { date.succ_opt()? } else { date };
        return broscribe_core::activity::local_day_start_in(date, tz);
    }
    [
        "%Y-%m-%d %H:%M",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
    ]
    .iter()
    .find_map(|fmt| NaiveDateTime::parse_from_str(s, fmt).ok())
    .and_then(|t| {
        tz.from_local_datetime(&t)
            .earliest()
            .map(|d| d.fixed_offset())
    })
}

/// A meeting start for `import --date`: an [`absolute_time`], never an age.
pub(crate) fn parse_start(s: &str) -> Result<DateTime<FixedOffset>> {
    absolute_time(s.trim(), false).ok_or_else(|| {
        Error::InvalidInput(format!(
            "not a date (expected YYYY-MM-DD, \"YYYY-MM-DD HH:MM\" or RFC 3339): {s:?}"
        ))
    })
}

/// Seconds from `hh:mm:ss`, `mm:ss` or plain seconds (fractions allowed).
pub(crate) fn parse_clock(s: &str) -> Result<f64> {
    let invalid = || Error::InvalidInput(format!("not a time (expected hh:mm:ss): {s:?}"));
    let parts: Vec<&str> = s.trim().split(':').collect();
    if parts.len() > 3 || parts.iter().any(|p| p.is_empty()) {
        return Err(invalid());
    }
    let mut total = 0.0;
    for (i, p) in parts.iter().enumerate() {
        let v: f64 = p.parse().map_err(|_| invalid())?;
        if !v.is_finite() || v < 0.0 || (i > 0 && v >= 60.0) {
            return Err(invalid());
        }
        total = total * 60.0 + v;
    }
    total.is_finite().then_some(total).ok_or_else(invalid)
}

/// `start-end` seconds, `start < end`.
pub(crate) fn parse_range(s: &str) -> Result<(f64, f64)> {
    let invalid = || {
        Error::InvalidInput(format!(
            "not a range (expected start-end in seconds, e.g. 12.5-40): {s:?}"
        ))
    };
    let (a, b) = s.trim().split_once('-').ok_or_else(invalid)?;
    let a = parse_clock(a).map_err(|_| invalid())?;
    let b = parse_clock(b).map_err(|_| invalid())?;
    if a >= b {
        return Err(invalid());
    }
    Ok((a, b))
}

/// `+tag`/`tag` adds, `-tag` removes.
pub(crate) fn split_tag_changes(changes: &[String]) -> (Vec<String>, Vec<String>) {
    let mut add = Vec::new();
    let mut remove = Vec::new();
    for c in changes {
        if let Some(t) = c.strip_prefix('-') {
            remove.push(t.to_owned());
        } else {
            add.push(c.strip_prefix('+').unwrap_or(c).to_owned());
        }
    }
    (add, remove)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_bounds() {
        let now = DateTime::parse_from_rfc3339("2026-11-14T12:00:00Z").unwrap();
        assert_eq!(
            parse_time_bound_at("30d", false, now).unwrap(),
            DateTime::parse_from_rfc3339("2026-10-15T12:00:00Z").unwrap()
        );
        assert_eq!(
            parse_time_bound_at("2w", false, now).unwrap(),
            DateTime::parse_from_rfc3339("2026-10-31T12:00:00Z").unwrap()
        );
        assert_eq!(
            parse_time_bound_at("2026-11-10T09:00:00+02:00", false, now).unwrap(),
            DateTime::parse_from_rfc3339("2026-11-10T07:00:00Z").unwrap()
        );
        let start = parse_time_bound_at("2026-11-10", false, now).unwrap();
        let end = parse_time_bound_at("2026-11-10", true, now).unwrap();
        assert!(end > start);
        assert!(parse_time_bound_at("soon", false, now).is_err());
        assert!(parse_time_bound_at("3y", false, now).is_err());
    }

    #[test]
    fn a_start_is_never_an_age() {
        for age in ["0d", "-0d", "12h", "2w"] {
            assert!(parse_start(age).is_err(), "{age}");
        }
        assert_eq!(
            parse_start(" 2026-11-10T09:00:00Z ").unwrap(),
            DateTime::parse_from_rfc3339("2026-11-10T09:00:00Z").unwrap()
        );
        assert!(parse_start("2026-11-10 09:00").is_ok());
    }

    #[test]
    fn clock_and_range() {
        assert_eq!(parse_clock("01:02:03").unwrap(), 3723.0);
        assert_eq!(parse_clock("10:00").unwrap(), 600.0);
        assert_eq!(parse_clock("42.5").unwrap(), 42.5);
        assert!(parse_clock("1:61").is_err());
        assert!(parse_clock("1e308:00").is_err());
        assert_eq!(parse_range("12.5-40").unwrap(), (12.5, 40.0));
        assert!(parse_range("40-12").is_err());
    }

    #[test]
    fn ages() {
        use std::time::Duration as StdDuration;
        assert_eq!(parse_age("12h").unwrap(), StdDuration::from_secs(12 * 3600));
        assert_eq!(
            parse_age(" 2w ").unwrap(),
            StdDuration::from_secs(14 * 86_400)
        );
        assert_eq!(parse_age("0d").unwrap(), StdDuration::ZERO);
        for bad in ["-1d", "3y", "2026-11-10", "d", "", "30"] {
            assert!(parse_age(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn tag_changes() {
        let (add, remove) = split_tag_changes(&["+a".to_owned(), "b".to_owned(), "-c".to_owned()]);
        assert_eq!(add, ["a", "b"]);
        assert_eq!(remove, ["c"]);
    }

    #[test]
    fn plain_dates_handle_midnight_dst_gap_while_explicit_nonexistent_times_fail() {
        use chrono::MappedLocalTime;

        #[derive(Clone, Copy)]
        struct MidnightSpringForward {
            gap_date: NaiveDate,
            full_day_gap: bool,
        }

        impl TimeZone for MidnightSpringForward {
            type Offset = FixedOffset;

            fn from_offset(_offset: &Self::Offset) -> Self {
                unreachable!()
            }

            fn offset_from_local_date(&self, _local: &NaiveDate) -> MappedLocalTime<Self::Offset> {
                unreachable!()
            }

            fn offset_from_local_datetime(
                &self,
                local: &NaiveDateTime,
            ) -> MappedLocalTime<Self::Offset> {
                let winter = FixedOffset::west_opt(4 * 3600).unwrap();
                let summer = FixedOffset::west_opt(3 * 3600).unwrap();
                if local.date() < self.gap_date {
                    MappedLocalTime::Single(winter)
                } else if local.date() == self.gap_date {
                    let gap_end = if self.full_day_gap {
                        NaiveDateTime::MAX
                    } else {
                        self.gap_date.and_hms_opt(1, 0, 0).unwrap()
                    };
                    if *local < gap_end {
                        MappedLocalTime::None
                    } else {
                        MappedLocalTime::Single(summer)
                    }
                } else {
                    MappedLocalTime::Single(summer)
                }
            }

            fn offset_from_utc_date(&self, _utc: &NaiveDate) -> Self::Offset {
                unreachable!()
            }

            fn offset_from_utc_datetime(&self, _utc: &NaiveDateTime) -> Self::Offset {
                unreachable!()
            }
        }

        let gap_date = NaiveDate::from_ymd_opt(2026, 9, 6).unwrap();
        let tz = MidnightSpringForward {
            gap_date,
            full_day_gap: false,
        };
        let expected_start = DateTime::parse_from_rfc3339("2026-09-06T01:00:00-03:00").unwrap();
        assert_eq!(
            absolute_time_in("2026-09-06", false, &tz),
            Some(expected_start)
        );
        // Previous day's inclusive upper bound lands on the exact first instant of the gap day.
        assert_eq!(
            absolute_time_in("2026-09-05", true, &tz),
            Some(expected_start)
        );
        let prev_last_second = DateTime::parse_from_rfc3339("2026-09-05T23:59:59-04:00").unwrap();
        assert_eq!(expected_start - prev_last_second, Duration::seconds(1));

        // Explicit nonexistent clock times inside the gap remain rejected.
        assert_eq!(absolute_time_in("2026-09-06 00:00", false, &tz), None);
        assert_eq!(absolute_time_in("2026-09-06 00:30", false, &tz), None);
        assert_eq!(
            absolute_time_in("2026-09-06 01:00", false, &tz),
            Some(expected_start)
        );

        // Search never bleeds into the following calendar day when no minute exists on `gap_date`.
        let impossible = MidnightSpringForward {
            gap_date,
            full_day_gap: true,
        };
        assert_eq!(absolute_time_in("2026-09-06", false, &impossible), None);
        assert_eq!(absolute_time_in("2026-09-05", true, &impossible), None);
    }
}
