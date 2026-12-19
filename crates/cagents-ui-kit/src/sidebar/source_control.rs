use super::*;

impl SourceControlModel {
    /// File navigation for a plain folder, without invented Git data.
    pub fn directory(key: ActiveWorktreeKey, paths: &[RepoPath]) -> Self {
        Self::directory_listing(
            key,
            Arc::new(FolderListing {
                files: paths
                    .iter()
                    .map(|path| crate::repository_widget::RepositoryFile {
                        path: path.as_path().to_path_buf(),
                        ..crate::repository_widget::RepositoryFile::default()
                    })
                    .collect(),
                ..FolderListing::default()
            }),
        )
    }

    /// A folder project's panel: the folders `listing` read, or the files
    /// its filter found.
    pub fn directory_listing(key: ActiveWorktreeKey, listing: Arc<FolderListing>) -> Self {
        let mut model = Self::empty(key, SidebarDataState::Ready, true);
        model.files = file_rows_from_listing(&listing.files);
        if !listing.query.is_empty() {
            model.file_search = FileSearch::Ready {
                query: listing.query.clone(),
                files: model.files.clone(),
                hidden: listing.hidden,
                coverage: listing.coverage,
            };
        }
        model.listing = Some(listing);
        model
    }

    pub fn set_file_search(&mut self, search: FileSearch) {
        self.file_search = search;
    }

    pub fn file_search_results(
        query: String,
        found: &crate::repository_widget::FileMatches,
    ) -> FileSearch {
        FileSearch::Ready {
            query,
            files: file_rows_from_listing(&found.files),
            hidden: found.hidden,
            coverage: found.coverage,
        }
    }

    /// The listing a folder project's panel was built from; see
    /// [`Self::directory_listing`].
    pub fn folder_listing(&self) -> Option<&Arc<FolderListing>> {
        self.listing.as_ref()
    }

    /// The panel before its first snapshot has arrived.
    pub fn loading(key: ActiveWorktreeKey) -> Self {
        Self::empty(key, SidebarDataState::Loading, false)
    }

    /// A folder project's panel before its first listing has arrived.
    pub fn loading_folder(key: ActiveWorktreeKey) -> Self {
        Self::empty(key, SidebarDataState::Loading, true)
    }

    /// The panel after its Git load failed. The reason is shown with a retry;
    /// the panel is never silently blank.
    pub fn failed(key: ActiveWorktreeKey, reason: impl Into<String>) -> Self {
        Self::empty(key, SidebarDataState::Error(reason.into()), false)
    }

    /// A folder project's panel after its listing failed, which names the
    /// folder rather than a worktree.
    pub fn failed_folder(key: ActiveWorktreeKey, reason: impl Into<String>) -> Self {
        Self::empty(key, SidebarDataState::Error(reason.into()), true)
    }

    /// Whether this panel shows a folder that is not a Git checkout: it has
    /// files and nothing else, so it draws no branch, `HEAD` or push.
    pub fn is_folder(&self) -> bool {
        self.folder
    }

    /// What the panel's header calls the worktree or folder when no
    /// worktree row names it.
    pub fn heading(&self) -> &str {
        &self.chrome.subheading
    }

    /// Names the folder something other than its directory, for a folder
    /// whose directory name is an implementation detail, such as where an
    /// editor keeps its untitled notes. A Git worktree keeps its branch.
    pub fn with_folder_title(mut self, title: impl Into<Box<str>>) -> Self {
        if self.folder {
            self.chrome.subheading = title.into();
        }
        self
    }

    pub(super) fn empty(
        key: ActiveWorktreeKey,
        data_state: SidebarDataState,
        folder: bool,
    ) -> Self {
        let chrome = SourceControlChrome::new(&key, folder_name(&key).into(), &[]);
        Self {
            key,
            data_state,
            folder,
            branch: None,
            detached: false,
            head_oid: None,
            unborn: false,
            upstream: None,
            up_to_date: false,
            tracking: TrackingState::NoUpstream,
            remotes: Vec::new(),
            mutation: None,
            error: None,
            staged_count: 0,
            operation: None,
            files: Vec::new(),
            ignored_directory_errors: BTreeMap::new(),
            groups: Vec::new(),
            change_count_label: None,
            totals: digest::Totals::default(),
            changed: digest::ChangedIndex::default(),
            branch_changes: BranchChanges::Unavailable("No branch comparison available."),
            history: Vec::new(),
            commit_changes: None,
            history_loaded: false,
            history_requested: false,
            history_loading: false,
            history_error: None,
            history_complete: false,
            next_history_page: 0,
            reloading: false,
            chrome,
            file_search: FileSearch::Inactive,
            files_built: true,
            listing: None,
            source_snapshot: None,
            source_digest: None,
        }
    }

