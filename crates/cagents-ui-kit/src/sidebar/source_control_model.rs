use super::*;

/// The publish picker shown for a branch that has no upstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishDraft {
    pub key: ActiveWorktreeKey,
    pub branch: ValidatedBranchName,
    /// The remote to publish to, chosen by [`Self::new`] wherever choosing one
    /// is not a guess. Empty for a repository with several remotes and no
    /// `origin` among them, and for a branch pushed to none of them.
    pub remote: String,
    /// Free text, defaulted to the local branch name. Git's own
    /// `check-ref-format` remains the authority; this surface only refuses to
    /// send a name it can already see is not a branch name.
    pub remote_branch: String,
    remotes: Vec<String>,
    /// Whether the person chose `remote`.
    chosen: bool,
    /// Whether the configuration has the branch pushed to an address that is
    /// none of the remotes.
    elsewhere: bool,
}

impl PublishDraft {
    /// Opens the picker for `branch`, with a remote already selected wherever
    /// selecting one is not a guess.
    ///
    /// With one remote there is nothing to choose. With several, `origin` is
    /// the remote `git push` itself uses for a branch that has no upstream, so
    /// selecting it is this repository's own default rather than this panel's
    /// invention - and it is a selection the picker shows, the user can change,
    /// and a separate press confirms. Several remotes and no `origin` is the
    /// one genuinely ambiguous case; nothing is selected there and
    /// [`Self::blocked_reason`] says so.
    pub fn new(key: ActiveWorktreeKey, branch: ValidatedBranchName, remotes: &[String]) -> Self {
        let remote = match remotes {
            [only] => only.clone(),
            _ => remotes
                .iter()
                .find(|remote| *remote == "origin")
                .cloned()
                .unwrap_or_default(),
        };
        Self {
            remote_branch: branch.as_str().to_owned(),
            key,
            branch,
            remote,
            remotes: remotes.to_vec(),
            chosen: false,
            elsewhere: false,
        }
    }

    /// Selects `remote`, as the person asks.
    pub(super) fn choose(&mut self, remote: &str) {
        remote.clone_into(&mut self.remote);
        self.chosen = true;
    }

    /// The configuration has the branch pushed to `configured`, which goes
    /// before `origin` as it does for `git push`. It is the fork's address for
    /// a pull request that `gh pr checkout` took from one: publishing that to
    /// `origin` would leave the pull request as it was, and have the branch
    /// follow the copy from then on, so nothing is selected.
    pub(super) fn pushed_to(&mut self, configured: &str) {
        if self.chosen {
            return;
        }
        self.elsewhere = !self.remotes.iter().any(|remote| remote == configured);
        if self.elsewhere {
            self.remote.clear();
        } else {
            configured.clone_into(&mut self.remote);
        }
    }

    /// The push this draft describes, once a remote is chosen and the remote
    /// branch text is a branch name. `None` means the picker is incomplete,
    /// never that the push is silently defaulted.
    pub fn push_action(&self) -> Option<SidebarAction> {
        if self.remote.is_empty() {
            return None;
        }
        Some(SidebarAction::Push {
            key: self.key.clone(),
            branch: self.branch.clone(),
            target: PushTarget::SetUpstream {
                remote: self.remote.clone(),
                remote_branch: ValidatedBranchName::parse(self.remote_branch.trim()).ok()?,
            },
        })
    }

    /// Why `Publish` is refused, or `None` when it is not.
    ///
    /// A disabled button that reports nothing is indistinguishable from a
    /// broken one. `None` exactly when [`Self::push_action`] is `Some` and no
    /// mutation is running, so the sentence and the button cannot disagree.
    pub fn blocked_reason(&self, busy: bool) -> Option<&'static str> {
        if busy {
            return Some("A Git command is already running.");
        }
        if self.remote.is_empty() {
            return Some(if self.elsewhere {
                "This branch is pushed to a repository that is none of these remotes, such as a pull request’s fork. To push it there, run git push in a terminal."
            } else {
                "Choose a remote to publish to."
            });
        }
        if ValidatedBranchName::parse(self.remote_branch.trim()).is_err() {
            return Some("Enter a branch name Git will accept.");
        }
        None
    }
}

/// What Git says of a file, or the most telling of what it says of a
/// folder's contents. Variants are ordered from lowest to highest priority,
/// for a folder's descendants and for a file changed in more than one way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TreeGitStatus {
    Untracked,
    /// A staged or unstaged change. A folder's any such change.
    Modified,
    TypeChanged,
    Renamed,
    Copied,
    Added,
    Deleted,
    Conflicted,
}

impl TreeGitStatus {
    fn of(entry: &ChangedPath) -> Self {
        match (entry.area, entry.kind) {
            (ChangeArea::Conflict, _) | (_, ChangeKind::Unmerged) => Self::Conflicted,
            (ChangeArea::Untracked, _) => Self::Untracked,
            (_, ChangeKind::Added) => Self::Added,
            (_, ChangeKind::Copied) => Self::Copied,
            (_, ChangeKind::Renamed) => Self::Renamed,
            (_, ChangeKind::TypeChanged) => Self::TypeChanged,
            (_, ChangeKind::Deleted) => Self::Deleted,
            _ => Self::Modified,
        }
    }

    /// What a folder says of a descendant with this status.
    fn of_folder(self) -> Self {
        match self {
            Self::Untracked | Self::Conflicted => self,
            _ => Self::Modified,
        }
    }

    pub(super) fn tone(self) -> BadgeTone {
        match self {
            Self::Untracked | Self::Added => BadgeTone::Success,
            // A deleted file is a change like any other, which its letter says.
            Self::Modified | Self::TypeChanged | Self::Renamed | Self::Copied | Self::Deleted => {
                BadgeTone::Neutral
            }
            Self::Conflicted => BadgeTone::Danger,
        }
    }

    pub(super) fn describe(self, directory: bool) -> &'static str {
        match (self, directory) {
            (Self::Untracked, false) => "Untracked",
            (Self::Modified, false) => "Modified",
            (Self::TypeChanged, false) => "Type changed",
            (Self::Renamed, false) => "Renamed",
            (Self::Copied, false) => "Copied",
            (Self::Added, false) => "Added",
            (Self::Deleted, false) => "Deleted",
            (Self::Conflicted, false) => "Conflicted",
            (Self::Untracked, true) => "Contains untracked files",
            (Self::Conflicted, true) => "Contains conflicts",
            (_, true) => "Contains changes",
        }
    }
}

/// One row of the `Files` tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRow {
    pub path: RepoPath,
    /// The last of the folders that share the row; see
    /// [`crate::repository::FileTreeEntry`].
    pub innermost: RepoPath,
    pub depth: usize,
    pub directory: bool,
    pub ignored: bool,
    /// `None` for what Git has nothing to say about.
    pub git_status: Option<TreeGitStatus>,
    pub(super) chrome: FileRowChrome,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FileRowChrome {
    pub(super) label: Box<str>,
    pub(super) folded: Box<str>,
    pub(super) accessible_name: Box<str>,
}

