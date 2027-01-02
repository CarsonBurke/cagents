//! The Work board: one card per worktree or branch the user is working on,
//! newest activity first, in columns derived from local Git state, sessions
//! and the forge. The daemon owns the facts; the CLI and every window read the
//! same board, so a card cannot sit in different columns in different places.
//!
//! Everything here is plain data shared by all three executables. Deriving a
//! column is a pure function of a card and the clock, so it is decided the same
//! way wherever it is evaluated and can be tested without Git or a daemon.

use std::{
    borrow::Cow,
    ffi::{OsStr, OsString},
    fmt,
    path::PathBuf,
    str::FromStr,
};

use serde::{Deserialize, Serialize};

mod sentence;

pub use sentence::first_sentence;

/// How recent a local change must be for its card to count as active.
pub const ACTIVE_WINDOW_MS: u64 = 3 * 60 * 60 * 1000;
pub const DEFAULT_STALE_AFTER_DAYS: u16 = 7;
pub const MAX_STALE_AFTER_DAYS: u16 = 365;
pub const DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// Board columns, in the order they are presented.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Column {
    /// A session is working or waiting there, or something changed recently.
    Active,
    /// Local commits or changes without a pull request ready for review.
    InProgress,
    /// An open pull request that is not a draft.
    InReview,
    /// Merged, with nothing local beyond what merged: a cleanup candidate.
    Landed,
    /// Nothing happened for longer than the configured number of days.
    Stale,
}

impl Column {
    pub const ALL: [Self; 5] = [
        Self::Active,
        Self::InProgress,
        Self::InReview,
        Self::Landed,
        Self::Stale,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Active => "Active",
            Self::InProgress => "Started",
            Self::InReview => "In review",
            Self::Landed => "Landed",
            Self::Stale => "Stale",
        }
    }

    /// The stable identifier used on the command line and in JSON.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::InProgress => "in_progress",
            Self::InReview => "in_review",
            Self::Landed => "landed",
            Self::Stale => "stale",
        }
    }
}

impl fmt::Display for Column {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for Column {
    type Err = String;

    /// Accepts the identifier with either separator, so `in-review` and
    /// `in_review` both name the same column, and `started`, as the board
    /// shows the column whose identifier is `in_progress`.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let normalized = value.trim().to_ascii_lowercase().replace('-', "_");
        if normalized == "started" {
            return Ok(Self::InProgress);
        }
        Self::ALL
            .into_iter()
            .find(|column| column.as_str() == normalized)
            .ok_or_else(|| {
                format!(
                    "unknown column `{value}`; expected one of active, started (or in-progress), in-review, landed, stale"
                )
            })
    }
}

/// Which projects a request covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Scope {
    All,
    /// An open project by its repository key, its name, or a path inside it.
    Project(PathBuf),
}

/// What identifies a card within its project. A worktree's card is its
/// branch's card, so a pin follows the branch when the worktree is recreated;
/// only a detached worktree is identified by its path.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKey {
    /// A short branch name, such as `fix/login`.
    Branch(String),
    /// A worktree by its path: a detached head, or a second checkout of a
    /// branch another card already shows.
    Worktree(PathBuf),
}

/// A lossless branch identity in the existing text keys. Git forbids `:` in
/// ref names, so a byte-encoded name cannot collide with a UTF-8 branch.
pub fn branch_identity(branch: &OsStr) -> String {
    if let Some(name) = branch.to_str() {
        return name.to_owned();
    }
    format!(":{}", cagents_os::digest::hex(branch.as_encoded_bytes()))
}

/// Decodes a branch key, including a duplicate checkout's optional suffix.
pub fn branch_name(identity: &str) -> OsString {
    let Some(encoded) = identity.strip_prefix(':') else {
        return identity.into();
    };
    let encoded = encoded.split(':').next().unwrap_or_default();
    let bytes = (encoded.len().is_multiple_of(2))
        .then(|| {
            encoded
                .as_bytes()
                .chunks_exact(2)
                .map(|pair| {
                    let pair = std::str::from_utf8(pair).ok()?;
                    u8::from_str_radix(pair, 16).ok()
                })
                .collect::<Option<Vec<_>>>()
        })
        .flatten();
    let Some(bytes) = bytes else {
        return identity.into();
    };
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(bytes)
    }
    #[cfg(not(unix))]
    {
        String::from_utf8(bytes)
            .unwrap_or_else(|_| identity.to_owned())
            .into()
    }
}

/// Whether a byte-encoded identity carries a second checkout's suffix.
fn is_second_checkout(identity: &str) -> bool {
    identity
        .strip_prefix(':')
        .is_some_and(|encoded| encoded.contains(':'))
}

/// Shows valid UTF-8 unchanged and escapes each invalid byte as `\xNN`.
pub fn branch_display(branch: &OsStr) -> String {
    let mut display = String::with_capacity(branch.as_encoded_bytes().len());
    for chunk in branch.as_encoded_bytes().utf8_chunks() {
        display.push_str(chunk.valid());
        for byte in chunk.invalid() {
            use std::fmt::Write;
            write!(&mut display, "\\x{byte:02X}").expect("writing to a String");
        }
    }
    display
}

impl ItemKey {
    /// The durable text form: `branch:NAME` or `worktree:PATH`.
    pub fn storage_key(&self) -> String {
        match self {
            Self::Branch(name) => format!("branch:{name}"),
            Self::Worktree(path) => format!("worktree:{}", path.display()),
        }
    }