    /// Builds the panel, Files tree included, from a loaded snapshot.
    pub fn ready(key: ActiveWorktreeKey, snapshot: &RepositorySnapshot) -> Self {
        Self::build(key, snapshot, FileTree::Built)
    }

    /// Builds the panel from a loaded snapshot, with or without the Files
    /// tree.
    pub fn build(key: ActiveWorktreeKey, snapshot: &RepositorySnapshot, tree: FileTree) -> Self {
        let worktree_id = key.worktree_id;
        // The header's label and the branch a push names come from the same
        // `HEAD` and are not the same value: the label is a lossy decoding of
        // the bytes `git status` reported, while the branch is the ref
        // `for-each-ref` was able to name. Deriving both from the label offered
        // a push for a branch Git would then refuse to be given.
        let branch = head_branch(snapshot);
        let remotes: Vec<String> = snapshot
            .remotes
            .iter()
            .map(|remote| remote.name.clone())
            .collect();
        // Only a detached `HEAD` is called detached: an unborn branch Git
        // did not name and a `HEAD` this could not read are neither.
        let subheading = match (&snapshot.status.head, snapshot.status.branch()) {
            (_, Some(label)) => label.into(),
            (HeadState::Detached { .. }, None) => {
                format!("{} (detached)", folder_name(&key)).into()
            }
            (_, None) => folder_name(&key).into(),
        };
        let chrome = SourceControlChrome::new(&key, subheading, &remotes);
        let groups = [
            ChangeArea::Conflict,
            ChangeArea::Staged,
            ChangeArea::Unstaged,
            ChangeArea::Untracked,
        ]
        .into_iter()
        .map(|area| {
            let rows = snapshot
                .status
                .area(area)
                .map(|entry| ChangeRow::new(worktree_id, entry))
                .collect();
            ChangeGroup::new(worktree_id, area, rows)
        })
        .collect::<Vec<_>>();
        let staged_count = groups
            .iter()
            .find(|group| group.area == ChangeArea::Staged)
            .map_or(0, |group| group.rows.len());
        let changed_paths = groups
            .iter()
            .flat_map(|group| group.rows.iter().map(|row| &row.entry.path))
            .collect::<BTreeSet<_>>()
            .len();
        let change_count_label = (changed_paths > 0).then(|| tab_count_label(changed_paths));
        let totals = digest::Totals::of(&groups, snapshot.status.untracked_omitted);
        let files = match tree {
            FileTree::Built => snapshot_file_rows(snapshot),
            FileTree::Deferred => Vec::new(),
        };

        // An unborn `HEAD` has no commit and no history to walk; an unreadable
        // one has neither either, but it is not an empty repository.
        let (head_oid, unborn): (Option<Box<str>>, bool) = match &snapshot.status.head {
            HeadState::Branch { oid, .. } | HeadState::Detached { oid } => {
                (Some(oid.as_str().into()), false)
            }
            HeadState::Unborn { .. } => (None, true),
            HeadState::Unknown => (None, false),
        };

        Self {
            data_state: SidebarDataState::Ready,
            detached: matches!(snapshot.status.head, HeadState::Detached { .. }),
            head_oid,
            unborn,
            upstream: upstream_push_target(snapshot),
            up_to_date: matches!(
                snapshot.status.tracking,
                TrackingState::Compared { ahead: 0, .. }
            ),
            tracking: snapshot.status.tracking.clone(),
            remotes,
            mutation: None,
            error: None,
            staged_count,
            operation: snapshot.operation.clone(),
            files,
            ignored_directory_errors: snapshot.files.ignored_directory_errors.clone(),
            groups,
            change_count_label,
            totals,
            changed: digest::ChangedIndex::default(),
            branch_changes: BranchChanges::Unavailable("No branch comparison available."),
            history: Vec::new(),
            commit_changes: None,
            history_loaded: false,
            history_requested: false,
            history_loading: false,
            history_error: None,
            history_complete: false,
            next_history_page: 0,
            reloading: false,
            branch,
            key,
            chrome,
            file_search: FileSearch::Inactive,
            files_built: tree == FileTree::Built,
            folder: false,
            listing: None,
            source_snapshot: None,
            source_digest: None,
        }
    }

