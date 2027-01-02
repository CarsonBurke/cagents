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
        self.files_tree_cache.clear();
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

    /// Records that reading the worktree or folder failed. The reason is shown
    /// with a retry, above whatever rows were read before.
    pub fn read_failed(&mut self, reason: impl Into<String>) {
        self.set_reloading(false);
        let reason = reason.into();
        // What an earlier filter found doesn't answer the one that failed.
        let searched = self
            .listing
            .take_if(|listing| !listing.query.is_empty())
            .is_some();
        if matches!(self.data_state, SidebarDataState::Ready) && !searched {
            self.read_error = Some(reason);
        } else {
            self.data_state = SidebarDataState::Error(reason);
        }
    }

    /// Records that a read, whose answers hashed to `digest`, found what these
    /// rows show.
    pub fn read_unchanged(&mut self, digest: Option<SnapshotDigest>) {
        self.set_reloading(false);
        self.read_error = None;
        self.set_source_digest(digest);
    }

    /// Why the last load failed, while nothing has loaded since.
    pub fn failure(&self) -> Option<&str> {
        match &self.data_state {
            SidebarDataState::Error(reason) => Some(reason),
            SidebarDataState::Loading | SidebarDataState::Ready => self.read_error.as_deref(),
        }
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
            head: HeadState::Unknown,
            head_oid: None,
            unborn: false,
            upstream: None,
            upstream_oid: None,
            up_to_date: false,
            tracking: TrackingState::NoUpstream,
            remotes: Vec::new(),
            mutation: None,
            mutation_wait: MutationWait::Brief,
            index_clicks: None,
            settled_clicks: IndexClicks::default(),
            error: None,
            staged_count: 0,
            operation: None,
            untracked_overflow: false,
            untracked_overflow_count: 0,
            untracked_overflow_at_least: false,
            upstream_replaced: 0,
            upstream_others: None,
            files: Vec::new(),
            files_tree_cache: source_control_model::FilesTreeCache::default(),
            ignored_directory_errors: BTreeMap::new(),
            groups: Vec::new(),
            change_count_label: None,
            totals: digest::Totals::default(),
            changed: digest::ChangedIndex::default(),
            branch_changes: BranchChanges::Unavailable("No branch comparison available."),
            history: Vec::new(),
            commit_changes: None,
            reviewed_commit: None,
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
            read_error: None,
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
            head: snapshot.status.head.clone(),
            head_oid,
            unborn,
            upstream: upstream_push_target(snapshot),
            upstream_oid: upstream_oid(snapshot),
            up_to_date: matches!(
                snapshot.status.tracking,
                TrackingState::Compared { ahead: 0, .. }
            ),
            tracking: snapshot.status.tracking.clone(),
            remotes,
            mutation: None,
            mutation_wait: MutationWait::Brief,
            index_clicks: None,
            settled_clicks: IndexClicks::default(),
            error: None,
            staged_count,
            operation: snapshot.operation.clone(),
            untracked_overflow: snapshot.status.untracked_overflow,
            untracked_overflow_count: snapshot.status.untracked_overflow_count,
            untracked_overflow_at_least: snapshot.status.untracked_overflow_at_least,
            upstream_replaced: snapshot.upstream_replaced,
            upstream_others: snapshot.upstream_others.clone(),
            files,
            files_tree_cache: source_control_model::FilesTreeCache::default(),
            ignored_directory_errors: snapshot.files.ignored_directory_errors.clone(),
            groups,
            change_count_label,
            totals,
            changed: digest::ChangedIndex::default(),
            branch_changes: BranchChanges::Unavailable("No branch comparison available."),
            history: Vec::new(),
            commit_changes: None,
            reviewed_commit: None,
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
            read_error: None,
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
    fn set_source_digest(&mut self, digest: Option<SnapshotDigest>) {
        if self.source_snapshot.is_some() {
            self.source_digest = digest;
        }
    }

    /// False while the Files tree was deliberately left unbuilt.
    pub fn files_built(&self) -> bool {
        self.files_built
    }

    /// True when the snapshot that built this model skipped listing untracked
    /// files (because `Untracked` was collapsed or overflowed).
    pub fn untracked_omitted(&self) -> bool {
        self.totals.untracked_omitted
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
    /// Showing `History` is the only thing that ever asks for a page, and the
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
        if !reloading {
            self.settled_clicks = IndexClicks::default();
        }
    }

    pub fn set_mutation(&mut self, mutation: Option<MutationKind>) {
        self.mutation = mutation;
        self.mutation_wait = MutationWait::default();
    }

    pub fn set_mutation_wait(&mut self, wait: MutationWait) {
        self.mutation_wait = wait;
    }

    pub fn set_index_clicks(&mut self, clicks: Option<Arc<IndexClicks>>) {
        self.index_clicks = clicks;
    }

    /// Keeps the clicks Git has just settled marked until a read that began
    /// since then lands. The next click may come before it does.
    pub fn settle_index_clicks(&mut self) {
        if let Some(clicks) = self.index_clicks.take() {
            self.settled_clicks.append(&clicks);
        }
    }

    /// Whether Git lists `path` as an unresolved conflict.
    pub fn is_conflicted(&self, path: &RepoPath) -> bool {
        self.group(ChangeArea::Conflict)
            .is_some_and(|conflicts| conflicts.visible_path(path).is_some())
    }

    /// Whether the upstream already has the last commit, so that amending it
    /// splits the branch from its upstream.
    pub fn head_is_pushed(&self) -> bool {
        self.upstream.is_some() && self.up_to_date
    }

    /// Whether a file Git tracks has changes to commit, which Git refuses to
    /// rebase over. It looks past those inside a submodule.
    pub fn has_tracked_changes(&self) -> bool {
        self.groups
            .iter()
            .filter(|group| group.area != ChangeArea::Untracked)
            .flat_map(|group| group.rows())
            .any(|row| !row.entry.submodule)
    }

    /// Whether another stage or unstage would be taken now: with nothing
    /// running, or queued behind a mutation that leaves the working tree's
    /// changes as the user sees them.
    pub fn accepts_index_changes(&self) -> bool {
        match self.mutation {
            None => true,
            Some(kind) => kind.queues_index_changes() && self.index_clicks.is_some(),
        }
    }

    /// What to say of `path` in `area` when it was staged or unstaged and
    /// doesn't show it yet.
    pub(super) fn pending_index_change(
        &self,
        area: ChangeArea,
        path: &RepoPath,
    ) -> Option<&'static str> {
        let clicked = self.busy()
            && self
                .index_clicks
                .as_ref()
                .is_some_and(|clicks| clicks.contains(area, path));
        if clicked
            && matches!(
                self.mutation,
                Some(MutationKind::Push | MutationKind::Fetch)
            )
        {
            return Some("Waiting…");
        }
        (clicked || self.settled_clicks.contains(area, path)).then_some(match area {
            ChangeArea::Staged => "Unstaging…",
            _ => "Staging…",
        })
    }

    pub fn set_error(&mut self, error: Option<MutationProblem>) {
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
        next.mutation_wait = self.mutation_wait;
        // The rows just read show every click settled before the read began,
        // which a read does afresh each time some settle.
        next.index_clicks = self.index_clicks.clone();
        next.error = self.error.clone();
        if next.branch != self.branch
            && let Some(problem) = &mut next.error
        {
            // It was another branch the remote was ahead of.
            problem.behind = false;
        }
        next.commit_changes = self.commit_changes.clone();
        next.reviewed_commit = self.reviewed_commit.clone();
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

    /// Why changes can't be put aside or taken back now. Git does neither
    /// before the first commit, or while it stopped at conflicts.
    pub fn stash_refusal(&self) -> Option<Cow<'static, str>> {
        if self.busy() {
            Some("Git operation in progress".into())
        } else if let Some(operation) = &self.operation {
            Some(format!("Finish or abort the {} first", operation.kind.noun()).into())
        } else if self.conflict_count() > 0 {
            Some("Resolve the conflicts first".into())
        } else if self.head_oid.is_none() {
            Some("This branch has no commits yet".into())
        } else {
            None
        }
    }

    /// What a stash of the changes is called: the first file and how many
    /// more, as in `notes.md and 3 more`.
    pub fn stash_message(&self) -> Option<String> {
        let mut paths = self
            .groups
            .iter()
            .flat_map(ChangeGroup::rows)
            .map(|row| &row.entry.path);
        let first = paths.next()?;
        let more = paths
            .filter(|path| *path != first)
            .collect::<HashSet<_>>()
            .len();
        let name = first
            .as_path()
            .file_name()
            .unwrap_or(first.as_os_str())
            .to_string_lossy()
            .replace(char::is_control, " ");
        Some(match more {
            0 => name,
            more => format!("{name} and {more} more"),
        })
    }

    /// Whether this panel is bound to a Git worktree, so Changes can load.
    pub fn offers_changes(&self) -> bool {
        self.branch.is_some() || self.unborn || self.detached || self.head_oid.is_some()
    }

    pub fn group(&self, area: ChangeArea) -> Option<&ChangeGroup> {
        self.groups.iter().find(|group| group.area == area)
    }

    /// Goes back from the open commit to the history. Its files are kept
    /// while a pane is `reading` one of them.
    pub fn close_commit(&mut self, reading: bool) {
        let closed = self.commit_changes.take();
        if reading {
            self.reviewed_commit = closed;
        }
    }

    /// The files of commit `oid`, once read, whether or not the panel is
    /// still showing them.
    pub fn commit_files(&self, oid: &Oid) -> Option<&CommitChanges> {
        [&self.commit_changes, &self.reviewed_commit]
            .into_iter()
            .flatten()
            .find(|changes| changes.commit.oid == *oid && matches!(changes.result, Some(Ok(_))))
    }

    /// Where `path` sits among the files `scope` lists, in the panel's own
    /// order; `None` when that list isn't loaded.
    pub fn review_position(
        &self,
        scope: &ReviewScope,
        path: &RepoPath,
    ) -> Option<ReviewPosition<'_>> {
        let files: Vec<ReviewEntry<'_>> = match scope {
            ReviewScope::Changes(area) => self
                .group(*area)?
                .listed()
                .map(|row| ReviewEntry::from(&row.entry))
                .collect(),
            ReviewScope::Branch => {
                let BranchChanges::Ready(branch) = &self.branch_changes else {
                    return None;
                };
                return Some(branch.review_position(path));
            }
            ReviewScope::Commit(oid) => {
                let files = self.commit_files(oid)?.result.as_ref()?.as_ref().ok()?;
                files.iter().map(ReviewEntry::from).collect()
            }
        };
        let at = match scope {
            // A commit's files are listed as Git gave them, and a commit
            // never loses one.
            ReviewScope::Commit(_) => files.iter().position(|entry| entry.path == path).ok_or(0),
            ReviewScope::Changes(_) | ReviewScope::Branch => {
                let paths: Vec<&RepoPath> = files.iter().map(|entry| entry.path).collect();
                tree_position(&paths, path)
            }
        };
        Some(ReviewPosition { files, at })
    }

    /// Whether the branch and its upstream each have commits the other
    /// doesn't, which an agent can settle while the question is open.
    pub fn can_ask_how_to_pull(&self) -> bool {
        self.operation.is_none()
            && self.upstream_replaced == 0
            && matches!(
                self.tracking,
                TrackingState::Compared { ahead, behind, .. } if ahead > 0 && behind > 0
            )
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

    /// Everything a commit could take while nothing is staged: the unstaged
    /// and untracked files, which "Commit all" stages and commits. Empty once
    /// anything is staged, since that is then the choice of what to commit,
    /// during an operation, whose steps are resolved file by file, and when
    /// untracked files weren't read, so none is left out unsaid.
    pub fn commit_all_selection(&self) -> Vec<PathSelection> {
        if !self.commits_all() {
            return Vec::new();
        }
        self.commit_all_rows().map(ChangeRow::selection).collect()
    }

    /// Whether [`Self::commit_all_selection`] has anything.
    pub fn commits_all(&self) -> bool {
        self.operation.is_none()
            && self.staged_count == 0
            // A file staged a moment ago isn't counted until the next read.
            && self.settled_clicks.is_empty()
            && self.conflict_count() == 0
            && !self.totals.untracked_omitted
            && !self.untracked_overflow
            && self.commit_all_rows().next().is_some()
    }

    /// Whether untracked files were left out of the last read, because their
    /// section is folded or there are too many to list.
    pub fn omits_untracked(&self) -> bool {
        self.totals.untracked_omitted || self.untracked_overflow
    }

    fn uncommitted_rows(&self) -> impl Iterator<Item = &ChangeRow> {
        [ChangeArea::Unstaged, ChangeArea::Untracked]
            .into_iter()
            .filter_map(|area| self.group(area))
            .flat_map(|group| &group.rows)
    }

    /// The rows [`Self::commit_all_selection`] takes. A repository inside this
    /// one isn't a file of it: committing one records a pointer nobody asked
    /// for, so it is staged by hand.
    fn commit_all_rows(&self) -> impl Iterator<Item = &ChangeRow> {
        self.uncommitted_rows().filter(|row| !row.entry.submodule)
    }

    /// How many files [`Self::commit_all_selection`] takes, and whether it
    /// leaves out a repository inside this one.
    pub fn commit_all_extent(&self) -> (usize, bool) {
        (
            self.commit_all_rows().count(),
            self.uncommitted_rows().any(|row| row.entry.submodule),
        )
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

    /// The checkout as it is shown, for a commit to be held to.
    pub fn shown_checkout(&self) -> crate::repository::ShownCheckout {
        crate::repository::ShownCheckout {
            head: self.head.clone(),
            operation: self.operation.as_ref().map(|operation| operation.kind),
        }
    }

    /// The step the operation in progress is shown at.
    pub fn shown_step(&self) -> Option<crate::repository::ShownStep> {
        let operation = self.operation.as_ref()?;
        Some(crate::repository::ShownStep {
            head: self.head_oid.as_deref().map(str::to_owned),
            progress: operation.progress,
        })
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
        let conflict = find(ChangeArea::Conflict);
        let staged = find(ChangeArea::Staged);
        let unstaged = find(ChangeArea::Unstaged)
            .or_else(|| find(ChangeArea::Untracked))
            .or(conflict);
        let status = conflict.map(|row| {
            let [x, y] = row.entry.conflict.map_or([b'U', b'U'], ConflictKind::code);
            [x, y].map(char::from).into_iter().collect()
        });
        let file = crate::repository_widget::RepositoryFile {
            path: path.as_path().to_owned(),
            staged: staged.is_some() || conflict.is_some(),
            unstaged: unstaged.is_some(),
            status,
            conflicted: conflict.is_some(),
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

/// The user-facing Git action whose outcome is being reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationOperation {
    Stage,
    MarkResolved,
    Unstage,
    Discard,
    /// Undoing a discard, or the choice of a conflict's side.
    RestoreDiscarded,
    ResolveConflict,
    Commit,
    Push,
    Fetch,
    Pull,
    Abort(Option<crate::repository::OperationKind>),
    Continue(Option<crate::repository::OperationKind>),
    Skip,
    Stash,
    RestoreStash,
    DropStash,
    AddToGitignore,
}

impl MutationOperation {
    fn noun(self) -> &'static str {
        match self {
            Self::Stage => "Staging",
            Self::MarkResolved => "Marking files resolved",
            Self::Unstage => "Unstaging",
            Self::Discard => "Discard",
            Self::RestoreDiscarded => "Undo",
            Self::ResolveConflict => "Resolving the conflict",
            Self::Commit => "Commit",
            Self::Push => "Push",
            Self::Fetch => "Fetch",
            Self::Pull => "Pull",
            Self::Abort(_) => "Abort",
            Self::Continue(_) => "Continue",
            Self::Skip => "Skip",
            Self::Stash => "Stashing",
            Self::RestoreStash => "Restoring the stash",
            Self::DropStash => "Deleting the stash",
            Self::AddToGitignore => "Adding to .gitignore",
        }
    }
}

/// The paths whose stage or unstage was clicked and is not on screen yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexClicks {
    staging: HashSet<RepoPath>,
    unstaging: HashSet<RepoPath>,
}

impl IndexClicks {
    /// Adds a click. The last one on a path decides what becomes of it.
    pub fn extend(&mut self, unstage: bool, paths: impl IntoIterator<Item = RepoPath>) {
        let (into, from) = if unstage {
            (&mut self.unstaging, &mut self.staging)
        } else {
            (&mut self.staging, &mut self.unstaging)
        };
        for path in paths {
            from.remove(&path);
            into.insert(path);
        }
    }

    /// Takes back a click that Git refused.
    pub fn remove<'a>(&mut self, unstage: bool, paths: impl IntoIterator<Item = &'a RepoPath>) {
        let clicks = if unstage {
            &mut self.unstaging
        } else {
            &mut self.staging
        };
        for path in paths {
            clicks.remove(path);
        }
    }

    fn is_empty(&self) -> bool {
        self.staging.is_empty() && self.unstaging.is_empty()
    }

    fn append(&mut self, later: &Self) {
        self.extend(false, later.staging.iter().cloned());
        self.extend(true, later.unstaging.iter().cloned());
    }

    fn contains(&self, area: ChangeArea, path: &RepoPath) -> bool {
        match area {
            ChangeArea::Staged => self.unstaging.contains(path),
            _ => self.staging.contains(path),
        }
    }
}

