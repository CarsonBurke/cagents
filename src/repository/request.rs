//! A source-control read or change as a value: what a window asks of the Git
//! that holds its worktree.
//!
//! A window on this computer answers one with its own [`RepositoryService`].
//! A device window sends it to the device, whose daemon answers it with the
//! same service, so a device's Changes panel reads and changes its worktree
//! exactly as a local one does.

use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RepositoryRequest {
    /// [`RepositoryService::snapshot_if_changed`]. Without `files` the reply
    /// leaves out the working-file listing, which only a file browser draws
    /// and which is most of a large worktree's snapshot. With `ignored` as
    /// well it is [`RepositoryService::browsing_snapshot_if_changed`],
    /// answered with [`RepositoryReply::BrowsingSnapshot`].
    Snapshot {
        worktree: PathBuf,
        options: SnapshotOptions,
        previous: Option<SnapshotDigest>,
        files: bool,
        #[serde(default)]
        ignored: bool,
    },
    History(HistoryRequest),
    /// [`RepositoryService::mention_files`]: the files a composer suggests
    /// for an `@` mention in `worktree`, which may be a folder within one.
    MentionFiles {
        worktree: PathBuf,
        previous: Option<MentionFilesDigest>,
    },
    /// The paths one commit changed against its first parent.
    CommitFiles {
        worktree: PathBuf,
        oid: Oid,
        parent: Option<Oid>,
    },
    BranchComparison {
        worktree: PathBuf,
        base_ref: ValidatedRefName,
    },
    Diff(DiffRequest),
    Stage(StageRequest),
    /// A stage the person confirmed although its paths still hold conflict
    /// markers.
    StageWithConflictMarkers(StageRequest),
    Unstage(UnstageRequest),
    /// Stages or unstages some of one file's hunks.
    ApplyIndexPatch(IndexPatchRequest),
    Discard(DiscardRequest),
    Commit {
        request: CommitRequest,
        amend: bool,
        /// The last commit as the person amending it saw it: a different one,
        /// made since, isn't amended. A device from before this ignores it.
        #[serde(default)]
        amends: Option<Oid>,
        /// The checkout as the person saw it: nothing is committed to another
        /// branch, or into a merge or the like begun since. A device from
        /// before this ignores it.
        #[serde(default)]
        shown: Option<ShownCheckout>,
    },
    Push(PushRequest),
    /// [`RepositoryService::push_commit`]. A device from before this refuses
    /// it, rather than push what the branch has by then.
    PushCommit {
        request: PushRequest,
        commit: Oid,
    },
    Abort {
        worktree: PathBuf,
        kind: OperationKind,
    },
    Continue {
        worktree: PathBuf,
        kind: OperationKind,
        message: Option<String>,
        /// The step the person saw, and wrote `message` for. A device from
        /// before this ignores it.
        #[serde(default)]
        shown: Option<ShownStep>,
    },
    Skip {
        worktree: PathBuf,
        kind: OperationKind,
    },
    /// What a project's sidebar shows of GitHub, read through `worktree`'s
    /// remotes, with the repository each of `branches`, a checkout and the
    /// branch it is on, pushes to.
    GitHub {
        worktree: PathBuf,
        revalidate: bool,
        branches: Vec<(PathBuf, String)>,
    },
    /// `gh pr create`, run by the gh that holds the worktree.
    CreatePullRequest {
        worktree: PathBuf,
        request: crate::github::CreatePullRequestRequest,
    },
    /// [`RepositoryService::file_inventory`]: the files an editor pane's
    /// file list shows, with their status, unless unchanged since
    /// `previous`. Appended.
    FileInventory {
        worktree: PathBuf,
        previous: Option<FileInventoryDigest>,
    },
    /// One part of a worktree file an editor pane opens. Appended.
    ReadFile(editor_file::FileReadRequest),
    /// An editor pane's buffer saved over the file it was read from.
    /// Appended.
    WriteFile(editor_file::FileWriteRequest),
    /// One read or change of a pull request's review, answered by the
    /// device's own gh and Git in `worktree`: see [`ReviewOperation`].
    Review {
        worktree: PathBuf,
        operation: ReviewOperation,
    },
    /// [`RepositoryService::work_range`]. Appended.
    WorkRange {
        worktree: PathBuf,
        base: HistoryRevision,
        head: HistoryRevision,
    },
    /// [`Self::Discard`], answered with [`RepositoryReply::Discarded`]. A
    /// device from before it refuses the request, and so discards nothing:
    /// the person was told the discard can be undone. Appended.
    DiscardUndoably(DiscardRequest),
    /// Puts back what the discard `recovery` names took away, answered with
    /// [`RepositoryReply::Discarded`]. Appended.
    RestoreDiscarded {
        worktree: PathBuf,
        recovery: String,
    },
    /// The latest discards that can still be put back, for one whose answer
    /// was lost. Appended.
    SavedDiscards {
        worktree: PathBuf,
    },
    /// The whole message of one commit, as Git stored it. Appended.
    CommitMessage {
        worktree: PathBuf,
        oid: Oid,
    },
    /// Reads what `remote` holds now into its tracking branches. Appended.
    Fetch {
        worktree: PathBuf,
        remote: String,
    },
    /// Fetches `remote` and joins `branch`, the one checked out, with its
    /// upstream. Appended.
    Pull {
        worktree: PathBuf,
        remote: String,
        branch: ValidatedBranchName,
        how: PullHow,
    },
    /// [`RepositoryService::push_remote`]. Appended.
    PushRemote {
        worktree: PathBuf,
        branch: ValidatedBranchName,
    },
    /// [`RepositoryService::push_preview`]. Appended.
    PushPreview {
        request: PushRequest,
        commit: Oid,
        /// Also asks the remote which branch is its default. A device that
        /// doesn't know this leaves it unsaid.
        #[serde(default)]
        default_branch: bool,
    },
    /// What the repository's stash holds, newest first. Appended.
    Stashes {
        worktree: PathBuf,
    },
    /// Puts every change but ignored files aside under `message`. Appended.
    Stash {
        worktree: PathBuf,
        message: String,
    },
    /// Takes `stash` back and out of the list. Appended.
    RestoreStash {
        worktree: PathBuf,
        stash: Oid,
    },
    /// Deletes `stash`. Appended.
    DropStash {
        worktree: PathBuf,
        stash: Oid,
    },
    /// The changes and commits each of `checkouts` holds, for its row in the
    /// sidebar. `worktree` is their project's main one. Appended.
    Statuses {
        worktree: PathBuf,
        checkouts: Vec<PathBuf>,
    },
    /// Makes one side of a conflict the file and its resolution, answered
    /// with [`RepositoryReply::Discarded`]: [`Self::RestoreDiscarded`] puts
    /// the conflict back as it was. A request of its own, so that a device
    /// from before it refuses it. Appended.
    ResolveConflict(ResolveConflictRequest),
    /// [`RepositoryService::in_history`]. Appended.
    InHistory {
        worktree: PathBuf,
        commit: Oid,
    },
    /// Adds an untracked file or folder to the `.gitignore` at the top of its
    /// checkout. Appended.
    AddToGitignore {
        worktree: PathBuf,
        path: RepoPath,
    },
    /// What earlier discards still keep, for a window that wasn't open when
    /// they were made. Appended.
    KeptDiscards {
        worktree: PathBuf,
    },
    /// Leaves the discard `recovery` names out of [`Self::KeptDiscards`] from
    /// now on. Its copies stay as long as they would have. Appended.
    DismissDiscard {
        worktree: PathBuf,
        recovery: String,
    },
    /// [`Self::Abort`], answered with [`RepositoryReply::Aborted`] so the
    /// caller receives the snapshot saved before aborting. A device from
    /// before it refuses the request and aborts nothing. Appended.
    AbortWithSnapshot {
        worktree: PathBuf,
        kind: OperationKind,
    },
    /// Restores uncommitted edits from `snapshot`, saved before an abort,
    /// answered with [`RepositoryReply::Mutation`]. Appended.
    RestoreAbortSnapshot {
        worktree: PathBuf,
        snapshot: String,
    },
}

