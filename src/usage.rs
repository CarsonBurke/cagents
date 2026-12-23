//! What agents used over a period: what `cagents usage` and the Usage page
//! ask a daemon, and its answer.
//!
//! The daemon counts every conversation its computer has records of, open or
//! not, and says which ones it has no figures for.
use crate::agent::Provider;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// The most days one report tells apart.
pub const MAX_DAYS: usize = 400;

/// What the total is broken down by.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
    /// Only this account's, by its cache key.
    #[serde(default)]
    pub account: Option<String>,
    /// Whether to count conversations that something other than cagents ran.
    #[serde(default = "included")]
    pub outside: bool,
}

fn included() -> bool {
    true
}

impl Query {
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
    pub conversations: Vec<Conversation>,
    /// The accounts used, largest share first. Only [`Query::outside`]
    /// narrows them, so that one can be chosen while another is.
    pub accounts: Vec<Account>,
    /// The conversations no figures are known for.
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
    #[serde(default)]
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
    /// Its cache key.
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
