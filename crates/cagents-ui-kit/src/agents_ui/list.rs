//! What the Agents view lists, worked out from the daemon's session listing
//! and what the window knows of the sessions it has open.
//!
//! [`Agents`] is built once for each listing read; [`Agents::items`] lays out
//! its rows again when only the search, the open helpers or the older rows
//! change. Neither runs while drawing.

use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use crate::{
    agent::{ActivityState, Provider, background::Background},
    agent_execution::{
        Lineage,
        directory::{Member, Owner, Sessions, Surface, UsageLimit},
    },
    chat::{latest::Latest, unfinished::Fact},
    model::{ChannelId, TerminalId},
    sidebar::{AttentionState, fold_query},
    ui_controls::{Calendar, WorktreePullRequestState},
};

/// The rows Done shows before it folds the rest. Unread rows always show.
pub(super) const DONE_SHOWN: usize = 10;

/// What the window knows of a session it has open, which the daemon doesn't.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pane {
    /// What its tab calls it, unless that is only what the listing says too.
    pub name: Option<String>,
    /// A chat nobody and nothing has named. The listing titles it after its
    /// channel, which it may share with others.
    pub untitled: bool,
    /// It has news the person has not read.
    pub unread: bool,
    /// It left something unfinished when it stopped.
    pub stopped: Option<Fact>,
    /// The chat it shows, once its conversation has begun.
    pub chat: Option<Chat>,
    /// One its conversation opened, pushed or edited, as last listed for it.
    pub pull_request: Option<PullRequest>,
}

/// A pull request an agent worked on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PullRequest {
    pub number: u64,
    /// Absent where nothing read lately says.
    pub state: Option<WorktreePullRequestState>,
}

impl std::fmt::Display for PullRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "#{}", self.number)?;
        match self.state {
            Some(state) => write!(formatter, " {}", state.label_in_sentence()),
            None => Ok(()),
        }
    }
}

/// What a chat's row needs where the daemon doesn't list it: its provider
/// crashed, or the daemon started again without it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chat {
    pub provider: Provider,
    pub title: String,
    pub project: Option<String>,
}

/// What the window knows that the daemon's listing doesn't say.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Window {
    /// The sessions it has open.
    pub panes: HashMap<TerminalId, Pane>,
    /// The titles of the channels that have one, which the listing gives
    /// each chat in them that has none.
    pub channels: HashMap<ChannelId, String>,
    /// Chats the person marked as done after they went wrong. The listing
    /// says how each did until its next turn.
    pub settled: HashSet<TerminalId>,
}

/// What the rows are worked out from, besides the listing.
#[derive(Clone, Copy)]
pub(super) struct Known<'a> {
    pub window: &'a Window,
    /// By the checkout whose branch each heads.
    pub pull_requests: &'a HashMap<PathBuf, PullRequest>,
    pub latest: &'a HashMap<TerminalId, Latest>,
    pub now_ms: u64,
}

/// The view's groups, in the order they are listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Group {
    NeedsYou,
    NotFinished,
    Working,
    Done,
}

impl Group {
    pub(super) const fn title(self) -> &'static str {
        match self {
            Self::NeedsYou => "Needs you",
            Self::NotFinished => "Not finished",
            Self::Working => "Working",
            Self::Done => "Done",
        }
    }
}

/// One agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Row {
    pub id: TerminalId,
    pub provider: Provider,
    pub title: String,
    /// What it asks, why it stopped, what it says it is doing or how its
    /// answer opens, by its group, in one line.
    pub text: Option<String>,
    pub project: Option<String>,
    /// The pull request a finished agent's work is in, as the row says it.
    pub pull_request: Option<String>,
    /// How it stands, where that asks something of the person or moves; a
    /// finished agent shows its provider's icon instead.
    pub mark: Option<AttentionState>,
    /// What goes on for an agent that finished: a command it left running,
    /// or when it runs again. Its row's line says what it answered.
    pub goes_on: Option<String>,
    /// The same in a few words, as the row shows it.
    pub goes_on_brief: Option<String>,
    pub unread: bool,
    /// The agent that started it, on a helper listed by itself.
    pub helps: Option<String>,
    /// When it finished or stopped, or while it works, when it set to work,
    /// in Unix milliseconds.
    pub at: Option<u64>,
    pub group: Group,
    /// What the search looks in, folded.
    search: Box<str>,
}

