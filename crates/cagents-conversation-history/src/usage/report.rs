//! Adds up what was recorded into a [`Report`].
use super::locate::Locator;
use super::split::{self, Fit};
use super::store::{Recorded, Row, SLOT_MS};
use crate::account::history::{UsageHistory, WindowHistory};
use crate::account::{AccountId, WindowKind};
use crate::agent::Provider;
use cagents::usage::{
    self as wire, Breakdown, Coverage, Figures, Group, Missing, MissingReason, Part, PartKind,
    Query, Report, Split, Tokens, Week,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// The most groups, and parts of one, told apart; the smaller ones are added
/// up.
const GROUPS: usize = 64;
const PARTS: usize = 32;
const CONVERSATIONS: usize = 12;
/// [`crate::chat::pricing::Response::price`] counts in these per microdollar.
const UNITS: f64 = 10_000.0;

/// What the daemon knows beyond the counts.
#[derive(Debug, Default)]
pub struct Known {
    /// Every account set up here, by its cache key.
    pub accounts: HashMap<String, AccountId>,
    pub projects: Vec<PathBuf>,
    /// The human names of bots, by automation ID, so `<data_dir>/bots/<uuid>`
    /// folders are shown by bot name instead of raw UUID.
    pub bots: HashMap<uuid::Uuid, String>,
    /// The names of the conversations it ran, by session.
    pub titles: HashMap<(Provider, String), String>,
    /// When those of them that began in the period did, in Unix milliseconds.
    pub began: HashMap<(Provider, String), i64>,
}

/// Which group or part a row is counted in.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Key {
    Project(PathBuf),
    Worktree(String),
    Model(Provider, String),
}

/// Figures being added up.
#[derive(Debug, Default)]
struct Sum {
    weight: f64,
    helpers_weight: f64,
    conversations: HashSet<i64>,
    responses: u64,
    tokens: Tokens,
    reported: f64,
    estimated: f64,
    unpriced: u64,
}

/// A row with what it weighs and cost.
struct Weighed<'a> {
    row: &'a Row,
    provider: Provider,
    model: &'a str,
    directory: &'a Path,
    /// See [`Figures::share`], in microdollars at API prices.
    weight: f64,
    priced: bool,
    reported: f64,
}

