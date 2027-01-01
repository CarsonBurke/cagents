//! The pull requests each watched conversation, or an agent it started,
//! worked on, those it mentioned, and the worktrees it edited.
//!
//! A window subscribes to each chat whose inspector it shows. This service
//! then reads the provider's own transcript files incrementally, keeps what
//! they point at, and resolves that against what the Work board already knows:
//! the conversation's project, its worktrees and branches, and the pull
//! requests its forge poll found. Only pull requests the board does not hold,
//! or holds open while its listing fails, are looked up, through the same `gh`
//! budget and many to a request. Those reads have a thread of their own, so a
//! list never waits for GitHub to say what the transcript already does. What
//! was read last is kept while GitHub cannot be reached, and the newest read of
//! a pull request is the one shown.

use super::{
    super::{
        agent_execution,
        delivery::{DeliveryQueue, Outbound},
        state::{ClientId, SharedHost},
    },
    Handle, Signal, forge,
    items::Items,
    now_unix_ms,
    transcript::{self, Format, Reader},
};
use crate::{
    agent::Provider,
    github::{GitHubError, GitHubService, polling},
    github_identity::{GitHubRepoKey, PullRequestKey},
    model::{HostSessionProof, ProjectId, ProjectKind, TerminalId},
    pull_request_signals::{PullRequestKeyOrd, Reference, Relation, RepoKeyOrd},
    terminal_ipc::{ProtocolError, ProtocolErrorCode, ServerMessage},
    work::{
        Check, ConversationPullRequest, ConversationPullRequests, ConversationWorktree, DiffStat,
        PullRequest, Read, TranscriptCoverage,
    },
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::File,
    io,
    os::unix::fs::{FileExt as _, MetadataExt as _},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

mod bases;
mod files;
mod saved;
mod team;

#[cfg(test)]
mod tests;

/// Coalesce bursts of active output and continue bounded reads.
const TICK: Duration = Duration::from_secs(2);
/// Retry file coverage while the directory or watch backend is unavailable.
const UNWATCHED_TRANSCRIPT: Duration = Duration::from_secs(10);
/// How long what was read of an unwatched conversation is kept, so coming
/// back to it, or showing the inspector again, does not read it all again.
const KEPT_UNWATCHED: Duration = Duration::from_secs(10 * 60);
/// The most of one file read in a pass; a larger backlog continues next pass.
const READ_PER_PASS: u64 = 8 * 1024 * 1024;
/// The newest part of a transcript read when it is first watched.
const FIRST_READ: u64 = 64 * 1024 * 1024;
/// Lines longer than this, such as an attached image or a huge tool output,
/// are skipped. They name no pull request worth listing, so skipping one
/// does not make the list partial.
const MAX_LINE: usize = 4 * 1024 * 1024;
/// Distinct references kept per conversation, each looked up once due; the
/// oldest mentions go first.
const REFERENCES: usize = 256;
/// Distinct edited directories kept per conversation; the least recently
/// edited go first. Worktrees are resolved from them when a list is built,
/// so a worktree the board scans later is still found.
const EDITED_DIRECTORIES: usize = 256;
/// Subagent transcripts read per conversation, the most recently written
/// first.
const SUBAGENTS: usize = 256;
/// Requests to GitHub per pass, across every watched conversation, each
/// about dozens of pull requests or branches of one repository.
const LOOKUPS_PER_PASS: usize = 4;
/// Edited worktrees diffed in one pass; the rest wait for the next.
const MEASURES_PER_PASS: usize = 4;
/// Worktree commits compared with pull request heads in one pass; the rest
/// wait for the next.
const BASES_PER_PASS: usize = 8;
/// Pull request reads kept once no watch names them, the most recently read
/// first, so a conversation watched again lists them before asking again.
const KEPT_OBSERVED: usize = 1024;
const OPEN_FOR: Duration = Duration::from_secs(60);
/// An open pull request only mentioned shows its state, not its checks or
/// review, so it is asked about less often.
const MENTIONED_OPEN_FOR: Duration = Duration::from_secs(10 * 60);
const FINISHED_FOR: Duration = Duration::from_secs(30 * 60);
const NOT_A_PULL_REQUEST_FOR: Duration = Duration::from_secs(24 * 60 * 60);
const BRANCH_MISSING_FOR: Duration = Duration::from_secs(10 * 60);
/// A request asks about dozens of pull requests at once, so it may take some
/// seconds, but not hold up the pass much more.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Default)]
pub(super) struct Conversations {
    state: Mutex<State>,
    /// Only conversations with input queued need their transcript read.
    inputs_changed: Mutex<BTreeSet<TerminalId>>,
    /// Inspected conversations whose transcript was looked for and not
    /// found. Their provider writes it once a turn starts, which no file
    /// watch sees, so their activity is input. Nothing is locked while
    /// this is held.
    unlocated: Mutex<BTreeSet<TerminalId>>,
    watching: AtomicBool,
    projection: AtomicU64,
    /// Wakes the thread that reads transcripts and publishes lists.
    pub(super) signal: Signal,
    /// Wakes the thread that asks GitHub.
    pub(super) lookups: Signal,
}

#[derive(Default)]
struct State {
    watched: BTreeMap<TerminalId, Watched>,
    /// What GitHub said about pull requests looked up themselves, by key.
    observed: BTreeMap<PullRequestKeyOrd, Observed>,
    /// Which pull request heads a branch, by (base repository, branch).
    branches: BTreeMap<(RepoKeyOrd, String), BranchLookup>,
    /// Why GitHub last gave no answer, while some lookup still lacks one.
    forge_error: Option<String>,
    /// The quota that ended the last pass early, while it is spent.
    limited: Option<String>,
    /// The line totals of edited worktrees' uncommitted changes, by path,
    /// with the status they were measured at.
    measured: BTreeMap<PathBuf, Measured>,
    /// How edited worktrees' commits compare with open pull requests'
    /// heads.
    heads: bases::Heads,
    /// Lookups that failed in a row, and when the last did; while GitHub
    /// cannot be reached, lookups back off rather than retry every pass.
    failures: u32,
    failed: Option<Instant>,
}

impl State {
    /// Shared lookups and measurements can serve several inspectors.
    /// Reconcile after I/O against live and recent watches.
    fn prune_caches(&mut self) {
        let has_lookups = !self.observed.is_empty() || !self.branches.is_empty();
        if !has_lookups && self.measured.is_empty() && self.heads.is_empty() {
            return;
        }
        let mut pull_requests = BTreeSet::new();
        let mut branches = BTreeSet::new();
        let mut measured = BTreeSet::new();
        let mut questions = Vec::new();
        let now = Instant::now();
        for watched in self.watched.values() {
            if watched.watchers.is_empty()
                && watched.unwatched_until().is_none_or(|until| until <= now)
            {
                continue;
            }
            let Some(facts) = watched
                .facts
                .as_ref()
                .and_then(|(_, facts)| facts.as_deref())
            else {
                continue;
            };
            let mut keep = |reference: &Reference| {
                let result = resolve_using(reference, facts, |branch| {
                    let found = self.branches.get(branch)?;
                    branches.insert(branch.clone());
                    Some(found)
                });
                if let Resolved::Key(key) = result
                    && self.observed.contains_key(&key)
                {
                    pull_requests.insert(key);
                }
            };
            if has_lookups {
                for (reference, _) in watched.named().chain(watched.team_work(facts)) {
                    keep(reference);
                }
                keep(&Reference::CurrentBranch { directory: None });
            }
            if !self.heads.is_empty() {
                questions.extend(bases::questions(
                    watched,
                    facts,
                    &self.observed,
                    &self.branches,
                ));
            }
            if let Some(project) = &facts.project {
                for (worktree, _) in edited(watched, project) {
                    if self.measured.contains_key(&worktree.path) {
                        measured.insert(worktree.path.as_path());
                    }
                    if has_lookups && let Some(branch) = &worktree.branch {
                        keep(&Reference::Branch {
                            repository: None,
                            name: branch.clone(),
                        });
                    }
                }
            }
        }
        self.heads.retain(&questions);
        drop(questions);
        // Beyond what a watch names, the most recently read are kept: a chat
        // opened again later lists them at once, by their last read, while
        // they are asked about again.
        if self.observed.len() > KEPT_OBSERVED {
            let mut unnamed = self
                .observed
                .iter()
                .filter(|(key, _)| !pull_requests.contains(*key))
                .map(|(key, read)| (read.checked, key.clone()))
                .collect::<Vec<_>>();
            let spare = KEPT_OBSERVED.saturating_sub(pull_requests.len());
            if unnamed.len() > spare {
                unnamed.sort_unstable_by(|a, b| b.0.cmp(&a.0));
                for (_, key) in unnamed.drain(spare..) {
                    self.observed.remove(&key);
                }
            }
        }
        self.branches.retain(|key, _| branches.contains(key));
        self.measured
            .retain(|path, _| measured.contains(path.as_path()));
    }

    fn lookup_retry(&self) -> Option<Instant> {
        self.failed
            .map(|failed| failed + backoff(self.failures))
            .filter(|&due| due > Instant::now())
    }

    /// What is worth asking GitHub now, in rank order across conversations, so
    /// the budget goes to what they worked on, then what they mentioned and
    /// then what only their agents did, and when the next cached answer is
    /// due.
    fn due_lookups(
        &self,
        conversations: &[TerminalId],
        facts: &BTreeMap<TerminalId, Option<Arc<Facts>>>,
    ) -> (Vec<(Relation, Lookup)>, Option<Instant>) {
        let mut cached_deadline = None;
        let now = Instant::now();
        let mut lookups: Vec<((bool, Relation), Lookup)> = Vec::new();
        for conversation in conversations {
            let (Some(watched), Some(Some(facts))) =
                (self.watched.get(conversation), facts.get(conversation))
            else {
                continue;
            };
            let elsewhere = numbered_elsewhere(
                watched,
                facts.project.as_ref().and_then(ProjectFacts::repository),
                &self.observed,
            );
            // A pull request a worktree builds on is worked on there, however
            // the conversation named it, and is read as often.
            let built_on = bases::built_on(
                &bases::candidates(watched, facts, &self.observed, &self.branches),
                &self.heads,
            )
            .into_values()
            .map(|(key, _)| key)
            .collect::<BTreeSet<_>>();
            let own = ranked(watched).chain(watched.saved_edits());
            for (by_agent, (reference, aggregate)) in own
                .map(|named| (false, named))
                .chain(watched.team_work(facts).map(|named| (true, named)))
            {
                // A bare number that means another repository's pull
                // request, or none, asks nothing and spends no lookup.
                let resolved = resolve(reference, facts, &self.branches);
                if bare_elsewhere(reference, &elsewhere)
                    || matches!(reference, Reference::Bare { .. })
                        && !matches!(resolved, Resolved::Key(_))
                {
                    continue;
                }
                let relation = match &resolved {
                    Resolved::Key(key) if built_on.contains(key) => {
                        aggregate.relation.min(Relation::Edited)
                    }
                    // Agents can have done hundreds, of which most have landed,
                    // so one nothing is known of is asked about as if it were
                    // only named, in far fewer requests. That says what its
                    // checks come to; each is listed once it is read again.
                    Resolved::Key(key)
                        if by_agent
                            && newest(facts.project.as_ref(), key, &self.observed).is_none() =>
                    {
                        Relation::Mentioned
                    }
                    _ => aggregate.relation,
                };
                // Every mention kept is asked about, most recent first: a
                // message lists dozens of pull requests at once, and any one
                // left unasked is missing from the list beside its
                // neighbours. They cost a point per fifty, read over as many
                // passes as the budget takes, and only once their read is due.
                let worked_on = relation.worked_on();
                let lookup = match resolved {
                    Resolved::Key(key) => {
                        let current = facts
                            .project
                            .as_ref()
                            .is_some_and(|project| project.keeps_current(&key));
                        if current {
                            continue;
                        }
                        if let Some(due) = self
                            .observed
                            .get(&key)
                            .and_then(|read| read.refresh_at(worked_on))
                            .filter(|&due| due > now)
                        {
                            sooner(&mut cached_deadline, due);
                            continue;
                        }
                        Lookup::PullRequest(key)
                    }
                    // A name merely checked out may be a path or a branch
                    // never pushed; GitHub is asked about it only while a
                    // worktree has it.
                    Resolved::Branch { branch, .. }
                        if aggregate.relation == Relation::CheckedOut
                            && matches!(reference, Reference::Branch { .. })
                            && !facts
                                .project
                                .as_ref()
                                .is_some_and(|project| project.has_branch(&branch)) =>
                    {
                        continue;
                    }
                    Resolved::Branch {
                        again: Some(due), ..
                    } if due > now => {
                        sooner(&mut cached_deadline, due);
                        continue;
                    }
                    Resolved::Branch {
                        base, head, branch, ..
                    } => Lookup::Branch {
                        base: RepoKeyOrd::from(&base),
                        head: RepoKeyOrd::from(&head),
                        branch,
                    },
                    Resolved::Deferred(due) => {
                        sooner(&mut cached_deadline, due);
                        continue;
                    }
                    Resolved::Nothing => continue,
                };
                match lookups.iter_mut().find(|(_, known)| *known == lookup) {
                    // What it is asked for is the strongest of either, though
                    // its turn comes with the conversation's own.
                    Some(((known_by_agent, known), _)) => {
                        *known_by_agent &= by_agent;
                        *known = (*known).min(relation);
                    }
                    None => lookups.push(((by_agent, relation), lookup)),
                }
            }
        }
        // A failure ends the pass, so what has failed goes after what has not:
        // one that always fails would otherwise keep the rest from being asked
        // about.
        lookups.sort_by_key(|(rank, lookup)| (self.lookup_failures(lookup), *rank));
        let lookups = lookups
            .into_iter()
            .map(|((_, relation), lookup)| (relation, lookup))
            .collect();
        (lookups, cached_deadline)
    }

    /// How often in a row `lookup` itself has failed.
    fn lookup_failures(&self, lookup: &Lookup) -> u32 {
        match lookup {
            Lookup::PullRequest(key) => self.observed.get(key).map_or(0, |read| read.failures),
            Lookup::Branch { base, branch, .. } => self
                .branches
                .get(&(base.clone(), branch.clone()))
                .map_or(0, |lookup| lookup.failures),
        }
    }

    /// The requests that answer `lookups`, in the order given, each about one
    /// repository. One lookup can fail its whole request, so what failed
    /// before is asked apart from the rest, and each time in smaller groups,
    /// until what keeps failing is alone.
    fn requests(&self, lookups: impl IntoIterator<Item = (Relation, Lookup)>) -> Vec<Request> {
        let mut requests = Vec::<Request>::new();
        for (relation, lookup) in lookups {
            let failures = self.lookup_failures(&lookup);
            let room_for = |batch: usize| (batch >> failures.saturating_mul(2).min(16)).max(1);
            match lookup {
                Lookup::PullRequest(key) => {
                    // Only an open pull request that was worked on lists its
                    // checks.
                    let checks = relation.worked_on() && !self.finished(&key);
                    let batch = room_for(if checks {
                        crate::github::PULL_REQUEST_CHECKS_BATCH
                    } else {
                        crate::github::PULL_REQUEST_NUMBER_BATCH
                    });
                    let room = requests
                        .iter_mut()
                        .find_map(|request| match &mut request.asked {
                            Asked::Numbers {
                                checks: listed,
                                numbers,
                            } if *listed == checks
                                && numbers.len() < batch
                                && request.failures == failures
                                && request.repository == key.repository =>
                            {
                                Some(numbers)
                            }
                            _ => None,
                        });
                    match room {
                        Some(numbers) => numbers.push(key.number),
                        None => requests.push(Request {
                            repository: key.repository,
                            failures,
                            asked: Asked::Numbers {
                                checks,
                                numbers: vec![key.number],
                            },
                        }),
                    }
                }
                Lookup::Branch { base, head, branch } => {
                    let batch = room_for(crate::github::BRANCH_HEAD_BATCH);
                    let asked = (relation, (&head).into(), branch);
                    let room = requests
                        .iter_mut()
                        .find_map(|request| match &mut request.asked {
                            Asked::Branches(branches)
                                if branches.len() < batch
                                    && request.failures == failures
                                    && request.repository == base =>
                            {
                                Some(branches)
                            }
                            _ => None,
                        });
                    match room {
                        Some(branches) => branches.push(asked),
                        None => requests.push(Request {
                            repository: base,
                            failures,
                            asked: Asked::Branches(vec![asked]),
                        }),
                    }
                }
            }
        }
        requests
    }

    /// Whether pull request `key` was merged or closed when last read.
    fn finished(&self, key: &PullRequestKeyOrd) -> bool {
        self.observed
            .get(key)
            .and_then(|read| read.pull_request.as_ref())
            .is_some_and(|read| read.state != crate::work::PullRequestState::Open)
    }

    /// Why lists may lack something GitHub knows.
    fn reported_error(&self) -> Option<String> {
        self.limited.clone().or_else(|| self.forge_error.clone())
    }

    /// Ends the backoff. The pass that asked says at its end which error,
    /// if any, still stands, so a list published meanwhile does not drop one
    /// that does.
    fn succeeded(&mut self) {
        self.failures = 0;
        self.failed = None;
    }

    /// An outage is over: what went unanswered in it is due now.
    fn recovered(&mut self) {
        self.succeeded();
        self.branches.retain(|_, lookup| lookup.failures == 0);
        for read in self.observed.values_mut().filter(|read| read.failures > 0) {
            read.failures = 0;
            read.checked = None;
        }
        self.forge_error = None;
        self.limited = None;
    }

    fn failed(&mut self, error: &GitHubError) {
        self.forge_error = Some(error.reported_detail());
        self.limited = None;
        self.failures = self.failures.saturating_add(1);
        self.failed = Some(Instant::now());
    }
}

/// As the board backs off: 30 s doubling, at most 30 min.
fn backoff(failures: u32) -> Duration {
    (Duration::from_secs(30) * 2_u32.saturating_pow(failures.saturating_sub(1).min(6)))
        .min(FINISHED_FOR)
}

#[derive(Debug, Clone, Default)]
struct Observed {
    pull_request: Option<PullRequest>,
    /// What it changes and its head's checks, as last read with it.
    detail: Detail,
    /// The branch its head is pushed to.
    head_branch: Option<bases::Branch>,
    observed_at_unix_ms: Option<u64>,
    /// When it merged or closed, when GitHub said.
    finished_at_unix_ms: Option<u64>,
    checked: Option<Instant>,
    /// GitHub says the number is this issue rather than a pull request.
    issue: Option<crate::github::Issue>,
    /// GitHub says nothing has the number, or a read of the pull request
    /// alone says it is none.
    missing: bool,
    failures: u32,
}

impl Observed {
    fn refresh_at(&self, worked_on: bool) -> Option<Instant> {
        let checked = self.checked?;
        let wait =
            if self.missing {
                NOT_A_PULL_REQUEST_FOR
            } else if self.failures > 0 {
                backoff(self.failures)
            } else if let Some(issue) = &self.issue {
                // Only ever mentioned: no work here changes it.
                if issue.state == crate::work::IssueState::Open {
                    MENTIONED_OPEN_FOR
                } else {
                    FINISHED_FOR
                }
            } else if self.pull_request.as_ref().is_some_and(|pull_request| {
                pull_request.state != crate::work::PullRequestState::Open
            }) {
                FINISHED_FOR
            } else if worked_on {
                OPEN_FOR
            } else {
                MENTIONED_OPEN_FOR
            };
        Some(checked + wait)
    }
}

/// What GitHub last said of one pull request.
#[derive(Debug, Default)]
pub(super) struct Described {
    pub(super) pull_request: Option<PullRequest>,
    /// The branch it was opened from,
    pub(super) branch: Option<String>,
    /// and the repository that is in.
    pub(super) head: Option<GitHubRepoKey>,
    pub(super) finished_at_unix_ms: Option<u64>,
    /// When it was read alone, which can be long ago while GitHub is failing.
    pub(super) looked_up_at_unix_ms: Option<u64>,
    /// Why GitHub could not be asked just now. Without a reason, having no
    /// `pull_request` means that GitHub shows none, which it also says of a
    /// repository that was deleted or that this account can't see.
    pub(super) error: Option<String>,
}

impl From<&crate::github::PullRequest> for Described {
    fn from(found: &crate::github::PullRequest) -> Self {
        Self {
            pull_request: Some(found.to_work(false)),
            branch: Some(found.head_ref_name.clone()),
            head: found.head_repository_key(),
            finished_at_unix_ms: finished_at(found),
            looked_up_at_unix_ms: None,
            error: None,
        }
    }
}

impl Described {
    /// Whether this answer about the pull request alone is newer than what the
    /// board lists for it, read at `listed_at` as `read` says.
    pub(super) fn is_newer_than(
        &self,
        listed: &crate::github::PullRequest,
        read: Option<Read>,
        listed_at: Option<u64>,
    ) -> bool {
        self.pull_request.as_ref().is_some_and(|found| {
            is_newer_than_listed(found, self.looked_up_at_unix_ms, listed, read, listed_at)
        })
    }
}

/// Which pull request GitHub said heads a branch, if any, or that it gave no
/// answer the last `failures` times.
#[derive(Debug, Clone)]
struct BranchLookup {
    number: Option<u64>,
    checked: Instant,
    failures: u32,
}

/// When in a pass lists are sent: with what is known before Git is asked
/// about worktrees, or with its answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Publish {
    BeforeGit,
    Settled,
}