/// One line of the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Item {
    Heading {
        group: Group,
        count: usize,
    },
    Agent {
        row: usize,
        /// Agents it started that fold into it. None while a search shows
        /// the ones it found, as there is nothing to open then.
        helpers: usize,
        /// How many of them stopped before finishing.
        unfinished: usize,
        /// Its helpers are listed beneath it.
        open: bool,
    },
    /// An agent beneath the one that started it.
    Helper {
        row: usize,
    },
    /// The rest of Done.
    Older {
        count: usize,
        open: bool,
    },
}

/// Every agent, grouped.
#[derive(Debug, Default)]
pub(super) struct Agents {
    pub rows: Vec<Row>,
    /// The rows listed by themselves, in order.
    heads: Vec<usize>,
    /// The helpers folded into a head, in order.
    helpers: HashMap<usize, Vec<usize>>,
}

impl Agents {
    pub(super) fn new(sessions: &Sessions, known: &Known) -> Self {
        let Known { window, latest, .. } = *known;
        let mut seen = HashSet::new();
        // A shell where no agent has been seen has no provider. A new chat is
        // not in the listing until its first message starts it.
        let members: Vec<(&Member, Provider)> = sessions
            .caller
            .iter()
            .chain(&sessions.sessions)
            .filter_map(|member| Some((member, member.session.provider?)))
            .filter(|(member, _)| seen.insert(member.session.id))
            .collect();
        let mut rows: Vec<Row> = members
            .iter()
            .map(|(member, provider)| row(member, *provider, known))
            .collect();
        // The daemon lists what it runs. A chat it doesn't is still open here.
        rows.extend(
            window
                .panes
                .iter()
                .filter(|(id, _)| !seen.contains(id))
                .filter_map(|(id, pane)| Some(unlisted(*id, pane, pane.chat.as_ref()?, known))),
        );
        let by_lineage: HashMap<Lineage, usize> = members
            .iter()
            .enumerate()
            .map(|(index, (member, _))| (member.session.lineage, index))
            .collect();
        let mut parents: Vec<Option<usize>> = members
            .iter()
            .enumerate()
            .map(|(index, (member, _))| {
                let Owner::Session(parent) = member.session.delegation.as_ref()?.owner else {
                    return None;
                };
                by_lineage
                    .get(&parent)
                    .copied()
                    .filter(|parent| *parent != index)
            })
            .collect();
        parents.resize(rows.len(), None);
        let mut heads = Vec::new();
        let mut helpers: HashMap<usize, Vec<usize>> = HashMap::new();
        for index in 0..rows.len() {
            match head(index, &rows, &parents) {
                own if own == index => heads.push(index),
                head => helpers.entry(head).or_default().push(index),
            }
        }
        for index in 0..rows.len() {
            let Some(parent) = parents[index] else {
                continue;
            };
            if rows[index].group == Group::NeedsYou {
                let parent = rows[parent].title.clone();
                let row = &mut rows[index];
                row.search = format!("{}\n{}", row.search, fold_query(&parent)).into();
                row.helps = Some(parent);
            }
            // An agent whose helpers are at work, or wait for the person, is
            // not done: what they find comes back to it. One that only may be
            // at work doesn't hold it up.
            let owner = head(parent, &rows, &parents);
            if matches!(rows[index].group, Group::NeedsYou | Group::Working)
                && rows[index].mark.is_some()
                && owner != index
                && rows[owner].group == Group::Done
            {
                let latest = latest.get(&rows[owner].id);
                let row = &mut rows[owner];
                row.group = Group::Working;
                row.mark = Some(AttentionState::Working);
                row.at = latest.and_then(|latest| latest.started_at);
                row.text = latest.and_then(doing);
                row.pull_request = None;
                row.goes_on = None;
                row.goes_on_brief = None;
                row.search = search(&[
                    Some(&row.title),
                    row.text.as_deref(),
                    row.project.as_deref(),
                ]);
            }
        }
        heads.sort_by(|a, b| order(&rows[*a], &rows[*b]));
        for helpers in helpers.values_mut() {
            helpers.sort_by(|a, b| order(&rows[*a], &rows[*b]));
        }
        Self {
            rows,
            heads,
            helpers,
        }
    }

