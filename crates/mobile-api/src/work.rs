//! Work in progress, as [`Feature::Work`](crate::Feature::Work) serves it:
//! the branches and pull requests of the computer's projects, what each
//! changes, and its pull request's description and checks.

use serde::{Deserialize, Serialize};

use crate::FileChange;

/// What someone could read, change or land: open pull requests, and branches
/// with commits or uncommitted changes of their own; and what was left in a
/// project's main checkout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Work {
    /// Every project the computer follows work in, even with none now.
    pub projects: Vec<WorkProject>,
    /// Last touched first.
    pub items: Vec<WorkItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkProject {
    /// As [`Project::id`](crate::Project::id) names it.
    pub id: String,
    pub name: String,
    /// The computer hasn't read its branches or its pull requests since it
    /// started, so what is listed isn't all there is yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reading: bool,
    /// Why what is listed for it may be missing something or out of date, in
    /// words for the person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// A branch or a pull request, or a branch with its pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkItem {
    /// Names the item in requests. A branch keeps it when it gets a pull
    /// request.
    pub id: String,
    /// Its project, by [`WorkProject::id`].
    pub project: String,
    /// What the work is, in the best words there are: its pull request's
    /// title, else what someone filed it as, its first commit's subject, or
    /// what its agent calls it, else its branch's name.
    pub title: String,
    /// The first sentence written about what it does, as plain text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// The branch as it is on the computer; absent for a pull request whose
    /// branch isn't there, and for a checkout that is on none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<WorkPullRequest>,
    /// What its commits change, once the computer has measured it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<WorkSize>,
    /// Files with changes not yet committed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub uncommitted: u32,
    /// The computer has commits that its pull request lacks.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unpushed: bool,
    /// Unix milliseconds of the last change to it, on the computer or on
    /// GitHub, to the minute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub touched_at: Option<u64>,
    /// Nothing has touched it for as long as the person's settings call
    /// stale, so a client may fold it away.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
    /// The sessions at work in its checkout, by
    /// [`Session::id`](crate::Session::id).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<String>,
    /// What became of its open pull request's conflicts, failed checks and
    /// reviews that ask for changes, once the computer has dealt with them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_back: Option<SentBack>,
    /// What comes next for it, for the person; absent when nothing is under
    /// way and nothing waits, as for a draft no agent is on. A computer that
    /// predates it says it of no item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step: Option<NextStep>,
}

/// What comes next for a piece of work, as every view of the computer says it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextStep {
    pub group: NextStepGroup,
    /// Why it stands there, in the desktop's words; absent when the item says
    /// so itself: by its pull request's review, checks and conflicts, or by its
    /// `sessions`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// What a next step takes, in the order a list shows them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NextStepGroup {
    /// Nothing more happens until the person does something.
    NeedsYou,
    /// Merging is all that is left.
    ReadyToMerge,
    /// It goes on without the person.
    UnderWay,
    #[serde(other)]
    Unknown,
}

/// Whether a pull request's problems went back to its agent, or why they wait
/// for the person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentBack {
    /// In the desktop's words.
    pub text: String,
    /// The person has to do something: its agent can't, or was asked often
    /// enough.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_you: bool,
}

fn is_zero(count: &u32) -> bool {
    *count == 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkSize {
    pub added_lines: u64,
    pub removed_lines: u64,
    pub files: u64,
}

/// What a list shows of a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkPullRequest {
    pub number: u64,
    pub url: String,
    pub state: PullRequestState,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub draft: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewState>,
    /// How many checks are in each state; absent when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<CheckCounts>,
    /// It can't merge without someone resolving conflicts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub conflicts: bool,
    /// Unix milliseconds of the last change to it on GitHub: what
    /// `work.pull_request` read before then may be out of date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestState {
    Open,
    Merged,
    Closed,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewState {
    Approved,
    ChangesRequested,
    /// The repository asks for a review it hasn't had.
    Required,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckCounts {
    pub passed: u32,
    pub failed: u32,
    pub pending: u32,
    pub cancelled: u32,
    pub skipped: u32,
}

/// A pull request as GitHub has it now, as `work.pull_request` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestPage {
    pub number: u64,
    pub url: String,
    pub title: String,
    /// GitHub-flavoured Markdown; empty when it has none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    pub state: PullRequestState,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub draft: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub conflicts: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// The branch it merges, and the one it merges into.
    pub head: String,
    pub base: String,
    /// The commits it is about, for `work.changes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<String>,
    /// Those that failed first, then those still running.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<Check>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub name: String,
    /// The workflow it belongs to, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    pub state: CheckState,
    /// Where its log is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    Failed,
    Pending,
    Passed,
    Cancelled,
    Skipped,
    #[serde(other)]
    Unknown,
}

/// What an item changes, as `work.changes` answers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkChanges {
    /// The commits `files` compares, for `work.file`; absent when the
    /// computer has nothing to compare the item's with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<String>,
    /// Newest first, without merges.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<WorkCommit>,
    /// It has older commits that `commits` leaves out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub more_commits: bool,
    /// What the commits change, by path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileChange>,
    /// What is changed in the checkout and not committed, by path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncommitted: Vec<FileChange>,
    /// How many files the two lists leave out.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub more_files: u32,
    /// How many of `more_files` aren't committed. Sent whenever files are left
    /// out; a computer from before this doesn't say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub more_uncommitted: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkCommit {
    pub id: String,
    pub subject: String,
    /// The message below the subject, cut when very long.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    pub author: String,
    /// Unix milliseconds when it was committed.
    pub at: u64,
}