/// Work put aside in the stash, which all worktrees of a repository share.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stash {
    /// Its commit. Its place in the list changes with every other stash.
    pub oid: Oid,
    /// The commit it was made on (`S^1`), when reported by the backend.
    #[serde(default)]
    pub parent: Option<Oid>,
    /// The root commit holding untracked files (`S^3`), when present.
    #[serde(default)]
    pub untracked: Option<Oid>,
    /// The branch it was made on.
    pub branch: Option<String>,
    /// What the person called it, or else the commit it was made on.
    pub message: String,
    pub unix_seconds: i64,
}

/// How a device's daemon begins its refusal of a request it can't read,
/// which is how one from before a request was added answers it.
pub const UNREADABLE_REQUEST: &str = "The device could not read this request";

/// Whether `error`, a device's refusal, says it predates the request.
pub fn predates_request(error: &str) -> bool {
    error.starts_with(UNREADABLE_REQUEST)
}

/// The answer to a [`RepositoryRequest`], one variant for each kind of
/// result the service returns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RepositoryReply {
    Snapshot(SnapshotRead),
    /// A snapshot read and the worktree's ignored entries, which only
    /// [`WorkingFiles::ignored`] and [`WorkingFiles::ignored_directories`]
    /// hold. Appended: a request that does not ask for them never gets one.
    BrowsingSnapshot {
        read: SnapshotRead,
        ignored: WorkingFiles,
    },
    History(Vec<CommitSummary>),
    Files(Vec<DiffEntry>),
    BranchComparison(BranchComparison),
    Diff(DiffContent),
    Mutation(MutationOutcome),
    Commit(CommitOutcome),
    Push(PushOutcome),
    MentionFiles(MentionFilesRead),
    GitHub(GitHubRead),
    /// What gh made of the request, or why it was not asked.
    PullRequestCreated(Result<crate::github::PullRequestCreationOutcome, String>),
    FileInventory(FileInventoryRead),
    File(editor_file::FileReadReply),
    FileWritten(editor_file::FileWriteOutcome),
    /// What a review's read or change returned, or why it didn't.
    Review(Result<ReviewAnswer, ReviewFailure>),
    /// `None` when either end is a commit the repository lacks, or the two
    /// have no history in common.
    WorkRange(Option<WorkRange>),
    Discarded(Discarded),
    /// Latest first.
    SavedDiscards(Vec<SavedDiscard>),
    CommitMessage(String),
    PushRemote(Option<String>),
    PushPreview(PushPreview),
    Stashes(Vec<Stash>),
    /// The checkouts that could be read, without the changed files' names
    /// and without looking for untracked files.
    Statuses(Vec<(PathBuf, StatusSnapshot)>),
    /// `None` for a commit the repository doesn't have.
    InHistory(Option<bool>),
    KeptDiscards(KeptDiscards),
    DiscardDismissed,
    /// What [`RepositoryRequest::AbortWithSnapshot`] did, with the snapshot
    /// saved before aborting. Appended.
    Aborted(AbortedOperation),
}

