//! When a provider said its usage limit resets, read from its own words.
//!
//! The words outlast the moment they name: a conversation can be read weeks
//! after "resets Nov 8, 8am" was written. So they are never shown as they
//! are, only the moment they name, and only while that is still to come.

use jiff::{SignedDuration, Timestamp, civil::Date, tz::TimeZone};

/// The moment a provider named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Reported {
    pub(super) at: Timestamp,
    /// Whether it named only the day.
    pub(super) day: bool,
}

/// The moment `words` name, such as "Nov 8, 8am (America/Vancouver)", "3pm",
/// "Nov 8th, 2026 11:11 AM" or "in 3h 59m".
///
/// `said` is when the provider wrote them. A clock time without a day is the
/// first one after it, and a countdown starts from it, so without it such
/// words name nothing. `now` picks the year of a date that has none where
/// `said` is unknown. `zone` is read where the words name no zone. Words this
/// can't read for certain name nothing.
pub(super) fn read(
    words: &str,
    said: Option<Timestamp>,
    now: Timestamp,
    zone: Option<&TimeZone>,
) -> Option<Reported> {
    if let Some(left) = words.strip_prefix("in ") {
        return Some(Reported {
            at: said?.checked_add(countdown(left)?).ok()?,
            day: false,
        });
    }
    let (words, zone) = match words.split_once(" (") {
        Some((words, named)) => (
            words,
            TimeZone::get(named.trim_end().strip_suffix(')')?).ok()?,
        ),
        None => (words, zone?.clone()),
    };
    let mut month = None;
    let mut day = None;
    let mut year = None;
    let mut clock = None;
    let mut tokens = words
        .split([' ', ','])
        .filter(|token| !token.is_empty())
        .map(str::to_ascii_lowercase)
        .peekable();
    while let Some(token) = tokens.next() {
        let half = tokens
            .peek()
            .filter(|next| matches!(next.as_str(), "am" | "pm"))
            .cloned();
        let read = if token == "at" {
            true
        } else if let Some(named) = month_named(&token) {
            month.replace(named).is_none()
        } else if let Some(half) = half {
            tokens.next();
            clock.replace(time(&format!("{token}{half}"))?).is_none()
        } else if let Some(time) = time(&token) {
            clock.replace(time).is_none()
        } else if let Some(number) = ordinal(&token) {
            if token.len() == 4 {
                year.replace(number).is_none()
            } else {
                day.replace(i8::try_from(number).ok()?).is_none()
            }
        } else {
            false
        };
        // A word it doesn't know, or a second of a kind, may change what the
        // others mean.
        if !read {
            return None;
        }
    }
    let (hour, minute) = clock.unwrap_or_default();
    let on = |date: Date| {
        date.at(hour, minute, 0, 0)
            .to_zoned(zone.clone())
            .ok()
            .map(|at| at.timestamp())
    };
    let near = said.unwrap_or(now);
    let near_date = near.to_zoned(zone.clone()).date();
    let at = match (month, day, year) {
        (Some(month), Some(day), Some(year)) => on(Date::new(year, month, day).ok()?)?,
        // The year nearest to when it was written.
        (Some(month), Some(day), None) => (-1..=1)
            .filter_map(|years| on(Date::new(near_date.year() + years, month, day).ok()?))
            .min_by_key(|at| at.as_second().abs_diff(near.as_second()))?,
        (None, None, None) => {
            clock?;
            let said = said?;
            [Some(near_date), near_date.tomorrow().ok()]
                .into_iter()
                .flatten()
                .filter_map(on)
                .find(|at| *at > said)?
        }
        _ => return None,
    };
    Some(Reported {
        at,
        day: clock.is_none(),
    })
}

/// "3d 3h 59m" or "3h27m12s", the largest unit first.
fn countdown(words: &str) -> Option<SignedDuration> {
    let mut rest = words.trim();
    let mut seconds = 0_i64;
    let mut last: Option<i64> = None;
    while !rest.is_empty() {
        let digits = rest.find(|character: char| !character.is_ascii_digit())?;
        let (number, tail) = rest.split_at(digits);
        let (unit, tail) = [("d", 86_400), ("h", 3_600), ("m", 60), ("s", 1)]
            .into_iter()
            .find_map(|(name, unit)| Some((unit, tail.strip_prefix(name)?)))?;
        if last.is_some_and(|last| unit >= last) {
            return None;
        }
        last = Some(unit);
        seconds = seconds.checked_add(number.parse::<i64>().ok()?.checked_mul(unit)?)?;
        rest = tail.trim_start();
    }
    last.map(|_| SignedDuration::from_secs(seconds))
}