/// How far a source-control mutation got when it did not succeed cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MutationReportOutcome {
    /// Completed, but Git or post-step preservation reported non-fatal warnings
    /// (for example a failing post-commit hook or discard-recovery warning).
    SucceededWithWarnings { warnings: usize },
    /// Part of the request succeeded and part failed.
    /// `applied` is the distinct count of affected paths (`0` for sequence
    /// steps like Continue/Skip where `paths` is empty), and `failed_paths` is
    /// `Some(n)` when every failure maps to a distinct unapplied path.
    Partial {
        applied: usize,
        failed_paths: Option<usize>,
    },
    /// Nothing was applied, or the worker failed before running Git.
    Failed,
    /// Git finished the write/push, but post-operation reconciliation could
    /// not confirm the published result.
    CompletedUncertain,
    /// Git exited in a way that leaves whether anything changed unknown.
    Uncertain,
    /// The user stopped it before it did anything.
    Cancelled,
    /// The user stopped it, and whether it had already finished is unknown.
    CancelledUncertain,
}

/// Structured report returned when a source-control mutation does not succeed
/// cleanly. Clean success continues to return `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationReport {
    pub operation: MutationOperation,
    pub outcome: MutationReportOutcome,
    /// Affected paths (such as `PartiallyApplied::paths` or `ConflictMarkers::paths`).
    pub paths: Vec<crate::repository::RepoPath>,
    /// Why, in a few lines: what Git or a hook said, or this program's own
    /// reason.
    pub cause: String,
    /// Everything Git and its hooks printed, when `cause` leaves some out.
    pub output: Option<String>,
    /// Git ended by itself, so cancelling afterwards didn't cause this.
    git_exited: bool,
    /// Git turned the request down, perhaps because of only one of the paths
    /// it named.
    pub refused: bool,
    /// The remote refused a push for commits the branch doesn't have.
    behind: bool,
    /// True specifically when staging was refused because conflict markers remain.
    pub conflict_markers: bool,
}

