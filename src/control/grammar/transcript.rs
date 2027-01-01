use super::FIELDS_HELP;
use crate::agent_execution::transcript::{
    CURSOR_DIGITS, DEFAULT_LIMIT, MAX_LIMIT, MAX_PAGE_BYTES, is_short_cursor,
    search::{Bound, DEFAULT_MATCHES, MAX_CONTEXT, Pattern, Sender, WINDOW_BYTES, Wanted},
};
use jiff::{Span, Timestamp, Zoned, civil};
use std::borrow::Cow;

#[derive(Debug, clap::Args)]
pub struct TranscriptArgs {
    /// An agent name, or a session, lineage or agent ID (or at least four
    /// characters of one); or `parent`, the one that started you.
    #[arg(value_name = "SESSION")]
    pub session: String,
    /// How many messages to show, newest last; tool calls and notices
    /// between them come along. `--markdown` takes the whole conversation
    /// unless given this [default: 10].
    #[arg(long, short = 'n',
        value_parser = clap::value_parser!(u16).range(1..=i64::from(MAX_LIMIT)))]
    pub limit: Option<u16>,
    /// Show the page before this entry: the cursor the previous page's hint
    /// gives, or an entry ID from `--json`.
    #[arg(long, value_name = "CURSOR")]
    pub before: Option<String>,
    /// Show what was said since then: `30m`, `2h` or `3d` ago, a time such as
    /// `14:00` or `2026-12-30 14:00`, or an entry ID. Shows all of it that
    /// fits in about 24 KB, unless given a number of messages.
    #[arg(long, value_name = "WHEN", value_parser = bound)]
    pub since: Option<Bound>,
    /// Show nothing said after then, given as `--since` is.
    #[arg(long, value_name = "WHEN", value_parser = bound)]
    pub until: Option<Bound>,
    /// Show only what one party said: `person`, `agent`, or another session
    /// by its name or ID.
    #[arg(long, value_name = "WHO", value_parser = sender)]
    pub from: Option<Sender>,
    /// Show where this text is in the messages, whatever its case: a line for
    /// each match, with its time and entry ID, newest last [default: 20
    /// matches]. With `--tools`, looks in commands and their output too.
    #[arg(long, value_name = "TEXT", value_parser = clap::builder::NonEmptyStringValueParser::new())]
    pub grep: Option<String>,
    /// Take the text of `--grep` as a regular expression. `(?-i)` in it
    /// minds case.
    #[arg(long, requires = "grep")]
    pub regex: bool,
    /// Show each match of `--grep` whole, with this many messages on each
    /// side of it.
    #[arg(long, short = 'C', value_name = "N", requires = "grep", default_value_t = 0,
        value_parser = clap::value_parser!(u16).range(0..=i64::from(MAX_CONTEXT)))]
    pub context: u16,
    /// Show the oldest messages instead of the newest: how the chat began, or
    /// how it went on after `--since`.
    #[arg(long, value_name = "N", conflicts_with = "limit",
        value_parser = clap::value_parser!(u16).range(1..=i64::from(MAX_LIMIT)))]
    pub first: Option<u16>,
    /// List each tool call with its result, instead of a count per run.
    #[arg(long)]
    pub tools: bool,
    /// Lift the usual limit on each message and tool output. One too large
    /// for the page is still cut, saying how much was left out.
    #[arg(long)]
    pub full: bool,
    /// Go on printing entries as the session adds them, until it exits or is
    /// closed. Tool calls appear once they finish. With `--json`, each entry
    /// is a line of its own.
    #[arg(long, short = 'f', conflicts_with_all = ["before", "markdown", "since", "until", "from", "grep", "first"])]
    pub follow: bool,
    /// Print the whole conversation as Markdown, without the usual limit on
    /// each message, to save as a file.
    #[arg(long, conflicts_with_all = ["before", "fields", "since", "until", "from", "grep", "first"])]
    pub markdown: bool,
    #[arg(long, value_name = "FIELDS", value_delimiter = ',', help = FIELDS_HELP,
        value_parser = clap::builder::PossibleValuesParser::new(FIELDS))]
    pub fields: Vec<String>,
}

impl TranscriptArgs {
    pub fn selects_fields(&self) -> bool {
        !self.fields.is_empty()
    }

