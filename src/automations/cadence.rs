//! How often a five-field cron expression runs, in words a person reads at a
//! glance: `Every 30 min`, `Every hour at :17`, `Weekdays at 09:00`. An
//! expression with no short wording has none, and its reader says so in its
//! own way, keeping the expression itself for whoever asks for it.

/// The values a field matches, one bit each, and whether it was written as
/// `*`, which for the day fields means "unrestricted" rather than "every
/// value": cron runs on either day field's matches when both are
/// restricted.
#[derive(Clone, Copy)]
struct Field {
    values: u64,
    star: bool,
}

impl Field {
    fn parse(text: &str, min: u32, max: u32, names: &[&str]) -> Option<Self> {
        let star = matches!(text, "*" | "?");
        let value = |text: &str| -> Option<u32> {
            text.parse::<u32>().ok().or_else(|| {
                let found = names
                    .iter()
                    .position(|name| name.eq_ignore_ascii_case(text))?;
                Some(min + u32::try_from(found).ok()?)
            })
        };
        let mut values = 0_u64;
        for item in text.split(',') {
            let (range, step) = match item.split_once('/') {
                Some((range, step)) => (range, step.parse::<u32>().ok().filter(|&step| step > 0)?),
                None => (item, 1),
            };
            let (first, last) = match range {
                "*" | "?" => (min, max),
                range => match range.split_once('-') {
                    Some((first, last)) => (value(first)?, value(last)?),
                    None => {
                        let only = value(range)?;
                        (only, only)
                    }
                },
            };
            if first < min || last > max || first > last {
                return None;
            }
            for at in (first..=last).step_by(step as usize) {
                values |= 1 << at;
            }
        }
        Some(Self { values, star })
    }

    fn list(self) -> Vec<u32> {
        (0..64).filter(|at| self.values & (1 << at) != 0).collect()
    }

    fn single(self) -> Option<u32> {
        (self.values.count_ones() == 1).then(|| self.values.trailing_zeros())
    }

    /// Whether the field matches every value from `min` to `max`.
    fn every(self, min: u32, max: u32) -> bool {
        (min..=max).all(|at| self.values & (1 << at) != 0)
    }

    /// The gap between matches when they repeat evenly around a cycle of
    /// `cycle` values, as `*/15` or `17,47` do in the minute field; the
    /// whole cycle for one match.
    fn even(self, cycle: u32) -> Option<u32> {
        let list = self.list();
        let gap = match list.as_slice() {
            [] => return None,
            [_] => return Some(cycle),
            [first, second, ..] => second - first,
        };
        (cycle.is_multiple_of(gap)
            && list.len() as u32 == cycle / gap
            && list.windows(2).all(|pair| pair[1] - pair[0] == gap))
        .then_some(gap)
    }

    /// The first and last match when they run without a gap, as `9-17`.
    fn span(self) -> Option<(u32, u32)> {
        let list = self.list();
        let (&first, &last) = (list.first()?, list.last()?);
        (last - first + 1 == list.len() as u32).then_some((first, last))
    }
}