    /// Records that this model is exactly what [`Self::build`] builds from
    /// `snapshot`, so an identical read can leave it in place.
    pub fn built_from(
        mut self,
        snapshot: Arc<RepositorySnapshot>,
        digest: Option<SnapshotDigest>,
    ) -> Self {
        self.source_snapshot = Some(snapshot);
        self.source_digest = digest;
        self
    }

    /// The snapshot these rows still match, if any; see
    /// [`Self::built_from`].
    pub fn source_snapshot(&self) -> Option<&Arc<RepositorySnapshot>> {
        self.source_snapshot.as_ref()
    }

    /// The digest of the reads behind [`Self::source_snapshot`], if any.
    pub fn source_digest(&self) -> Option<&SnapshotDigest> {
        self.source_digest.as_ref()
    }

    /// Whether these rows can stand for a read that builds `tree`, so an
    /// equal read may keep them. A model whose Files tree was left unbuilt
    /// cannot stand for one that builds it, however equal Git's answers are.
    pub fn stands_for(&self, tree: FileTree) -> bool {
        self.files_built || tree == FileTree::Deferred
    }

    /// Records that a read whose snapshot equalled this model's hashed to
    /// `digest`, as a touched but unedited file does.
    pub fn set_source_digest(&mut self, digest: Option<SnapshotDigest>) {
        if self.source_snapshot.is_some() {
            self.source_digest = digest;
        }
    }

    /// False while the Files tree was deliberately left unbuilt.
    pub fn files_built(&self) -> bool {
        self.files_built
    }

    /// The expanded ignored folders whose listing failed, with the reason.
    pub fn ignored_directory_errors(&self) -> &BTreeMap<RepoPath, String> {
        &self.ignored_directory_errors
    }

    /// Forgets the failed read of one expanded ignored folder so the next
    /// reload lists it again. The error came from the snapshot, so the
    /// model no longer matches it, and that reload must be applied even if
    /// it fails the same way.
    pub fn retry_ignored_directory(&mut self, path: &RepoPath) {
        self.ignored_directory_errors.remove(path);
        self.source_snapshot = None;
        self.source_digest = None;
    }

    /// Forgets every failed ignored-folder read; see
    /// [`Self::retry_ignored_directory`].
    pub fn retry_ignored_directories(&mut self) {
        self.ignored_directory_errors.clear();
        self.source_snapshot = None;
        self.source_digest = None;
    }

    /// Reads the history's times again where they are due to read
    /// differently, as `5 min ago` becoming `6 min ago`.
    pub fn relabel_history(&mut self, calendar: &crate::ui_controls::Calendar) {
        for row in &mut self.history {
            row.relabel(calendar);
        }
        if let Some(changes) = &mut self.commit_changes {
            changes.commit.relabel(calendar);
        }
    }

    /// Appends one loaded history page. A short page is the last one.
    ///
    /// An empty page counts as loaded: the answer "this walk produced nothing"
    /// is a fact the section is allowed to state, while "nobody asked" is not.
    pub fn append_history(&mut self, page: &[CommitSummary]) {
        self.history.reserve(page.len());
        let calendar = crate::ui_controls::Calendar::now();
        for commit in page {
            self.history.push(CommitRow::new(commit, &calendar));
        }
        self.history_loading = false;
        self.history_loaded = true;
        self.history_requested = true;
        self.history_complete = page.len() < HISTORY_PAGE_SIZE as usize;
        self.next_history_page = self.next_history_page.saturating_add(1);
    }