    pub fn from_storage_key(value: &str) -> Option<Self> {
        if let Some(name) = value.strip_prefix("branch:") {
            return (!name.is_empty()).then(|| Self::Branch(name.to_owned()));
        }
        value
            .strip_prefix("worktree:")
            .filter(|path| path.starts_with('/'))
            .map(|path| Self::Worktree(PathBuf::from(path)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// The board for `scope`. With `fresh`, the daemon first rescans the
    /// covered projects and polls the forge, within a bounded wait.
    Board { scope: Scope, fresh: bool },
    /// Pins the card named by `item` (a branch name or a worktree path) to a
    /// column, overriding the derived one, or removes its pin with `None`.
    Pin {
        scope: Scope,
        item: String,
        column: Option<Column>,
    },
    /// What removing the worktree of the card named by `item` would lose,
    /// without removing it. With `fetch`, the project's remotes are fetched
    /// first, so work that landed upstream counts as landed.
    RemovalPlan {
        scope: Scope,
        item: String,
        fetch: bool,
    },
    /// Removes a card's worktree, provided its content is still what the
    /// plan with the same token judged.
    Remove(Box<Removal>),
    /// The snapshots earlier removals kept, newest first.
    Snapshots { scope: Scope },
    /// A board interaction names the actual repository and card key.
    PinCard {
        repository: PathBuf,
        key: ItemKey,
        column: Option<Column>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Removal {
    pub scope: Scope,
    pub item: String,
    /// The [`crate::worktree_content::Inspection::token`] of the plan the
    /// user accepted.
    pub token: String,
    pub keep: Keep,
    /// Also delete the branch; allowed only when its work landed.
    pub delete_branch: bool,
}

/// What happens to work only the worktree holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Keep {
    /// Nothing needs keeping: refused when the plan found unsaved work.
    Nothing,
    /// Store the uncommitted work as a snapshot first.
    Snapshot,
    /// Delete it, as the user explicitly chose.
    Discard,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalPlan {
    pub project: PathBuf,
    pub project_name: String,
    /// The card's text form, as the command line names it.
    pub item: String,
    pub inspection: crate::worktree_content::Inspection,
    /// The merged pull request whose head counted as landed.
    pub merged_pull_request: Option<u64>,
}

/// Asks for the removal plan of the card named by `item`, and whether its
/// worktree may go together with others the person doesn't review one by one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanClearing {
    pub scope: Scope,
    pub item: String,
}

/// The answer to [`PlanClearing`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClearingPlan {
    pub plan: RemovalPlan,
    /// Why the worktree stays: removing it would lose something, or it is in
    /// use or was until recently.
    pub stays: Option<String>,
}

/// Asks why the card named by `item` cannot be removed right now, using the
/// daemon's occupancy and process checks for the requesting caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalBlocker {
    pub scope: Scope,
    pub item: String,
}

impl RemovalPlan {
    /// What removal keeps and loses, in a sentence.
    pub fn summary(&self) -> String {
        use crate::worktree_content::Verdict;
        match &self.inspection.verdict {
            Verdict::Landed => format!(
                "Everything landed in {}: removing the worktree loses nothing, and its branch may go too.",
                self.inspection
                    .landed_in
                    .as_deref()
                    .unwrap_or("the default branch")
            ),
            Verdict::CommitsKept => {
                "Nothing uncommitted would be lost, and the branch keeps its commits.".into()
            }
            Verdict::Unsaved {
                uncommitted,
                unreachable,
                beyond_snapshot,
            } => {
                let mut losses = Vec::new();
                if *uncommitted {
                    losses.push("changes that are in no landing target");
                }
                if *unreachable {
                    losses.push("commits no branch or tag holds");
                }
                let mut summary = format!("Removal would lose {}.", losses.join(" and "));
                if *beyond_snapshot {
                    summary.push_str(" A snapshot cannot keep all of it.");
                }
                summary
            }
            Verdict::Blocked(blocker) => format!("Removal is refused: {blocker}."),
        }
    }

    /// Whether removing with `keep` and `delete_branch` is allowed, and why
    /// not. The daemon checks again against the content it removes.
    pub fn permits(&self, keep: Keep, delete_branch: bool) -> Result<(), String> {
        use crate::worktree_content::Verdict;
        match &self.inspection.verdict {
            Verdict::Blocked(blocker) => return Err(format!("Removal is refused: {blocker}")),
            Verdict::Unsaved {
                beyond_snapshot: true,
                ..
            } if keep != Keep::Discard => {
                return Err(
                    "Removal would lose work a snapshot cannot keep, such as filtered files or nested repositories; only an explicit discard removes it"
                        .into(),
                );
            }
            Verdict::Unsaved { .. } if keep == Keep::Nothing => {
                return Err("Removal would lose unsaved work; snapshot or discard it".into());
            }
            Verdict::Landed | Verdict::CommitsKept | Verdict::Unsaved { .. } => {}
        }
        if delete_branch {
            if self.inspection.branch.is_none() {
                return Err("The worktree is detached, so it has no branch to delete".into());
            }
            if self.inspection.verdict != Verdict::Landed {
                return Err("Only a branch whose work landed is deleted with its worktree".into());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Removed {
    pub project: PathBuf,
    pub path: PathBuf,
    pub snapshot: Option<crate::worktree_content::Snapshot>,
    /// The branch deleted with the worktree.
    pub deleted_branch: Option<String>,
    /// Why the branch was kept although its deletion was asked for. The
    /// worktree is removed regardless.
    pub branch_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSnapshot {
    pub project: PathBuf,
    pub project_name: String,
    pub refname: String,
    pub oid: String,
    pub created_at_unix_ms: Option<u64>,
    /// Such as `WIP on fix/login: 0123456789ab`.
    pub subject: String,
    /// The worktree it was taken from.
    pub worktree: Option<PathBuf>,
}

/// Makes the worktree that `snapshot` was taken from again, where it was, with
/// the unsaved work the snapshot keeps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Restore {
    /// The project as [`SavedSnapshot::project`] names it, or any checkout of
    /// its repository.
    pub project: PathBuf,
    /// The snapshot's full ref name.
    pub snapshot: String,
}

/// The answer to [`Restore`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Restored {
    pub path: PathBuf,
    /// The branch it is on, which was made again if it was gone.
    pub branch: Option<String>,
    /// Why it isn't on the branch it was on.
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Board<S> {
    pub generated_at_unix_ms: u64,
    pub stale_after_days: u16,
    pub projects: Vec<Project>,
    /// Newest activity first; see [`sort`].
    pub items: Vec<Item<S>>,
    /// Why Linear could not be asked about some cards' tickets, which those
    /// cards then lack.
    pub linear_unavailable: Option<String>,
}

impl<S: Clone> Board<S> {
    /// The board without when it was assembled and when each fact on it was
    /// read. Two boards alike in this say the same of the work; only one
    /// vouches for it later than the other.
    pub fn without_read_times(&self) -> Self {
        let mut board = self.clone();
        board.generated_at_unix_ms = 0;
        for project in &mut board.projects {
            project.scanned_at_unix_ms = project.scanned_at_unix_ms.map(|_| 0);
            if let Forge::Synced { at_unix_ms, .. } = &mut project.forge {
                *at_unix_ms = 0;
            }
        }
        let reads = board
            .items
            .iter_mut()
            .filter_map(|item| item.pull_request.as_mut()?.read.as_mut());
        for read in reads {
            read.at_unix_ms = 0;
            read.checks_at_unix_ms = 0;
        }
        board
    }
}

impl<S: PartialEq> Board<S> {
    /// Whether `self` and `other` are equal apart from `generated_at_unix_ms`,
    /// without cloning the board.
    pub fn same_except_generated_at(&self, other: &Self) -> bool {
        let Self {
            generated_at_unix_ms: _,
            stale_after_days,
            projects,
            items,
            linear_unavailable,
        } = self;
        *stale_after_days == other.stale_after_days
            && *projects == other.projects
            && *items == other.items
            && *linear_unavailable == other.linear_unavailable
    }

    /// Allocation-free equivalent of
    /// `self.without_read_times() == other.without_read_times()`.
    pub fn same_without_read_times(&self, other: &Self) -> bool {
        let Self {
            generated_at_unix_ms: _,
            stale_after_days,
            projects,
            items,
            linear_unavailable,
        } = self;
        *stale_after_days == other.stale_after_days
            && *linear_unavailable == other.linear_unavailable
            && projects.len() == other.projects.len()
            && items.len() == other.items.len()
            && projects
                .iter()
                .zip(&other.projects)
                .all(|(left, right)| left.same_without_read_times(right))
            && items
                .iter()
                .zip(&other.items)
                .all(|(left, right)| left.same_without_read_times(right))
    }
}

impl Project {
    fn same_without_read_times(&self, other: &Self) -> bool {
        let Self {
            repository,
            name,
            root,
            base,
            scanned_at_unix_ms,
            scan_error,
            forge,
        } = self;
        *repository == other.repository
            && *name == other.name
            && *root == other.root
            && *base == other.base
            && scanned_at_unix_ms.is_some() == other.scanned_at_unix_ms.is_some()
            && *scan_error == other.scan_error
            && forge.same_without_read_times(&other.forge)
    }
}

impl Forge {
    fn same_without_read_times(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Pending, Self::Pending) | (Self::NotGitHub, Self::NotGitHub) => true,
            (Self::Unavailable { reason: left }, Self::Unavailable { reason: right }) => {
                left == right
            }
            (
                Self::Synced {
                    at_unix_ms: _,
                    error: left,
                },
                Self::Synced {
                    at_unix_ms: _,
                    error: right,
                },
            ) => left == right,
            _ => false,
        }
    }
}

impl<S: PartialEq> Item<S> {
    fn same_without_read_times(&self, other: &Self) -> bool {
        let Self {
            project,
            project_name,
            key,
            branch,
            worktree,
            head,
            comparison,
            dirty,
            pull_request,
            linear,
            sessions,
            last_activity,
            error,
            column,
            derived,
            pinned,
            head_comparison,
            subject,
            summary,
            size,
        } = self;
        *project == other.project
            && *project_name == other.project_name
            && *key == other.key
            && *branch == other.branch
            && *worktree == other.worktree
            && *head == other.head
            && *comparison == other.comparison
            && *dirty == other.dirty
            && match (pull_request, &other.pull_request) {
                (Some(left), Some(right)) => left.same_without_read_times(right),
                (None, None) => true,
                _ => false,
            }
            && *linear == other.linear
            && *sessions == other.sessions
            && *last_activity == other.last_activity
            && *error == other.error
            && *column == other.column
            && *derived == other.derived
            && *pinned == other.pinned
            && *head_comparison == other.head_comparison
            && *subject == other.subject
            && *summary == other.summary
            && *size == other.size
    }
}

impl PullRequest {
    fn same_without_read_times(&self, other: &Self) -> bool {
        let Self {
            number,
            title,
            url,
            state,
            draft,
            head_oid,
            contains_local_head,
            checks,
            review,
            updated_at,
            read,
            size,
            created_at,
            mergeable,
        } = self;
        *number == other.number
            && *title == other.title
            && *url == other.url
            && *state == other.state
            && *draft == other.draft
            && *head_oid == other.head_oid
            && *contains_local_head == other.contains_local_head
            && *checks == other.checks
            && *review == other.review
            && *updated_at == other.updated_at
            && match (read, other.read) {
                (
                    Some(Read {
                        at_unix_ms: _,
                        reader: left,
                        checks_at_unix_ms: _,
                    }),
                    Some(Read {
                        at_unix_ms: _,
                        reader: right,
                        checks_at_unix_ms: _,
                    }),
                ) => *left == right,
                (None, None) => true,
                _ => false,
            }
            && *size == other.size
            && *created_at == other.created_at
            && *mergeable == other.mergeable
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    /// The project's key in the shared workspace model (its Git common dir).
    pub repository: PathBuf,
    pub name: String,
    /// The primary checkout, when the repository has one.
    pub root: Option<PathBuf>,
    /// The default branch that ahead/behind counts compare against, such as
    /// `origin/main`.
    pub base: Option<String>,
    pub scanned_at_unix_ms: Option<u64>,
    pub scan_error: Option<String>,
    pub forge: Forge,
}

impl Project {
    /// Whether `branch` is the one work is compared with and lands on, which
    /// `base` names as its remote has it (`origin/main`) or as it is here.
    pub fn is_default_branch(&self, branch: &str) -> bool {
        self.base.as_deref().is_some_and(|base| {
            base == branch
                || base
                    .split_once('/')
                    .is_some_and(|(_, remote_branch)| remote_branch == branch)
        })
    }
}

/// What the board knows from the project's forge. Externally tagged, like
/// every enum on the postcard wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Forge {
    /// Not polled since the daemon started and nothing was retained.
    Pending,
    /// The project has no GitHub remote.
    NotGitHub,
    /// GitHub cannot be read, for example because `gh` is not signed in.
    Unavailable { reason: String },
    /// Pull requests as of `at_unix_ms`. A failed later poll keeps them and
    /// reports `error`, so a flaky network does not empty the board.
    Synced {
        at_unix_ms: u64,
        error: Option<String>,
    },
}

/// The activity a board needs from its application's session representation.
pub trait WorkSession {
    /// Working, waiting for its user, or due to go on by itself once
    /// something it started ends or a turn it scheduled comes due.
    fn is_live(&self) -> bool;

    /// An agent's session, whatever it is doing, rather than a shell.
    fn is_agent(&self) -> bool;

    /// What its agent calls the work, when an agent runs in it.
    fn title(&self) -> Option<&str>;
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item<S> {
    pub project: PathBuf,
    pub project_name: String,
    pub key: ItemKey,
    pub branch: Option<String>,
    pub worktree: Option<Worktree>,
    pub head: Option<Head>,
    /// Commits ahead of and behind the project's default branch.
    pub comparison: Option<Comparison>,
    pub dirty: Option<Dirty>,
    pub pull_request: Option<PullRequest>,
    pub linear: Option<LinearTicket>,
    /// Live sessions whose working directory is inside this worktree.
    pub sessions: Vec<S>,
    pub last_activity: Option<Activity>,
    /// Why this card's worktree status could not be read; its other facts
    /// still stand.
    pub error: Option<String>,
    /// The column shown: the pin when there is one, otherwise `derived`.
    pub column: Column,
    pub derived: Column,
    pub pinned: bool,
    /// How the card's commit compares with its open pull request's head, as
    /// far as Git here can say.
    #[serde(
        default,
        skip_serializing_if = "crate::peer_encoding::before_worktree_head_comparison"
    )]
    pub head_comparison: Option<HeadComparison>,
    /// The subject of the first commit of its own, which says what work
    /// without a pull request is. [`Item::words`] picks between them.
    #[serde(
        default,
        skip_serializing_if = "crate::peer_encoding::before_work_descriptions"
    )]
    pub subject: Option<String>,
    /// What the change does, in the first sentence written about it: in its
    /// pull request's description, else in its first commit's message.
    /// `None` where neither has a sentence.
    #[serde(
        default,
        skip_serializing_if = "crate::peer_encoding::before_work_descriptions"
    )]
    pub summary: Option<String>,
    /// What its own commits change since they left the default branch.
    /// `None` until that has been measured, which a card doesn't wait for,
    /// and for a branch without any. [`Item::size`] picks between this and
    /// what its pull request says.
    #[serde(
        default,
        skip_serializing_if = "crate::peer_encoding::before_work_descriptions"
    )]
    pub size: Option<Size>,
}