/// What aborting a stopped Git operation did, and the snapshot saved before
/// running `git <operation> --abort`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbortedOperation {
    pub outcome: MutationOutcome,
    /// The `refs/cagents/snapshots/...` snapshot saved before aborting, unless
    /// it holds nothing of the user's or the abort changed nothing.
    pub snapshot: Option<crate::worktree_content::Snapshot>,
    /// How many files of the snapshot
    /// [`RepositoryRequest::RestoreAbortSnapshot`] puts back.
    #[serde(default)]
    pub restorable_files: u32,
    /// Files that were in conflict, resolved or not, which restoring leaves in
    /// the snapshot because they don't fit the files from before.
    #[serde(default)]
    pub conflicted: Vec<RepoPath>,
}

/// One discard whose files can be put back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedDiscard {
    /// Names the discard to [`RepositoryRequest::RestoreDiscarded`].
    pub recovery: String,
    pub paths: Vec<RepoPath>,
    /// It chose a side of a conflict, which putting it back opens again.
    #[serde(default)]
    pub conflict: bool,
}

/// The discards nobody has undone or dismissed, latest first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptDiscards {
    pub undoable: Vec<SavedDiscard>,
    pub stranded: Vec<StrandedDiscard>,
}

/// A discard that can't be undone in the worktree it seems to belong to: it
/// was made in another folder at the same path, or in this one at another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrandedDiscard {
    pub saved: SavedDiscard,
    /// The folder that holds its copies.
    pub folder: PathBuf,
    /// What the copy of each of the saved paths is called there.
    pub copies: Vec<String>,
}

/// What a discard or its undo did, and the copies still kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Discarded {
    pub outcome: MutationOutcome,
    /// Names the discard to [`RepositoryRequest::RestoreDiscarded`]. `None`
    /// when nothing it took away is left to put back.
    pub recovery: Option<String>,
    /// [`SavedDiscard::conflict`].
    #[serde(default)]
    pub conflict: bool,
}

impl Discarded {
    /// What an undo can put back, for a discard that saved anything.
    pub fn saved(&self) -> Option<SavedDiscard> {
        Some(SavedDiscard {
            recovery: self.recovery.clone()?,
            paths: self.outcome.applied_paths().to_vec(),
            conflict: self.conflict,
        })
    }

    pub fn nothing_saved(outcome: MutationOutcome) -> Self {
        Self {
            outcome,
            recovery: None,
            conflict: false,
        }
    }
}

/// The answer to [`RepositoryRequest::GitHub`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubRead {
    pub availability: crate::github::GitHubAvailability,
    /// Each checkout asked about whose branch pushes to a GitHub repository.
    pub head_repositories: Vec<(PathBuf, crate::github_identity::GitHubRepoKey)>,
}

impl RepositoryRequest {
    /// The worktree the request reads or changes.
    pub fn worktree(&self) -> &Path {
        match self {
            Self::Snapshot { worktree, .. }
            | Self::MentionFiles { worktree, .. }
            | Self::CommitFiles { worktree, .. }
            | Self::BranchComparison { worktree, .. }
            | Self::Abort { worktree, .. }
            | Self::AbortWithSnapshot { worktree, .. }
            | Self::RestoreAbortSnapshot { worktree, .. }
            | Self::Continue { worktree, .. }
            | Self::Skip { worktree, .. }
            | Self::GitHub { worktree, .. }
            | Self::CreatePullRequest { worktree, .. }
            | Self::FileInventory { worktree, .. }
            | Self::Review { worktree, .. }
            | Self::WorkRange { worktree, .. }
            | Self::RestoreDiscarded { worktree, .. }
            | Self::SavedDiscards { worktree }
            | Self::CommitMessage { worktree, .. }
            | Self::Fetch { worktree, .. }
            | Self::Pull { worktree, .. }
            | Self::PushRemote { worktree, .. }
            | Self::Stashes { worktree }
            | Self::Stash { worktree, .. }
            | Self::RestoreStash { worktree, .. }
            | Self::DropStash { worktree, .. }
            | Self::Statuses { worktree, .. }
            | Self::InHistory { worktree, .. }
            | Self::AddToGitignore { worktree, .. }
            | Self::KeptDiscards { worktree }
            | Self::DismissDiscard { worktree, .. } => worktree,
            Self::ReadFile(request) => &request.worktree,
            Self::WriteFile(request) => &request.worktree,
            Self::History(request) => &request.worktree,
            Self::Diff(request) => &request.worktree,
            Self::Stage(request) | Self::StageWithConflictMarkers(request) => &request.worktree,
            Self::Unstage(request) => &request.worktree,
            Self::ApplyIndexPatch(request) => &request.worktree,
            Self::ResolveConflict(request) => &request.worktree,
            Self::Discard(request) | Self::DiscardUndoably(request) => &request.worktree,
            Self::Commit { request, .. } => &request.worktree,
            Self::Push(request)
            | Self::PushCommit { request, .. }
            | Self::PushPreview { request, .. } => &request.worktree,
        }
    }