    /// True once a page has been asked for and landed for this binding, and
    /// then for as long as the panel stays bound to this worktree.
    ///
    /// Expanding `History` is the only thing that ever asks for a page, and the
    /// count is a walk from `HEAD` that a commit invalidates. So a section the
    /// user opened and closed again would lose its count at the next commit and
    /// never get it back - and a closed section's count is the only thing
    /// saying what is behind it.
    pub fn history_requested(&self) -> bool {
        self.history_requested
    }

    /// The count the `History` header shows, or `None` while no page has been
    /// asked for.
    ///
    /// `History (0)` beside a repository full of commits is a false claim. An
    /// unborn `HEAD` really does have zero commits, so there the count is the
    /// truth.
    pub fn history_count(&self) -> Option<usize> {
        (self.history_loaded || self.unborn).then_some(self.history.len())
    }

    /// True when the application should ask for the first history page.
    pub fn wants_history(&self) -> bool {
        matches!(self.data_state, SidebarDataState::Ready)
            && !self.history_loaded
            && self.head_oid.is_some()
    }

    /// True while a further page can exist. An unborn `HEAD` has no walk to
    /// page through, so it is offered no pager.
    pub(super) fn can_load_history(&self) -> bool {
        !self.history_loading && !self.history_complete && !self.unborn
    }

    /// Records that the first page has been asked for, so expanding, closing,
    /// and reopening `History` cannot queue a second walk.
    pub fn history_failed(&mut self, error: String) {
        self.history_loading = false;
        self.history_error = Some(error);
    }

    pub fn mark_history_requested(&mut self) {
        self.history_error = None;
        self.history_loading = true;
        self.history_requested = true;
    }

    /// Marks the panel as re-reading Git. The rows already on screen stay:
    /// a refresh replaces them when it lands rather than blanking the surface
    /// while it runs.
    pub fn is_reloading(&self) -> bool {
        self.reloading
    }

    pub fn set_reloading(&mut self, reloading: bool) {
        self.reloading = reloading;
    }

    pub fn set_mutation(&mut self, mutation: Option<MutationKind>) {
        self.mutation = mutation;
    }

    pub fn set_error(&mut self, error: Option<String>) {
        self.error = error;
    }

    /// Moves everything the replacing model does not have onto it: the rows a
    /// reload has not read yet, the in-flight mutation, its last failure, and
    /// the history already loaded while `HEAD` still names the same commit.
    ///
    /// A reload of the same worktree keeps the panel it is replacing on
    /// screen. `next` is the empty placeholder installed before Git has run,
    /// and rendering it would blank the whole panel on every refresh - bearable
    /// for a refresh the user asked for, and not for one the filesystem asked
    /// for. Rebinding to another worktree is a first load and keeps the
    /// placeholder, because the rows on screen belong to a worktree nobody is
    /// looking at any more.
    ///
    /// Neither the mutation nor the failure belongs to a snapshot, so a reload
    /// must not drop them. A push can easily outlive the refresh it triggered,
    /// and a panel rebuilt without its mutation re-enables every command.
    ///
    /// History is carried on a narrower condition, because it is a walk from
    /// `HEAD` and only survives as long as `HEAD` does not move. That a page
    /// was asked for at all outlives the walk, and is carried whatever `HEAD`
    /// did.
    pub fn carry_mutation_into(&self, next: &mut Self) {
        if self.key != next.key {
            return;
        }
        if matches!(self.data_state, SidebarDataState::Ready)
            && matches!(next.data_state, SidebarDataState::Loading)
        {
            // The placeholder holds nothing this does not, so taking the whole
            // panel over is also how the mutation, the failure and the history
            // below are carried.
            *next = self.clone();
            next.reloading = true;
            return;
        }
        next.mutation = self.mutation;
        next.error = self.error.clone();
        next.commit_changes = self.commit_changes.clone();
        // The loading placeholder between two snapshots has not read `HEAD`
        // yet, and that gap must not look like a `HEAD` that moved.
        if next.head_oid.is_none() && !next.unborn {
            next.head_oid = self.head_oid.clone();
        }
        if next.head_oid == self.head_oid && next.history.is_empty() {
            next.history_requested = self.history_requested;
            next.history_loading = self.history_loading;
            next.history_error = self.history_error.clone();
            next.history = self.history.clone();
            next.history_loaded = self.history_loaded;
            next.history_complete = self.history_complete;
            next.next_history_page = self.next_history_page;
        }
    }

