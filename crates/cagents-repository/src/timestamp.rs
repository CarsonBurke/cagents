//! Dates as GitHub and the provider CLIs write them, read without a calendar
//! library, which the command line does not link.

/// Unix seconds for an RFC 3339 timestamp such as
/// `2026-09-22T23:30:00.267281+00:00`, or `None` for anything else.
pub fn parse_rfc3339(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    let digits = |range: std::ops::Range<usize>| -> Option<i64> {
        let slice = text.get(range)?;
        slice
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| slice.parse().ok())?
    };
    if bytes[4] != b'-' || bytes[7] != b'-' || !matches!(bytes[10], b'T' | b't' | b' ') {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let (year, month, day) = (digits(0..4)?, digits(5..7)?, digits(8..10)?);
    let (hour, minute, second) = (digits(11..13)?, digits(14..16)?, digits(17..19)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    // A leap second is folded into the next second rather than refused.
    if second > 60 {
        return None;
    }
    let mut rest = &text[19..];
    if let Some(fraction) = rest.strip_prefix('.') {
        let end = fraction
            .find(|character: char| !character.is_ascii_digit())
            .unwrap_or(fraction.len());
        if end == 0 {
            return None;
        }
        rest = &fraction[end..];
    }
    let offset = match rest {
        "Z" | "z" => 0,
        zone if zone.len() == 6 && matches!(zone.as_bytes()[0], b'+' | b'-') => {
            if zone.as_bytes()[3] != b':' {
                return None;
            }
            let digits = |text: &str| {
                text.bytes()
                    .all(|byte| byte.is_ascii_digit())
                    .then(|| text.parse::<i64>().ok())
                    .flatten()
            };
            let hours = digits(&zone[1..3]).filter(|hours| *hours <= 23)?;
            let minutes = digits(&zone[4..6]).filter(|minutes| *minutes <= 59)?;
            let magnitude = hours * 3_600 + minutes * 60;
            if zone.starts_with('-') {
                -magnitude
            } else {
                magnitude
            }
        }
        _ => return None,
    };
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second - offset)
}

/// Days since the Unix epoch for a proleptic Gregorian date (Howard
/// Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_timestamps_resolve_to_unix_seconds() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339("2026-09-22T23:30:00.267281+00:00"),
            Some(1_790_119_800)
        );
        // The offset is subtracted: 01:30 at +02:00 is 23:30 UTC the day before.
        assert_eq!(
            parse_rfc3339("2026-09-23T01:30:00+02:00"),
            Some(1_790_119_800)
        );
        assert_eq!(
            parse_rfc3339("2000-02-29T12:00:00-05:30"),
            Some(951_845_400)
        );
        for invalid in [
            "",
            "2026-09-22",
            "2026-13-01T00:00:00Z",
            "2026-09-22T24:00:00Z",
            "2026-09-22T23:30:00",
            "2026-09-22T23:30:00++1:00",
            "2026-09-22T23:30:00+24:00",
            "2026-09-22T23:30:00+01:60",
            "2026-09-22T23:30:00.+00:00",
            "2026-09-22T23:30:00+0000",
            "not a timestamp at all",
        ] {
            assert_eq!(parse_rfc3339(invalid), None, "{invalid:?} parsed");
        }
    }
}
