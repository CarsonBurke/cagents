//! What the Candidates list shows, worked out from the daemon's board and the
//! candidates filed for review: which cards are work to go through, what each
//! is called, and where each stands.
//!
//! Nothing here draws, or reads a clock or a file. The rows are worked out
//! when the board or the filed candidates change and put in order when the
//! person asks for another view of them, so drawing one only looks things up.

use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use crate::{
    candidates::{Candidate, State as CandidateState},
    settings::{CandidateGroup, CandidateSort, CandidatesDisplay, PullRequestFilter},
    work::{
        Board, Column, ConversationPullRequest, ConversationPullRequests, DAY_MS, Item, ItemKey,
        PullRequest, PullRequestState, Size,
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
    /// Its pull request, by position in the list of the conversation whose
    /// work is shown, where the board has no card for it: one merged since
    /// its branch was deleted, or of a project that isn't open.
    pub listed: Option<usize>,
    /// What it does, in the best words anyone has for it.
    pub title: String,
    /// Whether other work in its project goes by the same words, so that
    /// only its branch tells it apart.
    pub namesake: bool,
    /// Whether it has an open pull request, rather than being only here. One
    /// only a conversation names counts until it is known to be merged.
    pub pull_request: bool,
    /// The number of its pull request, unless that closed and work went on
    /// since.
    pub number: Option<u64>,
    /// Whether its pull request was merged. Only a conversation's work lists
    /// such, and folds it away.
    pub merged: bool,
    /// Untouched for so long that the list folds it away.
    pub old: bool,
    /// Whether it is among the work shown, which is all of it unless the list
    /// shows one conversation's.
    pub shown: bool,
    /// An agent is at work on it, or waits there for the person.
    pub worked_on: bool,
    /// When it last changed, or zero when nothing says.
    pub touched_ms: u64,
    /// When it was started, or zero when nothing says.
    pub created_ms: u64,
    /// How much there is to read. Work that is not committed yet has only
    /// its files counted.
    pub size: Size,
    search: String,
}

impl Row {
    /// The row's identity among the list's widgets.
    pub fn widget_key(&self) -> u64 {
        self.card.widget_key()
    }

    /// Whether there is anything here to act on together with other work,
    /// rather than only a pull request to open.
    pub fn selectable(&self) -> bool {
        self.listed.is_none()
    }

    /// The pull request that `item`, its card, is listed as. One closed says
    /// nothing of commits made since.
    pub fn stands_for<'a>(&self, item: &'a Item) -> Option<&'a PullRequest> {
        item.pull_request.as_ref().filter(|pull_request| {
            self.pull_request || self.merged || pull_request.contains_local_head
        })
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

/// Every piece of work to go through: the board's candidates, with what was
/// filed about them, and the filed ones the board has no card for.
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
        let is_candidate = projects
            .get(item.project.as_path())
            .is_some_and(|project| item.is_candidate(project));
        if !listed(item, is_candidate, filed.map(|filed| &candidates[filed])) {
            continue;
        }
        let summary = filed.and_then(|filed| summaries.get(filed)?.as_deref());
        rows.push(of_item(
            index,
            item,
            filed.map(|index| (index, &candidates[index])),
            summary,
        ));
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

/// Shows only the work `list` says one conversation did, as the inspector's
/// Work section has it: each pull request it worked on and each worktree it
/// edited for none of them. That includes what no longer is a candidate, and
/// pull requests the board has no card for.
pub fn show_conversation(rows: &mut Vec<Row>, board: &Board, list: &ConversationPullRequests) {
    let mut by_card: HashMap<CardRef, usize> = HashMap::with_capacity(rows.len());
    for (index, row) in rows.iter_mut().enumerate() {
        row.shown = false;
        by_card.insert(row.card.clone(), index);
    }
    let mut by_url: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut by_path: HashMap<&Path, usize> = HashMap::new();
    // Each repository's project, by what its pull requests' addresses begin
    // with.
    let mut projects: HashMap<&str, &Path> = HashMap::new();
    for (index, item) in board.items.iter().enumerate() {
        if let Some(pull_request) = &item.pull_request {
            by_url.entry(&pull_request.url).or_default().push(index);
            if let Some((repository, _)) = pull_request.url.rsplit_once("/pull/") {
                projects.insert(repository, &item.project);
            }
        }
        if let Some(worktree) = &item.worktree {
            by_path.insert(&worktree.path, index);
        }
    }
    let own = list
        .worktrees
        .iter()
        .find_map(|worktree| by_path.get(worktree.path.as_path()))
        .map(|index| board.items[*index].project.as_path());
    let in_own = |row: &ConversationPullRequest| {
        list.repository
            .as_ref()
            .is_some_and(|repository| repository.same_repository(&row.repository))
    };
    let mut show = |rows: &mut Vec<Row>, index: usize| {
        let item = &board.items[index];
        let place = *by_card.entry(CardRef::of(item)).or_insert_with(|| {
            rows.push(Row {
                merged: item
                    .pull_request
                    .as_ref()
                    .is_some_and(|pull_request| pull_request.state == PullRequestState::Merged),
                ..of_item(index, item, None, None)
            });
            rows.len() - 1
        });
        let row = &mut rows[place];
        row.shown = true;
        // Asked for by name, it isn't folded away for its age.
        row.old = false;
    };
    let mut with_pull_request = HashSet::new();
    for (index, row) in list.pull_requests.iter().enumerate() {
        if !row.relation.worked_on() {
            continue;
        }
        if in_own(row) {
            with_pull_request.insert(row.number);
        }
        let url = row.url();
        match by_url.get(url.as_str()) {
            Some(items) => {
                for item in items {
                    show(rows, *item);
                }
            }
            None => {
                let project = url
                    .rsplit_once("/pull/")
                    .and_then(|(repository, _)| projects.get(repository).copied())
                    .or_else(|| own.filter(|_| in_own(row)));
                rows.push(of_listed(index, row, project));
            }
        }
    }
    for worktree in &list.worktrees {
        // The same work as its pull request, which is listed.
        if worktree
            .pull_request
            .is_some_and(|number| with_pull_request.contains(&number))
        {
            continue;
        }
        if let Some(item) = by_path.get(worktree.path.as_path()) {
            show(rows, *item);
        }
    }
    tell_namesakes_apart(rows);
}

/// A pull request a conversation worked on that the board has no card for.
fn of_listed(index: usize, listed: &ConversationPullRequest, project: Option<&Path>) -> Row {
    let pull_request = listed.pull_request.as_ref();
    let state = pull_request.map(|pull_request| pull_request.state);
    let number = listed.number;
    let title = pull_request.map_or_else(
        || format!("Pull request #{number}"),
        |pull_request| pull_request.title.clone(),
    );
    let diff = listed.diff.unwrap_or_default();
    Row {
        search: format!(
            "{title}\n{}\n#{number} pull request",
            listed.repository.name
        )
        .to_lowercase(),
        card: CardRef {
            // A repository that isn't open here has no path. Its name is one
            // no project has, as theirs are absolute.
            project: project.map_or_else(
                || PathBuf::from(&listed.repository.owner).join(&listed.repository.name),
                Path::to_owned,
            ),
            // Git forbids the colon in a branch's name.
            key: ItemKey::Branch(format!("pull:{number}")),
        },
        item: None,
        filed: None,
        listed: Some(index),
        title,
        namesake: false,
        pull_request: state != Some(PullRequestState::Merged),
        number: Some(number),
        merged: state == Some(PullRequestState::Merged),
        old: false,
        shown: true,
        worked_on: false,
        touched_ms: pull_request
            .and_then(PullRequest::updated_at_unix_ms)
            .unwrap_or_default(),
        created_ms: pull_request
            .and_then(PullRequest::created_at_unix_ms)
            .unwrap_or_default(),
        size: Size {
            additions: diff.additions,
            deletions: diff.deletions,
            files: listed.changed_files.unwrap_or_default(),
        },
    }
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

fn open_pull_request(item: &Item) -> bool {
    item.pull_request
        .as_ref()
        .is_some_and(|pull_request| pull_request.state == PullRequestState::Open)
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
        listed: None,
        title,
        namesake: false,
        pull_request,
        number: item
            .pull_request
            .as_ref()
            .filter(|known| pull_request || known.contains_local_head)
            .map(|known| known.number),
        merged: false,
        old: item.column == Column::Stale,
        shown: true,
        worked_on: item.has_live_agent(),
        touched_ms: item.touched_at_unix_ms().unwrap_or_default(),
        created_ms: item
            .worktree
            .as_ref()
            .and_then(|worktree| worktree.created_at_unix_ms)
            .into_iter()
            .chain(
                item.pull_request
                    .as_ref()
                    .and_then(PullRequest::created_at_unix_ms),
            )
            .min()
            .unwrap_or_default(),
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
        listed: None,
        title: candidate.title.clone(),
        namesake: false,
        pull_request: false,
        number: None,
        merged: false,
        old: candidate.updated_ms < old_before,
        shown: true,
        worked_on: false,
        touched_ms: candidate.updated_ms,
        created_ms: candidate.created_ms,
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

/// Marks the rows of one project that go by the same words.
fn tell_namesakes_apart(rows: &mut [Row]) {
    let mut count: HashMap<(&Path, &str), u32> = HashMap::with_capacity(rows.len());
    for row in &*rows {
        *count
            .entry((row.card.project.as_path(), row.title.as_str()))
            .or_default() += 1;
    }
    let shared: Vec<bool> = rows
        .iter()
        .map(|row| count[&(row.card.project.as_path(), row.title.as_str())] > 1)
        .collect();
    for (row, shared) in rows.iter_mut().zip(shared) {
        row.namesake = shared;
    }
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

    /// What is typed alone, without the choices beside it.
    pub fn typed(&self) -> Self {
        Self {
            query: self.query.clone(),
            ..Self::default()
        }
    }

    pub fn has_project(&self, row: &Row) -> bool {
        self.project
            .as_ref()
            .is_none_or(|project| *project == row.card.project)
    }

    /// The rows that match, one answer per row and whether or not it is
    /// among the work shown: every word of the query is in one of a row's
    /// facts.
    pub fn matches(&self, rows: &[Row]) -> Vec<bool> {
        let query = self.query.to_lowercase();
        let words: Vec<_> = query.split_whitespace().collect();
        rows.iter()
            .map(|row| {
                self.has_project(row)
                    && self.pull_requests.admits(row.pull_request || row.merged)
                    && (row.worked_on || !self.worked_on)
                    && words.iter().all(|word| row.search.contains(word))
            })
            .collect()
    }
}

/// What the rows of a group have in common.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GroupKey {
    /// Their project, by its repository.
    Project(PathBuf),
    /// That they have an open pull request, or that they don't.
    Kind { pull_request: bool },
    /// Nothing: they are all there is.
    All,
}

impl GroupKey {
    fn of(row: &Row, by: CandidateGroup) -> Self {
        match by {
            CandidateGroup::Project => Self::Project(row.card.project.clone()),
            CandidateGroup::Kind => Self::Kind {
                pull_request: row.pull_request,
            },
            CandidateGroup::None => Self::All,
        }
    }
}

/// Rows listed together, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub key: GroupKey,
    /// By position among the rows.
    pub rows: Vec<usize>,
}

/// The rows the filter lets through, in the order they are listed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    /// Those someone touched lately.
    pub groups: Vec<Group>,
    /// Those merged, and those untouched for long, which each fold away
    /// behind one line at the end.
    pub merged: Vec<usize>,
    pub old: Vec<usize>,
}