    /// The list's lines: each group that has any agents, under its heading.
    ///
    /// A search lists what matches it, and opens an agent whose helpers do.
    pub(super) fn items(
        &self,
        query: &str,
        open: &HashSet<TerminalId>,
        older_open: bool,
    ) -> Vec<Item> {
        let query = fold_query(query);
        let searching = !query.is_empty();
        let matches = |row: usize| self.rows[row].search.contains(&*query);
        let shown: Vec<usize> = self
            .heads
            .iter()
            .copied()
            .filter(|head| {
                matches(*head) || self.helpers(*head).iter().any(|helper| matches(*helper))
            })
            .collect();
        let mut items = Vec::with_capacity(shown.len() + 5);
        for group in shown.chunk_by(|a, b| self.rows[*a].group == self.rows[*b].group) {
            let kind = self.rows[group[0]].group;
            items.push(Item::Heading {
                group: kind,
                count: group.len(),
            });
            let recent = if kind == Group::Done && !searching {
                self.recent(group)
            } else {
                group.len()
            };
            let listed = if older_open { group.len() } else { recent };
            for (place, &row) in group.iter().enumerate() {
                // The line that folds the older rows stays where it was
                // when it opens them.
                if place == recent {
                    items.push(Item::Older {
                        count: group.len() - recent,
                        open: older_open,
                    });
                }
                if place >= listed {
                    break;
                }
                // Listed for its helpers, so it shows the ones that match.
                let found = searching && !matches(row);
                let helpers = self.helpers(row);
                let expanded = found || open.contains(&self.rows[row].id);
                items.push(Item::Agent {
                    row,
                    helpers: if found { 0 } else { helpers.len() },
                    unfinished: helpers
                        .iter()
                        .filter(|helper| self.rows[**helper].group == Group::NotFinished)
                        .count(),
                    open: expanded && !helpers.is_empty(),
                });
                if expanded {
                    items.extend(
                        helpers
                            .iter()
                            .filter(|helper| !found || matches(**helper))
                            .map(|helper| Item::Helper { row: *helper }),
                    );
                }
            }
        }
        items
    }

    /// The first of `items` that `query` finds, rather than an agent listed
    /// for a helper it finds. None while nothing is searched.
    pub(super) fn first(&self, items: &[Item], query: &str) -> Option<TerminalId> {
        let query = fold_query(query);
        if query.is_empty() {
            return None;
        }
        items.iter().find_map(|item| match item {
            Item::Agent { row, .. } | Item::Helper { row } => {
                let row = &self.rows[*row];
                row.search.contains(&*query).then_some(row.id)
            }
            Item::Heading { .. } | Item::Older { .. } => None,
        })
    }

    fn helpers(&self, head: usize) -> &[usize] {
        self.helpers.get(&head).map_or(&[], Vec::as_slice)
    }

    /// How many of Done's rows show before the rest folds: every unread row,
    /// then the most recent. One row isn't folded, as the line that says so
    /// would take its place.
    fn recent(&self, done: &[usize]) -> usize {
        let unread = done
            .iter()
            .take_while(|row| self.rows[**row].unread)
            .count();
        let shown = unread.max(DONE_SHOWN);
        if done.len() <= shown + 1 {
            done.len()
        } else {
            shown
        }
    }
}