struct Watched {
    watchers: BTreeMap<ClientId, Weak<DeliveryQueue>>,
    source: Source,
    facts: Option<(u64, Option<Arc<Facts>>)>,
    files: BTreeMap<PathBuf, Cursor>,
    /// How far cagents' own record of the conversation has been read, for a
    /// conversation whose transcript files are not.
    items: Items,
    references: BTreeMap<Reference, Aggregate>,
    /// Absolute directories files were edited in, with when they last were
    /// and whether only subagents edited there.
    edited: BTreeMap<PathBuf, Edit>,
    /// The edits saved of it, once they have been read.
    saved: Option<saved::Edits>,
    /// What was saved of the agents it started, once that has been.
    team: Option<team::Team>,
    sequence: u64,
    coverage: TranscriptCoverage,
    caught_up: bool,
    revision: u64,
    sent: Option<ConversationPullRequests>,
    unwatched_since: Option<Instant>,
    /// The provider's conversation ID `source` was located for, so finding
    /// the transcript, a search for Codex, happens once per conversation ID.
    located_id: Option<String>,
    /// Searching for a Codex rollout walks its dated directories, so a
    /// search that found nothing is not repeated before this, unless the
    /// conversation's input or activity changes first.
    search_after: Option<Instant>,
    searches_missed: u32,
    input: InputRead,
}

#[derive(Default)]
struct InputRead {
    read: Option<Instant>,
    due: Option<Instant>,
}

impl InputRead {
    fn changed(&mut self, now: Instant) {
        sooner(&mut self.due, self.read.map_or(now, |read| read + TICK));
    }

    fn complete(&mut self, again: Option<Duration>) {
        let now = Instant::now();
        self.read = Some(now);
        self.due = again.map(|delay| now + delay);
    }
}

fn sooner(next: &mut Option<Instant>, at: Instant) {
    *next = Some(next.map_or(at, |pending| pending.min(at)));
}

#[derive(Debug, Default, PartialEq, Eq)]
struct NextPass {
    deadline: Option<Instant>,
    reset: Option<u64>,
}

impl NextPass {
    fn due(&self) -> bool {
        self.deadline.is_some_and(|at| Instant::now() >= at)
            || self.reset.is_some_and(super::pause_over)
    }

    fn wait_for(&self) -> Option<Duration> {
        self.deadline
            .map(|at| at.saturating_duration_since(Instant::now()))
            .into_iter()
            .chain(self.reset.map(|until| {
                super::pause_ends(until)
                    .saturating_duration_since(Instant::now())
                    .min(super::PAUSED_WAKE)
            }))
            .min()
    }

    /// Waits until this is due or `signal` has changed since `observed`.
    /// A monotonic wait sleeps through suspend, so the wall clock is checked
    /// during a quota pause without running another pass.
    fn wait(&self, signal: &Signal, observed: u64) {
        while signal.observe() == Some(observed) && !self.due() {
            signal.wait_for_change(observed, self.wait_for());
        }
    }
}