/// How much a change adds, removes and touches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Size {
    pub additions: u64,
    pub deletions: u64,
    pub files: u64,
}

impl<S> Item<S> {
    /// What the work is, in the best words anyone gave it: its pull request's
    /// title, else its first commit's subject, else what an agent there calls
    /// it. `None` when nobody has said.
    pub fn words(&self) -> Option<&str>
    where
        S: WorkSession,
    {
        self.pull_request
            .as_ref()
            .map(|pull_request| pull_request.title.as_str())
            .or(self.subject.as_deref())
            .or_else(|| self.sessions.iter().find_map(WorkSession::title))
    }

    /// What to call the work: those [`words`](Self::words), else the name of
    /// its branch or checkout.
    pub fn title(&self) -> Cow<'_, str>
    where
        S: WorkSession,
    {
        self.words()
            .map_or_else(|| self.label().into(), Cow::Borrowed)
    }

    /// How much there is to read: what GitHub counts in its open pull
    /// request, else what its own commits change.
    pub fn size(&self) -> Option<Size> {
        self.pull_request
            .as_ref()
            .filter(|pull_request| pull_request.state == PullRequestState::Open)
            .and_then(|pull_request| pull_request.size)
            .or(self.size)
    }

    /// The name of this work in Git: its branch, else the folder of a linked
    /// checkout whose HEAD is detached. `None` for a detached primary checkout,
    /// whose folder is only the project's own name.
    pub fn git_name(&self) -> Option<&str> {
        if let Some(branch) = &self.branch {
            return Some(branch);
        }
        self.worktree
            .as_ref()
            .filter(|worktree| !worktree.primary)?
            .path
            .file_name()?
            .to_str()
    }