    /// How many messages a page holds.
    pub fn page(&self) -> u16 {
        self.limit.unwrap_or(DEFAULT_LIMIT)
    }

    /// The part of the conversation asked for, unless that is a page of all
    /// of it.
    pub fn wanted(&self) -> Option<Wanted> {
        let part = self.since.is_some()
            || self.until.is_some()
            || self.from.is_some()
            || self.grep.is_some()
            || self.first.is_some();
        let asked = self.first.or(self.limit);
        part.then(|| Wanted {
            session: self.session.clone(),
            before: self.before.clone(),
            since: self.since.clone(),
            until: self.until.clone(),
            from: self.from.clone(),
            find: self.grep.clone().map(|text| Pattern {
                text,
                regex: self.regex,
            }),
            context: self.context,
            first: self.first.is_some(),
            limit: asked.unwrap_or(if self.grep.is_some() {
                DEFAULT_MATCHES
            } else if self.since.is_some() {
                MAX_LIMIT
            } else {
                DEFAULT_LIMIT
            }),
            bytes: if asked.is_some() || self.full {
                MAX_PAGE_BYTES
            } else {
                WINDOW_BYTES
            },
            tools: self.tools,
            full: self.full,
        })
    }
}

fn sender(who: &str) -> Result<Sender, String> {
    match who.trim() {
        "" => Err("give `person`, `agent`, or a session's name or ID".into()),
        "person" | "user" => Ok(Sender::Person),
        "agent" | "assistant" => Ok(Sender::Agent),
        session => Ok(Sender::Session(session.into())),
    }
}

fn bound(when: &str) -> Result<Bound, String> {
    bound_at(when, &Zoned::now())
}

/// Reads a time, or the entry it names, as of `now`.
fn bound_at(when: &str, now: &Zoned) -> Result<Bound, String> {
    let when = when.trim();
    if is_short_cursor(when) {
        return Ok(Bound::Entry(when.into()));
    }
    let here = |time: civil::DateTime| time.to_zoned(now.time_zone().clone());
    let padded = two_digit_hour(when);
    // A date with a time also reads as a time alone, so it is tried first.
    let time = if let Ok(time) = padded.parse::<Timestamp>() {
        Some(time)
    } else if let Ok(time) = padded.parse::<civil::DateTime>() {
        here(time).ok().map(|time| time.timestamp())
    } else if when.contains(':')
        && let Ok(clock) = padded.parse::<civil::Time>()
    {
        // The last time the clock said so.
        let today = here(now.date().to_datetime(clock));
        let last = match today {
            Ok(today) if today > *now => now
                .date()
                .yesterday()
                .and_then(|yesterday| here(yesterday.to_datetime(clock))),
            today => today,
        };
        last.ok().map(|time| time.timestamp())
    } else if !when.contains(':')
        && let Ok(ago) = when.parse::<Span>()
    {
        // With a colon it is a time no clock says, such as `25:00:00`, which
        // would read as that many hours. Days are the clock's, so `1d` is this
        // time yesterday.
        let then = now.checked_sub(ago.abs());
        Some(
            then.map_err(|_| format!("{when} is too long ago"))?
                .timestamp(),
        )
    } else {
        None
    };
    if let Some(time) = time {
        // To the second, which is how it is written out again.
        return u64::try_from(time.as_second())
            .map(|seconds| Bound::At(seconds * 1000))
            .map_err(|_| format!("{when} is too long ago"));
    }
    // A provider's own ID, as `--before` takes too.
    if when.len() > CURSOR_DIGITS
        && !when.contains(char::is_whitespace)
        && when.contains(|c: char| c.is_ascii_digit())
    {
        return Ok(Bound::Entry(when.into()));
    }
    Err(
        "give how long ago, such as `30m`, `2h` or `3d`; a time, such as `14:00` or \
        `2026-12-30 14:00`; or an entry ID"
            .into(),
    )
}

/// `when` with a zero before an hour of one digit, as in `9:15`, which the
/// parsers of times refuse.
fn two_digit_hour(when: &str) -> Cow<'_, str> {
    let Some(colon) = when.find(':') else {
        return when.into();
    };
    let hour = when[..colon]
        .rfind([' ', 'T'])
        .map_or(0, |before| before + 1);
    if colon - hour == 1 {
        format!("{}0{}", &when[..hour], &when[hour..]).into()
    } else {
        when.into()
    }
}