/// Where a pass found the conversation's transcript.
enum Location {
    /// As before, or not looked for this pass.
    Unchanged,
    Found(String, Source),
    /// A search found no transcript for the conversation's ID yet.
    Missed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Source {
    /// Not located yet: the conversation may not have reported its ID.
    Pending,
    Located(Located),
    /// No transcript file is read; cagents' own record of the conversation
    /// is, whatever its provider calls the conversation, from before it
    /// names it.
    Recorded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Located {
    format: Format,
    directory: PathBuf,
    transcript: PathBuf,
    /// The files Codex left behind each time the person went back to an
    /// earlier message, oldest first, and how much of each still counts.
    earlier: Vec<(PathBuf, u64)>,
    /// Some of what came before `transcript` is not in `earlier`.
    lacks_earlier: bool,
    /// Where Claude Code keeps this conversation's subagent transcripts.
    subagents: Option<PathBuf>,
}

impl Located {
    fn codex(directory: PathBuf, transcript: PathBuf) -> Self {
        let (mut earlier, missing) =
            crate::chat::protocol::codex::rollout::earlier_of_thread(&transcript);
        // As far back as the first read of one file would go.
        let newest = std::fs::metadata(&transcript).map_or(0, |metadata| metadata.len());
        let mut left = FIRST_READ.saturating_sub(newest);
        let near = earlier
            .iter()
            .take_while(|(_, bytes)| {
                let reached = left > 0;
                left = left.saturating_sub(*bytes);
                reached
            })
            .count();
        let lacks_earlier = missing || near < earlier.len();
        earlier.truncate(near);
        earlier.reverse();
        Self {
            format: Format::Codex,
            directory,
            transcript,
            earlier,
            lacks_earlier,
            subagents: None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Edit {
    by_subagent: bool,
    seen: u64,
    /// How deep the root of the worktree it was made in lies, once known.
    /// Without that worktree its directory lies in the one around it, which
    /// the edit wasn't made in.
    depth: Option<usize>,
}

#[derive(Debug, Clone, Copy)]
struct Aggregate {
    relation: Relation,
    /// Only agents of its did that: its subagents, or ones it started.
    by_subagent: bool,
    seen: u64,
}

impl Aggregate {
    /// Counts what `other` says of the same thing. Whose it is goes with the
    /// strongest relation, and is the conversation's own if it did as much.
    fn add(&mut self, other: Self) {
        (self.relation, self.by_subagent) =
            (self.relation, self.by_subagent).min((other.relation, other.by_subagent));
        self.seen = self.seen.max(other.seen);
    }
}

/// The most that [`Aggregate::seen`] is of what its agents did, which ranks
/// below what was saved of its own,
const TEAM_SEEN: u64 = team::TARGETS as u64;
/// and the most it is of that, which ranks below anything read since.
const SAVED_SEEN: u64 = TEAM_SEEN + REFERENCES as u64;

struct Cursor {
    identity: (u64, u64),
    offset: u64,
    partial: Vec<u8>,
    /// Skipping the rest of a line that started before the first read, or
    /// that grew longer than a line may be.
    skipping: bool,
    reader: Reader,
    truncated: bool,
}

impl Watched {
    fn stop_watching(&mut self, now: Instant) {
        if self.watchers.is_empty() {
            self.sent = None;
            self.unwatched_since.get_or_insert(now);
        }
    }

    fn unwatched_until(&self) -> Option<Instant> {
        self.unwatched_since.map(|since| since + KEPT_UNWATCHED)
    }

    fn new() -> Self {
        Self {
            watchers: BTreeMap::new(),
            source: Source::Pending,
            facts: None,
            files: BTreeMap::new(),
            items: Items::default(),
            references: BTreeMap::new(),
            edited: BTreeMap::new(),
            saved: None,
            team: None,
            sequence: SAVED_SEEN,
            coverage: TranscriptCoverage::Pending,
            caught_up: false,
            revision: 0,
            sent: None,
            unwatched_since: None,
            located_id: None,
            search_after: None,
            searches_missed: 0,
            input: InputRead::default(),
        }
    }

    /// The branches it was saved to have edited.
    fn saved_edits(&self) -> impl Iterator<Item = (&Reference, &Aggregate)> {
        self.saved.iter().flat_map(saved::Edits::references)
    }

    /// What the agents it started were saved to have worked on.
    fn team_work<'a>(
        &'a self,
        facts: &'a Facts,
    ) -> impl Iterator<Item = (&'a Reference, &'a Aggregate)> {
        self.team.iter().flat_map(|team| team.references(facts))
    }

    /// Everything its transcript and its saved edits point at.
    fn named(&self) -> impl Iterator<Item = (&Reference, &Aggregate)> {
        self.references.iter().chain(self.saved_edits())
    }

    /// Whether `list` says more than that Git has yet to answer again. What
    /// Git said of a worktree lapses with each edit and commit, and a list
    /// sent without it would only have rows lose it and get it back.
    fn worth_sending_before_git(&self, list: &ConversationPullRequests) -> bool {
        let Some(sent) = &self.sent else {
            return true;
        };
        let listed = sent
            .pull_requests
            .iter()
            .map(|row| (&row.repository, row.number))
            .collect::<HashSet<_>>();
        list.transcript != sent.transcript
            || list
                .pull_requests
                .iter()
                .any(|row| !listed.contains(&(&row.repository, row.number)))
    }

    fn take_list(&mut self, list: &ConversationPullRequests) -> bool {
        let mut comparable = list.clone();
        comparable.generated_at_unix_ms = 0;
        if self.sent.as_ref() == Some(&comparable) {
            return false;
        }
        self.sent = Some(comparable);
        self.revision += 1;
        true
    }

    fn send_list(
        &mut self,
        conversation: TerminalId,
        list: &ConversationPullRequests,
        proof: &Arc<HostSessionProof>,
        joining: Option<ClientId>,
    ) {
        let revision = self.revision;
        self.watchers.retain(|client, delivery| {
            Some(*client) == joining
                || delivery.upgrade().is_some_and(|delivery| {
                    delivery
                        .push(Outbound::broadcast(
                            proof,
                            ServerMessage::ConversationPullRequests {
                                conversation,
                                revision,
                                pull_requests: Box::new(list.clone()),
                            },
                        ))
                        .is_ok()
                })
        });
    }

    /// Records what a read found. A command run on "the current branch" is
    /// pinned to the branch checked out now, so a later switch does not move
    /// it to another branch's pull request. A number or branch named in
    /// another repository's checkout is that repository's, and nothing to list
    /// when the board doesn't know which that is.
    ///
    /// Work read only later is left out where `places` can't say that this is
    /// the branch it was done on.
    fn apply(&mut self, scanned: Scanned, facts: Option<&Facts>, places: &Places) {
        for mut found in scanned.found {
            let Some(facts) = facts else {
                self.record(found);
                continue;
            };
            let Some(directory) = found.place(&facts.directory) else {
                self.record(found);
                continue;
            };
            let place = places.0.get(&directory);
            if !matches!(found.signal.reference, Reference::CurrentBranch { .. }) {
                match place.and_then(|place| place.elsewhere.as_ref()) {
                    None => self.record(found),
                    Some(Some(repository)) => {
                        found.signal.reference = in_repository(found.signal.reference, repository);
                        self.record(found);
                    }
                    Some(None) => {}
                }
                continue;
            }
            let directory = match place {
                Some(Place {
                    directory: None, ..
                }) => continue,
                Some(Place {
                    directory: Some(directory),
                    ..
                }) => directory.clone(),
                None => directory,
            };
            let worktree = facts
                .project
                .as_ref()
                .and_then(|project| project.worktree(&directory));
            found.signal.reference = match worktree.and_then(|worktree| worktree.branch.clone()) {
                Some(name) => Reference::Branch {
                    repository: None,
                    name,
                },
                None => Reference::CurrentBranch {
                    directory: Some(directory.to_string_lossy().into_owned()),
                },
            };
            if found.signal.relation == Relation::Edited {
                let depth = worktree.map(|worktree| worktree.path.components().count());
                self.edited_in(directory, found.by_subagent, depth);
            }
            if place.is_some_and(|place| place.switched_since(&found)) {
                continue;
            }
            self.record(found);
        }
        self.coverage = scanned.coverage;
        self.caught_up = scanned.caught_up;
    }

    /// Pins each edit made on a branch to the pull request the branch heads
    /// while the edit is still that pull request's work, so the edit stays
    /// with it after it merges and its worktree is removed or moves on. An
    /// edit not yet pinned is judged by the branch as it is now.
    fn pin_edits(
        &mut self,
        facts: Option<&Facts>,
        observed: &BTreeMap<PullRequestKeyOrd, Observed>,
        branches: &BTreeMap<(RepoKeyOrd, String), BranchLookup>,
    ) {
        let Some((facts, project)) = facts.and_then(|facts| Some((facts, facts.project.as_ref()?)))
        else {
            return;
        };
        let pinned = self
            .references
            .iter()
            .filter_map(|(reference, aggregate)| {
                let Reference::Branch {
                    repository: None,
                    name,
                } = reference
                else {
                    return None;
                };
                if aggregate.relation != Relation::Edited {
                    return None;
                }
                let Resolved::Key(key) = resolve(reference, facts, branches) else {
                    return None;
                };
                (project.edits_belong_to(&key, name, observed) == Some(true))
                    .then(|| (reference.clone(), key))
            })
            .collect::<Vec<_>>();
        for (reference, key) in pinned {
            let Some(edit) = self.references.remove(&reference) else {
                continue;
            };
            self.references
                .entry(Reference::PullRequest(key))
                .or_insert(edit)
                .add(edit);
        }
    }

    fn edited_in(&mut self, directory: PathBuf, by_subagent: bool, depth: Option<usize>) {
        self.sequence += 1;
        let seen = self.sequence;
        let entry = self.edited.entry(directory).or_insert(Edit {
            by_subagent,
            seen,
            depth,
        });
        entry.by_subagent &= by_subagent;
        entry.seen = seen;
        entry.depth = depth;
        if self.edited.len() > EDITED_DIRECTORIES {
            let oldest = self
                .edited
                .iter()
                .min_by_key(|(_, edit)| edit.seen)
                .map(|(directory, _)| directory.clone());
            if let Some(oldest) = oldest {
                self.edited.remove(&oldest);
            }
        }
    }

    fn record(&mut self, found: transcript::Found) {
        self.sequence += 1;
        let signal = Aggregate {
            relation: found.signal.relation,
            by_subagent: found.by_subagent,
            seen: self.sequence,
        };
        self.references
            .entry(found.signal.reference)
            .or_insert(signal)
            .add(signal);
        if self.references.len() > REFERENCES {
            // The oldest mention goes, then the oldest of anything.
            let oldest = self
                .references
                .iter()
                .min_by_key(|(_, aggregate)| (aggregate.relation.worked_on(), aggregate.seen))
                .map(|(reference, _)| reference.clone());
            if let Some(oldest) = oldest {
                self.references.remove(&oldest);
            }
        }
    }
}

/// What resolving a conversation's references needs from the board, copied
/// out so neither lock is held while reading files or asking GitHub.
struct Facts {
    directory: PathBuf,
    project: Option<ProjectFacts>,
    project_known: bool,
}

impl Facts {
    /// Where work was done: in `directory` from the conversation's own.
    fn directory_of(&self, directory: Option<&str>) -> PathBuf {
        directory.map_or_else(
            || self.directory.clone(),
            |directory| normalize(&self.directory.join(directory)),
        )
    }
}

/// How the directories stand that newly read work was done in, where only that
/// says what it was done on. Read before any lock is taken.
#[derive(Default)]
struct Places(HashMap<PathBuf, Place>);

struct Place {
    /// The directory without symlinks, as the board names worktrees. `None`
    /// once it was removed: what held it, such as the checkout around a
    /// worktree, is not where the work was done.
    directory: Option<PathBuf>,
    /// Since when its branch is checked out, where that can be told.
    since_unix_ms: Option<u64>,
    /// Set in the checkout of another project than the conversation's, to that
    /// project's repository when it is known.
    elsewhere: Option<Option<RepoKeyOrd>>,
}

impl Places {
    /// `repository` tells which one a project is of by its common Git
    /// directory.
    fn of(
        found: &[transcript::Found],
        facts: &Facts,
        repository: impl Fn(&Path) -> Option<RepoKeyOrd>,
    ) -> Self {
        let mut places = HashMap::new();
        for directory in found
            .iter()
            .filter_map(|found| found.place(&facts.directory))
        {
            places
                .entry(directory)
                .or_insert_with_key(|directory| Place::at(directory, facts, &repository));
        }
        Self(places)
    }
}

/// `reference`, a number or branch, as `repository`'s.
fn in_repository(reference: Reference, repository: &RepoKeyOrd) -> Reference {
    match reference {
        Reference::Number(number) => Reference::PullRequest(PullRequestKeyOrd {
            repository: repository.clone(),
            number,
        }),
        Reference::Branch { name, .. } => Reference::Branch {
            repository: Some(repository.clone()),
            name,
        },
        other => other,
    }
}

impl Place {
    fn at(
        directory: &Path,
        facts: &Facts,
        repository: impl Fn(&Path) -> Option<RepoKeyOrd>,
    ) -> Self {
        let held = directory
            .ancestors()
            .find(|held| held.is_dir())
            .unwrap_or(directory);
        let exists = held == directory;
        let held = std::fs::canonicalize(held).unwrap_or_else(|_| held.to_owned());
        let git = held
            .ancestors()
            .find_map(crate::project_location::git_directories);
        Self {
            since_unix_ms: git
                .as_ref()
                .and_then(|git| std::fs::metadata(git.private.join("HEAD")).ok())
                .as_ref()
                .and_then(crate::host::file_revision::modified_unix_ms),
            elsewhere: git
                .zip(facts.project.as_ref())
                .filter(|(git, project)| git.common != project.git_directory)
                .map(|(git, _)| repository(&git.common)),
            directory: exists.then_some(held),
        }
    }

    /// Whether its branch was checked out only after `found` was done, so that
    /// says nothing about the branch it was done on.
    fn switched_since(&self, found: &transcript::Found) -> bool {
        /// A command may switch branches itself before the work it is known
        /// for, and when each was done is known only roughly.
        const COMMAND_RUNS_MS: u64 = 2 * 60 * 1000;
        let Some(since) = self.since_unix_ms else {
            return false;
        };
        let slack = if found.signal.relation == Relation::Edited {
            0
        } else {
            COMMAND_RUNS_MS
        };
        found
            .origin
            .at_unix_ms
            .is_some_and(|at| since > at.saturating_add(slack))
    }
}

#[derive(Clone)]
struct ProjectFacts {
    id: ProjectId,
    /// Its common Git directory.
    git_directory: PathBuf,
    snapshot: Option<Arc<forge::Snapshot>>,
    local: Option<Arc<super::scan::Local>>,
    not_github: bool,
    forge_error: Option<String>,
    /// When the board last listed the project's pull requests.
    synced_at_unix_ms: Option<u64>,
}

impl ProjectFacts {
    fn of(git_directory: PathBuf, tracked: &super::Tracked) -> Self {
        Self {
            id: tracked.id,
            git_directory,
            snapshot: tracked.snapshot.clone(),
            local: tracked.local.clone(),
            not_github: matches!(tracked.forge, crate::work::Forge::NotGitHub),
            forge_error: match &tracked.forge {
                crate::work::Forge::Unavailable { reason } => Some(reason.clone()),
                crate::work::Forge::Synced { error, .. } => error.clone(),
                crate::work::Forge::Pending | crate::work::Forge::NotGitHub => None,
            },
            synced_at_unix_ms: match &tracked.forge {
                crate::work::Forge::Synced { at_unix_ms, .. } => Some(*at_unix_ms),
                _ => None,
            },
        }
    }

    fn repository(&self) -> Option<&GitHubRepoKey> {
        self.snapshot
            .as_deref()
            .map(|snapshot| &snapshot.repository)
    }

    /// Whether one of the project's worktrees has `branch` checked out.
    fn has_branch(&self, branch: &str) -> bool {
        self.local.as_deref().is_some_and(|local| {
            local
                .worktrees
                .iter()
                .any(|worktree| worktree.branch.as_deref() == Some(branch))
        })
    }

    /// Whether edits made on `branch` now are work on its pull request
    /// `key`: it is open, or a worktree still has `branch` at its head
    /// commit, or at one that is the pull request's own work though GitHub's
    /// head has since moved past it. A branch name reused after its pull
    /// request merged or closed is new work, not an edit of that pull
    /// request. `None` until GitHub has described the pull request.
    fn edits_belong_to(
        &self,
        key: &PullRequestKeyOrd,
        branch: &str,
        observed: &BTreeMap<PullRequestKeyOrd, Observed>,
    ) -> Option<bool> {
        let (open, head, finished_at) = match newest(Some(self), key, observed)? {
            Newest::Listed(found) => (
                found.state.0 == "OPEN",
                found.head_ref_oid.as_str(),
                finished_at(found),
            ),
            Newest::Observed(observation, found) => (
                found.state == crate::work::PullRequestState::Open,
                found.head_oid.as_str(),
                observation.finished_at_unix_ms,
            ),
        };
        Some(
            open || self.local.as_deref().is_some_and(|local| {
                local.worktrees.iter().any(|worktree| {
                    worktree.branch.as_deref() == Some(branch)
                        && worktree.head.as_ref().is_some_and(|found| {
                            found.oid == head
                                || Self::left_behind(local, worktree, found, head, finished_at)
                        })
                })
            }),
        )
    }

    /// Whether `worktree`, at `found` on the branch of a finished pull
    /// request whose head is `head`, holds that pull request's work which
    /// GitHub's head has moved past: the default branch merged into it there
    /// before it landed, or a rebase pushed from elsewhere. Its commits must
    /// be its own, beyond the default branch, so a name made again from the
    /// default branch is new work; and either the pull request's head
    /// contains them, or they were all made before it finished, which no
    /// commit on a reused name can be.
    fn left_behind(
        local: &super::scan::Local,
        worktree: &super::scan::Worktree,
        found: &crate::work::Head,
        head: &str,
        finished_at_unix_ms: Option<u64>,
    ) -> bool {
        worktree
            .comparison
            .as_ref()
            .is_some_and(|comparison| comparison.ahead > 0)
            && (local
                .ancestry
                .get(&(found.oid.clone(), head.to_owned()))
                .copied()
                .unwrap_or(false)
                || found
                    .committed_at_unix_ms
                    .zip(finished_at_unix_ms)
                    .is_some_and(|(committed, finished)| committed < finished))
    }

    /// The worktree containing `directory`, the deepest when they nest.
    fn worktree(&self, directory: &Path) -> Option<&super::scan::Worktree> {
        self.local
            .as_deref()?
            .worktrees
            .iter()
            .filter(|worktree| directory.starts_with(&worktree.path))
            .max_by_key(|worktree| worktree.path.components().count())
    }

    /// Whether the board's listing is what keeps `key` current. While the
    /// listing cannot be read, an open pull request it last held may since
    /// have changed, so it is asked about itself; a finished one waits.
    fn keeps_current(&self, key: &PullRequestKeyOrd) -> bool {
        self.listed(key)
            .is_some_and(|found| self.forge_error.is_none() || found.state.0 != "OPEN")
    }

    fn listed(&self, key: &PullRequestKeyOrd) -> Option<&crate::github::PullRequest> {
        let snapshot = self.snapshot.as_deref()?;
        if RepoKeyOrd::from(&snapshot.repository) != key.repository {
            return None;
        }
        snapshot
            .pull_requests
            .iter()
            .chain(snapshot.others.values())
            .find(|pull_request| pull_request.number == key.number)
    }
}

/// The most recent read of a pull request.
enum Newest<'a> {
    /// The board's listing.
    Listed(&'a crate::github::PullRequest),
    /// A lookup of the pull request itself.
    Observed(&'a Observed, &'a PullRequest),
}

/// Whether `found`, which a lookup of the pull request itself read at
/// `looked_up_at`, is newer than what the board lists for it, read at
/// `listed_at` as `read` says. The later `updatedAt` is newer, whichever was
/// read last, since the listing may be shared or lag; checks move without it,
/// so of equal ones the later read is.
fn is_newer_than_listed(
    found: &PullRequest,
    looked_up_at: Option<u64>,
    listed: &crate::github::PullRequest,
    read: Option<Read>,
    listed_at: Option<u64>,
) -> bool {
    let updated = |at: &str| at.parse::<jiff::Timestamp>().ok();
    let other_account = read
        .zip(found.read)
        .is_some_and(|(read, found)| read.reader != found.reader);
    if other_account {
        // What another account saw says nothing of this one's, so the
        // account in use now is the one to show.
        looked_up_at > listed_at
    } else {
        (updated(&found.updated_at), looked_up_at) > (updated(&listed.updated_at), listed_at)
    }
}

/// The newer of what the board lists for `key` and what a lookup found.
fn newest<'a>(
    project: Option<&'a ProjectFacts>,
    key: &PullRequestKeyOrd,
    observed: &'a BTreeMap<PullRequestKeyOrd, Observed>,
) -> Option<Newest<'a>> {
    let listed = project.and_then(|project| Some((project, project.listed(key)?)));
    let observation = observed
        .get(key)
        // A listing that has it contradicts "missing", and what was read
        // before that answer may still be newer than the listing.
        .filter(|observation| listed.is_some() || !observation.missing)
        .and_then(|observation| Some((observation, observation.pull_request.as_ref()?)));
    match (listed, observation) {
        (Some((project, listed)), Some((observation, found))) => {
            let read = project
                .snapshot
                .as_deref()
                .and_then(|snapshot| snapshot.read_of(listed));
            let listed_at = read.map(|read| read.at_unix_ms);
            let listed_at = listed_at.or(project.synced_at_unix_ms);
            let looked_up_at = observation.observed_at_unix_ms;
            let newer = is_newer_than_listed(found, looked_up_at, listed, read, listed_at);
            Some(if newer {
                Newest::Observed(observation, found)
            } else {
                Newest::Listed(listed)
            })
        }
        (Some((_, listed)), None) => Some(Newest::Listed(listed)),
        (None, Some((observation, found))) => Some(Newest::Observed(observation, found)),
        (None, None) => None,
    }
}

pub(super) fn checkout_facts_changed(
    before: Option<&super::scan::Local>,
    after: &super::scan::Local,
) -> bool {
    before.is_none_or(|before| {
        before.worktrees.len() != after.worktrees.len()
            || before
                .worktrees
                .iter()
                .zip(&after.worktrees)
                .any(|(before, after)| {
                    before.path != after.path
                        || before.branch != after.branch
                        || before.head != after.head
                        || before.dirty != after.dirty
                        // Whether a merged pull request's branch was left
                        // behind reads these.
                        || before.comparison.as_ref().map(|c| c.ahead)
                            != after.comparison.as_ref().map(|c| c.ahead)
                })
            || before.ancestry != after.ancestry
    })
}

/// A reference turned into a pull request, or what must be asked to do so.
enum Resolved {
    Key(PullRequestKeyOrd),
    /// The pull request heading `branch` is not known yet.
    Branch {
        base: GitHubRepoKey,
        head: GitHubRepoKey,
        branch: String,
        /// When to ask, after GitHub last gave no answer.
        again: Option<Instant>,
    },
    Deferred(Instant),
    Nothing,
}

impl Handle {
    /// Tells the conversation loop about a chat the daemon now hosts. One
    /// whose record is read is followed from the next pass rather than after
    /// the loop's idle wait.
    pub(in crate::host) fn chat_added(&self, conversation: TerminalId, provider: Provider) {
        self.0
            .conversations
            .projection
            .fetch_add(1, Ordering::Release);
        if recorded_provider(provider) {
            self.input_changed(conversation);
        } else {
            self.conversation_identity_changed(conversation);
        }
    }

    pub(in crate::host) fn conversation_identity_changed(&self, conversation: TerminalId) {
        self.0.holders.wake(conversation);
        if self.0.conversations.watching.load(Ordering::Acquire) {
            self.input_changed(conversation);
        }
    }

    /// A conversation started or settled a turn, so what it did is read. One
    /// whose inspector is still looking for its transcript looks again:
    /// Claude writes it with the first prompt, and Codex after a resume.
    pub(in crate::host) fn activity_changed(&self, conversation: TerminalId) {
        self.0.holders.wake(conversation);
        self.0.send_back.signal.notify();
        let unlocated = self
            .0
            .conversations
            .unlocated
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&conversation);
        if unlocated {
            self.input_changed(conversation);
        }
    }

    /// What is known of `sessions` beside what their providers report changed,
    /// so the board and who holds its work are told again at once.
    pub(in crate::host) fn standings_changed(&self, sessions: &[TerminalId]) {
        for &session in sessions {
            self.0.holders.wake(session);
        }
        self.0.send_back.signal.notify();
        self.0.publisher.notify();
    }

    pub(in crate::host) fn input_changed(&self, conversation: TerminalId) {
        let conversations = &self.0.conversations;
        if conversations
            .inputs_changed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(conversation)
        {
            conversations.signal.notify();
        }
    }

    /// `key` was merged here, as `merged`, which every conversation
    /// that lists it now says.
    pub(super) fn conversation_pull_request_merged(
        &self,
        key: &PullRequestKeyOrd,
        merged: &crate::github::PullRequest,
        read: Option<Read>,
    ) {
        self.conversations()
            .observed
            .insert(key.clone(), observed_now(merged, now_unix_ms(), read));
        self.projection_changed();
    }

    /// Something has another holder than before, so what the agents of a
    /// watched conversation worked on is read again.
    pub(super) fn holders_changed(&self) {
        if self.0.conversations.watching.load(Ordering::Acquire) {
            self.0.conversations.signal.notify();
        }
    }

    pub(super) fn projection_changed(&self) {
        self.0
            .conversations
            .projection
            .fetch_add(1, Ordering::Release);
        if self.0.conversations.watching.load(Ordering::Acquire) {
            self.0.conversations.signal.notify();
        }
    }

    fn conversations(&self) -> MutexGuard<'_, State> {
        self.0
            .conversations
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// Subscribes `client` to one conversation's pull requests and returns
    /// them as of the revision it starts from.
    pub(in crate::host) fn watch_conversation(
        &self,
        host: &SharedHost,
        client: ClientId,
        conversation: TerminalId,
        delivery: Weak<DeliveryQueue>,
    ) -> Result<(u64, ConversationPullRequests), ProtocolError> {
        let proof = if host.chat_presentation().contains(conversation)
            || ended_run(host, conversation).is_some()
        {
            host.proof_arc()
        } else {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            if !state.chats.contains_key(&conversation) {
                // A reservation can precede registration in `chats`.
                if state.chat_spawning.contains_key(&conversation) {
                    return Err(ProtocolError::new(
                        ProtocolErrorCode::TerminalUnavailable,
                        "The conversation is temporarily unavailable",
                        true,
                    ));
                }
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "No such conversation",
                    false,
                ));
            }
            state.proof_handle()
        };
        let projection = self.0.conversations.projection.load(Ordering::Acquire);
        let facts = self.facts(host, conversation, true).map(Arc::new);
        let mut state = self.conversations();
        // A connection watches one conversation at a time.
        let now = Instant::now();
        for (&id, watched) in &mut state.watched {
            if id != conversation && watched.watchers.remove(&client).is_some() {
                watched.stop_watching(now);
            }
        }
        let forge_error = state.reported_error();
        let State {
            watched,
            observed,
            branches,
            measured,
            heads,
            ..
        } = &mut *state;
        let watched = watched.entry(conversation).or_insert_with(Watched::new);
        watched.watchers.insert(client, delivery);
        watched.unwatched_since = None;
        watched.pin_edits(facts.as_deref(), observed, branches);
        let list = assemble(
            watched,
            facts.as_deref(),
            observed,
            branches,
            forge_error.clone(),
            measured,
            heads,
        );
        if watched.take_list(&list) {
            watched.send_list(conversation, &list, &proof, Some(client));
        }
        let revision = watched.revision;
        watched.facts = Some((projection, facts));
        self.0.conversations.watching.store(true, Ordering::Release);
        drop(state);
        self.input_changed(conversation);
        Ok((revision, list))
    }

    pub(in crate::host) fn unwatch_conversation(&self, client: ClientId) {
        let mut state = self.conversations();
        for watched in state.watched.values_mut() {
            if watched.watchers.remove(&client).is_some() {
                watched.stop_watching(Instant::now());
                self.0.conversations.signal.notify();
                break;
            }
        }
    }

    pub(super) fn conversation_loop(&self) {
        let owner = Arc::downgrade(&self.0);
        let mut files = files::Watches::new(move || {
            if let Some(inner) = owner.upgrade() {
                inner.conversations.signal.notify();
            }
        });
        let signal = &self.0.conversations.signal;
        while let Some(observed) = signal.observe() {
            let Some(host) = self.0.host.upgrade() else {
                break;
            };
            let next = super::super::service::attempt("Conversation pull requests", || {
                Ok(self.conversation_pass(&host, &mut files))
            })
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "conversation pull requests are temporarily unavailable");
                NextPass {
                    deadline: Some(Instant::now() + TICK),
                    reset: None,
                }
            });
            drop(host);
            next.wait(signal, observed);
        }
    }

    /// Asks GitHub about what the watched conversations name, on a thread
    /// of its own: one slow answer would otherwise hold up every transcript
    /// read and list behind it, including pull requests that need no answer.
    pub(super) fn lookup_loop(&self) {
        let signal = &self.0.conversations.lookups;
        while let Some(observed) = signal.observe() {
            let (next, asked) =
                super::super::service::attempt("Conversation pull request lookups", || {
                    Ok(self.lookup_pass(&GitHubService::system("gh")))
                })
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "conversation pull request lookups are temporarily unavailable");
                    let next = NextPass {
                        deadline: Some(Instant::now() + TICK),
                        reset: None,
                    };
                    (next, true)
                });
            if asked {
                // The answers wake the transcript thread, which wakes this
                // one. The next few reads still wait their turn.
                signal.pause_until(Instant::now() + TICK);
            }
            next.wait(signal, observed);
        }
    }

    /// Reads changed records and watched transcripts, then publishes any
    /// changed lists. Only watches, retention and incomplete record reads
    /// can need another pass without input.
    fn conversation_pass(&self, host: &SharedHost, files: &mut files::Watches) -> NextPass {
        let mut dirty = std::mem::take(
            &mut *self
                .0
                .conversations
                .inputs_changed
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
        dirty.extend(files.drain());
        // A recorded conversation is followed from startup even when no
        // window shows it, but its SQLite store is read only after a change.
        let followed = host
            .chat_presentation()
            .ids_matching_provider(recorded_provider);
        let (conversations, read, was_watching) = {
            let mut state = self.conversations();
            let now = Instant::now();
            state.watched.retain(|conversation, watched| {
                watched
                    .watchers
                    .retain(|_, delivery| delivery.strong_count() > 0);
                if watched.watchers.is_empty() {
                    watched.stop_watching(now);
                    let kept = watched.unwatched_until().is_some_and(|until| now < until);
                    if !kept {
                        watched.facts = None;
                    }
                    kept || followed.contains(conversation)
                } else {
                    watched.unwatched_since = None;
                    true
                }
            });
            for conversation in &followed {
                state
                    .watched
                    .entry(*conversation)
                    .or_insert_with(Watched::new);
            }
            let conversations = state
                .watched
                .iter()
                .filter(|(_, watched)| !watched.watchers.is_empty())
                .map(|(conversation, _)| *conversation)
                .collect::<Vec<_>>();
            let was_watching = self
                .0
                .conversations
                .watching
                .swap(!conversations.is_empty(), Ordering::AcqRel);
            let read = state
                .watched
                .iter_mut()
                .filter_map(|(id, watched)| {
                    let followed = followed.contains(id);
                    if !followed && watched.watchers.is_empty() {
                        return None;
                    }
                    if dirty.contains(id) {
                        watched.input.changed(now);
                        // What changed may be what a missed search lacked,
                        // and may still be on its way: Claude writes the
                        // transcript after taking the turn's prompt. Look
                        // now, and soon after.
                        watched.search_after = None;
                        watched.searches_missed = 0;
                    }
                    let due = |at: Option<Instant>| at.is_some_and(|at| at <= now);
                    (due(watched.input.due)
                        || due(watched.search_after)
                        || (followed && watched.source == Source::Pending))
                        .then_some(*id)
                })
                .collect::<Vec<_>>();
            (conversations, read, was_watching)
        };
        files.retain(|id| conversations.contains(&id) && !followed.contains(&id));
        let mut facts = conversations
            .iter()
            .map(|id| (*id, self.watched_facts(host, *id)))
            .collect::<BTreeMap<_, _>>();
        if was_watching || !conversations.is_empty() {
            // A live inspector keeps only its own project at the watched
            // forge cadence, even when its cached facts do not need reading.
            let projects = facts
                .values()
                .filter_map(|facts| Some(facts.as_ref()?.project.as_ref()?.id))
                .collect::<BTreeSet<_>>();
            for tracked in self.shared().projects.values_mut() {
                tracked.conversation_watched = projects.contains(&tracked.id);
            }
        }
        for conversation in &read {
            let watched = conversations.contains(conversation);
            let (known, search_due) = self
                .conversations()
                .watched
                .get(conversation)
                .map(|watched| {
                    (
                        watched.located_id.clone(),
                        watched
                            .search_after
                            .is_none_or(|after| Instant::now() >= after),
                    )
                })
                .unwrap_or_default();
            let located = locate(host, *conversation, known.as_deref(), search_due);
            let (source, mut cursors, mut items) = {
                let mut state = self.conversations();
                let Some(watched) = state.watched.get_mut(conversation) else {
                    continue;
                };
                if search_due {
                    watched.search_after = None;
                }
                if matches!(located, Location::Missed) {
                    watched.searches_missed = watched.searches_missed.saturating_add(1);
                    watched.search_after =
                        Some(Instant::now() + search_backoff(watched.searches_missed));
                    // So activity during the rest of this pass is not lost.
                    if !watched.watchers.is_empty() {
                        self.0
                            .conversations
                            .unlocated
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(*conversation);
                    }
                }
                if let Location::Found(id, source) = located {
                    watched.searches_missed = 0;
                    watched.search_after = None;
                    watched.located_id = Some(id);
                    if watched.source != source {
                        // A new conversation ID, after `/clear` or a resume,
                        // is a new transcript.
                        watched.source = source;
                        watched.files.clear();
                        watched.items = Items::default();
                        watched.references.clear();
                        watched.edited.clear();
                        watched.saved = None;
                        watched.caught_up = false;
                    }
                }
                (
                    watched.source.clone(),
                    std::mem::take(&mut watched.files),
                    std::mem::take(&mut watched.items),
                )
            };
            // Watching and unwatching take the same lock, so the files and
            // the record are read without it. Only this thread moves the
            // cursors.
            let (scanned, again) = match &source {
                Source::Recorded => {
                    let (scanned, read) = recorded(host, *conversation, &mut items);
                    self.save_recorded(host, *conversation, &scanned.found);
                    let retry = match read {
                        RecordRead::Complete => None,
                        RecordRead::More => Some(TICK),
                        // Followed conversations no one shows wait for their
                        // next write rather than retrying unattended.
                        RecordRead::Failed => watched.then_some(UNWATCHED_TRANSCRIPT),
                    };
                    (scanned, retry)
                }
                Source::Located(located) => {
                    let covered = files.cover(*conversation, located);
                    let scanned = scan(&source, &mut cursors);
                    let retry = match &scanned.coverage {
                        // More is already written: the newest work is at the
                        // end, so nothing waits between reads of a backlog.
                        TranscriptCoverage::Pending => Some(Duration::ZERO),
                        _ if !covered => Some(UNWATCHED_TRANSCRIPT),
                        _ => None,
                    };
                    (scanned, retry)
                }
                Source::Pending => {
                    let mut scanned = scan(&source, &mut cursors);
                    // One that ended writes no transcript any more, so what
                    // it did is not known rather than nothing.
                    if host
                        .chat_presentation()
                        .locate_info(*conversation)
                        .is_none()
                        && ended_run(host, *conversation).is_some()
                    {
                        scanned.coverage = TranscriptCoverage::Unavailable {
                            reason: "This chat's transcript could not be found.".into(),
                        };
                    }
                    (scanned, None)
                }
            };
            // Work on "the current branch" is pinned to the branch checked
            // out as it is read, and a number to the repository it was in.
            if !watched
                && scanned
                    .found
                    .iter()
                    .any(|found| found.place(Path::new("")).is_some())
            {
                facts.insert(
                    *conversation,
                    self.facts(host, *conversation, false).map(Arc::new),
                );
            }
            let facts = facts.get(conversation).and_then(Option::as_deref);
            let places = facts.map_or_else(Places::default, |facts| {
                Places::of(&scanned.found, facts, |git_directory| {
                    let shared = self.shared();
                    let snapshot = shared.projects.get(git_directory)?.snapshot.as_deref()?;
                    Some(RepoKeyOrd::from(&snapshot.repository))
                })
            });
            let mut state = self.conversations();
            if let Some(watched) = state.watched.get_mut(conversation)
                && watched.source == source
            {
                watched.files = cursors;
                watched.items = items;
                watched.input.complete(again);
                watched.apply(scanned, facts, &places);
            }
        }
        for conversation in &conversations {
            let facts = facts.get(conversation).and_then(Option::as_deref);
            self.read_saved_edits(host, *conversation, facts);
            self.read_team(host, *conversation, facts);
        }
        let unlocated = self
            .conversations()
            .watched
            .iter()
            .filter(|(_, watched)| !watched.watchers.is_empty() && watched.searches_missed > 0)
            .map(|(conversation, _)| *conversation)
            .collect();
        *self
            .0
            .conversations
            .unlocated
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = unlocated;
        let deadline = self.conversation_deadline(&followed);
        if conversations.is_empty() {
            self.conversations().prune_caches();
            return NextPass {
                deadline,
                reset: None,
            };
        }
        // What is known goes out without waiting for GitHub, whose answers
        // bring another pass, or for Git, whose answers follow in this one.
        self.0.conversations.lookups.notify();
        // Git is asked about what a conversation edited once it is all read.
        let read = {
            let state = self.conversations();
            let pending = |id: &TerminalId| {
                state
                    .watched
                    .get(id)
                    .is_some_and(|watched| watched.coverage == TranscriptCoverage::Pending)
            };
            conversations
                .iter()
                .copied()
                .filter(|id| !pending(id))
                .collect::<Vec<_>>()
        };
        let measures = self.due_measures(&read, &facts);
        let comparisons = self.due_comparisons(&read, &facts);
        if !measures.is_empty() || !comparisons.is_empty() {
            self.publish_lists(host, &conversations, &facts, Publish::BeforeGit);
        }
        let more_diffs = self.measure(measures);
        let more_bases = self.relate(comparisons);
        self.publish_lists(host, &conversations, &facts, Publish::Settled);
        self.conversations().prune_caches();
        let mut next = NextPass {
            deadline,
            reset: None,
        };
        if more_diffs || more_bases {
            sooner(&mut next.deadline, Instant::now() + TICK);
        }
        next
    }

    /// Reads, once, the edits saved of `conversation`, when it is known which
    /// conversation of which project it is.
    fn read_saved_edits(&self, host: &SharedHost, conversation: TerminalId, facts: Option<&Facts>) {
        let Some(project) = facts
            .and_then(|facts| facts.project.as_ref()?.git_directory.to_str())
            .map(|directory| super::holders::on_branch(directory, ""))
        else {
            return;
        };
        let Some(id) = self
            .conversations()
            .watched
            .get(&conversation)
            .filter(|watched| watched.saved.is_none())
            .and_then(|watched| watched.located_id.clone())
            .filter(|id| !id.is_empty())
        else {
            return;
        };
        let Some((provider, ..)) = locate_info(host, conversation) else {
            return;
        };
        let Some(touches) = self.store(|store| store.edits_on(provider, &id, &project)) else {
            return;
        };
        let edits = saved::Edits::of(touches, &project);
        if let Some(watched) = self.conversations().watched.get_mut(&conversation)
            && watched.located_id.as_deref() == Some(id.as_str())
        {
            watched.saved = Some(edits);
        }
    }

    /// Reads what was saved of the agents `conversation` started. It is read
    /// again only once something has another holder, which is so whenever one
    /// of them does more than go on with what it had.
    fn read_team(&self, host: &SharedHost, conversation: TerminalId, facts: Option<&Facts>) {
        if !self.0.holders.saved {
            return;
        }
        let revision = self.0.holders.revision();
        let project = facts.and_then(|facts| facts.project.as_ref()?.git_directory.to_str());
        let current = self
            .conversations()
            .watched
            .get(&conversation)
            .is_none_or(|watched| {
                watched
                    .team
                    .as_ref()
                    .is_some_and(|team| team.is_current(revision, project))
            });
        if current {
            return;
        }
        let agents = agent_execution::registry(host).and_then(|registry| {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            registry.lineages_below(registry.chat_lineage(conversation)?, team::AGENTS)
        });
        let agents = match agents {
            Ok(agents) => agents,
            Err(error) => {
                tracing::debug!(%error, "the agents a conversation started can't be read");
                return;
            }
        };
        let Some(made) = self.store(|store| store.made_by(&agents)) else {
            return;
        };
        let team = team::Team::of(made, project, revision);
        if let Some(watched) = self.conversations().watched.get_mut(&conversation) {
            watched.team = Some(team);
        }
    }

    /// Sends each watched conversation in `conversations` its list, when it
    /// changed since it was last sent.
    fn publish_lists(
        &self,
        host: &SharedHost,
        conversations: &[TerminalId],
        facts: &BTreeMap<TerminalId, Option<Arc<Facts>>>,
        publish: Publish,
    ) {
        let proof = host.proof_arc();
        let mut state = self.conversations();
        let forge_error = state.reported_error();
        let State {
            watched,
            observed,
            branches,
            measured,
            heads,
            ..
        } = &mut *state;
        for &conversation in conversations {
            let Some(watched) = watched
                .get_mut(&conversation)
                .filter(|watched| !watched.watchers.is_empty())
            else {
                continue;
            };
            let facts = facts.get(&conversation).and_then(Option::as_deref);
            watched.pin_edits(facts, observed, branches);
            let list = assemble(
                watched,
                facts,
                observed,
                branches,
                forge_error.clone(),
                measured,
                heads,
            );
            if publish == Publish::BeforeGit && !watched.worth_sending_before_git(&list) {
                continue;
            }
            if !watched.take_list(&list) {
                continue;
            }
            watched.send_list(conversation, &list, &proof, None);
            if watched.watchers.is_empty() {
                watched.stop_watching(Instant::now());
                self.0.conversations.signal.notify();
            }
        }
    }

    fn conversation_deadline(&self, followed: &BTreeSet<TerminalId>) -> Option<Instant> {
        self.conversations()
            .watched
            .iter()
            .filter_map(|(id, watched)| {
                let reads = followed.contains(id) || !watched.watchers.is_empty();
                let expires = (!reads || watched.facts.is_some())
                    .then(|| watched.unwatched_until())
                    .flatten();
                expires
                    .into_iter()
                    .chain(watched.search_after.filter(|_| reads))
                    .chain(watched.input.due.filter(|_| reads))
                    .min()
            })
            .min()
    }

    /// Project placement reads the workspace registry and Git metadata.
    /// A transcript tick can reuse that answer until Work publishes facts.
    fn watched_facts(&self, host: &SharedHost, conversation: TerminalId) -> Option<Arc<Facts>> {
        let projection = self.0.conversations.projection.load(Ordering::Acquire);
        if let Some((seen, facts)) = self
            .conversations()
            .watched
            .get(&conversation)
            .and_then(|watched| watched.facts.as_ref())
            && *seen == projection
        {
            return facts.clone();
        }
        let facts = self.facts(host, conversation, true).map(Arc::new);
        if let Some(watched) = self
            .conversations()
            .watched
            .get_mut(&conversation)
            .filter(|watched| !watched.watchers.is_empty())
        {
            watched.facts = Some((projection, facts.clone()));
        }
        facts
    }

    /// The board's facts for a conversation's directory. Watching a
    /// conversation counts as reading its own project, so `read` tracks it
    /// and keeps that project's forge poll at the watched cadence; other
    /// projects and the board's tickets are not read. A conversation nobody
    /// shows is not read that way: it takes what the board already knows of
    /// its project, if the board tracks it, and adds no forge poll.
    fn facts(&self, host: &SharedHost, conversation: TerminalId, read: bool) -> Option<Facts> {
        let directory = host
            .chat_presentation()
            .working_directory(conversation)
            .or_else(|| Some(ended_run(host, conversation)?.recipe.working_directory))?;
        let directory = std::fs::canonicalize(&directory).unwrap_or(directory);
        let mut common = None;
        let resolved = self.trackable_projects(read, || {
            let projects = super::open_projects(host)?;
            let project = Self::project_at(projects, &directory)?
                .filter(|project| project.kind == ProjectKind::Git);
            common = project
                .as_ref()
                .map(|project| crate::project_location::common_directory(&project.repository));
            Ok(project.into_iter().collect())
        });
        let project_known = resolved.is_ok();
        let project = resolved
            .ok()
            .zip(common)
            .and_then(|((selected, mut shared), common)| {
                let watching = shared.watching;
                let project = selected.into_iter().next()?;
                let tracked = shared
                    .projects
                    .get_mut(&project.repository)
                    .filter(|tracked| tracked.ordinal == project.ordinal)?;
                if read && tracked.read(watching) {
                    self.0.forge.notify();
                }
                Some(ProjectFacts::of(common, tracked))
            });
        Some(Facts {
            directory,
            project,
            project_known,
        })
    }

    /// The worktrees a watched conversation edited whose status changed since
    /// their uncommitted lines were last measured. The board's scan, which its
    /// file watcher drives, says when one did, so an unchanged worktree is
    /// never diffed again.
    fn due_measures(
        &self,
        conversations: &[TerminalId],
        facts: &BTreeMap<TerminalId, Option<Arc<Facts>>>,
    ) -> Vec<(PathBuf, Fingerprint)> {
        let state = self.conversations();
        let mut wanted = BTreeMap::new();
        for conversation in conversations {
            let (Some(watched), Some(Some(facts))) =
                (state.watched.get(conversation), facts.get(conversation))
            else {
                continue;
            };
            let Some(project) = facts
                .project
                .as_ref()
                .filter(|_| !watched.watchers.is_empty())
            else {
                continue;
            };
            for (worktree, _) in edited(watched, project) {
                wanted.insert(worktree.path.clone(), Fingerprint::of(worktree));
            }
        }
        wanted
            .into_iter()
            .filter(|(path, fingerprint)| {
                state
                    .measured
                    .get(path)
                    .is_none_or(|measured| measured.fingerprint != *fingerprint)
            })
            .collect()
    }

    /// Measures the uncommitted lines of a few of the `due` worktrees, and
    /// returns whether any is left for another pass.
    fn measure(&self, due: Vec<(PathBuf, Fingerprint)>) -> bool {
        let more = due.len() > MEASURES_PER_PASS;
        let git = crate::repository::RepositoryService::system("git");
        let census = super::census::Census::new(&git);
        for (path, fingerprint) in due.into_iter().take(MEASURES_PER_PASS) {
            let diff = match &fingerprint.dirty {
                // Until its status is read there is nothing to say.
                None => None,
                Some(dirty) if dirty.paths == 0 => Some(DiffStat::default()),
                Some(_) => census
                    .uncommitted_line_totals(&path, &self.0.cancellation)
                    .ok()
                    .map(|(additions, deletions)| DiffStat {
                        additions,
                        deletions,
                    }),
            };
            self.conversations()
                .measured
                .insert(path, Measured { fingerprint, diff });
        }
        more
    }

    /// What to ask Git of the commits here: whether each edited worktree
    /// whose branch heads no pull request builds on an open one the
    /// conversation named, as [`bases`] describes, and how the commit of each
    /// worktree listed with an open pull request compares with its head.
    /// Answers are kept by commit, so only a new commit on either side is
    /// asked about.
    fn due_comparisons(
        &self,
        conversations: &[TerminalId],
        facts: &BTreeMap<TerminalId, Option<Arc<Facts>>>,
    ) -> Vec<bases::Due> {
        let mut state = self.conversations();
        let state = &mut *state;
        let mut questions = Vec::new();
        for conversation in conversations {
            let (Some(watched), Some(Some(facts))) =
                (state.watched.get(conversation), facts.get(conversation))
            else {
                continue;
            };
            if watched.watchers.is_empty() {
                continue;
            }
            questions.extend(bases::questions(
                watched,
                facts,
                &state.observed,
                &state.branches,
            ));
        }
        state.heads.note_here(&questions);
        state.heads.due(&questions, Instant::now())
    }

    /// Asks Git a few of the `due` comparisons, and returns whether any is
    /// left for another pass. A head Git does not have is noted as such, and
    /// the newest it has is asked about instead.
    fn relate(&self, due: Vec<bases::Due>) -> bool {
        let git = crate::repository::RepositoryService::system("git");
        let mut asking = Asking {
            git: &git,
            cancellation: &self.0.cancellation,
        };
        bases::ask(
            due,
            BASES_PER_PASS,
            &mut asking,
            |asked, answer, fetched| self.conversations().heads.record(asked, answer, fetched),
        )
    }

    /// GitHub answered a listing after failing, so the outage lookups backed
    /// off for is over.
    pub(super) fn listing_recovered(&self) {
        self.conversations().recovered();
    }

    /// Asks GitHub about the few pull requests and branches most worth it,
    /// and says when to ask again and whether it asked anything.
    fn lookup_pass<E: crate::repository::ProcessExecutor>(
        &self,
        gh: &GitHubService<E>,
    ) -> (NextPass, bool) {
        let (lookups, cached_deadline) = {
            let state = self.conversations();
            // A conversation still being read is asked about once it has
            // been, so all it names shares the fewest requests.
            let facts = state
                .watched
                .iter()
                .filter(|(_, watched)| {
                    !watched.watchers.is_empty() && watched.coverage != TranscriptCoverage::Pending
                })
                .filter_map(|(id, watched)| Some((*id, watched.facts.as_ref()?.1.clone())))
                .collect::<BTreeMap<_, _>>();
            if facts.is_empty() {
                return (NextPass::default(), false);
            }
            if let Some(due) = state.lookup_retry() {
                let next = NextPass {
                    deadline: Some(due),
                    reset: None,
                };
                return (next, false);
            }
            let conversations = facts.keys().copied().collect::<Vec<_>>();
            state.due_lookups(&conversations, &facts)
        };
        let asked = !lookups.is_empty();
        let mut next = self.run_lookups(gh, lookups);
        if let Some(due) = cached_deadline {
            sooner(&mut next.deadline, due);
        }
        (next, asked)
    }

    /// What GitHub says of pull request `key`, asked again once its last
    /// answer is due as for one that is worked on, or, where it showed none,
    /// after a minute: someone names it now. Like any lookup, it waits
    /// out a failure's backoff and a spent quota; this then has what GitHub
    /// last said, if it ever said anything, and why it could not be asked.
    pub(super) fn describe<E: crate::repository::ProcessExecutor>(
        &self,
        gh: &GitHubService<E>,
        key: &PullRequestKeyOrd,
    ) -> Described {
        let due = |state: &State| {
            state
                .observed
                .get(key)
                .and_then(|read| {
                    if read.missing {
                        Some(read.checked? + OPEN_FOR)
                    } else {
                        read.refresh_at(true)
                    }
                })
                .is_none_or(|due| due <= Instant::now())
        };
        let ask = {
            let state = self.conversations();
            state.lookup_retry().is_none() && due(&state)
        };
        let mut pass = Pass::default();
        if ask {
            let repository = GitHubRepoKey::from(&key.repository);
            if pass.admits(&repository) {
                self.read_numbers(gh, &mut pass, &repository, &[key.number], true);
            }
        }
        let mut state = self.conversations();
        if state.observed.len() > KEPT_OBSERVED {
            state.prune_caches();
        }
        let read = state.observed.get(key).cloned().unwrap_or_default();
        let error = match pass.limited.values().next() {
            Some(limit) => Some(limit.to_string()),
            None if read.failures > 0 || due(&state) => Some(
                state
                    .forge_error
                    .clone()
                    .unwrap_or_else(|| UNANSWERED.to_owned()),
            ),
            None => None,
        };
        let (head, branch) = read
            .head_branch
            .map(|head| (head.repository, head.name))
            .unzip();
        Described {
            pull_request: read.pull_request,
            branch,
            head,
            finished_at_unix_ms: read.finished_at_unix_ms,
            looked_up_at_unix_ms: read.observed_at_unix_ms,
            error,
        }
    }

    /// Everything GitHub said was read `by` longer ago.
    #[cfg(test)]
    pub(super) fn age_observations(&self, by: Duration) {
        for read in self.conversations().observed.values_mut() {
            read.checked = read.checked.and_then(|checked| checked.checked_sub(by));
            read.observed_at_unix_ms = read
                .observed_at_unix_ms
                .map(|at| at.saturating_sub(u64::try_from(by.as_millis()).unwrap()));
        }
    }

    fn run_lookups<E: crate::repository::ProcessExecutor>(
        &self,
        gh: &GitHubService<E>,
        lookups: impl IntoIterator<Item = (Relation, Lookup)>,
    ) -> NextPass {
        let mut pass = Pass::default();
        let requests = self.conversations().requests(lookups);
        for Request {
            repository, asked, ..
        } in requests
        {
            let repository = GitHubRepoKey::from(&repository);
            if !pass.admits(&repository) {
                continue;
            }
            let failed = match asked {
                Asked::Numbers { checks, numbers } => {
                    self.read_numbers(gh, &mut pass, &repository, &numbers, checks)
                }
                Asked::Branches(branches) => {
                    self.read_branches(gh, &mut pass, &repository, &branches)
                }
            };
            // Each answer shows as it arrives.
            self.0.conversations.signal.notify();
            if failed {
                return pass.next;
            }
        }
        pass.finish(self)
    }

    /// Reads `repository`'s `numbers`, issues or pull requests, with the
    /// `checks` of each pull request where they show, and says whether its
    /// failure ends the pass.
    fn read_numbers<E: crate::repository::ProcessExecutor>(
        &self,
        gh: &GitHubService<E>,
        pass: &mut Pass,
        repository: &GitHubRepoKey,
        numbers: &[u64],
        checks: bool,
    ) -> bool {
        let key = |number| PullRequestKeyOrd {
            repository: repository.into(),
            number,
        };
        let cancellation = &self.0.cancellation;
        let reading = crate::github::Reading::start();
        let (answers, failure) = if checks {
            gh.view_numbered_with_checks(repository, numbers, LOOKUP_TIMEOUT, cancellation)
        } else {
            gh.view_numbered(repository, numbers, LOOKUP_TIMEOUT, cancellation)
        };
        let read = failure.is_none().then(|| reading.finish()).flatten();
        let mut state = self.conversations();
        let mut answered = false;
        for (&number, answer) in numbers.iter().zip(&answers) {
            let found = match answer {
                crate::github::Numbered::PullRequest(found) => Some((**found).clone()),
                crate::github::Numbered::Missing => None,
                crate::github::Numbered::Issue(issue) => {
                    answered = true;
                    record_issue(
                        &mut state,
                        key(number),
                        (**issue).clone(),
                        &reading,
                        &mut pass.next,
                    );
                    continue;
                }
                // Nothing was asked, so it says nothing of GitHub's health.
                crate::github::Numbered::Unaskable => {
                    record(
                        &mut state,
                        key(number),
                        None,
                        &reading,
                        None,
                        checks,
                        &mut pass.next,
                    );
                    continue;
                }
                crate::github::Numbered::Unanswered => {
                    // GitHub answered the request but not this one, as when
                    // its answer can't be read; it waits as a failed read
                    // does, rather than being asked again each pass.
                    if failure.is_none() && !cancellation.is_cancelled() {
                        unanswered(&mut state, key(number));
                    }
                    continue;
                }
            };
            answered = true;
            record(
                &mut state,
                key(number),
                found,
                &reading,
                read,
                checks,
                &mut pass.next,
            );
        }
        if answered {
            state.succeeded();
        }
        drop(state);
        let Some(error) = failure else {
            return false;
        };
        pass.failed(self, repository, &error, |state| {
            for (&number, answer) in numbers.iter().zip(&answers) {
                if *answer == crate::github::Numbered::Unanswered {
                    unanswered(state, key(number));
                }
            }
        })
    }

    /// Reads which pull requests `branches` open against `repository`, and
    /// says whether its failure ends the pass.
    fn read_branches<E: crate::repository::ProcessExecutor>(
        &self,
        gh: &GitHubService<E>,
        pass: &mut Pass,
        repository: &GitHubRepoKey,
        branches: &[(Relation, GitHubRepoKey, String)],
    ) -> bool {
        let base = RepoKeyOrd::from(repository);
        // Named, as a chat names them, without saying at which commit.
        let heads = branches
            .iter()
            .map(|(_, head, branch)| crate::github::BranchHead {
                head_repository: head.clone(),
                branch: branch.clone(),
                head_oid: String::new(),
            })
            .collect::<Vec<_>>();
        let cancellation = &self.0.cancellation;
        let reading = crate::github::Reading::start();
        let (answers, failure) =
            gh.read_branch_heads(repository, &heads, Some(LOOKUP_TIMEOUT), cancellation);
        let read = failure.is_none().then(|| reading.finish()).flatten();
        let checked = Instant::now();
        let mut state = self.conversations();
        for ((relation, _, branch), answer) in branches.iter().zip(&answers) {
            let asked = (base.clone(), branch.clone());
            let number = match answer {
                crate::github::BranchPullRequest::Found(found) => {
                    // An open one that was worked on is still to be read
                    // with its checks, so it is due at once.
                    let mut observed = observed_now(found, reading.at_unix_ms, read);
                    if relation.worked_on() && found.state.0 == "OPEN" {
                        observed.checked = None;
                    }
                    let key = PullRequestKeyOrd {
                        repository: base.clone(),
                        number: found.number,
                    };
                    // One read before, perhaps with its checks, stands unless
                    // it has changed since.
                    let known = state.observed.get(&key).filter(|known| {
                        !known.missing
                            && known
                                .pull_request
                                .as_ref()
                                .is_some_and(|read| read.updated_at >= found.updated_at)
                    });
                    let due = known.unwrap_or(&observed).refresh_at(relation.worked_on());
                    sooner(&mut pass.next.deadline, due.unwrap_or(checked));
                    if known.is_none() {
                        state.observed.insert(key, observed);
                    }
                    Some(found.number)
                }
                crate::github::BranchPullRequest::Missing => {
                    sooner(&mut pass.next.deadline, checked + BRANCH_MISSING_FOR);
                    None
                }
                crate::github::BranchPullRequest::Unanswered => {
                    if failure.is_none() && !cancellation.is_cancelled() {
                        unanswered_branch(&mut state, asked);
                    }
                    continue;
                }
            };
            state.succeeded();
            state.branches.insert(
                asked,
                BranchLookup {
                    number,
                    checked,
                    failures: 0,
                },
            );
        }
        drop(state);
        let Some(error) = failure else {
            return false;
        };
        pass.failed(self, repository, &error, |state| {
            for ((_, _, branch), answer) in branches.iter().zip(&answers) {
                if matches!(answer, crate::github::BranchPullRequest::Unanswered) {
                    unanswered_branch(state, (base.clone(), branch.clone()));
                }
            }
        })
    }
}