/// Why a mutation failed, as [`MutationReport`] gives it.
struct Cause {
    summary: String,
    output: Option<String>,
    /// See [`MutationReport::git_exited`].
    git_exited: bool,
    /// See [`MutationReport::behind`].
    behind: bool,
}

/// How many lines, or failures, a summary gives before the rest are left to
/// the whole output.
const CAUSE_LINES: usize = 4;

impl Cause {
    fn said(reason: String) -> Self {
        Self {
            summary: reason,
            output: None,
            git_exited: false,
            behind: false,
        }
    }

    fn of(failure: &crate::repository::MutationFailure) -> Self {
        match failure {
            crate::repository::MutationFailure::Process(failure) => Self::of_process(failure),
            other => Self::said(other.to_string()),
        }
    }

    fn of_all(failures: &[crate::repository::MutationFailure]) -> Self {
        if let [failure] = failures {
            return Self::of(failure);
        }
        if failures.len() <= CAUSE_LINES {
            return Self::said(join_mutation_failures(failures));
        }
        Self {
            summary: format!(
                "{}; and {} more",
                join_mutation_failures(&failures[..CAUSE_LINES]),
                failures.len() - CAUSE_LINES
            ),
            output: Some(
                failures
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            git_exited: false,
            behind: false,
        }
    }

    /// The end of what Git and its hooks printed, which is where a hook says
    /// what it refused, without the advice Git adds for a terminal.
    fn of_process(failure: &crate::process::ProcessFailure) -> Self {
        use crate::process::ProcessFailureKind;
        let lines = failure.output_lines();
        let git_exited = failure.kind == ProcessFailureKind::Exit;
        let mut summary: Vec<&str> = Vec::new();
        match failure.kind {
            ProcessFailureKind::Exit => {}
            ProcessFailureKind::Cancelled => summary.push("It was cancelled."),
            ProcessFailureKind::TimedOut => {
                summary.push("Git was stopped because it took too long.");
            }
            _ => return Self::said(failure.to_string()),
        }
        let refusal = push_refusal(&lines);
        if refusal.is_none()
            && let Some(remedy) = crate::repository::git_remedy(failure)
        {
            return Self {
                output: Some(lines.join("\n")),
                git_exited,
                ..Self::said(remedy)
            };
        }
        let lead = summary.len();
        let behind = refusal == Some(PushRefusal::Behind);
        match refusal {
            Some(PushRefusal::Behind) => {
                summary.push("The remote branch has commits this one doesn’t.")
            }
            Some(PushRefusal::Other(reason)) => summary.push(reason),
            None => {}
        }
        let telling = lines
            .iter()
            .map(String::as_str)
            .filter(|line| {
                !line.starts_with("hint:") && !line.starts_with("error: failed to push some refs")
            })
            // Git's own table of refs, which `push_refusal` reads.
            .filter(|line| summary.len() == lead || line.starts_with("remote:"))
            .collect::<Vec<_>>();
        summary.extend(&telling[telling.len().saturating_sub(CAUSE_LINES)..]);
        if summary.len() == lead {
            summary.extend(lines.first().map(String::as_str));
        }
        if summary.is_empty() {
            return Self {
                git_exited,
                ..Self::said(match failure.exit_code {
                    Some(code) => format!("Git exited with status {code} without saying why."),
                    None => failure.to_string(),
                })
            };
        }
        let shown = summary.len() - lead;
        Self {
            summary: summary.join("\n"),
            output: (lines.len() > shown || telling.len() != lines.len()).then(|| lines.join("\n")),
            git_exited,
            behind,
        }
    }
}

/// Why a mutation failed, for a surface that has its own words for which one.
pub fn failure_text(failure: &crate::repository::MutationFailure) -> String {
    Cause::of(failure).summary
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PushRefusal<'a> {
    /// The remote branch has commits the pushed one doesn't.
    Behind,
    /// Anything else, as Git put it.
    Other(&'a str),
}

/// Why the remote turned a push down, from the line `git push --porcelain`
/// prints for the ref: `!`, the refspec, then `[rejected] (fetch first)`.
fn push_refusal(lines: &[String]) -> Option<PushRefusal<'_>> {
    let summary = lines
        .iter()
        .filter(|line| line.starts_with("! ") && line.contains(":refs/"))
        .find_map(|line| line.find("[re").map(|at| &line[at..]))?;
    Some(
        if summary.ends_with("(fetch first)") || summary.ends_with("(non-fast-forward)") {
            PushRefusal::Behind
        } else {
            PushRefusal::Other(summary)
        },
    )
}

impl MutationReport {
    fn new(operation: MutationOperation, outcome: MutationReportOutcome, cause: Cause) -> Self {
        Self {
            operation,
            outcome,
            paths: Vec::new(),
            cause: cause.summary,
            output: cause.output,
            git_exited: cause.git_exited,
            refused: false,
            behind: cause.behind,
            conflict_markers: false,
        }
    }