/// Reports what `recorded` holds for `query`, which `recorded` was read for.
/// `watched` is what was recorded since the first reading in `history`, the
/// weekly limits of the accounts.
pub fn report(
    query: &Query,
    recorded: &Recorded,
    known: &Known,
    history: &UsageHistory,
    watched: &Recorded,
) -> Report {
    let mut locator = Locator::new(known.projects.iter().cloned());
    let rows: Vec<Weighed<'_>> = weigh(recorded)
        .into_iter()
        .filter(|row| query.outside || hosted(recorded, row.row.conversation))
        .collect();
    let mut accounts: HashMap<i64, Sum> = HashMap::new();
    for row in &rows {
        accounts.entry(row.row.account).or_default().add(row);
    }
    let account = query.account.as_deref();
    let chosen = |id: i64| {
        account.is_none_or(|account| {
            recorded.accounts.get(&id).is_some_and(|key| {
                key == account
                    || known
                        .accounts
                        .get(key)
                        .is_some_and(|id| id.as_str() == account)
            })
        })
    };

    let mut total = Sum::default();
    let mut groups: HashMap<Key, (Sum, Vec<f64>, HashMap<Key, Sum>)> = HashMap::new();
    let mut conversations: HashMap<i64, Talk<'_>> = HashMap::new();
    let mut unpriced = HashSet::new();
    for row in rows.iter().filter(|row| chosen(row.row.account)) {
        total.add(row);
        if !row.priced && !row.row.tokens.is_empty() {
            unpriced.insert(row.model);
        }
        let located = locator.locate(row.directory);
        let project = Key::Project(located.project.clone());
        let model = Key::Model(row.provider, row.model.to_owned());
        let (group, parts) = match query.by {
            Breakdown::Project => {
                let worktree = Key::Worktree(located.worktree.clone().unwrap_or_default());
                (project, vec![worktree, model])
            }
            Breakdown::Model => (model, vec![project]),
        };
        let (sum, days, sums) = groups.entry(group).or_default();
        sum.add(row);
        days.resize(query.days.len() - 1, 0.0);
        let day = query
            .days
            .partition_point(|day| *day <= row.row.slot_ms)
            .saturating_sub(1)
            .min(days.len() - 1);
        days[day] += row.weight;
        for part in parts {
            sums.entry(part).or_default().add(row);
        }
        conversations
            .entry(row.row.conversation)
            .or_default()
            .add(row);
    }

    // Names are given over everything shown, so that a project has the same
    // one wherever it is.
    let watched_rows = weigh(watched);
    for row in &watched_rows {
        locator.locate(row.directory);
    }
    let names = build_names(locator.projects_found(), &known.bots);

    let weeks = |key: &str| {
        week(
            history.accounts.get(key)?.windows.values(),
            &watched_rows,
            |row| {
                watched
                    .accounts
                    .get(&row.account)
                    .is_some_and(|own| own == key)
            },
            |row| match query.by {
                Breakdown::Project => names.project(&locator.found(row.directory).project),
                Breakdown::Model => row.model.to_owned(),
            },
        )
    };
    let figures = |sum: &Sum| sum.figures(total.weight, recorded);
    let mut accounts: Vec<_> = accounts.into_iter().collect();
    let all: f64 = accounts.iter().map(|(_, sum)| sum.weight).sum();
    accounts.sort_by(|(_, left), (_, right)| right.weight.total_cmp(&left.weight));
    let accounts = accounts
        .into_iter()
        .filter_map(|(id, sum)| {
            let key = recorded.accounts.get(&id)?;
            let name = key.split_once(':').map_or(key.as_str(), |(name, _)| name);
            Some(wire::Account {
                id: known.accounts.get(key).cloned(),
                provider: Provider::ALL
                    .into_iter()
                    .find(|provider| provider.executable() == name)?,
                figures: sum.figures(all, recorded),
                week: weeks(key),
                key: key.clone(),
            })
        })
        .collect();

    let (groups, rest) = largest(
        groups
            .into_iter()
            .map(|(key, (sum, days, parts))| (key, sum, (days, parts))),
        GROUPS,
    );
    let mut groups: Vec<Group> = groups
        .into_iter()
        .map(|(key, sum, (days, parts))| {
            let provider = match &key {
                Key::Model(provider, _) => Some(*provider),
                _ => None,
            };
            Group {
                name: names.of(&key),
                provider,
                figures: figures(&sum),
                days: days
                    .into_iter()
                    .map(|day| part_of(day, total.weight))
                    .collect(),
                parts: parts_of(parts, &names, &figures),
                others: 0,
                directory: match key {
                    Key::Project(directory) => Some(directory),
                    _ => None,
                },
            }
        })
        .collect();
    if !rest.is_empty() {
        let mut sum = Sum::default();
        let mut days = vec![0.0; query.days.len() - 1];
        let others = count(rest.len());
        for (_, other, (other_days, _)) in rest {
            sum.merge(other);
            for (day, other) in days.iter_mut().zip(other_days) {
                *day += other;
            }
        }
        groups.push(Group {
            figures: figures(&sum),
            days: days
                .into_iter()
                .map(|day| part_of(day, total.weight))
                .collect(),
            others,
            ..Group::default()
        });
    }

    let counted: HashSet<(Provider, &str)> = recorded
        .conversations
        .values()
        .filter(|conversation| conversation.counted)
        .map(|conversation| (conversation.provider, conversation.session.as_str()))
        .collect();
    // Those cagents ran that began in the period or ended a turn in it.
    let mut ran: HashMap<(Provider, &str), i64> = known
        .began
        .iter()
        .map(|((provider, session), began)| ((*provider, session.as_str()), *began))
        .collect();
    ran.extend(recorded.ended.iter().filter_map(|(id, at_ms)| {
        let conversation = recorded.conversations.get(id)?;
        let key = (conversation.provider, conversation.session.as_str());
        Some((key, *at_ms))
    }));
    // Which account one without figures ran on isn't recorded, but another
    // provider's can't have been the chosen one.
    let provider = account.map(|account| account.split([':', '/']).next().unwrap_or_default());
    ran.retain(|key, _| {
        !counted.contains(key) && provider.is_none_or(|provider| provider == key.0.executable())
    });
    let mut missing: BTreeMap<(Provider, MissingReason), u64> = BTreeMap::new();
    // Its record may still be waiting to be read, or its first answer to come.
    let looked = |ran_ms: i64| {
        recorded.progress.left == 0
            && recorded
                .progress
                .at_ms
                .is_some_and(|at| ran_ms < at - SLOT_MS)
    };
    for ((provider, _), ran_ms) in &ran {
        let reason = match *provider {
            Provider::Claude | Provider::Codex | Provider::Omp | Provider::Muse => {
                if !looked(*ran_ms) {
                    continue;
                }
                MissingReason::NoRecord
            }
            provider if provider.is_acp() => MissingReason::NotKept,
            _ => continue,
        };
        *missing.entry((*provider, reason)).or_default() += 1;
    }

    let mut talks: Vec<_> = conversations.into_iter().collect();
    talks.sort_by(|(_, left), (_, right)| right.sum.weight.total_cmp(&left.sum.weight));
    let conversations = talks
        .into_iter()
        .take(CONVERSATIONS)
        .filter_map(|(id, talk)| {
            let conversation = recorded.conversations.get(&id)?;
            let located = locator.found(most(&talk.directories)?);
            let mut models: Vec<_> = talk.models.iter().collect();
            models.sort_by(|(_, left), (_, right)| right.total_cmp(left));
            let title = known
                .titles
                .get(&(conversation.provider, conversation.session.clone()))
                .cloned()
                .or_else(|| {
                    let bot_id = cagents::automations::folder_bot(&located.project)?;
                    known
                        .bots
                        .get(&bot_id)
                        .filter(|name| !name.is_empty())
                        .cloned()
                });
            Some(wire::Conversation {
                provider: conversation.provider,
                session: conversation.session.clone(),
                title,
                hosted: conversation.hosted,
                project: names.project(&located.project),
                worktree: located.worktree.clone(),
                models: models
                    .into_iter()
                    .map(|(model, _)| (*model).to_owned())
                    .collect(),
                from_ms: talk.from_ms,
                until_ms: talk.until_ms,
                figures: figures(&talk.sum),
            })
        })
        .collect();

    let mut unpriced: Vec<String> = unpriced
        .into_iter()
        .filter(|model| !model.is_empty())
        .map(str::to_owned)
        .collect();
    unpriced.sort_unstable();
    Report {
        coverage: Coverage {
            at_ms: recorded.progress.at_ms,
            since_ms: recorded.progress.since_ms,
            left: recorded.progress.left,
        },
        total: figures(&total),
        groups,
        conversations,
        accounts,
        missing: missing
            .into_iter()
            .map(|((provider, reason), conversations)| Missing {
                provider,
                reason,
                conversations,
            })
            .collect(),
        unpriced,
    }
}