    /// The text that names this card on the command line. A second checkout
    /// of a branch is named by its worktree, as it is for any other branch.
    pub fn label(&self) -> String {
        match &self.key {
            ItemKey::Branch(identity) => match &self.worktree {
                Some(worktree) if is_second_checkout(identity) => {
                    worktree.path.display().to_string()
                }
                _ => branch_display(&branch_name(identity)),
            },
            ItemKey::Worktree(path) => path.display().to_string(),
        }
    }

    pub fn has_live_agent(&self) -> bool
    where
        S: WorkSession,
    {
        self.sessions.iter().any(WorkSession::is_live)
    }

    /// When this work was last touched: the later of what happened here and
    /// the last change to its pull request, such as a review.
    pub fn touched_at_unix_ms(&self) -> Option<u64> {
        self.last_activity.map(|activity| activity.at_unix_ms).max(
            self.pull_request
                .as_ref()
                .and_then(PullRequest::updated_at_unix_ms),
        )
    }

    /// Whether this is work to read, change or land: an open pull request,
    /// or commits or uncommitted changes that no merged or closed pull
    /// request already has. The default branch is what work lands on rather
    /// than work, and a detached head is somebody's only while an agent has
    /// a session there.
    pub fn is_candidate(&self, project: &Project) -> bool
    where
        S: WorkSession,
    {
        if let Some(pull_request) = &self.pull_request {
            if pull_request.state == PullRequestState::Open {
                return true;
            }
            if pull_request.contains_local_head {
                return false;
            }
        }
        let somebodys = match &self.branch {
            // With no default branch to compare with, the primary checkout
            // is on what everything else started from.
            Some(_) if project.base.is_none() => {
                !self.worktree.as_ref().is_some_and(|tree| tree.primary)
            }
            Some(branch) => !project.is_default_branch(branch),
            None => self.sessions.iter().any(WorkSession::is_agent),
        };
        somebodys
            && (self
                .comparison
                .as_ref()
                .is_some_and(|comparison| comparison.ahead > 0)
                || self.dirty.as_ref().is_some_and(|dirty| dirty.paths > 0))
    }