/// Where each listed row stood, by its card.
#[derive(Debug, Clone, Default)]
pub struct Standing {
    recent: Vec<CardRef>,
    folded: HashMap<CardRef, usize>,
}

impl Listing {
    /// Lists `rows` in the groups and the order `display` asks for, the
    /// projects in their own order, and those untouched for long behind all
    /// of them.
    ///
    /// With `standing`, the rows listed before hold their places, whether or
    /// not they still match, and new ones go to the end of their group: what
    /// the person is about to press never moves under them. Old work someone
    /// returns to is new again.
    pub fn of(
        rows: &[Row],
        board: &Board,
        filter: &Filter,
        display: &CandidatesDisplay,
        standing: Option<&Standing>,
    ) -> Self {
        let places: HashMap<&CardRef, usize> = standing
            .into_iter()
            .flat_map(|standing| &standing.recent)
            .enumerate()
            .map(|(place, card)| (card, place))
            .collect();
        let matches = filter.matches(rows);
        let mut recent = Vec::with_capacity(rows.len());
        let mut merged = Vec::new();
        let mut old = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            let matches = matches[index] && row.shown;
            if let Some(place) = places.get(&row.card) {
                recent.push((index, *place));
            } else if row.merged || row.old {
                if matches
                    || standing.is_some_and(|standing| standing.folded.contains_key(&row.card))
                {
                    if row.merged { &mut merged } else { &mut old }.push(index);
                }
            } else if matches {
                recent.push((index, usize::MAX));
            }
        }
        // The projects as the sidebar has them, then those not open here.
        let ranks: HashMap<&Path, usize> = board
            .projects
            .iter()
            .enumerate()
            .map(|(rank, project)| (project.repository.as_path(), rank))
            .collect();
        let rank = |row: &Row| match display.group {
            CandidateGroup::Project => ranks
                .get(row.card.project.as_path())
                .copied()
                .unwrap_or(usize::MAX),
            CandidateGroup::Kind => usize::from(!row.pull_request),
            CandidateGroup::None => 0,
        };
        // Projects that aren't open rank alike, and are told apart by name.
        let group = |a: &Row, b: &Row| {
            rank(a).cmp(&rank(b)).then_with(|| match display.group {
                CandidateGroup::Project => a.card.project.cmp(&b.card.project),
                CandidateGroup::Kind | CandidateGroup::None => Ordering::Equal,
            })
        };
        let order = |a: &usize, b: &usize| order(&rows[*a], &rows[*b], display);
        recent.sort_by(|(a, a_place), (b, b_place)| {
            group(&rows[*a], &rows[*b])
                .then_with(|| a_place.cmp(b_place))
                .then_with(|| order(a, b))
        });
        for folded in [&mut merged, &mut old] {
            let place = |index: &usize| {
                standing
                    .and_then(|standing| standing.folded.get(&rows[*index].card))
                    .copied()
                    .unwrap_or(usize::MAX)
            };
            folded.sort_by(|a, b| place(a).cmp(&place(b)).then_with(|| order(a, b)));
        }
        let groups = recent
            .chunk_by(|(a, _), (b, _)| group(&rows[*a], &rows[*b]).is_eq())
            .map(|group| Group {
                key: GroupKey::of(&rows[group[0].0], display.group),
                rows: group.iter().map(|(index, _)| *index).collect(),
            })
            .collect();
        Self {
            groups,
            merged,
            old,
        }
    }

    /// Where each row stands now, for the next listing to keep.
    pub fn standing(&self, rows: &[Row]) -> Standing {
        let card = |index: &usize| rows[*index].card.clone();
        Standing {
            recent: self.recent().map(|index| card(&index)).collect(),
            folded: self
                .merged
                .iter()
                .chain(&self.old)
                .enumerate()
                .map(|(place, index)| (card(index), place))
                .collect(),
        }
    }

    /// Whether what is listed is of several projects, so that a row apart
    /// from its project's others says which it is of.
    pub fn several_projects(&self, rows: &[Row]) -> bool {
        let mut projects = self.all().map(|row| &rows[row].card.project);
        let first = projects.next();
        projects.any(|project| Some(project) != first)
    }

    /// The rows not folded away, in order.
    pub fn recent(&self) -> impl Iterator<Item = usize> + '_ {
        self.groups.iter().flat_map(|group| &group.rows).copied()
    }

    /// Every row the filter lets through, folded away or not.
    fn all(&self) -> impl Iterator<Item = usize> + '_ {
        self.recent()
            .chain(self.merged.iter().copied())
            .chain(self.old.iter().copied())
    }

    /// The rows `fold` folds away.
    pub fn folded(&self, fold: Fold) -> &[usize] {
        match fold {
            Fold::Merged => &self.merged,
            Fold::Old => &self.old,
        }
    }
}