    /// The report of a mutation the user asked to cancel. One that failed
    /// failed because of that, unless Git had already ended by itself and its
    /// reason still stands; one that got further says so itself.
    pub fn cancelled(mut self) -> Self {
        if self.git_exited {
            return self;
        }
        let outcome = match self.outcome {
            MutationReportOutcome::Failed => MutationReportOutcome::Cancelled,
            MutationReportOutcome::Uncertain => MutationReportOutcome::CancelledUncertain,
            _ => return self,
        };
        self.outcome = outcome;
        self.cause.clear();
        self.output = None;
        self
    }

    /// This report with a later one's beside it, for a queue that reports
    /// once. The headline is the more serious one's, or else the first's; what
    /// the other says of a different operation comes with its own.
    #[must_use]
    pub fn and(mut self, later: Self) -> Self {
        let weight = |report: &Self| match report.outcome {
            MutationReportOutcome::Failed => 2,
            MutationReportOutcome::Cancelled => 0,
            _ => 1,
        };
        if weight(&later) > weight(&self) {
            return later.and(self);
        }
        let mut other = later.cause.trim().to_owned();
        if later.operation != self.operation {
            other = format!("{} {other}", later.headline_for(None));
        }
        let other = other.trim();
        if !other.is_empty() && !self.cause.contains(other) {
            if !self.cause.is_empty() {
                self.cause.push('\n');
            }
            self.cause.push_str(other);
        }
        self.output = match (self.output, later.output) {
            (Some(first), Some(second)) if first != second => Some(format!("{first}\n{second}")),
            (first, second) => first.or(second),
        };
        self
    }

    /// What the panel says about this beneath the worktree's header.
    pub fn problem(&self) -> MutationProblem {
        MutationProblem {
            headline: self.headline_for(None),
            cause: self.cause.trim().to_owned(),
            output: self.output.clone(),
            behind: self.behind,
        }
    }

    /// Builds a structured failure report when the background worker task
    /// failed before returning a Git outcome.
    pub fn worker_failed(operation: MutationOperation, error: impl std::fmt::Display) -> Self {
        Self::new(
            operation,
            MutationReportOutcome::Failed,
            Cause::said(format!("Git worker failed: {error}")),
        )
    }

    /// Whether this report represents an outright failure (`NoticeSeverity::Error`)
    /// rather than a partial outcome, warning, or uncertain state (`NoticeSeverity::Warning`).
    pub fn is_error(&self) -> bool {
        matches!(self.outcome, MutationReportOutcome::Failed)
    }