    /// Whether something was left in the project's own checkout that is
    /// [no work](Self::is_candidate) by itself, which its owner may have
    /// forgotten: changes nobody committed, or commits on the default branch
    /// that its remote lacks.
    pub fn is_left_in_main_checkout(&self, project: &Project) -> bool
    where
        S: WorkSession,
    {
        let on_default =
            (self.branch.as_deref()).is_some_and(|branch| project.is_default_branch(branch));
        self.worktree.as_ref().is_some_and(|tree| tree.primary)
            && !self.is_candidate(project)
            && (self.dirty.as_ref().is_some_and(|dirty| dirty.paths > 0)
                || on_default
                    && (self.comparison.as_ref()).is_some_and(|comparison| comparison.ahead > 0))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Worktree {
    pub path: PathBuf,
    pub primary: bool,
    pub locked: bool,
    /// When the worktree directory was created, where the filesystem records it.
    pub created_at_unix_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Head {
    pub oid: String,
    pub committed_at_unix_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comparison {
    pub base: String,
    pub ahead: u32,
    pub behind: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dirty {
    /// Changed paths; an untracked directory counts once.
    pub paths: u32,
    pub conflicted: u32,
    pub newest_modified_at_unix_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub state: PullRequestState,
    pub draft: bool,
    pub head_oid: String,
    /// Whether the pull request's head is the local head or descends from it,
    /// so that nothing local is missing from what the forge has. In a
    /// conversation's list, the local head is that of the worktree listed
    /// with the pull request, whose [`ConversationWorktree::head_comparison`]
    /// says more; without one, nothing local is missing.
    pub contains_local_head: bool,
    pub checks: Option<Checks>,
    pub review: Option<Review>,
    pub updated_at: String,
    /// When and as whom GitHub was read, when both are known, which orders
    /// this with what other readers saw.
    #[serde(
        default,
        skip_serializing_if = "crate::peer_encoding::before_pull_request_reads"
    )]
    pub read: Option<Read>,
    /// What GitHub counts in it, when it said.
    #[serde(
        default,
        skip_serializing_if = "crate::peer_encoding::before_work_descriptions"
    )]
    pub size: Option<Size>,
    /// When it was opened, as RFC 3339, when GitHub said.
    #[serde(
        default,
        skip_serializing_if = "crate::peer_encoding::before_work_descriptions"
    )]
    pub created_at: Option<String>,
    /// Whether it merges into its base without conflicts, when GitHub said;
    /// see [`Self::awaits_merge_answer`].
    #[serde(
        default,
        skip_serializing_if = "crate::peer_encoding::before_work_descriptions"
    )]
    pub mergeable: Option<bool>,
}

/// How long after a push a pull request with no checks may still get some.
const CHECKS_START_WITHIN_MS: u64 = 10 * 60 * 1000;

/// Whether a pull request without checks, which GitHub last saw change at
/// `updated_at_unix_ms`, may still get some. Right after a push, GitHub lists
/// none for a repository that has some. One that changed nobody knows when may.
pub fn checks_may_start(updated_at_unix_ms: Option<u64>, now_unix_ms: u64) -> bool {
    updated_at_unix_ms
        .is_none_or(|updated| now_unix_ms.saturating_sub(updated) <= CHECKS_START_WITHIN_MS)
}

/// The moment GitHub writes as `time`.
pub(crate) fn github_time_unix_ms(time: &str) -> Option<u64> {
    let seconds = crate::timestamp::parse_rfc3339(time)?;
    u64::try_from(seconds).ok()?.checked_mul(1000)
}

/// One read of GitHub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Read {
    /// When it was asked for, by the reader's clock.
    pub at_unix_ms: u64,
    /// Whose credentials it was read with. Reads with other credentials may
    /// see other things, so they never stand in for each other.
    pub reader: u64,
    /// When its checks were last read. GitHub can confirm that a list hasn't
    /// changed, which makes `at_unix_ms` later, but a check that is run again
    /// doesn't change the list. Zero from a daemon that doesn't say.
    #[serde(
        default,
        skip_serializing_if = "crate::peer_encoding::before_check_reads"
    )]
    pub checks_at_unix_ms: u64,
}

impl Read {
    /// A read at `at_unix_ms` under
    /// [`credential_fingerprint`](crate::github_status::credential_fingerprint),
    /// which only a digest of identifies here.
    pub fn new(credential: &str, at_unix_ms: u64) -> Self {
        use sha2::Digest as _;
        let digest = sha2::Sha256::digest(format!("pull request reader\n{credential}"));
        let (prefix, _) = digest.split_first_chunk().expect("a digest is 32 bytes");
        Self {
            at_unix_ms,
            reader: u64::from_le_bytes(*prefix),
            checks_at_unix_ms: at_unix_ms,
        }
    }

    /// This read as another process made it at `at`, in Unix seconds, with
    /// the same credentials, and shared its answer.
    pub fn shared_at(self, at: u64) -> Self {
        let at_unix_ms = at.saturating_mul(1000);
        Self {
            at_unix_ms,
            checks_at_unix_ms: at_unix_ms,
            ..self
        }
    }
}

