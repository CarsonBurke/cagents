//! What the Candidates list shows, worked out from the daemon's board and the
//! candidates filed for review: which cards are work to go through, what each
//! is called, and where each stands.
//!
//! Nothing here draws, or reads a clock or a file. The rows are worked out
//! when the board or the filed candidates change and put in order when the
//! person asks for another view of them, so drawing one only looks things up.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use crate::{
    agent::standing::Standing as Doing,
    candidates::{Candidate, State as CandidateState},
    settings::PullRequestFilter,
    work::{
        Board, Column, DAY_MS, Forge, Item, ItemKey, PullRequestState, Session, Size,
        WorkSession as _,
    },
    work_ui::CardRef,
};

/// One piece of work: a card on the board, the candidate filed from it, or
/// both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub card: CardRef,
    /// Its card, by position on the board. A filed candidate has none when
    /// its project isn't open, or its worktree was deleted.
    pub item: Option<usize>,
    /// The candidate filed from it, by position among the daemon's.
    pub filed: Option<usize>,
    /// What it does, in the best words anyone has for it.
    pub title: String,
    /// Whether other work in its project goes by the same words, so that
    /// only its branch tells it apart.
    pub namesake: bool,
    /// Whether it is what was left on the branch that work lands on, in the
    /// project's own checkout.
    pub default_branch: bool,
    /// Whether it has an open pull request, rather than being only here.
    pub pull_request: bool,
    /// Whether there is nothing in it to go through, and it is listed only
    /// for the agent there.
    pub only_agent: bool,
    /// Why the list folds it away, if it does.
    pub fold: Option<Fold>,
    /// An agent is at work on it, or waits there for the person.
    pub worked_on: bool,
    /// An agent failed there, or a usage limit stopped it.
    pub stopped: bool,
    /// When it last changed, or zero when nothing says.
    pub touched_ms: u64,
    /// How much there is to read. Work that is not committed yet has only
    /// its files counted.
    pub size: Size,
    search: String,
}

/// Why the list folds a row away, in the order those lines come in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Fold {
    /// Nobody touched it for long.
    Old,
    /// A worktree with nothing left to go through, which is listed only to
    /// be cleared away.
    Finished,
}

impl Fold {
    pub const ALL: [Self; 2] = [Self::Old, Self::Finished];
}

impl Row {
    pub fn is_finished(&self) -> bool {
        self.fold == Some(Fold::Finished)
    }

    /// Whether it is work to go through.
    pub fn is_work(&self) -> bool {
        !self.only_agent && !self.is_finished()
    }

    /// The row's identity among the list's widgets.
    pub fn widget_key(&self) -> u64 {
        self.card.widget_key()
    }
}

/// The work a candidate was filed from: the card its branch has, or would
/// have.
pub fn card(candidate: &Candidate) -> CardRef {
    CardRef {
        project: candidate.project.clone(),
        key: ItemKey::Branch(candidate.branch.clone()),
    }
}

/// What a row's work is about, in a sentence: a pull request's description
/// was written last, and for others to read, then comes what was `filed`,
/// then what the first commit says beneath its subject.
pub fn summary<'a>(item: Option<&'a Item>, filed: Option<&'a str>) -> Option<&'a str> {
    let known = item.and_then(|item| item.summary.as_deref());
    if item.is_some_and(|item| item.pull_request.is_some()) {
        known.or(filed)
    } else {
        filed.or(known)
    }
}

/// Whether a candidate still waits for a decision.
pub fn is_open(state: &CandidateState) -> bool {
    matches!(state, CandidateState::Open | CandidateState::Queued { .. })
}

/// Whether `session` is an agent that waits for the person, whether or not its
/// provider says so.
pub fn waits_for_person(session: &Session) -> bool {
    session.is_agent() && session.waits_on_user()
}

/// Whether `session` is an agent that failed or that a usage limit stopped.
pub fn is_stopped(session: &Session) -> bool {
    session.is_agent() && matches!(session.doing(), Doing::Failed(_) | Doing::Limited)
}

/// The agent of `item` that needs the person most: one that waits for them,
/// else one that stopped.
pub fn agent_to_help(item: &Item) -> Option<&Session> {
    let sessions = crate::work_ui::urgent_sessions(item);
    let first = |needs: fn(&Session) -> bool| sessions.iter().copied().find(|s| needs(s));
    first(waits_for_person).or_else(|| first(is_stopped))
}

/// The agent of `item` whose chat to open: the one that needs the person most,
/// else the busiest.
pub fn agent_to_open(item: &Item) -> Option<&Session> {
    agent_to_help(item).or_else(|| {
        (crate::work_ui::urgent_sessions(item).into_iter()).find(|session| session.is_agent())
    })
}

/// Whether `item`, which isn't work to go through, is listed for the agent
/// there: one that waits for the person, who may see that nowhere else, or
/// one in a worktree of its own that is at work, its first change yet to come,
/// or stopped before it. An agent in the project's own checkout may never
/// change it, and what the person `dismissed` stays out while nothing is asked
/// of them.
fn listed_for_agent(item: &Item, dismissed: bool) -> bool {
    item.sessions.iter().any(waits_for_person)
        || (!dismissed
            && has_linked_worktree(item)
            && (item.has_live_agent() || item.sessions.iter().any(is_stopped)))
}