/// The row that lists `index`: its own, or that of the agent it works for,
/// however many agents lie between them. A helper that needs the person is
/// listed by itself, and so holds its own helpers.
fn head(index: usize, rows: &[Row], parents: &[Option<usize>]) -> usize {
    let mut at = index;
    for _ in 0..rows.len() {
        match parents[at] {
            Some(parent) if rows[at].group != Group::NeedsYou => at = parent,
            _ => return at,
        }
    }
    // Agents that name each other as the one that started them.
    index
}

/// By group. Needs you starts with the one that has waited longest, so a new
/// request joins its end instead of moving the others; Done starts with its
/// unread rows. The rest of each list is latest first. Working rows have no
/// time until the daemon saw them set to work, so they keep an order that
/// does not move.
fn order(a: &Row, b: &Row) -> std::cmp::Ordering {
    let key = |row: &Row| {
        let waits = row.group == Group::NeedsYou;
        (
            row.group,
            row.group == Group::Done && !row.unread,
            waits.then(|| row.at.unwrap_or(u64::MAX)),
            (!waits).then_some(Reverse(row.at)),
        )
    };
    key(a)
        .cmp(&key(b))
        .then_with(|| a.title.cmp(&b.title))
        .then_with(|| a.id.cmp(&b.id))
}

/// What an agent is called: as its tab, or as the listing has it. A helper
/// that has no name isn't given its channel's, which would be that of the
/// agent it helps.
fn title(member: &Member, provider: Provider, window: &Window) -> String {
    let session = &member.session;
    let pane = window.panes.get(&session.id);
    let channel = session
        .channel
        .filter(|_| session.delegation.is_some() && pane.is_none_or(|pane| pane.untitled))
        .and_then(|channel| window.channels.get(&channel));
    pane.and_then(|pane| pane.name.as_ref())
        .or(session.title.as_ref())
        .filter(|title| !title.is_empty() && Some(*title) != channel)
        .cloned()
        .unwrap_or_else(|| match session.surface {
            Surface::Chat => crate::workspace_model::NEW_CHAT.to_owned(),
            Surface::Terminal => format!("{} in a terminal", provider.label()),
        })
}

fn row(member: &Member, provider: Provider, known: &Known) -> Row {
    let session = &member.session;
    let title = title(member, provider, known.window);
    let latest = known.latest.get(&session.id);
    let pane = known.window.panes.get(&session.id);
    let stopped = pane.and_then(|pane| pane.stopped.as_ref());
    let settled = known.window.settled.contains(&session.id);
    let (group, mark, text) = standing(member, provider, stopped, settled, known.now_ms);
    let goes_on = |say| {
        (group == Group::Done)
            .then(|| going_on(member, known.now_ms, say))
            .flatten()
    };
    let text = text.or_else(|| match group {
        Group::Working => latest.and_then(doing),
        Group::Done => latest.and_then(said),
        Group::NeedsYou | Group::NotFinished => None,
    });
    let project = session.project_name.clone();
    let last_asked_its_model = member
        .active_at
        .or_else(|| member.cache.as_ref().map(|cache| cache.requested_at));
    let at = match group {
        Group::Working => latest.and_then(|latest| latest.started_at),
        // Its request came with its last word.
        Group::NeedsYou => last_asked_its_model,
        Group::NotFinished | Group::Done => latest
            .and_then(|latest| latest.finished_at)
            .or_else(|| stopped.and_then(|fact| fact.at_ms))
            .or(last_asked_its_model),
    };
    // The branch it works on says it best, and is read as Projects is; a chat
    // that worked elsewhere has what its conversation shows it did.
    let pull_request = session
        .worktree
        .as_ref()
        .and_then(|checkout| known.pull_requests.get(checkout))
        .or_else(|| pane.and_then(|pane| pane.pull_request.as_ref()))
        .filter(|_| group == Group::Done)
        .map(ToString::to_string);
    let search = search(&[
        Some(&title),
        text.as_deref(),
        project.as_deref(),
        pull_request.as_deref(),
    ]);
    Row {
        id: session.id,
        provider,
        title,
        text,
        project,
        pull_request,
        mark,
        goes_on: goes_on(Background::sentence),
        goes_on_brief: goes_on(Background::brief),
        unread: pane.is_some_and(|pane| pane.unread),
        helps: None,
        at,
        group,
        search,
    }
}