/// The order of two rows of a group. What nothing is known of comes last
/// whichever way the list is turned.
fn order(a: &Row, b: &Row, display: &CandidatesDisplay) -> Ordering {
    let weight = |row: &Row| {
        let weight = match display.sort {
            CandidateSort::Changed => row.touched_ms,
            CandidateSort::Created => row.created_ms,
            CandidateSort::Size => row.size.additions + row.size.deletions,
        };
        (weight > 0).then_some(weight)
    };
    match (weight(a), weight(b)) {
        (Some(a), Some(b)) if display.reversed => a.cmp(&b),
        (a, b) => b.cmp(&a),
    }
    .then_with(|| a.title.cmp(&b.title))
}

/// Rows that wait behind one line at the end of the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fold {
    Merged,
    Old,
}

/// One line of the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Line {
    /// The name of a group, over its rows, by position among the groups.
    Group(usize),
    Row(usize),
    /// How many rows of a kind there are, folding them away or listing them
    /// below.
    Fold(Fold),
}

/// The list's lines from top to bottom. A group is named only among
/// others, and folded rows follow their line where `unfolds` says so.
pub fn lines(listing: &Listing, unfolds: impl Fn(Fold) -> bool) -> Vec<Line> {
    let mut lines = Vec::new();
    let named = listing.groups.len() > 1;
    for (index, group) in listing.groups.iter().enumerate() {
        if named {
            lines.push(Line::Group(index));
        }
        lines.extend(group.rows.iter().copied().map(Line::Row));
    }
    for fold in [Fold::Merged, Fold::Old] {
        let rows = listing.folded(fold);
        if rows.is_empty() {
            continue;
        }
        lines.push(Line::Fold(fold));
        if unfolds(fold) {
            lines.extend(rows.iter().copied().map(Line::Row));
        }
    }
    lines
}

