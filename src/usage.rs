//! What agents used over a period: what `cagents usage` asks a
//! daemon, and its answer.
//!
//! The daemon counts every conversation its computer has records of, open or
//! not, and says which ones it has no figures for.
use crate::account::AccountId;
use crate::agent::Provider;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// The most days one report tells apart.
pub const MAX_DAYS: usize = 400;

/// What the total is broken down by.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, clap::ValueEnum,
)]
#[serde(rename_all = "snake_case")]
pub enum Breakdown {
    /// By project, and by worktree within one.
    #[default]
    Project,
    /// By model, and by project within one.
    Model,
}

/// Asks for a [`Report`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Query {
    /// Where each day begins, in Unix milliseconds, and then where the last
    /// one ends: only the reader knows its time zone.
    pub days: Vec<i64>,
    #[serde(default)]
    pub by: Breakdown,
    /// Only this account's, by its ID, or by its [`Account::key`] where it
    /// has none.
    #[serde(default)]
    pub account: Option<String>,
    /// Whether to count conversations that were no cagents chat: those in
    /// terminals, and those something other than cagents ran.
    #[serde(default = "included")]
    pub outside: bool,
}

fn included() -> bool {
    true
}

impl Query {
    /// Asks about the last `days` days by this process's clock and time zone,
    /// today among them. `None` where the clock can't be read.
    pub fn last_days(days: usize) -> Option<Self> {
        let now = i64::try_from(crate::chat::now_ms()?).ok()?;
        Some(Self {
            days: day_starts(days, now / 1_000)?,
            by: Breakdown::default(),
            account: None,
            outside: true,
        })
    }

    /// Why it can't be answered.
    pub fn problem(&self) -> Option<&'static str> {
        if !(2..=MAX_DAYS + 1).contains(&self.days.len()) {
            Some("A usage report covers between 1 and 400 days")
        } else if !self.days.is_sorted_by(|before, after| before < after) {
            Some("The days of a usage report have to follow each other")
        } else {
            None
        }
    }

    pub fn from_ms(&self) -> i64 {
        self.days.first().copied().unwrap_or_default()
    }

    pub fn until_ms(&self) -> i64 {
        self.days.last().copied().unwrap_or_default()
    }
}

/// What was used in a period.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub coverage: Coverage,
    pub total: Figures,
    /// Largest share first.
    pub groups: Vec<Group>,
    /// The conversations that used the most, largest share first.
    #[serde(serialize_with = "crate::agent::for_older::known_entries")]
    pub conversations: Vec<Conversation>,
    /// The accounts used, largest share first. Only [`Query::outside`]
    /// narrows them, so that one can be chosen while another is.
    #[serde(serialize_with = "crate::agent::for_older::known_entries")]
    pub accounts: Vec<Account>,
    /// The conversations no figures are known for.
    #[serde(serialize_with = "crate::agent::for_older::known_entries")]
    pub missing: Vec<Missing>,
    /// The models used that have no known price, which have no share either.
    pub unpriced: Vec<String>,
}

/// What a report could count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coverage {
    /// When the records were last looked over, in Unix milliseconds. `None`
    /// before the first time.
    pub at_ms: Option<i64>,
    /// Everything used since then is counted, while older records are still
    /// being read. `None` once all are.
    pub since_ms: Option<i64>,
    /// How many records are still to be read.
    pub left: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Figures {
    /// The part of everything used, from 0 to 1. Each response counts as
    /// much as its tokens would cost at API prices, so that text read from
    /// the cache and small models weigh less.
    pub share: f64,
    /// The part of this that helpers used, from 0 to 1.
    pub helpers_share: f64,
    pub conversations: u64,
    /// The part of them that were no cagents chat.
    #[serde(default)]
    pub outside: u64,
    /// The helpers those conversations started.
    pub helpers: u64,
    pub responses: u64,
    pub tokens: Tokens,
    /// What providers said it cost, in microdollars.
    pub reported_microusd: Option<u64>,
    /// What the rest would cost at API prices, in microdollars. On a
    /// subscription nobody is charged this.
    pub estimated_microusd: Option<u64>,
    /// The tokens with neither a reported cost nor a known price.
    pub unpriced_tokens: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    /// Input neither read from the cache nor written to it.
    pub input: u64,
    pub cached: u64,
    pub cache_written: u64,
    pub output: u64,
}