    /// Whether answering it may change the index, the worktree or a ref.
    ///
    /// [`Self::SavedDiscards`] changes nothing but counts, so that it waits
    /// for a discard still running on the device and lists what that keeps.
    pub fn mutates(&self) -> bool {
        if let Self::Review { operation, .. } = self {
            return operation.mutates();
        }
        !matches!(
            self,
            Self::Snapshot { .. }
                | Self::MentionFiles { .. }
                | Self::History(_)
                | Self::CommitFiles { .. }
                | Self::BranchComparison { .. }
                | Self::Diff(_)
                // Neither changes the device's checkout: creating a pull
                // request changes only GitHub.
                | Self::GitHub { .. }
                | Self::CreatePullRequest { .. }
                | Self::FileInventory { .. }
                | Self::ReadFile(_)
                | Self::WorkRange { .. }
                | Self::CommitMessage { .. }
                | Self::PushRemote { .. }
                | Self::PushPreview { .. }
                | Self::Stashes { .. }
                | Self::Statuses { .. }
                | Self::InHistory { .. }
                | Self::KeptDiscards { .. }
        )
    }

    /// Use the physical checkout selected before waiting for the device lock.
    #[cfg(feature = "host")]
    pub fn use_selected_worktree(&mut self, selected: &Path) {
        let worktree = match self {
            Self::Stage(request) | Self::StageWithConflictMarkers(request) => &mut request.worktree,
            Self::Unstage(request) => &mut request.worktree,
            Self::ApplyIndexPatch(request) => &mut request.worktree,
            Self::ResolveConflict(request) => &mut request.worktree,
            // Preserve validation of the path the caller supplied.
            Self::Discard(request) | Self::DiscardUndoably(request)
                if request.worktree.is_absolute() =>
            {
                &mut request.worktree
            }
            Self::Commit { request, .. } => &mut request.worktree,
            Self::Push(request) | Self::PushCommit { request, .. } => &mut request.worktree,
            Self::WriteFile(request) => &mut request.worktree,
            Self::Abort { worktree, .. }
            | Self::AbortWithSnapshot { worktree, .. }
            | Self::RestoreAbortSnapshot { worktree, .. }
            | Self::Continue { worktree, .. }
            | Self::Skip { worktree, .. }
            | Self::RestoreDiscarded { worktree, .. }
            | Self::Fetch { worktree, .. }
            | Self::Pull { worktree, .. }
            | Self::Stash { worktree, .. }
            | Self::RestoreStash { worktree, .. }
            | Self::DropStash { worktree, .. }
            | Self::AddToGitignore { worktree, .. }
            | Self::DismissDiscard { worktree, .. }
            // Its Git and gh run in the checkout the lock is taken for.
            | Self::Review { worktree, .. } => worktree,
            Self::Discard(_)
            | Self::DiscardUndoably(_)
            | Self::SavedDiscards { .. }
            | Self::Snapshot { .. }
            | Self::MentionFiles { .. }
            | Self::History(_)
            | Self::CommitFiles { .. }
            | Self::BranchComparison { .. }
            | Self::Diff(_)
            | Self::GitHub { .. }
            | Self::CreatePullRequest { .. }
            | Self::FileInventory { .. }
            | Self::ReadFile(_)
            | Self::WorkRange { .. }
            | Self::CommitMessage { .. }
            | Self::PushRemote { .. }
            | Self::PushPreview { .. }
            | Self::Stashes { .. }
            | Self::Statuses { .. }
            | Self::InHistory { .. }
            | Self::KeptDiscards { .. } => return,
        };
        *worktree = selected.to_path_buf();
    }
}

/// What a reply was expected to be and was not.
fn unexpected(expected: &str) -> String {
    format!("the repository answered with something other than {expected}")
}

impl RepositoryReply {
    pub fn into_snapshot(self) -> Result<SnapshotRead, String> {
        match self {
            Self::Snapshot(read) => Ok(read),
            _ => Err(unexpected("a snapshot")),
        }
    }

    pub fn into_mention_files(self) -> Result<MentionFilesRead, String> {
        match self {
            Self::MentionFiles(read) => Ok(read),
            _ => Err(unexpected("a file listing")),
        }
    }