/// A chat the daemon doesn't list, which nothing is running for.
fn unlisted(id: TerminalId, pane: &Pane, chat: &Chat, known: &Known) -> Row {
    let title = pane.name.clone().unwrap_or_else(|| chat.title.clone());
    let latest = known.latest.get(&id);
    let cut_off = pane.stopped.as_ref().filter(|fact| fact.unfinished);
    let text = match cut_off {
        Some(fact) => Some(left(fact)),
        None => latest.and_then(said),
    };
    let pull_request = pane
        .pull_request
        .filter(|_| cut_off.is_none())
        .map(|pull_request| pull_request.to_string());
    Row {
        id,
        provider: chat.provider,
        search: search(&[
            Some(&title),
            text.as_deref(),
            chat.project.as_deref(),
            pull_request.as_deref(),
        ]),
        title,
        text,
        project: chat.project.clone(),
        pull_request,
        mark: cut_off.map(AttentionState::of_left),
        goes_on: None,
        goes_on_brief: None,
        unread: pane.unread,
        helps: None,
        at: latest
            .and_then(|latest| latest.finished_at)
            .or_else(|| pane.stopped.as_ref().and_then(|fact| fact.at_ms)),
        group: if cut_off.is_some() {
            Group::NotFinished
        } else {
            Group::Done
        },
    }
}

/// What the search looks in: what the row shows.
fn search(shown: &[Option<&str>]) -> Box<str> {
    let shown: Vec<&str> = shown.iter().copied().flatten().collect();
    fold_query(&shown.join("\n"))
}

/// What an agent at work is on, as it last said, or as it was asked while it
/// has said nothing yet.
fn doing(latest: &Latest) -> Option<String> {
    said(latest).or_else(|| (!latest.asked.is_empty()).then(|| latest.asked.clone()))
}

fn said(latest: &Latest) -> Option<String> {
    (!latest.said.is_empty()).then(|| latest.said.clone())
}

/// What a stopped chat left unfinished, as the sidebar describes it.
fn left(fact: &Fact) -> String {
    crate::sidebar::Unfinished::of([fact])
        .map(|left| left.described.to_string())
        .unwrap_or_default()
}

/// What goes on for an agent that does nothing itself, in the words every
/// view says it in.
fn going_on(
    member: &Member,
    now_ms: u64,
    say: fn(&Background, ActivityState, u64) -> String,
) -> Option<String> {
    let state = member.session.state;
    let left = state.runs_in_background() || state == ActivityState::Scheduled;
    let said = member
        .background
        .as_ref()
        .map(|background| say(background, state, now_ms));
    said.or_else(|| state.words().map(str::to_owned))
        .filter(|_| left && !member.exited)
}