impl Tokens {
    pub fn total(&self) -> u64 {
        [self.cached, self.cache_written, self.output]
            .into_iter()
            .fold(self.input, u64::saturating_add)
    }
}

/// A project or a model.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Group {
    /// Two projects of one name are told apart by their folders. Empty where
    /// it isn't known.
    pub name: String,
    /// The project's directory.
    #[serde(default)]
    pub directory: Option<PathBuf>,
    /// The model's provider.
    #[serde(default, serialize_with = "crate::agent::absent_where_unknown")]
    pub provider: Option<Provider>,
    pub figures: Figures,
    /// Its share of everything used, for each day asked about.
    pub days: Vec<f64>,
    /// Its worktrees and models, or its projects: largest share first.
    pub parts: Vec<Part>,
    /// How many small ones this stands for, instead of one.
    #[serde(default)]
    pub others: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Part {
    pub kind: PartKind,
    /// Empty for the project's own checkout.
    pub name: String,
    pub figures: Figures,
    /// How many small ones this stands for, instead of one.
    #[serde(default)]
    pub others: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartKind {
    Worktree,
    Model,
    Project,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Conversation {
    pub provider: Provider,
    pub session: String,
    /// `None` for one that was deleted, or that cagents never named.
    #[serde(default)]
    pub title: Option<String>,
    /// Whether cagents ran it.
    pub hosted: bool,
    pub project: String,
    /// `None` in the project's own checkout.
    #[serde(default)]
    pub worktree: Option<String>,
    /// The models it used, largest share first.
    pub models: Vec<String>,
    pub from_ms: i64,
    pub until_ms: i64,
    pub figures: Figures,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Account {
    /// `None` for one no longer set up in cagents, or never.
    #[serde(default)]
    pub id: Option<AccountId>,
    /// Its provider and home, `claude:/home/reader/.claude`. Nothing follows
    /// the provider where chats paid with a key of their own.
    pub key: String,
    pub provider: Provider,
    pub figures: Figures,
    /// `None` for one without a weekly limit on record.
    #[serde(default)]
    pub week: Option<Week>,
}

/// How far an account is through its weekly limit, and by what.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Week {
    /// The part of the limit used, from 0 to 1.
    pub used: f64,
    /// Unix milliseconds.
    #[serde(default)]
    pub resets_at_ms: Option<i64>,
    pub split: Split,
}

/// Whether what was used on this computer explains how an account's limit
/// filled up.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Split {
    /// The part of the limit each project or model took since it last reset,
    /// from 0 to 1, by the name its group has in the report, and what
    /// nothing here explains, as when the account is used on another
    /// computer too.
    Explained {
        groups: Vec<(String, f64)>,
        elsewhere: f64,
    },
    /// It filled up in ways the work here doesn't match.
    Unexplained,
    /// It hasn't been watched for long enough to tell.
    TooEarly,
}

/// Conversations left out of the figures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Missing {
    pub provider: Provider,
    pub reason: MissingReason,
    pub conversations: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissingReason {
    /// Its agent keeps no figures, so only what cagents saw is counted.
    NotKept,
    /// Its agent has no record of it: that was deleted before it was counted,
    /// or it never got an answer.
    NoRecord,
}

/// A share as it is read beside others, such as `42%`.
pub fn percent(share: f64) -> String {
    let percent = share * 100.0;
    if percent > 0.0 && percent < 1.0 {
        "<1%".into()
    } else {
        format!("{percent:.0}%")
    }
}

/// An amount as it is read beside others: to the cent below $100.
pub fn dollars(microusd: u64) -> String {
    let dollars = microusd as f64 / 1e6;
    match dollars {
        ..0.01 => "<$0.01".into(),
        ..100.0 => format!("${dollars:.2}"),
        _ => format!("${dollars:.0}"),
    }
}

/// A model as people say it: `Opus 5.6` for `claude-opus-5-6`. One named in
/// another way is left as it is.
pub fn model_name(id: &str) -> String {
    let dated = |part: &str| part.len() == 8 && part.bytes().all(|byte| byte.is_ascii_digit());
    let plain = match id.rsplit_once('-') {
        Some((plain, date)) if dated(date) => plain,
        _ => id,
    };
    let (mut name, rest) = if let Some(rest) = plain.strip_prefix("claude-") {
        (String::new(), rest)
    } else if let Some(rest) = plain.strip_prefix("gpt-") {
        ("GPT-".to_owned(), rest)
    } else {
        return id.to_owned();
    };
    let mut after_number = false;
    for (index, part) in rest.split('-').enumerate() {
        let number = part.starts_with(|first: char| first.is_ascii_digit());
        if index > 0 {
            name.push(if number && after_number { '.' } else { ' ' });
        }
        let mut letters = part.chars();
        name.extend(letters.next().map(|first| first.to_ascii_uppercase()));
        name.push_str(letters.as_str());
        after_number = number;
    }
    name
}

/// Where each of the last `days` days began, the one `now` is in being the
/// last of them, and where that one ends: in Unix milliseconds, for `now` in
/// seconds. Days are not all as long where clocks change.
fn day_starts(days: usize, now: i64) -> Option<Vec<i64>> {
    let now = libc::time_t::try_from(now).ok()?;
    // SAFETY: a zeroed `tm` is valid, and `localtime_r` only writes to it.
    let mut today: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&now, &mut today) }.is_null() {
        return None;
    }
    (today.tm_hour, today.tm_min, today.tm_sec) = (0, 0, 0);
    // Whether it is summer time then is for the system to say.
    today.tm_isdst = -1;
    let days = i32::try_from(days).ok()?;
    let mut starts = (1 - days..=1)
        .map(|day| {
            let mut start = today;
            // A day before the first of the month is one of the last month.
            start.tm_mday = start.tm_mday.checked_add(day)?;
            // SAFETY: it reads and normalizes only the `tm` it is given.
            let seconds = unsafe { libc::mktime(&mut start) };
            (seconds != -1).then(|| seconds * 1_000)
        })
        .collect::<Option<Vec<_>>>()?;
    starts.dedup();
    Some(starts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_are_named_as_people_say_them() {
        for (id, name) in [
            ("claude-opus-5-6", "Opus 5.6"),
            ("claude-haiku-4-5-20251001", "Haiku 4.5"),
            ("claude-3-5-sonnet-20241022", "3.5 Sonnet"),
            ("gpt-6.3-astra", "GPT-6.3 Astra"),
            ("gpt-5.4", "GPT-5.4"),
            ("gemini-3-pro", "gemini-3-pro"),
            ("", ""),
        ] {
            assert_eq!(model_name(id), name);
        }
    }

    #[test]
    fn figures_are_as_exact_as_they_are_read() {
        assert_eq!(
            [0.0, 0.004, 0.0149, 0.742, 1.0].map(percent),
            ["0%", "<1%", "1%", "74%", "100%"]
        );
        assert_eq!(
            [900, 1_230_000, 99_990_000, 388_400_000].map(dollars),
            ["<$0.01", "$1.23", "$99.99", "$388"]
        );
    }

    #[test]
    fn the_last_days_are_whole_and_end_with_today() {
        let now = 1_796_119_200;
        let days = day_starts(31, now).unwrap();
        assert_eq!(days.len(), 32);
        assert!(days[30] <= now * 1_000 && now * 1_000 < days[31]);
        for day in days.windows(2) {
            assert!((23..=25).contains(&((day[1] - day[0]) / 3_600_000)));
        }
        for start in days {
            let start = crate::chat::local_time(start / 1_000).unwrap();
            // Where clocks change at midnight, the day begins at one.
            assert!(start.hour <= 1 && start.minute == 0);
        }
    }

    #[test]
    fn a_query_covers_days_that_follow_each_other() {
        let mut query = Query::last_days(7).unwrap();
        assert_eq!((query.days.len(), query.problem()), (8, None));
        assert!(query.from_ms() < query.until_ms());
        query.days.swap(1, 2);
        assert!(query.problem().is_some());
        query.days.truncate(1);
        assert!(query.problem().is_some());
    }

    #[test]
    fn a_query_from_an_older_client_counts_everything() {
        let query: Query = serde_json::from_str(r#"{"days":[0,1]}"#).unwrap();
        assert!(query.outside);
        assert_eq!((query.by, query.account), (Breakdown::Project, None));
    }
}