/// Why nothing is known of a pull request, when GitHub gave no reason.
const UNANSWERED: &str = "GitHub did not answer";

/// Marks pull request `key` as asked about without an answer, so it waits
/// as long as its failures say before it is asked again.
fn unanswered(state: &mut State, key: PullRequestKeyOrd) {
    let entry = state.observed.entry(key).or_default();
    entry.checked = Some(Instant::now());
    entry.failures = entry.failures.saturating_add(1);
}

/// As [`unanswered`], for a branch.
fn unanswered_branch(state: &mut State, asked: (RepoKeyOrd, String)) {
    let entry = state.branches.entry(asked).or_insert(BranchLookup {
        number: None,
        checked: Instant::now(),
        failures: 0,
    });
    entry.checked = Instant::now();
    entry.failures = entry.failures.saturating_add(1);
}

/// One pass's requests: the hosts whose quota is spent, and how many reads
/// it has made of [`LOOKUPS_PER_PASS`].
#[derive(Default)]
struct Pass {
    checked_hosts: BTreeSet<String>,
    limited: BTreeMap<String, polling::RateLimit>,
    reads: usize,
    next: NextPass,
}

impl Pass {
    /// Whether another read of `repository` may run in this pass, and counts
    /// it when it may.
    fn admits(&mut self, repository: &GitHubRepoKey) -> bool {
        let authority = repository.authority();
        // A transport worker binds the credential context. Use its
        // published budget here without reading the credentials for a
        // request that cannot run.
        if self.checked_hosts.insert(authority.clone())
            && let Some(limit) = polling::rate_limit(&authority)
        {
            self.limited.insert(authority.clone(), limit);
        }
        if self.limited.contains_key(&authority) {
            return false;
        }
        if self.reads >= LOOKUPS_PER_PASS {
            sooner(&mut self.next.deadline, Instant::now() + TICK);
            return false;
        }
        self.reads += 1;
        true
    }