    /// Plain-language headline describing what happened. Pass `Some(location)`
    /// (such as `"~/repo"`) for global notices where the worktree isn't implicit,
    /// or `None` for the inline caption beneath that worktree's header.
    pub fn headline_for(&self, location: Option<&str>) -> String {
        let in_loc = location.map(|loc| format!(" in {loc}")).unwrap_or_default();
        match &self.outcome {
            MutationReportOutcome::Failed => {
                if self.conflict_markers {
                    return format!("Couldn't stage{in_loc}: conflict markers remain.");
                }
                match self.operation {
                    MutationOperation::Stage => format!("Couldn't stage changes{in_loc}."),
                    MutationOperation::MarkResolved => {
                        format!("Couldn't mark files resolved{in_loc}.")
                    }
                    MutationOperation::Unstage => format!("Couldn't unstage changes{in_loc}."),
                    MutationOperation::Discard => format!("Couldn't discard changes{in_loc}."),
                    MutationOperation::RestoreDiscarded => {
                        format!("Couldn't put the files back{in_loc}.")
                    }
                    MutationOperation::ResolveConflict => {
                        format!("Couldn't resolve the conflict{in_loc}.")
                    }
                    MutationOperation::Commit => format!("Couldn't commit{in_loc}."),
                    MutationOperation::Push => format!("Couldn't push{in_loc}."),
                    MutationOperation::Fetch => format!("Couldn't fetch{in_loc}."),
                    MutationOperation::Pull => format!("Couldn't pull{in_loc}."),
                    MutationOperation::Abort(kind) => {
                        format!("Couldn't abort the {}{in_loc}.", operation_noun(kind))
                    }
                    MutationOperation::Continue(kind) => {
                        format!("Couldn't continue the {}{in_loc}.", operation_noun(kind))
                    }
                    MutationOperation::Skip => format!("Couldn't skip the step{in_loc}."),
                    MutationOperation::Stash => format!("Couldn't stash the changes{in_loc}."),
                    MutationOperation::RestoreStash => {
                        format!("Couldn't restore the stash{in_loc}.")
                    }
                    MutationOperation::DropStash => format!("Couldn't delete the stash{in_loc}."),
                    MutationOperation::AddToGitignore => {
                        format!("Couldn't add to .gitignore{in_loc}.")
                    }
                }
            }
            MutationReportOutcome::SucceededWithWarnings { warnings } => {
                let suffix = if *warnings == 1 {
                    "with a warning"
                } else {
                    "with warnings"
                };
                match self.operation {
                    MutationOperation::Commit => format!("Committed{in_loc}, {suffix}."),
                    MutationOperation::Push => format!(
                        "Published{in_loc}, but this branch isn’t linked to the remote one yet. Publish again to link it."
                    ),
                    MutationOperation::Discard if !self.paths.is_empty() => format!(
                        "Discarded {}{in_loc}, {suffix}.",
                        file_count(self.paths.len())
                    ),
                    MutationOperation::Stage if !self.paths.is_empty() => {
                        format!("Staged {}{in_loc}, {suffix}.", file_count(self.paths.len()))
                    }
                    MutationOperation::Unstage if !self.paths.is_empty() => format!(
                        "Unstaged {}{in_loc}, {suffix}.",
                        file_count(self.paths.len())
                    ),
                    MutationOperation::MarkResolved if !self.paths.is_empty() => format!(
                        "Marked {} resolved{in_loc}, {suffix}.",
                        file_count(self.paths.len())
                    ),
                    MutationOperation::AddToGitignore => {
                        format!("Added to .gitignore{in_loc}, but another rule still includes it.")
                    }
                    _ => format!("Finished{in_loc}, {suffix}."),
                }
            }
            MutationReportOutcome::Partial {
                applied,
                failed_paths,
            } => {
                if self.operation == MutationOperation::ResolveConflict {
                    format!("Resolving the conflict{in_loc} didn't finish cleanly.")
                } else if *applied > 0 {
                    if let Some(failed) = failed_paths {
                        let total = applied.saturating_add(*failed);
                        match self.operation {
                            MutationOperation::Stage => {
                                format!("Staged {applied} of {total} files{in_loc}.")
                            }
                            MutationOperation::MarkResolved => {
                                format!("Marked {applied} of {total} files resolved{in_loc}.")
                            }
                            MutationOperation::Unstage => {
                                format!("Unstaged {applied} of {total} files{in_loc}.")
                            }
                            MutationOperation::Discard => {
                                format!("Discarded {applied} of {total} files{in_loc}.")
                            }
                            MutationOperation::RestoreDiscarded => {
                                format!("Restored {applied} of {total} files{in_loc}.")
                            }
                            _ => format!("Updated {applied} of {total} files{in_loc}."),
                        }
                    } else {
                        let files = file_count(*applied);
                        match self.operation {
                            MutationOperation::Stage => {
                                format!(
                                    "Staged {files}{in_loc}, but the operation didn't finish cleanly."
                                )
                            }
                            MutationOperation::MarkResolved => format!(
                                "Marked {files} resolved{in_loc}, but the operation didn't finish cleanly."
                            ),
                            MutationOperation::Unstage => format!(
                                "Unstaged {files}{in_loc}, but the operation didn't finish cleanly."
                            ),
                            MutationOperation::Discard => format!(
                                "Discarded {files}{in_loc}, but the operation didn't finish cleanly."
                            ),
                            MutationOperation::RestoreDiscarded => format!(
                                "Restored {files}{in_loc}, but the operation didn't finish cleanly."
                            ),
                            _ => format!(
                                "Updated {files}{in_loc}, but the operation didn't finish cleanly."
                            ),
                        }
                    }
                } else {
                    match self.operation {
                        MutationOperation::Continue(kind) => format!(
                            "Continued part of the {}{in_loc}, then stopped.",
                            operation_noun(kind)
                        ),
                        MutationOperation::Skip => {
                            format!("Skipped a step{in_loc}, then stopped.")
                        }
                        MutationOperation::Pull => {
                            format!("The pull{in_loc} didn't finish cleanly.")
                        }
                        MutationOperation::Stash | MutationOperation::RestoreStash => {
                            format!("{}{in_loc} didn't finish cleanly.", self.operation.noun())
                        }
                        _ => format!("Only part of the operation finished{in_loc}."),
                    }
                }
            }
            MutationReportOutcome::Cancelled => {
                format!("{} cancelled{in_loc}.", self.operation.noun())
            }
            MutationReportOutcome::CancelledUncertain => match self.operation {
                MutationOperation::Push => {
                    format!("Push cancelled{in_loc}, but it may already have reached the remote.")
                }
                operation => format!(
                    "{} cancelled{in_loc}, but part of it may have finished. Checking what Git holds now.",
                    operation.noun()
                ),
            },
            MutationReportOutcome::CompletedUncertain => match self.operation {
                MutationOperation::Push => format!(
                    "Push completed{in_loc}, but its published commit couldn't be confirmed. Checking what Git holds now."
                ),
                _ => format!(
                    "Finished{in_loc}, but its final state couldn't be confirmed. Checking what Git holds now."
                ),
            },
            MutationReportOutcome::Uncertain => match self.operation {
                MutationOperation::Push => format!(
                    "Push{in_loc} may or may not have reached the remote. Checking what Git holds now."
                ),
                MutationOperation::Commit => format!(
                    "Commit{in_loc} may or may not have been created. Checking what Git holds now."
                ),
                MutationOperation::Fetch
                | MutationOperation::Pull
                | MutationOperation::Stash
                | MutationOperation::RestoreStash
                | MutationOperation::DropStash
                | MutationOperation::AddToGitignore
                | MutationOperation::ResolveConflict => format!(
                    "{}{in_loc} may or may not have finished. Checking what Git holds now.",
                    self.operation.noun()
                ),
                MutationOperation::Stage => format!(
                    "Staging{in_loc} may or may not have finished. Checking what Git holds now."
                ),
                MutationOperation::MarkResolved => format!(
                    "Marking files resolved{in_loc} may or may not have finished. Checking what Git holds now."
                ),
                MutationOperation::Unstage => format!(
                    "Unstaging{in_loc} may or may not have finished. Checking what Git holds now."
                ),
                MutationOperation::Discard => format!(
                    "Discarding changes{in_loc} may or may not have finished. Checking what Git holds now."
                ),
                MutationOperation::RestoreDiscarded => format!(
                    "Putting the files back{in_loc} may or may not have finished. Checking what Git holds now."
                ),
                MutationOperation::Abort(kind) => format!(
                    "Aborting the {}{in_loc} may or may not have finished. Checking what Git holds now.",
                    operation_noun(kind)
                ),
                MutationOperation::Continue(kind) => format!(
                    "Continuing the {}{in_loc} may or may not have finished. Checking what Git holds now.",
                    operation_noun(kind)
                ),
                MutationOperation::Skip => format!(
                    "Skipping the step{in_loc} may or may not have finished. Checking what Git holds now."
                ),
            },
        }
    }

    /// Plain headline paired with the raw cause on a second line for surfaces
    /// that show a single text string rather than a separate details drawer.
    pub fn into_single_text(self, location: Option<&str>) -> String {
        let headline = self.headline_for(location);
        let cause = self.cause.trim();
        if cause.is_empty() {
            headline
        } else {
            format!("{headline}\n{cause}")
        }
    }
}

fn file_count(count: usize) -> String {
    if count == 1 {
        "1 file".to_owned()
    } else {
        format!("{count} files")
    }
}

fn operation_noun(kind: Option<crate::repository::OperationKind>) -> &'static str {
    use crate::repository::OperationKind;
    match kind {
        Some(OperationKind::Merge) => "merge",
        Some(OperationKind::Rebase) => "rebase",
        Some(OperationKind::CherryPick) => "cherry-pick",
        Some(OperationKind::Revert) => "revert",
        None => "operation",
    }
}