fn hosted(recorded: &Recorded, conversation: i64) -> bool {
    recorded
        .conversations
        .get(&conversation)
        .is_some_and(|conversation| conversation.hosted)
}

/// Prices every row, and spreads each cost reported for a turn over what its
/// conversation used in turns like it.
fn weigh(recorded: &Recorded) -> Vec<Weighed<'_>> {
    let mut rows: Vec<Weighed<'_>> = recorded
        .rows
        .iter()
        .filter_map(|row| {
            let model = recorded.models.get(&row.model)?.as_str();
            let price = row.tokens.price(model, row.speed, row.context);
            Some(Weighed {
                row,
                provider: recorded.conversations.get(&row.conversation)?.provider,
                model,
                directory: recorded.directories.get(&row.directory)?,
                weight: price.map_or(row.cost as f64, |units| units as f64 / UNITS),
                priced: price.is_some() || row.cost > 0,
                reported: row.cost as f64,
            })
        })
        .collect();
    let covered = |row: &Row| row.reported && row.cost == 0;
    // What each conversation used on each account, and on all of them.
    let mut weights: HashMap<(i64, Option<i64>), (f64, u64)> = HashMap::new();
    for row in rows.iter().filter(|row| covered(row.row)) {
        for account in [Some(row.row.account), None] {
            let (weight, responses) = weights.entry((row.row.conversation, account)).or_default();
            *weight += row.weight;
            *responses += row.row.responses;
        }
    }
    let mut costs: HashMap<(i64, Option<i64>), f64> = HashMap::new();
    for reported in &recorded.reported {
        // A chat that pays with a key of its own keeps its transcript in the
        // folder of an account it doesn't use, which is where that counts.
        let account = Some(reported.account)
            .filter(|account| weights.contains_key(&(reported.conversation, Some(*account))));
        *costs.entry((reported.conversation, account)).or_default() += reported.microusd as f64;
    }
    for row in rows.iter_mut().filter(|row| covered(row.row)) {
        for account in [Some(row.row.account), None] {
            let key = (row.row.conversation, account);
            let (Some(cost), Some((weight, responses))) = (costs.get(&key), weights.get(&key))
            else {
                continue;
            };
            row.reported += if *weight > 0.0 {
                cost * row.weight / weight
            } else if *responses > 0 {
                // Of models without a price, each response counts alike.
                cost * row.row.responses as f64 / *responses as f64
            } else {
                0.0
            };
        }
        if !row.priced && row.reported > 0.0 {
            row.weight = row.reported;
            row.priced = true;
        }
    }
    rows
}

