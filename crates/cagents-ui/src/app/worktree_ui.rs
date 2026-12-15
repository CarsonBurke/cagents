use super::*;
use crate::{
    chat,
    model::{Cards, ChannelId, WorktreeId},
};

/// Ownership comes from the launch recipe, never a shell's current directory or
/// OSC title. Component-aware matching also keeps `repo-fix` outside `repo`.
pub(super) fn worktree_root<'a>(
    directory: &'a Path,
    roots: impl Iterator<Item = &'a Path>,
) -> Option<&'a Path> {
    roots
        .filter(|root| directory.starts_with(root))
        .max_by_key(|root| root.components().count())
}

/// Resolves a directory to the worktree root holding it, a path that lives
/// as long as `'a` rather than as the resolver.
pub(super) trait ResolveRoot<'a> {
    fn resolve(&self, directory: &Path) -> Option<&'a Path>;
}

/// The nearest root among `directory`'s ancestors, found by looking each up
/// rather than comparing the directory with every historical checkout.
fn nearest_root<'a>(
    directory: &Path,
    root: impl Fn(&Path) -> Option<&'a Path>,
) -> Option<&'a Path> {
    directory
        .ancestors()
        .find_map(&root)
        .or_else(|| root(Path::new("")))
}

/// Resolve a directory by its ancestors rather than comparing it with every
/// historical checkout. Built for one immutable workspace projection.
pub(super) struct WorktreeRoots<'a> {
    roots: RootSet<'a>,
}

enum RootSet<'a> {
    Borrowed(HashSet<&'a Path>),
    /// A set kept between projections, which is not hashed again.
    Indexed(&'a HashSet<PathBuf>),
}

impl<'a> WorktreeRoots<'a> {
    pub(super) fn new(roots: impl Iterator<Item = &'a Path>) -> Self {
        Self {
            roots: RootSet::Borrowed(roots.collect()),
        }
    }

    pub(super) fn indexed(roots: &'a HashSet<PathBuf>) -> Self {
        Self {
            roots: RootSet::Indexed(roots),
        }
    }

    fn resolve(&self, directory: &Path) -> Option<&'a Path> {
        match &self.roots {
            RootSet::Borrowed(roots) => {
                nearest_root(directory, |ancestor| roots.get(ancestor).copied())
            }
            RootSet::Indexed(roots) => {
                let roots = *roots;
                nearest_root(directory, |ancestor| {
                    roots.get(ancestor).map(PathBuf::as_path)
                })
            }
        }
    }
}

impl<'a> ResolveRoot<'a> for WorktreeRoots<'a> {
    fn resolve(&self, directory: &Path) -> Option<&'a Path> {
        WorktreeRoots::resolve(self, directory)
    }
}

/// Every worktree root this window has known, each with its canonical form.
///
/// Pane ownership compares a pane's directory with these roots once
/// filesystem aliases are resolved. A long-lived window knows thousands of
/// roots, most of them deleted long ago, and resolving each one on every
/// worktree switch cost a `realpath` apiece on the UI thread. So a root is
/// resolved once, when it becomes known. One that could not be resolved, such
/// as a checkout that does not exist yet, keeps its own path. It is tried again
/// while the sidebar lists a row at that path, which is how a checkout created
/// later shows up. A deleted checkout gets no row and is not tried again. A
/// symbolic link retargeted under a root that already resolved goes unseen.
///
/// Roots are only added; [`Self::clear`] is for tests.
#[derive(Clone, Debug)]
pub(super) struct KnownWorktreeRoots {
    roots: HashSet<PathBuf>,
    canonical: CanonicalRoots,
    /// Drawn afresh for each new set and each added root, so equal
    /// generations mean the same roots. A copy keeps it with the roots.
    generation: u64,
}

impl Default for KnownWorktreeRoots {
    fn default() -> Self {
        Self {
            roots: HashSet::new(),
            canonical: CanonicalRoots::default(),
            generation: crate::revision::next_revision(),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct CanonicalRoots {
    /// Each resolved root under its canonical form, and each unresolved root
    /// under its own path. Aliases of one directory share an entry.
    roots: HashMap<PathBuf, Vec<PathBuf>>,
    /// Forward lookup from each resolved known root to its canonical form, so
    /// already-known roots never canonicalize again on selection or reload.
    canonical_of: HashMap<PathBuf, PathBuf>,
    /// Cached canonical forms for non-root directories (open pane directories
    /// and selected paths). Cleared under rebound roots or remote toggles;
    /// unresolved entries are cleared when new roots arrive so newly created
    /// paths can resolve.
    directory_aliases: HashMap<PathBuf, Option<PathBuf>>,
    /// Roots known since the last resolution.
    pending: Vec<PathBuf>,
    /// Roots that could not be resolved.
    unresolved: HashSet<PathBuf>,
    /// The unresolved roots that a row lists, tried again on each pass until
    /// their checkout exists.
    listed: Vec<PathBuf>,
    /// The [`WorktreePathIndex::generation`] that `listed` was taken from.
    checked_rows: Option<u64>,
    /// `(known_roots_generation, worktree_paths_generation)` at the last full
    /// owner reconciliation.
    synced_owners: Option<(u64, u64)>,
    /// Forms a repository load's worker read for paths that are not roots
    /// yet. A load must not make its paths roots itself: panes this window
    /// alone kept in a strip are adopted right after the load, against the
    /// roots they were shown under, and a newly opened nested Folder would
    /// otherwise claim them from their strip. The forms are used once the
    /// paths become known the ordinary way, without a `realpath` here.
    loaded: HashMap<PathBuf, Option<PathBuf>>,
    /// Whether the forms were taken for a remote device, where paths are
    /// never resolved here.
    remote: bool,
    /// Counts resolutions, for tests to tell a cached form from a fresh one.
    #[cfg(test)]
    resolutions: usize,
}

#[derive(Debug, Clone)]
pub struct PassiveWorktreeOwners {
    request: u64,
    selection: Option<PassiveOwnerSelection>,
    background_roots: bool,
    model: uuid::Uuid,
    repository_load_sequence: u64,
    owners_revision: u64,
    aliases: Option<HashMap<PathBuf, Option<PathBuf>>>,
}

#[derive(Debug)]
pub(in crate::app) struct PassiveOwnerRead {
    request: u64,
    paths: Arc<HashSet<PathBuf>>,
    cancellation: CancellationToken,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PassiveOwnerSelection {
    project: ProjectId,
    repository_generation: u64,
    active: PathBuf,
    view_generation: u64,
    model: uuid::Uuid,
}

impl KnownWorktreeRoots {
    /// Adds `root`, returning whether it was new.
    pub(super) fn insert(&mut self, root: PathBuf) -> bool {
        if self.roots.contains(&root) {
            return false;
        }
        if let Some(resolved) = self.canonical.loaded.remove(&root)
            && !self.canonical.remote
        {
            self.admit_resolved(root, resolved);
            return true;
        }
        self.canonical.pending.push(root.clone());
        self.canonical
            .directory_aliases
            .retain(|_, canonical| canonical.is_some());
        self.canonical.synced_owners = None;
        self.generation = crate::revision::next_revision();
        self.roots.insert(root)
    }

    /// Adds `path` as a root under the form a worker already resolved.
    fn admit_resolved(&mut self, path: PathBuf, resolved: Option<PathBuf>) {
        self.generation = crate::revision::next_revision();
        self.canonical
            .directory_aliases
            .retain(|_, canonical| canonical.is_some());
        self.canonical.synced_owners = None;
        let form = match resolved {
            Some(form) => {
                self.canonical
                    .canonical_of
                    .insert(path.clone(), form.clone());
                form
            }
            None => {
                self.canonical.unresolved.insert(path.clone());
                path.clone()
            }
        };
        let aliases = self.canonical.roots.entry(form).or_default();
        if !aliases.contains(&path) {
            aliases.push(path.clone());
        }
        self.roots.insert(path);
    }

    /// Keeps a repository load's worker-resolved forms: known roots take
    /// theirs at once, and other paths keep theirs until they become roots.
    pub(super) fn seed_loaded_paths(&mut self, paths: &HashMap<PathBuf, Option<PathBuf>>) {
        if paths.is_empty() || crate::device::is_remote() {
            return;
        }
        self.leave_remote_forms();
        let (known, awaiting): (HashMap<_, _>, HashMap<_, _>) = paths
            .iter()
            .map(|(path, resolved)| (path.clone(), resolved.clone()))
            .partition(|(path, _)| self.roots.contains(path));
        self.seed_canonical_paths(&known);
        self.canonical.loaded.extend(awaiting);
    }

    /// Drops forms taken for a remote device, so every root resolves here again.
    fn leave_remote_forms(&mut self) {
        if self.canonical.remote {
            self.canonical = CanonicalRoots {
                pending: self.roots.iter().cloned().collect(),
                remote: false,
                ..CanonicalRoots::default()
            };
        }
    }

    /// Seeds canonical forms already resolved on a background repository worker
    /// so the UI thread never re-canonicalizes them on reload or selection.
    pub(super) fn seed_canonical_paths(&mut self, paths: &HashMap<PathBuf, Option<PathBuf>>) {
        if paths.is_empty() || crate::device::is_remote() {
            return;
        }
        self.leave_remote_forms();
        for (path, resolved) in paths {
            if !self.roots.contains(path) {
                self.admit_resolved(path.clone(), resolved.clone());
                continue;
            }
            match resolved {
                Some(form) => {
                    let previous = self.canonical.canonical_of.get(path);
                    if previous == Some(form)
                        && !self.canonical.pending.iter().any(|pending| pending == path)
                        && !self.canonical.unresolved.contains(path)
                    {
                        continue;
                    }
                    let changed_target = previous.is_some_and(|old| old != form);
                    if let Some(old_form) = previous.cloned()
                        && let Some(aliases) = self.canonical.roots.get_mut(&old_form)
                    {
                        aliases.retain(|alias| alias != path);
                        if aliases.is_empty() {
                            self.canonical.roots.remove(&old_form);
                        }
                    }
                    if self.canonical.unresolved.remove(path)
                        && let Some(aliases) = self.canonical.roots.get_mut(path)
                    {
                        aliases.retain(|alias| alias != path);
                        if aliases.is_empty() {
                            self.canonical.roots.remove(path);
                        }
                    }
                    self.canonical.pending.retain(|pending| pending != path);
                    self.canonical.listed.retain(|listed| listed != path);
                    self.canonical
                        .canonical_of
                        .insert(path.clone(), form.clone());
                    let aliases = self.canonical.roots.entry(form.clone()).or_default();
                    if !aliases.contains(path) {
                        aliases.push(path.clone());
                    }
                    if changed_target {
                        self.canonical
                            .directory_aliases
                            .retain(|dir, _| !dir.starts_with(path));
                    }
                    self.canonical.synced_owners = None;
                }
                None => {
                    let was_resolved = self.canonical.canonical_of.remove(path);
                    let was_pending = self.canonical.pending.iter().any(|pending| pending == path);
                    if was_resolved.is_none()
                        && !was_pending
                        && self.canonical.unresolved.contains(path)
                    {
                        continue;
                    }
                    if let Some(old_form) = was_resolved
                        && let Some(aliases) = self.canonical.roots.get_mut(&old_form)
                    {
                        aliases.retain(|alias| alias != path);
                        if aliases.is_empty() {
                            self.canonical.roots.remove(&old_form);
                        }
                    }
                    self.canonical.pending.retain(|pending| pending != path);
                    self.canonical.listed.retain(|listed| listed != path);
                    self.canonical.unresolved.insert(path.clone());
                    let aliases = self.canonical.roots.entry(path.clone()).or_default();
                    if !aliases.contains(path) {
                        aliases.push(path.clone());
                    }
                    self.canonical
                        .directory_aliases
                        .retain(|dir, _| !dir.starts_with(path));
                    self.canonical.synced_owners = None;
                }
            }
        }
    }

    fn cached_canonical(&self, path: &Path, remote: bool) -> Option<Option<PathBuf>> {
        if remote {
            return Some(Some(path.to_owned()));
        }
        if self.canonical.remote != remote {
            return None;
        }
        if let Some(form) = self.canonical.canonical_of.get(path) {
            return Some(Some(form.clone()));
        }
        if self.canonical.unresolved.contains(path) {
            return Some(None);
        }
        self.canonical.directory_aliases.get(path).cloned()
    }

    fn record_directory_alias(&mut self, path: PathBuf, canonical: Option<PathBuf>) {
        if !self.canonical.remote && !self.roots.contains(&path) {
            self.canonical.directory_aliases.insert(path, canonical);
        }
    }

    fn record_directory_aliases(&mut self, aliases: &HashMap<PathBuf, Option<PathBuf>>) {
        if self.canonical.remote {
            return;
        }
        for (path, canonical) in aliases {
            if !self.roots.contains(path) {
                self.canonical
                    .directory_aliases
                    .insert(path.clone(), canonical.clone());
            }
        }
    }

    fn has_unresolved_roots(&self, rows: &WorktreePathIndex, remote: bool) -> bool {
        if self.canonical.remote != remote {
            return !self.roots.is_empty();
        }
        if !self.canonical.pending.is_empty() {
            return true;
        }
        if self.canonical.checked_rows == Some(rows.generation()) {
            !self.canonical.listed.is_empty()
        } else {
            self.canonical
                .unresolved
                .iter()
                .any(|root| rows.lists(root))
        }
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    /// Adds every path in `roots`, copying only those not yet known.
    pub(super) fn extend_from_paths<'a>(&mut self, roots: impl IntoIterator<Item = &'a Path>) {
        for root in roots {
            if !self.roots.contains(root) {
                self.insert(root.to_owned());
            }
        }
    }

    pub(super) fn contains(&self, root: &Path) -> bool {
        self.roots.contains(root)
    }

    /// Whether `root` is known to be the directory whose canonical form is
    /// `form`, as resolved by the last [`Cagents::refresh_worktree_owners`].
    pub(super) fn is_alias(&self, form: &Path, root: &Path) -> bool {
        self.aliases(form).iter().any(|alias| alias == root)
    }

    pub(super) fn aliases(&self, canonical: &Path) -> &[PathBuf] {
        self.canonical
            .roots
            .get(canonical)
            .map_or(&[], Vec::as_slice)
    }

    /// Re-read only cached forms the checkout inventory just replaced.
    fn rebind_listed_roots(&mut self, changed: &HashSet<PathBuf>) {
        if changed.is_empty() {
            return;
        }
        let canonical = &mut self.canonical;
        for path in changed {
            canonical.canonical_of.remove(path);
            canonical.loaded.remove(path);
        }
        canonical
            .directory_aliases
            .retain(|dir, _| !changed.iter().any(|root| dir.starts_with(root)));
        canonical.synced_owners = None;
        canonical.roots.retain(|_, aliases| {
            aliases.retain(|path| {
                if !changed.contains(path) {
                    return true;
                }
                canonical.unresolved.remove(path);
                canonical.pending.push(path.clone());
                false
            });
            !aliases.is_empty()
        });
    }

    pub(super) fn iter(&self) -> std::collections::hash_set::Iter<'_, PathBuf> {
        self.roots.iter()
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.roots.len()
    }

    #[cfg(test)]
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Resolves the roots known since the last pass, and those still
    /// unresolved that `rows` lists.
    fn resolve_new(&mut self, rows: &WorktreePathIndex) {
        let remote = crate::device::is_remote();
        self.resolve_new_with(rows, remote, &|path| resolve_local_alias(path, remote));
    }

    fn resolve_new_with(
        &mut self,
        rows: &WorktreePathIndex,
        remote: bool,
        resolve: &impl Fn(&Path) -> Option<PathBuf>,
    ) {
        let canonical = &mut self.canonical;
        if canonical.remote != remote {
            *canonical = CanonicalRoots {
                pending: self.roots.iter().cloned().collect(),
                remote,
                ..CanonicalRoots::default()
            };
        }
        for root in std::mem::take(&mut canonical.pending) {
            #[cfg(test)]
            {
                canonical.resolutions += 1;
            }
            let form = match resolve(&root) {
                Some(form) => {
                    canonical.canonical_of.insert(root.clone(), form.clone());
                    form
                }
                None => {
                    canonical.unresolved.insert(root.clone());
                    root.clone()
                }
            };
            let aliases = canonical.roots.entry(form).or_default();
            if !aliases.contains(&root) {
                aliases.push(root);
            }
        }
        if canonical.checked_rows != Some(rows.generation()) {
            canonical.checked_rows = Some(rows.generation());
            canonical.listed = canonical
                .unresolved
                .iter()
                .filter(|root| rows.lists(root))
                .cloned()
                .collect();
        }
        let mut listed = std::mem::take(&mut canonical.listed);
        listed.retain(|root| {
            #[cfg(test)]
            {
                canonical.resolutions += 1;
            }
            let Some(form) = resolve(root) else {
                return true;
            };
            canonical.unresolved.remove(root);
            canonical.canonical_of.insert(root.clone(), form.clone());
            if let Some(aliases) = canonical.roots.get_mut(root) {
                aliases.retain(|alias| alias != root);
                if aliases.is_empty() {
                    canonical.roots.remove(root);
                }
            }
            let aliases = canonical.roots.entry(form).or_default();
            if !aliases.contains(root) {
                aliases.push(root.clone());
            }
            false
        });
        canonical.listed = listed;
    }

    fn add_unresolved_listed_paths(&self, rows: &WorktreePathIndex, paths: &mut HashSet<PathBuf>) {
        let canonical = &self.canonical;
        if canonical.remote {
            paths.extend(self.roots.iter().cloned());
            return;
        }
        paths.extend(canonical.pending.iter().cloned());
        if canonical.checked_rows == Some(rows.generation()) {
            paths.extend(canonical.listed.iter().cloned());
        } else {
            paths.extend(
                canonical
                    .unresolved
                    .iter()
                    .filter(|root| rows.lists(root))
                    .cloned(),
            );
        }
    }

    /// The known root nearest above `directory`, whose canonical form is
    /// `resolved` when it could be resolved. Of two aliases of that root, the
    /// one `listed` is preferred.
    ///
    /// A directory that no longer exists keeps its own path, as a root deleted
    /// before it became known does. A root resolved while it existed is
    /// filed under its canonical form, which such a path need not start with,
    /// so the roots are also looked up by the paths they became known by.
    fn owner(
        &self,
        directory: &Path,
        resolved: Option<&Path>,
        listed: impl Fn(&Path) -> bool,
    ) -> Option<&Path> {
        let by_form = |ancestor: &Path| {
            self.canonical
                .roots
                .get(ancestor)?
                .iter()
                .max_by_key(|root| listed(root))
                .map(PathBuf::as_path)
        };
        match resolved {
            Some(canonical) => nearest_root(canonical, by_form),
            None => nearest_root(directory, |ancestor| {
                by_form(ancestor).or_else(|| self.roots.get(ancestor).map(PathBuf::as_path))
            }),
        }
    }
}

/// The view a pane started in `directory` belongs to: the nearest known
/// worktree root holding it, else the directory's `resolved` form, else the
/// directory itself.
fn directory_owner(
    known: &KnownWorktreeRoots,
    index: &WorktreePathIndex,
    directory: &Path,
    resolved: Option<PathBuf>,
) -> PathBuf {
    known
        .owner(directory, resolved.as_deref(), |root| index.lists(root))
        .map(Path::to_path_buf)
        .or(resolved)
        .unwrap_or_else(|| directory.into())
}

#[cfg(test)]
std::thread_local! {
    static UI_CANONICALIZE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn resolve_local_alias(path: &Path, remote: bool) -> Option<PathBuf> {
    if remote {
        return Some(path.to_owned());
    }
    #[cfg(test)]
    UI_CANONICALIZE_CALLS.with(|calls| calls.set(calls.get() + 1));
    #[cfg(debug_assertions)]
    let started = Instant::now();
    let resolved = path.canonicalize().ok();
    #[cfg(debug_assertions)]
    {
        let elapsed = started.elapsed();
        if elapsed >= Duration::from_millis(5) {
            tracing::warn!(
                path = %path.display(),
                elapsed_ms = elapsed.as_millis(),
                "slow synchronous worktree canonicalize on UI thread"
            );
        }
    }
    resolved
}

impl Extend<PathBuf> for KnownWorktreeRoots {
    fn extend<I: IntoIterator<Item = PathBuf>>(&mut self, roots: I) {
        for root in roots {
            self.insert(root);
        }
    }
}

impl FromIterator<PathBuf> for KnownWorktreeRoots {
    fn from_iter<I: IntoIterator<Item = PathBuf>>(roots: I) -> Self {
        let mut known = Self::default();
        known.extend(roots);
        known
    }
}

impl<'a> IntoIterator for &'a KnownWorktreeRoots {
    type Item = &'a PathBuf;
    type IntoIter = std::collections::hash_set::Iter<'a, PathBuf>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// The worktree rows' paths, indexed for `refresh_sidebar_worktree_panes`,
/// which runs after nearly every update. Hashing a path walks its components,
/// so with a long worktree list, building these maps on each pass cost more
/// than the rest of the update together. They are kept until the known roots
/// or the rows they were built from change, which comparing ids and path
/// bytes detects for a small fraction of that cost.
#[derive(Default)]
pub(super) struct WorktreePathIndex {
    /// What the maps were built from, in the order `path_sources` yields it.
    built_from: Vec<(PathSource, PathBuf, Option<i64>)>,
    /// The known roots and every worktree row's path.
    roots: HashSet<PathBuf>,
    /// The first loaded row at each path, which attention is filed under.
    first_row: HashMap<PathBuf, (ProjectId, WorktreeId)>,
    /// Every worktree row at each path: a path listed under two projects is a
    /// row of both.
    rows: HashMap<PathBuf, Vec<(ProjectId, WorktreeId)>>,
    /// Counts rebuilds, so what is derived from the maps can tell they moved.
    generation: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PathSource {
    Known,
    Folder(ProjectId, WorktreeId),
    Worktree(ProjectId, WorktreeId, Option<i64>),
}

impl PathSource {
    fn checkout(self) -> Option<(ProjectId, WorktreeId, Option<i64>)> {
        match self {
            Self::Known => None,
            Self::Folder(project, worktree) => Some((project, worktree, None)),
            Self::Worktree(project, worktree, created) => Some((project, worktree, created)),
        }
    }
}

fn path_sources<'a>(
    known: &'a KnownWorktreeRoots,
    projects: &'a [SidebarProject],
) -> impl Iterator<Item = (PathSource, &'a Path)> {
    let known = known.iter().map(|root| (PathSource::Known, root.as_path()));
    let rows = projects.iter().flat_map(|project| {
        let folder = project.folder_key().map(|key| {
            (
                PathSource::Folder(key.project_id, key.worktree_id),
                project.repository.as_path(),
            )
        });
        folder
            .into_iter()
            .chain(project.worktrees.iter().map(|worktree| {
                (
                    PathSource::Worktree(project.id, worktree.id, worktree.checkout_birth_time()),
                    worktree.path.as_path(),
                )
            }))
    });
    known.chain(rows)
}

impl WorktreePathIndex {
    /// Rebuilds the maps if the known roots or the rows changed.
    pub(super) fn refresh(
        &mut self,
        known: &KnownWorktreeRoots,
        projects: &[SidebarProject],
    ) -> HashSet<PathBuf> {
        let unchanged = self
            .built_from
            .iter()
            .map(|(source, path, _)| (*source, path.as_os_str()))
            .eq(path_sources(known, projects).map(|(source, path)| (source, path.as_os_str())));
        if unchanged {
            return HashSet::new();
        }
        self.generation += 1;
        let previous = std::mem::take(&mut self.built_from);
        let previous_rows: HashMap<_, _> = previous
            .iter()
            .filter_map(|(source, path, last_positive)| {
                let (project, worktree, _) = source.checkout()?;
                Some(((project, worktree, path.as_path()), *last_positive))
            })
            .collect();
        let mut changed = HashSet::new();
        self.built_from = path_sources(known, projects)
            .map(|(source, path)| {
                let mut last_positive = None;
                if let Some((project, worktree, created)) = source.checkout() {
                    let previous = previous_rows.get(&(project, worktree, path));
                    if previous.is_none_or(|seen| {
                        seen.zip(created).is_some_and(|(seen, live)| seen != live)
                    }) {
                        changed.insert(path.to_owned());
                    }
                    last_positive = created.or(previous.copied().flatten());
                }
                (source, path.to_owned(), last_positive)
            })
            .collect();
        self.roots.clear();
        self.first_row.clear();
        self.rows.clear();
        for (source, path, _) in &self.built_from {
            match *source {
                PathSource::Known => {
                    self.roots.insert(path.clone());
                }
                PathSource::Folder(project, worktree) => {
                    self.first_row
                        .entry(path.clone())
                        .or_insert((project, worktree));
                }
                PathSource::Worktree(project, worktree, _) => {
                    self.roots.insert(path.clone());
                    self.first_row
                        .entry(path.clone())
                        .or_insert((project, worktree));
                    self.rows
                        .entry(path.clone())
                        .or_default()
                        .push((project, worktree));
                }
            }
        }
        changed
    }

    /// The first loaded row, a project folder's or a worktree's, at `path`.
    fn first_row(&self, path: &Path) -> Option<(ProjectId, WorktreeId)> {
        self.first_row.get(path).copied()
    }

    /// Whether Projects lists a row, a project folder's or a worktree's, at
    /// `path`: what `SidebarModel::worktree_at` finds, without scanning every
    /// row.
    pub(super) fn lists(&self, path: &Path) -> bool {
        self.first_row.contains_key(path)
    }

    /// Counts the rebuilds of the maps.
    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    /// The project whose root or worktree holds `directory`.
    pub(super) fn project_of(&self, directory: &Path) -> Option<ProjectId> {
        self.row_of(directory).map(|(project, _)| project)
    }

    /// The row, a project folder's or a worktree's, nearest above
    /// `directory`.
    pub(super) fn row_of(&self, directory: &Path) -> Option<(ProjectId, WorktreeId)> {
        directory
            .ancestors()
            .find_map(|ancestor| self.first_row(ancestor))
    }

    /// The project and listed checkout, a project folder or a worktree,
    /// nearest above `directory`.
    pub(super) fn checkout_of<'a>(&self, directory: &'a Path) -> Option<(ProjectId, &'a Path)> {
        directory.ancestors().find_map(|ancestor| {
            self.first_row(ancestor)
                .map(|(project, _)| (project, ancestor))
        })
    }

    /// Every worktree row at `path`.
    pub(super) fn rows(&self, path: &Path) -> &[(ProjectId, WorktreeId)] {
        self.rows.get(path).map_or(&[], Vec::as_slice)
    }

    /// The project folder's row holding `directory`, unless a worktree or
    /// known root nearer to it holds it: a repository inside a folder holds
    /// its own directories.
    pub(super) fn folder_row(&self, directory: &Path) -> Option<(ProjectId, WorktreeId)> {
        let root = self.resolve(directory);
        for ancestor in directory.ancestors() {
            // Every worktree lists rows, so a first row without them is a
            // folder's. A folder is a known root too.
            if !self.rows.contains_key(ancestor)
                && let Some(row) = self.first_row(ancestor)
            {
                return Some(row);
            }
            // A root nearer than any folder holds the directory.
            if root == Some(ancestor) {
                return None;
            }
        }
        None
    }
}

impl<'a> ResolveRoot<'a> for &'a WorktreePathIndex {
    fn resolve(&self, directory: &Path) -> Option<&'a Path> {
        let index: &'a WorktreePathIndex = self;
        nearest_root(directory, |ancestor| {
            index.roots.get(ancestor).map(PathBuf::as_path)
        })
    }
}

/// Missing directories are not navigable worktrees. A permission or transient
/// I/O failure is not evidence of deletion, so retain those rows for recovery.
pub(super) fn worktree_directory_available(path: &Path) -> bool {
    if crate::device::is_remote() {
        return true;
    }
    match path.metadata() {
        Ok(metadata) => metadata.is_dir(),
        Err(error) => !matches!(
            error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        ),
    }
}

/// The durable record of a worktree as Git lists it.
pub(super) fn worktree_state(
    project: ProjectId,
    record: &WorktreeRecord,
    existence: Existence,
) -> WorktreeState {
    WorktreeState {
        id: record.id,
        project_id: project,
        generation: 0,
        path: record.path.clone(),
        branch: record.branch.as_deref().map(|branch| {
            branch
                .strip_prefix("refs/heads/")
                .unwrap_or(branch)
                .to_owned()
        }),
        existence,
    }
}

/// How a record closes when its checkout left the disk by some other hand: a
/// `git worktree remove` in a terminal, or an agent cleaning up after itself.
/// Git listing the path again reopens the record.
pub(super) fn removed_outside() -> Existence {
    project_ui::removed_existence("worktree removed outside the application")
}

/// Close the restored records whose checkout is gone, returning the ones that
/// changed so they can be saved. Without this a record outlives its worktree
/// indefinitely, and every start looks for each of them on disk again. The
/// closed records still seed ownership boundaries: a session that survives
/// its worktree must not fall into the repository that contained it.
pub(super) fn retire_missing_worktrees(worktrees: &mut [WorktreeState]) -> Vec<WorktreeState> {
    worktrees
        .iter_mut()
        .filter(|worktree| {
            worktree.existence.is_open() && !worktree_directory_available(&worktree.path)
        })
        .map(|worktree| {
            worktree.existence = removed_outside();
            worktree.clone()
        })
        .collect()
}

pub(super) fn card_directory(card: &CardState) -> Option<&Path> {
    match &card.kind {
        CardKind::Terminal(session) => Some(&session.launch.working_directory),
        CardKind::Chat(session) => Some(&session.launch.recipe.working_directory),
        CardKind::Repository(view) => Some(&view.worktree),
        CardKind::PullRequests(view) => Some(&view.repository),
        CardKind::Browser(_)
        | CardKind::Settings
        | CardKind::Accounts
        | CardKind::Automations
        | CardKind::Work => None,
    }
}

/// A project's main checkout: its primary worktree, or the folder itself.
/// See [`SidebarProject::folder`].
pub(super) fn project_main_checkout(project: &SidebarProject) -> PathBuf {
    project.folder().to_path_buf()
}

/// Whether `path` is still one of `project`'s worktrees. A channel's checkout
/// can be removed outside this window, and a channel never works in a
/// directory that no longer exists.
///
/// The registry records a checkout in its canonical form, which need not be
/// the spelling `git worktree list` gave the row, so a known alias of the row
/// matches too. The answer is the row's own spelling, the one panes and
/// strips are filed under.
pub(super) fn listed_worktree<'a>(
    project: &'a SidebarProject,
    known: &KnownWorktreeRoots,
    checkout: &Path,
) -> Option<&'a Path> {
    project
        .worktrees
        .iter()
        .map(|worktree| worktree.path.as_path())
        .find(|path| *path == checkout || known.is_alias(checkout, path))
}