/// Builds a structured report for one worktree mutation outcome, returning
/// `None` when the operation succeeded cleanly.
pub fn mutation_report(
    operation: MutationOperation,
    outcome: Result<crate::repository::MutationOutcome, String>,
) -> Option<MutationReport> {
    use crate::repository::{MutationFailure, MutationOutcome};
    match outcome {
        Ok(MutationOutcome::Applied { .. }) => None,
        Ok(MutationOutcome::PartiallyApplied { paths, failures }) => {
            let mut applied_set = std::collections::HashSet::with_capacity(paths.len());
            let mut deduped_paths = Vec::with_capacity(paths.len());
            for path in paths {
                if applied_set.insert(path.clone()) {
                    deduped_paths.push(path);
                }
            }
            let mut unapplied_failed = std::collections::HashSet::new();
            let mut overlapping_warnings = 0usize;
            let mut has_non_path_failure = false;
            for failure in &failures {
                match failure {
                    MutationFailure::Path { path, .. } => {
                        if applied_set.contains(path) {
                            overlapping_warnings += 1;
                        } else {
                            unapplied_failed.insert(path);
                        }
                    }
                    _ => has_non_path_failure = true,
                }
            }
            // When every failure is a warning on a path that *was* applied
            // (for example discard-recovery sealing after removing a file),
            // report completion with warnings instead of a bogus "1 of 2 files".
            let outcome = if !deduped_paths.is_empty()
                && !has_non_path_failure
                && unapplied_failed.is_empty()
                && overlapping_warnings > 0
            {
                MutationReportOutcome::SucceededWithWarnings {
                    warnings: overlapping_warnings,
                }
            } else {
                let failed_paths = (!has_non_path_failure
                    && overlapping_warnings == 0
                    && !unapplied_failed.is_empty())
                .then_some(unapplied_failed.len());
                MutationReportOutcome::Partial {
                    applied: deduped_paths.len(),
                    failed_paths,
                }
            };
            Some(MutationReport {
                paths: deduped_paths,
                ..MutationReport::new(operation, outcome, Cause::of_all(&failures))
            })
        }
        Ok(MutationOutcome::NotApplied { failure }) => {
            let (paths, conflict_markers) = match &failure {
                MutationFailure::ConflictMarkers { paths } => (paths.clone(), true),
                MutationFailure::Path { path, .. } => (vec![path.clone()], false),
                _ => (Vec::new(), false),
            };
            Some(MutationReport {
                paths,
                refused: refused_by_git(&failure),
                conflict_markers,
                ..MutationReport::new(
                    operation,
                    MutationReportOutcome::Failed,
                    Cause::of(&failure),
                )
            })
        }
        Ok(MutationOutcome::OutcomeUnknown { failure }) => Some(MutationReport {
            // As `git add` does for a sparse checkout.
            refused: refused_by_git(&failure),
            ..MutationReport::new(
                operation,
                MutationReportOutcome::Uncertain,
                Cause::of(&failure),
            )
        }),
        Err(error) => Some(MutationReport::new(
            operation,
            MutationReportOutcome::Failed,
            Cause::said(match crate::device::selected() {
                Some(device) if crate::repository::predates_request(&error) => format!(
                    "{0} has an older cagents that can’t do this. Update {0} from the device banner, then try again.",
                    device.name
                ),
                _ => error,
            }),
        )),
    }
}

/// Whether Git, or a check made for it, looked at the request and said no.
fn refused_by_git(failure: &crate::repository::MutationFailure) -> bool {
    use crate::repository::MutationFailure;
    match failure {
        MutationFailure::Rejected { .. } | MutationFailure::Path { .. } => true,
        MutationFailure::Process(failure) => {
            failure.kind == crate::process::ProcessFailureKind::Exit
        }
        _ => false,
    }
}

/// Builds a structured commit report and reports whether a commit was actually
/// created (so callers only clear the commit message draft on real creation).
pub fn commit_report(
    outcome: Result<crate::repository::CommitOutcome, String>,
) -> (Option<MutationReport>, bool) {
    use crate::repository::CommitOutcome;
    match outcome {
        Ok(CommitOutcome::Created { warnings, .. }) if warnings.is_empty() => (None, true),
        Ok(CommitOutcome::Created { warnings, .. }) => (
            Some(MutationReport::new(
                MutationOperation::Commit,
                MutationReportOutcome::SucceededWithWarnings {
                    warnings: warnings.len(),
                },
                Cause::of_all(&warnings),
            )),
            true,
        ),
        Ok(CommitOutcome::NotCreated { failure }) => (
            Some(MutationReport::new(
                MutationOperation::Commit,
                MutationReportOutcome::Failed,
                Cause::of(&failure),
            )),
            false,
        ),
        Ok(CommitOutcome::OutcomeUnknown { failure }) => (
            Some(MutationReport::new(
                MutationOperation::Commit,
                MutationReportOutcome::Uncertain,
                Cause::of(&failure),
            )),
            false,
        ),
        Err(error) => (
            Some(MutationReport::new(
                MutationOperation::Commit,
                MutationReportOutcome::Failed,
                Cause::said(error),
            )),
            false,
        ),
    }
}

/// Builds a structured push report, returning `None` on success.
pub fn push_report(
    outcome: Result<crate::repository::PushOutcome, String>,
) -> Option<MutationReport> {
    use crate::repository::{MutationFailure, PushOutcome};
    match outcome {
        Ok(PushOutcome::Pushed { warnings, .. }) if warnings.is_empty() => None,
        Ok(PushOutcome::Pushed { warnings, .. }) => Some(MutationReport::new(
            MutationOperation::Push,
            MutationReportOutcome::SucceededWithWarnings {
                warnings: warnings.len(),
            },
            Cause::of_all(&warnings),
        )),
        Ok(PushOutcome::NotPushed { failure }) => Some(MutationReport::new(
            MutationOperation::Push,
            MutationReportOutcome::Failed,
            Cause::of(&failure),
        )),
        Ok(PushOutcome::OutcomeUnknown {
            failure: MutationFailure::Reconciliation { reason },
        }) => Some(MutationReport::new(
            MutationOperation::Push,
            MutationReportOutcome::CompletedUncertain,
            Cause::said(reason),
        )),
        Ok(PushOutcome::OutcomeUnknown { failure }) => Some(MutationReport::new(
            MutationOperation::Push,
            MutationReportOutcome::Uncertain,
            Cause::of(&failure),
        )),
        Err(error) => Some(MutationReport::new(
            MutationOperation::Push,
            MutationReportOutcome::Failed,
            Cause::said(error),
        )),
    }
}

#[cfg(test)]
mod report_tests {
    use super::*;
    use crate::repository::{
        CommitOutcome, MutationFailure, MutationOutcome, OperationKind, PushOutcome, RepoPath,
    };