impl PullRequest {
    /// Whether GitHub was asked if it merges into its base without conflicts
    /// and is still working that out. Every read that asks for its checks
    /// asks that too; one that asked for neither says nothing of either. A
    /// daemon too old to pass the answer on sends no `created_at` either.
    pub fn awaits_merge_answer(&self) -> bool {
        self.state == PullRequestState::Open
            && self.mergeable.is_none()
            && self.checks.is_some()
            && self.created_at.is_some()
    }

    /// Open and not a draft: what the forge asks reviewers to look at.
    pub fn ready(&self) -> bool {
        self.state == PullRequestState::Open && !self.draft
    }

    /// When GitHub last saw it change: a push, a comment, a review or an edit.
    pub fn updated_at_unix_ms(&self) -> Option<u64> {
        github_time_unix_ms(&self.updated_at)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestState {
    Open,
    Closed,
    Merged,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checks {
    pub passed: u32,
    pub failed: u32,
    pub pending: u32,
    pub cancelled: u32,
    pub skipped: u32,
}

impl Checks {
    pub fn outcome(self) -> Option<CheckOutcome> {
        if self.failed > 0 {
            Some(CheckOutcome::Failing)
        } else if self.pending > 0 {
            Some(CheckOutcome::Pending)
        } else if self.cancelled > 0 {
            Some(CheckOutcome::Cancelled)
        } else if self.passed > 0 {
            Some(CheckOutcome::Passing)
        } else if self.skipped > 0 {
            Some(CheckOutcome::Skipped)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckOutcome {
    Passing,
    Pending,
    Failing,
    Cancelled,
    Skipped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Review {
    Approved,
    ChangesRequested,
    Required,
}

/// How a conversation came to be associated with a pull request, strongest
/// first. The order is the ranking: a pull request keeps the strongest
/// relation any of the conversation's activity gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Relation {
    /// `gh pr create` (or a forge tool) printed its URL.
    Created,
    /// A branch was pushed that the pull request is the head of.
    Pushed,
    /// Files were edited in a worktree whose branch the pull request heads.
    Edited,
    /// Its branch was checked out, switched to or added as a worktree.
    CheckedOut,
    /// Merged, edited, closed, reopened or marked ready.
    Updated,
    /// Reviewed or commented on.
    Reviewed,
    /// Only named: a URL or `#N` in prose, or a read-only `gh pr view`.
    Mentioned,
}

impl Relation {
    pub const ALL: [Self; 7] = [
        Self::Created,
        Self::Pushed,
        Self::Edited,
        Self::CheckedOut,
        Self::Updated,
        Self::Reviewed,
        Self::Mentioned,
    ];

    /// Everything stronger than a mention is work the conversation did.
    pub fn worked_on(self) -> bool {
        self != Self::Mentioned
    }

    /// Whether it wrote the pull request's changes. Whoever last did holds
    /// the pull request; looking at it or deciding about it holds nothing.
    pub fn holds(self) -> bool {
        matches!(self, Self::Created | Self::Pushed | Self::Edited)
    }

    /// The word it is stored and reported by.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Pushed => "pushed",
            Self::Edited => "edited",
            Self::CheckedOut => "checked_out",
            Self::Updated => "updated",
            Self::Reviewed => "reviewed",
            Self::Mentioned => "mentioned",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Created => "Created",
            Self::Pushed => "Pushed",
            Self::Edited => "Edited",
            Self::CheckedOut => "Checked out",
            Self::Updated => "Updated",
            Self::Reviewed => "Reviewed",
            Self::Mentioned => "Mentioned",
        }
    }
}

/// The pull requests one conversation's agents and user worked on or
/// mentioned, and the worktrees they edited, read from its transcript rather
/// than declared, with what the forge last said about each pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationPullRequests {
    pub generated_at_unix_ms: u64,
    /// The repository of the conversation's project, against which `#N`
    /// resolves; others are named in full.
    pub repository: Option<crate::github_identity::GitHubRepoKey>,
    /// Worked-on first, strongest relation first, then most recent.
    pub pull_requests: Vec<ConversationPullRequest>,
    pub transcript: TranscriptCoverage,
    /// Why some pull requests could not be read from GitHub, which then
    /// show what was last read about them.
    pub forge_error: Option<String>,
    /// The project's worktrees the conversation edited files in, most
    /// recently edited first.
    #[serde(default)]
    pub worktrees: Vec<ConversationWorktree>,
    /// The issues the conversation named by number, as GitHub last said of
    /// them, most recently named first. GitHub numbers issues and pull
    /// requests together, so `#N` may be either; only these and the pull
    /// requests above are what one names.
    #[serde(
        default,
        skip_serializing_if = "crate::peer_encoding::before_conversation_issues"
    )]
    pub issues: Vec<ConversationIssue>,
}

/// An issue a conversation named, as GitHub last said of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationIssue {
    pub repository: crate::github_identity::GitHubRepoKey,
    pub number: u64,
    pub title: String,
    pub url: String,
    pub state: IssueState,
    pub author: Option<String>,
    /// When GitHub last saw it change, as RFC 3339.
    pub updated_at: String,
    /// When GitHub was read about it.
    pub observed_at_unix_ms: Option<u64>,
}

/// Where an issue stands, as GitHub's issue page says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueState {
    Open,
    /// Closed as completed, or closed without a reason, which GitHub shows
    /// the same way.
    Completed,
    NotPlanned,
    Duplicate,
}

impl IssueState {
    /// GitHub's `state` and `stateReason`. `None` for a state this build
    /// doesn't know.
    pub fn of_github(state: &str, reason: Option<&str>) -> Option<Self> {
        match (state, reason) {
            ("OPEN", _) => Some(Self::Open),
            ("CLOSED", Some("NOT_PLANNED")) => Some(Self::NotPlanned),
            ("CLOSED", Some("DUPLICATE")) => Some(Self::Duplicate),
            ("CLOSED", _) => Some(Self::Completed),
            _ => None,
        }
    }
}