pub(super) fn belongs_to_scope(
    card: &CardState,
    scope: &Path,
    roots: &[&Path],
    owners: &HashMap<CardId, PathBuf>,
) -> bool {
    card.existence.is_open()
        && owners.get(&card.id).map_or_else(
            || {
                card_directory(card).is_none_or(|directory| {
                    worktree_root(directory, roots.iter().copied()).unwrap_or(directory) == scope
                })
            },
            |owner| owner == scope,
        )
}

/// The pane a scope focuses when it opens: `preferred` while the scope still
/// holds it, else its first terminal or conversation, else its first editor.
pub(super) fn scope_focus<'a>(
    cards: impl Iterator<Item = &'a CardState> + Clone,
    preferred: Option<CardId>,
) -> Option<CardId> {
    let first = |kind: fn(&CardKind) -> bool| {
        cards
            .clone()
            .find(|card| kind(&card.kind))
            .map(|card| card.id)
    };
    preferred
        .filter(|id| cards.clone().any(|card| card.id == *id))
        .or_else(|| first(|kind| matches!(kind, CardKind::Terminal(_) | CardKind::Chat(_))))
        .or_else(|| first(|kind| matches!(kind, CardKind::Repository(_))))
        // A global-only strip still needs an active pane, without making that
        // browser an ownership source or displacing a worktree's own panes.
        .or_else(|| cards.clone().next().map(|card| card.id))
}

/// The pane channel `id` focuses when it opens, as [`scope_descriptor`]
/// chooses it: among its open panes, in the workspace's order.
pub(super) fn channel_focus(state: &WorkspaceState, id: ChannelId) -> Option<CardId> {
    let channel = state.channels.iter().find(|channel| channel.id == id)?;
    scope_focus(
        state
            .cards
            .iter()
            .filter(|card| card.existence.is_open() && channel.cards.contains(&card.id)),
        channel.focused,
    )
}

/// A removed local checkout can still own the exact saved Claude transcript.
pub(super) fn reads_saved_history(card: &CardState) -> bool {
    matches!(&card.kind, CardKind::Chat(session)
        if !session.native_continuity.retains_provider() && session.launch.needs_read_only_history())
}