impl Sum {
    fn add(&mut self, row: &Weighed<'_>) {
        let used = &row.row.tokens;
        self.weight += row.weight;
        if row.row.helper {
            self.helpers_weight += row.weight;
        }
        self.conversations.insert(row.row.conversation);
        self.responses += row.row.responses;
        self.tokens = plus(
            self.tokens,
            Tokens {
                input: used.input,
                cached: used.cached,
                cache_written: used.written.saturating_add(used.written_long),
                output: used.output,
            },
        );
        self.reported += row.reported;
        if !row.priced {
            self.unpriced = self.unpriced.saturating_add(used.total());
        } else if !row.row.reported {
            self.estimated += row.weight;
        }
    }

    fn merge(&mut self, other: Self) {
        self.weight += other.weight;
        self.helpers_weight += other.helpers_weight;
        self.conversations.extend(other.conversations);
        self.responses += other.responses;
        self.tokens = plus(self.tokens, other.tokens);
        self.reported += other.reported;
        self.estimated += other.estimated;
        self.unpriced = self.unpriced.saturating_add(other.unpriced);
    }

    fn figures(&self, all: f64, recorded: &Recorded) -> Figures {
        let amount = |microusd: f64| (microusd > 0.0).then(|| microusd.round() as u64);
        Figures {
            share: part_of(self.weight, all),
            helpers_share: part_of(self.helpers_weight, self.weight),
            conversations: self.conversations.len() as u64,
            outside: self
                .conversations
                .iter()
                .filter(|id| !hosted(recorded, **id))
                .count() as u64,
            helpers: self
                .conversations
                .iter()
                .filter_map(|id| recorded.conversations.get(id))
                .map(|conversation| conversation.helpers)
                .sum(),
            responses: self.responses,
            tokens: self.tokens,
            reported_microusd: amount(self.reported),
            estimated_microusd: amount(self.estimated),
            unpriced_tokens: self.unpriced,
        }
    }
}

fn plus(left: Tokens, right: Tokens) -> Tokens {
    Tokens {
        input: left.input.saturating_add(right.input),
        cached: left.cached.saturating_add(right.cached),
        cache_written: left.cache_written.saturating_add(right.cache_written),
        output: left.output.saturating_add(right.output),
    }
}

/// `part` of `all`, to a millionth: more would only make the answer longer.
fn part_of(part: f64, all: f64) -> f64 {
    if all > 0.0 {
        (part / all * 1e6).round() / 1e6
    } else {
        0.0
    }
}