/// `bound` as an option takes it, the same whenever that is.
pub fn bound_argument(bound: &Bound) -> String {
    match bound {
        Bound::At(at) => i64::try_from(*at)
            .ok()
            .and_then(|at| Timestamp::from_millisecond(at).ok())
            .map_or_else(|| at.to_string(), |at| at.to_string()),
        Bound::Entry(entry) => entry.clone(),
    }
}

/// The fields `--json` reports for an entry, which `--fields` selects from.
pub const FIELDS: &[&str] = &[
    "id",
    "at",
    "kind",
    "from",
    "summary",
    "name",
    "status",
    "text",
    "omitted",
    "commentary",
    "output",
    "output_omitted",
    "calls",
    "failed",
    "edited",
    "more_edited",
    "matched",
];

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    #[test]
    fn when_is_a_span_a_time_or_an_entry() {
        let now: Zoned = "2026-12-30T10:00:00-07:00[America/Denver]".parse().unwrap();
        let at = |time: &str| {
            Ok(Bound::At(
                time.parse::<Timestamp>().unwrap().as_millisecond() as u64,
            ))
        };
        for (when, time) in [
            ("30m", "2026-12-30T16:30:00Z"),
            ("1h30m", "2026-12-30T15:30:00Z"),
            ("2 hours ago", "2026-12-30T15:00:00Z"),
            ("3d", "2026-12-27T17:00:00Z"),
            ("09:15", "2026-12-30T16:15:00Z"),
            // A clock's time, not so many hours ago.
            ("9:15", "2026-12-30T16:15:00Z"),
            ("9:15:00", "2026-12-30T16:15:00Z"),
            // Not yet that late today.
            ("14:00", "2026-12-29T21:00:00Z"),
            ("2026-12-28", "2026-12-28T07:00:00Z"),
            ("2026-12-28 14:00", "2026-12-28T21:00:00Z"),
            ("2026-12-28 9:05", "2026-12-28T16:05:00Z"),
            ("2026-12-28T14:00:00Z", "2026-12-28T14:00:00Z"),
        ] {
            assert_eq!(bound_at(when, &now), at(time), "{when}");
        }
        for entry in ["5199ced19c", "1234567890", "msg_011Ch5xYz:0"] {
            assert_eq!(bound_at(entry, &now), Ok(Bound::Entry(entry.into())));
        }
        for wrong in [
            "",
            "30",
            "soon",
            "yesterday morning",
            "25:00",
            "25:00:00",
            "9:5:00",
        ] {
            assert!(bound_at(wrong, &now).is_err(), "{wrong}");
        }
        // Written out again, it says the same.
        for bound in [
            bound_at("30m", &now).unwrap(),
            Bound::Entry("5199ced19c".into()),
        ] {
            assert_eq!(bound_at(&bound_argument(&bound), &now), Ok(bound));
        }
    }

    fn wanted(arguments: &[&str]) -> Option<Wanted> {
        #[derive(clap::Parser)]
        struct Command {
            #[command(flatten)]
            transcript: TranscriptArgs,
        }
        let arguments = ["transcript", "1a2b"].iter().chain(arguments);
        let command: Command = clap::Parser::try_parse_from(arguments).unwrap();
        command.transcript.wanted()
    }

    #[test]
    fn a_stretch_is_bounded_by_size_unless_it_is_by_messages() {
        assert_eq!(wanted(&["-n", "3", "--tools"]), None);
        let size = |arguments: &[&str]| {
            let wanted = wanted(arguments).unwrap();
            (wanted.limit, wanted.bytes)
        };
        assert_eq!(size(&["--since", "30m"]), (MAX_LIMIT, WINDOW_BYTES));
        assert_eq!(size(&["--since", "30m", "-n", "5"]), (5, MAX_PAGE_BYTES));
        assert_eq!(size(&["--from", "person"]), (DEFAULT_LIMIT, WINDOW_BYTES));
        assert_eq!(size(&["--grep", "x"]), (DEFAULT_MATCHES, WINDOW_BYTES));
        assert_eq!(size(&["--first", "4"]), (4, MAX_PAGE_BYTES));
    }
}