    /// Takes a read's failure, and reports whether it ends the pass. A
    /// fresh rate limit answers the lookup without invalidating existing
    /// observations or holding up other hosts. A reset too close to trust,
    /// or any other failure, starts the same outage backoff as the board's,
    /// after `unanswered` marks what went unanswered.
    fn failed(
        &mut self,
        work: &Handle,
        repository: &GitHubRepoKey,
        error: &GitHubError,
        unanswered: impl FnOnce(&mut State),
    ) -> bool {
        if let Some(limit) = error.rate_limit()
            && super::rate_limit_pause(limit.retry_at).is_some()
        {
            work.conversations().succeeded();
            self.limited.insert(repository.authority(), limit);
            return false;
        }
        let mut state = work.conversations();
        unanswered(&mut state);
        state.failed(error);
        self.next.deadline = state.lookup_retry();
        true
    }

    fn finish(mut self, work: &Handle) -> NextPass {
        let limit = self.limited.values().min_by_key(|limit| limit.retry_at);
        self.next.reset = limit.map(|limit| {
            // The shared budget can already be ending. Wait for it when it
            // reports a near reset before admission; only a new refusal at
            // that time demonstrates clock skew.
            super::rate_limit_pause(limit.retry_at)
                .unwrap_or_else(|| limit.retry_at.saturating_add(1))
        });
        let limited = limit.map(ToString::to_string);
        // A spent quota is said once, not each time nothing can be asked.
        let changed = {
            let mut state = work.conversations();
            let told = state.reported_error();
            state.limited = limited;
            // No row says that a branch went unanswered, so what failed stands
            // until each is.
            if !state.branches.values().any(|lookup| lookup.failures > 0) {
                state.forge_error = None;
            }
            told != state.reported_error()
        };
        if changed {
            work.0.conversations.signal.notify();
        }
        self.next
    }
}