fn count(length: usize) -> u32 {
    u32::try_from(length).unwrap_or(u32::MAX)
}

/// One conversation's use in the period.
#[derive(Default)]
struct Talk<'a> {
    sum: Sum,
    directories: HashMap<&'a Path, f64>,
    models: HashMap<&'a str, f64>,
    from_ms: i64,
    until_ms: i64,
}

impl<'a> Talk<'a> {
    fn add(&mut self, row: &Weighed<'a>) {
        let slot_ms = row.row.slot_ms;
        self.from_ms = if self.sum.responses == 0 {
            slot_ms
        } else {
            self.from_ms.min(slot_ms)
        };
        self.until_ms = self.until_ms.max(slot_ms + SLOT_MS);
        self.sum.add(row);
        *self.directories.entry(row.directory).or_default() += row.weight;
        *self.models.entry(row.model).or_default() += row.weight;
    }
}

fn most<'a>(weights: &HashMap<&'a Path, f64>) -> Option<&'a Path> {
    weights
        .iter()
        .max_by(|(left, by), (right, than)| by.total_cmp(than).then(right.cmp(left)))
        .map(|(most, _)| *most)
}

struct Names<'a>(HashMap<&'a Path, String>);

/// Gives each project directory a concise name, resolving `<data_dir>/bots/<uuid>`
/// folders through `bots` so built-in and user bots display their human name
/// rather than a raw UUID.
fn build_names<'a>(
    projects: impl IntoIterator<Item = &'a Path>,
    bots: &HashMap<uuid::Uuid, String>,
) -> Names<'a> {
    let mut unique: Vec<&'a Path> = Vec::new();
    let mut seen: HashSet<&'a Path> = HashSet::new();
    for path in projects {
        if seen.insert(path) {
            unique.push(path);
        }
    }
    let mut resolved_bots: Vec<(&'a Path, uuid::Uuid, &str)> = Vec::new();
    let mut non_bots: Vec<&'a Path> = Vec::new();
    for &path in &unique {
        if let Some(bot_id) = cagents::automations::folder_bot(path)
            && let Some(name) = bots
                .get(&bot_id)
                .map(String::as_str)
                .filter(|name| !name.is_empty())
        {
            resolved_bots.push((path, bot_id, name));
        } else {
            non_bots.push(path);
        }
    }
    let mut names = cagents::folder_names::told_apart(non_bots);
    let mut counts: HashMap<String, usize> = HashMap::new();
    for name in names.values() {
        *counts.entry(name.clone()).or_default() += 1;
    }
    for &(_, _, name) in &resolved_bots {
        *counts.entry(name.to_owned()).or_default() += 1;
    }
    for (path, bot_id, name) in resolved_bots {
        let display = if counts.get(name).copied().unwrap_or(0) > 1 {
            let id = bot_id.to_string();
            format!("{name} ({})", &id[..8])
        } else {
            name.to_owned()
        };
        names.insert(path, display);
    }
    Names(names)
}

impl Names<'_> {
    fn project(&self, directory: &Path) -> String {
        self.0
            .get(directory)
            .cloned()
            .unwrap_or_else(|| directory.display().to_string())
    }

    fn of(&self, key: &Key) -> String {
        match key {
            Key::Project(directory) => self.project(directory),
            Key::Worktree(name) | Key::Model(_, name) => name.clone(),
        }
    }
}

/// The `most` largest of `sums`, largest first, and the rest.
#[allow(clippy::type_complexity)]
fn largest<K: Ord, T>(
    sums: impl Iterator<Item = (K, Sum, T)>,
    most: usize,
) -> (Vec<(K, Sum, T)>, Vec<(K, Sum, T)>) {
    let mut sums: Vec<_> = sums.collect();
    sums.sort_by(|(left_key, left, _), (right_key, right, _)| {
        right
            .weight
            .total_cmp(&left.weight)
            .then_with(|| right.tokens.total().cmp(&left.tokens.total()))
            .then_with(|| left_key.cmp(right_key))
    });
    let rest = sums.split_off(sums.len().min(most));
    (sums, rest)
}