    /// What the panel says is happening, beside a spinner: the mutation it is
    /// running, or the reload it is waiting on.
    pub fn progress_label(&self) -> Option<&'static str> {
        self.mutation
            .map(MutationKind::progress_label)
            .or_else(|| self.reloading.then_some("Refreshing…"))
    }

    pub fn groups(&self) -> &[ChangeGroup] {
        &self.groups
    }

    pub fn has_changes(&self) -> bool {
        self.groups.iter().any(|group| !group.is_empty())
            || matches!(&self.branch_changes, BranchChanges::Ready(branch) if !branch.rows.is_empty())
    }

    /// Whether the working tree has anything uncommitted: what the Changes
    /// view lists and a commit could take. Unlike [`Self::has_changes`], the
    /// branch's committed changes do not count.
    pub fn has_uncommitted_changes(&self) -> bool {
        self.groups.iter().any(|group| !group.is_empty())
    }

    /// Whether this panel is bound to a Git worktree, so Changes can load.
    pub fn offers_changes(&self) -> bool {
        self.branch.is_some() || self.unborn || self.detached || self.head_oid.is_some()
    }

    pub fn group(&self, area: ChangeArea) -> Option<&ChangeGroup> {
        self.groups.iter().find(|group| group.area == area)
    }

    /// Where `path` sits among the files `scope` lists, in the panel's own
    /// order; `None` when that list isn't loaded.
    pub fn review_position(&self, scope: &ReviewScope, path: &RepoPath) -> Option<ReviewPosition> {
        let file = |entry: &crate::repository::DiffEntry| ReviewFile {
            path: entry.path.clone(),
            old_path: entry.old_path.clone(),
        };
        let (files, at): (Vec<ReviewFile>, _) = match scope {
            ReviewScope::Changes(area) => {
                let listed: Vec<&ChangeRow> = self.group(*area)?.listed().collect();
                let paths: Vec<&RepoPath> = listed.iter().map(|row| &row.entry.path).collect();
                let at = tree_position(&paths, path);
                (
                    listed
                        .iter()
                        .map(|row| ReviewFile {
                            path: row.entry.path.clone(),
                            old_path: row.entry.old_path.clone(),
                        })
                        .collect(),
                    at,
                )
            }
            ReviewScope::Branch => {
                let BranchChanges::Ready(branch) = &self.branch_changes else {
                    return None;
                };
                let listed: Vec<&BranchChangeRow> = branch.listed().collect();
                let paths: Vec<&RepoPath> = listed.iter().map(|row| &row.entry.path).collect();
                let at = tree_position(&paths, path);
                (listed.iter().map(|row| file(&row.entry)).collect(), at)
            }
            ReviewScope::Commit(oid) => {
                let changes = self
                    .commit_changes
                    .as_ref()
                    .filter(|changes| changes.commit.oid == *oid)?;
                let entries = changes.result.as_ref()?.as_ref().ok()?;
                // A commit's files are listed as Git gave them, and a
                // commit never loses one.
                let at = entries
                    .iter()
                    .position(|entry| entry.path == *path)
                    .ok_or(0);
                (entries.iter().map(file).collect(), at)
            }
        };
        Some(ReviewPosition { files, at })
    }

    /// True while a mutation is running, which disables every command so two
    /// index-touching operations can never be launched from one surface.
    pub fn busy(&self) -> bool {
        self.mutation.is_some()
    }

    /// Commit needs a message, something to commit, and no mutation in
    /// flight.
    pub fn can_commit(&self, message: &str) -> bool {
        !message.trim().is_empty() && self.has_commit_content() && !self.busy()
    }

    /// Whether a commit would record anything Git accepts: staged changes,
    /// or a merge whose conflicts are all resolved. Resolving every conflict
    /// in favour of ours leaves nothing staged, and the commit that
    /// concludes the merge is still required; Git creates it. Git refuses
    /// any commit while a path is still conflicted.
    pub fn has_commit_content(&self) -> bool {
        self.conflict_count() == 0 && (self.staged_count > 0 || self.concludes_operation())
    }

    /// Whether a commit with nothing staged concludes the operation's
    /// current step, which only a merge allows: Git calls such a cherry-pick
    /// or revert empty and refuses it, and [`Self::can_skip`] offers to drop
    /// it instead.
    pub fn concludes_operation(&self) -> bool {
        self.operation.as_ref().is_some_and(|operation| {
            operation.pending_commit && operation.kind == OperationKind::Merge
        }) && self.conflict_count() == 0
    }

    /// Whether the stopped cherry-pick, revert or rebase step has left
    /// nothing to commit, so the way on is to skip it: every conflict is
    /// resolved, nothing is staged, and a single pick is still pending or a
    /// rebase is between steps.
    pub fn can_skip(&self) -> bool {
        self.operation
            .as_ref()
            .is_some_and(|operation| match operation.kind {
                OperationKind::Merge => false,
                // `git rebase --skip` resets the working tree, which would
                // take unstaged edits with it.
                OperationKind::Rebase => !self.has_unstaged_changes(),
                OperationKind::CherryPick | OperationKind::Revert => operation.pending_commit,
            })
            && self.conflict_count() == 0
            && self.staged_count == 0
    }

    /// Whether the commit box commits through `--continue` rather than
    /// `git commit`. A rebase step is committed by the rebase, which keeps
    /// the replayed commit's author, and then goes on to the next step; so
    /// the box offers that, and there is one control for the step.
    pub fn commits_by_continuing(&self) -> bool {
        self.operation
            .as_ref()
            .is_some_and(|operation| operation.kind == OperationKind::Rebase)
    }

    /// Whether a tracked file has changes that are not staged. Git will not
    /// continue a rebase over them, and skipping a step resets them away.
    pub fn has_unstaged_changes(&self) -> bool {
        self.group(ChangeArea::Unstaged)
            .is_some_and(|group| !group.rows.is_empty())
    }

    /// How many paths are still conflicted.
    pub fn conflict_count(&self) -> usize {
        self.group(ChangeArea::Conflict)
            .map_or(0, |group| group.rows.len())
    }

    /// Push needs a non-detached branch that is actually ahead of an upstream.
    /// A branch with no upstream is published instead; see
    /// [`Self::can_publish`].
    pub fn can_push(&self) -> bool {
        self.branch.is_some()
            && !self.detached
            && !self.busy()
            && self.upstream.is_some()
            && !self.up_to_date
    }

    /// Publishing needs a branch Git could name, a remote to publish to, no
    /// upstream from either source, and no mutation in flight.
    ///
    /// Both sources are consulted because they fail apart. [`Self::upstream`]
    /// is built from the ref listing and is `None` both when the branch has no
    /// upstream and when this panel could not name the one it has, while
    /// `tracking` is what `git status` reported and knows the difference.
    pub fn can_publish(&self) -> bool {
        self.branch.is_some()
            && !self.detached
            && !self.busy()
            && self.upstream.is_none()
            && !self.upstream_reported()
            && !self.remotes.is_empty()
    }

    /// Why a branch that has commits cannot be pushed from here, which the
    /// disabled push control says in its tooltip, when the
    /// reason is not already plain: a detached `HEAD` says so beside the
    /// worktree, and an unborn branch has nothing to send. A branch whose
    /// name Git reported in bytes this cannot represent has both and still
    /// cannot be named back to Git; a `HEAD` that could not be read is
    /// neither; an upstream `git status` reported but this could not name
    /// cannot be pushed to without re-pointing the branch.
    pub fn unpushable_reason(&self) -> Option<&'static str> {
        // With no remote and no upstream there is nowhere a push could go,
        // so there is nothing to explain either.
        let nowhere = self.remotes.is_empty() && !self.upstream_reported();
        if self.folder || self.detached || self.unborn || nowhere {
            None
        } else if self.branch.is_none() {
            Some(if self.head_oid.is_some() {
                "This branch’s name has characters that can’t be passed back to Git."
            } else {
                "Couldn’t tell which branch is checked out."
            })
        } else if self.upstream.is_none() && self.upstream_reported() {
            Some("This branch’s upstream couldn’t be read.")
        } else {
            None
        }
    }

    /// Whether `git status` reported an upstream for the checked-out branch,
    /// whether or not it could be compared against or named.
    pub fn upstream_reported(&self) -> bool {
        match &self.tracking {
            TrackingState::NoUpstream => false,
            TrackingState::Compared { .. } => true,
            TrackingState::Unknown { upstream } => upstream.is_some(),
        }
    }

    /// Whether `path` currently appears in the given working-change `area`.
    pub fn has_change_path(&self, path: &Path, area: ChangeArea) -> bool {
        self.group(area).is_some_and(|group| {
            group
                .rows()
                .iter()
                .any(|row| row.entry.path.as_path() == path)
        })
    }

    /// Builds the working-diff descriptor and diff basis for opening `path`
    /// from `area`, returning `None` when `path` is not present in `area`.
    pub fn working_diff_target(
        &self,
        path: &RepoPath,
        area: ChangeArea,
    ) -> Option<(crate::repository_widget::RepositoryFile, DiffBasis)> {
        let find = |target_area| {
            self.group(target_area)
                .and_then(|group| group.rows().iter().find(|row| row.entry.path == *path))
        };
        find(area)?;
        let staged = find(ChangeArea::Staged);
        let unstaged = find(ChangeArea::Unstaged)
            .or_else(|| find(ChangeArea::Untracked))
            .or_else(|| find(ChangeArea::Conflict));
        let file = crate::repository_widget::RepositoryFile {
            path: path.as_path().to_owned(),
            staged: staged.is_some(),
            unstaged: unstaged.is_some(),
            staged_old_path: staged
                .and_then(|row| crate::repository_widget::OldPath::from_changed_path(&row.entry)),
            unstaged_old_path: unstaged
                .and_then(|row| crate::repository_widget::OldPath::from_changed_path(&row.entry)),
            ..Default::default()
        };
        let basis = if area == ChangeArea::Staged {
            DiffBasis::HeadToIndex
        } else {
            DiffBasis::IndexToWorktree
        };
        Some((file, basis))
    }
}