/// Every piece of work to go through: the board's candidates, with what was
/// filed about them, and the filed ones the board has no card for. What is no
/// work is there for the agent in it, or to be cleared away.
///
/// `summaries` holds the first sentence of each filed candidate's
/// description, by its position in `candidates`.
pub fn rows(board: &Board, candidates: &[Candidate], summaries: &[Option<String>]) -> Vec<Row> {
    let filed = filed(candidates);
    let projects: HashMap<&Path, _> = board
        .projects
        .iter()
        .map(|project| (project.repository.as_path(), project))
        .collect();
    let mut carded = HashSet::new();
    let mut rows = Vec::with_capacity(board.items.len());
    for (index, item) in board.items.iter().enumerate() {
        let filed = match &item.key {
            ItemKey::Branch(branch) => filed
                .get(&(item.project.as_path(), branch.as_str()))
                .copied(),
            // A detached head, or a second checkout of a branch whose card
            // already has what was filed from it.
            ItemKey::Worktree(_) => None,
        };
        carded.extend(filed);
        let project = projects.get(item.project.as_path());
        let is_candidate = project.is_some_and(|project| {
            item.is_candidate(project) || item.is_left_in_main_checkout(project)
        });
        let filed_work = filed.map(|filed| &candidates[filed]);
        let no_work = !listed(item, is_candidate, filed_work);
        let dismissed = filed_work.is_some_and(|filed| filed.state == CandidateState::Discarded);
        let only_agent = no_work && listed_for_agent(item, dismissed);
        if no_work && !only_agent && !can_be_cleared(item) {
            continue;
        }
        let summary = filed.and_then(|filed| summaries.get(filed)?.as_deref());
        let mut row = of_item(
            index,
            item,
            filed.map(|index| (index, &candidates[index])),
            summary,
        );
        if no_work {
            row.only_agent = only_agent;
            // One that stopped long ago is as old as other work.
            row.fold = match row.fold {
                _ if !only_agent => Some(Fold::Finished),
                _ if row.worked_on => None,
                fold => fold,
            };
            row.size = Size::default();
        } else if let Some(branch) = &item.branch
            && !row.pull_request
            && project.is_some_and(|project| {
                project.is_default_branch(branch)
                    // With no default branch known, the main checkout is on
                    // what everything else started from.
                    || project.base.is_none()
                        && filed.is_none()
                        && item.worktree.as_ref().is_some_and(|tree| tree.primary)
            })
        {
            // What an agent there or its first commit is about isn't what the
            // branch is.
            row.default_branch = true;
            row.title.clone_from(branch);
        }
        rows.push(row);
    }
    let old_before = board
        .generated_at_unix_ms
        .saturating_sub(u64::from(board.stale_after_days) * DAY_MS);
    rows.extend(
        filed
            .values()
            .filter(|index| !carded.contains(*index))
            .map(|index| (*index, &candidates[*index]))
            .filter(|(_, candidate)| is_open(&candidate.state))
            .map(|(index, candidate)| {
                let summary = summaries.get(index).and_then(Option::as_deref);
                of_candidate(index, candidate, summary, old_before)
            }),
    );
    tell_namesakes_apart(&mut rows);
    rows
}

/// The candidate that speaks for each branch, by project: the one still open,
/// else the one filed last.
fn filed(candidates: &[Candidate]) -> HashMap<(&Path, &str), usize> {
    let mut filed: HashMap<(&Path, &str), usize> = HashMap::with_capacity(candidates.len());
    let rank = |index: usize| {
        let candidate = &candidates[index];
        (is_open(&candidate.state), candidate.created_ms)
    };
    for (index, candidate) in candidates.iter().enumerate() {
        filed
            .entry((candidate.project.as_path(), candidate.branch.as_str()))
            .and_modify(|known| {
                if rank(index) > rank(*known) {
                    *known = index;
                }
            })
            .or_insert(index);
    }
    filed
}

/// Whether the list has `item`, given what was filed from it.
fn listed(item: &Item, is_candidate: bool, filed: Option<&Candidate>) -> bool {
    match filed {
        // Dismissed work stays out until someone commits to it again or
        // opens a pull request for it.
        Some(candidate) if candidate.state == CandidateState::Discarded => {
            is_candidate
                && (open_pull_request(item)
                    || item
                        .head
                        .as_ref()
                        .and_then(|head| head.committed_at_unix_ms)
                        .is_some_and(|at| at > candidate.updated_ms))
        }
        // Filed work is there to be read even where Git can't say how it
        // compares with the default branch.
        Some(candidate) if is_open(&candidate.state) => {
            is_candidate || (item.comparison.is_none() && item.pull_request.is_none())
        }
        Some(_) | None => is_candidate,
    }
}

/// Whether `item`, which isn't work to go through, is a worktree the person may
/// want gone: not the project's own checkout, nor one an agent is busy in.
fn can_be_cleared(item: &Item) -> bool {
    has_linked_worktree(item) && !item.has_live_agent()
}

/// Whether `item` is checked out in a worktree of its own.
pub fn has_linked_worktree(item: &Item) -> bool {
    item.worktree
        .as_ref()
        .is_some_and(|worktree| !worktree.primary)
}

/// Why there is nothing left to go through in a finished worktree, where that
/// is known.
pub fn finished_because(item: &Item) -> Option<String> {
    if let Some(pull_request) = &item.pull_request {
        let number = pull_request.number;
        return match pull_request.state {
            PullRequestState::Merged => Some(match uncommitted(item) {
                Some(uncommitted) => format!("Merged as #{number}, but for {uncommitted}"),
                None => format!("Merged as #{number}"),
            }),
            PullRequestState::Closed => Some(match uncommitted(item) {
                Some(uncommitted) => {
                    format!("Pull request #{number} was closed, with {uncommitted} left")
                }
                None => format!("Pull request #{number} was closed"),
            }),
            PullRequestState::Open => None,
        };
    }
    if let Some(uncommitted) = only_uncommitted(item) {
        return Some(uncommitted);
    }
    // An agent that is still there may yet begin.
    let agent = item.sessions.iter().any(|session| session.is_agent());
    has_nothing_to_read(item).then(|| {
        if agent {
            "No changes yet"
        } else {
            "No changes of its own"
        }
        .to_owned()
    })
}

/// What there is of a branch without commits of its own: its changes that
/// nobody committed.
pub fn only_uncommitted(item: &Item) -> Option<String> {
    let commits = (item.comparison.as_ref()).is_some_and(|comparison| comparison.ahead > 0);
    uncommitted(item).filter(|_| !commits)
}