/// One row of a `Changes` group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeRow {
    pub entry: ChangedPath,
    pub(super) chrome: ChangeRowChrome,
}

impl ChangeRow {
    pub(super) fn new(worktree_id: WorktreeId, entry: &ChangedPath) -> Self {
        let key = format!("{worktree_id}.{:?}.{}", entry.area, path_key(&entry.path));
        let label = match &entry.old_path {
            Some(old_path) => format!("{} → {}", old_path.display(), entry.path.display()),
            None => entry.path.display().into_owned(),
        };
        let counts = crate::repository::line_change_counts(entry.added_lines, entry.removed_lines);
        let status = entry
            .conflict
            .map(conflict_label)
            .unwrap_or_else(|| change_kind_label(entry.kind));
        let chrome = ChangeRowChrome {
            accessible_name: if counts.is_empty() {
                format!("{status} {label}")
            } else {
                format!("{status} {label}, {counts}")
            }
            .into_boxed_str(),
            // Staging a conflicted path is how Git is told it is resolved.
            stage_name: if entry.area == ChangeArea::Conflict {
                format!("Mark {label} resolved")
            } else {
                format!("Stage {label}")
            }
            .into_boxed_str(),
            unstage_name: format!("Unstage {label}").into_boxed_str(),
            discard_name: format!("Discard {label}").into_boxed_str(),
            label: label.into_boxed_str(),
            status: status.into_boxed_str(),
            counts_split: counts.find(' '),
            counts: counts.into_boxed_str(),
            stage_id: stable_id(format!("panel.change.stage.{key}")),
            unstage_id: stable_id(format!("panel.change.unstage.{key}")),
            discard_id: stable_id(format!("panel.change.discard.{key}")),
        };
        Self {
            entry: entry.clone(),
            chrome,
        }
    }

    pub fn selection(&self) -> PathSelection {
        PathSelection::from_changed_path(&self.entry)
    }

    /// The added/removed summary. Unmeasured counts are omitted, not invented.
    pub fn counts_label(&self) -> &str {
        &self.chrome.counts
    }