/// A worktree of the conversation's project that its agents edited.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationWorktree {
    pub path: std::path::PathBuf,
    /// The branch checked out there when the list was built.
    pub branch: Option<String>,
    /// Every edit there came from a subagent the conversation started.
    pub by_subagent: bool,
    /// Uncommitted changed paths, untracked ones included; `None` until the
    /// worktree's status has been read.
    #[serde(default)]
    pub changed_paths: Option<u32>,
    /// Lines its uncommitted changes to tracked files add and remove.
    #[serde(default)]
    pub diff: Option<DiffStat>,
    /// The number of the listed pull request, in the list's repository, that
    /// the conversation worked on here: the one its branch heads, or, for a
    /// branch heading none, an open one the conversation named whose head
    /// its branch was made from. The same work, which the list shows once.
    #[serde(default)]
    pub pull_request: Option<u64>,
    /// When its files or commits last changed, as the Work board dates a
    /// card (see [`last_activity`]), without its sessions' activity: an
    /// agent at work there changes files, while one reading or waiting
    /// changes nothing. `None` until the worktree's status has been read.
    #[serde(default)]
    pub last_activity_unix_ms: Option<u64>,
    /// How its commit compares with the head of the open pull request it is
    /// listed with, as far as Git here can say. `None` without one, or
    /// before Git has said anything.
    #[serde(
        default,
        skip_serializing_if = "crate::peer_encoding::before_worktree_head_comparison"
    )]
    pub head_comparison: Option<HeadComparison>,
}

/// A worktree's commit against its pull request's head.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadComparison {
    /// It has commits the pull request's head lacks: committed here, not
    /// pushed to it. `None` while that is not known.
    pub unpushed: Option<bool>,
    /// The pull request's head has commits it lacks: pushed by someone else,
    /// or from elsewhere, and not pulled here. A head Git here does not have
    /// yet is one. `None` while that is not known.
    pub unpulled: Option<bool>,
}

impl HeadComparison {
    pub fn unpushed(&self) -> bool {
        self.unpushed == Some(true)
    }

    pub fn unpulled(&self) -> bool {
        self.unpulled == Some(true)
    }
}

/// Lines a change adds and removes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffStat {
    pub additions: u64,
    pub deletions: u64,
}

/// One check on a pull request's head, as GitHub buckets it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub name: String,
    /// The workflow it belongs to, when GitHub names one.
    pub workflow: String,
    pub state: CheckState,
    /// Its details page.
    pub url: String,
}

/// Ordered from what most needs attention: a failure, then a check still
/// running, then a cancelled one, which leaves its pull request unproven
/// though nothing failed, then passes and skips.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    Failed,
    Pending,
    Cancelled,
    Passed,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationPullRequest {
    pub repository: crate::github_identity::GitHubRepoKey,
    pub number: u64,
    pub relation: Relation,
    /// Only agents of the conversation did that: its subagents, or ones it
    /// started.
    pub by_subagent: bool,
    /// The head of the branch checked out where the conversation works.
    pub current_branch: bool,
    /// What GitHub last said; `None` until it has answered once.
    pub pull_request: Option<PullRequest>,
    pub observed_at_unix_ms: Option<u64>,
    /// Lines the pull request adds and removes, when GitHub said.
    #[serde(default)]
    pub diff: Option<DiffStat>,
    /// Its head's checks, failing first, when GitHub listed them.
    #[serde(default)]
    pub checks: Vec<Check>,
    /// Files the pull request changes, when GitHub said.
    #[serde(
        default,
        skip_serializing_if = "crate::peer_encoding::before_conversation_pull_request_files"
    )]
    pub changed_files: Option<u64>,
}

impl ConversationPullRequest {
    pub fn url(&self) -> String {
        match &self.pull_request {
            Some(pull_request) => pull_request.url.clone(),
            None => self.repository.pull_request_url(self.number),
        }
    }
}

/// How much of the conversation's transcript the list was read from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self", rename_all = "snake_case")]
pub enum TranscriptCoverage {
    /// Every line the provider has written so far, which is none while
    /// the conversation has reported no ID or written no transcript.
    Complete,
    /// Not read yet: the first read has not run, or it has not reached the
    /// end of what is there.
    Pending,
    /// The transcript is larger than the reader's budget; its newest part
    /// was read.
    Partial,
    /// This provider's transcripts are not read.
    Unsupported,
    Unavailable {
        reason: String,
    },
    /// The available transcript was read and contained no references that
    /// could still add an issue or pull request to the list.
    Empty {
        partial: bool,
    },
}

impl Serialize for TranscriptCoverage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let coverage = match self {
            Self::Empty { partial }
                if crate::peer_encoding::encoding_before(
                    crate::peer_encoding::EMPTY_CONVERSATION_REFERENCES,
                ) =>
            {
                if *partial {
                    &Self::Partial
                } else {
                    &Self::Complete
                }
            }
            coverage => coverage,
        };
        Self::serialize(coverage, serializer)
    }
}