    pub fn into_github(self) -> Result<GitHubRead, String> {
        match self {
            Self::GitHub(read) => Ok(read),
            _ => Err(unexpected("GitHub's state")),
        }
    }

    pub fn into_pull_request_created(
        self,
    ) -> Result<crate::github::PullRequestCreationOutcome, String> {
        match self {
            Self::PullRequestCreated(outcome) => outcome,
            _ => Err(unexpected("a pull request's outcome")),
        }
    }

    /// A snapshot read and the ignored entries read with it. A device
    /// whose daemon predates [`Self::BrowsingSnapshot`] answers with a
    /// plain snapshot, which names none.
    pub fn into_browsing_snapshot(self) -> Result<(SnapshotRead, WorkingFiles), String> {
        match self {
            Self::BrowsingSnapshot { read, ignored } => Ok((read, ignored)),
            Self::Snapshot(read) => Ok((read, WorkingFiles::default())),
            _ => Err(unexpected("a snapshot")),
        }
    }

    pub fn into_review(self) -> Result<Result<ReviewAnswer, ReviewFailure>, String> {
        match self {
            Self::Review(result) => Ok(result),
            _ => Err(unexpected("a review's answer")),
        }
    }

    pub fn into_history(self) -> Result<Vec<CommitSummary>, String> {
        match self {
            Self::History(commits) => Ok(commits),
            _ => Err(unexpected("history")),
        }
    }

    pub fn into_stashes(self) -> Result<Vec<Stash>, String> {
        match self {
            Self::Stashes(stashes) => Ok(stashes),
            _ => Err(unexpected("the stash")),
        }
    }

    pub fn into_statuses(self) -> Result<Vec<(PathBuf, StatusSnapshot)>, String> {
        match self {
            Self::Statuses(statuses) => Ok(statuses),
            _ => Err(unexpected("the checkouts' changes")),
        }
    }

    pub fn into_commit_message(self) -> Result<String, String> {
        match self {
            Self::CommitMessage(message) => Ok(message),
            _ => Err(unexpected("a commit's message")),
        }
    }

    pub fn into_file_inventory(self) -> Result<FileInventoryRead, String> {
        match self {
            Self::FileInventory(read) => Ok(read),
            _ => Err(unexpected("a file list")),
        }
    }

    pub fn into_file_part(self) -> Result<editor_file::FileReadReply, String> {
        match self {
            Self::File(reply) => Ok(reply),
            _ => Err(unexpected("a file")),
        }
    }

    pub fn into_file_written(self) -> Result<editor_file::FileWriteOutcome, String> {
        match self {
            Self::FileWritten(outcome) => Ok(outcome),
            _ => Err(unexpected("a save's outcome")),
        }
    }

    pub fn into_files(self) -> Result<Vec<DiffEntry>, String> {
        match self {
            Self::Files(entries) => Ok(entries),
            _ => Err(unexpected("a commit's files")),
        }
    }

    pub fn into_branch_comparison(self) -> Result<BranchComparison, String> {
        match self {
            Self::BranchComparison(comparison) => Ok(comparison),
            _ => Err(unexpected("a branch comparison")),
        }
    }

    pub fn into_work_range(self) -> Result<Option<WorkRange>, String> {
        match self {
            Self::WorkRange(range) => Ok(range),
            _ => Err(unexpected("a range of commits")),
        }
    }

    pub fn into_in_history(self) -> Result<Option<bool>, String> {
        match self {
            Self::InHistory(reached) => Ok(reached),
            _ => Err(unexpected("whether `HEAD` has a commit")),
        }
    }

    pub fn into_push_remote(self) -> Result<Option<String>, String> {
        match self {
            Self::PushRemote(remote) => Ok(remote),
            _ => Err(unexpected("where a branch is pushed")),
        }
    }

    pub fn into_push_preview(self) -> Result<PushPreview, String> {
        match self {
            Self::PushPreview(preview) => Ok(preview),
            _ => Err(unexpected("what a push would meet")),
        }
    }

    pub fn into_diff(self) -> Result<DiffContent, String> {
        match self {
            Self::Diff(content) => Ok(content),
            _ => Err(unexpected("a diff")),
        }
    }

    pub fn into_mutation(self) -> Result<MutationOutcome, String> {
        match self {
            Self::Mutation(outcome) => Ok(outcome),
            _ => Err(unexpected("a change's outcome")),
        }
    }

    pub fn into_aborted(self) -> Result<AbortedOperation, String> {
        match self {
            Self::Aborted(aborted) => Ok(aborted),
            _ => Err(unexpected("an abort's outcome")),
        }
    }

    pub fn into_discarded(self) -> Result<Discarded, String> {
        match self {
            Self::Discarded(discarded) => Ok(discarded),
            _ => Err(unexpected("a discard's outcome")),
        }
    }

    pub fn into_saved_discards(self) -> Result<Vec<SavedDiscard>, String> {
        match self {
            Self::SavedDiscards(saved) => Ok(saved),
            _ => Err(unexpected("the saved discards")),
        }
    }

    pub fn into_kept_discards(self) -> Result<KeptDiscards, String> {
        match self {
            Self::KeptDiscards(kept) => Ok(kept),
            _ => Err(unexpected("the kept discards")),
        }
    }