    pub fn status_label(&self) -> &str {
        &self.chrome.status
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ChangeRowChrome {
    pub(super) label: Box<str>,
    pub(super) status: Box<str>,
    pub(super) counts: Box<str>,
    pub(super) counts_split: Option<usize>,
    pub(super) stage_id: Id,
    pub(super) unstage_id: Id,
    pub(super) discard_id: Id,
    pub(super) accessible_name: Box<str>,
    /// Each command names itself and the path it acts on: three icons sharing
    /// the row's own name would reach a screen reader as one control repeated.
    pub(super) stage_name: Box<str>,
    pub(super) unstage_name: Box<str>,
    pub(super) discard_name: Box<str>,
}

/// Stable widget-state key for a row in a change or branch tree.
pub(super) fn change_tree_row_key(directory: bool, path: &RepoPath) -> u64 {
    crate::interaction::mark_hash((directory, path))
}

/// Precomputed full-tree and flat-list virtualized indices built once from a
/// `FileRow` tree so steady `view()` rebuilds allocate nothing.
fn build_change_tree_indices(
    tree: &[FileRow],
) -> (
    crate::sticky_tree::TreeIndex,
    Vec<usize>,
    crate::sticky_tree::TreeIndex,
) {
    let tree_index = crate::sticky_tree::TreeIndex::from_entries(tree.iter().map(|row| {
        crate::sticky_tree::TreeEntry {
            key: change_tree_row_key(row.directory, &row.path),
            depth: row.depth,
            directory: row.directory,
        }
    }));
    let mut flat_indices = Vec::new();
    let mut flat_keys = Vec::new();
    for (index, row) in tree.iter().enumerate() {
        if !row.directory {
            flat_indices.push(index);
            flat_keys.push(change_tree_row_key(false, &row.path));
        }
    }
    let flat_index = crate::sticky_tree::TreeIndex::flat(flat_keys);
    (tree_index, flat_indices, flat_index)
}

/// Cached visible indices and [`TreeIndex`] for a change or branch tree when
/// one or more folders are collapsed, keyed by the exact collapsed set so
/// steady `view()` frames avoid rescanning the tree and rebuilding the index.
#[derive(Default)]
pub(super) struct FilteredTreeCache {
    entry: std::sync::Mutex<Option<CachedFilteredTree>>,
    #[cfg(test)]
    builds: std::sync::atomic::AtomicUsize,
}

#[derive(Clone)]
struct CachedFilteredTree {
    collapsed: BTreeSet<RepoPath>,
    indices: Arc<[usize]>,
    index: Arc<crate::sticky_tree::TreeIndex>,
}

impl FilteredTreeCache {
    pub(super) fn get_or_build(
        &self,
        collapsed: &BTreeSet<RepoPath>,
        build: impl FnOnce() -> (Vec<usize>, crate::sticky_tree::TreeIndex),
    ) -> (Arc<[usize]>, Arc<crate::sticky_tree::TreeIndex>) {
        let mut guard = self
            .entry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = guard.as_ref()
            && cached.collapsed == *collapsed
        {
            return (Arc::clone(&cached.indices), Arc::clone(&cached.index));
        }
        let (indices, index) = build();
        #[cfg(test)]
        self.builds
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let indices: Arc<[usize]> = indices.into();
        let index = Arc::new(index);
        *guard = Some(CachedFilteredTree {
            collapsed: collapsed.clone(),
            indices: Arc::clone(&indices),
            index: Arc::clone(&index),
        });
        (indices, index)
    }

    #[cfg(test)]
    pub(super) fn builds(&self) -> usize {
        self.builds.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl std::fmt::Debug for FilteredTreeCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("FilteredTreeCache").finish()
    }
}

impl Clone for FilteredTreeCache {
    fn clone(&self) -> Self {
        let cached = self
            .entry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        Self {
            entry: std::sync::Mutex::new(cached),
            #[cfg(test)]
            builds: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl PartialEq for FilteredTreeCache {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for FilteredTreeCache {}

/// O(1) structural fingerprint of a `FileRow` slice.
///
/// In production `SourceControlModel::files` is constructed once per snapshot
/// and `set_file_search` clears [`FilesTreeCache`] explicitly; sampling the
/// slice pointer, length, and first/middle/last `(path, directory, depth)`
/// triples keeps steady-state cache hits O(1) even on 50k-file repositories
/// while invalidating when tests mutate `SourceControlModel.files` in place.
#[derive(Clone, PartialEq, Eq)]
struct FileSliceKey {
    ptr: usize,
    len: usize,
    first: Option<(RepoPath, bool, usize)>,
    middle: Option<(RepoPath, bool, usize)>,
    last: Option<(RepoPath, bool, usize)>,
}

impl FileSliceKey {
    fn sample(row: &FileRow) -> (RepoPath, bool, usize) {
        (row.path.clone(), row.directory, row.depth)
    }

    fn matches_row(expected: Option<&(RepoPath, bool, usize)>, row: Option<&FileRow>) -> bool {
        match (expected, row) {
            (None, None) => true,
            (Some((path, directory, depth)), Some(row)) => {
                *path == row.path && *directory == row.directory && *depth == row.depth
            }
            _ => false,
        }
    }

    fn of(rows: &[FileRow]) -> Self {
        Self {
            ptr: rows.as_ptr() as usize,
            len: rows.len(),
            first: rows.first().map(Self::sample),
            middle: rows.get(rows.len() / 2).map(Self::sample),
            last: rows.last().map(Self::sample),
        }
    }

    fn matches(&self, rows: &[FileRow]) -> bool {
        self.ptr == rows.as_ptr() as usize
            && self.len == rows.len()
            && Self::matches_row(self.first.as_ref(), rows.first())
            && Self::matches_row(self.middle.as_ref(), rows.get(rows.len() / 2))
            && Self::matches_row(self.last.as_ref(), rows.last())
    }
}

/// Cached visible row indices and [`TreeIndex`] for the Files tree across
/// frames, keyed by the source slice, mode (flat vs tree), query, and expanded
/// directories.
#[derive(Default)]
pub(super) struct FilesTreeCache {
    entry: std::sync::Mutex<Option<CachedFilesTree>>,
    #[cfg(test)]
    builds: std::sync::atomic::AtomicUsize,
}

#[derive(Clone)]
struct CachedFilesTree {
    slice: FileSliceKey,
    flat: bool,
    all_rows: bool,
    query: String,
    expanded: BTreeSet<RepoPath>,
    indices: Arc<[usize]>,
    index: Arc<crate::sticky_tree::TreeIndex>,
}

impl FilesTreeCache {
    pub(super) fn clear(&self) {
        *self
            .entry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    pub(super) fn get_or_build(
        &self,
        rows: &[FileRow],
        flat: bool,
        all_rows: bool,
        query: &str,
        expanded: &BTreeSet<RepoPath>,
        build: impl FnOnce() -> (Vec<usize>, crate::sticky_tree::TreeIndex),
    ) -> (Arc<[usize]>, Arc<crate::sticky_tree::TreeIndex>) {
        let mut guard = self
            .entry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = guard.as_ref()
            && cached.flat == flat
            && cached.all_rows == all_rows
            && cached.slice.matches(rows)
            && (all_rows || !flat || cached.query == query)
            && (flat || cached.expanded == *expanded)
        {
            return (Arc::clone(&cached.indices), Arc::clone(&cached.index));
        }
        let (indices, index) = build();
        #[cfg(test)]
        self.builds
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let indices: Arc<[usize]> = indices.into();
        let index = Arc::new(index);
        *guard = Some(CachedFilesTree {
            slice: FileSliceKey::of(rows),
            flat,
            all_rows,
            query: if flat && !all_rows {
                query.to_owned()
            } else {
                String::new()
            },
            expanded: if flat {
                BTreeSet::new()
            } else {
                expanded.clone()
            },
            indices: Arc::clone(&indices),
            index: Arc::clone(&index),
        });
        (indices, index)
    }

    #[cfg(test)]
    pub(super) fn builds(&self) -> usize {
        self.builds.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl std::fmt::Debug for FilesTreeCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("FilesTreeCache").finish()
    }
}

impl Clone for FilesTreeCache {
    fn clone(&self) -> Self {
        Self {
            entry: std::sync::Mutex::new(None),
            #[cfg(test)]
            builds: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl PartialEq for FilesTreeCache {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for FilesTreeCache {}

/// One `Changes` group: conflicts, staged, unstaged, or untracked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeGroup {
    pub area: ChangeArea,
    pub(super) rows: Vec<ChangeRow>,
    pub(super) tree: Vec<FileRow>,
    pub(super) tree_index: crate::sticky_tree::TreeIndex,
    pub(super) flat_indices: Vec<usize>,
    pub(super) flat_index: crate::sticky_tree::TreeIndex,
    pub(super) filtered_cache: FilteredTreeCache,
    pub(super) path_order: Vec<usize>,
    pub(super) chrome: ChangeGroupChrome,
}

impl ChangeGroup {
    pub(super) fn visible_path(&self, path: &RepoPath) -> Option<&ChangeRow> {
        self.path_order
            .binary_search_by(|index| self.rows[*index].entry.path.cmp(path))
            .ok()
            .map(|index| &self.rows[self.path_order[index]])
    }

    pub(super) fn new(worktree_id: WorktreeId, area: ChangeArea, rows: Vec<ChangeRow>) -> Self {
        let title = match area {
            ChangeArea::Conflict => "Conflicts",
            ChangeArea::Staged => "Staged",
            ChangeArea::Unstaged => "Unstaged",
            ChangeArea::Untracked => "Untracked",
        };
        let key = format!("{worktree_id}.{area:?}");
        let chrome = ChangeGroupChrome {
            stage_all_id: stable_id(format!("panel.group.stage.{key}")),
            unstage_all_id: stable_id(format!("panel.group.unstage.{key}")),
            discard_all_id: stable_id(format!("panel.group.discard.{key}")),
            // Staging a conflicted path is marking it resolved, as each
            // row says.
            stage_all_name: if area == ChangeArea::Conflict {
                "Mark all conflicts resolved".into()
            } else {
                format!("Stage all {title}").into_boxed_str()
            },
            unstage_all_name: format!("Unstage all {title}").into_boxed_str(),
            discard_all_name: format!("Discard all {title}").into_boxed_str(),
        };
        let paths = rows
            .iter()
            .map(|row| row.entry.path.clone())
            .collect::<Vec<_>>();
        let tree = change_rows(&paths);
        let (tree_index, flat_indices, flat_index) = build_change_tree_indices(&tree);
        let mut path_order: Vec<usize> = (0..paths.len()).collect();
        path_order.sort_unstable_by(|left, right| paths[*left].cmp(&paths[*right]));
        Self {
            area,
            rows,
            tree,
            tree_index,
            flat_indices,
            flat_index,
            filtered_cache: FilteredTreeCache::default(),
            path_order,
            chrome,
        }
    }

    pub fn rows(&self) -> &[ChangeRow] {
        &self.rows
    }

    /// The group's changes in the order the panel lists them, in a list as
    /// in a tree: each folder's files where the tree draws them.
    pub fn listed(&self) -> impl Iterator<Item = &ChangeRow> {
        self.tree
            .iter()
            .filter(|row| !row.directory)
            .filter_map(|row| self.visible_path(&row.path))
    }

    /// Complete group rows; the view mounts a bounded page of this model.
    pub fn visible(&self) -> &[ChangeRow] {
        &self.rows
    }

    pub fn hidden(&self) -> usize {
        0
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The path selection covering the entire group, rename halves included.
    pub fn visible_selection(&self) -> Vec<PathSelection> {
        self.visible().iter().map(ChangeRow::selection).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ChangeGroupChrome {
    pub(super) stage_all_id: Id,
    pub(super) unstage_all_id: Id,
    pub(super) discard_all_id: Id,
    pub(super) stage_all_name: Box<str>,
    pub(super) unstage_all_name: Box<str>,
    pub(super) discard_all_name: Box<str>,
}

/// One `History` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitRow {
    pub oid: Oid,
    pub parent: Option<Oid>,
    pub(super) chrome: CommitRowChrome,
}

impl CommitRow {
    pub(super) fn new(commit: &CommitSummary, calendar: &crate::ui_controls::Calendar) -> Self {
        let merge = commit.parents.len() > 1;
        let written = format_commit_time(&commit.author);
        let mut metadata = format!(
            "{} · {} · {written}",
            commit.oid.short(),
            commit.author.name,
        );
        if merge {
            metadata.push_str(" · merge");
        }
        let authored = jiff::Timestamp::from_second(commit.author.timestamp).ok();
        // A reader on another clock than the author's also sees their own.
        let offset =
            jiff::tz::Offset::from_seconds(commit.author.offset_minutes.saturating_mul(60))
                .unwrap_or(jiff::tz::Offset::UTC);
        let here = authored
            .filter(|at| calendar.differs(&jiff::tz::TimeZone::fixed(offset), *at))
            .map(|at| format!("{} here", calendar.full(at)).into_boxed_str());
        let mut row = Self {
            oid: commit.oid.clone(),
            parent: commit.parents.first().cloned(),
            chrome: CommitRowChrome {
                accessible_name: format!(
                    "Commit {} {}, {metadata}",
                    commit.oid.short(),
                    commit.subject
                )
                .into_boxed_str(),
                subject: commit.subject.clone().into_boxed_str(),
                byline: format!("{} · {}", commit.oid.short(), commit.author.name).into_boxed_str(),
                merge,
                authored,
                written: format!("Written {written}").into_boxed_str(),
                here,
                line: Box::default(),
                changes: None,
            },
        };
        row.chrome.read(calendar);
        row
    }

    /// Reads when the commit was written again once that reads differently,
    /// as `3 hours ago` becoming `4 hours ago`.
    pub fn relabel(&mut self, calendar: &crate::ui_controls::Calendar) {
        if self
            .chrome
            .changes
            .is_some_and(|changes| calendar.at() >= changes)
        {
            self.chrome.read(calendar);
        }
    }
}

impl CommitRowChrome {
    /// Words the line under the commit's subject against `calendar`.
    pub(super) fn read(&mut self, calendar: &crate::ui_controls::Calendar) {
        let merge = if self.merge { " · merge" } else { "" };
        let (when, changes) = match self.authored {
            Some(at) => {
                let recent = calendar.recent(at);
                (recent.text, recent.changes)
            }
            None => (self.written.to_string(), None),
        };
        self.line = format!("{} · {when}{merge}", self.byline).into_boxed_str();
        self.changes = changes;
    }

    /// The line under a commit's subject: its short hash, its author and
    /// how long ago it was written, as `a1b2c3d · Ada · 3 hours ago`, with
    /// the time on the author's clock, and the reader's, on hover.
    pub(super) fn byline<'a, Message: 'a>(&'a self) -> Element<'a, Message> {
        let mut tip = crate::interaction::RichTip::new(&*self.written);
        if let Some(here) = &self.here {
            tip = tip.note(&**here);
        }
        crate::interaction::tooltip(
            crate::ui_controls::FadeText::caption(&*self.line).width(Length::Fill),
            tip,
        )
    }
}

/// A [`CommitRow`]'s words, prepared when the row is made and, for its time,
/// when that next reads differently, so drawing the history formats nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CommitRowChrome {
    pub(super) subject: Box<str>,
    /// The short hash and author, which the line follows with when the
    /// commit was written.
    pub(super) byline: Box<str>,
    pub(super) merge: bool,
    pub(super) authored: Option<jiff::Timestamp>,
    /// `Written` and the time on the author's clock.
    pub(super) written: Box<str>,
    /// The time on the reader's clock, when that differs from the author's.
    pub(super) here: Option<Box<str>>,
    /// The byline as it reads now: `a1b2c3d · Ada · 3 hours ago`.
    pub(super) line: Box<str>,
    /// When `line` next reads differently.
    pub(super) changes: Option<jiff::Timestamp>,
    pub(super) accessible_name: Box<str>,
}

/// The list of files a diff pane steps through: one Changes group, the
/// branch's changes, or one commit's files, each as the panel lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewScope {
    Changes(ChangeArea),
    Branch,
    Commit(Oid),
}

/// A file a diff pane can step to, with the name it had on the other side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewFile {
    pub path: RepoPath,
    pub old_path: Option<RepoPath>,
}

/// A [`ReviewFile`] as its list names it, whichever kind of list that is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewEntry<'a> {
    pub path: &'a RepoPath,
    pub old_path: Option<&'a RepoPath>,
}

impl<'a> From<&'a crate::repository::DiffEntry> for ReviewEntry<'a> {
    fn from(entry: &'a crate::repository::DiffEntry) -> Self {
        Self {
            path: &entry.path,
            old_path: entry.old_path.as_ref(),
        }
    }
}

impl<'a> From<&'a crate::repository::ChangedPath> for ReviewEntry<'a> {
    fn from(entry: &'a crate::repository::ChangedPath) -> Self {
        Self {
            path: &entry.path,
            old_path: entry.old_path.as_ref(),
        }
    }
}

impl From<ReviewEntry<'_>> for ReviewFile {
    fn from(entry: ReviewEntry<'_>) -> Self {
        Self {
            path: entry.path.clone(),
            old_path: entry.old_path.cloned(),
        }
    }
}

/// Where a pane's file sits in its [`ReviewScope`], in the panel's order. It
/// borrows the list: a diff's header asks for it whenever it is drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewPosition<'a> {
    pub files: Vec<ReviewEntry<'a>>,
    /// `Ok` with the file's index while the list holds it; once it has left,
    /// as a staged file leaves Unstaged, `Err` with where it would be, so
    /// the files on either side of it are still its neighbours.
    pub at: Result<usize, usize>,
}

impl<'a> ReviewPosition<'a> {
    /// The pane's file while the list holds it, or the one that took its
    /// place; the last one once it has left the end.
    pub fn current(&self) -> Option<ReviewEntry<'a>> {
        let (Ok(index) | Err(index)) = self.at;
        self.files.get(index).or_else(|| self.files.last()).copied()
    }

    /// The file before or after this one. Neither end wraps around: the
    /// last file is where a review of the list ends.
    pub fn neighbor(&self, forward: bool) -> Option<ReviewEntry<'a>> {
        let index = match (self.at, forward) {
            (Ok(index), true) => index.checked_add(1)?,
            (Ok(index) | Err(index), false) => index.checked_sub(1)?,
            (Err(index), true) => index,
        };
        self.files.get(index).copied()
    }
}

/// Where `path` is, or would be, among `listed`: files in the order a tree
/// built from them lists them.
pub(super) fn tree_position(listed: &[&RepoPath], path: &RepoPath) -> Result<usize, usize> {
    if let Some(index) = listed.iter().position(|listed| *listed == path) {
        return Ok(index);
    }
    Err(listed.partition_point(|listed| tree_order(listed, path).is_lt()))
}

/// How a file tree orders two files: in each folder, its folders before its
/// files.
fn tree_order(left: &RepoPath, right: &RepoPath) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let mut left = left.components().peekable();
    let mut right = right.components().peekable();
    loop {
        let (a, b) = match (left.next(), right.next()) {
            (Some(a), Some(b)) => (a, b),
            (a, b) => return a.is_some().cmp(&b.is_some()),
        };
        let order = (left.peek().is_none().cmp(&right.peek().is_none()))
            .then_with(|| crate::repository::natural_name_order(a, b));
        if order != Ordering::Equal {
            return order;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitChanges {
    pub commit: CommitRow,
    pub visible_files: usize,
    pub result: Option<Result<Vec<crate::repository::DiffEntry>, String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchChangeRow {
    pub entry: crate::repository::DiffEntry,
    pub(super) label: Box<str>,
    pub(super) status: Box<str>,
    pub(super) counts: Box<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchChangesModel {
    pub base_ref: ValidatedRefName,
    pub head: Oid,
    pub merge_base: Oid,
    pub rows: Vec<BranchChangeRow>,
    pub(super) tree: Vec<FileRow>,
    pub(super) tree_index: crate::sticky_tree::TreeIndex,
    pub(super) flat_indices: Vec<usize>,
    pub(super) flat_index: crate::sticky_tree::TreeIndex,
    pub(super) filtered_cache: FilteredTreeCache,
    /// The row count the Branch tab states beside its name.
    pub(super) count_label: Box<str>,
    pub(super) base_label: Box<str>,
}

impl BranchChangesModel {
    /// What the diff of one of its files compares.
    pub fn basis(&self) -> DiffBasis {
        DiffBasis::MergeBaseToHead {
            base_ref: self.base_ref.clone(),
            head: self.head.clone(),
            merge_base: self.merge_base.clone(),
        }
    }

    /// Where `path` is, or would be, among the files the Branch view lists.
    pub fn review_position(&self, path: &RepoPath) -> ReviewPosition<'_> {
        let files: Vec<ReviewEntry<'_>> = (self.listed())
            .map(|row| ReviewEntry::from(&row.entry))
            .collect();
        let paths: Vec<&RepoPath> = files.iter().map(|entry| entry.path).collect();
        let at = tree_position(&paths, path);
        ReviewPosition { files, at }
    }

    /// The branch's changed files in the order the Branch view lists them,
    /// in a list as in a tree.
    pub fn listed(&self) -> impl Iterator<Item = &BranchChangeRow> {
        self.tree
            .iter()
            .filter(|row| !row.directory)
            .filter_map(|file| {
                self.rows
                    .binary_search_by(|row| row.entry.path.cmp(&file.path))
                    .ok()
                    .map(|index| &self.rows[index])
            })
    }

    pub fn new(comparison: BranchComparison) -> Self {
        let mut rows: Vec<_> = comparison
            .entries
            .into_iter()
            .map(|entry| {
                let label = match &entry.old_path {
                    Some(old) => format!("{} → {}", old.display(), entry.path.display()),
                    None => entry.path.display().into_owned(),
                }
                .into_boxed_str();
                let status = change_kind_label(entry.kind).into_boxed_str();
                let counts =
                    crate::repository::line_change_counts(entry.added_lines, entry.removed_lines)
                        .into_boxed_str();
                BranchChangeRow {
                    entry,
                    label,
                    status,
                    counts,
                }
            })
            .collect();
        rows.sort_unstable_by(|left, right| left.entry.path.cmp(&right.entry.path));
        let paths: Vec<_> = rows.iter().map(|row| row.entry.path.clone()).collect();
        let tree = change_rows(&paths);
        let (tree_index, flat_indices, flat_index) = build_change_tree_indices(&tree);
        Self {
            count_label: tab_count_label(rows.len()),
            base_label: format!("Since branching from {}", comparison.base_ref.short_name())
                .into_boxed_str(),
            base_ref: comparison.base_ref,
            head: comparison.head,
            merge_base: comparison.merge_base,
            rows,
            tree,
            tree_index,
            flat_indices,
            flat_index,
            filtered_cache: FilteredTreeCache::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchChanges {
    Unavailable(&'static str),
    /// The checked-out branch is the base the comparison would measure from,
    /// or tracks it: there is no branch of its own to show, so no Branch view
    /// is offered. What it hasn't pushed, the push control counts.
    OnBase,
    Loading(ValidatedRefName),
    Ready(Arc<BranchChangesModel>),
    Error {
        base_ref: ValidatedRefName,
        message: String,
    },
}

/// What one read of a folder project found: its folders' entries or, for a
/// filter, the files it matched, how many more there were, and whether the
/// search stopped before reaching every folder.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FolderListing {
    pub query: String,
    pub files: Vec<crate::repository_widget::RepositoryFile>,
    pub hidden: usize,
    pub coverage: crate::repository_widget::SearchCoverage,
}

/// Immutable source-control data for one worktree.
///
/// Everything a frame needs is derived once, here: filter keys, widget
/// identities, accessible names, and the status and count strings. The view
/// reads them and allocates nothing per row.
/// On-demand file-name search for a plain folder. Git worktrees keep
/// `Inactive` and filter the already-loaded `git ls-files` list in memory.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FileSearch {
    #[default]
    Inactive,
    Pending {
        query: String,
    },
    Ready {
        query: String,
        files: Vec<FileRow>,
        /// Matches found beyond `files`.
        hidden: usize,
        coverage: crate::repository_widget::SearchCoverage,
    },
    Failed {
        query: String,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceControlModel {
    pub key: ActiveWorktreeKey,
    pub data_state: SidebarDataState,
    /// The checked-out branch as Git named it, and therefore the branch every
    /// mutation this panel offers targets.
    ///
    /// `None` for a detached or unborn `HEAD`, for a `HEAD` that could not be
    /// read, and for a branch whose ref name Git reported in bytes this cannot
    /// hand back to it - which is a branch that exists and still cannot be
    /// pushed. The label the header shows is separate and may be lossy.
    pub branch: Option<ValidatedBranchName>,
    pub detached: bool,
    /// What Git said is checked out, for an action to be held to.
    pub head: HeadState,
    /// The commit `HEAD` names, or `None` when `HEAD` is unborn or could not be
    /// read. History is a walk from `HEAD`, so a `HEAD` that moved invalidates
    /// every page already loaded.
    pub head_oid: Option<Box<str>>,
    /// True only for an unborn `HEAD`. That is the one state in which "no
    /// commits yet" is a true statement about a repository; a `HEAD` this
    /// surface could not read is not that state and must not be reported as it.
    pub unborn: bool,
    /// The push target when the branch already has an upstream.
    pub upstream: Option<PushTarget>,
    /// The commit the same snapshot has there, which `tracking` and
    /// `upstream_replaced` count to.
    pub(super) upstream_oid: Option<Oid>,
    /// True when the branch has an upstream and is not ahead of it.
    pub up_to_date: bool,
    /// What `git status` measured the branch against, retained so an
    /// ahead/behind pair is only ever reported beside the ref it was measured
    /// against.
    pub tracking: TrackingState,
    /// Configured remote names, in the order Git reported them.
    pub remotes: Vec<String>,
    /// The mutation currently in flight, which disables every command.
    pub mutation: Option<MutationKind>,
    pub mutation_wait: MutationWait,
    /// The stage and unstage clicks being settled, for an owner that queues
    /// more of them behind the running mutation; `None` for one that doesn't.
    pub index_clicks: Option<Arc<IndexClicks>>,
    /// Those Git has settled, until the read that shows them lands.
    pub(super) settled_clicks: IndexClicks,
    /// The most recent mutation failure, retained until the next attempt.
    pub error: Option<MutationProblem>,
    pub staged_count: usize,
    /// The merge, rebase, cherry-pick or revert the worktree stopped in.
    pub operation: Option<InProgressOperation>,
    /// Untracked files exceeded the listing cap (either showing the first
    /// `MAX_UNTRACKED_ENTRIES` with `untracked_overflow_count` omitted, or
    /// empty when the listing fell back to skipping untracked files).
    pub(super) untracked_overflow: bool,
    /// Number of untracked files omitted beyond the cap.
    pub(super) untracked_overflow_count: u64,
    /// True when `untracked_overflow_count` is a lower bound (`N+ more`).
    pub(super) untracked_overflow_at_least: bool,
    /// See [`crate::repository::RepositorySnapshot::upstream_replaced`].
    pub upstream_replaced: u64,
    /// See [`crate::repository::RepositorySnapshot::upstream_others`].
    pub(super) upstream_others: Option<UpstreamOthers>,
    pub files: Vec<FileRow>,
    pub(super) files_tree_cache: FilesTreeCache,
    pub(super) ignored_directory_errors: BTreeMap<RepoPath, String>,
    pub(super) groups: Vec<ChangeGroup>,
    /// How many distinct paths the change groups hold, as the Changes tab
    /// states it; `None` for a clean worktree. A path both staged and
    /// unstaged is one changed file, not two.
    pub(super) change_count_label: Option<Box<str>>,
    /// How many changes there are, which decides the branch's next step.
    pub(super) totals: digest::Totals,
    /// Where each changed path is listed, built the first time a digest asks
    /// which of them a chat made.
    pub(super) changed: digest::ChangedIndex,
    pub branch_changes: BranchChanges,
    pub history: Vec<CommitRow>,
    pub commit_changes: Option<CommitChanges>,
    /// A commit the panel has gone back from while a pane still steps through
    /// its files.
    pub(super) reviewed_commit: Option<CommitChanges>,
    /// False until a page has landed. Without it an empty `history` is
    /// indistinguishable from a branch that has no commits.
    pub history_loaded: bool,
    /// True once a page has been asked for and landed, and then for as long as
    /// the panel stays bound to this worktree. Separate from `history_loaded`,
    /// which a moved `HEAD` clears; see [`Self::history_requested`].
    pub(super) history_requested: bool,
    pub history_loading: bool,
    pub history_error: Option<String>,
    /// False while another [`HISTORY_PAGE_SIZE`] page may exist.
    pub history_complete: bool,
    /// The next zero-based page `History` should request.
    pub next_history_page: u32,
    /// True while these rows are a snapshot older than the reload in flight
    /// for them. Set only by [`Self::carry_mutation_into`], which is what keeps
    /// a reload from blanking the panel.
    pub(super) reloading: bool,
    pub(super) chrome: SourceControlChrome,
    pub file_search: FileSearch,
    /// False when the snapshot's Files tree was left unbuilt because only
    /// Changes was showing; see [`FileTree`].
    pub(super) files_built: bool,
    /// True for a folder project, which has no Git checkout: no branch to
    /// push and no worktree to name. Known before its first listing lands,
    /// so loading and a failed listing are a folder's too.
    pub(super) folder: bool,
    /// The folder listing a folder project's rows were built from.
    pub(super) listing: Option<Arc<FolderListing>>,
    /// The snapshot these rows were built from, while they still show
    /// exactly what it builds. A reload that reads an equal snapshot then
    /// keeps the model instead of rebuilding it; anything that edits
    /// snapshot-derived state afterwards must drop it, so the next read is
    /// applied rather than skipped.
    pub(super) source_snapshot: Option<Arc<RepositorySnapshot>>,
    /// What Git's reads of [`Self::source_snapshot`] hashed to, which lets
    /// the next read stop before its expensive part when nothing changed.
    /// Dropped with the snapshot.
    pub(super) source_digest: Option<SnapshotDigest>,
    /// Why the last read failed, over rows an earlier one left; see
    /// [`Self::read_failed`].
    pub(super) read_error: Option<String>,
}

/// Whether [`SourceControlModel::build`] builds the Files tree.
///
/// The tree holds a row for every file in the worktree, which in a large
/// repository costs more than everything else in the model together, and
/// only the Files view reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileTree {
    Built,
    /// Left empty until a read made while Files is shown builds it.
    Deferred,
}

#[cfg(test)]
pub(super) fn file_rows(paths: &[RepoPath]) -> Vec<FileRow> {
    file_rows_from_tree(crate::repository::build_file_tree(paths))
}

/// The rows of a list of changes; see [`build_change_tree`].
pub(super) fn change_rows(paths: &[RepoPath]) -> Vec<FileRow> {
    file_rows_from_tree(build_change_tree(paths))
}

pub(super) fn file_rows_from_listing(
    files: &[crate::repository_widget::RepositoryFile],
) -> Vec<FileRow> {
    let mut file_paths = Vec::new();
    let mut directories = Vec::new();
    for file in files {
        let Ok(path) = RepoPath::parse(&file.path) else {
            continue;
        };
        if file.directory {
            directories.push(path);
        } else {
            file_paths.push(path);
        }
    }
    file_rows_from_tree(build_file_tree_with_directories(&file_paths, &directories))
}

pub(super) fn file_rows_from_tree(entries: Vec<crate::repository::FileTreeEntry>) -> Vec<FileRow> {
    entries
        .into_iter()
        .map(|entry| {
            // A folder's row says whether it is open.
            let kind = if entry.directory {
                "Folder"
            } else {
                "Open file"
            };
            let chrome = FileRowChrome {
                folded: fold(&entry.path.display()),
                accessible_name: format!("{kind} {}", entry.path.display()).into_boxed_str(),
                label: entry.label.into_boxed_str(),
            };
            FileRow {
                path: entry.path,
                innermost: entry.innermost,
                depth: entry.depth,
                directory: entry.directory,
                ignored: false,
                git_status: None,
                chrome,
            }
        })
        .collect()
}

/// The status of every path Git reports, and of each folder above one.
#[derive(Default)]
struct TreeGitStatuses<'a> {
    files: HashMap<&'a Path, TreeGitStatus>,
    folders: HashMap<&'a Path, TreeGitStatus>,
}

impl<'a> TreeGitStatuses<'a> {
    fn new(snapshot: &'a RepositorySnapshot) -> Self {
        let mut statuses = Self::default();
        for entry in &snapshot.status.entries {
            let status = TreeGitStatus::of(entry);
            statuses.file(&entry.path, status);
            // A rename changes the source folder as well as the destination.
            if let Some(source) = &entry.old_path
                && entry.kind == ChangeKind::Renamed
            {
                statuses.folders_above(source, status);
            }
        }
        // A collapsed Untracked section leaves its files out of the status;
        // the listing still told them apart.
        if snapshot.status.untracked_omitted {
            let paths = &snapshot.files.paths;
            for path in snapshot
                .files
                .untracked
                .iter()
                .filter_map(|index| paths.get(*index as usize))
            {
                statuses.file(path, TreeGitStatus::Untracked);
            }
        }
        statuses
    }

    fn file(&mut self, path: &'a RepoPath, status: TreeGitStatus) {
        self.files
            .entry(path.as_path())
            .and_modify(|known| {
                // Git calls a file it was told to forget both deleted and
                // untracked, and only the second is true of the file here.
                *known = if status.min(*known) == TreeGitStatus::Untracked {
                    TreeGitStatus::Untracked
                } else {
                    status.max(*known)
                };
            })
            .or_insert(status);
        self.folders_above(path, status);
    }

    fn folders_above(&mut self, path: &'a RepoPath, status: TreeGitStatus) {
        let status = status.of_folder();
        for folder in path
            .as_path()
            .ancestors()
            .skip(1)
            .take_while(|folder| !folder.as_os_str().is_empty())
        {
            match self.folders.entry(folder) {
                Entry::Vacant(slot) => {
                    slot.insert(status);
                }
                Entry::Occupied(mut slot) if *slot.get() < status => {
                    slot.insert(status);
                }
                // A previous change already propagated at least this far
                // and gave every higher ancestor at least this status.
                Entry::Occupied(_) => break,
            }
        }
    }
}

/// The Files tree's rows and Git statuses, built together from one snapshot.
pub(super) fn snapshot_file_rows(snapshot: &RepositorySnapshot) -> Vec<FileRow> {
    let mut paths;
    let paths = if snapshot.files.ignored.is_empty() {
        &snapshot.files.paths
    } else {
        paths = snapshot.files.paths.clone();
        paths.extend(snapshot.files.ignored.iter().cloned());
        &paths
    };
    let mut files = file_rows_from_tree(build_file_tree_with_directories(
        paths,
        &snapshot.files.ignored_directories,
    ));
    let ignored: BTreeSet<_> = snapshot.files.ignored.iter().collect();
    let ignored_directories: BTreeSet<_> = snapshot
        .files
        .ignored_directories
        .iter()
        .map(|path| path.as_path())
        .collect();
    let statuses = TreeGitStatuses::new(snapshot);
    for row in &mut files {
        row.ignored = ignored.contains(&row.path)
            || row
                .path
                .as_path()
                .ancestors()
                .any(|path| ignored_directories.contains(path));
        // A force-added file inside an ignored folder is still tracked.
        if row.ignored && !row.directory && snapshot.files.paths.binary_search(&row.path).is_ok() {
            row.ignored = false;
        }
        let statuses = if row.directory {
            &statuses.folders
        } else {
            &statuses.files
        };
        // An ignored file that Git calls deleted is one it was told to forget.
        if let Some(status) = statuses.get(row.path.as_path())
            && !(row.ignored && *status == TreeGitStatus::Deleted)
        {
            row.git_status = Some(*status);
            row.chrome.accessible_name = format!(
                "{}, {}",
                row.chrome.accessible_name,
                status.describe(row.directory).to_lowercase()
            )
            .into_boxed_str();
        }
    }

    files
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SourceControlChrome {
    pub(super) subheading: Box<str>,
    /// The worktree's or folder's full path, which a folder's header shows
    /// as its tooltip.
    pub(super) path_label: Box<str>,
    pub(super) files_filter_id: Id,
    pub(super) retry_id: Id,
    pub(super) files_query_id: Id,
    pub(super) commit_input_id: Id,
    pub(super) commit_description_id: Id,
    pub(super) commit_id: Id,
    pub(super) push_id: Id,
    /// One entry per configured remote, parallel to
    /// [`SourceControlModel::remotes`], so the publish picker builds no
    /// identity while rendering.
    pub(super) publish_remote_ids: Vec<Id>,
    pub(super) publish_remote_names: Vec<Box<str>>,
    pub(super) publish_id: Id,
    pub(super) publish_cancel_id: Id,
    pub(super) publish_branch_id: Id,
    pub(super) more_history_id: Id,
    pub(super) section_ids: [Id; 5],
    pub(super) changes_tab_ids: [Id; 3],
    pub(super) panel_tab_ids: [Id; 3],
    pub(super) list_mode_id: Id,
}

impl SourceControlChrome {
    /// `subheading` is what the header calls the worktree: for a branch, the
    /// lossy decoding of what `git status` reported, because a name this panel
    /// cannot hand back to Git is still the name on screen.
    pub(super) fn new(key: &ActiveWorktreeKey, subheading: Box<str>, remotes: &[String]) -> Self {
        let worktree_id = key.worktree_id;
        Self {
            subheading,
            path_label: key.canonical_path.display().to_string().into_boxed_str(),
            files_filter_id: entity_id("panel.files.filter", worktree_id),
            retry_id: entity_id("panel.retry", worktree_id),
            files_query_id: entity_id("panel.files.query", worktree_id),
            commit_input_id: entity_id("panel.commit.message", worktree_id),
            commit_description_id: entity_id("panel.commit.description", worktree_id),
            commit_id: entity_id("panel.commit", worktree_id),
            push_id: entity_id("panel.push", worktree_id),
            publish_remote_ids: remotes
                .iter()
                .map(|remote| stable_id(format!("panel.publish.remote.{worktree_id}.{remote}")))
                .collect(),
            publish_remote_names: remotes
                .iter()
                .map(|remote| format!("Publish to {remote}").into_boxed_str())
                .collect(),
            publish_id: entity_id("panel.publish", worktree_id),
            publish_cancel_id: entity_id("panel.publish.cancel", worktree_id),
            publish_branch_id: entity_id("panel.publish.branch", worktree_id),
            more_history_id: entity_id("panel.history.more", worktree_id),
            section_ids: PanelSection::ALL
                .map(|section| entity_id("panel.section", format!("{worktree_id}.{section:?}"))),
            changes_tab_ids: ChangesTab::ALL
                .map(|tab| entity_id("panel.tab", format!("{worktree_id}.{tab:?}"))),
            panel_tab_ids: WorktreePanel::ALL
                .map(|panel| entity_id("panel.view", format!("{worktree_id}.{panel:?}"))),
            list_mode_id: entity_id("panel.list-mode", worktree_id),
        }
    }

    pub(super) fn section_id(&self, section: PanelSection) -> &Id {
        &self.section_ids[section as usize]
    }

    pub(super) fn changes_tab_id(&self, tab: ChangesTab) -> &Id {
        &self.changes_tab_ids[tab as usize]
    }

    pub(super) fn panel_tab_id(&self, panel: WorktreePanel) -> &Id {
        &self.panel_tab_ids[panel as usize]
    }
}

/// The branch `HEAD` is on, as Git itself named it.
///
/// Read from the ref listing rather than from the status label: `git status`
/// reports a branch name as bytes and the label is a lossy decoding of them,
/// while `for-each-ref` leaves out a ref whose name cannot be handed back to
/// Git at all. A branch this returns `None` for is one no push, publish, or
/// other branch mutation can name - as is an unborn branch, which has no ref
/// yet.
pub(super) fn head_branch(snapshot: &RepositorySnapshot) -> Option<ValidatedBranchName> {
    let name = snapshot
        .local_refs
        .iter()
        .find(|record| record.head)?
        .name
        .as_str()
        .strip_prefix("refs/heads/")?;
    ValidatedBranchName::parse(name).ok()
}

/// The push target for a branch that already has an upstream.
pub(super) fn upstream_push_target(snapshot: &RepositorySnapshot) -> Option<PushTarget> {
    let upstream = snapshot
        .local_refs
        .iter()
        .find(|record| record.head)?
        .upstream
        .clone()?;
    let remote = remote_of_ref(&snapshot.remotes, &upstream)?;
    Some(PushTarget::Upstream {
        remote,
        remote_ref: upstream,
    })
}

/// The commit the checked-out branch's upstream was last seen at. `None` where
/// a checkout during the read left the counts on another branch than the refs.
pub(super) fn upstream_oid(snapshot: &RepositorySnapshot) -> Option<Oid> {
    let head = snapshot.local_refs.iter().find(|record| record.head)?;
    if head.name.as_str().strip_prefix("refs/heads/") != snapshot.status.branch() {
        return None;
    }
    let upstream = head.upstream.as_ref()?;
    snapshot
        .remote_refs
        .iter()
        .find(|record| record.name == *upstream)
        .map(|record| record.oid.clone())
}

/// The remote naming `refs/remotes/<remote>/<branch>`, taken from the
/// configured remote names.
///
/// A remote name may itself contain a slash, so the split has to come from the
/// configured names and the longest match wins; splitting on the first slash
/// would mis-attribute `refs/remotes/team/fork/main`.
pub(super) fn remote_of_ref(
    remotes: &[RemoteRecord],
    reference: &ValidatedRefName,
) -> Option<String> {
    let rest = reference.as_str().strip_prefix("refs/remotes/")?;
    remotes
        .iter()
        .filter(|remote| {
            rest.strip_prefix(&remote.name)
                .is_some_and(|branch| branch.starts_with('/'))
        })
        .max_by_key(|remote| remote.name.len())
        .map(|remote| remote.name.clone())
}

pub(super) fn change_kind_label(kind: ChangeKind) -> String {
    match kind {
        ChangeKind::Added => "A".to_owned(),
        ChangeKind::Modified => "M".to_owned(),
        ChangeKind::Deleted => "D".to_owned(),
        ChangeKind::Renamed => "R".to_owned(),
        ChangeKind::Copied => "C".to_owned(),
        ChangeKind::TypeChanged => "T".to_owned(),
        ChangeKind::Untracked => "Untracked file".to_owned(),
        ChangeKind::Ignored => "!".to_owned(),
        ChangeKind::Unmerged => "U".to_owned(),
        ChangeKind::Unknown(_) => "Unknown change".to_owned(),
    }
}

/// Not Git's "us" and "them", which a rebase swaps.
pub(super) fn conflict_label(conflict: ConflictKind) -> String {
    match conflict {
        ConflictKind::BothDeleted => "both deleted",
        ConflictKind::AddedByUs => "added on one side",
        ConflictKind::DeletedByThem => "deleted on one side",
        ConflictKind::AddedByThem => "added on one side",
        ConflictKind::DeletedByUs => "deleted on one side",
        ConflictKind::BothAdded => "both added",
        ConflictKind::BothModified => "both modified",
    }
    .to_owned()
}

/// A widget-identity fragment for a repository path.
///
/// Two paths that differ only in undecodable bytes read the same, so such a
/// path is named by its bytes, after a NUL no path can hold.
pub(super) fn path_key(path: &RepoPath) -> String {
    match std::str::from_utf8(path.as_bytes()) {
        Ok(path) => path.to_owned(),
        Err(_) => format!("\0{:?}", path.as_bytes()),
    }
}

/// A commit's time in full, on the clock the commit itself recorded, so a
/// commit reads in the timezone it was made in rather than the reader's:
/// `Monday, December 7, 2026 at 23:42 (UTC+01:00)`.
pub(super) fn format_commit_time(identity: &CommitIdentity) -> String {
    let offset = jiff::tz::Offset::from_seconds(identity.offset_minutes.saturating_mul(60))
        .unwrap_or(jiff::tz::Offset::UTC);
    jiff::Timestamp::from_second(identity.timestamp).map_or_else(
        |_| format!("{} seconds after 1970", identity.timestamp),
        |at| {
            at.to_zoned(jiff::tz::TimeZone::fixed(offset))
                .strftime("%A, %B %-d, %Y at %H:%M (UTC%:z)")
                .to_string()
        },
    )
}