/// Keeps what GitHub said of pull request `key`, `None` when it names none,
/// and when it is next due.
fn record(
    state: &mut State,
    key: PullRequestKeyOrd,
    found: Option<crate::github::PullRequest>,
    reading: &crate::github::Reading,
    read: Option<Read>,
    worked_on: bool,
    next: &mut NextPass,
) {
    let entry = state.observed.entry(key).or_default();
    if let Some(found) = found {
        *entry = observed_now(&found, reading.at_unix_ms, read);
    } else {
        entry.checked = Some(Instant::now());
        entry.issue = None;
        entry.missing = true;
        entry.failures = 0;
    }
    if let Some(due) = entry.refresh_at(worked_on) {
        sooner(&mut next.deadline, due);
    }
}

/// Keeps that GitHub says `key` is `issue`, and when it is next due.
fn record_issue(
    state: &mut State,
    key: PullRequestKeyOrd,
    issue: crate::github::Issue,
    reading: &crate::github::Reading,
    next: &mut NextPass,
) {
    let entry = state.observed.entry(key).or_default();
    *entry = Observed {
        issue: Some(issue),
        observed_at_unix_ms: Some(reading.at_unix_ms),
        checked: Some(Instant::now()),
        ..Observed::default()
    };
    if let Some(due) = entry.refresh_at(false) {
        sooner(&mut next.deadline, due);
    }
}

/// A question for GitHub.
#[derive(PartialEq, Eq)]
enum Lookup {
    PullRequest(PullRequestKeyOrd),
    /// Which pull request `head`'s `branch` opens against `base`.
    Branch {
        base: RepoKeyOrd,
        head: RepoKeyOrd,
        branch: String,
    },
}

/// A request that answers many lookups in one repository.
struct Request {
    repository: RepoKeyOrd,
    /// How often in a row each of its lookups has failed.
    failures: u32,
    asked: Asked,
}

/// What a request asks.
enum Asked {
    /// What each number is, with the checks of a pull request, which shows
    /// them, or only what they come to.
    Numbers { checks: bool, numbers: Vec<u64> },
    /// Which pull request each head repository's branch opens.
    Branches(Vec<(Relation, GitHubRepoKey, String)>),
}

/// What a pull request's row shows beyond its state: the lines it changes
/// and its head's checks.
#[derive(Debug, Clone, Default)]
struct Detail {
    diff: Option<DiffStat>,
    checks: Vec<Check>,
    changed_files: Option<u64>,
}

impl Detail {
    fn of(found: &crate::github::PullRequest) -> Self {
        Self {
            diff: found.work_diff(),
            checks: found.work_checks(),
            changed_files: found.changed_files,
        }
    }
}

/// Git here, as [`bases::ask`] asks it.
struct Asking<'a> {
    git: &'a crate::repository::RepositoryService,
    cancellation: &'a crate::repository::CancellationToken,
}

impl bases::Git for Asking<'_> {
    fn containment(
        &mut self,
        path: &Path,
        pull_request_head: &str,
        head: &str,
    ) -> bases::Containment {
        let census = super::census::Census::new(self.git);
        match census.revision_divergence(path, pull_request_head, head, self.cancellation) {
            Ok(divergence) => bases::Containment::Answered {
                ahead: divergence.ahead,
                behind: divergence.behind,
            },
            Err(_) => bases::Containment::Unanswered {
                at: Instant::now(),
                absent: census
                    .has_object(path, pull_request_head, self.cancellation)
                    .is_ok_and(|here| !here),
            },
        }
    }

    fn fetched(&mut self, path: &Path, branch: &bases::Branch) -> Option<String> {
        let remotes = self.git.remotes(path, self.cancellation).ok()?;
        let refnames = remotes
            .iter()
            .filter(|remote| {
                [remote.fetch_url.as_deref(), remote.push_url.as_deref()]
                    .into_iter()
                    .flatten()
                    .filter_map(crate::github::remote_repository_key)
                    .any(|key| key.same_repository(&branch.repository))
            })
            .map(|remote| format!("refs/remotes/{}/{}", remote.name, branch.name))
            .collect::<Vec<_>>();
        if refnames.is_empty() {
            return None;
        }
        let patterns = refnames.iter().map(String::as_str).collect::<Vec<_>>();
        let tips = super::census::Census::new(self.git)
            .ref_tips(path, &patterns, self.cancellation)
            .ok()?;
        // As the first remote naming the repository has it.
        refnames.iter().find_map(|refname| {
            tips.iter()
                .find(|tip| tip.refname.as_os_str() == std::ffi::OsStr::new(refname))
                .map(|tip| tip.oid.clone())
        })
    }
}

fn observed_now(
    found: &crate::github::PullRequest,
    at_unix_ms: u64,
    read: Option<Read>,
) -> Observed {
    Observed {
        pull_request: Some(PullRequest {
            read,
            ..found.to_work(false)
        }),
        detail: Detail::of(found),
        head_branch: found.head_repository_key().map(|repository| bases::Branch {
            repository,
            name: found.head_ref_name.clone(),
        }),
        observed_at_unix_ms: Some(at_unix_ms),
        finished_at_unix_ms: finished_at(found),
        checked: Some(Instant::now()),
        issue: None,
        missing: false,
        failures: 0,
    }
}

/// When `found` merged or, not merged, closed.
pub(super) fn finished_at(found: &crate::github::PullRequest) -> Option<u64> {
    let at = found
        .merged_at
        .as_deref()
        .or(found.closed_at.as_deref())?
        .parse::<jiff::Timestamp>()
        .ok()?;
    u64::try_from(at.as_millisecond()).ok()
}

/// A conversation's references, worked-on first, strongest first, then most
/// recent.
fn ranked(watched: &Watched) -> impl Iterator<Item = (&Reference, &Aggregate)> + '_ {
    let mut references = watched.references.iter().collect::<Vec<_>>();
    references.sort_by(|(_, a), (_, b)| a.relation.cmp(&b.relation).then(b.seen.cmp(&a.seen)));
    references.into_iter()
}

fn resolve(
    reference: &Reference,
    facts: &Facts,
    branches: &BTreeMap<(RepoKeyOrd, String), BranchLookup>,
) -> Resolved {
    resolve_using(reference, facts, |branch| branches.get(branch))
}

fn resolve_using<'a>(
    reference: &Reference,
    facts: &Facts,
    mut read_branch: impl FnMut(&(RepoKeyOrd, String)) -> Option<&'a BranchLookup>,
) -> Resolved {
    let project = facts.project.as_ref();
    let repository = project.and_then(ProjectFacts::repository);
    let mut branch_in = |head: Option<&GitHubRepoKey>, name: &str| -> Resolved {
        let name = crate::work::branch_name(name);
        let Some(name) = name.to_str() else {
            return Resolved::Nothing;
        };
        let (Some(project), Some(base)) = (project, repository) else {
            return Resolved::Nothing;
        };
        let snapshot = project.snapshot.as_deref();
        // A branch pushed elsewhere than the project's own remotes is no
        // branch of this project.
        if let (Some(head), Some(snapshot)) = (head, snapshot)
            && !snapshot
                .remotes
                .iter()
                .chain(std::iter::once(&snapshot.repository))
                .any(|remote| remote.same_repository(head))
        {
            return Resolved::Nothing;
        }
        if let Some(found) = snapshot.and_then(|snapshot| snapshot.for_branch(name, None)) {
            return Resolved::Key(PullRequestKeyOrd {
                repository: base.into(),
                number: found.number,
            });
        }
        match read_branch(&(base.into(), name.to_owned())) {
            Some(BranchLookup {
                number: Some(number),
                ..
            }) => Resolved::Key(PullRequestKeyOrd {
                repository: base.into(),
                number: *number,
            }),
            Some(BranchLookup {
                checked,
                failures: 0,
                ..
            }) if checked.elapsed() < BRANCH_MISSING_FOR => {
                Resolved::Deferred(*checked + BRANCH_MISSING_FOR)
            }
            lookup => Resolved::Branch {
                base: base.clone(),
                head: head.unwrap_or(base).clone(),
                branch: name.to_owned(),
                again: lookup
                    .filter(|lookup| lookup.failures > 0)
                    .map(|lookup| lookup.checked + backoff(lookup.failures)),
            },
        }
    };
    match reference {
        Reference::PullRequest(key) => Resolved::Key(key.clone()),
        Reference::Issue(key) if github_host(&key.repository, repository) => {
            Resolved::Key(key.clone())
        }
        Reference::Issue(_) => Resolved::Nothing,
        Reference::Number(number) => match repository {
            Some(repository) => Resolved::Key(PullRequestKeyOrd {
                repository: repository.into(),
                number: *number,
            }),
            None => Resolved::Nothing,
        },
        // A message pointing at another repository leaves its bare number
        // ambiguous, or means that repository's, which it names already.
        Reference::Bare {
            number, message, ..
        } => match repository {
            Some(repository)
                if message
                    .iter()
                    .all(|named| same_repository(named, repository)) =>
            {
                Resolved::Key(PullRequestKeyOrd {
                    repository: repository.into(),
                    number: *number,
                })
            }
            _ => Resolved::Nothing,
        },
        Reference::Branch { repository, name } => {
            let head = repository.as_ref().map(GitHubRepoKey::from);
            branch_in(head.as_ref(), name)
        }
        Reference::CurrentBranch { directory } => {
            let Some(project) = project else {
                return Resolved::Nothing;
            };
            let directory = facts.directory_of(directory.as_deref());
            match project
                .worktree(&directory)
                .and_then(|worktree| worktree.branch.as_deref())
            {
                Some(branch) => branch_in(None, branch),
                None => Resolved::Nothing,
            }
        }
    }
}