/// What was left on the branch that work lands on: commits nobody pushed, and
/// changes nobody committed.
pub fn left_on_default_branch(item: &Item) -> String {
    let commits = (item.comparison.as_ref())
        .filter(|comparison| comparison.ahead > 0)
        .and_then(crate::work_ui::ahead_and_behind);
    (commits.into_iter().chain(uncommitted(item)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn uncommitted(item: &Item) -> Option<String> {
    let paths = (item.dirty.as_ref()).map_or(0, |dirty| dirty.paths);
    (paths > 0).then(|| crate::ui_controls::uncommitted_label(u64::from(paths), ""))
}

/// Whether `item` is a branch that differs in nothing from the one it left.
pub fn has_nothing_to_read(item: &Item) -> bool {
    item.pull_request.is_none()
        && (item.comparison.as_ref()).is_some_and(|comparison| comparison.ahead == 0)
        && item.dirty.as_ref().is_some_and(|dirty| dirty.paths == 0)
}

/// What GitHub says became of the pull request of a branch that is still work
/// to go through. Nothing told that a merged one has the branch's last commit:
/// it lacks it, or Git here doesn't have the one that was merged. One that has
/// it leaves only what isn't committed.
pub fn earlier_pull_request(item: &Item) -> Option<String> {
    let pull_request = item.pull_request.as_ref()?;
    if pull_request.contains_local_head {
        return finished_because(item);
    }
    let number = pull_request.number;
    match pull_request.state {
        PullRequestState::Merged => Some(format!(
            "#{number} was merged, maybe without every commit here"
        )),
        PullRequestState::Closed => Some(format!("#{number} was closed without merging")),
        PullRequestState::Open => None,
    }
}

fn open_pull_request(item: &Item) -> bool {
    open_number(item).is_some()
}

/// The number of the open pull request `item` is in, if it is in one.
pub fn open_number(item: &Item) -> Option<u64> {
    let pull_request = item.pull_request.as_ref()?;
    (pull_request.state == PullRequestState::Open).then_some(pull_request.number)
}

fn of_item(
    index: usize,
    item: &Item,
    filed: Option<(usize, &Candidate)>,
    filed_summary: Option<&str>,
) -> Row {
    let pull_request = open_pull_request(item);
    // A pull request's title was written last, and for others to read.
    let title = filed
        .filter(|(_, candidate)| item.pull_request.is_none() && is_open(&candidate.state))
        .map(|(_, candidate)| candidate.title.as_str())
        .or_else(|| item.words())
        .map_or_else(
            || match &item.branch {
                Some(branch) => in_words(branch),
                None => crate::work_ui::name(item).to_owned(),
            },
            str::to_owned,
        );
    let uncommitted = item.dirty.as_ref().map_or(0, |dirty| dirty.paths);
    let size = item.size().unwrap_or(Size {
        files: u64::from(uncommitted),
        ..Size::default()
    });
    let search = search_text(
        &title,
        summary(Some(item), filed_summary),
        item,
        pull_request,
    );
    Row {
        card: CardRef::of(item),
        item: Some(index),
        filed: filed.map(|(index, _)| index),
        title,
        namesake: false,
        default_branch: false,
        pull_request,
        only_agent: false,
        fold: (item.column == Column::Stale).then_some(Fold::Old),
        worked_on: item.has_live_agent() || item.sessions.iter().any(waits_for_person),
        stopped: item.sessions.iter().any(is_stopped),
        touched_ms: item.touched_at_unix_ms().unwrap_or_default(),
        size,
        search,
    }
}

/// A filed candidate the board has no card for.
fn of_candidate(
    index: usize,
    candidate: &Candidate,
    summary: Option<&str>,
    old_before: u64,
) -> Row {
    let branch = crate::work::branch_display(&crate::work::branch_name(&candidate.branch));
    Row {
        card: card(candidate),
        item: None,
        filed: Some(index),
        title: candidate.title.clone(),
        namesake: false,
        default_branch: false,
        pull_request: false,
        only_agent: false,
        fold: (candidate.updated_ms < old_before).then_some(Fold::Old),
        worked_on: false,
        stopped: false,
        touched_ms: candidate.updated_ms,
        size: Size::default(),
        search: [
            candidate.title.as_str(),
            summary.unwrap_or_default(),
            &branch,
            "local",
        ]
        .join("\n")
        .to_lowercase(),
    }
}

/// What a query is matched against, one fact per line so that no word spans
/// two.
fn search_text(title: &str, summary: Option<&str>, item: &Item, open: bool) -> String {
    let mut facts = vec![title.to_owned(), item.project_name.clone()];
    facts.extend(summary.map(str::to_owned));
    facts.extend(item.branch.clone());
    // Its folder, where that isn't named for the branch.
    facts.extend(
        (item.worktree.as_ref())
            .and_then(|worktree| worktree.path.file_name())
            .map(|folder| folder.to_string_lossy().into_owned()),
    );
    match &item.pull_request {
        Some(pull_request) => facts.push(format!(
            "#{} {}",
            pull_request.number,
            if pull_request.draft {
                "draft pull request"
            } else {
                "pull request"
            }
        )),
        None => facts.push("local".to_owned()),
    }
    if !open && item.pull_request.is_some() {
        facts.push("local".to_owned());
    }
    if let Some(ticket) = &item.linear {
        facts.extend(ticket.identifier.clone());
        facts.extend(ticket.title.clone());
    }
    for session in &item.sessions {
        facts.extend(session.title.clone());
        facts.extend(session.provider.map(|provider| provider.label().to_owned()));
    }
    facts.join("\n").to_lowercase()
}

/// A branch's name read as words, for work nobody has said anything about:
/// `feat/webhook-retries` is "Webhook retries".
fn in_words(branch: &str) -> String {
    let last = branch.rsplit('/').next().unwrap_or(branch);
    let words = last
        .split(['-', '_'])
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let mut letters = words.chars();
    match letters.next() {
        Some(first) => first.to_uppercase().chain(letters).collect(),
        None => branch.to_owned(),
    }
}

/// Marks the rows of one project that go by the same words. A finished one
/// is apart from the work that goes on.
fn tell_namesakes_apart(rows: &mut [Row]) {
    fn words(row: &Row) -> (&Path, bool, &str) {
        let project = row.card.project.as_path();
        (project, row.is_finished(), row.title.as_str())
    }
    let mut count: HashMap<_, u32> = HashMap::with_capacity(rows.len());
    for row in &*rows {
        *count.entry(words(row)).or_default() += 1;
    }
    let shared: Vec<bool> = rows.iter().map(|row| count[&words(row)] > 1).collect();
    for (row, shared) in rows.iter_mut().zip(shared) {
        row.namesake = shared;
    }
}

/// Whether two boards have the same work, told apart at most by when the
/// projects and GitHub were last read.
pub fn same_work(was: &Board, now: &Board) -> bool {
    let same_forge = |was: &Forge, now: &Forge| match (was, now) {
        (Forge::Synced { error: was, .. }, Forge::Synced { error: now, .. }) => was == now,
        (was, now) => was == now,
    };
    was.stale_after_days == now.stale_after_days
        && was.projects.len() == now.projects.len()
        && was.projects.iter().zip(&now.projects).all(|(was, now)| {
            was.repository == now.repository
                && was.base == now.base
                && was.scan_error == now.scan_error
                && same_forge(&was.forge, &now.forge)
        })
        && was.items == now.items
}

/// What the person narrowed the list to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    /// One project, by its repository, or all of them.
    pub project: Option<PathBuf>,
    pub pull_requests: PullRequestFilter,
    /// Only what an agent is on.
    pub worked_on: bool,
    /// What is typed in the filter field.
    pub query: String,
}

impl Filter {
    /// Whether anything but the project narrows the list.
    pub fn narrows(&self) -> bool {
        self.worked_on
            || self.pull_requests != PullRequestFilter::Any
            || !self.query.trim().is_empty()
    }

    /// How much work it lets through: the old rows, which no count has among
    /// the others, only where there is nothing else.
    pub fn finds(&self, rows: &[Row]) -> usize {
        let (old, current): (Vec<_>, Vec<_>) = rows
            .iter()
            .zip(self.matches(rows))
            .filter(|(row, found)| *found && !row.is_finished())
            .partition(|(row, _)| row.fold.is_some());
        if current.is_empty() {
            old.len()
        } else {
            current.len()
        }
    }

    pub fn has_project(&self, row: &Row) -> bool {
        self.project
            .as_ref()
            .is_none_or(|project| *project == row.card.project)
    }

    fn has_kind(&self, row: &Row) -> bool {
        is_of_kind(row, self.pull_requests)
    }

    /// The rows that match, one answer per row: every word of the query is
    /// in one of a row's facts.
    fn matches(&self, rows: &[Row]) -> Vec<bool> {
        let query = self.query.to_lowercase();
        let words: Vec<_> = query.split_whitespace().collect();
        rows.iter()
            .map(|row| {
                self.has_project(row)
                    && self.has_kind(row)
                    && (row.worked_on || !self.worked_on)
                    && words.iter().all(|word| row.search.contains(word))
            })
            .collect()
    }
}

/// Whether a row is among those `kind` lists. With the pull requests goes what
/// an agent is on or stopped on without one, which would else go on, or need
/// the person, where nothing says so.
fn is_of_kind(row: &Row, kind: PullRequestFilter) -> bool {
    kind.admits(row.pull_request)
        || (kind == PullRequestFilter::With && (row.worked_on || row.stopped))
}

/// The rows of one project, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub project: PathBuf,
    /// By position among the rows.
    pub rows: Vec<usize>,
}

/// The rows the filter lets through, in the order they are listed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    /// Those someone touched lately, by project.
    pub groups: Vec<Group>,
    /// The rest, which a line for each kind at the end folds away.
    old: Vec<usize>,
    finished: Vec<usize>,
}