fn worktree_is_missing(path: &Path) -> bool {
    path.is_absolute()
        && !path.components().any(|part| {
            matches!(
                part,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
        && matches!(std::fs::metadata(path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

/// The cards some channel holds, which no worktree's strip shows.
pub(super) fn channeled_cards(state: &WorkspaceState) -> HashSet<CardId> {
    state
        .channels
        .iter()
        .flat_map(|channel| channel.cards.iter().copied())
        .collect()
}

/// A view descriptor, not a replacement for the persisted workspace. Global
/// cards stay available; closing a card and hiding its worktree are unrelated.
fn scope_descriptor(
    state: &WorkspaceState,
    scope: &Path,
    roots: &[&Path],
    owners: &HashMap<CardId, PathBuf>,
    preferred_focus: Option<CardId>,
) -> WorkspaceState {
    let selected_channel = state
        .active_channel
        .and_then(|id| state.channels.iter().find(|channel| channel.id == id));
    let channel_cards = selected_channel.is_none().then(|| channeled_cards(state));
    let cards = state.cards.filtered(|card| {
        selected_channel.map_or_else(
            || {
                !channel_cards
                    .as_ref()
                    .is_some_and(|cards| cards.contains(&card.id))
                    && belongs_to_scope(card, scope, roots, owners)
            },
            |channel| card.existence.is_open() && channel.cards.contains(&card.id),
        )
    });
    let focused = scope_focus(cards.iter(), preferred_focus);
    WorkspaceState {
        schema_version: state.schema_version,
        id: state.id,
        generation: state.generation,
        existence: state.existence.clone(),
        cards,
        focused,
        active_worktree: None,
        worktree_focus: HashMap::new(),
        project_order: state.project_order.clone(),
        channels: Vec::new(),
        active_channel: None,
        // A projected strip is a view, never a place to file a card.
        card_scopes: Default::default(),
        chat_drafts: HashMap::new(),
        chat_draft_attachments: HashMap::new(),
        chat_draft_deliveries: HashMap::new(),
        chat_draft_models: HashMap::new(),
        chat_waiting_messages: HashMap::new(),
        chat_update_held: HashMap::new(),
        recovered_chat_prompts: Vec::new(),
        kept_chat_drafts: HashMap::new(),
        returned_chat_queues: Default::default(),
        stopping_chats: Vec::new(),
        device_layouts: Default::default(),
        pending_chat_close_acknowledgements: Default::default(),
        closed_card_devices: Default::default(),
        pending_chat_pane_removals: Default::default(),
        pending_pane_closes: Default::default(),
        releasing_terminals: Vec::new(),
        deferred_pane_removals: Default::default(),
        agent_updates: Default::default(),
        workspace_history: Vec::new(),
        repository_navigation: HashMap::new(),
        // A projection carries no channels, so it has nothing to say about what
        // was shared with which registry.
        workspace_model_identity: None,
        local_only_cards: HashSet::new(),
        history_chat_readers: Default::default(),
        pending_chat_admissions: Default::default(),
        pending_terminal_creations: HashSet::new(),
    }
}

fn insertion_indices(
    visible: &[WorkspaceCard],
    durable: &Cards,
    focused: Option<CardId>,
) -> (usize, usize) {
    let anchor = focused.and_then(|id| {
        let visible_index = visible.iter().position(|card| card.id == id)?;
        let durable_index = durable.iter().position(|card| card.id == id)?;
        Some((visible_index + 1, durable_index + 1))
    });
    anchor.unwrap_or((visible.len(), durable.len()))
}

#[cfg(test)]
thread_local! {
    pub(super) static MOUNTED_ORDER_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Cagents {
    /// The mounted strip orders its channel; unmounted members retain their
    /// saved order until the strip has finished restoring them.
    pub(super) fn active_channel_order(&self) -> Option<(ChannelId, Vec<CardId>)> {
        let id = self.durable.active_channel?;
        let channel = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)?;
        // The workspace's strip orders its slots, not this channel.
        if self.slots_shown() {
            return Some((id, channel.cards.clone()));
        }
        #[cfg(test)]
        MOUNTED_ORDER_ROWS.with(|count| count.set(count.get() + self.workspace.cards().len()));
        let members = channel.cards.iter().copied().collect::<HashSet<_>>();
        let mut order = self
            .workspace
            .order()
            .filter(|card| members.contains(card))
            .collect::<Vec<_>>();
        let mounted = order.iter().copied().collect::<HashSet<_>>();
        order.extend(
            channel
                .cards
                .iter()
                .copied()
                .filter(|card| !mounted.contains(card)),
        );
        Some((id, order))
    }

    /// Merge navigation into the full descriptor; never snapshot the projected
    /// strip over durable cards belonging to a hidden scope.
    ///
    /// Returns whether a channel's panes changed, in membership or order,
    /// which is what a shared view reads of this.
    pub(super) fn snapshot_workspace_scope(&mut self) -> bool {
        if self.active_workspace.is_none() {
            return false;
        }
        // The workspace's strip has its own camera and focus; the channel or
        // worktree under it keeps those it had when the workspace opened.
        let own_strip = !self.slots_shown();
        let focused = self.remembered_focus().filter(|_| own_strip);
        let active_order = self.active_channel_order();
        if !own_strip {
            // Nothing of the strip's camera belongs to the scope.
        } else if let Some(id) = self.durable.active_channel {
            self.channel_offsets
                .insert(id, self.workspace.camera().offset());
        } else if let Some(path) = &self.active_workspace {
            self.worktree_offsets
                .insert(path.clone(), self.workspace.camera().offset());
            if let Some(focused) = focused {
                self.worktree_focus.insert(path.clone(), focused);
            } else {
                self.worktree_focus.remove(path);
            }
        }
        let open = self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
            .map(|card| card.id)
            .collect::<HashSet<_>>();
        let moved = active_order.as_ref().is_some_and(|(id, order)| {
            self.durable
                .channels
                .iter()
                .any(|channel| channel.id == *id && &channel.cards != order)
        }) || self
            .durable
            .channels
            .iter()
            .any(|channel| channel.cards.iter().any(|id| !open.contains(id)));
        let needs_update = moved
            || self.durable.active_worktree != self.active_workspace
            || self.durable.worktree_focus != self.worktree_focus
            || (own_strip
                && self.durable.channels.iter().any(|channel| {
                    Some(channel.id) == self.durable.active_channel && channel.focused != focused
                }));
        if !needs_update {
            return false;
        }
        let durable = Arc::make_mut(&mut self.durable);
        if let Some((id, order)) = active_order
            && let Some(channel) = durable.channels.iter_mut().find(|channel| channel.id == id)
        {
            channel.cards = order;
        }
        if !self.project_devices.is_empty() {
            // A closing pane leaves its channel here, which alone named its
            // device: keep that for what its conversation still gives up.
            let leaving = durable
                .channels
                .iter()
                .flat_map(|channel| {
                    let device = self.project_devices.device(channel.project_id);
                    channel
                        .cards
                        .iter()
                        .filter(|id| !open.contains(id))
                        .map(move |card| (*card, device))
                })
                .collect::<Vec<_>>();
            for (card, device) in leaving {
                super::device_keys::record_closed_card_device(durable, card, device);
            }
        }
        for channel in &mut durable.channels {
            channel.cards.retain(|id| open.contains(id));
            if !channel
                .focused
                .is_some_and(|id| channel.cards.contains(&id))
            {
                channel.focused = channel.cards.first().copied();
            }
        }
        if own_strip
            && let Some(id) = durable.active_channel
            && let Some(channel) = durable.channels.iter_mut().find(|channel| channel.id == id)
        {
            channel.focused = focused.filter(|card| channel.cards.contains(card));
        }
        durable.active_worktree.clone_from(&self.active_workspace);
        durable.worktree_focus.clone_from(&self.worktree_focus);
        moved
    }

    /// Files a pane just opened into the strip this window shows: into the
    /// active channel, or else into the view of the worktree or directory
    /// the window shows.
    ///
    /// In the workspace, the pane joins whatever holds the pane it was
    /// opened from, which is the one it replaces on screen.
    pub(super) fn register_channel_card(&mut self, card: CardId) {
        if self.slots_shown() {
            self.register_slots_card(card);
            return;
        }
        let Some(id) = self.durable.active_channel else {
            if !self.durable.card_scopes.contains_key(&card)
                && let Some(view) = self.active_workspace.clone()
            {
                self.file_in_view(card, view);
            }
            return;
        };
        let durable = Arc::make_mut(&mut self.durable);
        if let Some(channel) = durable.channels.iter_mut().find(|channel| channel.id == id) {
            if !channel.cards.contains(&card) {
                channel.cards.push(card);
            }
            channel.focused = Some(card);
        }
    }

    /// The view a new terminal or conversation at `directory` opens in. A
    /// window showing a channel or a view keeps it, and the pane joins it
    /// beside the one the user opened it from, wherever it works (#6967):
    /// switching to the directory's view would hide the window's other
    /// panes behind a view the sidebar need not list. Workspace home keeps
    /// its panes too, and the new one with them, when no worktree claims
    /// the directory, as home keeps such panes. An empty window, or a pane
    /// that home cannot hold, opens the directory's view.
    pub(super) fn new_pane_view(&mut self, directory: &Path) -> Task<Message> {
        if self.durable.active_channel.is_some()
            || self.active_workspace.is_some()
            || (self.workspace.order().next().is_some()
                && self.worktree_scope_for(directory).is_none())
        {
            Task::none()
        } else {
            self.select_worktree(directory.to_owned(), false)
        }
    }

    /// Files `card`, just opened while the window shows `view`, in that
    /// view. One its directory would place in another view, such as a
    /// terminal started where its opener's shell had moved (#6967), is
    /// filed there explicitly, as is a browser, which has no directory to
    /// place it by; otherwise it would leave the strip it opened in as soon
    /// as the strip is rebuilt. Utility panes follow the user's navigation
    /// between views and belong to none.
    ///
    /// Only the new pane's directory is resolved: the other panes' owners
    /// are unchanged by its arrival.
    fn file_in_view(&mut self, card: CardId, view: PathBuf) {
        let Some(state) = self.card_state(card) else {
            return;
        };
        let directory = match &state.kind {
            CardKind::Browser(_) => None,
            kind if kind.is_utility() => return,
            _ => match card_directory(state) {
                Some(directory) => Some(directory.to_path_buf()),
                None => return,
            },
        };
        let owner = directory.map(|directory| {
            let remote = crate::device::is_remote();
            self.refresh_known_worktree_roots();
            if self
                .known_worktree_roots
                .has_unresolved_roots(&self.worktree_paths, remote)
            {
                self.known_worktree_roots.resolve_new(&self.worktree_paths);
            }
            let resolved = match self
                .known_worktree_roots
                .cached_canonical(&directory, remote)
            {
                Some(cached) => cached,
                None => {
                    let resolved = resolve_local_alias(&directory, remote);
                    self.known_worktree_roots
                        .record_directory_alias(directory.clone(), resolved.clone());
                    resolved
                }
            };
            directory_owner(
                &self.known_worktree_roots,
                &self.worktree_paths,
                &directory,
                resolved,
            )
        });
        if owner.as_ref() != Some(&view) {
            Arc::make_mut(&mut self.durable)
                .card_scopes
                .insert(card, view.clone());
        }
        self.worktree_owners.insert(card, view);
    }

    /// The exact directory a channel enters, where its new panes start, also
    /// used by navigation admission: the channel's checkout while it is still
    /// one of its project's worktrees, and otherwise the project's main
    /// checkout, so a channel whose worktree was removed still opens.
    pub(super) fn channel_directory(&self, id: ChannelId) -> Option<PathBuf> {
        let channel = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)?;
        let project = self.sidebar_model.project(channel.project_id)?;
        Some(
            channel
                .checkout
                .as_deref()
                .filter(|_| !self.checkout_sharing_refused(id))
                .and_then(|checkout| listed_worktree(project, &self.known_worktree_roots, checkout))
                .map_or_else(|| project_main_checkout(project), Path::to_path_buf),
        )
    }

    /// Shows channel `id`, saving the workspace now: callers may have changed
    /// it on the way here.
    pub(super) fn select_channel(&mut self, id: ChannelId) -> Task<Message> {
        self.show_channel(id, DurableChange::Content)
    }

    /// Shows channel `id` when nothing but where this window is changes, as
    /// when the user opens it from the sidebar. The switch is saved with the
    /// next save, or within [`NAVIGATION_SAVE_DELAY`].
    pub(super) fn navigate_to_channel(&mut self, id: ChannelId) -> Task<Message> {
        self.show_channel(id, DurableChange::Navigation)
    }

    pub(super) fn show_channel(&mut self, id: ChannelId, change: DurableChange) -> Task<Message> {
        let Some(path) = self.channel_directory(id) else {
            return Task::none();
        };
        let channel = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
            .expect("the channel directory resolved this same channel");
        if self.durable.active_channel == Some(id)
            && self.active_workspace.as_ref() == Some(&path)
            && !self.slots_shown()
            && self.workspace.order().eq(self
                .durable
                .cards
                .iter()
                .filter(|card| card.existence.is_open() && channel.cards.contains(&card.id))
                .map(|card| card.id))
        {
            // Choosing the channel already open still means going to it: the
            // keyboard returns to its focused pane unless something inside
            // that pane already holds it.
            return match self.workspace.focused() {
                Some(card) if self.card_holds_keyboard(card) => {
                    self.focus_pane_keyboard_after_press(card)
                }
                _ => Task::none(),
            };
        }
        self.materialize_replica_snapshot();
        self.snapshot_workspace_scope();
        let left = self
            .durable
            .active_channel
            .filter(|&previous| previous != id);
        let promoted = if self.durable.active_channel != Some(id) {
            self.discard_unused_default_chats()
        } else {
            false
        };
        Arc::make_mut(&mut self.durable).active_channel = Some(id);
        self.retire_left_channel(left);
        let focused = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
            .and_then(|channel| channel.focused);
        let scoped = scope_descriptor(&self.durable, &path, &[], &self.worktree_owners, focused);
        let offset = self.channel_offsets.get(&id).copied();
        self.read_only_history_workspace = None;
        let scope = self.install_workspace_scope(scoped, path, offset, change);
        if promoted {
            self.persist();
        }
        scope
    }

    /// Resolve filesystem aliases only when changing/restoring scope, never in
    /// the render path or by rewriting a hosted session's durable launch recipe.
    ///
    /// The known roots keep their canonical forms between calls, so this
    /// resolves only the directories of open panes and `selected`, not every
    /// worktree the window has known.
    pub(super) fn refresh_worktree_owners(&mut self, selected: Option<&Path>) -> Option<PathBuf> {
        self.refresh_worktree_owners_matching(selected, false)
    }

    /// A row already named a checkout. Its freshly read form must still
    /// describe that checkout, even if another alias wins root selection.
    pub(super) fn resolve_sidebar_checkout(&mut self, selected: &Path) -> Option<PathBuf> {
        self.refresh_worktree_owners_matching(Some(selected), true)
    }

    /// Resolve the aliases that could supply one registered channel checkout.
    pub(super) fn resolve_channel_checkout_aliases(&mut self, project: ProjectId) {
        if let Some(project) = self.sidebar_model.project(project) {
            self.known_worktree_roots
                .extend_from_paths(project.worktrees.iter().map(|row| row.path.as_path()));
        }
        self.refresh_worktree_paths();
        self.known_worktree_roots.resolve_new(&self.worktree_paths);
    }

    fn refresh_worktree_owners_matching(
        &mut self,
        selected: Option<&Path>,
        exact: bool,
    ) -> Option<PathBuf> {
        self.refresh_known_worktree_roots();
        let remote = crate::device::is_remote();
        if self
            .known_worktree_roots
            .has_unresolved_roots(&self.worktree_paths, remote)
        {
            self.known_worktree_roots.resolve_new(&self.worktree_paths);
        }
        let mut newly_resolved = Vec::<(PathBuf, Option<PathBuf>)>::new();
        let Some(selected) = selected.filter(|_| exact) else {
            let root = self.apply_worktree_owners(selected, |known, path| {
                if let Some(cached) = known.cached_canonical(path, remote) {
                    return cached;
                }
                let resolved = resolve_local_alias(path, remote);
                if !remote {
                    newly_resolved.push((path.to_owned(), resolved.clone()));
                }
                resolved
            });
            for (path, resolved) in newly_resolved {
                self.known_worktree_roots
                    .record_directory_alias(path, resolved);
            }
            self.known_worktree_roots.canonical.synced_owners = Some((
                self.known_worktree_roots.generation(),
                self.worktree_paths.generation(),
            ));
            return root;
        };

        let form = resolve_local_alias(selected, remote);
        if form.as_deref().is_some_and(|form| {
            (form != selected || self.known_worktree_roots.contains(selected))
                && !self.known_worktree_roots.is_alias(form, selected)
        }) {
            return None;
        }
        let root = self.apply_worktree_owners(Some(selected), |known, path| {
            if path == selected {
                form.clone()
            } else if let Some(cached) = known.cached_canonical(path, remote) {
                cached
            } else {
                let resolved = resolve_local_alias(path, remote);
                if !remote {
                    newly_resolved.push((path.to_owned(), resolved.clone()));
                }
                resolved
            }
        })?;
        for (path, resolved) in newly_resolved {
            self.known_worktree_roots
                .record_directory_alias(path, resolved);
        }
        self.known_worktree_roots.canonical.synced_owners = Some((
            self.known_worktree_roots.generation(),
            self.worktree_paths.generation(),
        ));
        if root == selected
            || form.as_deref().is_some_and(|form| {
                form == root.as_path() || self.known_worktree_roots.is_alias(form, &root)
            })
        {
            Some(selected.to_owned())
        } else {
            None
        }
    }

    fn refresh_known_worktree_roots(&mut self) {
        // Deleted worktree rows disappear from navigation, not from ownership.
        // Otherwise a surviving nested session would fall into its parent repo.
        self.known_worktree_roots
            .extend_from_paths(self.sidebar_model.projects.iter().flat_map(|project| {
                project
                    .worktrees
                    .iter()
                    .map(|worktree| worktree.path.as_path())
            }));
        self.known_worktree_roots.extend_from_paths(
            self.sidebar_model
                .projects
                .iter()
                .filter(|project| project.kind == ProjectKind::Folder)
                .map(|project| project.repository.as_path()),
        );
        self.known_worktree_roots
            .extend_from_paths(
                self.durable
                    .cards
                    .iter()
                    .filter_map(|card| match &card.kind {
                        CardKind::Repository(view) => Some(view.worktree.as_path()),
                        _ => None,
                    }),
            );
        self.refresh_worktree_paths();
    }

    fn apply_worktree_owners(
        &mut self,
        selected: Option<&Path>,
        mut alias: impl FnMut(&KnownWorktreeRoots, &Path) -> Option<PathBuf>,
    ) -> Option<PathBuf> {
        let index = &self.worktree_paths;
        let known = &self.known_worktree_roots;
        let mut resolve =
            |directory: &Path| directory_owner(known, index, directory, alias(known, directory));
        let mut directories = HashMap::<&Path, PathBuf>::new();
        let owners = self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
            .filter_map(|card| {
                // An explicit filing outranks directory discovery, including
                // cloned editors whose descriptors point into nested roots.
                if let Some(scope) = self.durable.card_scopes.get(&card.id) {
                    return Some((card.id, scope.clone()));
                }
                let directory = card_directory(card)?;
                let owner = directories
                    .entry(directory)
                    .or_insert_with(|| resolve(directory));
                Some((card.id, owner.clone()))
            })
            .collect();
        if *self.worktree_owners != owners {
            self.worktree_owners = owners.into();
        }
        selected.map(resolve)
    }

    /// Recomputes card ownership purely from cached canonical aliases and
    /// lexical root prefixes, performing zero filesystem calls on the UI thread.
    fn apply_worktree_owners_cached(
        &mut self,
        selected: Option<&Path>,
        remote: bool,
    ) -> Option<PathBuf> {
        self.apply_worktree_owners(selected, |known, path| {
            known.cached_canonical(path, remote).flatten()
        })
    }

    fn has_unresolved_ownership_paths(&self, active: Option<&Path>) -> bool {
        let remote = crate::device::is_remote();
        if self
            .known_worktree_roots
            .has_unresolved_roots(&self.worktree_paths, remote)
        {
            return true;
        }
        if active.is_some_and(|path| {
            self.known_worktree_roots
                .cached_canonical(path, remote)
                .is_none()
        }) {
            return true;
        }
        self.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && !self.durable.card_scopes.contains_key(&card.id)
                && card_directory(card).is_some_and(|directory| {
                    self.known_worktree_roots
                        .cached_canonical(directory, remote)
                        .is_none()
                })
        })
    }

    /// Whether a passive `RepositoryLoaded` needs off-thread alias resolution
    /// for `active` and open cards. Unchanged root sets whose paths are already
    /// cached need neither UI-thread nor worker-thread canonicalize calls.
    pub(super) fn passive_owners_need_resolution(&mut self, active: &Path) -> bool {
        self.refresh_known_worktree_roots();
        if self.channel_ui.pending_worktree_owners.is_some()
            || self.channel_ui.strip_adoption_pending
            || self.has_unresolved_ownership_paths(Some(active))
        {
            return true;
        }
        let generations = (
            self.known_worktree_roots.generation(),
            self.worktree_paths.generation(),
        );
        if self.known_worktree_roots.canonical.synced_owners != Some(generations) {
            return true;
        }
        self.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && !self.durable.card_scopes.contains_key(&card.id)
                && card_directory(card).is_some()
                && !self.worktree_owners.contains_key(&card.id)
        })
    }

    fn passive_ownership_paths(&self, active: Option<&Path>) -> HashSet<PathBuf> {
        let mut paths = active
            .map(Path::to_path_buf)
            .into_iter()
            .collect::<HashSet<_>>();
        paths.extend(
            self.durable
                .cards
                .iter()
                .filter(|card| {
                    card.existence.is_open() && !self.durable.card_scopes.contains_key(&card.id)
                })
                .filter_map(|card| card_directory(card).map(Path::to_path_buf)),
        );
        self.known_worktree_roots
            .add_unresolved_listed_paths(&self.worktree_paths, &mut paths);
        paths
    }

    /// Passive repository reloads keep the current view while reading aliases.
    /// Explicit selection still resolves a scope before placing any new panes.
    pub(super) fn read_passive_owners(
        &mut self,
        project: ProjectId,
        repository_generation: u64,
        active: PathBuf,
    ) -> Task<Message> {
        if crate::device::is_remote() {
            return self.select_worktree(active, false);
        }
        let selection = PassiveOwnerSelection {
            project,
            repository_generation,
            active,
            view_generation: self.workspace_view_generation,
            model: self.workspace_model.identity,
        };
        self.request_passive_owner_read(selection)
    }

    fn request_passive_owner_read(&mut self, selection: PassiveOwnerSelection) -> Task<Message> {
        self.refresh_known_worktree_roots();
        let paths = self.passive_ownership_paths(Some(&selection.active));
        if let Some(pending) = &self.channel_ui.pending_worktree_owners {
            if self.channel_ui.superseded_worktree_owners.is_some()
                || pending.paths.is_subset(&paths)
            {
                self.channel_ui.queued_worktree_owners = Some(selection);
                return Task::none();
            }
            // The old read may be blocked in canonicalize for a path this
            // selection no longer needs. Allow one obsolete read to drain.
            pending.cancellation.cancel();
            self.channel_ui.superseded_worktree_owners = Some(pending.request);
        }
        self.channel_ui.queued_worktree_owners = None;
        self.spawn_passive_owner_read(Some(selection), false, paths)
    }

    fn start_passive_owner_read(
        &mut self,
        selection: Option<PassiveOwnerSelection>,
    ) -> Task<Message> {
        self.refresh_known_worktree_roots();
        let active = selection.as_ref().map(|scope| scope.active.as_path());
        let paths = self.passive_ownership_paths(active);
        self.spawn_passive_owner_read(selection, false, paths)
    }

    fn start_background_owner_read(&mut self) -> Task<Message> {
        if self.channel_ui.pending_worktree_owners.is_some() {
            self.channel_ui.queued_background_worktree_owners = true;
            return Task::none();
        }
        self.channel_ui.queued_background_worktree_owners = false;
        self.refresh_known_worktree_roots();
        let paths = self.passive_ownership_paths(None);
        if paths.is_empty() {
            return Task::none();
        }
        self.spawn_passive_owner_read(None, true, paths)
    }

    fn drain_queued_background_owner_read(&mut self) -> Task<Message> {
        if self.channel_ui.pending_worktree_owners.is_none()
            && std::mem::take(&mut self.channel_ui.queued_background_worktree_owners)
        {
            self.start_background_owner_read()
        } else {
            Task::none()
        }
    }

    fn spawn_passive_owner_read(
        &mut self,
        selection: Option<PassiveOwnerSelection>,
        background_roots: bool,
        paths: HashSet<PathBuf>,
    ) -> Task<Message> {
        let request = crate::revision::next_revision();
        let paths = Arc::new(paths);
        let cancellation = CancellationToken::new();
        self.channel_ui.pending_worktree_owners = Some(PassiveOwnerRead {
            request,
            paths: Arc::clone(&paths),
            cancellation: cancellation.clone(),
        });
        let model = self.workspace_model.identity;
        let repository_load_sequence = self.repository_load_sequence;
        let owners_revision = crate::revision::Revisioned::revision(&self.worktree_owners);
        cosmic::task::future(async move {
            let aliases = tokio::task::spawn_blocking(move || {
                let mut aliases = HashMap::with_capacity(paths.len());
                for path in paths.iter() {
                    if cancellation.is_cancelled() {
                        return None;
                    }
                    aliases.insert(path.clone(), path.canonicalize().ok());
                }
                Some(aliases)
            })
            .await
            .ok()
            .flatten();
            Message::PassiveWorktreeOwners(Box::new(PassiveWorktreeOwners {
                request,
                selection,
                background_roots,
                model,
                repository_load_sequence,
                owners_revision,
                aliases,
            }))
        })
    }

    fn current_passive_selection(&self, scope: &PassiveOwnerSelection) -> Option<u64> {
        if self.workspace_view_generation != scope.view_generation
            || self.workspace_model.identity != scope.model
            || self.durable.active_channel.is_some()
            || self.active_workspace.as_ref() != Some(&scope.active)
            || !self.project_owns_active_scope(scope.project, &scope.active)
            || crate::device::is_remote()
        {
            return None;
        }
        self.repository_generations.get(&scope.project).copied()
    }

    pub(super) fn apply_passive_owners(&mut self, read: PassiveWorktreeOwners) -> Task<Message> {
        if self.channel_ui.superseded_worktree_owners == Some(read.request) {
            self.channel_ui.superseded_worktree_owners = None;
            return if let Some(mut queued) = self.channel_ui.queued_worktree_owners.take()
                && let Some(generation) = self.current_passive_selection(&queued)
            {
                queued.repository_generation = generation;
                self.request_passive_owner_read(queued)
            } else {
                self.drain_queued_background_owner_read()
            };
        }
        if self
            .channel_ui
            .pending_worktree_owners
            .as_ref()
            .is_none_or(|pending| pending.request != read.request)
        {
            return Task::none();
        }
        self.channel_ui.pending_worktree_owners = None;
        // A completed read frees space for the latest queued selection.
        if let Some(mut queued) = self.channel_ui.queued_worktree_owners.take()
            && let Some(generation) = self.current_passive_selection(&queued)
        {
            queued.repository_generation = generation;
            if read.selection.as_ref() != Some(&queued) {
                return self.start_passive_owner_read(Some(queued));
            }
        }
        let selection_requested = read.selection.is_some();
        let selection = read.selection.and_then(|scope| {
            self.current_passive_selection(&scope)
                .map(|generation| (scope, generation))
        });
        if selection.is_none() && !self.channel_ui.strip_adoption_pending && !read.background_roots
        {
            return self.drain_queued_background_owner_read();
        }
        if selection_requested && selection.is_none() {
            // Once the selection is stale, read again for the live strips.
            // A reload may have changed where the same path resolves.
            return self.start_passive_owner_read(None);
        }
        let Some(aliases) = read.aliases else {
            // A failed worker can be retried once for adoption. A failed
            // adoption read leaves the pending work for the next reload.
            return if selection_requested && self.channel_ui.strip_adoption_pending {
                self.start_passive_owner_read(None)
            } else {
                self.drain_queued_background_owner_read()
            };
        };
        if selection.is_none()
            && (read.model != self.workspace_model.identity
                || read.repository_load_sequence != self.repository_load_sequence)
        {
            return if read.background_roots || self.channel_ui.queued_background_worktree_owners {
                self.start_background_owner_read()
            } else {
                self.start_passive_owner_read(None)
            };
        }
        let selected = selection.as_ref().map(|(scope, _)| scope.active.as_path());
        self.refresh_known_worktree_roots();
        if selection
            .as_ref()
            .is_some_and(|(scope, generation)| scope.repository_generation != *generation)
            || read.owners_revision != crate::revision::Revisioned::revision(&self.worktree_owners)
            || self
                .passive_ownership_paths(selected)
                .iter()
                .any(|path| !aliases.contains_key(path))
        {
            return if let Some((mut scope, generation)) = selection {
                scope.repository_generation = generation;
                self.start_passive_owner_read(Some(scope))
            } else if read.background_roots || self.channel_ui.queued_background_worktree_owners {
                self.start_background_owner_read()
            } else {
                self.start_passive_owner_read(None)
            };
        }
        let local_alias = |path: &Path| aliases.get(path).cloned().flatten();
        self.known_worktree_roots
            .resolve_new_with(&self.worktree_paths, false, &local_alias);
        self.known_worktree_roots.record_directory_aliases(&aliases);
        let resolved = self.apply_worktree_owners(selected, |_, path| local_alias(path));
        self.known_worktree_roots.canonical.synced_owners = Some((
            self.known_worktree_roots.generation(),
            self.worktree_paths.generation(),
        ));
        let task = selected
            .zip(resolved)
            .map_or_else(Task::none, |(selected, active)| {
                let protected = active == selected
                    && aliases
                        .get(selected)
                        .and_then(Option::as_deref)
                        .is_some_and(|physical| {
                            self.worktree_protections.protects_path(&active, physical)
                        });
                if self.history_workspace() == Some(selected) && worktree_is_missing(&active) {
                    return self.show_worktree_strip(active, false, DurableChange::Content, true);
                }
                self.show_resolved_worktree(active, false, DurableChange::Content, protected)
                    .1
            });
        self.adopt_strip_cards();
        let followup = if std::mem::take(&mut self.channel_ui.queued_background_worktree_owners)
            && self.has_unresolved_ownership_paths(None)
        {
            self.start_background_owner_read()
        } else {
            Task::none()
        };
        Task::batch([task, followup])
    }

    /// Rebuilds the index of the paths Projects lists, and places each
    /// inspected conversation's Work rows again when it changed, since
    /// which rows there are depends on it.
    fn refresh_worktree_paths(&mut self) {
        let generation = self.worktree_paths.generation();
        let changed = self
            .worktree_paths
            .refresh(&self.known_worktree_roots, &self.sidebar_model.projects);
        self.known_worktree_roots.rebind_listed_roots(&changed);
        if self.worktree_paths.generation() != generation {
            self.place_inspected_work();
        }
    }

    /// Keeps the canonical forms the repository load worker read, after the
    /// sidebar row index has absorbed any row/birth-time replacements, so the
    /// worker's freshly read forms are kept rather than rebound. The paths
    /// become roots only when ownership next admits them, as before the
    /// worker read their forms.
    pub(super) fn seed_loaded_worktree_paths(&mut self, paths: &HashMap<PathBuf, Option<PathBuf>>) {
        if paths.is_empty() {
            return;
        }
        self.refresh_worktree_paths();
        self.known_worktree_roots.seed_loaded_paths(paths);
    }

    /// Refresh which worktree rows hold an open pane after state changes,
    /// never during rendering.
    ///
    /// A pane belongs to the worktree `card_worktree` files it under, the path
    /// attribution agent updates use too, though every card kind counts here
    /// rather than only agents: any open pane is work in front of the user.
    /// Global cards (browsers) and channel cards are
    /// nobody's worktree, so neither counts. A path listed under two projects
    /// marks both rows.
    ///
    /// Structural updates also rebind existing activity and unread ownership.
    /// Root discovery is shared for this pass, and unchanged grid output skips
    /// it entirely.
    pub(super) fn refresh_sidebar_worktree_panes(&mut self) -> Task<Message> {
        // A passive Folder load has no worktree row and need not select its
        // scope. Admit its root before deriving ownership, including cached
        // attention, without requiring a navigation/read acknowledgement.
        // Rebuild owners immediately from cached/lexical paths and resolve any
        // uncached aliases off the UI thread so projection never blocks on disk.
        let mut background_owners = Task::none();
        let new_folder_root = self.sidebar_model.projects.iter().any(|project| {
            project.kind == ProjectKind::Folder
                && !self.known_worktree_roots.contains(&project.repository)
        });
        if new_folder_root {
            #[cfg(test)]
            terminal_output_tests::record_folder_root_refresh();
            self.refresh_known_worktree_roots();
            let remote = crate::device::is_remote();
            let _ = self.apply_worktree_owners_cached(None, remote);
            if !remote && self.has_unresolved_ownership_paths(None) {
                background_owners = self.start_background_owner_read();
            }
        }
        self.refresh_worktree_paths();
        let index = &self.worktree_paths;
        let channeled = channeled_cards(&self.durable);
        // One resolution per pane serves both occupancy and where the pane
        // rows place a pane that has nothing to show.
        let mut occupied = HashSet::new();
        let mut pane_checkouts = BTreeMap::new();
        for card in self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open() && !channeled.contains(&card.id))
        {
            let Some(directory) = self.unchanneled_card_worktree_indexed(card, &index) else {
                continue;
            };
            occupied.insert(directory);
            if matches!(card.kind, CardKind::Terminal(_) | CardKind::Chat(_))
                && let Some(row) = index.first_row(directory)
            {
                pane_checkouts.insert(card.id, row);
            }
        }
        let worktrees = occupied
            .iter()
            .flat_map(|path| index.rows(path))
            .copied()
            .collect();
        // Attention chooses the first matching loaded row, unlike occupancy:
        // the latter deliberately marks every project sharing an exact path.
        // Folder boundaries were admitted above; their keys identify the
        // exact loaded row once the longest-root lookup resolves a directory.
        let attention = self
            .sidebar_state
            .attention_cards()
            .collect::<HashSet<_>>()
            .into_iter()
            .map(|id| {
                let owner = self
                    .card_state(id)
                    .filter(|card| {
                        card.existence.is_open()
                            && matches!(card.kind, CardKind::Terminal(_) | CardKind::Chat(_))
                            && !channeled.contains(&id)
                    })
                    .and_then(|card| self.unchanneled_card_worktree_indexed(card, &index))
                    .and_then(|directory| index.first_row(directory));
                (id, owner)
            })
            .collect::<Vec<_>>();
        self.sidebar_state.set_worktrees_with_panes(worktrees);
        self.sidebar_state.set_pane_checkouts(pane_checkouts);
        for (id, owner) in attention {
            self.sidebar_state.reattribute_card_attention(id, owner);
        }
        self.refresh_attention_projection();
        self.refresh_row_schedules(crate::chat::now_ms().unwrap_or_default());
        background_owners
    }

    /// The worktree `card` belongs to, if it is in no channel. This searches
    /// every channel for the card; a pass over many cards looks them up in
    /// [`channeled_cards`] and calls [`Self::unchanneled_card_worktree_indexed`].
    pub(super) fn card_worktree<'a>(&'a self, card: &'a CardState) -> Option<&'a Path> {
        #[cfg(test)]
        tests::CHANNEL_SEARCHES.set(tests::CHANNEL_SEARCHES.get() + 1);
        if self
            .durable
            .channels
            .iter()
            .any(|channel| channel.cards.contains(&card.id))
        {
            return None;
        }
        self.unchanneled_card_worktree(card)
    }

    /// Where a session pane shown in `channel` works, when that is another
    /// project than the channel's, as "Works in api · main": a pane moved to
    /// another project's channel keeps its checkout (#6630). A checkout no
    /// listed project holds, such as one whose project has since closed, is
    /// named by its path once the channel's project has listed its own rows,
    /// so a list still loading never marks a pane that works at home. `None`
    /// for a pane working in the channel's own project.
    pub(super) fn pane_works_elsewhere(
        &self,
        card: &CardState,
        channel: &crate::model::ProjectChannel,
    ) -> Option<String> {
        let directory = match &card.kind {
            CardKind::Terminal(session) => &session.launch.working_directory,
            CardKind::Chat(session) => &session.launch.recipe.working_directory,
            _ => return None,
        };
        let found = directory.ancestors().find_map(|at| {
            self.worktree_paths
                .first_row(at)
                .map(|(project, row)| (at, project, row))
        });
        let Some((at, project, row)) = found else {
            let home = self.sidebar_model.project(channel.project_id)?;
            let outside = home.unreachable.is_none()
                && !home.worktrees.is_empty()
                && !home
                    .worktrees
                    .iter()
                    .any(|worktree| directory.starts_with(&worktree.path));
            return outside
                .then(|| format!("Works in {}", crate::ui_controls::display_path(directory)));
        };
        // A checkout two projects list is at home in either.
        if project == channel.project_id
            || self
                .worktree_paths
                .rows(at)
                .iter()
                .any(|(listed, _)| *listed == channel.project_id)
        {
            return None;
        }
        let project = self.sidebar_model.project(project)?;
        let place = project
            .worktrees
            .iter()
            .find(|worktree| worktree.id == row)
            .and_then(|worktree| worktree.branch.clone());
        Some(match place {
            Some(branch) => format!("Works in {} · {branch}", project.name),
            None => format!("Works in {}", project.name),
        })
    }

    /// `card_worktree` for a card the caller already knows is in no channel.
    pub(super) fn unchanneled_card_worktree<'a>(&'a self, card: &'a CardState) -> Option<&'a Path> {
        if let Some(scope) = self
            .worktree_owners
            .get(&card.id)
            .or_else(|| self.durable.card_scopes.get(&card.id))
        {
            return Some(scope.as_path());
        }
        let directory = card_directory(card)?;
        Some(
            worktree_root(
                directory,
                self.known_worktree_roots
                    .iter()
                    .map(PathBuf::as_path)
                    .chain(self.sidebar_model.projects.iter().flat_map(|project| {
                        project
                            .worktrees
                            .iter()
                            .map(|worktree| worktree.path.as_path())
                    })),
            )
            .unwrap_or(directory),
        )
    }

    pub(super) fn indexed_worktree_roots(&self) -> WorktreeRoots<'_> {
        WorktreeRoots::new(self.worktree_root_candidates())
    }

    /// The roots `indexed_worktree_roots` indexes, owned, for an index that
    /// must outlive mutable updates of this window.
    pub(super) fn worktree_root_paths(&self) -> Vec<PathBuf> {
        self.worktree_root_candidates()
            .map(Path::to_owned)
            .collect()
    }

    fn worktree_root_candidates(&self) -> impl Iterator<Item = &Path> {
        self.known_worktree_roots
            .iter()
            .map(PathBuf::as_path)
            .chain(self.sidebar_model.projects.iter().flat_map(|project| {
                project
                    .worktrees
                    .iter()
                    .map(|worktree| worktree.path.as_path())
            }))
    }

    pub(super) fn unchanneled_card_worktree_indexed<'a>(
        &'a self,
        card: &'a CardState,
        roots: &impl ResolveRoot<'a>,
    ) -> Option<&'a Path> {
        if let Some(scope) = self
            .worktree_owners
            .get(&card.id)
            .or_else(|| self.durable.card_scopes.get(&card.id))
        {
            return Some(scope);
        }
        let directory = card_directory(card)?;
        Some(roots.resolve(directory).unwrap_or(directory))
    }

    pub(super) fn select_worktree(
        &mut self,
        path: PathBuf,
        create_if_empty: bool,
    ) -> Task<Message> {
        self.select_worktree_checked(path, create_if_empty).1
    }

    /// A synchronous success witness for callers that expose a new draft only
    /// after worktree protection and scope selection succeeded. A no-op selection
    /// is successful; a refused protection is not.
    pub(super) fn select_worktree_checked(
        &mut self,
        path: PathBuf,
        create_if_empty: bool,
    ) -> (bool, Task<Message>) {
        self.show_worktree(path, create_if_empty, DurableChange::Content)
    }

    /// Shows the worktree at `path` when nothing but where this window is
    /// changes, as when the user opens it from the sidebar. The switch is
    /// saved with the next save, or within [`NAVIGATION_SAVE_DELAY`]; a
    /// default pane opened for an empty worktree saves itself.
    pub(super) fn navigate_to_worktree(
        &mut self,
        path: PathBuf,
        create_if_empty: bool,
    ) -> Task<Message> {
        self.navigate_to_worktree_checked(path, create_if_empty).1
    }

    /// The navigation counterpart of [`Self::select_worktree_checked`], keeping
    /// its success witness so callers focus a pane only after scope selection
    /// succeeds.
    pub(super) fn navigate_to_worktree_checked(
        &mut self,
        path: PathBuf,
        create_if_empty: bool,
    ) -> (bool, Task<Message>) {
        self.show_worktree(path, create_if_empty, DurableChange::Navigation)
    }

    /// Whether the legacy strip of the checkout at `root` still holds an open
    /// pane outside every channel. Opening that checkout keeps showing the
    /// strip until such panes are moved into channels, so none of them
    /// becomes unreachable. Utility panes appear in every strip and count for
    /// none. `root` and the panes' owners come from the last
    /// [`Self::refresh_worktree_owners`].
    pub(super) fn legacy_strip_holds_panes(&self, root: &Path) -> bool {
        let channeled = channeled_cards(&self.durable);
        let roots = &self.worktree_paths;
        self.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && !card.kind.is_utility()
                && !channeled.contains(&card.id)
                && self.unchanneled_card_worktree_indexed(card, &roots) == Some(root)
        })
    }

    pub(super) fn show_worktree(
        &mut self,
        path: PathBuf,
        create_if_empty: bool,
        change: DurableChange,
    ) -> (bool, Task<Message>) {
        let path = self
            .refresh_worktree_owners(Some(&path))
            .expect("selected scope");
        self.show_resolved_worktree(path, create_if_empty, change, false)
    }

    pub(super) fn history_workspace(&self) -> Option<&Path> {
        // The workspace's slots are live panes, whatever the scope under it.
        self.read_only_history_workspace.as_deref().filter(|path| {
            !self.slots_shown()
                && self.durable.active_channel.is_none()
                && self.active_workspace.as_deref() == Some(*path)
        })
    }

    pub(super) fn refuse_launch_in_history_workspace(&mut self) -> bool {
        if self.history_workspace().is_none() {
            return false;
        }
        self.status = Some(TransientNotice::warning(
            "Choose an available worktree to start a session.",
        ));
        true
    }

    pub(super) fn missing_history_worktree(&mut self, session: &chat::Session) -> Option<PathBuf> {
        if crate::device::is_remote()
            || session.native_continuity.retains_provider()
            || !session.launch.needs_read_only_history()
        {
            return None;
        }
        let directory = &session.launch.recipe.working_directory;
        self.refresh_worktree_owners(Some(directory))
            .filter(|root| worktree_is_missing(root))
    }

    pub(super) fn show_missing_history_worktree(
        &mut self,
        path: PathBuf,
        change: DurableChange,
    ) -> Task<Message> {
        self.show_worktree_strip(path, false, change, true)
    }

    fn show_resolved_worktree(
        &mut self,
        path: PathBuf,
        create_if_empty: bool,
        change: DurableChange,
        protected: bool,
    ) -> (bool, Task<Message>) {
        if !protected && let Err(error) = self.worktree_protections.protect_next(&path) {
            self.status = Some(TransientNotice::warning(format!(
                "Cannot open this worktree yet: {error}"
            )));
            return (false, Task::none());
        }
        (
            true,
            self.show_worktree_strip(path, create_if_empty, change, false),
        )
    }

    fn show_worktree_strip(
        &mut self,
        path: PathBuf,
        create_if_empty: bool,
        change: DurableChange,
        read_only_history: bool,
    ) -> Task<Message> {
        let allows_card = |card: &CardState| {
            !read_only_history || card.kind.is_utility() || reads_saved_history(card)
        };
        let roots = self
            .known_worktree_roots
            .iter()
            .map(PathBuf::as_path)
            .collect::<Vec<_>>();
        // Each pane is looked up in the channels' members, collected once,
        // and in the root index refreshed with the owners above, rather than
        // searching every channel and every known root for it.
        let channeled = channeled_cards(&self.durable);
        let worktree_roots = &self.worktree_paths;
        let in_selected_worktree = |card: &CardState| {
            !channeled.contains(&card.id)
                && self.unchanneled_card_worktree_indexed(card, &worktree_roots)
                    == Some(path.as_path())
        };
        // Ownership and selected scope were resolved against the same canonical roots.
        let has_terminal = self.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && matches!(&card.kind, CardKind::Terminal(_) | CardKind::Chat(_))
                && in_selected_worktree(card)
        });
        let was_channel = self.durable.active_channel.is_some();
        if self.active_workspace.as_ref() == Some(&path)
            && !was_channel
            && !self.slots_shown()
            && self.history_workspace().is_some() == read_only_history
            && self.workspace.order().eq(self
                .durable
                .cards
                .iter()
                .filter(|card| {
                    allows_card(card)
                        && !channeled.contains(&card.id)
                        && belongs_to_scope(card, &path, &roots, &self.worktree_owners)
                })
                .map(|card| card.id))
        {
            return if create_if_empty && !has_terminal {
                self.ensure_default_pane()
            } else {
                Task::none()
            };
        }
        let promoted = !was_channel
            && self.active_workspace.as_ref().is_some_and(|previous| {
                previous != &path
                    && self.durable.cards.iter().any(|card| {
                        card.existence.is_open()
                            && card_directory(card) == Some(previous.as_path())
                            && in_selected_worktree(card)
                            && allows_card(card)
                    })
            });
        if !was_channel
            && !self.slots_shown()
            && let Some(previous) = &self.active_workspace
        {
            // Repository discovery can promote an unregistered launch directory
            // into its parent root. Carry its camera/focus into that same scope.
            let key = if promoted { &path } else { previous };
            self.worktree_offsets
                .insert(key.clone(), self.workspace.camera().offset());
            if let Some(focused) = self.remembered_focus() {
                self.worktree_focus.insert(key.clone(), focused);
            } else {
                self.worktree_focus.remove(key);
            }
        }
        drop(roots);
        self.materialize_replica_snapshot();
        if was_channel {
            self.snapshot_workspace_scope();
        }
        let promoted_default =
            if !promoted && (was_channel || self.active_workspace.as_ref() != Some(&path)) {
                self.discard_unused_default_chats()
            } else {
                false
            };
        let left = self.durable.active_channel;
        Arc::make_mut(&mut self.durable).active_channel = None;
        self.retire_left_channel(left);
        let roots = self
            .known_worktree_roots
            .iter()
            .map(PathBuf::as_path)
            .collect::<Vec<_>>();
        let mut scoped = scope_descriptor(
            &self.durable,
            &path,
            &roots,
            &self.worktree_owners,
            self.worktree_focus.get(&path).copied(),
        );
        if read_only_history {
            scoped.cards.retain(allows_card);
            scoped.focused = scope_focus(scoped.cards.iter(), scoped.focused);
        }
        self.read_only_history_workspace = read_only_history.then(|| path.clone());
        let has_terminal = scoped
            .cards
            .iter()
            .any(|card| matches!(card.kind, CardKind::Terminal(_) | CardKind::Chat(_)));
        let offset = self.worktree_offsets.get(&path).copied();
        let scope = self.install_workspace_scope(scoped, path.clone(), offset, change);
        let terminal = if create_if_empty && !has_terminal {
            self.ensure_default_pane()
        } else {
            Task::none()
        };
        if promoted_default {
            self.persist();
        }
        Task::batch([scope, terminal])
    }

    fn install_workspace_scope(
        &mut self,
        scoped: WorkspaceState,
        path: PathBuf,
        offset: Option<f32>,
        change: DurableChange,
    ) -> Task<Message> {
        self.active_workspace = Some(path);
        // In the workspace, the scope is where the window returns, and the
        // strip shows the slots, with what the scope was opened for in the
        // focused one.
        if self.slots_ready && self.slots_on() {
            // Set first: the slot an arrival replaces is the marked one.
            self.slots_installed = true;
            // A channel or checkout opened with no open pane leaves the
            // slots as they were, which its opener then says.
            self.slots_arrived_empty = self.slots_arrival == Some(slots::Arrival::ScopeFocus)
                && !scoped
                    .focused
                    .is_some_and(|card| slots::card_is_open(&self.durable, card));
            let strip = self.slots_strip(scoped.focused);
            return self.install_slots_strip(strip, change);
        }
        self.slots_installed = false;
        self.install_strip(Self::rebuild_workspace(&scoped), offset, change)
    }

    /// Replaces the strip with `strip`, scrolled to `offset` or else to its
    /// focused pane, and tells every pane whether it is now on screen.
    pub(super) fn install_strip(
        &mut self,
        strip: Workspace,
        offset: Option<f32>,
        change: DurableChange,
    ) -> Task<Message> {
        let width = self.workspace.viewport_width();
        // Hide before replacing the strip: its former widgets no longer get a
        // chance to send native-surface visibility updates after unmounting.
        // The warm chat budget waits for `apply_viewport` below, once the
        // panes this scope shows are visible again and so not candidates.
        self.apply_workspace_surface_visibility(false);
        self.workspace_view_generation = self.workspace_view_generation.wrapping_add(1);
        // Iced inherits old anonymous IDs during diff. A named generation ID
        // forces a new scroll state so operations address this worktree's strip.
        self.workspace_scroll_id = widget::Id::new(format!(
            "workspace-strip-{}",
            self.workspace_view_generation
        ));
        self.workspace = strip;
        self.workspace.resize_viewport(width);
        self.rehide_closing_panes();
        // Focus selects the initial position only on the first visit. Returning
        // to a strip restores its actual offset, even if focus is offscreen.
        let offset = offset.unwrap_or_else(|| self.workspace.camera().target());
        self.workspace.native_scroll(offset, width);
        // The cards this strip shows, and those the strip being left showed.
        // Every surface was just hidden, so a card on screen both before and
        // after is told again to show itself. Every other card stays where
        // it was, offscreen.
        let transitions = self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
            .filter_map(|card| {
                let from = match self.exposure(card.id) {
                    Exposure::Visible => VisibilityClass::Visible,
                    Exposure::Prefetch => VisibilityClass::Overscan,
                    Exposure::Offscreen => VisibilityClass::Offscreen,
                };
                let to = self
                    .workspace
                    .visibility(card.id)
                    .unwrap_or(VisibilityClass::Offscreen);
                (from != to || to != VisibilityClass::Offscreen).then_some(VisibilityTransition {
                    id: card.id,
                    from,
                    to,
                })
            })
            .collect();
        let viewport = self.apply_viewport(
            ViewportUpdate {
                offset_changed: true,
                transitions,
            },
            true,
            change,
        );
        // The strip being left keeps its visuals for the usual grace, so
        // coming straight back finds its panes as they were instead of
        // restoring every one of them. The panes now on screen get their
        // slots regardless: a visible card takes one from the hidden card
        // seen longest ago when the budget is full.
        let residency = self.lifecycle_sweep();
        let source_control = self.rebind_source_control();
        // Closed panes whose conversation stopped while this strip was not
        // shown go now that it is.
        let returns_to_remove = self.remove_returned_chats();
        Task::batch([viewport, residency, source_control, returns_to_remove])
    }

    /// Where a new terminal or conversation opens: the focused terminal's
    /// directory, then the channel's or worktree's, then the focused pane's.
    /// Each is saved or reported data, so a device window uses them as they
    /// are; it falls back to the device's home.
    pub(super) fn terminal_directory(&self) -> Option<PathBuf> {
        self.scoped_directory()
            .or_else(|| crate::device::home().cloned())
    }

    fn scoped_directory(&self) -> Option<PathBuf> {
        // In the workspace, the marked slot's pane stands for the scope: a
        // new pane joins its channel, or its worktree, not the place the
        // window returns to.
        let slots = self.slots_shown();
        let focused = if slots {
            self.slots_target()
        } else {
            self.workspace.focused()
        };
        if let Some(path) = focused.and_then(|card| self.terminal_working_directories.get(&card)) {
            return Some(path.clone());
        }
        // A channel's directory rather than the strip it installed: the
        // channel's checkout may have been listed, or removed, since.
        let channel = if slots {
            focused.and_then(|card| {
                channels_holding(&self.durable.channels, card)
                    .next()
                    .map(|channel| channel.id)
            })
        } else {
            self.durable.active_channel
        };
        if let Some(path) = channel
            .and_then(|channel| self.channel_directory(channel))
            .or_else(|| self.active_workspace.clone().filter(|_| !slots))
        {
            return Some(path);
        }
        let card = focused.and_then(|id| self.card_state(id))?;
        let directory = card_directory(card)?;
        Some(
            worktree_root(
                directory,
                self.sidebar_model
                    .projects
                    .iter()
                    .flat_map(|project| &project.worktrees)
                    .map(|worktree| worktree.path.as_path()),
            )
            .unwrap_or(directory)
            .to_path_buf(),
        )
    }

    /// Restore a store saved before windows kept their own view, as tests
    /// and workloads that seed only the durable state do.
    #[cfg(test)]
    pub(super) fn restore_worktree_scope(&mut self) -> Task<Message> {
        self.restore_workspace_scope(false, None)
    }

    /// The checkout a window saved on `removed` falls back to: one in the
    /// project its record names, otherwise in the nearest project that
    /// contains it. An unrelated project's worktree is never a substitute.
    fn surviving_project_scope(
        &self,
        removed: &Path,
        recorded: Option<ProjectId>,
    ) -> Option<PathBuf> {
        let available = |path: &Path| path != removed && worktree_directory_available(path);
        let checkout = |project: &SidebarProject| {
            project
                .worktrees
                .iter()
                .filter(|worktree| available(&worktree.path))
                .min_by_key(|worktree| !project.is_primary_worktree(&worktree.path))
                .map(|worktree| worktree.path.clone())
                .or_else(|| {
                    (project.kind == ProjectKind::Folder && available(&project.repository))
                        .then(|| project.repository.clone())
                })
        };
        // A worktree directory may live outside its repository, where only
        // the record ties it to the project.
        if let Some(target) = recorded
            .and_then(|id| self.sidebar_model.project(id))
            .and_then(checkout)
        {
            return Some(target);
        }
        self.sidebar_model
            .projects
            .iter()
            .filter_map(|project| {
                let root = crate::workspace_model::primary_checkout(&project.repository);
                if !removed.starts_with(root)
                    && !project
                        .worktrees
                        .iter()
                        .any(|worktree| worktree.path == removed)
                {
                    return None;
                }
                Some((root.components().count(), checkout(project)?))
            })
            .max_by_key(|(depth, _)| *depth)
            .map(|(_, target)| target)
    }

    /// Must run before initialize_runtimes so hidden restored terminals are
    /// admitted as offscreen, not with another worktree's persisted exposure.
    ///
    /// `has_saved_view` says the store came from a build that records the
    /// window's scope, so no saved scope means the window was on home.
    pub(super) fn restore_workspace_scope(
        &mut self,
        has_saved_view: bool,
        scope_project: Option<ProjectId>,
    ) -> Task<Message> {
        Arc::make_mut(&mut self.durable).normalize_channels();
        // At startup these roots come from every catalog record, including
        // retired ones. Check that evidence before directory-bearing panes add
        // inferred roots: a live unregistered launch directory remains valid.
        let removed_scope = self.durable.active_worktree.clone().filter(|scope| {
            let catalogued = self.known_worktree_roots.contains(scope);
            (!worktree_directory_available(scope) && (has_saved_view || catalogued))
                || (catalogued && self.sidebar_model.worktree_at(scope).is_none())
        });
        if let Some(scope) = &removed_scope {
            // Retained panes keep their former boundary instead of falling
            // into the surviving parent project's strip.
            self.known_worktree_roots.insert(scope.clone());
        }
        self.refresh_worktree_owners(None);
        self.worktree_focus.clone_from(&self.durable.worktree_focus);
        if let Some(id) = self.durable.active_channel {
            if self
                .durable
                .channels
                .iter()
                .find(|channel| channel.id == id)
                .is_some_and(|channel| self.sidebar_model.project(channel.project_id).is_some())
            {
                return self.select_channel(id);
            }
            Arc::make_mut(&mut self.durable).active_channel = None;
        }
        if let Some(scope) = self.durable.active_worktree.clone() {
            if removed_scope.is_none() {
                return self.select_worktree(scope, false);
            }
            if !crate::device::is_remote() && worktree_is_missing(&scope) && {
                let channeled = channeled_cards(&self.durable);
                self.durable.cards.iter().any(|card| {
                    card.existence.is_open()
                        && !channeled.contains(&card.id)
                        && self.card_worktree(card) == Some(scope.as_path())
                        && reads_saved_history(card)
                })
            } {
                return self.show_missing_history_worktree(scope, DurableChange::Navigation);
            }
            Arc::make_mut(&mut self.durable).active_worktree = None;
            if let Some(fallback) = self.surviving_project_scope(&scope, scope_project) {
                return self.select_worktree(fallback, false);
            }
        }
        let focused = self.durable.focused.and_then(|id| {
            self.durable
                .cards
                .iter()
                .find(|card| card.id == id && card.existence.is_open())
        });
        // A saved window view comes from a build that records active scopes:
        // their absence means home. Only older stores without a view need to
        // infer a scope from their focused pane's directory.
        let Some(owner) = focused.filter(|card| {
            !has_saved_view && removed_scope.is_none() && self.card_worktree(card).is_some()
        }) else {
            return self.restore_home(focused.is_some(), removed_scope.is_some());
        };
        let root = self
            .card_worktree(owner)
            .expect("selected card has a directory")
            .to_path_buf();
        // A global browser may retain focus in the restored scope, but never
        // becomes an ownership source for that scope.
        self.worktree_focus
            .insert(root.clone(), focused.map_or(owner.id, |card| card.id));
        self.select_worktree(root, false)
    }

    /// Shared panes are retained in every window's store even when the window
    /// has never entered their workspace. No selected scope and no focused
    /// pane is Workspace home, not a request to open the first retained
    /// terminal. Home may also hold global utilities or adopted terminals
    /// outside any known worktree; those stay only when this window had a
    /// pane focused.
    pub(super) fn restore_home(&mut self, had_focus: bool, scope_removed: bool) -> Task<Message> {
        let mut home = self.durable.as_ref().clone();
        home.cards.retain(|card| {
            had_focus
                && card.existence.is_open()
                && !self.durable.card_scopes.contains_key(&card.id)
                && card_directory(card)
                    .is_none_or(|directory| self.worktree_scope_for(directory).is_none())
                && !self
                    .durable
                    .channels
                    .iter()
                    .any(|channel| channel.cards.contains(&card.id))
        });
        // Home is where the window returns; the workspace, if it shows,
        // stays.
        let slots = if self.slots_ready && self.slots_on() {
            self.install_slots()
        } else {
            self.slots_installed = false;
            let width = self.workspace.viewport_width();
            self.workspace = Self::rebuild_workspace(&home);
            self.workspace.resize_viewport(width);
            self.rehide_closing_panes();
            Task::none()
        };
        if scope_removed {
            Arc::make_mut(&mut self.durable).focused = self.workspace.focused();
            self.persist();
        }
        let returns_to_remove = self.remove_returned_chats();
        Task::batch([slots, returns_to_remove, self.rebind_source_control()])
    }

    /// Where a new pane goes in the strip and in the saved cards: directly
    /// after the pane last clicked, typed in or focused by a command, or at
    /// the end when the strip has no such pane.
    ///
    /// A pane opened from another pane (a Source control row, a link, a
    /// pull request) opens beside it, since a press anywhere in a pane
    /// chooses it before its controls act. One opened from the sidebar or a
    /// menu opens beside the pane the person was working in, not one the
    /// pointer crossed on its way there; see [`Self::placement_anchor`].
    pub(super) fn pane_insertion_indices(&self) -> (usize, usize) {
        insertion_indices(
            self.workspace.cards(),
            &self.durable.cards,
            self.placement_anchor(),
        )
    }

    /// Where a pane opened from `opener` goes: directly after it, or as
    /// [`Self::pane_insertion_indices`] places it when `opener` is not in
    /// the strip.
    pub(super) fn pane_insertion_indices_after(&self, opener: CardId) -> (usize, usize) {
        if self.workspace.card(opener).is_some() {
            insertion_indices(self.workspace.cards(), &self.durable.cards, Some(opener))
        } else {
            self.pane_insertion_indices()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BrowserId, BrowserRestoreFidelity, ProjectChannel};
    use crate::repository::WorktreeCreationOutcome;

    /// A submodule keeps its Git directory inside the superproject's, which
    /// is never where its panes should start: its main checkout is the row
    /// `git worktree list` names first. A Git directory named `.git` still
    /// finds its checkout beside it, wherever that row is listed.
    #[test]
    fn a_main_checkout_is_never_a_git_directory_kept_elsewhere() {
        let row = |path: &str| SidebarWorktree::from_durable(WorktreeId::new(), path.into(), None);
        let project = |repository: &str, rows: Vec<SidebarWorktree>| {
            SidebarProject::new(
                ProjectId::new(),
                RepositoryId::new(),
                "repo".into(),
                repository.into(),
                rows,
                Vec::new(),
            )
        };
        let submodule = project(
            "/super/.git/modules/sub",
            vec![row("/super/sub"), row("/super/sub-feature")],
        );
        assert_eq!(project_main_checkout(&submodule), Path::new("/super/sub"));
        let ordinary = project("/repo/.git", vec![row("/repo-feature"), row("/repo")]);
        assert_eq!(project_main_checkout(&ordinary), Path::new("/repo"));
    }

    thread_local! {
        /// How many cards this thread has searched every channel for.
        pub(super) static CHANNEL_SEARCHES: std::cell::Cell<usize> =
            const { std::cell::Cell::new(0) };
    }

    /// Showing a worktree asks of every pane whether it is in a channel and
    /// which worktree it belongs to. It answers from one set of channel
    /// members and one root index, never by searching every channel for
    /// each pane, which made a switch cost panes times channel members.
    #[test]
    fn showing_a_worktree_never_searches_the_channels_for_each_pane() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/repo", "/repo/worktree"]);
        let project_id = app.sidebar_model.projects[0].id;
        let mut cards = Vec::new();
        for index in 0..48 {
            cards.push(terminal(if index % 2 == 0 {
                "/repo"
            } else {
                "/repo/worktree"
            }));
        }
        let channels = cards
            .chunks(8)
            .take(3)
            .map(|chunk| ProjectChannel {
                title_source: Default::default(),
                id: ChannelId::new(),
                project_id,
                title: "Channel".into(),
                ordinal: 0,
                shared: false,
                cards: chunk[..4].iter().map(|card| card.id).collect(),
                focused: None,
                checkout: None,
            })
            .collect::<Vec<_>>();
        let card_count = cards.len();
        app.durable = Arc::new(WorkspaceState {
            cards: cards.into(),
            active_worktree: Some("/repo".into()),
            channels,
            ..WorkspaceState::default()
        });
        let _ = app.restore_worktree_scope();

        CHANNEL_SEARCHES.set(0);
        // Each worktree has a terminal of its own, so none gains a default
        // pane: entering one, and showing the one already shown.
        let (shown, _) = app.select_worktree_checked("/repo/worktree".into(), true);
        assert!(shown);
        let (shown, _) = app.select_worktree_checked("/repo/worktree".into(), true);
        assert!(shown);
        let (shown, _) = app.navigate_to_worktree_checked("/repo".into(), true);
        assert!(shown);
        assert_eq!(CHANNEL_SEARCHES.get(), 0);
        assert_eq!(app.durable.cards.len(), card_count);
        assert_eq!(app.active_workspace.as_deref(), Some(Path::new("/repo")));
        // Of the twenty-four terminals in /repo, the channels hold six.
        assert_eq!(app.workspace.order().count(), 18);
    }

    #[test]
    fn selected_worktrees_and_channels_never_mix_unrelated_panes() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/repo", "/repo/worktree"]);
        let project = terminal("/repo");
        let worktree = terminal("/repo/worktree");
        let home = terminal("/home/user");
        let loose = terminal("/tmp");
        let companion = terminal("/tmp");
        let channeled = terminal("/home/user");
        let channel = ChannelId::new();
        app.durable = Arc::new(WorkspaceState {
            cards: vec![
                project.clone(),
                worktree.clone(),
                home.clone(),
                loose.clone(),
                companion.clone(),
                channeled.clone(),
            ]
            .into(),
            active_worktree: Some("/repo".into()),
            channels: vec![ProjectChannel {
                title_source: Default::default(),
                id: channel,
                project_id: app.sidebar_model.projects[0].id,
                title: "Channel".into(),
                ordinal: 0,
                shared: false,
                cards: vec![channeled.id],
                focused: Some(channeled.id),
                checkout: None,
            }],
            ..WorkspaceState::default()
        });
        let _ = app.restore_worktree_scope();
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![project.id]);
        let _ = app.select_worktree("/repo/worktree".into(), false);
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![worktree.id]);
        let _ = app.select_channel(channel);
        assert_eq!(
            app.workspace.order().collect::<Vec<_>>(),
            vec![channeled.id]
        );
        let _ = app.select_worktree("/tmp".into(), false);
        assert_eq!(app.durable.active_channel, None);
        assert_eq!(
            app.workspace.order().collect::<Vec<_>>(),
            vec![loose.id, companion.id]
        );
        assert_eq!(
            app.terminal_directory(),
            Some(PathBuf::from("/tmp").canonicalize().unwrap())
        );
        let _ = app.select_worktree("/home/user".into(), false);
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![home.id]);
        let _ = app.select_worktree("/repo".into(), false);
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![project.id]);
        assert_eq!(app.durable.cards.len(), 6);
    }
    #[test]
    fn same_directory_channels_restore_focus_without_entering_main_panes() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/repo"]);
        app.sidebar_model.projects[0].repository = "/repo/.git".into();
        let project_id = app.sidebar_model.projects[0].id;
        let main = terminal("/repo");
        let first = terminal("/repo");
        let focused = terminal("/repo");
        let second = terminal("/repo");
        let a = ChannelId::new();
        let b = ChannelId::new();
        app.durable = Arc::new(WorkspaceState {
            cards: vec![main.clone(), first.clone(), focused.clone(), second.clone()].into(),
            focused: Some(focused.id),
            active_worktree: Some("/repo".into()),
            active_channel: Some(a),
            channels: vec![
                ProjectChannel {
                    title_source: Default::default(),
                    id: a,
                    project_id,
                    title: "A".into(),
                    ordinal: 0,
                    shared: false,
                    cards: vec![first.id, focused.id],
                    focused: Some(focused.id),
                    checkout: None,
                },
                ProjectChannel {
                    title_source: Default::default(),
                    id: b,
                    project_id,
                    title: "B".into(),
                    ordinal: 0,
                    shared: false,
                    cards: vec![second.id],
                    focused: Some(second.id),
                    checkout: None,
                },
            ],
            ..WorkspaceState::default()
        });
        let _ = app.restore_worktree_scope();
        assert_eq!(
            app.workspace.order().collect::<Vec<_>>(),
            vec![first.id, focused.id]
        );
        assert_eq!(app.workspace.focused(), Some(focused.id));
        assert_eq!(app.terminal_directory(), Some(PathBuf::from("/repo")));
        let _ = app.select_worktree("/repo".into(), false);
        assert_eq!(app.durable.active_channel, None);
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![main.id]);
        let _ = app.select_channel(b);
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![second.id]);
        let _ = app.select_channel(a);
        assert_eq!(
            app.workspace.order().collect::<Vec<_>>(),
            vec![first.id, focused.id]
        );
        assert_eq!(app.workspace.focused(), Some(focused.id));
        assert_eq!(
            app.durable
                .cards
                .iter()
                .map(|card| card.id)
                .collect::<Vec<_>>(),
            vec![main.id, first.id, focused.id, second.id]
        );
    }

    /// With focus following the mouse, the pointer crosses other panes on its
    /// way to the sidebar. Coming back to the channel, then or after a
    /// restart, lands on the pane last chosen there, not the last crossed.
    #[test]
    fn returning_to_a_channel_lands_on_its_chosen_pane_not_the_last_hovered() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.settings.focus_follows_mouse = true;
        register_worktrees(&mut app, &["/repo"]);
        let project_id = app.sidebar_model.projects[0].id;
        let [left, chosen, crossed, other] = std::array::from_fn(|_| terminal("/repo"));
        let (a, b) = (ChannelId::new(), ChannelId::new());
        let channel = |id, title: &str, cards: Vec<CardId>| ProjectChannel {
            title_source: Default::default(),
            id,
            project_id,
            title: title.into(),
            ordinal: 0,
            shared: false,
            focused: cards.first().copied(),
            cards,
            checkout: None,
        };
        app.durable = Arc::new(WorkspaceState {
            cards: vec![left.clone(), chosen.clone(), crossed.clone(), other.clone()].into(),
            active_channel: Some(a),
            channels: vec![
                channel(a, "A", vec![left.id, chosen.id, crossed.id]),
                channel(b, "B", vec![other.id]),
            ],
            ..WorkspaceState::default()
        });
        // The first two panes show, the second only in part.
        app.workspace.resize_viewport(1_000.0);
        let _ = app.restore_worktree_scope();
        assert_eq!(app.workspace.focused(), Some(left.id));
        let viewport = |app: &mut Cagents, event| {
            drop(app.update(Message::Viewport {
                generation: app.workspace_view_generation,
                event,
            }));
        };
        viewport(
            &mut app,
            WorkspaceViewportEvent::PointerFocused {
                card: chosen.id,
                primary: true,
            },
        );
        assert_eq!(app.workspace.focused(), Some(chosen.id));
        // On the way to the sidebar the pointer crosses a pane, which takes
        // the focus without being chosen.
        viewport(&mut app, WorkspaceViewportEvent::PointerEntered(crossed.id));
        assert_eq!(app.workspace.focused(), Some(crossed.id));

        // Choosing the channel already open goes back to the chosen pane.
        let _ = app.handle_channel_ui(channel_ui::Action::Open(a));
        assert_eq!(app.workspace.focused(), Some(chosen.id));

        viewport(&mut app, WorkspaceViewportEvent::PointerEntered(crossed.id));
        assert_eq!(app.workspace.focused(), Some(crossed.id));
        let _ = app.handle_channel_ui(channel_ui::Action::Open(b));
        assert_eq!(app.workspace.focused(), Some(other.id));
        let _ = app.handle_channel_ui(channel_ui::Action::Open(a));
        assert_eq!(app.workspace.focused(), Some(chosen.id));

        // The memory is saved with the window and survives a restart, even
        // when the channel was left showing a pane the pointer only crossed.
        viewport(&mut app, WorkspaceViewportEvent::PointerEntered(crossed.id));
        assert_eq!(app.workspace.focused(), Some(crossed.id));
        app.snapshot_workspace_scope();
        let saved = serde_json::to_string(&*app.durable).unwrap();
        let mut restarted = super::super::tests::context_inspector_test_app(false);
        restarted.sidebar_model = app.sidebar_model.clone();
        restarted.durable = Arc::new(serde_json::from_str(&saved).unwrap());
        let _ = restarted.restore_worktree_scope();
        assert_eq!(restarted.durable.active_channel, Some(a));
        assert_eq!(restarted.workspace.focused(), Some(chosen.id));

        // A chosen pane scrolled out of sight gives way to the focused one,
        // which the strip's restored scroll position shows.
        viewport(
            &mut app,
            WorkspaceViewportEvent::PointerFocused {
                card: left.id,
                primary: true,
            },
        );
        viewport(&mut app, WorkspaceViewportEvent::PointerEntered(chosen.id));
        assert_eq!(app.remembered_focus(), Some(left.id));
        let _ = app.workspace.native_scroll(800.0, 1_000.0);
        assert_eq!(app.remembered_focus(), Some(chosen.id));
        // So does one that is closing.
        let _ = app.workspace.native_scroll(0.0, 1_000.0);
        assert_eq!(app.remembered_focus(), Some(left.id));
        Arc::make_mut(&mut app.durable).cards[0].existence = Existence::Closing {
            operation_id: crate::model::OperationId::new(),
        };
        assert_eq!(app.remembered_focus(), Some(chosen.id));
    }

    /// A pane the pointer stops on to read is remembered as one chosen is,
    /// while one it only crosses on the way out is not. Workspace home keeps
    /// no channel or worktree record, so the window's saved focus is what it
    /// comes back to after a restart, and that follows the same rule.
    #[test]
    fn home_and_rested_panes_are_remembered_and_crossed_panes_are_not() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.settings.focus_follows_mouse = true;
        let [chosen, read, crossed, parked] = std::array::from_fn(|_| terminal("/scratch"));
        app.durable = Arc::new(WorkspaceState {
            cards: vec![
                chosen.clone(),
                read.clone(),
                crossed.clone(),
                parked.clone(),
            ]
            .into(),
            focused: Some(chosen.id),
            ..WorkspaceState::default()
        });
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        // The first two panes show, the second only in part.
        app.workspace.resize_viewport(1_000.0);
        assert_eq!(app.active_workspace, None);
        let viewport = |app: &mut Cagents, event| {
            drop(app.update(Message::Viewport {
                generation: app.workspace_view_generation,
                event,
            }));
        };
        viewport(
            &mut app,
            WorkspaceViewportEvent::PointerFocused {
                card: chosen.id,
                primary: true,
            },
        );
        viewport(&mut app, WorkspaceViewportEvent::PointerEntered(crossed.id));
        assert_eq!(app.workspace.focused(), Some(crossed.id));
        assert_eq!(app.durable.focused, Some(crossed.id));
        let saved = app.persistent_workspace();
        assert_eq!(saved.focused, Some(chosen.id));

        let saved = serde_json::to_string(&*saved).unwrap();
        let mut restarted = super::super::tests::context_inspector_test_app(false);
        restarted.durable = Arc::new(serde_json::from_str(&saved).unwrap());
        let _ = restarted.restore_workspace_scope(true, None);
        assert_eq!(restarted.active_workspace, None);
        assert_eq!(restarted.workspace.focused(), Some(chosen.id));

        // Passing over a pane does not make it the one to come back to;
        // stopping on it does.
        viewport(&mut app, WorkspaceViewportEvent::PointerEntered(read.id));
        assert_eq!(app.remembered_focus(), Some(chosen.id));
        assert_eq!(app.rest_wanted(), Some(read.id));
        viewport(&mut app, WorkspaceViewportEvent::PointerRested(read.id));
        assert_eq!(app.remembered_focus(), Some(read.id));
        assert_eq!(app.rest_wanted(), None, "a pane is rested on once");
        // Nor does a rest reported for a pane the pointer has since left.
        viewport(&mut app, WorkspaceViewportEvent::PointerEntered(crossed.id));
        viewport(&mut app, WorkspaceViewportEvent::PointerRested(read.id));
        assert_eq!(app.workspace.focused(), Some(crossed.id));
        assert_eq!(app.remembered_focus(), Some(read.id));
        assert_eq!(app.persistent_workspace().focused, Some(read.id));
        // A rest remembers the pane without choosing it: news there stays
        // unread, and new panes still open beside the pane last clicked.
        assert_eq!(app.placement_anchor(), Some(chosen.id));

        // Parking the pointer on a pane while typing elsewhere, such as in
        // sidebar search, is not stopping there to read it.
        viewport(&mut app, WorkspaceViewportEvent::PointerEntered(parked.id));
        drop(app.update(Message::HoverKeyboardHeldOutside(parked.id)));
        assert_eq!(app.rest_wanted(), None);
        viewport(&mut app, WorkspaceViewportEvent::PointerRested(parked.id));
        assert_eq!(app.workspace.focused(), Some(parked.id));
        assert_eq!(app.remembered_focus(), Some(read.id));
    }

    #[test]
    fn closing_last_channel_card_keeps_empty_scope_available_for_new_cards() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/repo"]);
        let project_id = app.sidebar_model.projects[0].id;
        let id = ChannelId::new();
        let closed = terminal("/repo");
        let main = terminal("/repo");
        app.durable = Arc::new(WorkspaceState {
            cards: vec![main.clone(), closed.clone()].into(),
            channels: vec![ProjectChannel {
                title_source: Default::default(),
                id,
                project_id,
                title: "Channel".into(),
                ordinal: 0,
                shared: false,
                cards: vec![closed.id],
                focused: Some(closed.id),
                checkout: None,
            }],
            ..WorkspaceState::default()
        });
        let _ = app.select_channel(id);
        Arc::make_mut(&mut app.durable).cards[1].existence = Existence::Closing {
            operation_id: crate::model::OperationId::new(),
        };
        let _ = app.select_channel(id);
        app.snapshot_workspace_scope();
        assert_eq!(app.durable.active_channel, Some(id));
        assert_eq!(
            app.workspace.order().collect::<Vec<_>>(),
            Vec::<CardId>::new()
        );
        assert_eq!(app.durable.channels[0].focused, None);
        assert!(app.durable.channels[0].cards.is_empty());
        let replacement = terminal("/repo");
        Arc::make_mut(&mut app.durable)
            .cards
            .push(replacement.clone());
        app.register_channel_card(replacement.id);
        let _ = app.select_worktree("/repo".into(), false);
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![main.id]);
        let _ = app.select_channel(id);
        assert_eq!(
            app.workspace.order().collect::<Vec<_>>(),
            vec![replacement.id]
        );
        assert_eq!(app.workspace.focused(), Some(replacement.id));
    }

    fn repository(path: &str) -> CardState {
        CardState {
            id: CardId::new(),
            generation: 0,
            title: path.into(),
            width_fraction: 0.7,
            existence: Existence::Open,
            kind: CardKind::Repository(RepositoryView {
                selected_file: None,
                project: ProjectId::new(),
                repository: path.into(),
                worktree: path.into(),
            }),
        }
    }

    fn terminal(path: &str) -> CardState {
        let mut card = repository(path);
        let launch = LaunchRecipe {
            unset_environment: Default::default(),
            program: "/bin/sh".into(),
            arguments: Vec::new(),
            working_directory: path.into(),
            environment: Default::default(),
        };
        card.kind = CardKind::Terminal(TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: launch.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: launch,
                last_exit: None,
            },
        });
        card
    }

    /// The sidebar mutes a worktree row exactly while nothing is open there,
    /// so the derivation has to follow panes as they open and close, count a
    /// pane launched deeper inside the worktree, and leave channel cards to
    /// nobody's worktree.
    #[test]
    fn worktree_rows_know_whether_they_hold_an_open_pane() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/repo", "/repo/worktree", "/repo/idle"]);
        let project_id = app.sidebar_model.projects[0].id;
        let row = |app: &Cagents, path: &str| {
            app.sidebar_model.projects[0]
                .worktrees
                .iter()
                .find(|worktree| worktree.path == Path::new(path))
                .expect("registered worktree")
                .id
        };
        let has_panes = |app: &Cagents, path: &str| {
            app.sidebar_state
                .worktree_has_panes(project_id, row(app, path))
        };
        let root = repository("/repo");
        let nested = terminal("/repo/worktree/src");
        let channeled = terminal("/repo/idle");
        app.durable = Arc::new(WorkspaceState {
            cards: vec![root.clone(), nested.clone(), channeled.clone()].into(),
            channels: vec![ProjectChannel {
                title_source: Default::default(),
                id: ChannelId::new(),
                project_id,
                title: "Channel".into(),
                ordinal: 0,
                shared: false,
                cards: vec![channeled.id],
                focused: Some(channeled.id),
                checkout: None,
            }],
            ..WorkspaceState::default()
        });

        drop(app.refresh_sidebar_worktree_panes());
        assert!(has_panes(&app, "/repo"));
        assert!(has_panes(&app, "/repo/worktree"), "a nested launch counts");
        assert!(
            !has_panes(&app, "/repo/idle"),
            "a channel's card belongs to no worktree"
        );

        let durable = Arc::make_mut(&mut app.durable);
        durable.cards[1].existence = super::super::project_ui::removed_existence("closed");
        durable.cards[0].existence = Existence::Closing {
            operation_id: crate::model::OperationId::new(),
        };
        drop(app.refresh_sidebar_worktree_panes());
        assert!(!has_panes(&app, "/repo"), "a closing pane is already gone");
        assert!(!has_panes(&app, "/repo/worktree"));

        Arc::make_mut(&mut app.durable)
            .cards
            .push(terminal("/repo/idle"));
        drop(app.refresh_sidebar_worktree_panes());
        assert!(has_panes(&app, "/repo/idle"), "a newly opened pane counts");
    }

    /// The derivation is only as live as the update that runs it: closing a
    /// pane through the ordinary message path has to mute its row.
    #[test]
    fn closing_the_last_pane_through_update_mutes_its_worktree() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/repo"]);
        let project_id = app.sidebar_model.projects[0].id;
        let worktree = app.sidebar_model.projects[0].worktrees[0].id;
        let shell = terminal("/repo");
        let id = shell.id;
        app.durable = Arc::new(WorkspaceState {
            cards: vec![shell].into(),
            ..WorkspaceState::default()
        });
        // Any message that reaches the end of `update` derives the rows.
        let _ = app.update(Message::CancelTerminalClose);
        assert!(app.sidebar_state.worktree_has_panes(project_id, worktree));

        app.workspace
            .add_card(
                WorkspaceCard::new(id, "Shell", CardWidth::Fraction(0.5)).unwrap(),
                0,
                true,
            )
            .unwrap();
        let _ = app.update(Message::CloseCard(id));
        let _ = app.update(Message::CommitClose(id));
        assert!(
            !app.durable
                .cards
                .iter()
                .any(|card| card.id == id && card.existence.is_open())
        );
        assert!(!app.sidebar_state.worktree_has_panes(project_id, worktree));
    }

    #[test]
    fn the_settings_pane_follows_the_user_between_worktrees_and_channels() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/repo", "/repo/worktree"]);
        let main = terminal("/repo");
        let nested = terminal("/repo/worktree");
        let channeled = terminal("/home/user");
        let channel = ChannelId::new();
        app.durable = Arc::new(WorkspaceState {
            cards: vec![main.clone(), nested.clone(), channeled.clone()].into(),
            active_worktree: Some("/repo".into()),
            channels: vec![ProjectChannel {
                title_source: Default::default(),
                id: channel,
                project_id: app.sidebar_model.projects[0].id,
                title: "Channel".into(),
                ordinal: 0,
                shared: false,
                cards: vec![channeled.id],
                focused: Some(channeled.id),
                checkout: None,
            }],
            ..WorkspaceState::default()
        });
        let _ = app.restore_worktree_scope();
        let order = |app: &Cagents| app.workspace.order().collect::<Vec<_>>();
        let in_channel =
            |app: &Cagents, card: CardId| app.durable.channels[0].cards.contains(&card);

        // Opened from a worktree, it is nobody's worktree, like a browser.
        let _ = app.update(Message::Sidebar(SidebarAction::OpenSettings));
        let pane = app.utility_card(&CardKind::Settings).unwrap();
        assert_eq!(order(&app), [main.id, pane]);
        // It was filed beside the pane focused when it opened, which puts it
        // ahead of the nested worktree's panes in the shared order.
        let _ = app.select_worktree("/repo/worktree".into(), false);
        assert_eq!(order(&app), [pane, nested.id]);

        // A channel shows only its own cards, so asking for settings there
        // brings the one pane in rather than leaving the channel.
        let _ = app.select_channel(channel);
        assert_eq!(order(&app), [channeled.id]);
        let _ = app.update(Message::Sidebar(SidebarAction::OpenSettings));
        assert_eq!(app.durable.active_channel, Some(channel));
        assert_eq!(order(&app), [channeled.id, pane]);
        assert_eq!(app.workspace.focused(), Some(pane));
        assert!(in_channel(&app, pane));
        let _ = app.select_worktree("/repo".into(), false);
        assert_eq!(order(&app), [main.id]);

        // And back out again, still the same single pane.
        let _ = app.update(Message::Sidebar(SidebarAction::OpenSettings));
        assert_eq!(order(&app), [main.id, pane]);
        assert!(!in_channel(&app, pane));
        assert_eq!(
            app.durable
                .cards
                .iter()
                .filter(|card| card.kind == CardKind::Settings)
                .count(),
            1
        );
        let _ = app.select_channel(channel);
        assert_eq!(order(&app), [channeled.id]);
        assert_eq!(
            app.durable.channels[0].focused,
            Some(channeled.id),
            "the channel keeps a focus it still holds"
        );

        // Opened in a channel holding nothing else and closed again, it
        // leaves the channel as it found it rather than deleting it.
        let empty = ChannelId::new();
        Arc::make_mut(&mut app.durable)
            .channels
            .push(ProjectChannel {
                title_source: Default::default(),
                id: empty,
                project_id: app.sidebar_model.projects[0].id,
                title: "Empty".into(),
                ordinal: 1,
                shared: true,
                cards: Vec::new(),
                focused: None,
                checkout: None,
            });
        let _ = app.select_channel(empty);
        let _ = app.update(Message::Sidebar(SidebarAction::OpenSettings));
        assert_eq!(order(&app), [pane]);
        let _ = app.request_card_removal(pane);
        let _ = app.update(Message::CommitClose(pane));
        assert!(app.utility_card(&CardKind::Settings).is_none());
        assert!(
            app.durable
                .channels
                .iter()
                .any(|channel| channel.id == empty)
        );
        assert_eq!(app.durable.active_channel, Some(empty));

        // Visiting a channel that is deleted while the user is elsewhere, it
        // returns to the worktree strip on screen at once.
        let _ = app.update(Message::Sidebar(SidebarAction::OpenSettings));
        let pane = app.utility_card(&CardKind::Settings).unwrap();
        let _ = app.select_worktree("/repo".into(), false);
        assert_eq!(order(&app), [main.id]);
        let _ = app.handle_channel_ui(super::super::channel_ui::Action::Delete(empty));
        assert!(
            !app.durable
                .channels
                .iter()
                .any(|channel| channel.id == empty)
        );
        assert!(order(&app).contains(&pane));
    }

    fn register_worktrees(app: &mut Cagents, paths: &[&str]) {
        *app.sidebar_model.projects = vec![SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "repo".into(),
            paths[0].into(),
            paths
                .iter()
                .map(|path| {
                    SidebarWorktree::new(
                        crate::model::WorktreeId::new(),
                        (*path).into(),
                        None,
                        false,
                        false,
                        None,
                        None,
                        None,
                    )
                })
                .collect(),
            Vec::new(),
        )];
    }

    fn acknowledge_empty_default_scope(app: &mut Cagents) {
        let directory = app.active_workspace.clone().unwrap();
        let scope = app.default_pane_scope(&directory).unwrap();
        if app.workspace_model.identity == crate::workspace_model::NO_REGISTRY {
            app.workspace_model.identity = uuid::Uuid::new_v4();
        }
        app.workspace_model.views = vec![crate::workspace_model::views::View::empty(scope.clone())];
        app.acknowledge_view_edit(scope, None);
        drop(app.reconcile_shared_views());
    }

    #[test]
    fn default_pane_is_recreated_when_its_empty_scope_is_restored() {
        for channel in [false, true] {
            let mut app = super::super::tests::context_inspector_test_app(false);
            register_worktrees(&mut app, &["/repo"]);
            if channel {
                let project = app.sidebar_model.projects[0].id;
                let _ = app.handle_channel_ui(channel_ui::Action::Create(project));
            } else {
                let _ = app.select_worktree("/repo".into(), true);
                acknowledge_empty_default_scope(&mut app);
            }
            let previous = app.workspace.focused().unwrap();
            let saved = app.persistent_workspace();
            assert!(!saved.cards.iter().any(|card| card.id == previous));
            assert!(
                !saved
                    .channels
                    .iter()
                    .any(|channel| channel.cards.contains(&previous))
            );
            let mut restored = super::super::tests::context_inspector_test_app(false);
            restored.sidebar_model = app.sidebar_model.clone();
            restored.durable = saved;
            let _ = restored.restore_worktree_scope();
            let _ = restored.initialize_runtimes();
            let _ = restored.ensure_default_pane();
            assert!(restored.workspace.cards().is_empty());
            acknowledge_empty_default_scope(&mut restored);
            let fresh = restored.workspace.focused().unwrap();
            assert_ne!(fresh, previous);
            assert!(matches!(
                restored.card_state(fresh).unwrap().kind,
                CardKind::Chat(_)
            ));
            assert_eq!(restored.durable.active_channel.is_some(), channel);
        }
    }

    #[test]
    fn default_pane_survives_discovery_promoting_its_directory() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let _ = app.select_worktree("/repo/src".into(), true);
        let card = app.workspace.focused().unwrap();
        register_worktrees(&mut app, &["/repo"]);
        let _ = app.select_worktree("/repo".into(), true);
        assert_eq!(app.workspace.focused(), Some(card));
        assert!(app.card_state(card).unwrap().existence.is_open());
    }

    #[test]
    fn default_panes_for_channels_and_worktrees_are_independent() {
        for (worktree, channel) in [
            (
                settings::DefaultPane::NativeChat,
                settings::DefaultPane::Terminal,
            ),
            (
                settings::DefaultPane::Terminal,
                settings::DefaultPane::NativeChat,
            ),
        ] {
            let mut app = super::super::tests::context_inspector_test_app(false);
            // These selection checks run after the shared registry has hydrated.
            app.workspace_model.identity = uuid::Uuid::new_v4();
            register_worktrees(&mut app, &["/repo"]);
            app.settings.default_worktree_pane = worktree;
            app.settings.default_channel_pane = channel;
            let project = app.sidebar_model.projects[0].id;
            let _ = app.handle_channel_ui(channel_ui::Action::Create(project));
            let channel_id = app.durable.active_channel.unwrap();
            let channel_card = app.workspace.focused().unwrap();
            app.shared_views.initialize(
                crate::workspace_model::views::Scope::Channel(channel_id),
                Vec::new(),
            );
            assert_eq!(
                matches!(
                    app.card_state(channel_card).unwrap().kind,
                    CardKind::Chat(_)
                ),
                channel == settings::DefaultPane::NativeChat
            );
            let _ = app.select_worktree("/repo".into(), true);
            acknowledge_empty_default_scope(&mut app);
            let worktree_card = app.workspace.focused().unwrap();
            assert_ne!(worktree_card, channel_card);
            assert_eq!(
                matches!(
                    app.card_state(worktree_card).unwrap().kind,
                    CardKind::Chat(_)
                ),
                worktree == settings::DefaultPane::NativeChat
            );
            let _ = app.handle_channel_ui(channel_ui::Action::Open(channel_id));
            let reopened = app.workspace.focused().unwrap();
            assert_eq!(
                matches!(app.card_state(reopened).unwrap().kind, CardKind::Chat(_)),
                channel == settings::DefaultPane::NativeChat
            );
            if channel == settings::DefaultPane::NativeChat {
                assert!(app.card_state(channel_card).is_none());
                assert_ne!(reopened, channel_card);
            } else {
                assert_eq!(reopened, channel_card);
            }
            assert_eq!(
                app.durable.channels.len(),
                1,
                "leaving an unused pane keeps its channel"
            );
        }
    }

    #[test]
    fn chat_owns_nested_scope_and_prevents_duplicate_terminal_creation() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/repo", "/repo/nested", "/other"]);
        let mut card = terminal("/repo/nested/src");
        let CardKind::Terminal(source) = card.kind else {
            unreachable!()
        };
        card.kind = CardKind::Chat(crate::chat::Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id: source.id,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Omp,
                recipe: source.launch.clone(),
                session_id: None,
                draft_model: None,
            },
            proof: None,
            terminal: Some(Box::new(source)),
        });
        app.durable = Arc::new(WorkspaceState {
            cards: vec![card.clone()].into(),
            ..WorkspaceState::default()
        });
        let _ = app.select_worktree("/repo/nested".into(), true);
        assert_eq!(app.durable.cards.len(), 1);
        assert_eq!(app.workspace.focused(), Some(card.id));
        assert!(app.workspace.order().any(|id| id == card.id));
        let _ = app.select_worktree("/repo".into(), false);
        assert!(!app.workspace.order().any(|id| id == card.id));
        let _ = app.select_worktree("/repo/nested".into(), true);
        assert_eq!(app.durable.cards.len(), 1);
        assert_eq!(app.workspace.focused(), Some(card.id));
    }

    #[test]
    fn switched_strip_accepts_scroll_operations_after_native_tree_diff() {
        use cosmic::iced::advanced::widget::{Operation, Tree};
        use cosmic::iced::advanced::{Layout, layout, renderer::Headless, widget::operation};
        use cosmic::iced::{Rectangle, Size, Vector};
        let renderer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(cosmic::Renderer::new(
                cosmic::iced::Font::default(),
                cosmic::iced::Pixels(14.0),
                Some("tiny-skia"),
            ))
            .unwrap();
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/a", "/b"]);
        let a = terminal("/a");
        let b = terminal("/b");
        app.durable = Arc::new(WorkspaceState {
            cards: vec![a, b].into(),
            ..WorkspaceState::default()
        });
        let mut workspace = Workspace::default();
        workspace.resize_viewport(300.0);
        for index in 0..3 {
            workspace
                .add_card(
                    WorkspaceCard::new(
                        CardId::new(),
                        format!("Pane {index}"),
                        crate::workspace::CardWidth::Fixed(500.0),
                    )
                    .unwrap(),
                    index,
                    false,
                )
                .unwrap();
        }
        let shortcuts = app.settings.keyboard_shortcuts.clone();
        let make = |id| -> Element<'_, ()> {
            workspace_widget::view(
                &workspace,
                &shortcuts,
                workspace_widget::FocusedPane::Other,
                true,
                &crate::input_trace::InputTrace::default(),
                300.0,
                id,
                |_| {
                    workspace_widget::CardElement::Live(
                        iced::widget::Space::new()
                            .width(Length::Fill)
                            .height(Length::Fill)
                            .into(),
                    )
                },
                workspace_widget::card_widget_id,
                workspace_widget::Events {
                    viewport: |_| (),
                    reads_on_scroll: |_| false,
                    rests_on: None,
                    withheld: workspace_widget::ShortcutSet::EMPTY,
                },
            )
        };
        let _ = app.select_worktree("/a".into(), false);
        let mut element = make(app.workspace_scroll_id.clone());
        let mut tree = Tree::new(&element);
        let limits = layout::Limits::new(Size::ZERO, Size::new(300.0, 100.0));
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let _ = app.select_worktree("/b".into(), false);
        cosmic::iced::advanced::widget::tree::NAMED
            .with(|cache| *cache.borrow_mut() = tree.take_all_named());
        element = make(app.workspace_scroll_id.clone());
        tree.diff(&mut element);
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        element.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut operation::scrollable::scroll_to::<()>(
                app.workspace_scroll_id.clone(),
                operation::scrollable::AbsoluteOffset {
                    x: Some(240.0),
                    y: None,
                },
            ),
        );
        #[derive(Default)]
        struct Offset(f32);
        impl Operation for Offset {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn scrollable(
                &mut self,
                _: Option<&widget::Id>,
                _: Rectangle,
                _: Rectangle,
                translation: Vector,
                _: &mut dyn operation::Scrollable,
            ) {
                self.0 = translation.x;
            }
        }
        let mut offset = Offset::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut offset);
        assert_eq!(offset.0, 240.0);
        cosmic::iced::advanced::widget::tree::NAMED.with(|cache| cache.borrow_mut().clear());
    }

    #[test]
    fn switching_strips_restores_exact_scroll_and_ignores_stale_native_feedback() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/a", "/b"]);
        let a = [terminal("/a"), terminal("/a/src"), terminal("/a")];
        let b = terminal("/b");
        app.durable = Arc::new(WorkspaceState {
            cards: vec![a[0].clone(), b.clone(), a[1].clone(), a[2].clone()].into(),
            focused: Some(a[2].id),
            ..WorkspaceState::default()
        });
        app.workspace.resize_viewport(1_000.0);
        let _ = app.restore_worktree_scope();
        app.workspace.native_scroll(237.5, 1_000.0);
        let a_generation = app.workspace_view_generation;

        let _ = app.select_worktree("/b".into(), true);
        let b_generation = app.workspace_view_generation;
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![b.id]);
        assert_eq!(app.workspace.camera().offset(), 0.0);
        assert!(
            a.iter()
                .all(|card| app.exposure(card.id) == Exposure::Offscreen)
        );
        let _ = app.update(Message::Viewport {
            generation: a_generation,
            event: WorkspaceViewportEvent::Resized(400.0),
        });
        assert_eq!(app.workspace.viewport_width(), 1_000.0);

        let _ = app.select_worktree("/a".into(), true);
        assert_eq!(
            app.workspace.order().collect::<Vec<_>>(),
            a.iter().map(|card| card.id).collect::<Vec<_>>()
        );
        assert_eq!(app.workspace.focused(), Some(a[2].id));
        assert_eq!(app.workspace.camera().offset(), 237.5);
        for generation in [a_generation, b_generation] {
            let _ = app.update(Message::Viewport {
                generation,
                event: WorkspaceViewportEvent::Scrolled(workspace_widget::ViewportSample {
                    offset: 0.0,
                    width: 1_000.0,
                    user_input: true,
                }),
            });
        }
        assert_eq!(app.workspace.camera().offset(), 237.5);
        let _ = app.select_worktree("/a/src".into(), true);
        assert_eq!(app.workspace.camera().offset(), 237.5);
        assert_eq!(app.workspace.focused(), Some(a[2].id));
        assert_eq!(app.durable.cards.len(), 4);
        assert!(
            app.durable
                .cards
                .iter()
                .all(|card| card.existence.is_open())
        );

        let generation = app.workspace_view_generation;
        let _ = app.update(Message::Viewport {
            generation,
            event: WorkspaceViewportEvent::Scrolled(workspace_widget::ViewportSample {
                offset: 319.0,
                width: 1_000.0,
                user_input: true,
            }),
        });
        assert_eq!(app.workspace.camera().offset(), 319.0);
    }

    #[test]
    fn registering_legacy_directories_rescopes_the_current_strip_without_losing_position() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let a = [terminal("/a/src"), terminal("/a/src"), terminal("/a/src")];
        let b = terminal("/b");
        app.durable = Arc::new(WorkspaceState {
            cards: vec![a[0].clone(), a[1].clone(), a[2].clone(), b.clone()].into(),
            focused: Some(a[0].id),
            ..WorkspaceState::default()
        });
        app.workspace.resize_viewport(1_000.0);
        let _ = app.restore_worktree_scope();
        app.workspace.native_scroll(250.0, 1_000.0);
        assert!(app.workspace.card(b.id).is_none());

        register_worktrees(&mut app, &["/a", "/b"]);
        let _ = app.select_worktree("/a".into(), false);
        assert!(app.workspace.card(b.id).is_none());
        assert_eq!(app.exposure(b.id), Exposure::Offscreen);
        assert_eq!(app.workspace.camera().offset(), 250.0);
        assert_eq!(app.workspace.focused(), Some(a[0].id));
    }

    /// A row clicked in the first of five panes' inspector opens second,
    /// not in the browser at the end of the strip, and the rows clicked
    /// after it reuse that browser rather than opening more.
    #[test]
    fn a_file_opened_from_a_panes_inspector_opens_directly_after_it() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/a"]);
        let shells = [
            terminal("/a"),
            terminal("/a"),
            terminal("/a"),
            terminal("/a"),
        ];
        let far = repository("/a");
        let ids = shells
            .iter()
            .chain([&far])
            .map(|card| card.id)
            .collect::<Vec<_>>();
        app.durable = Arc::new(WorkspaceState {
            cards: shells
                .iter()
                .chain([&far])
                .cloned()
                .collect::<Vec<_>>()
                .into(),
            focused: Some(ids[3]),
            ..WorkspaceState::default()
        });
        app.window_width = 1_600.0;
        app.context_sections
            .set_open(context_sections::Section::Workspace, true);
        let _ = app.restore_worktree_scope();
        drop(app.workspace.resize_viewport(2_400.0));
        app.open_pane_inspector_now(ids[0]);
        drop(app.update(Message::FocusCard(ids[0])));
        assert!(app.pane_shows_source_control(ids[0]));
        let key = app.sidebar_state.active_worktree().unwrap().clone();
        let open = |app: &mut Cagents, path: &str| {
            drop(app.update(Message::Sidebar(SidebarAction::OpenFile {
                key: key.clone(),
                path: RepoPath::parse(path).unwrap(),
            })));
        };

        open(&mut app, "src/main.rs");
        let opened = app.workspace.focused().unwrap();
        assert!(!ids.contains(&opened), "the far browser is left alone");
        let order = [ids[0], opened, ids[1], ids[2], ids[3], ids[4]];
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), order);
        assert_eq!(app.durable.cards[1].id, opened);

        // The next row, still clicked in pane 1's inspector, replaces it.
        open(&mut app, "src/lib.rs");
        assert_eq!(app.workspace.focused(), Some(opened));
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), order);
        assert_eq!(
            app.pending_panel_open.as_ref().map(|open| open.card),
            Some(opened)
        );
    }

    #[test]
    fn file_selection_opens_beside_its_pane_and_leaves_the_inspector_showing_changes() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/a", "/b"]);
        let editor = repository("/a");
        let shell = terminal("/a");
        app.durable = Arc::new(WorkspaceState {
            cards: vec![editor.clone(), shell.clone()].into(),
            focused: Some(shell.id),
            ..WorkspaceState::default()
        });
        app.window_width = 1_600.0;
        app.context_sections
            .set_open(context_sections::Section::Workspace, true);
        let _ = app.restore_worktree_scope();
        drop(app.workspace.resize_viewport(2_400.0));
        app.open_pane_inspector_now(shell.id);
        let key = app.sidebar_state.active_worktree().unwrap().clone();
        let _ = app.route_panel_open(
            &key,
            &RepoPath::parse("src/main.rs").unwrap(),
            app.panel_opener(),
        );
        // The browser before the shell is not the one after it, so the file
        // opens in a new browser beside the shell.
        let opened = app.workspace.focused().unwrap();
        assert_eq!(
            app.workspace.order().collect::<Vec<_>>(),
            [editor.id, shell.id, opened]
        );
        // The shell's inspector stays open, still drawing the changes the
        // file was chosen from, beside the editor it opened in.
        assert!(app.pane_inspectors.is_open(shell.id));
        assert!(app.pane_shows_source_control(shell.id));
        assert_eq!(
            app.workspace_view_shown(),
            Some(context_sections::WorkspaceView::SourceControl)
        );
        assert!(!app.workspace_inputs_blocked());

        let _ = app.select_worktree("/b".into(), false);
        app.pending_panel_open = None;
        let _ = app.route_panel_open(
            &key,
            &RepoPath::parse("src/main.rs").unwrap(),
            app.panel_opener(),
        );
        assert!(app.pending_panel_open.is_none());
        assert!(app.workspace.cards().is_empty());
    }

    #[test]
    fn legacy_unscoped_terminals_remain_accessible_without_owning_new_worktrees() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        // A connected publisher keeps the new scope's seed pending until the
        // registry answers, as a running window's does.
        let (tx, _requests) = super::super::workspace_model_sync::test_model_channel();
        app.workspace_model_tx = tx;
        // These selection checks run after the shared registry has hydrated.
        app.workspace_model.identity = uuid::Uuid::new_v4();
        app.settings.default_worktree_pane = settings::DefaultPane::Terminal;
        let legacy = terminal("/home/user");
        let owned = terminal("/repo");
        app.durable = Arc::new(WorkspaceState {
            cards: vec![legacy.clone(), owned.clone()].into(),
            focused: Some(owned.id),
            ..WorkspaceState::default()
        });
        register_worktrees(&mut app, &["/repo", "/other"]);

        let _ = app.select_worktree("/repo".into(), false);
        assert!(app.workspace.card(legacy.id).is_none());
        let _ = app.select_worktree("/other".into(), true);
        // The default terminal waits until the new scope's shared panes load.
        assert!(app.workspace.cards().is_empty());
        acknowledge_empty_default_scope(&mut app);
        assert!(app.workspace.card(legacy.id).is_none());
        assert!(app.workspace.card(owned.id).is_none());
        let focused = app.card_state(app.workspace.focused().unwrap()).unwrap();
        assert!(matches!(&focused.kind, CardKind::Terminal(session)
            if session.launch.working_directory == Path::new("/other")));
        assert_ne!(focused.id, legacy.id);
        assert_eq!(app.durable.cards.len(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn canonical_launch_aliases_use_the_nested_owner_without_changing_the_recipe() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("repo");
        let nested = root.join("worktrees/feature");
        std::fs::create_dir_all(nested.join("src")).unwrap();
        let alias = directory.path().join("alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        let shell = terminal(alias.join("worktrees/feature/src").to_str().unwrap());
        let editor = repository(alias.to_str().unwrap());
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(
            &mut app,
            &[root.to_str().unwrap(), nested.to_str().unwrap()],
        );
        app.durable = Arc::new(WorkspaceState {
            cards: vec![shell.clone(), editor.clone()].into(),
            ..WorkspaceState::default()
        });
        let _ = app.select_worktree(alias.join("worktrees/feature"), false);
        assert_eq!(app.active_workspace.as_deref(), Some(nested.as_path()));
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![shell.id]);
        assert_eq!(app.card_state(shell.id).unwrap().kind, shell.kind);
        let _ = app.select_worktree(alias, false);
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![editor.id]);
    }

    #[cfg(unix)]
    async fn passive_owner_result(task: Task<Message>) -> Message {
        use iced::futures::StreamExt;
        let mut stream = iced::runtime::task::into_stream(task).unwrap();
        match stream.next().await {
            Some(iced::runtime::Action::Output(cosmic::Action::App(
                message @ Message::PassiveWorktreeOwners(_),
            ))) => message,
            _ => panic!("the passive worktree owner read did not complete"),
        }
    }

    #[cfg(unix)]
    fn pending_owner_request(app: &Cagents) -> Option<u64> {
        app.channel_ui
            .pending_worktree_owners
            .as_ref()
            .map(|read| read.request)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_passive_owner_read_reconciles_aliases_and_cannot_replace_a_new_selection() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap().join("repo");
        let nested = root.join("linked");
        let next_root = root.with_file_name("next");
        let next_checkout = next_root.join("linked");
        std::fs::create_dir_all(nested.join("src")).unwrap();
        std::fs::create_dir_all(next_checkout.join("src")).unwrap();
        let alias = directory.path().join("alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        let shell = terminal(alias.join("linked/src").to_str().unwrap());
        let mut app = super::super::tests::context_inspector_test_app(false);
        Arc::make_mut(&mut app.durable).cards = vec![shell.clone()].into();
        register_worktrees(&mut app, &[root.to_str().unwrap()]);
        drop(app.select_worktree(root.clone(), false));
        assert_eq!(app.worktree_owners[&shell.id], root);

        // The passive result arrives after the project gains a linked row.
        register_worktrees(
            &mut app,
            &[
                root.to_str().unwrap(),
                nested.to_str().unwrap(),
                next_checkout.to_str().unwrap(),
            ],
        );
        let project = app.sidebar_model.projects[0].id;
        app.repository_generations.insert(project, 1);
        let read = app.read_passive_owners(project, 1, root.clone());
        assert_eq!(app.worktree_owners[&shell.id], root);
        app.channel_ui.strip_adoption_pending = true;
        app.adopt_strip_cards();
        assert!(app.channel_ui.strip_adoption_pending);
        let completion = passive_owner_result(read).await;
        drop(app.update(completion));
        assert_eq!(app.worktree_owners[&shell.id], nested);
        assert_eq!(app.card_state(shell.id).unwrap().kind, shell.kind);
        assert!(app.channel_ui.pending_worktree_owners.is_none());

        let read = app.read_passive_owners(project, 1, root);
        drop(app.select_worktree(nested.clone(), false));
        let completion = passive_owner_result(read).await;
        drop(app.update(completion));
        assert_eq!(app.active_workspace.as_ref(), Some(&nested));
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![shell.id]);

        let read = app.read_passive_owners(project, 1, nested.clone());
        let first = pending_owner_request(&app);
        for generation in [2, 3] {
            app.repository_generations.insert(project, generation);
            let reload = app.read_passive_owners(project, generation, nested.clone());
            assert!(iced::runtime::task::into_stream(reload).is_none());
            assert_eq!(pending_owner_request(&app), first);
        }
        let Message::PassiveWorktreeOwners(read) = passive_owner_result(read).await else {
            unreachable!();
        };
        let next = app.apply_passive_owners(*read);
        assert_ne!(pending_owner_request(&app), first);
        assert!(app.channel_ui.queued_worktree_owners.is_none());
        let Message::PassiveWorktreeOwners(latest) = passive_owner_result(next).await else {
            unreachable!();
        };
        assert_eq!(latest.selection.as_ref().unwrap().repository_generation, 3);
        drop(app.update(Message::PassiveWorktreeOwners(latest)));

        let selected = ChannelId::new();
        let destination = ChannelId::new();
        let previous = ChannelId::new();
        for (ordinal, (id, title, checkout)) in [
            (selected, "Investigation", None),
            (previous, "Previous checkout", Some(nested.clone())),
            (destination, "Current checkout", Some(next_checkout.clone())),
        ]
        .into_iter()
        .enumerate()
        {
            Arc::make_mut(&mut app.durable)
                .channels
                .push(crate::model::ProjectChannel {
                    id,
                    project_id: project,
                    ordinal: ordinal as u32,
                    title: title.into(),
                    title_source: Default::default(),
                    shared: false,
                    checkout,
                    cards: Vec::new(),
                    focused: None,
                });
        }
        app.workspace_model.identity = uuid::Uuid::new_v4();
        let read = app.read_passive_owners(project, 3, nested.clone());
        app.channel_ui.strip_adoption_pending = true;
        let Message::PassiveWorktreeOwners(stale) = passive_owner_result(read).await else {
            unreachable!();
        };
        drop(app.select_channel(selected));
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&next_root, &alias).unwrap();
        app.repository_generations.insert(project, 4);
        let adoption = app.apply_passive_owners(*stale);
        assert!(app.channel_ui.pending_worktree_owners.is_some());
        assert!(app.channel_ui.strip_adoption_pending);
        assert!(
            app.durable
                .channels
                .iter()
                .all(|channel| channel.cards.is_empty())
        );
        drop(app.update(passive_owner_result(adoption).await));
        assert_eq!(app.durable.active_channel, Some(selected));
        assert_eq!(app.worktree_owners[&shell.id], next_checkout);
        let adopted = app
            .durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&shell.id));
        assert_eq!(adopted.map(|channel| channel.id), Some(destination));
        assert!(app.channel_ui.pending_worktree_owners.is_none());
        assert!(!app.channel_ui.strip_adoption_pending);

        drop(app.select_worktree(nested.clone(), false));
        let read = app.read_passive_owners(project, 4, nested);
        app.channel_ui.strip_adoption_pending = true;
        let Message::PassiveWorktreeOwners(mut failed) = passive_owner_result(read).await else {
            unreachable!();
        };
        failed.aliases = None;
        let adoption = app.apply_passive_owners(*failed);
        assert!(app.channel_ui.pending_worktree_owners.is_some());
        assert!(app.channel_ui.strip_adoption_pending);
        drop(app.update(passive_owner_result(adoption).await));
        assert!(app.channel_ui.pending_worktree_owners.is_none());
        assert!(!app.channel_ui.strip_adoption_pending);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_reload_can_finish_while_an_obsolete_owner_read_is_still_pending() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap().join("repo");
        std::fs::create_dir(&root).unwrap();
        let first = terminal(directory.path().join("first").to_str().unwrap());
        let second = terminal(directory.path().join("second").to_str().unwrap());
        let mut app = super::super::tests::context_inspector_test_app(false);
        Arc::make_mut(&mut app.durable).cards = vec![first, second.clone()].into();
        register_worktrees(&mut app, &[root.to_str().unwrap()]);
        let project = app.sidebar_model.projects[0].id;
        drop(app.select_worktree(root.clone(), false));
        app.repository_generations.insert(project, 1);
        let obsolete = app.read_passive_owners(project, 1, root.clone());
        let old_request = pending_owner_request(&app);

        Arc::make_mut(&mut app.durable).cards = vec![second].into();
        app.repository_generations.insert(project, 2);
        let replacement = app.read_passive_owners(project, 2, root.clone());
        assert_eq!(app.channel_ui.superseded_worktree_owners, old_request);
        let replacement_request = pending_owner_request(&app);
        assert_ne!(replacement_request, old_request);

        Arc::make_mut(&mut app.durable).cards = Vec::new().into();
        app.repository_generations.insert(project, 3);
        let queued = app.read_passive_owners(project, 3, root.clone());
        assert!(iced::runtime::task::into_stream(queued).is_none());
        assert_eq!(pending_owner_request(&app), replacement_request);

        let Message::PassiveWorktreeOwners(replacement) = passive_owner_result(replacement).await
        else {
            unreachable!();
        };
        let latest = app.apply_passive_owners(*replacement);
        let Message::PassiveWorktreeOwners(latest) = passive_owner_result(latest).await else {
            unreachable!();
        };
        assert_eq!(latest.selection.as_ref().unwrap().repository_generation, 3);
        drop(app.apply_passive_owners(*latest));
        assert!(pending_owner_request(&app).is_none());
        assert_eq!(app.active_workspace.as_ref(), Some(&root));
        assert!(app.worktree_owners.is_empty());
        assert_eq!(app.channel_ui.superseded_worktree_owners, old_request);

        let Message::PassiveWorktreeOwners(obsolete) = passive_owner_result(obsolete).await else {
            unreachable!();
        };
        assert!(obsolete.aliases.is_none());
        drop(app.apply_passive_owners(*obsolete));
        assert!(app.channel_ui.superseded_worktree_owners.is_none());
        assert!(app.worktree_owners.is_empty());
    }

    /// A root is resolved once, when it becomes known. One that did not
    /// exist yet is tried again only once Projects lists a row there, as it
    /// does for a checkout created later; a deleted one is not tried again.
    #[cfg(unix)]
    #[test]
    fn known_roots_resolve_once_and_again_when_a_row_lists_one() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let real = root.as_path().join("real");
        let alias = root.as_path().join("alias");
        std::fs::create_dir_all(real.join("existing")).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let mut known = KnownWorktreeRoots::from_iter([
            alias.join("existing"),
            alias.join("later"),
            alias.join("deleted"),
        ]);
        let mut index = WorktreePathIndex::default();
        let mut projects = Vec::new();
        let _ = index.refresh(&known, &projects);
        known.resolve_new(&index);
        let roots = known.canonical.roots.clone();
        assert_eq!(roots[&real.join("existing")], [alias.join("existing")]);
        assert_eq!(roots[&alias.join("later")], [alias.join("later")]);
        assert_eq!(roots[&alias.join("deleted")], [alias.join("deleted")]);
        assert_eq!(known.canonical.resolutions, 3);

        // Nothing new: every form is reused, even once the directory exists.
        std::fs::create_dir_all(real.join("later")).unwrap();
        let _ = index.refresh(&known, &projects);
        known.resolve_new(&index);
        assert_eq!(known.canonical.resolutions, 3);

        // The checkout gains its row, so it is resolved; the deleted root,
        // still without one, is not tried again.
        projects.push(SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "repo".into(),
            alias.join("existing"),
            vec![SidebarWorktree::new(
                crate::model::WorktreeId::new(),
                alias.join("later"),
                None,
                false,
                false,
                None,
                None,
                None,
            )],
            Vec::new(),
        ));
        let _ = index.refresh(&known, &projects);
        known.resolve_new(&index);
        let roots = known.canonical.roots.clone();
        assert_eq!(known.canonical.resolutions, 4);
        assert_eq!(roots[&real.join("later")], [alias.join("later")]);
        assert!(!roots.contains_key(&alias.join("later")));
        assert_eq!(roots[&alias.join("deleted")], [alias.join("deleted")]);

        // A newly known root is resolved alone.
        std::fs::create_dir_all(real.join("new")).unwrap();
        assert!(known.insert(alias.join("new")));
        assert!(!known.insert(alias.join("new")));
        let _ = index.refresh(&known, &projects);
        known.resolve_new(&index);
        let roots = known.canonical.roots.clone();
        assert_eq!(known.canonical.resolutions, 5);
        assert_eq!(roots[&real.join("new")], [alias.join("new")]);

        // A row can list a checkout still being created. It is tried on each
        // pass until it exists.
        known.insert(alias.join("creating"));
        projects[0].worktrees.push(SidebarWorktree::new(
            crate::model::WorktreeId::new(),
            alias.join("creating"),
            None,
            false,
            false,
            None,
            None,
            None,
        ));
        let _ = index.refresh(&known, &projects);
        known.resolve_new(&index);
        assert_eq!(known.canonical.resolutions, 7, "known, then listed");
        known.resolve_new(&index);
        assert_eq!(known.canonical.resolutions, 8);
        std::fs::create_dir_all(real.join("creating")).unwrap();
        known.resolve_new(&index);
        assert_eq!(known.canonical.resolutions, 9);
        assert_eq!(
            known.canonical.roots[&real.join("creating")],
            [alias.join("creating")]
        );
        known.resolve_new(&index);
        assert_eq!(known.canonical.resolutions, 9);
    }

    /// A checkout deleted after it was resolved still owns the panes filed
    /// under the path it became known by, as it did while it existed.
    #[cfg(unix)]
    #[test]
    fn a_deleted_checkout_known_through_an_alias_keeps_its_panes() {
        let directory = tempfile::tempdir().unwrap();
        let real = directory.path().join("real");
        let alias = directory.path().join("alias");
        let root = alias.join("repo");
        let nested = root.join("worktrees/feature");
        std::fs::create_dir_all(real.join("repo/worktrees/feature/src")).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let shell = terminal(nested.join("src").to_str().unwrap());
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(
            &mut app,
            &[root.to_str().unwrap(), nested.to_str().unwrap()],
        );
        app.durable = Arc::new(WorkspaceState {
            cards: vec![shell.clone()].into(),
            ..WorkspaceState::default()
        });
        let _ = app.select_worktree(nested.clone(), false);
        assert_eq!(app.worktree_owners[&shell.id], nested);
        std::fs::remove_dir_all(real.join("repo/worktrees")).unwrap();
        app.refresh_worktree_owners(None);
        assert_eq!(app.worktree_owners[&shell.id], nested);
    }

    /// Switching worktrees resolves only the panes' directories and the
    /// selection, never the roots already known.
    #[cfg(unix)]
    #[test]
    fn switching_worktrees_reuses_the_known_roots_canonical_forms() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("repo");
        let nested = root.join("worktrees/feature");
        std::fs::create_dir_all(nested.join("src")).unwrap();
        let shell = terminal(nested.join("src").to_str().unwrap());
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(
            &mut app,
            &[root.to_str().unwrap(), nested.to_str().unwrap()],
        );
        app.durable = Arc::new(WorkspaceState {
            cards: vec![shell.clone()].into(),
            ..WorkspaceState::default()
        });
        let _ = app.select_worktree(nested.clone(), false);
        let resolved = app.known_worktree_roots.canonical.resolutions;
        assert!(resolved >= 2, "both rows were resolved once");
        let _ = app.select_worktree(root.clone(), false);
        let _ = app.select_worktree(nested.clone(), false);
        assert_eq!(app.known_worktree_roots.canonical.resolutions, resolved);
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![shell.id]);
    }

    #[test]
    fn missing_worktree_is_not_a_navigation_row_but_its_session_remains_reachable() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("deleted-worktree");
        assert!(worktree_directory_available(directory.path()));
        assert!(!worktree_directory_available(&missing));
        let shell = terminal(missing.to_str().unwrap());
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.durable = Arc::new(WorkspaceState {
            cards: vec![shell.clone()].into(),
            ..WorkspaceState::default()
        });
        let _ = app.select_worktree(directory.path().into(), false);
        assert!(app.workspace.cards().is_empty());
        assert!(app.card_state(shell.id).unwrap().existence.is_open());
    }

    fn restored(path: &Path, existence: Existence) -> WorktreeState {
        WorktreeState {
            id: crate::model::WorktreeId::new(),
            project_id: ProjectId::new(),
            generation: 3,
            path: path.into(),
            branch: None,
            existence,
        }
    }

    #[test]
    fn restored_records_of_missing_worktrees_are_retired_once() {
        let directory = tempfile::tempdir().unwrap();
        let mut worktrees = [
            restored(directory.path(), Existence::Open),
            restored(&directory.path().join("removed"), Existence::Open),
            restored(&directory.path().join("deleted"), removed_outside()),
        ];
        let retired = retire_missing_worktrees(&mut worktrees);
        assert_eq!(
            retired
                .iter()
                .map(|worktree| worktree.id)
                .collect::<Vec<_>>(),
            [worktrees[1].id]
        );
        assert!(worktrees[0].existence.is_open());
        assert!(!worktrees[1].existence.is_open());
        assert!(retire_missing_worktrees(&mut worktrees).is_empty());
    }

    #[test]
    fn deleted_nested_worktree_keeps_its_sessions_out_of_the_parent_scope() {
        for restored_without_row in [false, true] {
            let mut app = super::super::tests::context_inspector_test_app(false);
            let parent = terminal("/repo");
            let retained = terminal("/repo/worktrees/deleted/src");
            app.durable = Arc::new(WorkspaceState {
                cards: vec![parent.clone(), retained.clone()].into(),
                ..WorkspaceState::default()
            });
            if restored_without_row {
                // Startup seeds boundaries from durable worktree records before
                // removing missing rows from navigation.
                app.known_worktree_roots
                    .insert("/repo/worktrees/deleted".into());
            } else {
                register_worktrees(&mut app, &["/repo", "/repo/worktrees/deleted"]);
                let _ = app.select_worktree("/repo".into(), false);
            }
            register_worktrees(&mut app, &["/repo"]);
            let _ = app.select_worktree("/repo".into(), false);
            assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![parent.id]);
            assert_eq!(app.exposure(retained.id), Exposure::Offscreen);
            assert!(app.card_state(retained.id).unwrap().existence.is_open());
        }
    }

    #[test]
    fn cloned_and_reopened_nested_editors_keep_their_workspace_on_restart() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        let nested = root.join("src");
        std::fs::create_dir(&nested).unwrap();
        let source = repository(nested.to_str().unwrap());
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.durable = Arc::new(WorkspaceState {
            cards: vec![source.clone()].into(),
            focused: Some(source.id),
            active_worktree: Some(root.clone()),
            card_scopes: HashMap::from([(source.id, root.clone())]).into(),
            ..WorkspaceState::default()
        });
        *app.sidebar_model.projects = vec![SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "repo".into(),
            root.clone(),
            vec![SidebarWorktree::new(
                crate::model::WorktreeId::new(),
                root.clone(),
                None,
                false,
                false,
                None,
                None,
                None,
            )],
            Vec::new(),
        )];
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.workspace.resize_viewport(1_280.0);
        let _ = app.restore_worktree_scope();

        let _ = app.clone_focused_pane();
        let cloned = app.workspace.focused().unwrap();
        assert_ne!(cloned, source.id);
        assert_eq!(app.worktree_owners[&cloned], root);
        let _ = app.select_worktree(root.clone(), false);
        assert_eq!(
            app.workspace.order().collect::<Vec<_>>(),
            vec![source.id, cloned]
        );

        let _ = app.begin_card_close(cloned);
        assert_eq!(app.workspace.pending_close().unwrap().unmounting, cloned);
        // The native focus handoff publishes CommitClose after the reserved
        // pane yields focus. Drive that acknowledgement before reopening.
        let _ = app.update(Message::CommitClose(cloned));
        assert!(!app.card_state(cloned).unwrap().existence.is_open());
        assert!(!app.durable.card_scopes.contains_key(&cloned));
        let _ = app.run_workspace_command(
            crate::workspace_widget::GlobalShortcut::ReopenPane,
            cosmic::iced::keyboard::Modifiers::empty(),
        );
        let reopened = app.workspace.focused().unwrap();
        assert_ne!(reopened, cloned);
        assert_ne!(reopened, source.id);
        assert_eq!(app.worktree_owners[&reopened], root);
        assert_eq!(app.durable.card_scopes[&reopened], root);

        // Reconstruct from the serialized durable state, with empty ownership
        // caches, using the same startup projection as a fresh application.
        let saved = serde_json::to_string(app.durable.as_ref()).unwrap();
        let mut restarted = super::super::tests::context_inspector_test_app(false);
        restarted.durable = Arc::new(serde_json::from_str(&saved).unwrap());
        restarted.sidebar_model = app.sidebar_model.clone();
        restarted.worktree_owners.clear();
        restarted.workspace = Cagents::rebuild_workspace(&restarted.durable);
        restarted.workspace.resize_viewport(1_280.0);
        let _ = restarted.restore_worktree_scope();
        assert_eq!(
            restarted.workspace.order().collect::<Vec<_>>(),
            vec![source.id, reopened]
        );
        assert_eq!(restarted.workspace.focused(), Some(reopened));
        assert_eq!(restarted.worktree_owners[&source.id], root);
        assert_eq!(restarted.worktree_owners[&reopened], root);
        assert!(!restarted.workspace.order().any(|id| id == cloned));
    }

    #[test]
    fn ownership_uses_the_longest_component_root() {
        let roots = [Path::new("/repo"), Path::new("/repo/nested")];
        assert_eq!(
            worktree_root(Path::new("/repo/nested/src"), roots.into_iter()),
            Some(Path::new("/repo/nested"))
        );
        assert_eq!(
            worktree_root(Path::new("/repo/src"), roots.into_iter()),
            Some(Path::new("/repo"))
        );
        assert_eq!(
            worktree_root(Path::new("/repo-fix/src"), roots.into_iter()),
            None
        );
    }

    #[test]
    fn worktree_path_index_is_kept_until_its_roots_or_rows_change() {
        fn row(id: WorktreeId, path: &str) -> SidebarWorktree {
            SidebarWorktree::new(id, path.into(), None, false, false, None, None, None)
        }
        let (folder, repository) = (ProjectId::new(), ProjectId::new());
        let (folder_row, shared_row, nested_row) =
            (WorktreeId::new(), WorktreeId::new(), WorktreeId::new());
        let mut projects = vec![
            SidebarProject::new(
                folder,
                RepositoryId::new(),
                "Folder".into(),
                "/root".into(),
                vec![row(folder_row, "/root")],
                vec![],
            )
            .with_kind(ProjectKind::Folder),
            SidebarProject::new(
                repository,
                RepositoryId::new(),
                "Repository".into(),
                "/root".into(),
                vec![row(shared_row, "/root"), row(nested_row, "/root/nested")],
                vec![],
            ),
        ];
        let folder_key = projects[0].folder_key().unwrap();
        let mut known = KnownWorktreeRoots::from_iter([PathBuf::from("/known")]);
        let mut index = WorktreePathIndex::default();
        let _ = index.refresh(&known, &projects);
        let _ = index.refresh(&known, &projects);
        assert_eq!(
            index.generation(),
            1,
            "unchanged rows and roots keep the index"
        );
        // Both projects list /root, so it is a row of each; attention goes to
        // the first loaded row there, the folder's own.
        assert_eq!(
            index.rows(Path::new("/root")),
            [(folder, folder_row), (repository, shared_row)]
        );
        assert_eq!(
            index.first_row(Path::new("/root")),
            Some((folder_key.project_id, folder_key.worktree_id))
        );
        assert_eq!(
            (&index).resolve(Path::new("/root/nested/src")),
            Some(Path::new("/root/nested"))
        );
        assert_eq!(
            (&index).resolve(Path::new("/known/src")),
            Some(Path::new("/known"))
        );
        assert_eq!((&index).resolve(Path::new("/elsewhere")), None);

        projects[1].worktrees[1] = row(nested_row, "/root/moved");
        let _ = index.refresh(&known, &projects);
        assert_eq!(index.generation(), 2, "a moved row rebuilds the index");
        assert_eq!(index.rows(Path::new("/root/nested")), []);
        assert_eq!(
            (&index).resolve(Path::new("/root/moved/src")),
            Some(Path::new("/root/moved"))
        );

        known.insert("/admitted".into());
        let _ = index.refresh(&known, &projects);
        assert_eq!(
            index.generation(),
            3,
            "a newly known root rebuilds the index"
        );
        assert_eq!(
            (&index).resolve(Path::new("/admitted/src")),
            Some(Path::new("/admitted"))
        );

        let folder_project = projects.remove(0);
        let _ = index.refresh(&known, &projects);
        assert_eq!(
            index.generation(),
            4,
            "a removed project rebuilds the index"
        );
        assert_eq!(index.rows(Path::new("/root")), [(repository, shared_row)]);
        assert_eq!(
            index.first_row(Path::new("/root")),
            Some((repository, shared_row))
        );

        projects.push(folder_project);
        let _ = index.refresh(&known, &projects);
        assert_eq!(index.generation(), 5, "an added project rebuilds the index");
        assert_eq!(
            index.first_row(Path::new("/root")),
            Some((repository, shared_row)),
            "the first project listing a path owns its attention"
        );
        projects.swap(0, 1);
        let _ = index.refresh(&known, &projects);
        assert_eq!(
            index.generation(),
            6,
            "reordered projects rebuild the index"
        );
        assert_eq!(
            index.first_row(Path::new("/root")),
            Some((folder_key.project_id, folder_key.worktree_id))
        );

        projects[0].kind = ProjectKind::Git;
        let _ = index.refresh(&known, &projects);
        assert_eq!(
            index.generation(),
            7,
            "a folder becoming a repository rebuilds"
        );
        assert_eq!(
            index.first_row(Path::new("/root")),
            Some((folder, folder_row)),
            "without its folder key, the project's own row is first"
        );
        projects[1].kind = ProjectKind::Folder;
        let _ = index.refresh(&known, &projects);
        assert_eq!(
            index.generation(),
            8,
            "a repository becoming a folder rebuilds"
        );
        let became_folder = projects[1].folder_key().unwrap();
        assert_eq!(
            index.first_row(Path::new("/root")),
            Some((folder, folder_row))
        );
        projects.swap(0, 1);
        let _ = index.refresh(&known, &projects);
        assert_eq!(
            index.first_row(Path::new("/root")),
            Some((became_folder.project_id, became_folder.worktree_id)),
            "a folder's key comes before its rows"
        );
        assert_eq!(
            index.rows(Path::new("/root")),
            [(repository, shared_row), (folder, folder_row)]
        );
    }

    #[test]
    fn indexed_roots_match_component_matching_for_nested_and_relative_paths() {
        let roots = [
            Path::new("/repo"),
            Path::new("/repo/nested"),
            Path::new("/repo/nested/../other"),
            Path::new("relative"),
            Path::new("relative/child"),
            Path::new(""),
        ];
        let indexed = WorktreeRoots::new(roots.into_iter());
        for directory in [
            "/repo/nested/src",
            "/repo/src",
            "/repo-fix/src",
            "/repo/nested/../other/file",
            "relative/child/file",
            "relative-other/file",
            "",
        ] {
            let directory = Path::new(directory);
            assert_eq!(
                indexed.resolve(directory),
                worktree_root(directory, roots.into_iter()),
                "{directory:?}"
            );
        }
    }

    #[test]
    fn scope_switches_preserve_durable_cards_and_global_browser_descriptors() {
        let mut a = terminal("/repo/src");
        // Shell title updates do not move ownership into another worktree.
        a.title = "/repo/nested".into();
        let a_editor = repository("/repo");
        let b = terminal("/repo/nested/src");
        let b_editor = repository("/repo/nested");
        let mut browser = repository("/unused");
        browser.kind = CardKind::Browser(crate::model::BrowserSession {
            id: BrowserId::new(),
            current_url: Url::parse("https://example.com/current").unwrap(),
            history: vec![Url::parse("https://example.com/previous").unwrap()],
            history_index: 0,
            scroll_x: 12.0,
            scroll_y: 42.0,
            fidelity: BrowserRestoreFidelity::UrlOnly,
        });
        let state = WorkspaceState {
            cards: vec![
                a.clone(),
                a_editor.clone(),
                browser.clone(),
                b.clone(),
                b_editor.clone(),
            ]
            .into(),
            focused: Some(a.id),
            ..WorkspaceState::default()
        };
        let before = state.clone();
        let roots = [Path::new("/repo"), Path::new("/repo/nested")];
        let owners = HashMap::new();
        let a_view = scope_descriptor(&state, roots[0], &roots, &owners, Some(a.id));
        let b_view = scope_descriptor(&state, roots[1], &roots, &owners, Some(b.id));
        let returned = scope_descriptor(&state, roots[0], &roots, &owners, a_view.focused);
        assert_eq!(a_view.cards, vec![a, a_editor, browser.clone()].into());
        assert_eq!(b_view.cards, vec![browser, b, b_editor].into());
        assert_eq!(returned, a_view);
        assert_eq!(state, before);
    }

    #[test]
    fn insertion_anchors_to_durable_focus_across_hidden_cards() {
        let a = terminal("/a");
        let hidden = terminal("/b");
        let next = terminal("/a");
        let state = WorkspaceState {
            cards: vec![a.clone(), hidden.clone(), next.clone()].into(),
            focused: Some(a.id),
            ..WorkspaceState::default()
        };
        let roots = [Path::new("/a"), Path::new("/b")];
        let scoped = scope_descriptor(&state, roots[0], &roots, &HashMap::new(), Some(a.id));
        let workspace = Cagents::rebuild_workspace(&scoped);
        let indices = insertion_indices(workspace.cards(), &state.cards, Some(a.id));
        assert_eq!(indices, (1, 1));
        let added = terminal("/a");
        let mut inserted = state.clone();
        inserted.cards.insert(indices.1, added.clone());
        let restored =
            scope_descriptor(&inserted, roots[0], &roots, &HashMap::new(), Some(added.id));
        assert_eq!(restored.cards, vec![a, added, next].into());
        assert_eq!(inserted.cards[2], hidden);
        assert_eq!(
            insertion_indices(workspace.cards(), &state.cards, None),
            (2, 3)
        );
    }

    #[test]
    fn a_device_window_opens_new_terminals_where_its_panes_are() {
        const CHILD: &str = "CAGENTS_TEST_DEVICE_TERMINAL_DIRECTORY";
        const TEST: &str =
            "app::worktree_ui::tests::a_device_window_opens_new_terminals_where_its_panes_are";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }

        crate::device::save(crate::device::Device {
            name: "directory-test".into(),
            host: "fixture-device".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("directory-test")).unwrap();
        assert!(crate::device::is_remote());

        // Paths on the device, which this computer need not have.
        let mut app = super::super::tests::context_inspector_test_app(false);
        let other = terminal("/device/other");
        let failed = terminal("/device/repo/src");
        app.durable = Arc::new(WorkspaceState {
            cards: vec![other.clone(), failed.clone()].into(),
            focused: Some(other.id),
            ..WorkspaceState::default()
        });
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.workspace.resize_viewport(1_280.0);
        app.active_workspace = None;
        assert_eq!(
            app.terminal_directory(),
            Some(PathBuf::from("/device/other"))
        );
        assert_eq!(
            app.failed_pane_directory(failed.id),
            Some(PathBuf::from("/device/repo/src"))
        );
        // The shell's reported directory leads, as on this computer.
        app.terminal_working_directories
            .insert(other.id, PathBuf::from("/device/other/build"));
        assert_eq!(
            app.terminal_directory(),
            Some(PathBuf::from("/device/other/build"))
        );
    }

    /// A terminal or conversation opened in another directory, such as
    /// where the focused shell has moved, opens beside the pane it was
    /// opened from, and stays in that view (#6967).
    #[test]
    fn panes_opened_in_another_directory_join_the_view_the_window_shows() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (first, shell) = open_a_terminal_elsewhere(&mut app, "/repo", "/elsewhere/x");
        drop(app.new_native_chat(crate::agent::Provider::Codex, Some(PathBuf::from("/other"))));
        let chat = app.workspace.focused().unwrap();
        assert_ne!(chat, shell);
        assert_eq!(app.active_workspace, Some(PathBuf::from("/repo")));
        let view = vec![first, shell, chat];
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), view);
        assert_eq!(
            app.durable.card_scopes.get(&chat),
            Some(&PathBuf::from("/repo"))
        );
        // Still there once the view is left and shown again.
        let _ = app.select_worktree("/elsewhere/x".into(), false);
        assert!(!app.workspace.order().any(|card| card == shell));
        let _ = app.select_worktree("/repo".into(), false);
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), view);

        // A pane opened in the view's own directory needs no filing.
        let CardKind::Terminal(home) = &terminal("/repo").kind else {
            unreachable!()
        };
        drop(app.add_terminal_recipe(home.launch.clone()));
        let at_home = app.workspace.focused().unwrap();
        assert!(app.workspace.order().any(|card| card == at_home));
        assert!(!app.durable.card_scopes.contains_key(&at_home));
        assert_eq!(app.active_workspace, Some(PathBuf::from("/repo")));
    }

    /// A device window, whose new terminals follow the focused one's
    /// directory on the device (#6963), keeps its view the same way.
    #[test]
    fn a_device_window_keeps_its_view_when_a_terminal_opens_elsewhere() {
        const CHILD: &str = "CAGENTS_TEST_DEVICE_TERMINAL_VIEW";
        const TEST: &str = "app::worktree_ui::tests::a_device_window_keeps_its_view_when_a_terminal_opens_elsewhere";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        crate::device::save(crate::device::Device {
            name: "view-test".into(),
            host: "fixture-device".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("view-test")).unwrap();
        assert!(crate::device::is_remote());
        let mut app = super::super::tests::context_inspector_test_app(false);
        open_a_terminal_elsewhere(&mut app, "/device/repo", "/device/elsewhere");
    }

    /// Workspace home keeps a new terminal no worktree claims beside the
    /// panes it holds, and opens the view of one a worktree claims, which
    /// home cannot hold.
    #[test]
    fn workspace_home_keeps_new_terminals_no_worktree_claims() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let adopted = terminal("/scratch");
        app.durable = Arc::new(WorkspaceState {
            cards: vec![adopted.clone()].into(),
            focused: Some(adopted.id),
            ..WorkspaceState::default()
        });
        *app.sidebar_model.projects = vec![SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "repo".into(),
            "/repo".into(),
            vec![SidebarWorktree::new(
                crate::model::WorktreeId::new(),
                "/repo".into(),
                None,
                false,
                false,
                None,
                None,
                None,
            )],
            Vec::new(),
        )];
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.workspace.resize_viewport(1_280.0);
        assert_eq!(app.active_workspace, None);
        let open = |app: &mut Cagents, directory: &str| {
            let CardKind::Terminal(session) = &terminal(directory).kind else {
                unreachable!()
            };
            drop(app.add_terminal_recipe(session.launch.clone()));
            app.workspace.focused().unwrap()
        };

        let loose = open(&mut app, "/elsewhere");
        assert_eq!(app.active_workspace, None);
        assert_eq!(
            app.workspace.order().collect::<Vec<_>>(),
            vec![adopted.id, loose]
        );

        let claimed = open(&mut app, "/repo/src");
        assert_eq!(app.active_workspace, Some(PathBuf::from("/repo")));
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![claimed]);
    }

    /// Opens a terminal at `elsewhere` from one at `view`, which the window
    /// shows, and checks it opens beside it in that view. The two cards.
    fn open_a_terminal_elsewhere(
        app: &mut Cagents,
        view: &str,
        elsewhere: &str,
    ) -> (CardId, CardId) {
        let first = terminal(view);
        app.durable = Arc::new(WorkspaceState {
            cards: vec![first.clone()].into(),
            focused: Some(first.id),
            ..WorkspaceState::default()
        });
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.workspace.resize_viewport(1_280.0);
        let _ = app.select_worktree(view.into(), false);
        assert_eq!(app.active_workspace, Some(PathBuf::from(view)));
        let CardKind::Terminal(session) = &terminal(elsewhere).kind else {
            unreachable!()
        };
        drop(app.add_terminal_recipe(session.launch.clone()));
        let shell = app.workspace.focused().unwrap();
        assert_ne!(shell, first.id);
        assert_eq!(app.active_workspace, Some(PathBuf::from(view)));
        assert_eq!(
            app.workspace.order().collect::<Vec<_>>(),
            vec![first.id, shell]
        );
        assert_eq!(
            app.durable.card_scopes.get(&shell),
            Some(&PathBuf::from(view))
        );
        (first.id, shell)
    }

    #[test]
    fn selecting_worktrees_restores_focus_without_creating_or_removing_terminals() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let a_first = terminal("/repo/src");
        let a_focused = terminal("/repo");
        let b = terminal("/repo/nested/src");
        app.durable = Arc::new(WorkspaceState {
            cards: vec![a_first.clone(), b.clone(), a_focused.clone()].into(),
            focused: Some(a_focused.id),
            ..WorkspaceState::default()
        });
        *app.sidebar_model.projects = vec![SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "repo".into(),
            "/repo".into(),
            ["/repo", "/repo/nested", "/empty"]
                .into_iter()
                .map(|path| {
                    SidebarWorktree::new(
                        crate::model::WorktreeId::new(),
                        path.into(),
                        None,
                        false,
                        false,
                        None,
                        None,
                        None,
                    )
                })
                .collect(),
            Vec::new(),
        )];
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.workspace.resize_viewport(1_280.0);
        let _ = app.restore_worktree_scope();
        assert_eq!(app.workspace.focused(), Some(a_focused.id));
        assert_eq!(app.terminal_directory(), Some(PathBuf::from("/repo")));
        assert_eq!(
            app.workspace.order().collect::<Vec<_>>(),
            vec![a_first.id, a_focused.id]
        );

        let _ = app.select_worktree("/repo/nested".into(), true);
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![b.id]);
        assert_eq!(app.workspace.focused(), Some(b.id));
        assert_eq!(
            app.terminal_directory(),
            Some(PathBuf::from("/repo/nested"))
        );
        assert_eq!(app.exposure(a_focused.id), Exposure::Offscreen);
        assert_eq!(
            app.sidebar_state.active_worktree().unwrap().canonical_path,
            PathBuf::from("/repo/nested")
        );

        // A restart reconstructs ownership from the saved launch directory,
        // including a legacy terminal launched below the registered root.
        let mut restarted = super::super::tests::context_inspector_test_app(false);
        restarted.durable = Arc::clone(&app.durable);
        restarted.sidebar_model = app.sidebar_model.clone();
        restarted.workspace = Cagents::rebuild_workspace(&restarted.durable);
        restarted.workspace.resize_viewport(1_280.0);
        let _ = restarted.restore_worktree_scope();
        assert_eq!(restarted.workspace.order().collect::<Vec<_>>(), vec![b.id]);
        assert_eq!(restarted.workspace.focused(), Some(b.id));
        assert_eq!(
            restarted.terminal_directory(),
            Some(PathBuf::from("/repo/nested"))
        );

        let _ = app.select_worktree("/repo".into(), true);
        assert_eq!(app.workspace.focused(), Some(a_focused.id));
        assert_eq!(
            app.workspace.order().collect::<Vec<_>>(),
            vec![a_first.id, a_focused.id]
        );
        assert_eq!(app.workspace.viewport_width(), 1_280.0);
        assert_eq!(app.exposure(b.id), Exposure::Offscreen);
        assert_eq!(
            app.durable
                .cards
                .iter()
                .map(|card| card.id)
                .collect::<Vec<_>>(),
            vec![a_first.id, b.id, a_focused.id]
        );
        assert!(
            app.durable
                .cards
                .iter()
                .all(|card| card.existence.is_open())
        );

        let _ = app.select_worktree("/empty".into(), false);
        assert!(app.workspace.cards().is_empty());
        assert_eq!(app.terminal_directory(), Some(PathBuf::from("/empty")));
        assert_eq!(
            app.sidebar_state.active_worktree().unwrap().canonical_path,
            PathBuf::from("/empty")
        );
        assert_eq!(app.durable.cards.len(), 3);
    }

    /// Opening worktrees from the sidebar changes where this window is and
    /// nothing else: the durable state follows each click at once, and the
    /// burst is handed to the writer once.
    #[test]
    fn opening_worktrees_from_the_sidebar_saves_once_after_the_burst() {
        use super::super::terminal_output_tests::persists;
        let mut app = super::super::tests::context_inspector_test_app(false);
        let a = terminal("/repo");
        let b = terminal("/repo/nested");
        app.durable = Arc::new(WorkspaceState {
            cards: vec![a.clone(), b.clone()].into(),
            focused: Some(a.id),
            ..WorkspaceState::default()
        });
        *app.sidebar_model.projects = vec![SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "repo".into(),
            "/repo".into(),
            ["/repo", "/repo/nested"]
                .into_iter()
                .map(|path| {
                    SidebarWorktree::new(
                        crate::model::WorktreeId::new(),
                        path.into(),
                        None,
                        false,
                        false,
                        None,
                        None,
                        None,
                    )
                })
                .collect(),
            Vec::new(),
        )];
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.workspace.resize_viewport(1_280.0);
        let _ = app.restore_worktree_scope();

        let saved = persists();
        for (path, card) in [("/repo/nested", &b), ("/repo", &a), ("/repo/nested", &b)] {
            let project = &app.sidebar_model.projects[0];
            let worktree = project
                .worktrees
                .iter()
                .find(|worktree| worktree.path == std::path::Path::new(path))
                .unwrap();
            let open = SidebarAction::OpenWorktree {
                project_id: project.id,
                worktree_id: worktree.id,
                path: path.into(),
            };
            drop(app.update(Message::Sidebar(open)));
            assert_eq!(app.workspace.focused(), Some(card.id));
            assert_eq!(
                app.durable.active_worktree.as_deref(),
                Some(std::path::Path::new(path))
            );
            assert_eq!(persists(), saved, "a click alone waits for the burst");
        }
        drop(app.update(Message::NavigationSaveDue(app.navigation_save_generation)));
        assert_eq!(persists(), saved + 1, "the burst is saved once");
    }

    #[test]
    fn application_close_protects_unsaved_editors_in_hidden_worktrees() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/a", "/b"]);
        let editor = repository("/a");
        app.durable = Arc::new(WorkspaceState {
            cards: vec![editor.clone(), terminal("/b")].into(),
            focused: Some(editor.id),
            ..WorkspaceState::default()
        });
        app.cards.insert(
            editor.id,
            CardRuntime::Repository(Box::new(RepositoryRuntime::dirty_fixture(editor.id))),
        );
        let _ = app.select_worktree("/b".into(), false);
        assert!(app.workspace.card(editor.id).is_none());
        let main = window::Id::unique();
        app.core.set_main_window_id(Some(main));
        let _ = app.update(Message::WindowCloseRequested(main));
        assert_eq!(
            app.dirty_repository_close.as_ref().map(|close| close.card),
            Some(editor.id)
        );
    }

    #[test]
    fn browser_focus_does_not_replace_persisted_worktree_selection() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/a", "/b"]);
        let a = terminal("/a");
        let b = terminal("/b");
        let mut browser = terminal("/unused");
        browser.kind = CardKind::Browser(crate::model::BrowserSession {
            id: BrowserId::new(),
            current_url: Url::parse("https://example.invalid").unwrap(),
            history: vec![Url::parse("https://example.invalid").unwrap()],
            history_index: 0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            fidelity: BrowserRestoreFidelity::UrlOnly,
        });
        app.durable = Arc::new(WorkspaceState {
            cards: vec![a.clone(), b.clone(), browser.clone()].into(),
            focused: Some(a.id),
            ..WorkspaceState::default()
        });
        let _ = app.restore_worktree_scope();
        let _ = app.select_worktree("/b".into(), false);
        let update = app.workspace.focus(browser.id).unwrap();
        let _ = app.apply_viewport(update, false, DurableChange::None);
        let mut restarted = super::super::tests::context_inspector_test_app(false);
        restarted.durable = Arc::clone(&app.durable);
        restarted.sidebar_model = app.sidebar_model.clone();
        let _ = restarted.restore_worktree_scope();
        assert_eq!(restarted.terminal_directory(), Some(PathBuf::from("/b")));
        assert_eq!(restarted.workspace.focused(), Some(browser.id));
        assert!(restarted.workspace.card(a.id).is_none());
        let _ = restarted.select_worktree("/a".into(), false);
        assert_eq!(restarted.workspace.focused(), Some(a.id));
    }

    #[test]
    fn a_created_nested_worktree_opens_in_its_own_channel_with_a_terminal_there() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("worktrees/topic");
        let project = ProjectId::new();
        let mut app = super::super::tests::context_inspector_test_app(false);
        // A connected publisher keeps the new scope's seed pending until the
        // registry answers, as a running window's does.
        let (tx, _requests) = super::super::workspace_model_sync::test_model_channel();
        app.workspace_model_tx = tx;
        // These selection checks run after the shared registry has hydrated.
        app.workspace_model.identity = uuid::Uuid::new_v4();
        app.settings.default_channel_pane = settings::DefaultPane::Terminal;
        let parent_terminal = terminal(root.path().to_str().unwrap());
        app.durable = Arc::new(WorkspaceState {
            cards: vec![parent_terminal.clone()].into(),
            focused: Some(parent_terminal.id),
            ..WorkspaceState::default()
        });
        *app.sidebar_model.projects = vec![SidebarProject::new(
            project,
            RepositoryId::new(),
            "repo".into(),
            root.path().into(),
            vec![SidebarWorktree::new(
                crate::model::WorktreeId::new(),
                root.path().into(),
                Some("main".into()),
                false,
                false,
                None,
                None,
                None,
            )],
            Vec::new(),
        )];
        let _ = app.restore_worktree_scope();
        let _ = app.update(Message::WorktreeCreated {
            project_id: project,
            repository: root.path().into(),
            worktree: WorktreeRecord {
                id: crate::model::WorktreeId::new(),
                path: nested.clone(),
                head_oid: None,
                branch: Some("refs/heads/topic".into()),
                detached: false,
                bare: false,
                lock: crate::repository::WorktreeLock::default(),
                prunable_reason: None,
                created_at_unix_ms: None,
            },
            warnings: Vec::new(),
        });
        // The parent's strip keeps its own pane, which is not the new
        // worktree's: the new worktree gets a channel of its own, which this
        // window made and so knows to be empty without waiting for the
        // registry.
        let [channel] = &app.durable.channels[..] else {
            panic!("the new worktree's channel");
        };
        assert_eq!(app.durable.active_channel, Some(channel.id));
        assert_eq!(channel.checkout.as_deref(), Some(nested.as_path()));
        assert_eq!(channel.title, "topic");
        assert_eq!(app.terminal_directory(), Some(nested.clone()));
        assert_eq!(app.durable.cards.len(), 2);
        assert!(app.workspace.card(parent_terminal.id).is_none());
        let terminal = app.card_state(app.workspace.focused().unwrap()).unwrap();
        assert!(
            matches!(&terminal.kind, CardKind::Terminal(session) if session.launch.working_directory == nested)
        );
    }

    /// The sidebar draws worktrees newest first, and a worktree the user has
    /// just made is the newest one there is. Its only creation evidence used
    /// to be the destination's filesystem birth time, which overlay and
    /// network mounts do not keep, so the created row reached the sidebar
    /// timeless, sorted after every row that had a time, and among the
    /// timeless rows fell back to path - which put a new `zulu-new` below an
    /// older `alpha-old` until a later reload happened to patch it from the
    /// journal. The creation instant now travels with the created record.
    #[test]
    fn a_created_worktree_renders_below_the_primary_and_above_an_older_sibling() {
        let root = tempfile::tempdir().unwrap();
        let repository = root.path().join("repo");
        std::fs::create_dir(&repository).unwrap();
        // Git records the destination it was given, and the journal settles
        // against canonical paths, so the fixture has to agree with both.
        let repository = repository.canonicalize().unwrap();
        let git = |arguments: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(&repository)
                .args(arguments)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-m",
            "base",
        ]);
        git(&["worktree", "add", "-b", "alpha-old", "worktrees/alpha-old"]);

        let service = RepositoryService::system("git");
        let store = crate::persistence::StateStore::open(
            root.path().join("state.sqlite"),
            crate::model::BootId::new("worktree-order-test"),
        )
        .unwrap();
        let destination = repository.join("worktrees/zulu-new");
        let request = CreateWorktreeRequest {
            resolution_warnings: Vec::new(),
            setup_intent: None,
            repository: repository.clone(),
            managed_root: repository.join("worktrees"),
            managed_ignore_root: None,
            destination: destination.clone(),
            branch: crate::repository::ValidatedBranchName::parse("zulu-new").unwrap(),
            base: crate::repository::BaseRevision::LocalBranch(
                crate::repository::ValidatedBranchName::parse("main").unwrap(),
            ),
            track: false,
            replaces_missing: false,
            operation_id: crate::model::OperationId::new(),
        };
        let (progress, _progress) = async_channel::bounded(8);
        let report = service.create_worktree_journaled(
            &store,
            &request,
            1,
            &CancellationToken::new(),
            &progress,
        );
        assert_eq!(
            report.state,
            crate::repository::WorktreeOperationState::Created,
            "{report:?}"
        );

        // Stand in for a filesystem that keeps no birth time: strip the listed
        // time out of the durable journal and recover the operation from it,
        // so the creation instant can only reach the sidebar by being carried
        // through the outcome.
        let journaled = store.journaled_worktree_operations().unwrap().remove(0);
        let mut timeless = journaled.payload.clone();
        timeless["outcome"]["worktree"]["created_at_unix_ms"] = serde_json::Value::Null;
        store
            .update_operation(
                journaled.id,
                &journaled.payload,
                &timeless,
                journaled.status,
            )
            .unwrap();
        let report = service
            .rehydrate_worktree_operations(&store)
            .unwrap()
            .remove(0);

        let older = repository.join("worktrees/alpha-old");
        let project = ProjectId::new();
        let mut app = super::super::tests::context_inspector_test_app(false);
        *app.sidebar_model.projects = vec![SidebarProject::new(
            project,
            RepositoryId::new(),
            "repo".into(),
            repository.clone(),
            service
                .list_worktrees(&repository, &CancellationToken::new())
                .unwrap()
                .into_iter()
                .filter(|record| record.path != destination)
                .map(|mut record| {
                    // Same filesystem, so the rows Git listed are timeless too.
                    record.created_at_unix_ms = None;
                    SidebarWorktree::from_repository(&record, None)
                })
                .collect(),
            Vec::new(),
        )];
        let _ = app.restore_worktree_scope();
        let Some(WorktreeCreationOutcome::Created { worktree, warnings }) = report.outcome else {
            panic!("a created operation reports its outcome");
        };
        let _ = app.update(Message::WorktreeCreated {
            project_id: project,
            repository: repository.clone(),
            worktree,
            warnings,
        });

        let entry = &app.sidebar_model.projects[0];
        assert_eq!(
            sidebar::worktrees_in_display_order(
                entry,
                crate::settings::WorktreeSort::Newest,
                entry.worktrees.iter(),
            )
            .iter()
            .map(|row| row.path.as_path())
            .collect::<Vec<_>>(),
            vec![repository.as_path(), destination.as_path(), older.as_path()]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn repository_loaded_for_unchanged_roots_performs_no_canonicalize_calls() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap().join("repo");
        let mut worktree_paths = Vec::with_capacity(12);
        for index in 0..12 {
            let path = if index == 0 {
                root.clone()
            } else {
                root.join(format!("worktrees/wt-{index:02}"))
            };
            std::fs::create_dir_all(&path).unwrap();
            worktree_paths.push(path);
        }
        let project_id = ProjectId::new();
        let repo_id = RepositoryId::new();
        let worktree_ids: Vec<_> = (0..worktree_paths.len())
            .map(|_| crate::model::WorktreeId::new())
            .collect();
        let make_loaded = || {
            let worktrees = worktree_paths
                .iter()
                .zip(&worktree_ids)
                .enumerate()
                .map(|(index, (path, id))| {
                    (
                        WorktreeRecord {
                            id: *id,
                            path: path.clone(),
                            head_oid: None,
                            branch: Some(format!("refs/heads/wt-{index:02}")),
                            detached: false,
                            bare: false,
                            lock: crate::repository::WorktreeLock::default(),
                            prunable_reason: None,
                            created_at_unix_ms: Some(1_000 + index as i64),
                        },
                        None,
                    )
                })
                .collect::<Vec<_>>();
            let canonical_paths = worktree_paths
                .iter()
                .map(|path| (path.clone(), Some(path.clone())))
                .collect();
            super::super::LoadedRepository {
                project: crate::model::ProjectState {
                    kind: ProjectKind::Git,
                    id: project_id,
                    generation: 0,
                    name: "repo".into(),
                    repository: root.join(".git"),
                    existence: Existence::Open,
                },
                name_from_checkout: true,
                repository: Some(crate::repository::RepositoryInfo {
                    id: repo_id,
                    selected_path: root.clone(),
                    common_dir: root.join(".git"),
                    git_dir: root.join(".git"),
                    worktree_root: Some(root.clone()),
                    is_bare: false,
                }),
                worktrees,
                canonical_paths,
                github: GitHubAvailability::NotAssociated,
                review_binding: None,
                head_repositories: HashMap::new(),
            }
        };

        let mut app = super::super::tests::context_inspector_test_app(false);
        let subdir = worktree_paths[3].join("src");
        std::fs::create_dir_all(&subdir).unwrap();
        let shell = terminal(worktree_paths[3].to_str().unwrap());
        let nested_shell = terminal(subdir.to_str().unwrap());
        Arc::make_mut(&mut app.durable).cards = vec![shell.clone(), nested_shell.clone()].into();
        app.repository_generations.insert(project_id, 1);

        // Initial RepositoryLoaded seeds all 12 worker-canonicalized worktrees
        // without calling canonicalize on the UI thread.
        UI_CANONICALIZE_CALLS.with(|calls| calls.set(0));
        drop(app.update(Message::RepositoryLoaded {
            open_cards: false,
            project_id,
            generation: 1,
            result: Ok(Box::new(make_loaded())),
        }));
        assert_eq!(UI_CANONICALIZE_CALLS.with(|calls| calls.get()), 0);

        // First selection resolves the uncached subdirectory card once (not the
        // 12 already-seeded worktrees), then caches it.
        drop(app.select_worktree(worktree_paths[0].clone(), false));
        assert_eq!(UI_CANONICALIZE_CALLS.with(|calls| calls.get()), 1);
        assert_eq!(app.worktree_owners[&shell.id], worktree_paths[3]);
        assert_eq!(app.worktree_owners[&nested_shell.id], worktree_paths[3]);

        // Switching across all 12 worktrees reuses cached canonical forms for
        // every root and card directory with zero UI-thread canonicalize calls.
        UI_CANONICALIZE_CALLS.with(|calls| calls.set(0));
        for path in &worktree_paths {
            drop(app.select_worktree(path.clone(), false));
        }
        assert_eq!(UI_CANONICALIZE_CALLS.with(|calls| calls.get()), 0);
        assert_eq!(app.worktree_owners[&shell.id], worktree_paths[3]);
        assert_eq!(app.worktree_owners[&nested_shell.id], worktree_paths[3]);

        // Repeated RepositoryLoaded for the unchanged root set performs zero
        // UI-thread canonicalize calls and spawns no passive owner worker.
        for generation in 2..=4 {
            app.repository_generations.insert(project_id, generation);
            drop(app.update(Message::RepositoryLoaded {
                open_cards: false,
                project_id,
                generation,
                result: Ok(Box::new(make_loaded())),
            }));
            assert_eq!(UI_CANONICALIZE_CALLS.with(|calls| calls.get()), 0);
            assert!(app.channel_ui.pending_worktree_owners.is_none());
        }
        assert_eq!(app.worktree_owners[&shell.id], worktree_paths[3]);
        assert_eq!(app.worktree_owners[&nested_shell.id], worktree_paths[3]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn passive_folder_load_resolves_symlink_aliases_off_the_ui_thread() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let real_folder = root.join("real-folder");
        let alias_folder = root.join("alias-folder");
        std::fs::create_dir_all(real_folder.join("sub")).unwrap();
        std::os::unix::fs::symlink(&real_folder, &alias_folder).unwrap();

        let shell = terminal(real_folder.join("sub").to_str().unwrap());
        let mut app = super::super::tests::context_inspector_test_app(false);
        Arc::make_mut(&mut app.durable).cards = vec![shell.clone()].into();
        let folder_id = ProjectId::new();
        *app.sidebar_model.projects = vec![
            SidebarProject::new(
                folder_id,
                RepositoryId::new(),
                "alias-folder".into(),
                alias_folder.clone(),
                Vec::new(),
                Vec::new(),
            )
            .with_kind(ProjectKind::Folder),
        ];

        UI_CANONICALIZE_CALLS.with(|calls| calls.set(0));
        let background = app.refresh_sidebar_worktree_panes();
        assert_eq!(
            UI_CANONICALIZE_CALLS.with(|calls| calls.get()),
            0,
            "folder root discovery must not canonicalize synchronously on the UI thread"
        );
        assert!(app.channel_ui.pending_worktree_owners.is_some());

        let completion = passive_owner_result(background).await;
        drop(app.update(completion));
        assert_eq!(UI_CANONICALIZE_CALLS.with(|calls| calls.get()), 0);
        assert_eq!(app.worktree_owners[&shell.id], alias_folder);
        assert!(app.channel_ui.pending_worktree_owners.is_none());
    }

    #[test]
    fn loaded_paths_become_roots_only_when_admitted_and_keep_their_worker_forms() {
        let mut known = KnownWorktreeRoots::default();
        let existing = PathBuf::from("/tmp/loaded-existing");
        let alias = PathBuf::from("/tmp/loaded-alias");
        let real = PathBuf::from("/tmp/loaded-real");
        known.insert(existing.clone());
        let generation = known.generation();

        known.seed_loaded_paths(&HashMap::from([
            (existing.clone(), Some(existing.clone())),
            (alias.clone(), Some(real.clone())),
        ]));
        assert!(
            !known.contains(&alias),
            "a load must not make its paths roots ahead of strip adoption"
        );
        assert_eq!(known.generation(), generation);
        assert_eq!(
            known.cached_canonical(&existing, false),
            Some(Some(existing.clone())),
            "a known root takes its fresh form at once"
        );

        known.canonical.pending.clear();
        assert!(known.insert(alias.clone()));
        assert!(known.contains(&alias));
        assert_ne!(known.generation(), generation);
        assert!(
            known.canonical.pending.is_empty(),
            "an admitted path uses the worker's form instead of resolving here"
        );
        assert_eq!(
            known.cached_canonical(&alias, false),
            Some(Some(real.clone()))
        );
        assert_eq!(known.aliases(&real), std::slice::from_ref(&alias));
    }

    #[test]
    fn seed_canonical_paths_evicts_directory_aliases_on_retarget_and_handles_vanished_roots() {
        let mut known = KnownWorktreeRoots::default();
        let alias = PathBuf::from("/tmp/alias-root");
        let real_a = PathBuf::from("/tmp/real-a");
        let real_b = PathBuf::from("/tmp/real-b");
        let sub = alias.join("src");
        let other = PathBuf::from("/tmp/other/src");

        known.seed_canonical_paths(&HashMap::from([(alias.clone(), Some(real_a.clone()))]));
        known.record_directory_alias(sub.clone(), Some(real_a.join("src")));
        known.record_directory_alias(other.clone(), Some(other.clone()));
        known.canonical.synced_owners = Some((1, 1));

        // Retargeting the existing root to real_b updates canonical_of/roots and
        // evicts cached subdirectory aliases under the retargeted root only.
        known.seed_canonical_paths(&HashMap::from([(alias.clone(), Some(real_b.clone()))]));
        assert_eq!(
            known.cached_canonical(&alias, false),
            Some(Some(real_b.clone()))
        );
        assert!(known.aliases(&real_a).is_empty());
        assert_eq!(known.aliases(&real_b), std::slice::from_ref(&alias));
        assert_eq!(known.cached_canonical(&sub, false), None);
        assert_eq!(
            known.cached_canonical(&other, false),
            Some(Some(other.clone()))
        );
        assert_eq!(known.canonical.synced_owners, None);

        // Recording a subdirectory alias again and seeding None (vanished root)
        // clears canonical_of, moves the root to unresolved, and evicts aliases.
        known.record_directory_alias(sub.clone(), Some(real_b.join("src")));
        known.canonical.synced_owners = Some((2, 2));
        known.seed_canonical_paths(&HashMap::from([(alias.clone(), None)]));
        assert_eq!(known.cached_canonical(&alias, false), Some(None));
        assert!(known.aliases(&real_b).is_empty());
        assert_eq!(known.aliases(&alias), std::slice::from_ref(&alias));
        assert!(known.canonical.unresolved.contains(&alias));
        assert_eq!(known.cached_canonical(&sub, false), None);
        assert_eq!(known.cached_canonical(&other, false), Some(Some(other)));
        assert_eq!(known.canonical.synced_owners, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn passive_folder_load_during_inflight_owner_read_drains_after_stale_completion() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let repo = root.join("repo");
        let real_folder = root.join("real-folder");
        let alias_folder = root.join("alias-folder");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(real_folder.join("sub")).unwrap();
        std::os::unix::fs::symlink(&real_folder, &alias_folder).unwrap();

        let shell = terminal(real_folder.join("sub").to_str().unwrap());
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &[repo.to_str().unwrap()]);
        Arc::make_mut(&mut app.durable).cards = vec![shell.clone()].into();
        let project = app.sidebar_model.projects[0].id;
        drop(app.select_worktree(repo.clone(), false));
        app.repository_generations.insert(project, 1);

        // Start an in-flight passive owner read for `repo`.
        let inflight = app.read_passive_owners(project, 1, repo.clone());
        assert!(app.channel_ui.pending_worktree_owners.is_some());

        // While it is in flight, a Folder symlink project arrives and queues
        // background alias resolution without touching disk on the UI thread.
        app.sidebar_model.projects.push(
            SidebarProject::new(
                ProjectId::new(),
                RepositoryId::new(),
                "alias-folder".into(),
                alias_folder.clone(),
                Vec::new(),
                Vec::new(),
            )
            .with_kind(ProjectKind::Folder),
        );
        UI_CANONICALIZE_CALLS.with(|calls| calls.set(0));
        let queued = app.refresh_sidebar_worktree_panes();
        assert_eq!(UI_CANONICALIZE_CALLS.with(|calls| calls.get()), 0);
        assert!(iced::runtime::task::into_stream(queued).is_none());
        assert!(app.channel_ui.queued_background_worktree_owners);

        // Make the in-flight selection stale with no strip adoption pending.
        app.workspace_view_generation += 1;
        app.channel_ui.strip_adoption_pending = false;
        let Message::PassiveWorktreeOwners(stale) = passive_owner_result(inflight).await else {
            unreachable!();
        };
        let drained = app.apply_passive_owners(*stale);
        assert!(!app.channel_ui.queued_background_worktree_owners);
        assert!(
            app.channel_ui.pending_worktree_owners.is_some(),
            "stale completion must drain the queued background Folder owner read"
        );

        let completion = passive_owner_result(drained).await;
        drop(app.update(completion));
        assert_eq!(UI_CANONICALIZE_CALLS.with(|calls| calls.get()), 0);
        assert_eq!(app.worktree_owners[&shell.id], alias_folder);
        assert!(app.channel_ui.pending_worktree_owners.is_none());
    }
}