/// The numbers the conversation named pull requests or issues by in
/// repositories other than `own`, by `owner/repo#N`, an address or `gh -R`,
/// leaving out those GitHub says are neither, or names an issue that has
/// since moved elsewhere, which is not listed. A bare `#N` in prose then
/// means that one, listed already, rather than the chat's own, as the chat
/// reads it.
fn numbered_elsewhere(
    watched: &Watched,
    own: Option<&GitHubRepoKey>,
    observed: &BTreeMap<PullRequestKeyOrd, Observed>,
) -> BTreeSet<u64> {
    let Some(own) = own else {
        return BTreeSet::new();
    };
    watched
        .references
        .keys()
        .filter_map(|reference| match reference {
            Reference::Issue(key) if !github_host(&key.repository, Some(own)) => None,
            Reference::PullRequest(key) | Reference::Issue(key)
                if !same_repository(&key.repository, own)
                    && !observed.get(key).is_some_and(|read| {
                        read.missing
                            || (read.issue.is_some() && conversation_issue(key, read).is_none())
                    }) =>
            {
                Some(key.number)
            }
            _ => None,
        })
        .collect()
}

/// Whether `reference` is a bare number in prose that means another
/// repository's pull request, given what [`numbered_elsewhere`] found. One
/// whose own message names it in a repository means that one.
fn bare_elsewhere(reference: &Reference, elsewhere: &BTreeSet<u64>) -> bool {
    matches!(reference, Reference::Bare { number, numbered: false, .. } if elsewhere.contains(number))
}

/// Whether an issue's address in `repository` is GitHub's to answer for:
/// on github.com, or on the host of `own`, the conversation's repository,
/// as a GitHub Enterprise one is. Gitea, Forgejo and others write an issue's
/// address the same way, and `gh` can't read theirs.
fn github_host(repository: &RepoKeyOrd, own: Option<&GitHubRepoKey>) -> bool {
    (repository.host == "github.com" && repository.port.is_none())
        || own.is_some_and(|own| {
            own.host.eq_ignore_ascii_case(&repository.host) && own.port == repository.port
        })
}

/// Whether `named`, as a message or command names a repository, is `own`.
/// A message names one by owner and name, which it reads on github.com, so
/// the host is not compared.
fn same_repository(named: &RepoKeyOrd, own: &GitHubRepoKey) -> bool {
    named.owner.eq_ignore_ascii_case(&own.owner) && named.name.eq_ignore_ascii_case(&own.name)
}

/// `..` and `.` removed lexically: the directory may no longer exist.
pub(super) fn normalize(path: &Path) -> PathBuf {
    let mut normal = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                normal.pop();
            }
            Component::CurDir => {}
            component => normal.push(component),
        }
    }
    normal
}

fn assemble(
    watched: &Watched,
    facts: Option<&Facts>,
    observed: &BTreeMap<PullRequestKeyOrd, Observed>,
    branches: &BTreeMap<(RepoKeyOrd, String), BranchLookup>,
    forge_error: Option<String>,
    measured: &BTreeMap<PathBuf, Measured>,
    heads: &bases::Heads,
) -> ConversationPullRequests {
    let project = facts.and_then(|facts| facts.project.as_ref());
    let repository = project.and_then(ProjectFacts::repository).cloned();
    let mut unresolved = facts.is_none_or(|facts| !facts.project_known)
        || project.is_some_and(|project| {
            !project.not_github && (project.snapshot.is_none() || project.local.is_none())
        });
    // The branch where the conversation works heads its current pull
    // request, which belongs in the list even before anything touches it.
    let current = facts.and_then(|facts| {
        match resolve(
            &Reference::CurrentBranch { directory: None },
            facts,
            branches,
        ) {
            Resolved::Key(key) => Some(key),
            Resolved::Branch { .. } => {
                unresolved = true;
                None
            }
            _ => None,
        }
    });
    let mut rows: BTreeMap<PullRequestKeyOrd, (Aggregate, bool)> = BTreeMap::new();
    if let Some(current) = &current {
        rows.insert(
            current.clone(),
            (
                Aggregate {
                    relation: Relation::CheckedOut,
                    by_subagent: false,
                    seen: 0,
                },
                true,
            ),
        );
    }
    let elsewhere = numbered_elsewhere(watched, repository.as_ref(), observed);
    for (reference, aggregate) in &watched.references {
        let Some(facts) = facts else {
            break;
        };
        if bare_elsewhere(reference, &elsewhere) {
            continue;
        }
        let key = match resolve(reference, facts, branches) {
            Resolved::Key(key) => key,
            Resolved::Branch { .. } => {
                unresolved = true;
                continue;
            }
            Resolved::Deferred(_) | Resolved::Nothing => continue,
        };
        // An edit is pinned to the branch it was made on, whose name may
        // since head an old pull request rather than the work.
        if aggregate.relation == Relation::Edited
            && let Reference::Branch {
                repository: None,
                name,
            } = reference
            && let Some(project) = project
            && project.edits_belong_to(&key, name, observed) == Some(false)
        {
            continue;
        }
        rows.entry(key)
            .or_insert((*aggregate, false))
            .0
            .add(*aggregate);
    }
    // What it edited in a worktree since removed or switched to another
    // branch stays with the pull request it was for.
    if let (Some(facts), Some(project), Some(saved)) = (facts, project, &watched.saved) {
        unresolved |= saved.references().any(|(reference, _)| {
            matches!(resolve(reference, facts, branches), Resolved::Branch { .. })
        });
        for (key, edited) in saved.made_for(project, observed, branches) {
            rows.entry(key).or_insert((edited, false)).0.add(edited);
        }
    }
    // What its agents worked on is its work, though it only named it or never
    // did.
    let (made, waiting) = facts
        .zip(watched.team.as_ref())
        .map(|(facts, team)| team.pull_requests(facts, observed, branches))
        .unwrap_or_default();
    unresolved |= waiting;
    for (key, made) in &made {
        rows.entry(key.clone())
            .or_insert((*made, false))
            .0
            .add(*made);
    }
    // A worktree whose branch was made from a pull request it named is that
    // pull request's work, whatever the branch is called.
    let built_on = facts.map_or_else(BTreeMap::new, |facts| {
        bases::built_on(
            &bases::candidates(watched, facts, observed, branches),
            heads,
        )
    });
    for (key, edit) in built_on.values() {
        let edited = Aggregate {
            relation: Relation::Edited,
            by_subagent: edit.by_subagent,
            seen: edit.seen,
        };
        rows.entry(key.clone())
            .or_insert((edited, false))
            .0
            .add(edited);
    }
    let mut issues = Vec::new();
    let mut unanswered = false;
    let mut pull_requests =
        rows.into_iter()
            .filter_map(|(key, (aggregate, current_branch))| {
                let known = newest(project, &key, observed);
                if known.is_none()
                    && let Some(read) = observed.get(&key)
                {
                    if let Some(issue) = conversation_issue(&key, read) {
                        issues.push((aggregate.seen, issue));
                    }
                    if read.issue.is_some() || read.missing {
                        return None;
                    }
                }
                // A bare number, or an issue's address, is shown only once
                // GitHub says it names a pull request; a pull request's address
                // or a branch names one already, and so does an agent's work.
                let named_by_number = !made.contains_key(&key)
                    && watched.references.iter().any(|(reference, _)| {
                        matches!(
                            reference,
                            Reference::Number(number) | Reference::Bare { number, .. }
                                if *number == key.number
                        ) || matches!(reference, Reference::Issue(other) if *other == key)
                    })
                    && !watched.references.iter().any(|(reference, _)| {
                        matches!(reference, Reference::PullRequest(other) if *other == key)
                    });
                let (pull_request, detail, observed_at_unix_ms) = match known {
                    // The board's listing is as old as its last sync, which a
                    // later pass does not change; one looked up by its branch is
                    // as old as that lookup, which later syncs reuse.
                    Some(Newest::Listed(found)) => {
                        let is_other = project
                            .and_then(|project| project.snapshot.as_deref())
                            .is_some_and(|snapshot| snapshot.is_other(found));
                        let observed_at_unix_ms =
                            project.and_then(|project| match project.snapshot.as_deref() {
                                Some(snapshot) if is_other => {
                                    // It dates the checks shown, which can be older.
                                    snapshot.read_of(found).map(|read| {
                                        found
                                            .checks_read_at
                                            .map_or(read.at_unix_ms, |at| at.min(read.at_unix_ms))
                                    })
                                }
                                _ => project.synced_at_unix_ms,
                            });
                        let pull_request = project
                            .and_then(|project| project.snapshot.as_deref())
                            .map(|snapshot| {
                                let mut work = snapshot.to_work(found, false);
                                if !is_other
                                    && let Some(synced) = project.and_then(|p| p.synced_at_unix_ms)
                                    && let Some(read) = work.read.as_mut()
                                {
                                    read.at_unix_ms = read.at_unix_ms.max(synced);
                                }
                                work
                            });
                        (pull_request, Detail::of(found), observed_at_unix_ms)
                    }
                    Some(Newest::Observed(observation, found)) => (
                        Some(found.clone()),
                        observation.detail.clone(),
                        observation.observed_at_unix_ms,
                    ),
                    None => (None, Detail::default(), None),
                };
                if pull_request.is_none() && named_by_number && !current_branch {
                    unresolved = true;
                    return None;
                }
                // Nothing in the conversation touched the branch's pull request,
                // so it is listed only while it is still the branch's: open, or
                // at the checkout's commit. An old merged one is not.
                if current_branch && aggregate.seen == 0 {
                    let head = facts
                        .zip(project)
                        .and_then(|(facts, project)| project.worktree(&facts.directory))
                        .and_then(|worktree| worktree.head.as_ref())
                        .map(|head| head.oid.as_str());
                    let still_the_branch_s = pull_request.as_ref().is_some_and(|found| {
                        found.state == crate::work::PullRequestState::Open
                            || head.is_some_and(|head| found.head_oid == head)
                    });
                    if !still_the_branch_s {
                        unresolved |= pull_request.is_none();
                        return None;
                    }
                }
                // A window waits for GitHub to describe an agent's before it
                // lists it, so no row says that this one went unanswered.
                unanswered |= pull_request.is_none()
                    && aggregate.by_subagent
                    && aggregate.relation.worked_on()
                    && observed.get(&key).is_some_and(|read| read.failures > 0);
                // The key is kept in one case; show the spelling GitHub uses.
                let spelled = GitHubRepoKey::from(&key.repository);
                let canonical = match (&repository, &pull_request) {
                    (Some(own), _) if own.same_repository(&spelled) => own.clone(),
                    (_, Some(pull_request)) => PullRequestKey::from_url(&pull_request.url)
                        .ok()
                        .map(|found| found.repository)
                        .filter(|found| found.same_repository(&spelled))
                        .unwrap_or(spelled),
                    _ => spelled,
                };
                Some((
                    aggregate.seen,
                    ConversationPullRequest {
                        repository: canonical,
                        number: key.number,
                        relation: aggregate.relation,
                        by_subagent: aggregate.by_subagent,
                        current_branch,
                        pull_request,
                        observed_at_unix_ms,
                        diff: detail.diff,
                        checks: detail.checks,
                        changed_files: detail.changed_files,
                    },
                ))
            })
            .collect::<Vec<_>>();
    pull_requests.sort_by(|(a_seen, a), (b_seen, b)| {
        a.relation
            .cmp(&b.relation)
            .then(b.current_branch.cmp(&a.current_branch))
            .then(b_seen.cmp(a_seen))
    });
    let forge_error = project
        .and_then(|project| project.forge_error.clone())
        .or(forge_error)
        .or_else(|| unanswered.then(|| UNANSWERED.to_owned()));
    let mut worktrees = facts
        .zip(project)
        .map_or_else(Vec::new, |(facts, project)| {
            edited_worktrees(watched, project, measured, |worktree| {
                if let Some((key, _)) = built_on.get(&worktree.path) {
                    return Some(key.number);
                }
                let branch = worktree.branch.as_deref()?;
                let Resolved::Key(key) = resolve(
                    &Reference::Branch {
                        repository: None,
                        name: branch.to_owned(),
                    },
                    facts,
                    branches,
                ) else {
                    return None;
                };
                if project.edits_belong_to(&key, branch, observed) == Some(false) {
                    return None;
                }
                pull_requests
                    .iter()
                    .any(|(_, row)| {
                        row.relation != Relation::Mentioned
                            && row.number == key.number
                            && RepoKeyOrd::from(&row.repository) == key.repository
                    })
                    .then_some(key.number)
            })
        });
    // An open pull request's head lacking a commit of the worktree it is
    // listed with has work not pushed to it, as a rework not pushed yet has,
    // and one with a commit the worktree lacks has work not pulled here.
    // Without a worktree here, nothing local is missing from it.
    for (_, row) in &mut pull_requests {
        let Some(pull_request) = row.pull_request.as_mut() else {
            continue;
        };
        let own = repository
            .as_ref()
            .is_some_and(|repository| repository.same_repository(&row.repository));
        let listed = own
            .then(|| {
                worktrees
                    .iter_mut()
                    .find(|worktree| worktree.pull_request == Some(row.number))
            })
            .flatten();
        let comparison = listed
            .as_deref()
            .zip(project)
            .and_then(|(listed, project)| {
                if pull_request.state != crate::work::PullRequestState::Open {
                    return None;
                }
                let worktree = project
                    .local
                    .as_deref()?
                    .worktrees
                    .iter()
                    .find(|worktree| worktree.path == listed.path)?;
                let key = PullRequestKeyOrd {
                    repository: RepoKeyOrd::from(&row.repository),
                    number: row.number,
                };
                bases::head_comparison(worktree, &key, &pull_request.head_oid, project, heads)
            });
        pull_request.contains_local_head = !comparison.is_some_and(|compared| compared.unpushed());
        if let Some(listed) = listed {
            listed.head_comparison = comparison;
        }
    }
    issues.sort_by(|(a_seen, _), (b_seen, _)| b_seen.cmp(a_seen));
    let transcript = if watched.caught_up
        && watched.located_id.as_ref().is_some_and(|id| !id.is_empty())
        && !unresolved
        && pull_requests.is_empty()
        && issues.is_empty()
    {
        TranscriptCoverage::Empty {
            partial: watched.coverage == TranscriptCoverage::Partial,
        }
    } else {
        watched.coverage.clone()
    };
    ConversationPullRequests {
        generated_at_unix_ms: now_unix_ms(),
        repository,
        transcript,
        forge_error,
        worktrees,
        pull_requests: pull_requests.into_iter().map(|(_, row)| row).collect(),
        issues: issues.into_iter().map(|(_, issue)| issue).collect(),
    }
}