fn month_named(token: &str) -> Option<i8> {
    const MONTHS: [&str; 12] = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    let token = token.trim_end_matches('.');
    (token.len() >= 3)
        .then(|| MONTHS.iter().position(|month| month.starts_with(token)))
        .flatten()
        .and_then(|at| i8::try_from(at + 1).ok())
}

/// "8", "8th" or "2026".
fn ordinal(token: &str) -> Option<i16> {
    let digits = ["st", "nd", "rd", "th"]
        .into_iter()
        .find_map(|end| token.strip_suffix(end))
        .unwrap_or(token);
    digits
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| digits.parse().ok())
        .flatten()
}

/// "8am", "11:11am" or "15:30".
fn time(token: &str) -> Option<(i8, i8)> {
    let (clock, half) = if let Some(clock) = token.strip_suffix("am") {
        (clock, Some(0))
    } else if let Some(clock) = token.strip_suffix("pm") {
        (clock, Some(12))
    } else {
        (token, None)
    };
    let (hour, minute) = match clock.split_once(':') {
        Some((hour, minute)) if minute.len() == 2 => (hour, minute.parse().ok()?),
        Some(_) => return None,
        None => {
            half?;
            (clock, 0)
        }
    };
    let hour: i8 = hour.parse().ok()?;
    let hour = match half {
        Some(half) if (1..=12).contains(&hour) => hour % 12 + half,
        Some(_) => return None,
        None => hour,
    };
    ((0..24).contains(&hour) && (0..60).contains(&minute)).then_some((hour, minute))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    #[test]
    fn a_providers_words_name_a_moment_only_where_they_can_be_read_for_certain() {
        let now = at("2026-12-02T12:00:00Z");
        let said = at("2026-12-02T11:00:00Z");
        for (words, moment, day) in [
            // A zone without daylight time reads the same whatever rules are installed.
            (
                "Dec 8, 8am (America/Phoenix)",
                "2026-12-08T15:00:00Z",
                false,
            ),
            (
                "Nov 8, 8am (America/Phoenix)",
                "2026-11-08T15:00:00Z",
                false,
            ),
            // Written in December of the year before.
            ("Jan 3, 9:30pm (UTC)", "2027-01-03T21:30:00Z", false),
            ("Dec 8th, 2026 11:11 AM", "2026-12-08T11:11:00Z", false),
            ("Dec 8 at 15:30", "2026-12-08T15:30:00Z", false),
            ("Dec 31", "2026-12-31T00:00:00Z", true),
            // The first such time after it was written.
            ("1:30pm (UTC)", "2026-12-02T13:30:00Z", false),
            ("11:30am (UTC)", "2026-12-02T11:30:00Z", false),
            ("10am (UTC)", "2026-12-03T10:00:00Z", false),
            ("12am (UTC)", "2026-12-03T00:00:00Z", false),
            // Counted from when it was written.
            ("in 3d 3h 59m", "2026-12-05T14:59:00Z", false),
            ("in 1h27m12s", "2026-12-02T12:27:12Z", false),
        ] {
            assert_eq!(
                read(words, Some(said), now, Some(&TimeZone::UTC)),
                Some(Reported {
                    at: at(moment),
                    day
                }),
                "{words}"
            );
        }
        for words in [
            "tomorrow",
            "Monday 8am",
            "in 3 hours",
            "in 3min",
            "in 3m 2h",
            "8",
            "Dec 2026",
            "Feb 31, 8am",
            "25:10",
            "13pm",
            "Dec 8, 8am (Pacific Time)",
        ] {
            assert_eq!(
                read(words, Some(said), now, Some(&TimeZone::UTC)),
                None,
                "{words}"
            );
        }
        assert_eq!(read("3pm (UTC)", None, now, None), None);
        assert_eq!(read("in 3h", None, now, None), None);
        assert_eq!(read("Dec 8, 8am", Some(said), now, None), None);
    }
}