/// Formats a list of Git mutation failures as a single semicolon-separated string.
pub fn join_mutation_failures(failures: &[crate::repository::MutationFailure]) -> String {
    failures
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

/// Formats one worktree mutation outcome for user display, returning `None`
/// when the operation succeeded cleanly.
pub fn mutation_report(
    label: &str,
    outcome: Result<crate::repository::MutationOutcome, String>,
) -> Option<String> {
    use crate::repository::MutationOutcome;
    match outcome {
        Ok(MutationOutcome::Applied { .. }) => None,
        Ok(MutationOutcome::PartiallyApplied { paths, failures }) => Some(format!(
            "{label} applied to {} path(s); {}",
            paths.len(),
            join_mutation_failures(&failures)
        )),
        Ok(MutationOutcome::NotApplied { failure }) => Some(format!("{label} failed: {failure}")),
        Ok(MutationOutcome::OutcomeUnknown { failure }) => Some(format!(
            "{label} may or may not have run: {failure}. Checking what Git holds now."
        )),
        Err(error) => Some(format!("{label} could not run: {error}")),
    }
}

/// Formats a commit outcome and reports whether a commit was actually created
/// (so callers only clear the commit message draft on real creation).
pub fn commit_report(
    outcome: Result<crate::repository::CommitOutcome, String>,
) -> (Option<String>, bool) {
    use crate::repository::CommitOutcome;
    match outcome {
        Ok(CommitOutcome::Created { warnings, .. }) if warnings.is_empty() => (None, true),
        Ok(CommitOutcome::Created { warnings, .. }) => (
            Some(format!(
                "Commit created, but {}",
                join_mutation_failures(&warnings)
            )),
            true,
        ),
        Ok(CommitOutcome::NotCreated { failure }) => {
            (Some(format!("Commit failed: {failure}")), false)
        }
        Ok(CommitOutcome::OutcomeUnknown { failure }) => (
            Some(format!(
                "Commit may or may not have been created: {failure}. Checking what Git holds now."
            )),
            false,
        ),
        Err(error) => (Some(format!("Commit could not run: {error}")), false),
    }
}

/// Formats a push outcome for user display, returning `None` on success.
pub fn push_report(outcome: Result<crate::repository::PushOutcome, String>) -> Option<String> {
    use crate::repository::{MutationFailure, PushOutcome};
    match outcome {
        Ok(PushOutcome::Pushed { .. }) => None,
        Ok(PushOutcome::NotPushed { failure }) => Some(format!("Push failed: {failure}")),
        Ok(PushOutcome::OutcomeUnknown {
            failure: MutationFailure::Reconciliation { reason },
        }) => Some(format!(
            "Push completed, but its published commit is uncertain: {reason}. Checking what Git holds now."
        )),
        Ok(PushOutcome::OutcomeUnknown { failure }) => Some(format!(
            "Push may or may not have reached the remote: {failure}. Checking what Git holds now."
        )),
        Err(error) => Some(format!("Push could not run: {error}")),
    }
}

#[cfg(test)]
mod report_tests {
    use super::*;
    use crate::repository::{CommitOutcome, MutationFailure, MutationOutcome, PushOutcome};

    #[test]
    fn commit_and_push_reports_distinguish_reconciliation_and_warnings() {
        assert_eq!(
            commit_report(Ok(CommitOutcome::Created {
                oid: crate::repository::Oid::parse_object(
                    "0123456789abcdef0123456789abcdef01234567"
                )
                .unwrap(),
                warnings: vec![MutationFailure::Reconciliation {
                    reason: "index busy".into(),
                }],
            })),
            (Some("Commit created, but index busy".into()), true)
        );
        assert_eq!(
            push_report(Ok(PushOutcome::OutcomeUnknown {
                failure: MutationFailure::Reconciliation {
                    reason: "ref unread".into(),
                },
            })),
            Some(
                "Push completed, but its published commit is uncertain: ref unread. Checking what Git holds now."
                    .into()
            )
        );
        assert_eq!(
            mutation_report("Stage", Ok(MutationOutcome::Applied { paths: Vec::new() })),
            None
        );
    }

    #[test]
    fn working_diff_target_preserves_staged_unstaged_flags_and_rename_paths() {
        let worktree_id = WorktreeId::new();
        let key = ActiveWorktreeKey {
            project_id: ProjectId::new(),
            worktree_id,
            canonical_path: PathBuf::from("/tmp/repo"),
        };
        let path = RepoPath::parse("src/new.rs").unwrap();
        let old = RepoPath::parse("src/old.rs").unwrap();
        let mut model = SourceControlModel::loading(key);
        model.groups = vec![
            ChangeGroup::new(
                worktree_id,
                ChangeArea::Staged,
                vec![ChangeRow::new(
                    worktree_id,
                    &ChangedPath {
                        path: path.clone(),
                        old_path: Some(old.clone()),
                        area: ChangeArea::Staged,
                        kind: ChangeKind::Renamed,
                        conflict: None,
                        submodule: false,
                        added_lines: None,
                        removed_lines: None,
                        index_oid: None,
                        link: Some(false),
                    },
                )],
            ),
            ChangeGroup::new(
                worktree_id,
                ChangeArea::Unstaged,
                vec![ChangeRow::new(
                    worktree_id,
                    &ChangedPath {
                        path: path.clone(),
                        old_path: None,
                        area: ChangeArea::Unstaged,
                        kind: ChangeKind::Modified,
                        conflict: None,
                        submodule: false,
                        added_lines: None,
                        removed_lines: None,
                        index_oid: None,
                        link: Some(false),
                    },
                )],
            ),
        ];

        let (file, basis) = model
            .working_diff_target(&path, ChangeArea::Staged)
            .expect("staged entry present");
        assert_eq!(basis, DiffBasis::HeadToIndex);
        assert!(file.staged);
        assert!(file.unstaged);
        assert_eq!(
            file.staged_old_path
                .as_ref()
                .map(crate::repository_widget::OldPath::path),
            Some(old.as_path())
        );
        assert!(file.unstaged_old_path.is_none());

        let (_, unstaged_basis) = model
            .working_diff_target(&path, ChangeArea::Unstaged)
            .expect("unstaged entry present");
        assert_eq!(unstaged_basis, DiffBasis::IndexToWorktree);
        assert!(
            model
                .working_diff_target(&path, ChangeArea::Untracked)
                .is_none()
        );
        assert!(model.has_change_path(path.as_path(), ChangeArea::Staged));
        assert!(!model.has_change_path(path.as_path(), ChangeArea::Conflict));
    }
}