    pub fn into_commit(self) -> Result<CommitOutcome, String> {
        match self {
            Self::Commit(outcome) => Ok(outcome),
            _ => Err(unexpected("a commit's outcome")),
        }
    }

    pub fn into_push(self) -> Result<PushOutcome, String> {
        match self {
            Self::Push(outcome) => Ok(outcome),
            _ => Err(unexpected("a push's outcome")),
        }
    }

    /// The reply with each diff side over `max_side` bytes reported as
    /// oversize instead of carried, so it fits in one message between
    /// computers.
    pub fn bounded(self, max_side: u64) -> Self {
        let bound = |side: DiffSide| match side {
            DiffSide::Text { bytes, .. } if bytes > max_side => DiffSide::Oversize { bytes },
            side => side,
        };
        match self {
            Self::Diff(DiffContent::Comparison {
                old,
                new,
                old_label,
                new_label,
            }) => Self::Diff(DiffContent::Comparison {
                old: bound(old),
                new: bound(new),
                old_label,
                new_label,
            }),
            Self::Diff(DiffContent::Unmerged {
                base,
                ours,
                theirs,
                worktree,
                conflict,
            }) => Self::Diff(DiffContent::Unmerged {
                base: bound(base),
                ours: bound(ours),
                theirs: bound(theirs),
                worktree: bound(worktree),
                conflict,
            }),
            reply => reply,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(bytes: usize) -> DiffSide {
        DiffSide::Text {
            text: "x".repeat(bytes),
            bytes: bytes as u64,
            executable: false,
        }
    }

    #[test]
    fn a_bounded_diff_reports_a_side_too_large_to_carry_as_oversize() {
        let reply = RepositoryReply::Diff(DiffContent::Comparison {
            old: text(4),
            new: text(9),
            old_label: "Index".into(),
            new_label: "Working tree".into(),
        })
        .bounded(8);
        assert_eq!(
            reply,
            RepositoryReply::Diff(DiffContent::Comparison {
                old: text(4),
                new: DiffSide::Oversize { bytes: 9 },
                old_label: "Index".into(),
                new_label: "Working tree".into(),
            })
        );
    }

    /// Neither side of a push preview needs the other to know of default
    /// branches.
    #[test]
    fn a_push_preview_from_before_default_branches_is_read() {
        let reply =
            r#"{"PushPreview":{"address":null,"branch":"Tracked","unpushed_submodules":[]}}"#;
        let preview = serde_json::from_str::<RepositoryReply>(reply)
            .unwrap()
            .into_push_preview()
            .unwrap();
        assert_eq!(preview.default_branch, None);

        let branch = ValidatedBranchName::parse("main").unwrap();
        let asked = |default_branch| RepositoryRequest::PushPreview {
            request: PushRequest {
                worktree: "/srv/demo".into(),
                branch: branch.clone(),
                target: PushTarget::SetUpstream {
                    remote: "origin".into(),
                    remote_branch: branch.clone(),
                },
            },
            commit: Oid::parse("0123456789abcdef0123456789abcdef01234567").unwrap(),
            default_branch,
        };
        let mut json = serde_json::to_value(asked(true)).unwrap();
        let fields = json["PushPreview"].as_object_mut().unwrap();
        assert!(fields.remove("default_branch").is_some());
        assert_eq!(
            serde_json::from_value::<RepositoryRequest>(json).unwrap(),
            asked(false)
        );
    }

    /// Every reply a device sends is read back as it was written.
    #[test]
    fn requests_and_replies_round_trip_as_json() {
        let process = MutationFailure::Process(ProcessFailure {
            kind: crate::process::ProcessFailureKind::Exit,
            program: "git".into(),
            exit_code: Some(1),
            signal: None,
            stdout: Vec::new(),
            stderr: b"hook refused".to_vec(),
            message: "exited with 1".into(),
            started: true,
        });
        let path = RepoPath::parse("src/main.rs").unwrap();
        let oid = Oid::parse("0123456789abcdef0123456789abcdef01234567").unwrap();
        let branch = ValidatedBranchName::parse("main").unwrap();
        let shown = ShownConflict {
            base: None,
            ours: Some(IndexVersion {
                mode: 0o100_755,
                oid: oid.clone(),
            }),
            theirs: None,
            file: "absent".into(),
            head: Some(oid.clone()),
            operation: Some(OperationKind::Merge),
            progress: None,
            applying: None,
        };
        let replies = [
            RepositoryReply::Mutation(MutationOutcome::PartiallyApplied {
                paths: vec![path.clone()],
                failures: vec![
                    process.clone(),
                    MutationFailure::Path {
                        path: path.clone(),
                        reason: "busy".into(),
                    },
                    MutationFailure::ConflictMarkers {
                        paths: vec![path.clone()],
                    },
                ],
            }),
            RepositoryReply::Mutation(MutationOutcome::OutcomeUnknown {
                failure: MutationFailure::Reconciliation {
                    reason: "unclear".into(),
                },
            }),
            RepositoryReply::Commit(CommitOutcome::Created {
                oid: oid.clone(),
                warnings: vec![process.clone()],
            }),
            RepositoryReply::Commit(CommitOutcome::NotCreated {
                failure: process.clone(),
            }),
            RepositoryReply::Push(PushOutcome::Pushed {
                remote: "origin".into(),
                remote_ref: RemoteSideRef::branch(&branch),
                oid: oid.clone(),
                warnings: Vec::new(),
            }),
            RepositoryReply::Push(PushOutcome::NotPushed { failure: process }),
            RepositoryReply::PushPreview(PushPreview {
                address: Some("git@example.invalid:acme/shop".into()),
                elsewhere: true,
                branch: RemoteBranch::At(oid.clone()),
                default_branch: Some("trunk".into()),
                unpushed_submodules: vec!["lib".into()],
            }),
            RepositoryReply::Diff(DiffContent::Unmerged {
                base: DiffSide::Absent,
                ours: text(3),
                theirs: DiffSide::Binary { bytes: 9 },
                worktree: DiffSide::Oversize { bytes: 1 << 30 },
                conflict: Some(Box::new(Conflict {
                    shown: shown.clone(),
                    ours: "main (this branch)".into(),
                    theirs: "topic (being merged)".into(),
                })),
            }),
        ];
        let replies = replies.into_iter().chain([
            RepositoryReply::Stashes(vec![Stash {
                oid: oid.clone(),
                parent: None,
                untracked: None,
                branch: Some("main".into()),
                message: "half done".into(),
                unix_seconds: 1_790_000_000,
            }]),
            RepositoryReply::Statuses(vec![(
                "/srv/demo".into(),
                StatusSnapshot {
                    untracked_omitted: true,
                    ..StatusSnapshot::default()
                },
            )]),
            RepositoryReply::InHistory(Some(true)),
            RepositoryReply::KeptDiscards(KeptDiscards {
                undoable: vec![SavedDiscard {
                    recovery: "discard-1".into(),
                    paths: vec![path.clone()],
                    conflict: false,
                }],
                stranded: vec![StrandedDiscard {
                    saved: SavedDiscard {
                        recovery: "discard-2".into(),
                        paths: vec![path.clone()],
                        conflict: false,
                    },
                    folder: "/srv/.saved/discard-2".into(),
                    copies: vec!["0".into()],
                }],
            }),
            RepositoryReply::DiscardDismissed,
        ]);
        for reply in replies {
            let json = serde_json::to_string(&reply).unwrap();
            assert_eq!(
                serde_json::from_str::<RepositoryReply>(&json).unwrap(),
                reply,
                "{json}"
            );
        }
        let requests = [
            RepositoryRequest::Push(PushRequest {
                worktree: "/srv/demo".into(),
                branch: branch.clone(),
                target: PushTarget::SetUpstream {
                    remote: "origin".into(),
                    remote_branch: branch.clone(),
                },
            }),
            RepositoryRequest::PushCommit {
                request: PushRequest {
                    worktree: "/srv/demo".into(),
                    branch: branch.clone(),
                    target: PushTarget::SetUpstream {
                        remote: "origin".into(),
                        remote_branch: branch.clone(),
                    },
                },
                commit: oid.clone(),
            },
            RepositoryRequest::Push(PushRequest {
                worktree: "/srv/demo".into(),
                branch,
                target: PushTarget::Upstream {
                    remote: "origin".into(),
                    remote_ref: ValidatedRefName::parse("refs/remotes/origin/main").unwrap(),
                },
            }),
            RepositoryRequest::Diff(DiffRequest {
                worktree: "/srv/demo".into(),
                basis: DiffBasis::CommitToParent { oid, parent: None },
                path: path.clone(),
                old_path: Some(path.clone()),
            }),
            RepositoryRequest::ResolveConflict(ResolveConflictRequest {
                worktree: "/srv/demo".into(),
                path,
                shown,
                keep: ConflictSide::Theirs,
            }),
            RepositoryRequest::Continue {
                worktree: "/srv/demo".into(),
                kind: OperationKind::Rebase,
                message: Some("resolved".into()),
                shown: Some(ShownStep {
                    head: None,
                    progress: Some((2, 5)),
                }),
            },
        ];
        let stash = Oid::parse("89abcdef0123456789abcdef0123456789abcdef").unwrap();
        let requests = requests.into_iter().chain([
            RepositoryRequest::Stashes {
                worktree: "/srv/demo".into(),
            },
            RepositoryRequest::Stash {
                worktree: "/srv/demo".into(),
                message: "half done".into(),
            },
            RepositoryRequest::RestoreStash {
                worktree: "/srv/demo".into(),
                stash: stash.clone(),
            },
            RepositoryRequest::DropStash {
                worktree: "/srv/demo".into(),
                stash: stash.clone(),
            },
            RepositoryRequest::InHistory {
                worktree: "/srv/demo".into(),
                commit: stash,
            },
            RepositoryRequest::Statuses {
                worktree: "/srv/demo".into(),
                checkouts: vec!["/srv/demo".into(), "/srv/demo-fix".into()],
            },
            RepositoryRequest::AddToGitignore {
                worktree: "/srv/demo".into(),
                path: RepoPath::from_bytes(b"out/\xff.log").unwrap(),
            },
            RepositoryRequest::KeptDiscards {
                worktree: "/srv/demo".into(),
            },
            RepositoryRequest::DismissDiscard {
                worktree: "/srv/demo".into(),
                recovery: "discard-1".into(),
            },
        ]);
        for request in requests {
            let json = serde_json::to_string(&request).unwrap();
            assert_eq!(
                serde_json::from_str::<RepositoryRequest>(&json).unwrap(),
                request,
                "{json}"
            );
        }
    }

    /// The types as 0.2.19 has them, which is what a linked computer may read
    /// these with, and write its own.
    #[test]
    fn what_was_shown_is_optional_to_older_and_newer_peers() {
        #[derive(Debug, Serialize, Deserialize)]
        enum OldRequest {
            Commit {
                request: CommitRequest,
                amend: bool,
            },
            Continue {
                worktree: PathBuf,
                kind: OperationKind,
                message: Option<String>,
            },
        }
        #[derive(Debug, Serialize, Deserialize)]
        #[serde(tag = "outcome", rename_all = "snake_case")]
        enum OldPushOutcome {
            Pushed {
                remote: String,
                remote_ref: RemoteSideRef,
                oid: Oid,
            },
        }
        let oid = Oid::parse_object("1111111111111111111111111111111111111111").unwrap();
        let commit = |shown| RepositoryRequest::Commit {
            request: CommitRequest {
                worktree: "/srv/demo".into(),
                message: "subject".into(),
            },
            amend: true,
            amends: None,
            shown,
        };
        let go_on = |shown| RepositoryRequest::Continue {
            worktree: "/srv/demo".into(),
            kind: OperationKind::Rebase,
            message: Some("resolved".into()),
            shown,
        };
        let pushed = |warnings| PushOutcome::Pushed {
            remote: "origin".into(),
            remote_ref: RemoteSideRef::branch(&ValidatedBranchName::parse("main").unwrap()),
            oid: oid.clone(),
            warnings,
        };

        // Each is read by the older shape, and comes back without the field.
        let requests = [
            (
                commit(Some(ShownCheckout {
                    head: HeadState::Detached {
                        oid: oid.as_str().to_owned(),
                    },
                    operation: Some(OperationKind::Merge),
                })),
                commit(None),
            ),
            (
                go_on(Some(ShownStep {
                    head: Some(oid.as_str().to_owned()),
                    progress: Some((2, 5)),
                })),
                go_on(None),
            ),
        ];
        for (sent, without) in requests {
            let old: OldRequest =
                serde_json::from_str(&serde_json::to_string(&sent).unwrap()).unwrap();
            let old = serde_json::to_string(&old).unwrap();
            assert!(!old.contains("shown"), "{old}");
            assert_eq!(
                serde_json::from_str::<RepositoryRequest>(&old).unwrap(),
                without
            );
        }
        let sent = pushed(vec![MutationFailure::Rejected {
            reason: "no upstream".into(),
        }]);
        let old: OldPushOutcome =
            serde_json::from_str(&serde_json::to_string(&sent).unwrap()).unwrap();
        let old = serde_json::to_string(&old).unwrap();
        assert!(!old.contains("warnings"), "{old}");
        assert_eq!(
            serde_json::from_str::<PushOutcome>(&old).unwrap(),
            pushed(Vec::new())
        );
    }

    /// Choosing a side replaces a file, so a device that doesn't know the
    /// request, or the side asked for, has to refuse rather than do something
    /// near it. One that doesn't send the conflict offers no choice.
    #[test]
    fn choosing_a_side_of_a_conflict_is_refused_by_what_does_not_know_it() {
        #[derive(Debug, Deserialize)]
        #[allow(dead_code)]
        enum OldRequest {
            Stage(StageRequest),
            StageWithConflictMarkers(StageRequest),
            Discard(DiscardRequest),
        }
        let sent = RepositoryRequest::ResolveConflict(ResolveConflictRequest {
            worktree: "/srv/demo".into(),
            path: RepoPath::parse("src/main.rs").unwrap(),
            shown: ShownConflict {
                base: None,
                ours: None,
                theirs: None,
                file: "absent".into(),
                head: None,
                operation: None,
                progress: None,
                applying: None,
            },
            keep: ConflictSide::Ours,
        });
        assert!(sent.mutates());
        assert_eq!(sent.worktree(), Path::new("/srv/demo"));
        let json = serde_json::to_string(&sent).unwrap();
        serde_json::from_str::<OldRequest>(&json).unwrap_err();
        serde_json::from_str::<RepositoryRequest>(&json.replace("\"Ours\"", "\"Both\""))
            .unwrap_err();

        let old = serde_json::json!({
            "Unmerged": {
                "base": text(1), "ours": text(2), "theirs": text(3), "worktree": text(4),
            }
        });
        let DiffContent::Unmerged { conflict, .. } = serde_json::from_value(old).unwrap() else {
            panic!("expected an unmerged path");
        };
        assert_eq!(conflict, None);
    }
}