    #[test]
    fn commit_and_push_reports_distinguish_reconciliation_and_warnings() {
        let (report, created) = commit_report(Ok(CommitOutcome::Created {
            oid: crate::repository::Oid::parse_object("0123456789abcdef0123456789abcdef01234567")
                .unwrap(),
            warnings: vec![MutationFailure::Reconciliation {
                reason: "index busy".into(),
            }],
        }));
        assert!(created);
        let report = report.expect("warning produces a report");
        assert_eq!(
            report.outcome,
            MutationReportOutcome::SucceededWithWarnings { warnings: 1 }
        );
        assert!(!report.is_error());
        assert_eq!(
            report.headline_for(Some("~/repo")),
            "Committed in ~/repo, with a warning."
        );
        assert_eq!(report.cause, "index busy");

        let (multi_warn, created) = commit_report(Ok(CommitOutcome::Created {
            oid: crate::repository::Oid::parse_object("0123456789abcdef0123456789abcdef01234567")
                .unwrap(),
            warnings: vec![
                MutationFailure::Reconciliation {
                    reason: "index busy".into(),
                },
                MutationFailure::Rejected {
                    reason: "post-commit hook failed".into(),
                },
            ],
        }));
        assert!(created);
        assert_eq!(
            multi_warn.unwrap().headline_for(Some("~/repo")),
            "Committed in ~/repo, with warnings."
        );

        let push = push_report(Ok(PushOutcome::OutcomeUnknown {
            failure: MutationFailure::Reconciliation {
                reason: "ref unread".into(),
            },
        }))
        .expect("reconciliation produces a report");
        assert_eq!(push.outcome, MutationReportOutcome::CompletedUncertain);
        assert!(!push.is_error());
        assert_eq!(
            push.headline_for(Some("~/repo")),
            "Push completed in ~/repo, but its published commit couldn't be confirmed. Checking what Git holds now."
        );
        assert_eq!(push.cause, "ref unread");
        assert_eq!(
            mutation_report(
                MutationOperation::Stage,
                Ok(MutationOutcome::Applied { paths: Vec::new() })
            ),
            None
        );
    }

    fn exited(stdout: &str, stderr: &str) -> MutationFailure {
        MutationFailure::Process(crate::process::ProcessFailure {
            kind: crate::process::ProcessFailureKind::Exit,
            program: "git".into(),
            exit_code: Some(1),
            signal: None,
            stdout: stdout.into(),
            stderr: stderr.into(),
            message: "process exited with status 1".into(),
            started: true,
        })
    }

    fn failed_commit(stderr: &str) -> MutationReport {
        commit_report(Ok(CommitOutcome::NotCreated {
            failure: exited("", stderr),
        }))
        .0
        .unwrap()
    }

    #[test]
    fn a_failed_commit_says_what_its_hook_said() {
        let short = failed_commit("lint: src/main.rs:12 unused variable x\npre-commit: 1 error\n");
        assert_eq!(
            short.cause,
            "lint: src/main.rs:12 unused variable x\npre-commit: 1 error"
        );
        assert_eq!(short.output, None, "all of it is already shown");

        let long = failed_commit("running\none\ntwo\nthree\nfour\nfive\n");
        assert_eq!(long.cause, "two\nthree\nfour\nfive");
        assert_eq!(
            long.output.as_deref(),
            Some("running\none\ntwo\nthree\nfour\nfive")
        );

        assert_eq!(
            failed_commit("").cause,
            "Git exited with status 1 without saying why."
        );
    }

    #[test]
    fn a_lock_left_by_a_crash_is_named_and_a_publish_it_kept_unfollowed_is_not_a_failure() {
        let said = "fatal: Unable to create '/srv/demo/.git/index.lock': File exists.\n\n\
                    Another git process seems to be running in this repository, or the lock file may be stale\n";
        let locked = failed_commit(said);
        assert!(
            locked.cause.contains("delete /srv/demo/.git/index.lock"),
            "{}",
            locked.cause
        );
        assert!(locked.output.unwrap().contains("Unable to create"));

        let published = push_report(Ok(PushOutcome::Pushed {
            remote: "origin".into(),
            remote_ref: crate::repository::RemoteSideRef::parse("refs/heads/main").unwrap(),
            oid: crate::repository::Oid::parse_object("0123456789abcdef0123456789abcdef01234567")
                .unwrap(),
            warnings: vec![exited(
                "",
                "error: could not lock config file .git/config: File exists\n",
            )],
        }))
        .unwrap();
        assert!(!published.is_error());
        assert!(
            published.headline_for(None).starts_with("Published, but"),
            "{}",
            published.headline_for(None)
        );
        assert!(published.cause.contains("delete .git/config.lock"));
    }

    #[test]
    fn a_failed_push_says_why_the_remote_or_a_hook_refused_it() {
        let push = |stdout, stderr| {
            push_report(Ok(PushOutcome::NotPushed {
                failure: exited(stdout, stderr),
            }))
            .unwrap()
        };
        let behind = push(
            "To https://example.invalid/a.git\n!\trefs/heads/main:refs/heads/main\t[rejected] (fetch first)\nDone\n",
            "error: failed to push some refs to 'https://example.invalid/a.git'\nhint: Updates were rejected\n",
        );
        assert!(behind.cause.starts_with("The remote branch has commits"));
        assert!(behind.problem().behind);
        assert!(!behind.cause.contains('\n'), "{}", behind.cause);
        assert!(behind.output.unwrap().contains("hint: Updates"));

        let protected = push(
            "!\trefs/heads/main:refs/heads/main\t[remote rejected] (protected branch hook declined)\nDone\n",
            "remote: error: GH006: Protected branch update failed\nerror: failed to push some refs to 'x'\n",
        );
        assert_eq!(
            protected.cause,
            "[remote rejected] (protected branch hook declined)\nremote: error: GH006: Protected branch update failed"
        );

        let hook = push(
            "3 tests failed\n",
            "error: failed to push some refs to 'x'\n",
        );
        assert_eq!(hook.cause, "3 tests failed");
        assert!(!hook.problem().behind);
    }

    #[test]
    fn a_cancelled_mutation_is_not_reported_as_a_failure() {
        let stopped = || {
            let MutationFailure::Process(mut failure) = exited("", "half a test run\n") else {
                unreachable!()
            };
            failure.kind = crate::process::ProcessFailureKind::Cancelled;
            failure.message = "operation was cancelled".into();
            MutationFailure::Process(failure)
        };
        let commit = commit_report(Ok(CommitOutcome::NotCreated { failure: stopped() }))
            .0
            .unwrap()
            .cancelled();
        assert!(!commit.is_error());
        assert_eq!(commit.headline_for(None), "Commit cancelled.");
        assert!(commit.cause.is_empty() && commit.output.is_none());

        let push = push_report(Ok(PushOutcome::OutcomeUnknown { failure: stopped() }))
            .unwrap()
            .cancelled();
        assert_eq!(
            push.headline_for(None),
            "Push cancelled, but it may already have reached the remote."
        );

        // Cancelled while the remote was asked what became of a push that
        // had already failed: why it failed is still what they need.
        let failed = push_report(Ok(PushOutcome::OutcomeUnknown {
            failure: exited("", "fatal: the remote end hung up unexpectedly\n"),
        }))
        .unwrap();
        assert_eq!(failed.clone().cancelled(), failed);
    }