const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const WEEKDAY_NAMES: [&str; 8] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat", "sun"];
const MONTH_NAMES: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const MONTH_LABELS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Days a month always has, ignoring leap years so Feb 29 is not phrased as
/// running every year.
fn days_in_month_common(month: u32) -> u32 {
    match month {
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Which months it runs, when restricted to some months only.
enum Months {
    Every,
    Single(u32),
    Range(u32, u32),
    List(Vec<u32>),
}

impl Months {
    fn of(month: Field) -> Option<Self> {
        if month.every(1, 12) {
            return Some(Self::Every);
        }
        if let Some(only) = month.single() {
            return Some(Self::Single(only));
        }
        if let Some((first, last)) = month.span()
            && last - first >= 2
        {
            return Some(Self::Range(first, last));
        }
        let list = month.list();
        (list.len() <= 4).then_some(Self::List(list))
    }

    fn max_safe_day(&self) -> u32 {
        match self {
            Self::Every => 28,
            Self::Single(month) => days_in_month_common(*month),
            Self::Range(first, last) => (*first..=*last)
                .map(days_in_month_common)
                .min()
                .unwrap_or(28),
            Self::List(months) => months
                .iter()
                .copied()
                .map(days_in_month_common)
                .min()
                .unwrap_or(28),
        }
    }

    fn phrase(&self) -> Option<String> {
        match self {
            Self::Every => None,
            Self::Single(month) => Some(MONTH_LABELS[*month as usize - 1].to_owned()),
            Self::Range(first, last) => Some(format!(
                "{}–{}",
                MONTH_LABELS[*first as usize - 1],
                MONTH_LABELS[*last as usize - 1]
            )),
            Self::List(months) => Some(join_and(
                &months
                    .iter()
                    .map(|month| MONTH_LABELS[*month as usize - 1].to_owned())
                    .collect::<Vec<_>>(),
            )),
        }
    }
}

/// Which days it runs.
enum Days {
    Every,
    Week(Vec<u32>),
    Month(Vec<u32>),
}

impl Days {
    fn of(day: Field, weekday: Field, max_safe_day: u32) -> Option<Self> {
        match (day.star, weekday.star) {
            (true, true) => Some(Self::Every),
            (false, true) if day.every(1, 31) => Some(Self::Every),
            (true, false) => {
                // Sunday is 0 or 7.
                let mut week = weekday.values;
                if week & (1 << 7) != 0 {
                    week = (week & !(1 << 7)) | 1;
                }
                let week = Field {
                    values: week,
                    star: false,
                };
                Some(if week.every(0, 6) {
                    Self::Every
                } else {
                    Self::Week(week.list())
                })
            }
            // Either field's matches run when both are restricted.
            (false, false) => None,
            // Days some matched months lack skip those months silently.
            (false, true) => {
                let list = day.list();
                (!list.is_empty() && list.len() <= 4 && list.iter().all(|day| *day <= max_safe_day))
                    .then_some(Self::Month(list))
            }
        }
    }

    /// The days as what runs on them begins: "Weekdays", "Every Monday".
    fn leading(&self, months: &Months) -> String {
        match (self, months) {
            (Self::Month(days), Months::Single(month)) if days.len() == 1 => {
                format!("Every {} {}", MONTH_LABELS[*month as usize - 1], days[0])
            }
            (Self::Month(days), months) => {
                let ordinals = join_and(&days.iter().copied().map(ordinal).collect::<Vec<_>>());
                match months.phrase() {
                    Some(months) => format!("On the {ordinals} of {months}"),
                    None => format!("Monthly on the {ordinals}"),
                }
            }
            (Self::Every, months) => match months.phrase() {
                Some(months) => format!("Every day in {months}"),
                None => "Every day".into(),
            },
            (Self::Week(days), months) => {
                let base = match Self::named(days) {
                    Ok(group) => group.to_owned(),
                    Err(one) if days.len() == 1 => format!("Every {one}"),
                    Err(several) => several,
                };
                match months.phrase() {
                    Some(months) => format!("{base} in {months}"),
                    None => base,
                }
            }
        }
    }

    /// The days as they follow how often it runs: " on weekdays".
    fn trailing(&self, months: &Months) -> String {
        match (self, months) {
            (Self::Month(days), Months::Single(month)) if days.len() == 1 => {
                format!(" on {} {}", MONTH_LABELS[*month as usize - 1], days[0])
            }
            (Self::Month(days), months) => {
                let ordinals = join_and(&days.iter().copied().map(ordinal).collect::<Vec<_>>());
                match months.phrase() {
                    Some(months) => format!(" on the {ordinals} of {months}"),
                    None => format!(" on the {ordinals} of each month"),
                }
            }
            (Self::Every, months) => match months.phrase() {
                Some(months) => format!(" in {months}"),
                None => String::new(),
            },
            (Self::Week(days), months) => {
                let base = match Self::named(days) {
                    Ok(group) => format!(" on {}", group.to_lowercase()),
                    Err(one) if days.len() == 1 => format!(" on {one}s"),
                    Err(several) => format!(" on {several}"),
                };
                match months.phrase() {
                    Some(months) => format!("{base} in {months}"),
                    None => base,
                }
            }
        }
    }

    /// The days' common name, or else the days themselves: a whole name for
    /// one, short ones for several.
    fn named(days: &[u32]) -> Result<&'static str, String> {
        match days {
            [1, 2, 3, 4, 5] => Ok("Weekdays"),
            [0, 6] => Ok("Weekends"),
            [one] => Err(WEEKDAYS[*one as usize].to_owned()),
            several => Err(join_and(
                &several
                    .iter()
                    .map(|day| WEEKDAYS[*day as usize][..3].to_owned())
                    .collect::<Vec<_>>(),
            )),
        }
    }
}

fn ordinal(day: u32) -> String {
    let suffix = match (day % 10, day % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{day}{suffix}")
}

fn clock(hour: u32, minute: u32) -> String {
    format!("{hour:02}:{minute:02}")
}

fn join_and(items: &[String]) -> String {
    match items {
        [rest @ .., last] if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        items => items.concat(),
    }
}

/// `expression` in five fields, where it is a nickname for some.
pub(super) fn expanded(expression: &str) -> &str {
    match expression.trim() {
        "@hourly" => "0 * * * *",
        "@daily" | "@midnight" => "0 0 * * *",
        "@weekly" => "0 0 * * 0",
        "@monthly" => "0 0 1 * *",
        "@yearly" | "@annually" => "0 0 1 1 *",
        expression => expression,
    }
}

/// How often `expression` runs, in words, or `None` when it has no short
/// wording, as an expression restricted to both day fields, to a day some of
/// its months lack, to many scattered days or months, or to irregular minutes
/// across a span of hours has not. Times are the expression's own, in 24-hour
/// form. It may have words for an expression the scheduler refuses, which
/// `schedule::cadence` leaves out.
pub fn words(expression: &str) -> Option<String> {
    let [minute, hour, day, month, weekday] = expanded(expression)
        .split_whitespace()
        .collect::<Vec<_>>()
        .try_into()
        .ok()?;
    let minute = Field::parse(minute, 0, 59, &[])?;
    let hour = Field::parse(hour, 0, 23, &[])?;
    let day = Field::parse(day, 1, 31, &[])?;
    let month = Field::parse(month, 1, 12, &MONTH_NAMES)?;
    let weekday = Field::parse(weekday, 0, 7, &WEEKDAY_NAMES)?;
    let months = Months::of(month)?;
    let days = Days::of(day, weekday, months.max_safe_day())?;
    let every_hour = hour.every(0, 23);
    // At set times of the day: "Weekdays at 09:00".
    if let Some(at) = minute.single()
        && !every_hour
        && hour.values.count_ones() <= 3
    {
        let times = hour
            .list()
            .into_iter()
            .map(|hour| clock(hour, at))
            .collect::<Vec<_>>();
        return Some(format!("{} at {}", days.leading(&months), join_and(&times)));
    }
    // How often within the hours it runs: "Every 30 min".
    let gap = minute.even(60)?;
    let often = |within_hours: bool| match (gap, minute.single()) {
        (1, _) => Some("Every minute".to_owned()),
        (60, Some(0)) => Some("Every hour".to_owned()),
        // A span of hours already says at which minute.
        (60, Some(_)) if within_hours => Some("Every hour".to_owned()),
        (60, Some(at)) => Some(format!("Every hour at :{at:02}")),
        (60, None) => None,
        (gap, _) => Some(format!("Every {gap} min")),
    };
    if every_hour {
        return Some(format!("{}{}", often(false)?, days.trailing(&months)));
    }
    // Every few hours: "Every 2 h at :15".
    if let Some(gap) = hour.even(24)
        && let Some(at) = minute.single()
    {
        let often = match at {
            0 => format!("Every {gap} h"),
            at => format!("Every {gap} h at :{at:02}"),
        };
        return Some(format!("{often}{}", days.trailing(&months)));
    }
    // Within a span of hours: "Every 15 min from 09:00 to 17:45".
    let (first, last) = hour.span()?;
    let minutes = minute.list();
    Some(format!(
        "{} from {} to {}{}",
        often(true)?,
        clock(first, *minutes.first()?),
        clock(last, *minutes.last()?),
        days.trailing(&months)
    ))
}

#[cfg(all(test, any(feature = "host", feature = "ui")))]
mod tests {
    use crate::automations::schedule::cadence;

    #[test]
    fn common_schedules_read_as_words() {
        for (expression, words) in [
            ("* * * * *", "Every minute"),
            ("*/1 * * * *", "Every minute"),
            ("*/10 * * * *", "Every 10 min"),
            ("*/30 * * * *", "Every 30 min"),
            // A loop's jittered half hour reads as how often it runs.
            ("17,47 * * * *", "Every 30 min"),
            ("0 * * * *", "Every hour"),
            ("17 * * * *", "Every hour at :17"),
            ("@hourly", "Every hour"),
            ("0 */2 * * *", "Every 2 h"),
            ("15 1-23/2 * * *", "Every 2 h at :15"),
            ("5 9 * * *", "Every day at 09:05"),
            ("0 0 * * *", "Every day at 00:00"),
            ("@daily", "Every day at 00:00"),
            ("0 9,17 * * *", "Every day at 09:00 and 17:00"),
            ("0 9,13,17 * * *", "Every day at 09:00, 13:00 and 17:00"),
            ("0 9 * * 1-5", "Weekdays at 09:00"),
            ("0 9 * * MON-FRI", "Weekdays at 09:00"),
            ("0 9 ? * MON-FRI", "Weekdays at 09:00"),
            ("30 10 * * 0,6", "Weekends at 10:30"),
            ("30 10 * * 6,7", "Weekends at 10:30"),
            ("0 12 * * 1", "Every Monday at 12:00"),
            ("0 12 * * 7", "Every Sunday at 12:00"),
            ("0 12 * * sun", "Every Sunday at 12:00"),
            ("0 8 * * 1,3,5", "Mon, Wed and Fri at 08:00"),
            ("0 9 * * 0-6", "Every day at 09:00"),
            ("0 9 1 * *", "Monthly on the 1st at 09:00"),
            ("0 9 22 * *", "Monthly on the 22nd at 09:00"),
            ("0 9 13 * *", "Monthly on the 13th at 09:00"),
            ("0 9 1,15 * *", "Monthly on the 1st and 15th at 09:00"),
            (
                "0 9 1,10,20 * *",
                "Monthly on the 1st, 10th and 20th at 09:00",
            ),
            (
                "0 * 1,15 * *",
                "Every hour on the 1st and 15th of each month",
            ),
            ("0 9 1 1 *", "Every Jan 1 at 09:00"),
            ("@yearly", "Every Jan 1 at 00:00"),
            ("@annually", "Every Jan 1 at 00:00"),
            ("0 9 31 1 *", "Every Jan 31 at 09:00"),
            ("0 * 1 1 *", "Every hour on Jan 1"),
            (
                "0 9 1 1,4,7,10 *",
                "On the 1st of Jan, Apr, Jul and Oct at 09:00",
            ),
            (
                "0 9 1,15 jan-mar *",
                "On the 1st and 15th of Jan–Mar at 09:00",
            ),
            ("0 9 * jan-mar *", "Every day in Jan–Mar at 09:00"),
            ("0 9 * jan-mar 1-5", "Weekdays in Jan–Mar at 09:00"),
            ("*/15 * * jan-mar *", "Every 15 min in Jan–Mar"),
            ("0 * * 1,7 1-5", "Every hour on weekdays in Jan and Jul"),
            (
                "*/15 9-17 * * 1-5",
                "Every 15 min from 09:00 to 17:45 on weekdays",
            ),
            ("0 9-17 * * *", "Every hour from 09:00 to 17:00"),
            ("30 9-17 * * *", "Every hour from 09:30 to 17:30"),
            ("*/5 * * * 1", "Every 5 min on Mondays"),
            ("0 * * * 1,2", "Every hour on Mon and Tue"),
            ("0 */6 * * 0,6", "Every 6 h on weekends"),
            ("  */10   *  * * * ", "Every 10 min"),
        ] {
            assert_eq!(cadence(expression).as_deref(), Some(words), "{expression}");
        }
    }

    #[test]
    fn an_expression_with_no_short_wording_has_none() {
        for expression in [
            // Both day fields: either matches.
            "0 9 1 * 1",
            "0 9 1-31 * 1",
            // A day some matched months lack.
            "0 9 31 * *",
            "0 9 29 * *",
            "0 9 29 2 *",
            "0 9 31 4 *",
            // Many scattered days of the month or months.
            "0 9 1,2,3,4,5 * *",
            "0 9 * 1,3,5,7,9 *",
            // Irregular minutes.
            "1,2 * * * *",
            "0,10,45 * * * *",
            // Many set times, or irregular hours with several minutes.
            "0 1,5,9,13 * * *",
            "*/30 1,5,9 * * *",
            // Not cron.
            "*/0 * * * *",
            "61 * * * *",
            "0 9 * * 8",
            "5-1 * * * *",
            "2/15 * * * *",
            "? * * * *",
            "+5 * * * *",
            "L * * * *",
            "0 9 * *",
            "0 9 * * * *",
            "",
            "@reboot",
        ] {
            assert_eq!(cadence(expression), None, "{expression}");
        }
    }
}