/// Where each listed row stood, by its card.
#[derive(Debug, Clone, Default)]
pub struct Standing {
    recent: Vec<CardRef>,
    /// Those of [`Self::recent`] that were listed only for their agent.
    for_agent: HashSet<CardRef>,
    folded: HashSet<CardRef>,
}

impl Listing {
    /// Lists `rows`: by project in the projects' own order, the last touched
    /// first, and those untouched for long behind all of them.
    ///
    /// With `standing`, the rows listed before hold their places, whether or
    /// not they still match, and new ones go to the end of their project:
    /// what the person is about to press never moves under them. Old work
    /// someone returns to is new again.
    pub fn of(rows: &[Row], board: &Board, filter: &Filter, standing: Option<&Standing>) -> Self {
        let places: HashMap<&CardRef, usize> = standing
            .into_iter()
            .flat_map(|standing| &standing.recent)
            .enumerate()
            .map(|(place, card)| (card, place))
            .collect();
        let matches = filter.matches(rows);
        let mut recent = Vec::with_capacity(rows.len());
        let mut old = Vec::new();
        let mut finished = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            let stood = || standing.is_some_and(|standing| standing.folded.contains(&row.card));
            match (row.fold, places.get(&row.card)) {
                // An agent that hasn't changed anything ends a turn, and may
                // soon begin another.
                (Some(Fold::Finished), Some(place))
                    if standing.is_some_and(|standing| standing.for_agent.contains(&row.card)) =>
                {
                    recent.push((index, *place));
                }
                // Work that is done with leaves the rest at once.
                (Some(Fold::Finished), _) if matches[index] => finished.push(index),
                (Some(Fold::Finished), _) => {}
                (_, Some(place)) => recent.push((index, *place)),
                (None, None) if matches[index] => recent.push((index, usize::MAX)),
                (Some(Fold::Old), None) if matches[index] || stood() => old.push(index),
                (None | Some(Fold::Old), None) => {}
            }
        }
        // The projects as the sidebar has them, then those not open here.
        let ranks: HashMap<&Path, usize> = board
            .projects
            .iter()
            .enumerate()
            .map(|(rank, project)| (project.repository.as_path(), rank))
            .collect();
        let rank = |row: &Row| {
            ranks
                .get(row.card.project.as_path())
                .copied()
                .unwrap_or(usize::MAX)
        };
        let latest = |index: &usize| {
            let row = &rows[*index];
            (std::cmp::Reverse(row.touched_ms), row.title.as_str())
        };
        recent.sort_by(|(a, a_place), (b, b_place)| {
            let (row_a, row_b) = (&rows[*a], &rows[*b]);
            (rank(row_a), &row_a.card.project, a_place, latest(a)).cmp(&(
                rank(row_b),
                &row_b.card.project,
                b_place,
                latest(b),
            ))
        });
        for folded in [&mut old, &mut finished] {
            folded.sort_by(|a, b| latest(a).cmp(&latest(b)));
        }
        let groups = recent
            .chunk_by(|(a, _), (b, _)| rows[*a].card.project == rows[*b].card.project)
            .map(|group| Group {
                project: rows[group[0].0].card.project.clone(),
                rows: group.iter().map(|(index, _)| *index).collect(),
            })
            .collect();
        Self {
            groups,
            old,
            finished,
        }
    }

    /// The rows the line for `fold` folds away, in order.
    pub fn folded(&self, fold: Fold) -> &[usize] {
        match fold {
            Fold::Old => &self.old,
            Fold::Finished => &self.finished,
        }
    }

    /// Where each row stands now, for the next listing to keep.
    pub fn standing(&self, rows: &[Row]) -> Standing {
        let card = |index: &usize| rows[*index].card.clone();
        Standing {
            recent: self.recent().map(|index| card(&index)).collect(),
            for_agent: self
                .recent()
                .filter(|index| !rows[*index].is_work())
                .map(|index| card(&index))
                .collect(),
            folded: self.old.iter().map(card).collect(),
        }
    }

    /// Whether what is listed is of several projects, so that a row apart
    /// from its project's others says which it is of.
    pub fn several_projects(&self, rows: &[Row]) -> bool {
        let mut projects = self
            .recent()
            .chain(self.old.iter().chain(&self.finished).copied())
            .map(|row| &rows[row].card.project);
        let first = projects.next();
        self.groups.len() > 1 || projects.any(|project| Some(project) != first)
    }

    /// The rows not folded away, in order.
    pub fn recent(&self) -> impl Iterator<Item = usize> + '_ {
        self.groups.iter().flat_map(|group| &group.rows).copied()
    }
}