impl<'de> Deserialize<'de> for TranscriptCoverage {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::deserialize(deserializer)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearTicket {
    /// Such as `TEAM-123`. An explicit link stores only Linear's issue id, so
    /// its identifier is absent until the daemon has resolved it once.
    pub identifier: Option<String>,
    pub title: Option<String>,
    pub url: Option<String>,
    pub source: TicketSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TicketSource {
    /// The worktree's explicit `cagents linear link`.
    Link,
    /// Read from a Linear-style branch name such as `user/team-123-title`
    /// and confirmed by Linear. Display only: it never authorizes acting on
    /// the ticket.
    BranchName,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activity {
    pub at_unix_ms: u64,
    pub source: ActivitySource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivitySource {
    /// The newest commit of the branch's own work.
    Commit,
    /// The newest modification among uncommitted changes.
    Files,
    /// A session in the worktree was last seen working or waiting.
    Session,
    /// The worktree was created and nothing has happened since.
    Created,
    /// Only the forge knows the branch; its pull request was last updated.
    PullRequest,
}

/// The local facts behind [`Item::last_activity`]: the latest of the HEAD
/// commit, the newest dirty file and the last session activity. The HEAD
/// commit counts only when the branch has commits of its own; on a branch that
/// is still at its base it is someone else's commit. Session activity from
/// before the worktree was created belongs to an earlier checkout at the same
/// path. A worktree's creation stands in until anything else happens.
pub fn last_activity(
    head: Option<&Head>,
    comparison: Option<&Comparison>,
    dirty: Option<&Dirty>,
    session_at_unix_ms: Option<u64>,
    created_at_unix_ms: Option<u64>,
) -> Option<Activity> {
    let own_commit = comparison.is_none_or(|comparison| comparison.ahead > 0);
    [
        head.filter(|_| own_commit)
            .and_then(|head| head.committed_at_unix_ms)
            .map(|at| (at, ActivitySource::Commit)),
        dirty
            .and_then(|dirty| dirty.newest_modified_at_unix_ms)
            .map(|at| (at, ActivitySource::Files)),
        session_at_unix_ms
            .filter(|at| created_at_unix_ms.is_none_or(|created| *at >= created))
            .map(|at| (at, ActivitySource::Session)),
    ]
    .into_iter()
    .flatten()
    .max_by_key(|(at, _)| *at)
    .or_else(|| created_at_unix_ms.map(|at| (at, ActivitySource::Created)))
    .map(|(at_unix_ms, source)| Activity { at_unix_ms, source })
}

/// The column a card belongs in by its facts alone. In order:
///
/// 1. **Active** while a live session there is working or waiting.
/// 2. **Landed** when the pull request merged and nothing local remains beyond
///    it: a worktree's status read clean, and its head is the merged head or
///    an ancestor of it.
/// 3. **Active** when the last local change is within [`ACTIVE_WINDOW_MS`].
/// 4. **Stale** when neither the work here nor its pull request was touched
///    for `stale_after_days`.
/// 5. **In review** with an open, non-draft pull request.
/// 6. **Started** otherwise: commits, changes, drafts and closed drafts.
pub fn derive_column<S: WorkSession>(
    item: &Item<S>,
    now_unix_ms: u64,
    stale_after_days: u16,
) -> Column {
    if item.has_live_agent() {
        return Column::Active;
    }
    // A worktree whose status could not be read is not known to be clean; a
    // branch without one has nothing uncommitted.
    let clean = match &item.dirty {
        Some(dirty) => dirty.paths == 0,
        None => item.worktree.is_none(),
    };
    if clean
        && item.pull_request.as_ref().is_some_and(|pull_request| {
            pull_request.state == PullRequestState::Merged && pull_request.contains_local_head
        })
    {
        return Column::Landed;
    }
    let age = |at_unix_ms: u64| now_unix_ms.saturating_sub(at_unix_ms);
    if item.last_activity.is_some_and(|activity| {
        activity.source != ActivitySource::PullRequest
            && age(activity.at_unix_ms) <= ACTIVE_WINDOW_MS
    }) {
        return Column::Active;
    }
    if item
        .touched_at_unix_ms()
        .is_some_and(|at| age(at) > u64::from(stale_after_days.max(1)) * DAY_MS)
    {
        return Column::Stale;
    }
    if item.pull_request.as_ref().is_some_and(PullRequest::ready) {
        return Column::InReview;
    }
    Column::InProgress
}

/// When, after `now_unix_ms`, the clock alone may next move `item` to
/// another column: once its last activity leaves [`ACTIVE_WINDOW_MS`], and
/// once nothing has touched it for `stale_after_days`. `None` when time can no
/// longer move it. A board need not be assembled again before the earliest of
/// these across its cards unless its facts change.
pub fn column_changes_at<S>(
    item: &Item<S>,
    now_unix_ms: u64,
    stale_after_days: u16,
) -> Option<u64> {
    let active_until = item
        .last_activity
        .filter(|activity| activity.source != ActivitySource::PullRequest)
        .map(|activity| activity.at_unix_ms.saturating_add(ACTIVE_WINDOW_MS));
    let stale_from = item
        .touched_at_unix_ms()
        .map(|at| at.saturating_add(u64::from(stale_after_days.max(1)) * DAY_MS));
    // The thresholds are inclusive, so the column changes a millisecond on.
    [active_until, stale_from]
        .into_iter()
        .flatten()
        .map(|at| at.saturating_add(1))
        .filter(|&at| at > now_unix_ms)
        .min()
}

/// Sets `derived` from the facts and `column` from the pin, if any.
pub fn place<S: WorkSession>(
    item: &mut Item<S>,
    pin: Option<Column>,
    now_unix_ms: u64,
    stale_after_days: u16,
) {
    item.derived = derive_column(item, now_unix_ms, stale_after_days);
    item.pinned = pin.is_some();
    item.column = pin.unwrap_or(item.derived);
}

/// Newest activity first; cards without any known activity last. Ties keep a
/// stable order by project and label so a board does not shuffle on refresh.
pub fn sort<S>(items: &mut [Item<S>]) {
    items.sort_by(|left, right| {
        let at = |item: &Item<S>| item.last_activity.map(|activity| activity.at_unix_ms);
        at(right)
            .cmp(&at(left))
            .then_with(|| left.project_name.cmp(&right.project_name))
            .then_with(|| left.key.cmp(&right.key))
    });
}

/// The Linear identifier a Linear-style branch name carries, such as
/// `TEAM-123` from `fix/team-123-display`. Only the start of the last
/// path segment is read, which is where Linear's suggested names put it, so a
/// trailing date (`browser-20261019`) or a version (`v2-release`) is not one.
pub fn ticket_from_branch(branch: &str) -> Option<String> {
    let segment = branch.rsplit('/').next()?;
    let (team, rest) = segment.split_once('-')?;
    let number = rest.split('-').next()?;
    let team_valid = (2..=7).contains(&team.len())
        && team.starts_with(|c: char| c.is_ascii_alphabetic())
        && team.chars().all(|c| c.is_ascii_alphanumeric());
    let number_valid = (1..=6).contains(&number.len())
        && number.chars().all(|c| c.is_ascii_digit())
        && !number.starts_with('0');
    (team_valid && number_valid).then(|| format!("{}-{number}", team.to_ascii_uppercase()))
}