    #[test]
    fn partial_and_sequence_mutation_reports_word_counts_and_steps_cleanly() {
        let partial = mutation_report(
            MutationOperation::Discard,
            Ok(MutationOutcome::PartiallyApplied {
                paths: vec![
                    RepoPath::parse("a.rs").unwrap(),
                    RepoPath::parse("b.rs").unwrap(),
                    RepoPath::parse("c.rs").unwrap(),
                ],
                failures: vec![MutationFailure::Path {
                    path: RepoPath::parse("locked.rs").unwrap(),
                    reason: "permission denied".into(),
                }],
            }),
        )
        .expect("partial discard produces a report");
        assert_eq!(
            partial.outcome,
            MutationReportOutcome::Partial {
                applied: 3,
                failed_paths: Some(1),
            }
        );
        assert!(!partial.is_error());
        assert_eq!(
            partial.headline_for(Some("~/repo")),
            "Discarded 3 of 4 files in ~/repo."
        );
        assert_eq!(partial.headline_for(None), "Discarded 3 of 4 files.");
        assert!(partial.cause.contains("locked.rs"));

        // Overlapping path failure on an already-discarded file (e.g. discard
        // recovery seal warning) reports completion with a warning rather than
        // miscounting "1 of 2 files".
        let preserve_warn = mutation_report(
            MutationOperation::Discard,
            Ok(MutationOutcome::PartiallyApplied {
                paths: vec![RepoPath::parse("foo.rs").unwrap()],
                failures: vec![MutationFailure::Path {
                    path: RepoPath::parse("foo.rs").unwrap(),
                    reason: "discard recovery could not be sealed".into(),
                }],
            }),
        )
        .expect("preserve warning produces a report");
        assert_eq!(
            preserve_warn.outcome,
            MutationReportOutcome::SucceededWithWarnings { warnings: 1 }
        );
        assert!(!preserve_warn.is_error());
        assert_eq!(
            preserve_warn.headline_for(Some("~/repo")),
            "Discarded 1 file in ~/repo, with a warning."
        );

        let still_included = mutation_report(
            MutationOperation::AddToGitignore,
            Ok(MutationOutcome::PartiallyApplied {
                paths: vec![RepoPath::parse("sub/keep.log").unwrap()],
                failures: vec![MutationFailure::Path {
                    path: RepoPath::parse("sub/keep.log").unwrap(),
                    reason: "“!keep.log” on line 1 of sub/.gitignore includes it".into(),
                }],
            }),
        )
        .expect("a file that isn't ignored yet produces a report");
        assert_eq!(
            still_included.into_single_text(None),
            "Added to .gitignore, but another rule still includes it.\n\
             sub/keep.log: “!keep.log” on line 1 of sub/.gitignore includes it"
        );

        // Duplicate failed paths are deduplicated before computing totals.
        let dup_failed = mutation_report(
            MutationOperation::Discard,
            Ok(MutationOutcome::PartiallyApplied {
                paths: vec![RepoPath::parse("ok.rs").unwrap()],
                failures: vec![
                    MutationFailure::Path {
                        path: RepoPath::parse("bad.rs").unwrap(),
                        reason: "first error".into(),
                    },
                    MutationFailure::Path {
                        path: RepoPath::parse("bad.rs").unwrap(),
                        reason: "second error".into(),
                    },
                ],
            }),
        )
        .expect("duplicate path failure produces a report");
        assert_eq!(
            dup_failed.headline_for(Some("~/repo")),
            "Discarded 1 of 2 files in ~/repo."
        );

        // Post-step non-path cleanup failure doesn't claim other files failed.
        let cleanup_failed = mutation_report(
            MutationOperation::Discard,
            Ok(MutationOutcome::PartiallyApplied {
                paths: vec![RepoPath::parse("only.rs").unwrap()],
                failures: vec![MutationFailure::Rejected {
                    reason: "could not release the discard index lock".into(),
                }],
            }),
        )
        .expect("cleanup failure produces a report");
        assert_eq!(
            cleanup_failed.headline_for(Some("~/repo")),
            "Discarded 1 file in ~/repo, but the operation didn't finish cleanly."
        );

        // Conflict markers refusal and worker failure + into_single_text.
        let conflict = mutation_report(
            MutationOperation::Stage,
            Ok(MutationOutcome::NotApplied {
                failure: MutationFailure::ConflictMarkers {
                    paths: vec![RepoPath::parse("src/lib.rs").unwrap()],
                },
            }),
        )
        .expect("conflict markers refusal produces a report");
        assert!(conflict.is_error() && conflict.conflict_markers);
        assert_eq!(
            conflict.headline_for(Some("~/repo")),
            "Couldn't stage in ~/repo: conflict markers remain."
        );
        let worker = MutationReport::worker_failed(MutationOperation::Push, "join panicked");
        assert!(worker.is_error());
        assert_eq!(
            worker.into_single_text(None),
            "Couldn't push.\nGit worker failed: join panicked"
        );

        // History continue/skip partial outcomes carry empty `paths`.
        let rebase_stopped = mutation_report(
            MutationOperation::Continue(Some(OperationKind::Rebase)),
            Ok(MutationOutcome::PartiallyApplied {
                paths: Vec::new(),
                failures: vec![MutationFailure::Rejected {
                    reason: "next commit has conflicts".into(),
                }],
            }),
        )
        .expect("partial rebase continue produces a report");
        assert_eq!(
            rebase_stopped.headline_for(Some("~/repo")),
            "Continued part of the rebase in ~/repo, then stopped."
        );
        assert_eq!(rebase_stopped.cause, "next commit has conflicts");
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

    #[test]
    fn working_diff_target_preserves_conflict_status_and_flag() {
        let worktree_id = WorktreeId::new();
        let key = ActiveWorktreeKey {
            project_id: ProjectId::new(),
            worktree_id,
            canonical_path: PathBuf::from("/tmp/repo"),
        };
        let both_modified = RepoPath::parse("src/cfg.toml").unwrap();
        let deleted_by_them = RepoPath::parse("src/gone.toml").unwrap();
        let mut model = SourceControlModel::loading(key);
        model.groups = vec![ChangeGroup::new(
            worktree_id,
            ChangeArea::Conflict,
            vec![
                ChangeRow::new(
                    worktree_id,
                    &ChangedPath {
                        path: both_modified.clone(),
                        old_path: None,
                        area: ChangeArea::Conflict,
                        kind: ChangeKind::Unmerged,
                        conflict: Some(ConflictKind::BothModified),
                        submodule: false,
                        added_lines: None,
                        removed_lines: None,
                        index_oid: None,
                        link: Some(false),
                    },
                ),
                ChangeRow::new(
                    worktree_id,
                    &ChangedPath {
                        path: deleted_by_them.clone(),
                        old_path: None,
                        area: ChangeArea::Conflict,
                        kind: ChangeKind::Unmerged,
                        conflict: Some(ConflictKind::DeletedByThem),
                        submodule: false,
                        added_lines: None,
                        removed_lines: None,
                        index_oid: None,
                        link: Some(false),
                    },
                ),
            ],
        )];

        let (file, basis) = model
            .working_diff_target(&both_modified, ChangeArea::Conflict)
            .expect("conflicted entry present");
        assert_eq!(basis, DiffBasis::IndexToWorktree);
        assert!(file.conflicted);
        assert!(file.staged);
        assert!(file.unstaged);
        assert_eq!(file.status.as_deref(), Some("UU"));

        let (ud_file, ud_basis) = model
            .working_diff_target(&deleted_by_them, ChangeArea::Conflict)
            .expect("UD entry present");
        assert_eq!(ud_basis, DiffBasis::IndexToWorktree);
        assert!(ud_file.conflicted);
        assert_eq!(ud_file.status.as_deref(), Some("UD"));
    }
}