fn parts_of(
    parts: HashMap<Key, Sum>,
    names: &Names<'_>,
    figures: &impl Fn(&Sum) -> Figures,
) -> Vec<Part> {
    let mut kinds: [(PartKind, Vec<(Key, Sum, ())>); 3] =
        [PartKind::Worktree, PartKind::Model, PartKind::Project].map(|kind| (kind, Vec::new()));
    for (key, sum) in parts {
        let kind = match key {
            Key::Worktree(_) => 0,
            Key::Model(..) => 1,
            Key::Project(_) => 2,
        };
        kinds[kind].1.push((key, sum, ()));
    }
    let mut parts = Vec::new();
    for (kind, sums) in kinds {
        let (sums, rest) = largest(sums.into_iter(), PARTS);
        parts.extend(sums.into_iter().map(|(key, sum, ())| Part {
            kind,
            name: names.of(&key),
            figures: figures(&sum),
            others: 0,
        }));
        if !rest.is_empty() {
            let others = count(rest.len());
            let mut sum = Sum::default();
            for (_, other, ()) in rest {
                sum.merge(other);
            }
            parts.push(Part {
                kind,
                name: String::new(),
                figures: figures(&sum),
                others,
            });
        }
    }
    parts
}

/// How far the account that `own` picks the rows of is through its week.
fn week<'a>(
    mut windows: impl Iterator<Item = &'a WindowHistory>,
    rows: &[Weighed<'_>],
    own: impl Fn(&Row) -> bool,
    group: impl Fn(&Weighed<'_>) -> String,
) -> Option<Week> {
    let window = windows.find(|window| window.kind == WindowKind::Weekly)?;
    let latest = window.points.last()?;
    let span_ms = window
        .span_secs
        .and_then(|span| i64::try_from(span).ok())
        .map(|span| span.saturating_mul(1_000));
    let (all, current) = split::rises(&window.points, span_ms);
    // By slot, and by group within one.
    let mut groups: Vec<String> = Vec::new();
    let mut places: HashMap<String, usize> = HashMap::new();
    let mut slots: BTreeMap<i64, Vec<(usize, f64)>> = BTreeMap::new();
    for row in rows.iter().filter(|row| own(row.row)) {
        let name = group(row);
        let place = *places.entry(name).or_insert_with_key(|name| {
            groups.push(name.clone());
            groups.len() - 1
        });
        slots
            .entry(row.row.slot_ms)
            .or_default()
            .push((place, row.weight));
    }
    let work = |from_ms: i64, until_ms: i64| {
        let mut work = vec![0.0; groups.len()];
        // Readings taken while the clock was set back can end a period
        // before it began.
        if until_ms <= from_ms {
            return work;
        }
        for (slot_ms, used) in slots.range(from_ms - SLOT_MS..until_ms) {
            let within = (slot_ms + SLOT_MS).min(until_ms) - (*slot_ms).max(from_ms);
            if within > 0 {
                for (place, weight) in used {
                    work[*place] += weight * within as f64 / SLOT_MS as f64;
                }
            }
        }
        work
    };
    let split = match split::fit(&all, |from, until| work(from, until).iter().sum()) {
        Fit::TooEarly => Split::TooEarly,
        Fit::Unexplained => Split::Unexplained,
        Fit::PerWork(rate) => {
            let (taken, elsewhere) = split::attribute(&current, rate, groups.len(), work);
            let mut groups: Vec<_> = groups
                .iter()
                .cloned()
                .zip(taken)
                .filter(|(_, taken)| *taken > 0.0)
                .map(|(name, taken)| (name, part_of(taken, 1.0)))
                .collect();
            groups.sort_by(|(_, left), (_, right)| right.total_cmp(left));
            Split::Explained {
                groups,
                elsewhere: part_of(elsewhere, 1.0),
            }
        }
    };
    Some(Week {
        used: f64::from(latest.used()),
        resets_at_ms: latest.resets_at.map(|at| at.saturating_mul(1_000)),
        split,
    })
}

#[cfg(test)]
mod tests;