/// One line of the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Line {
    /// The name of a project, over its rows, by position among the groups.
    Project(usize),
    Row(usize),
    /// How many rows it folds away, or lists below.
    Fold(Fold),
}

/// The list's lines from top to bottom. A project is named only among
/// others, and what is folded away follows its line where that `unfolds`.
pub fn lines(listing: &Listing, unfolds: impl Fn(Fold) -> bool) -> Vec<Line> {
    let mut lines = Vec::new();
    let named = listing.groups.len() > 1;
    for (index, group) in listing.groups.iter().enumerate() {
        if named {
            lines.push(Line::Project(index));
        }
        lines.extend(group.rows.iter().copied().map(Line::Row));
    }
    for fold in Fold::ALL {
        let folded = listing.folded(fold);
        if !folded.is_empty() {
            lines.push(Line::Fold(fold));
            if unfolds(fold) {
                lines.extend(folded.iter().copied().map(Line::Row));
            }
        }
    }
    lines
}

/// How many rows each of the header's choices would show, within the project
/// chosen, before the others narrow them. A row that only holds its place, as
/// one whose agent just ended its turn, counts to the choices made.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub all: usize,
    pub worked_on: usize,
    pub local: usize,
    /// The pull requests, and what else is under way.
    pub open: usize,
}

impl Counts {
    pub fn of(rows: &[Row], filter: &Filter, listing: &Listing) -> Self {
        let mut counts = Self::default();
        let listed: HashSet<usize> = listing.recent().collect();
        for (index, row) in rows.iter().enumerate() {
            let held = listed.contains(&index);
            if !filter.has_project(row) || !(row.fold.is_none() || held) {
                continue;
            }
            counts.all += 1;
            counts.worked_on += usize::from(row.worked_on || (held && filter.worked_on));
            let of_kind =
                |kind| usize::from(is_of_kind(row, kind) || (held && filter.pull_requests == kind));
            counts.local += of_kind(PullRequestFilter::Without);
            counts.open += of_kind(PullRequestFilter::With);
        }
        counts
    }
}

/// How many figures the longest number of each kind has among the rows
/// listed, so that every row gives them the same room.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Figures {
    pub added: u8,
    pub removed: u8,
    pub files: u8,
}

impl Figures {
    pub fn of(rows: &[Row], listing: &Listing) -> Self {
        let mut most = Size::default();
        for index in listing.recent().chain(listing.old.iter().copied()) {
            let size = &rows[index].size;
            most.additions = most.additions.max(size.additions);
            most.deletions = most.deletions.max(size.deletions);
            most.files = most.files.max(size.files);
        }
        Self {
            added: figures(most.additions),
            removed: figures(most.deletions),
            files: figures(most.files),
        }
    }
}

/// How many figures `number` is written with. Zero is left blank.
fn figures(number: u64) -> u8 {
    number.checked_ilog10().map_or(0, |last| last as u8 + 1)
}

#[cfg(test)]
mod tests {
    use super::{
        super::test_support::{HOUR, NOW, board, branch, pull_request},
        *,
    };
    use crate::{
        agent::{ActivityState, Provider},
        candidates::StewardMode,
        model::TerminalId,
        work::{Activity, ActivitySource, Dirty, PullRequest, Session},
    };

    fn candidate(project: &str, branch: &str, title: &str) -> Candidate {
        Candidate {
            id: uuid::Uuid::new_v4(),
            title: title.to_owned(),
            description: String::new(),
            project: format!("/{project}/.git").into(),
            worktree: format!("/trees/{project}-{}", branch.replace('/', "-")).into(),
            branch: branch.to_owned(),
            base_branch: "refs/remotes/origin/main".to_owned(),
            author: None,
            created_ms: NOW - 2 * HOUR,
            updated_ms: NOW - HOUR,
            state: CandidateState::Open,
            channel: None,
            last_viewed_ms: None,
            worktree_gone: false,
            session_ended: false,
        }
    }