/// What can be done next with an item, as `work.next` answers. Each offer
/// says all that carrying it out would do, and is absent when there is
/// nothing to do or it can't be done yet.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkNext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<CommitOffer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push: Option<PushOffer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<PullRequestOffer>,
    /// What stands in the way of the rest, in words for the person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<String>,
}

/// The commit that would be made.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitOffer {
    /// Names what is offered, for the request that carries it out.
    pub seen: String,
    pub branch: String,
    /// Every file with changes, by path.
    pub files: Vec<FileChange>,
    /// How many files `files` leaves out.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub more_files: u32,
    /// Those the person or an agent has staged, when that is only part of
    /// the changes, so that they can be committed alone. Empty when they are
    /// too many to list, for [`Self::first_staged`] to say.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub staged: Vec<FileChange>,
    /// In place of `staged` when that leaves some out, which a phone from
    /// before this would take for all of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_staged: Option<FirstStaged>,
}

/// The files a commit of what is staged has, when they are too many to list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirstStaged {
    /// The first of them, by path.
    pub files: Vec<FileChange>,
    /// How many files `files` leaves out.
    pub more_files: u32,
}

/// The push that would be made.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushOffer {
    /// As [`CommitOffer::seen`].
    pub seen: String,
    pub branch: String,
    /// What the remote lacks, newest first, without merges.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<WorkCommit>,
    /// It lacks older commits that `commits` leaves out, or may do where
    /// nothing says what it has.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub more_commits: bool,
    /// How many older ones, without merges, where that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earlier_commits: Option<u32>,
    /// The remote's name on the computer, and where it is, without any
    /// credentials.
    pub remote: String,
    pub address: String,
    pub remote_branch: String,
    /// The remote has no such branch yet, as far as the computer knows.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub creates: bool,
}

/// The pull request that would be opened.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestOffer {
    /// As [`CommitOffer::seen`].
    pub seen: String,
    /// Where it is opened, such as `github.com/acme/shop`.
    pub repository: String,
    /// The branch it merges into, and the one it merges: `owner:branch` when
    /// that is in another repository.
    pub base: String,
    pub head: String,
    /// What its commits say, to begin with.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
}

/// The merge that would be made, or why it can't be now.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeOffer {
    /// As [`CommitOffer::seen`]. Absent exactly when [`Self::held`] says why
    /// it can't be merged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen: Option<String>,
    pub number: u64,
    pub title: String,
    /// Where it is, such as `acme/shop`.
    pub repository: String,
    /// The branch it merges, and the one it merges into.
    pub head: String,
    pub base: String,
    /// The one commit of it that is merged, whole.
    pub commit: String,
    /// What the repository's way of merging is called, such as "Squash and
    /// merge".
    pub verb: String,
    /// What the commit it makes would say. Absent when it makes none, and
    /// the pull request's own commits go in as they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<MergeWords>,
    /// The lines crediting an AI that `message` goes without, for the person
    /// to put back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<String>,
    /// What stands against merging it, each in words for the person, who may
    /// merge anyway.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub against: Vec<String>,
    /// Why it can't be merged now, and what to do about it, in words for the
    /// person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<String>,
    /// It is held only until GitHub says more: asking again may change that.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub again: bool,
    /// It is held because it was merged already.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub merged: bool,
}

/// What the commit a merge makes says.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeWords {
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
}

/// What a commit, a push, a new pull request or a merge came to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkDone {
    /// In words for the person.
    pub text: String,
    /// The page of a pull request that was opened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Whether a listed item is in the steward queue, and how it stands there.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stewarding {
    /// Absent for one that isn't in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<StewardState>,
    /// The same in words, with how far it is to be taken and its place while
    /// it waits.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// What `text` doesn't say: which automation takes or has it, and why it
    /// can't go on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// `work.steward` would put it at the end of the queue.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub can_mark: bool,
    /// `work.unsteward` would take it off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub can_remove: bool,
}

/// How an item stands in the steward queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StewardState {
    Queued,
    Running,
    NeedsYou,
    Finished,
    Failed,
    /// A state from a newer server.
    #[serde(other)]
    Unknown,
}