/// What GitHub said `key` is, when it said it is an issue at an address of
/// that number in that repository, so a link never leads somewhere its label
/// does not.
fn conversation_issue(
    key: &PullRequestKeyOrd,
    read: &Observed,
) -> Option<crate::work::ConversationIssue> {
    let issue = read.issue.as_ref()?;
    let repository = GitHubRepoKey::from(&key.repository);
    let addressed = PullRequestKey::from_issue_url(&issue.url).ok()?;
    if addressed.number != key.number || !addressed.repository.same_repository(&repository) {
        return None;
    }
    Some(crate::work::ConversationIssue {
        // GitHub's spelling, as its address writes it.
        repository: addressed.repository,
        number: key.number,
        title: issue.title.clone(),
        url: issue.url.clone(),
        state: issue.state,
        author: issue.author.clone(),
        updated_at: issue.updated_at.clone(),
        observed_at_unix_ms: read.observed_at_unix_ms,
    })
}

/// The project's worktrees holding the directories `watched` edited, most
/// recently edited first. A directory outside every worktree, such as another
/// project's, names none.
///
/// `listed` names the worked-on pull request a worktree's branch heads, if
/// any.
fn edited_worktrees(
    watched: &Watched,
    project: &ProjectFacts,
    measured: &BTreeMap<PathBuf, Measured>,
    listed: impl Fn(&super::scan::Worktree) -> Option<u64>,
) -> Vec<ConversationWorktree> {
    edited(watched, project)
        .into_iter()
        .map(|(worktree, edit)| ConversationWorktree {
            path: worktree.path.clone(),
            branch: worktree
                .branch
                .as_deref()
                .map(|name| crate::work::branch_display(&crate::work::branch_name(name))),
            by_subagent: edit.by_subagent,
            changed_paths: worktree.dirty.as_ref().map(|dirty| dirty.paths),
            diff: measured
                .get(&worktree.path)
                .filter(|measured| measured.fingerprint.matches(worktree))
                .and_then(|measured| measured.diff),
            pull_request: listed(worktree),
            last_activity_unix_ms: crate::work::last_activity(
                worktree.head.as_ref(),
                worktree.comparison.as_ref(),
                worktree.dirty.as_ref(),
                None,
                worktree.created_at_unix_ms,
            )
            .map(|activity| activity.at_unix_ms),
            head_comparison: None,
        })
        .collect()
}

/// The project's worktrees holding the directories `watched` edited, with
/// how they were edited, most recently edited first.
fn edited<'a>(
    watched: &Watched,
    project: &'a ProjectFacts,
) -> Vec<(&'a super::scan::Worktree, Edit)> {
    let mut worktrees: BTreeMap<&Path, (&super::scan::Worktree, Edit)> = BTreeMap::new();
    for (directory, edit) in &watched.edited {
        let Some(worktree) = project.worktree(directory) else {
            continue;
        };
        // Its own was removed since.
        if edit
            .depth
            .is_some_and(|depth| worktree.path.components().count() < depth)
        {
            continue;
        }
        worktrees
            .entry(worktree.path.as_path())
            .and_modify(|(_, found)| {
                found.by_subagent &= edit.by_subagent;
                found.seen = found.seen.max(edit.seen);
            })
            .or_insert((worktree, *edit));
    }
    let mut worktrees = worktrees.into_values().collect::<Vec<_>>();
    worktrees.sort_by(|(_, a), (_, b)| b.seen.cmp(&a.seen));
    worktrees
}

/// What a worktree's uncommitted lines were measured against: a commit or
/// any change to its status, which the scan reads again on every edit,
/// measures it again.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fingerprint {
    created_at_unix_ms: Option<u64>,
    head: Option<String>,
    dirty: Option<crate::work::Dirty>,
}

impl Fingerprint {
    fn of(worktree: &super::scan::Worktree) -> Self {
        Self {
            created_at_unix_ms: worktree.created_at_unix_ms,
            head: worktree.head.as_ref().map(|head| head.oid.clone()),
            dirty: worktree.dirty.clone(),
        }
    }

    fn matches(&self, worktree: &super::scan::Worktree) -> bool {
        self.created_at_unix_ms == worktree.created_at_unix_ms
            && self.head.as_deref() == worktree.head.as_ref().map(|head| head.oid.as_str())
            && self.dirty == worktree.dirty
    }
}

#[derive(Debug, Clone)]
struct Measured {
    fingerprint: Fingerprint,
    diff: Option<DiffStat>,
}

/// Where a conversation's provider keeps its transcript, once it has
/// reported which conversation it is.
///
/// Returns nothing new while the conversation ID is still `known`.
/// Waits between searches that found nothing: 5 s, doubling to 2 min.
pub(super) fn search_backoff(missed: u32) -> Duration {
    (Duration::from_secs(5) * 2_u32.saturating_pow(missed.saturating_sub(1).min(5)))
        .min(Duration::from_secs(120))
}

/// How the chat of an automation's run was launched, from what the automation
/// saved of it: the daemon stops hosting the chat when the run ends. `None`
/// for a provider whose transcript cagents records itself, whose record goes
/// with the chat.
fn ended_run(host: &SharedHost, conversation: TerminalId) -> Option<crate::chat::Launch> {
    agent_execution::registry(host)
        .and_then(|registry| {
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .automation_chat(conversation)
        })
        .inspect_err(|error| tracing::debug!(%error, "an ended run's chat could not be read"))
        .ok()?
        .map(|session| session.launch)
        .filter(|launch| !recorded_provider(launch.provider))
}

/// The conversation's provider, launch and ID there: from its chat while the
/// daemon hosts it, else from the automation whose run it was.
fn locate_info(
    host: &SharedHost,
    conversation: TerminalId,
) -> Option<(Provider, crate::model::LaunchRecipe, Option<String>)> {
    host.chat_presentation()
        .locate_info(conversation)
        .or_else(|| {
            let launch = ended_run(host, conversation)?;
            Some((launch.provider, launch.recipe, launch.session_id))
        })
}

/// Finds the conversation's transcript when its provider ID is new. A
/// Codex search runs only while `search_due`.
fn locate(
    host: &SharedHost,
    conversation: TerminalId,
    known: Option<&str>,
    search_due: bool,
) -> Location {
    let Some((provider, recipe, session_id)) = locate_info(host, conversation) else {
        return Location::Unchanged;
    };
    // cagents is the client of these providers, so its own record of the
    // conversation is read, from before the provider names its ID.
    if recorded_provider(provider) {
        let id = session_id.unwrap_or_default();
        return if known == Some(id.as_str()) {
            Location::Unchanged
        } else {
            Location::Found(id, Source::Recorded)
        };
    }
    let Some(id) = session_id.filter(|id| known != Some(id.as_str())) else {
        return Location::Unchanged;
    };
    if !search_due {
        return Location::Unchanged;
    }
    let Some(root) = provider.session_root(&recipe) else {
        return Location::Unchanged;
    };
    let directory = std::fs::canonicalize(&recipe.working_directory)
        .unwrap_or_else(|_| recipe.working_directory.clone());
    match provider {
        Provider::Claude => {
            let transcript = match crate::agent::claude_transcript_for_start(&root, &directory, &id)
            {
                Ok(transcript) => transcript,
                Err(
                    crate::agent::ClaudeTranscriptError::Missing(_)
                    | crate::agent::ClaudeTranscriptError::Unavailable(_),
                ) => {
                    return Location::Missed;
                }
                Err(crate::agent::ClaudeTranscriptError::Invalid(_)) => return Location::Unchanged,
            };
            Location::Found(
                id,
                Source::Located(Located {
                    format: Format::Claude,
                    directory,
                    earlier: Vec::new(),
                    lacks_earlier: false,
                    subagents: Some(transcript.with_extension("").join("subagents")),
                    transcript,
                }),
            )
        }
        Provider::Codex => match crate::agent::codex_rollout(&root, &id) {
            Ok(transcript) => {
                Location::Found(id, Source::Located(Located::codex(directory, transcript)))
            }
            Err(_) => Location::Missed,
        },
        Provider::Omp
        | Provider::Antigravity
        | Provider::Muse
        | Provider::OpenCode
        | Provider::Vibe => Location::Unchanged,
    }
}

/// Reads what each of the conversation's transcript files gained since the
/// last pass.
#[cfg(test)]
fn read(watched: &mut Watched) {
    let scanned = scan(&watched.source, &mut watched.files);
    watched.apply(scanned, None, &Places::default());
}

/// Reads what cagents' own record of the conversation gained since the last
/// pass. Only the conversation's handle is taken under the host's lock; the
/// record is read without it.
fn recorded(
    host: &SharedHost,
    conversation: TerminalId,
    items: &mut Items,
) -> (Scanned, RecordRead) {
    let handle = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .get(&conversation)
        .map(|record| record.handle());
    let mut found = Vec::new();
    let mut caught_up = false;
    let read = match handle.map(|handle| handle.unread(&items.again())) {
        Some(Ok((unread, busy))) => {
            let more = unread.more;
            items.read(unread, busy, &mut found);
            if more {
                RecordRead::More
            } else {
                caught_up = items.settled();
                RecordRead::Complete
            }
        }
        Some(Err(error)) => {
            items.failed(error);
            RecordRead::Failed
        }
        // Gone: what was read stays as it was.
        None => RecordRead::Complete,
    };
    (
        Scanned {
            found,
            coverage: items.coverage(),
            caught_up,
        },
        read,
    )
}

/// How far one read of a conversation's record got.
enum RecordRead {
    Complete,
    /// It stopped at its batch limit with more unread.
    More,
    Failed,
}

/// Whether cagents' own record of `provider`'s conversations is read for
/// their work, rather than a transcript file of the provider's.
pub(super) fn recorded_provider(provider: Provider) -> bool {
    matches!(
        provider,
        Provider::Omp
            | Provider::Antigravity
            | Provider::Muse
            | Provider::OpenCode
            | Provider::Vibe
    )
}

/// What one read of a conversation's transcripts found.
struct Scanned {
    found: Vec<transcript::Found>,
    coverage: TranscriptCoverage,
    caught_up: bool,
}

/// Reads the new part of a conversation's transcripts. It needs only the
/// cursors, so no lock is held while it reads.
fn scan(source: &Source, cursors: &mut BTreeMap<PathBuf, Cursor>) -> Scanned {
    let located = match source {
        // Looked for and not there yet: the conversation has reported no
        // ID, or its provider has written no transcript. All of nothing has
        // been read, so a reader shows that it has no work rather than
        // that its work is on its way.
        Source::Pending => {
            return Scanned {
                found: Vec::new(),
                coverage: TranscriptCoverage::Complete,
                caught_up: false,
            };
        }
        // Read from the conversation's record by `recorded`, not here.
        Source::Recorded => {
            return Scanned {
                found: Vec::new(),
                coverage: TranscriptCoverage::Pending,
                caught_up: false,
            };
        }
        Source::Located(located) => located.clone(),
    };
    let mut found = Vec::new();
    let mut complete = true;
    let mut capped = located.lacks_earlier;
    for (path, end) in &located.earlier {
        if cursors
            .get(path)
            .is_some_and(|cursor| cursor.offset == *end)
        {
            continue;
        }
        match read_file(cursors, path, Some(*end), located.format, false, &mut found) {
            Ok(true) => {}
            // What was done later is read later, so that it counts as newer.
            Ok(false) => {
                complete = false;
                break;
            }
            Err(error) => {
                tracing::debug!(%error, "An earlier part of a Codex thread could not be read");
                capped = true;
            }
        }
    }
    let mut files = Vec::new();
    if complete {
        files.push((located.transcript.clone(), false));
    }
    let mut readable = true;
    if let Some(subagents) = &located.subagents {
        let entries = std::fs::read_dir(subagents);
        readable = !matches!(&entries, Err(error) if error.kind() != io::ErrorKind::NotFound);
        let mut children = entries
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.inspect_err(|_| readable = false).ok())
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "jsonl")
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("agent-"))
            })
            .collect::<Vec<_>>();
        // The newest subagents are read when there are too many to read.
        capped |= children.len() > SUBAGENTS;
        children.sort_by_cached_key(|path| {
            std::cmp::Reverse(
                std::fs::metadata(path)
                    .and_then(|metadata| metadata.modified())
                    .ok(),
            )
        });
        files.extend(
            children
                .into_iter()
                .take(SUBAGENTS)
                .map(|path| (path, true)),
        );
    }
    let mut whole_lines = true;
    let mut unavailable = None;
    for (path, subagent) in files {
        match read_file(cursors, &path, None, located.format, subagent, &mut found) {
            Ok(caught_up) => {
                complete &= caught_up;
                let cursor = &cursors[&path];
                whole_lines &= cursor.partial.is_empty() && !cursor.skipping;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound && subagent => {}
            Err(error) => {
                readable = false;
                if !subagent {
                    unavailable = Some(format!("The transcript cannot be read: {error}"));
                }
            }
        }
    }
    let truncated = cursors.values().any(|cursor| cursor.truncated);
    let caught_up = readable && complete && whole_lines;
    let coverage = match unavailable {
        Some(reason) if cursors.is_empty() => TranscriptCoverage::Unavailable { reason },
        _ if !complete => TranscriptCoverage::Pending,
        _ if truncated || capped => TranscriptCoverage::Partial,
        _ => TranscriptCoverage::Complete,
    };
    Scanned {
        found,
        coverage,
        caught_up,
    }
}

/// Reads the new part of one file, up to `end` if only so much of it counts,
/// and reports whether it reached the end.
fn read_file(
    cursors: &mut BTreeMap<PathBuf, Cursor>,
    path: &Path,
    end: Option<u64>,
    format: Format,
    subagent: bool,
    found: &mut Vec<transcript::Found>,
) -> io::Result<bool> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let identity = (metadata.dev(), metadata.ino());
    let size = end.map_or(metadata.len(), |end| end.min(metadata.len()));
    let cursor = cursors.entry(path.to_owned()).or_insert_with(|| {
        let start = size.saturating_sub(FIRST_READ);
        // Starting mid-file, the first line is whole only when the byte
        // before it ends a line.
        let mut before = [0];
        let mid_line = start > 0
            && (file.read_exact_at(&mut before, start - 1).is_err() || before[0] != b'\n');
        Cursor {
            identity,
            offset: start,
            partial: Vec::new(),
            skipping: mid_line,
            reader: Reader::new(format, subagent),
            truncated: start > 0,
        }
    });
    if cursor.identity != identity || cursor.offset > size {
        // Replaced or rewritten: read it again from its start.
        *cursor = Cursor {
            identity,
            offset: 0,
            partial: Vec::new(),
            skipping: false,
            reader: Reader::new(format, subagent),
            truncated: false,
        };
    }
    let end = size.min(cursor.offset + READ_PER_PASS);
    let mut buffer = vec![0; (end - cursor.offset) as usize];
    file.read_exact_at(&mut buffer, cursor.offset)?;
    cursor.offset = end;
    let mut rest = buffer.as_slice();
    while let Some(newline) = rest.iter().position(|byte| *byte == b'\n') {
        let (line, after) = rest.split_at(newline);
        rest = &after[1..];
        if cursor.skipping || cursor.partial.len() + line.len() > MAX_LINE {
            cursor.skipping = false;
            cursor.partial.clear();
            continue;
        }
        if cursor.partial.is_empty() {
            cursor.reader.line(line, found);
        } else {
            cursor.partial.extend_from_slice(line);
            let whole = std::mem::take(&mut cursor.partial);
            cursor.reader.line(&whole, found);
        }
    }
    if !cursor.skipping {
        cursor.partial.extend_from_slice(rest);
        if cursor.partial.len() > MAX_LINE {
            cursor.partial.clear();
            cursor.skipping = true;
        }
    }
    Ok(end == size)
}