/// How many rows each of the header's choices would show, within the project
/// chosen, before the others narrow them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub all: usize,
    pub worked_on: usize,
    pub local: usize,
    pub pull_requests: usize,
}

impl Counts {
    pub fn of(rows: &[Row], filter: &Filter) -> Self {
        let mut counts = Self::default();
        for row in rows
            .iter()
            .filter(|row| row.shown && !row.old && !row.merged && filter.has_project(row))
        {
            counts.all += 1;
            counts.worked_on += usize::from(row.worked_on);
            if row.pull_request {
                counts.pull_requests += 1;
            } else {
                counts.local += 1;
            }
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
    pub number: u8,
}

impl Figures {
    pub fn of(rows: &[Row], listing: &Listing) -> Self {
        let mut most = Size::default();
        let mut number = 0;
        for index in listing.all() {
            number = number.max(rows[index].number.unwrap_or_default());
            let size = &rows[index].size;
            most.additions = most.additions.max(size.additions);
            most.deletions = most.deletions.max(size.deletions);
            most.files = most.files.max(size.files);
        }
        Self {
            added: figures(most.additions),
            removed: figures(most.deletions),
            files: figures(most.files),
            number: figures(number),
        }
    }
}

/// How many figures `number` is written with. Zero is left blank.
fn figures(number: u64) -> u8 {
    number.checked_ilog10().map_or(0, |last| last as u8 + 1)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::{
        agent::{ActivityState, Provider},
        candidates::StewardMode,
        github_identity::GitHubRepoKey,
        model::TerminalId,
        work::{
            Activity, ActivitySource, Comparison, ConversationWorktree, Dirty, Forge, Head,
            Project, Relation, Session, TranscriptCoverage, Worktree,
        },
    };

    pub const NOW: u64 = 1_800_000_000_000;
    const HOUR: u64 = 60 * 60 * 1000;
    const DISPLAY: CandidatesDisplay = CandidatesDisplay {
        sort: CandidateSort::Changed,
        reversed: false,
        group: CandidateGroup::Project,
        properties: std::collections::BTreeMap::new(),
    };

    fn project(name: &str) -> Project {
        Project {
            repository: format!("/{name}/.git").into(),
            name: name.to_owned(),
            root: Some(format!("/{name}").into()),
            base: Some("origin/main".to_owned()),
            scanned_at_unix_ms: Some(NOW),
            scan_error: None,
            forge: Forge::NotGitHub,
        }
    }

    /// A branch of `project` with two commits, last touched `hours` ago.
    pub fn branch(project: &str, name: &str, subject: &str, hours: u64) -> Item {
        Item {
            project: format!("/{project}/.git").into(),
            project_name: project.to_owned(),
            key: ItemKey::Branch(name.to_owned()),
            branch: Some(name.to_owned()),
            worktree: Some(Worktree {
                path: format!("/trees/{project}-{}", name.replace('/', "-")).into(),
                primary: false,
                locked: false,
                created_at_unix_ms: None,
            }),
            head: Some(Head {
                oid: "a".repeat(40),
                committed_at_unix_ms: Some(NOW - hours * HOUR),
            }),
            comparison: Some(Comparison {
                base: "origin/main".to_owned(),
                ahead: 2,
                behind: 0,
            }),
            dirty: None,
            pull_request: None,
            linear: None,
            sessions: Vec::new(),
            last_activity: Some(Activity {
                at_unix_ms: NOW - hours * HOUR,
                source: ActivitySource::Commit,
            }),
            error: None,
            column: Column::InProgress,
            derived: Column::InProgress,
            pinned: false,
            head_comparison: None,
            subject: Some(subject.to_owned()),
            summary: None,
            size: None,
            record: Default::default(),
        }
    }

    pub fn pull_request(number: u64, title: &str) -> PullRequest {
        PullRequest {
            number,
            title: title.to_owned(),
            url: format!("https://github.com/someone/something/pull/{number}"),
            state: PullRequestState::Open,
            draft: false,
            head_oid: "a".repeat(40),
            contains_local_head: true,
            checks: None,
            review: None,
            updated_at: "2026-12-01T00:00:00Z".to_owned(),
            read: None,
            size: None,
            created_at: None,
            mergeable: None,
        }
    }

    pub fn board(projects: &[&str], items: Vec<Item>) -> Board {
        Board {
            generated_at_unix_ms: NOW,
            stale_after_days: 7,
            projects: projects.iter().map(|name| project(name)).collect(),
            items,
            linear_unavailable: None,
        }
    }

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

    /// A pull request a conversation opened in `repository`, as its list has
    /// it.
    pub fn opened(repository: &str, pull_request: PullRequest) -> ConversationPullRequest {
        ConversationPullRequest {
            repository: GitHubRepoKey::new("github.com", None, "someone", repository).unwrap(),
            number: pull_request.number,
            relation: Relation::Created,
            by_subagent: false,
            current_branch: false,
            pull_request: Some(PullRequest {
                url: format!(
                    "https://github.com/someone/{repository}/pull/{}",
                    pull_request.number
                ),
                ..pull_request
            }),
            observed_at_unix_ms: Some(NOW),
            diff: None,
            checks: Vec::new(),
            changed_files: None,
        }
    }

    /// A worktree a conversation edited, whose branch heads `pull_request`.
    pub fn edited(item: &Item, pull_request: Option<u64>) -> ConversationWorktree {
        ConversationWorktree {
            path: item.worktree.as_ref().unwrap().path.clone(),
            branch: item.branch.clone(),
            by_subagent: false,
            changed_paths: None,
            diff: None,
            pull_request,
            last_activity_unix_ms: None,
            head_comparison: None,
        }
    }

    /// What a conversation of the repository `something` did.
    pub fn conversation(
        pull_requests: Vec<ConversationPullRequest>,
        worktrees: Vec<ConversationWorktree>,
    ) -> ConversationPullRequests {
        ConversationPullRequests {
            generated_at_unix_ms: NOW,
            repository: Some(
                GitHubRepoKey::new("github.com", None, "someone", "something").unwrap(),
            ),
            pull_requests,
            transcript: TranscriptCoverage::Complete,
            forge_error: None,
            worktrees,
            issues: Vec::new(),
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
            listing.old.iter().map(title).collect(),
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
        let rows = rows(&board, &[], &[]);
        assert_eq!(titles(&rows), ["Close the seam", "Only on GitHub"]);
        assert!(!rows[0].pull_request);
        assert!(rows[1].pull_request);
    }

    #[test]
    fn the_list_is_sorted_and_grouped_as_asked_with_the_unknown_last() {
        let sized = |name: &str, project: &str, hours: u64, lines: Option<u64>| {
            let mut item = branch(project, name, name, hours);
            item.size = lines.map(|additions| Size {
                additions,
                deletions: 1,
                files: 1,
            });
            item
        };
        let mut opened = sized("Opened", "atlas", 3, Some(5));
        opened.pull_request = Some(PullRequest {
            created_at: Some("2026-11-30T00:00:00Z".to_owned()),
            ..pull_request(7, "Opened")
        });
        let mut started = sized("Large", "comet", 2, Some(900));
        started.worktree.as_mut().unwrap().created_at_unix_ms = Some(NOW - 2 * HOUR);
        let board = board(
            &["atlas", "comet"],
            vec![opened, started, sized("Unmeasured", "atlas", 1, None)],
        );
        let rows = rows(&board, &[], &[]);
        let groups = |sort, reversed, group| {
            let display = CandidatesDisplay {
                sort,
                reversed,
                group,
                ..DISPLAY
            };
            let listing = Listing::of(&rows, &board, &Filter::default(), &display, None);
            listed(&rows, &listing).0
        };
        let none = CandidateGroup::None;
        assert_eq!(
            groups(CandidateSort::Size, false, none),
            [["Large", "Opened", "Unmeasured"]]
        );
        assert_eq!(
            groups(CandidateSort::Size, true, none),
            [["Opened", "Large", "Unmeasured"]]
        );
        assert_eq!(
            groups(CandidateSort::Created, false, none),
            [["Large", "Opened", "Unmeasured"]]
        );
        assert_eq!(
            groups(CandidateSort::Changed, false, CandidateGroup::Kind),
            [vec!["Opened"], vec!["Unmeasured", "Large"]]
        );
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
        let listing = Listing::of(&rows, &board, &Filter::default(), &DISPLAY, None);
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
        assert_eq!(folded[0], Line::Group(0));
        assert_eq!(folded[6], Line::Fold(Fold::Old));
        assert_eq!(lines(&listing, |_| true).len(), 8);

        let one = Filter {
            project: Some("/atlas/.git".into()),
            ..Filter::default()
        };
        let listing = Listing::of(&rows, &board, &one, &DISPLAY, None);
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
        let several = |filter: &Filter| {
            Listing::of(&rows, &board, filter, &DISPLAY, None).several_projects(&rows)
        };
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
        let listing = Listing::of(&was, &before, &filter, &DISPLAY, None);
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
        let held = Listing::of(&now, &after, &filter, &DISPLAY, Some(&standing));
        assert_eq!(
            listed(&now, &held).0,
            [[
                "Not the same".to_owned(),
                "Third".to_owned(),
                "Within an hour".to_owned()
            ]]
        );
        let afresh = Listing::of(&now, &after, &filter, &DISPLAY, None);
        assert_eq!(
            listed(&now, &afresh).0,
            [["Third".to_owned(), "Within an hour".to_owned()]]
        );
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
        let standing =
            Listing::of(&was, &before, &Filter::default(), &DISPLAY, None).standing(&was);
        old.column = Column::Active;
        old.last_activity = Some(Activity {
            at_unix_ms: NOW,
            source: ActivitySource::Files,
        });
        let after = board(&["atlas"], vec![old, branch("atlas", "a", "First", 1)]);
        let now = rows(&after, &[], &[]);
        let listing = Listing::of(&now, &after, &Filter::default(), &DISPLAY, Some(&standing));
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
        }];
        let mut reviewed = branch("atlas", "feat/labels", "wip", 2);
        reviewed.summary = Some("Labels stay upright while the map turns.".to_owned());
        reviewed.pull_request = Some(pull_request(48, "Keep labels upright"));
        let board = board(&["atlas"], vec![worked_on, reviewed]);
        let rows = rows(&board, &[], &[]);
        let found = |filter: &Filter| {
            Listing::of(&rows, &board, filter, &DISPLAY, None)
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
        let local = Filter {
            pull_requests: PullRequestFilter::Without,
            query: "labels".to_owned(),
            ..Filter::default()
        };
        assert!(found(&local).is_empty());
        assert!(!local.matches(&rows).contains(&true));
        assert!(local.typed().matches(&rows).contains(&true));
        assert_eq!(
            Counts::of(&rows, &local),
            Counts {
                all: 2,
                worked_on: 1,
                local: 1,
                pull_requests: 1
            }
        );
    }

    /// The inspector's Work section counts what the conversation did, wherever
    /// it is and however old: its list here has the same work, once each.
    #[test]
    fn a_conversations_work_is_what_it_did_and_nothing_else() {
        let mut with_pull_request = branch("atlas", "feat/labels", "wip", 1);
        with_pull_request.pull_request = Some(pull_request(48, "Keep labels upright"));
        let mut old = branch("atlas", "fix/seam", "Close the seam", 24 * 30);
        old.column = Column::Stale;
        // Nothing of its own yet, so it is no candidate.
        let mut started = branch("atlas", "idea", "Only started", 1);
        started.comparison.as_mut().unwrap().ahead = 0;
        let list = conversation(
            vec![
                opened("something", pull_request(48, "Keep labels upright")),
                opened(
                    "something",
                    PullRequest {
                        state: PullRequestState::Merged,
                        ..pull_request(41, "Turn the map")
                    },
                ),
                opened("elsewhere", pull_request(7, "In another repository")),
                ConversationPullRequest {
                    pull_request: None,
                    ..opened("something", pull_request(9, "Unread"))
                },
                ConversationPullRequest {
                    relation: Relation::Mentioned,
                    ..opened("something", pull_request(3, "Only named"))
                },
            ],
            vec![
                edited(&with_pull_request, Some(48)),
                edited(&old, None),
                edited(&started, None),
            ],
        );
        let board = board(
            &["atlas"],
            vec![
                branch("atlas", "other", "Someone else's", 1),
                with_pull_request,
                old,
                started,
            ],
        );
        let mut rows = rows(&board, &[], &[]);
        show_conversation(&mut rows, &board, &list);
        let shown = || rows.iter().filter(|row| row.shown);
        let mut titles: Vec<_> = shown().map(|row| row.title.as_str()).collect();
        titles.sort_unstable();
        assert_eq!(
            titles,
            [
                "Close the seam",
                "In another repository",
                "Keep labels upright",
                "Only started",
                "Pull request #9",
                "Turn the map",
            ]
        );
        assert!(shown().all(|row| !row.old), "it was asked for by name");
        let named = |title: &str| rows.iter().find(|row| row.title == title).unwrap();
        assert!(named("Turn the map").merged);
        assert_eq!(
            named("Turn the map").card.project,
            Path::new("/atlas/.git"),
            "a merged pull request is listed with its project's others"
        );
        // GitHub hasn't said what it is, but it is no branch only here.
        let unread = named("Pull request #9");
        assert!(unread.pull_request && !unread.merged);
        let elsewhere = named("In another repository");
        assert_eq!(elsewhere.card.project, Path::new("someone/elsewhere"));
        assert!(elsewhere.pull_request && !elsewhere.selectable());
        assert!(named("Close the seam").selectable());

        // Its project isn't on the board, but is listed after those that are.
        let listing = Listing::of(&rows, &board, &Filter::default(), &DISPLAY, None);
        let projects: Vec<_> = listing
            .groups
            .iter()
            .map(|group| match &group.key {
                GroupKey::Project(project) => project.to_str().unwrap(),
                key => panic!("{key:?}"),
            })
            .collect();
        assert_eq!(projects, ["/atlas/.git", "someone/elsewhere"]);
        assert_eq!(listing.merged.len(), 1);
        assert!(listing.old.is_empty());
        assert_eq!(
            Counts::of(&rows, &Filter::default()).all,
            5,
            "merged work isn't among what is left to do"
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
            Figures::of(&rows, &Listing::of(&rows, &board, &filter, &DISPLAY, None))
        };
        assert_eq!(
            figures(""),
            Figures {
                added: 4,
                removed: 2,
                files: 2,
                number: 0
            }
        );
        assert_eq!(
            figures("small"),
            Figures {
                added: 1,
                removed: 2,
                files: 1,
                number: 0
            }
        );
    }
}