/// The group an agent belongs to, its mark, and what its row says of that.
fn standing(
    member: &Member,
    provider: Provider,
    left_off: Option<&Fact>,
    settled: bool,
    now_ms: u64,
) -> (Group, Option<AttentionState>, Option<String>) {
    let waits = match member.session.state {
        ActivityState::Approval => Some(AttentionState::Approval),
        ActivityState::Question => Some(AttentionState::Question),
        ActivityState::Plan => Some(AttentionState::Plan),
        ActivityState::Waiting => Some(AttentionState::Waiting),
        ActivityState::Working
        | ActivityState::Background
        | ActivityState::LeftRunning
        | ActivityState::Scheduled
        | ActivityState::Idle
        | ActivityState::Unknown => None,
    };
    if let Some(waits) = waits.filter(|_| !member.exited) {
        let asks = member
            .request
            .as_ref()
            .map(|request| request.summary.clone())
            .filter(|summary| !summary.is_empty())
            .unwrap_or_else(|| waits.look().label.to_owned());
        return (Group::NeedsYou, Some(waits), Some(asks));
    }
    // Helpers still at work keep a refused chat reading as busy; the daemon
    // drops the limit once a turn of its own is taken.
    if let Some(why) = limited(member, provider, now_ms) {
        return (Group::NotFinished, Some(AttentionState::Limited), Some(why));
    }
    if member.session.state == ActivityState::Working && !member.exited {
        return (Group::Working, Some(AttentionState::Working), None);
    }
    // It answers once what it waits for ends, so it isn't done.
    if member.session.state == ActivityState::Background && !member.exited {
        return (
            Group::Working,
            Some(AttentionState::Background),
            going_on(member, now_ms, Background::sentence),
        );
    }
    if !settled && let Some(why) = failed(member, provider) {
        return (Group::NotFinished, Some(AttentionState::Failed), Some(why));
    }
    if let Some(fact) = left_off.filter(|fact| fact.unfinished) {
        return (
            Group::NotFinished,
            Some(AttentionState::of_left(fact)),
            Some(left(fact)),
        );
    }
    // An agent in a terminal that hasn't said what it is doing is running, so
    // it isn't done; nor is it known to be at work, which its mark would say.
    let running = member.session.surface == Surface::Terminal
        && member.session.state == ActivityState::Unknown
        && !member.exited;
    let group = if running { Group::Working } else { Group::Done };
    let mark = AttentionState::of_activity(member.session.state).filter(|_| !member.exited);
    (group, mark, None)
}

/// What every view says of an agent whose account has no usage left, or
/// `None` once `limit` has reset. Neither at work nor waiting for the person,
/// it goes on when there is usage again.
pub fn out_of_usage(limit: &UsageLimit, provider: Provider, now_ms: u64) -> Option<String> {
    if limit.has_reset(now_ms) {
        return None;
    }
    // The daemon lifts a limit whose reset it can date. One dated only in
    // the provider's words may have passed.
    Some(match (until(limit, now_ms), &limit.reset) {
        (Some(until), _) => until,
        (None, Some(reset)) => said_to_reset(provider, reset),
        (None, None) => OUT.to_owned(),
    })
}

const OUT: &str = "Out of usage";

fn until(limit: &UsageLimit, now_ms: u64) -> Option<String> {
    let at = jiff::Timestamp::from_second(limit.resets_at?).ok()?;
    let at = Calendar::at_unix_ms(now_ms).until(at)?;
    Some(format!("{OUT} until {at}"))
}

/// [`out_of_usage`] for a row of the sidebar, whose words stand beside a
/// title: what is longer than those goes in its tooltip.
pub fn limit_fact(limit: &UsageLimit, provider: Provider, now_ms: u64) -> Option<Fact> {
    if limit.has_reset(now_ms) {
        return None;
    }
    let until = until(limit, now_ms);
    let detail = limit
        .reset
        .as_ref()
        .filter(|_| until.is_none())
        .map(|reset| format!("{} said it resets {reset}", provider.label()));
    Some(Fact {
        kind: crate::sidebar::OUT_OF_USAGE.to_owned(),
        words: until.unwrap_or_else(|| OUT.to_owned()),
        unfinished: false,
        at_ms: None,
        detail,
        pull_request: None,
    })
}

fn said_to_reset(provider: Provider, reset: &str) -> String {
    format!(
        "Ran out of usage. {} said it resets {reset}.",
        provider.label()
    )
}

/// What to say of an agent whose account has no usage left.
fn limited(member: &Member, provider: Provider, now_ms: u64) -> Option<String> {
    out_of_usage(member.limit.as_ref()?, provider, now_ms)
}

/// Why an agent stopped before finishing, in words that stay true while the
/// row does: it can be on screen long after the limit it names has reset.
fn failed(member: &Member, provider: Provider) -> Option<String> {
    let failure = member.failure.as_ref()?;
    // The failure stays until the next turn, naming a reset that has passed.
    Some(match failure.split_once(" · resets ") {
        Some((_, reset)) if member.exited => said_to_reset(provider, reset),
        Some((limit, _)) => format!("{limit}, since lifted"),
        None => failure.clone(),
    })
}