    fn titles(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|row| row.title.as_str()).collect()
    }

    /// Each group's titles in order, then the old ones'.
    fn listed(rows: &[Row], listing: &Listing) -> (Vec<Vec<String>>, Vec<String>) {
        let title = |index: &usize| rows[*index].title.clone();
        (
            listing
                .groups
                .iter()
                .map(|group| group.rows.iter().map(title).collect())
                .collect(),
            listing.folded(Fold::Old).iter().map(title).collect(),
        )
    }

    #[test]
    fn the_list_has_work_to_decide_on_and_nothing_else() {
        let mut nothing_of_its_own = branch("atlas", "idea", "Never started", 1);
        nothing_of_its_own.comparison.as_mut().unwrap().ahead = 0;
        let mut merged = branch("atlas", "fix/done", "Done", 1);
        merged.pull_request = Some(PullRequest {
            state: PullRequestState::Merged,
            ..pull_request(4, "Done")
        });
        let mut on_main = branch("atlas", "main", "On main", 1);
        on_main.worktree.as_mut().unwrap().primary = true;
        on_main.comparison.as_mut().unwrap().ahead = 0;
        let mut remote = branch("atlas", "feat/remote", "Remote", 1);
        remote.worktree = None;
        remote.comparison = None;
        remote.pull_request = Some(pull_request(5, "Only on GitHub"));
        let board = board(
            &["atlas"],
            vec![
                branch("atlas", "fix/seam", "Close the seam", 1),
                nothing_of_its_own,
                merged,
                on_main,
                remote,
            ],
        );
        let all = rows(&board, &[], &[]);
        let (finished, rows): (Vec<_>, Vec<_>) = all.into_iter().partition(Row::is_finished);
        assert_eq!(titles(&rows), ["Close the seam", "Only on GitHub"]);
        assert!(!rows[0].pull_request);
        assert!(rows[1].pull_request);
        assert_eq!(titles(&finished), ["Never started", "Done"]);
    }

    /// Worktrees with nothing left to go through are listed after the
    /// branches, to be cleared away, and count as no work.
    #[test]
    fn finished_worktrees_are_among_the_branches_and_no_work() {
        let changeless = |name: &str| {
            let mut item = branch("atlas", name, name, 1);
            item.comparison.as_mut().unwrap().ahead = 0;
            item.dirty = Some(Dirty::default());
            item
        };
        let mut merged = branch("atlas", "fix/done", "Done", 2);
        merged.pull_request = Some(PullRequest {
            state: PullRequestState::Merged,
            ..pull_request(4, "Done")
        });
        let mut primary = changeless("on/primary");
        primary.worktree.as_mut().unwrap().primary = true;
        let mut bare = changeless("no/checkout");
        bare.worktree = None;
        let mut busy = changeless("agent/busy");
        busy.sessions = vec![Session {
            id: TerminalId::new(),
            provider: Some(Provider::Claude),
            title: None,
            state: ActivityState::Working,
            background: None,
            standing: None,
        }];
        // One can be edited after its pull request merged.
        let mut edited = merged.clone();
        edited.dirty = Some(Dirty {
            paths: 2,
            ..Dirty::default()
        });
        assert_eq!(
            finished_because(&edited).as_deref(),
            Some("Merged as #4, but for 2 uncommitted changes")
        );
        let board = board(
            &["atlas"],
            vec![merged, primary, bare, busy, changeless("idea")],
        );
        let rows = rows(&board, &[], &[]);
        let because: Vec<_> = rows
            .iter()
            .map(|row| finished_because(&board.items[row.item.unwrap()]))
            .collect();
        assert_eq!(titles(&rows), ["Done", "agent/busy", "idea"]);
        assert_eq!(
            because,
            [
                Some("Merged as #4".to_owned()),
                Some("No changes yet".to_owned()),
                Some("No changes of its own".to_owned())
            ]
        );
        // An agent at work there is listed for itself, with nothing to clear.
        assert_eq!(
            rows.iter().map(Row::is_finished).collect::<Vec<_>>(),
            [true, false, true]
        );
        assert!(rows.iter().all(|row| !row.is_work()));

        let under = |pull_requests| Filter {
            pull_requests,
            ..Filter::default()
        };
        let branches = under(PullRequestFilter::Without);
        let listing = Listing::of(&rows, &board, &branches, None);
        assert_eq!(listing.folded(Fold::Finished), [2, 0]);
        assert_eq!(
            lines(&listing, |_| false),
            [Line::Row(1), Line::Fold(Fold::Finished)],
            "folded away until asked for"
        );
        assert_eq!(branches.finds(&rows), 1);
        assert_eq!(
            Counts::of(&rows, &branches, &listing),
            Counts {
                all: 1,
                worked_on: 1,
                local: 1,
                open: 1,
            }
        );
        let pull_requests = under(PullRequestFilter::With);
        let listing = Listing::of(&rows, &board, &pull_requests, None);
        assert_eq!(lines(&listing, |_| true), [Line::Row(1)]);
    }

    #[test]
    fn what_was_filed_joins_its_card_and_names_it_until_a_pull_request_does() {
        let mut opened = branch("atlas", "feat/opened", "wip", 1);
        opened.pull_request = Some(pull_request(7, "Opened with its own title"));
        let board = board(
            &["atlas"],
            vec![
                branch("atlas", "fix/seam", "wip", 1),
                opened,
                branch("atlas", "fix/dismissed", "Not wanted", 3),
                branch("atlas", "fix/again", "Wanted after all", 1),
            ],
        );
        let state = |mut candidate: Candidate, state| {
            candidate.state = state;
            candidate
        };
        let older_filing = Candidate {
            created_ms: NOW - 9 * HOUR,
            ..candidate("atlas", "fix/seam", "An earlier filing")
        };
        let candidates = [
            older_filing,
            candidate("atlas", "fix/seam", "Close the seam between tiles"),
            candidate("atlas", "feat/opened", "The filed title"),
            state(
                candidate("atlas", "fix/dismissed", "Not wanted"),
                CandidateState::Discarded,
            ),
            state(
                Candidate {
                    updated_ms: NOW - 2 * HOUR,
                    ..candidate("atlas", "fix/again", "Dismissed too early")
                },
                CandidateState::Discarded,
            ),
            // Its worktree is gone, so the board has no card for it.
            candidate("atlas", "fix/gone", "Filed and tidied away"),
            state(
                candidate("atlas", "fix/finished", "Promoted long ago"),
                CandidateState::Promoted {
                    pull_request: "https://github.com/someone/something/pull/1".to_owned(),
                },
            ),
            // Its project isn't open here.
            state(
                candidate("elsewhere", "fix/other", "In a closed project"),
                CandidateState::Queued {
                    mode: StewardMode::Soft,
                    attempt: uuid::Uuid::new_v4(),
                },
            ),
        ];
        let rows = rows(&board, &candidates, &vec![None; candidates.len()]);
        let mut found: Vec<_> = rows
            .iter()
            .filter(|row| !row.is_finished())
            .map(|row| (row.title.as_str(), row.item, row.filed))
            .collect();
        found.sort_unstable();
        assert_eq!(
            found,
            [
                ("Close the seam between tiles", Some(0), Some(1)),
                ("Filed and tidied away", None, Some(5)),
                ("In a closed project", None, Some(7)),
                ("Opened with its own title", Some(1), Some(2)),
                ("Wanted after all", Some(3), Some(4)),
            ]
        );
        // What was dismissed is no work any more, but a worktree to clear away.
        let finished: Vec<_> = rows.iter().filter(|row| row.is_finished()).collect();
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].title, "Not wanted");
    }

    #[test]
    fn work_without_words_goes_by_its_branch_and_namesakes_are_told_apart() {
        let mut unnamed = branch("atlas", "feat/webhook-retries", "", 1);
        unnamed.subject = None;
        unnamed.comparison = None;
        unnamed.dirty = Some(Dirty {
            paths: 3,
            ..Dirty::default()
        });
        let board = board(
            &["atlas", "comet"],
            vec![
                unnamed,
                branch("atlas", "fix/one", "Fix the build", 1),
                branch("atlas", "fix/two", "Fix the build", 2),
                branch("comet", "fix/three", "Fix the build", 3),
            ],
        );
        let rows = rows(&board, &[], &[]);
        assert_eq!(rows[0].title, "Webhook retries");
        assert_eq!(
            rows[0].size,
            Size {
                files: 3,
                ..Size::default()
            },
            "uncommitted work counts its files"
        );
        assert_eq!(
            rows.iter().map(|row| row.namesake).collect::<Vec<_>>(),
            [false, true, true, false],
            "the same words in another project are no namesake"
        );
        assert_eq!(in_words("--"), "--");
    }

    #[test]
    fn rows_are_listed_by_project_newest_first_with_old_work_at_the_end() {
        let mut old = branch("atlas", "old", "Left alone", 24 * 30);
        old.column = Column::Stale;
        let board = board(
            &["comet", "atlas"],
            vec![
                branch("atlas", "a", "Atlas, earlier", 5),
                branch("comet", "b", "Comet, earlier", 9),
                old,
                branch("atlas", "c", "Atlas, latest", 1),
                branch("comet", "d", "Comet, latest", 2),
            ],
        );
        let rows = rows(&board, &[], &[]);
        let listing = Listing::of(&rows, &board, &Filter::default(), None);
        assert_eq!(
            listed(&rows, &listing),
            (
                vec![
                    vec!["Comet, latest".to_owned(), "Comet, earlier".to_owned()],
                    vec!["Atlas, latest".to_owned(), "Atlas, earlier".to_owned()],
                ],
                vec!["Left alone".to_owned()],
            )
        );
        let folded = lines(&listing, |_| false);
        assert_eq!(folded.len(), 7);
        assert_eq!(folded[0], Line::Project(0));
        assert_eq!(folded[6], Line::Fold(Fold::Old));
        assert_eq!(lines(&listing, |_| true).len(), 8);

        let one = Filter {
            project: Some("/atlas/.git".into()),
            ..Filter::default()
        };
        let listing = Listing::of(&rows, &board, &one, None);
        assert_eq!(
            lines(&listing, |_| false).first(),
            Some(&Line::Row(3)),
            "a single project needs no name over its rows"
        );
    }

    #[test]
    fn a_row_is_summed_up_by_what_was_written_last_for_others_to_read() {
        let mut item = branch("atlas", "fix/seam", "Close the seam", 1);
        assert_eq!(summary(Some(&item), None), None);
        assert_eq!(summary(None, Some("Filed.")), Some("Filed."));
        item.summary = Some("From the first commit.".to_owned());
        assert_eq!(summary(Some(&item), None), Some("From the first commit."));
        assert_eq!(summary(Some(&item), Some("Filed.")), Some("Filed."));
        item.pull_request = Some(pull_request(7, "Close the seam"));
        item.summary = Some("From the pull request.".to_owned());
        assert_eq!(
            summary(Some(&item), Some("Filed.")),
            Some("From the pull request.")
        );
        item.summary = None;
        assert_eq!(summary(Some(&item), Some("Filed.")), Some("Filed."));
    }

    /// An old row stands apart from its project's others, so it says which
    /// project it is of, but only when more than one is listed.
    #[test]
    fn old_rows_count_among_the_projects_listed() {
        let mut old = branch("comet", "old", "Left alone", 24 * 30);
        old.column = Column::Stale;
        let board = board(
            &["atlas", "comet"],
            vec![branch("atlas", "a", "First", 1), old],
        );
        let rows = rows(&board, &[], &[]);
        let several =
            |filter: &Filter| Listing::of(&rows, &board, filter, None).several_projects(&rows);
        assert!(several(&Filter::default()));
        assert!(!several(&Filter {
            project: Some("/comet/.git".into()),
            ..Filter::default()
        }));
    }

    #[test]
    fn rows_hold_their_places_until_the_person_asks_for_another_view() {
        let before = board(
            &["atlas"],
            vec![
                branch("atlas", "a", "First", 1),
                branch("atlas", "b", "Second", 2),
                branch("atlas", "c", "Third", 3),
            ],
        );
        let filter = Filter {
            query: "i".to_owned(),
            ..Filter::default()
        };
        let was = rows(&before, &[], &[]);
        let listing = Listing::of(&was, &before, &filter, None);
        assert_eq!(
            listed(&was, &listing).0,
            [["First".to_owned(), "Third".to_owned()]]
        );
        let standing = listing.standing(&was);

        // Third is touched again, First no longer matches, another branch
        // appears and one was left alone for a week.
        let mut quiet = branch("atlas", "a", "Not the same", 24 * 8);
        quiet.column = Column::Stale;
        let after = board(
            &["atlas"],
            vec![
                branch("atlas", "c", "Third", 0),
                branch("atlas", "d", "Within an hour", 0),
                quiet,
                branch("atlas", "b", "Second", 2),
            ],
        );
        let now = rows(&after, &[], &[]);
        let held = Listing::of(&now, &after, &filter, Some(&standing));
        assert_eq!(
            listed(&now, &held).0,
            [[
                "Not the same".to_owned(),
                "Third".to_owned(),
                "Within an hour".to_owned()
            ]]
        );
        let afresh = Listing::of(&now, &after, &filter, None);
        assert_eq!(
            listed(&now, &afresh).0,
            [["Third".to_owned(), "Within an hour".to_owned()]]
        );
    }

    /// An agent that has changed nothing yet ends a turn, and may soon begin
    /// another: its row waits where it was.
    #[test]
    fn the_row_of_an_agent_stays_as_its_turn_ends() {
        let turn = |state| {
            let mut started = branch("atlas", "started", "Just started", 1);
            started.comparison.as_mut().unwrap().ahead = 0;
            started.sessions = vec![Session {
                id: TerminalId::from_uuid(uuid::Uuid::from_u128(7)),
                provider: None,
                title: None,
                state,
                background: None,
                standing: None,
            }];
            let others = [
                branch("atlas", "a", "First", 0),
                branch("atlas", "b", "Last", 2),
            ];
            board(&["atlas"], [vec![started], others.to_vec()].concat())
        };
        let (at_work, ended) = (turn(ActivityState::Working), turn(ActivityState::Idle));
        let was = rows(&at_work, &[], &[]);
        let filter = Filter::default();
        let listing = Listing::of(&was, &at_work, &filter, None);
        let before = listed(&was, &listing).0;
        assert_eq!(before[0].len(), 3);
        let standing = listing.standing(&was);

        let now = rows(&ended, &[], &[]);
        let held = Listing::of(&now, &ended, &filter, Some(&standing));
        assert_eq!(listed(&now, &held).0, before);
        assert_eq!(Counts::of(&now, &filter, &held).all, 3);
        // It counts to the choices it stands under, and no others.
        let open = Filter {
            pull_requests: PullRequestFilter::With,
            worked_on: true,
            ..Filter::default()
        };
        let stood = Listing::of(&was, &at_work, &open, None).standing(&was);
        let under_open = Listing::of(&now, &ended, &open, Some(&stood));
        let counts = Counts::of(&now, &open, &under_open);
        assert_eq!((counts.worked_on, counts.open), (1, 1));
        assert!(held.finished.is_empty());
        // And through the turns after it.
        let again = Listing::of(&now, &ended, &filter, Some(&held.standing(&now)));
        assert_eq!(listed(&now, &again).0, before);
        let afresh = Listing::of(&now, &ended, &filter, None);
        assert_eq!(afresh.finished.len(), 1);
    }

    #[test]
    fn old_work_someone_returns_to_joins_the_rest() {
        let mut old = branch("atlas", "old", "Left alone", 24 * 30);
        old.column = Column::Stale;
        let before = board(
            &["atlas"],
            vec![branch("atlas", "a", "First", 1), old.clone()],
        );
        let was = rows(&before, &[], &[]);
        let standing = Listing::of(&was, &before, &Filter::default(), None).standing(&was);
        old.column = Column::Active;
        old.last_activity = Some(Activity {
            at_unix_ms: NOW,
            source: ActivitySource::Files,
        });
        let after = board(&["atlas"], vec![old, branch("atlas", "a", "First", 1)]);
        let now = rows(&after, &[], &[]);
        let listing = Listing::of(&now, &after, &Filter::default(), Some(&standing));
        assert_eq!(
            listed(&now, &listing),
            (
                vec![vec!["First".to_owned(), "Left alone".to_owned()]],
                Vec::new()
            )
        );
    }

    #[test]
    fn the_filter_takes_every_word_and_counts_ignore_it() {
        let mut worked_on = branch("atlas", "fix/seam", "Close the seam", 1);
        worked_on.sessions = vec![Session {
            id: TerminalId::new(),
            provider: Some(Provider::Claude),
            title: Some("Rounding tiles".to_owned()),
            state: ActivityState::Working,
            background: None,
            standing: None,
        }];
        let mut reviewed = branch("atlas", "feat/labels", "wip", 2);
        reviewed.summary = Some("Labels stay upright while the map turns.".to_owned());
        reviewed.pull_request = Some(pull_request(48, "Keep labels upright"));
        let board = board(&["atlas"], vec![worked_on, reviewed]);
        let rows = rows(&board, &[], &[]);
        let found = |filter: &Filter| {
            Listing::of(&rows, &board, filter, None)
                .recent()
                .map(|index| rows[index].title.as_str())
                .collect::<Vec<_>>()
        };
        let query = |query: &str| Filter {
            query: query.to_owned(),
            ..Filter::default()
        };
        assert_eq!(found(&query("  MAP labels ")), ["Keep labels upright"]);
        assert_eq!(found(&query("#48")), ["Keep labels upright"]);
        assert_eq!(found(&query("rounding")), ["Close the seam"]);
        assert!(found(&query("map seam")).is_empty());
        assert!(!query("  ").narrows());
        let working = Filter {
            worked_on: true,
            ..Filter::default()
        };
        assert_eq!(found(&working), ["Close the seam"]);
        assert!(working.narrows());
        let kind = |pull_requests| Filter {
            pull_requests,
            ..Filter::default()
        };
        assert_eq!(
            found(&kind(PullRequestFilter::With)),
            ["Close the seam", "Keep labels upright"],
            "what an agent is on is listed with the pull requests"
        );
        assert_eq!(found(&kind(PullRequestFilter::Without)), ["Close the seam"]);
        let local = Filter {
            pull_requests: PullRequestFilter::Without,
            query: "labels".to_owned(),
            ..Filter::default()
        };
        assert!(found(&local).is_empty());
        assert_eq!(local.finds(&rows), 0);
        assert_eq!(query("labels").finds(&rows), 1);
        assert_eq!(
            Counts::of(&rows, &local, &Listing::of(&rows, &board, &local, None)),
            Counts {
                all: 2,
                worked_on: 1,
                local: 1,
                open: 2,
            }
        );
    }

    #[test]
    fn numbers_get_the_room_of_the_longest_listed() {
        assert_eq!([0, 9, 10, 1_234].map(figures), [0, 1, 2, 4]);
        let mut large = branch("atlas", "a", "Large", 1);
        large.size = Some(Size {
            additions: 1_204,
            deletions: 0,
            files: 31,
        });
        let mut small = branch("atlas", "b", "Small", 1);
        small.size = Some(Size {
            additions: 3,
            deletions: 12,
            files: 1,
        });
        let board = board(&["atlas"], vec![large, small]);
        let rows = rows(&board, &[], &[]);
        let figures = |query: &str| {
            let filter = Filter {
                query: query.to_owned(),
                ..Filter::default()
            };
            Figures::of(&rows, &Listing::of(&rows, &board, &filter, None))
        };
        assert_eq!(
            figures(""),
            Figures {
                added: 4,
                removed: 2,
                files: 2
            }
        );
        assert_eq!(
            figures("small"),
            Figures {
                added: 1,
                removed: 2,
                files: 1
            }
        );
    }
}
