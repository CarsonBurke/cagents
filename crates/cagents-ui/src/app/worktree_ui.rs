use super::*;
use crate::{
    chat,
    model::{Cards, ChannelId, WorktreeId},
    revision::SharedRevisioned,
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

/// What `root` finds at the nearest of `directory`'s ancestors, itself among
/// them, by looking each up rather than comparing the directory with every
/// checkout.
fn nearest_root<T>(directory: &Path, root: impl Fn(&Path) -> Option<T>) -> Option<T> {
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

/// The window's worktree roots, hashed at the first lookup.
pub(super) struct LazyWorktreeRoots<'a> {
    app: &'a Cagents,
    roots: std::cell::OnceCell<WorktreeRoots<'a>>,
}

impl<'a> ResolveRoot<'a> for LazyWorktreeRoots<'a> {
    fn resolve(&self, directory: &Path) -> Option<&'a Path> {
        self.roots
            .get_or_init(|| self.app.indexed_worktree_roots())
            .resolve(directory)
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

    /// Whether two paths lead to one directory, as far as their canonical
    /// forms are known: nothing is resolved here, on the UI thread.
    pub(super) fn is_same_directory(&self, one: &Path, other: &Path) -> bool {
        let remote = crate::device::is_remote();
        let form = |path: &Path| {
            let known = self.cached_canonical(path, remote).flatten();
            known.unwrap_or_else(|| path.to_owned())
        };
        one == other || form(one) == form(other)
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
    /// Where each worktree's row is among its project's.
    places: HashMap<(ProjectId, WorktreeId), usize>,
    /// Paths whose worktree row went away, so a file left in one is never
    /// taken for the repository's around it. One listed again is a row first.
    former: HashSet<PathBuf>,
    /// Counts rebuilds, so what is derived from the maps can tell they moved.
    generation: u64,
    /// What the maps were last compared with, and whether they describe it.
    compared: std::cell::RefCell<Option<Compared>>,
}

struct Compared {
    known: u64,
    projects: u64,
    listed: Vec<ListedProject>,
    agreed: bool,
}

impl Compared {
    fn new(
        known: &KnownWorktreeRoots,
        projects: &SharedRevisioned<Vec<SidebarProject>>,
        agreed: bool,
    ) -> Self {
        Self {
            known: known.generation(),
            projects: SharedRevisioned::revision(projects),
            listed: projects.iter().map(ListedProject::new).collect(),
            agreed,
        }
    }
}

/// All that [`path_sources`] reads of a project. The projects change whenever
/// an agent starts or stops, their rows seldom, and one can have thousands.
struct ListedProject {
    id: ProjectId,
    kind: ProjectKind,
    repository: PathBuf,
    primary: Option<PathBuf>,
    /// The revision of its rows.
    worktrees: u64,
}

impl ListedProject {
    fn new(project: &SidebarProject) -> Self {
        Self {
            id: project.id,
            kind: project.kind,
            repository: project.repository.clone(),
            primary: project.primary.clone(),
            worktrees: SharedRevisioned::revision(&project.worktrees),
        }
    }

    fn describes(&self, project: &SidebarProject) -> bool {
        self.worktrees == SharedRevisioned::revision(&project.worktrees)
            && self.id == project.id
            && self.kind == project.kind
            && self.repository == project.repository
            && self.primary == project.primary
    }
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
        // Panes from before the main checkout was found started in the key.
        let main = project
            .is_relocated()
            .then(|| project.primary_worktree())
            .and_then(|primary| project.worktrees.iter().find(|row| row.path == primary))
            .map(|row| {
                (
                    PathSource::Worktree(project.id, row.id, row.checkout_birth_time()),
                    project.repository.as_path(),
                )
            });
        folder
            .into_iter()
            .chain(main)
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
    /// Whether the maps still describe the known roots and the rows. Every
    /// chat on screen asks on each frame, so they are compared only once
    /// either may have changed.
    fn describes(
        &self,
        known: &KnownWorktreeRoots,
        projects: &SharedRevisioned<Vec<SidebarProject>>,
    ) -> bool {
        let mut compared = self.compared.borrow_mut();
        if let Some(last) = compared.as_mut()
            && last.known == known.generation()
        {
            let revision = SharedRevisioned::revision(projects);
            if last.projects == revision {
                return last.agreed;
            }
            let same_rows = last.listed.len() == projects.len()
                && last
                    .listed
                    .iter()
                    .zip(projects)
                    .all(|(listed, project)| listed.describes(project));
            if same_rows {
                last.projects = revision;
                return last.agreed;
            }
        }
        let agreed = self
            .built_from
            .iter()
            .map(|(source, path, _)| (*source, path.as_os_str()))
            .eq(path_sources(known, projects).map(|(source, path)| (source, path.as_os_str())));
        *compared = Some(Compared::new(known, projects, agreed));
        agreed
    }

    /// Rebuilds the maps if the known roots or the rows changed.
    pub(super) fn refresh(
        &mut self,
        known: &KnownWorktreeRoots,
        projects: &SharedRevisioned<Vec<SidebarProject>>,
    ) -> HashSet<PathBuf> {
        if self.describes(known, projects) {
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
        for (source, path, _) in &previous {
            if matches!(source, PathSource::Worktree(..)) && !self.rows.contains_key(path) {
                self.former.insert(path.clone());
            }
        }
        self.places = projects
            .iter()
            .flat_map(|project| {
                let rows = project.worktrees.iter().enumerate();
                rows.map(move |(at, worktree)| ((project.id, worktree.id), at))
            })
            .collect();
        *self.compared.get_mut() = Some(Compared::new(known, projects, true));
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

    /// The path, project and row, a project folder's or a worktree's,
    /// nearest above `directory`.
    pub(super) fn row_above<'a>(
        &self,
        directory: &'a Path,
    ) -> Option<(&'a Path, ProjectId, WorktreeId)> {
        directory.ancestors().find_map(|ancestor| {
            self.first_row(ancestor)
                .map(|(project, row)| (ancestor, project, row))
        })
    }

    /// The project and listed checkout, a project folder or a worktree,
    /// nearest above `directory`.
    pub(super) fn checkout_of<'a>(&self, directory: &'a Path) -> Option<(ProjectId, &'a Path)> {
        directory.ancestors().find_map(|ancestor| {
            self.first_row(ancestor)
                .map(|(project, _)| (project, ancestor))
        })
    }

    /// The listed checkout holding `directory`, as [`Self::checkout_of`]
    /// finds it, but none for a directory in a worktree nested there that is
    /// gone: one no longer listed, or one `retired` knows.
    pub(super) fn checkout_holding(
        &self,
        directory: &Path,
        retired: impl Fn(&Path) -> bool,
    ) -> Option<&Path> {
        for ancestor in directory.ancestors() {
            if let Some((checkout, _)) = self.first_row.get_key_value(ancestor) {
                return Some(checkout);
            }
            if self.former.contains(ancestor) || retired(ancestor) {
                return None;
            }
        }
        None
    }

    /// Whether no checkout holds `directory`: none listed now or before, and
    /// none `retired` knows.
    fn none_holds(&self, directory: &Path, retired: impl Fn(&Path) -> bool) -> bool {
        !directory.ancestors().any(|ancestor| {
            self.first_row.contains_key(ancestor)
                || self.former.contains(ancestor)
                || retired(ancestor)
        })
    }

    /// Every worktree row at `path`.
    pub(super) fn rows(&self, path: &Path) -> &[(ProjectId, WorktreeId)] {
        self.rows.get(path).map_or(&[], Vec::as_slice)
    }

    /// The worktree that `row` of the `projects` the maps describe names, and
    /// its project.
    fn worktree<'a>(
        &self,
        projects: &'a [SidebarProject],
        row: (ProjectId, WorktreeId),
    ) -> Option<(&'a SidebarProject, &'a SidebarWorktree)> {
        let project = projects.iter().find(|project| project.id == row.0)?;
        let worktree = project.worktrees.get(*self.places.get(&row)?)?;
        Some((project, worktree))
    }

    /// The worktrees at `path`, in Projects' order.
    fn worktrees_at<'a>(
        &self,
        projects: &'a [SidebarProject],
        path: &Path,
    ) -> impl DoubleEndedIterator<Item = (&'a SidebarProject, &'a SidebarWorktree)> {
        self.rows(path)
            .iter()
            .filter_map(move |row| self.worktree(projects, *row))
            // A relocated project's main checkout is also filed under the
            // project's key, where no worktree is.
            .filter(move |(_, worktree)| worktree.path == path)
    }

    /// What [`SidebarModel::worktree_at`] finds in the `projects` the maps
    /// describe, looked up.
    fn worktree_at(&self, projects: &[SidebarProject], path: &Path) -> Option<ActiveWorktreeKey> {
        let row = self.first_row(path)?;
        match self.worktree(projects, row) {
            Some((project, worktree)) => Some(project.key_of(worktree)),
            None => projects
                .iter()
                .find(|project| project.id == row.0)?
                .folder_key(),
        }
    }

    /// What [`scan_worktrees_holding`] finds in the `projects` the maps
    /// describe, looked up.
    fn worktree_holding<'a>(
        &self,
        projects: &'a [SidebarProject],
        within: Option<ProjectId>,
        directory: &Path,
    ) -> Option<(&'a SidebarProject, &'a SidebarWorktree)> {
        nearest_root(directory, |ancestor| {
            self.worktrees_at(projects, ancestor)
                .rev()
                .find(|(project, _)| within.is_none_or(|within| within == project.id))
        })
    }

    /// The first of `project`'s worktrees at one of `paths`.
    fn first_worktree_at<'a, 'p>(
        &self,
        project: &'a SidebarProject,
        paths: impl Iterator<Item = &'p Path>,
    ) -> Option<&'a SidebarWorktree> {
        let places = paths.flat_map(|path| {
            let rows = self.rows(path).iter();
            rows.filter(|(listed, _)| *listed == project.id)
                .filter_map(|row| self.places.get(row).copied())
                // A relocated project's main checkout is also filed under
                // the project's key, where no worktree is.
                .filter(move |place| {
                    let row = project.worktrees.get(*place);
                    row.is_some_and(|row| row.path == path)
                })
        });
        project.worktrees.get(places.min()?)
    }
}

/// The deepest worktree of `projects`, or of the one `within` names, that
/// holds `directory`, and its project. Of several at one path it is the last.
/// This compares every worktree, which [`Cagents::listed_worktree_holding`]
/// rarely has to.
fn scan_worktrees_holding<'a>(
    projects: &'a [SidebarProject],
    within: Option<ProjectId>,
    directory: &Path,
) -> Option<(&'a SidebarProject, &'a SidebarWorktree)> {
    projects
        .iter()
        .filter(|project| within.is_none_or(|within| within == project.id))
        .flat_map(|project| project.worktrees.iter().map(move |row| (project, row)))
        .filter(|(_, row)| directory.starts_with(&row.path))
        .max_by_key(|(_, row)| row.path.components().count())
}

impl<'a> ResolveRoot<'a> for &'a WorktreePathIndex {
    fn resolve(&self, directory: &Path) -> Option<&'a Path> {
        let index: &'a WorktreePathIndex = self;
        nearest_root(directory, |ancestor| {
            index.roots.get(ancestor).map(PathBuf::as_path)
        })
    }
}

/// What opening a worktree says when the window can't hold it open. Only
/// removal holds a worktree exclusively, so a busy hold means it is going.
pub(super) fn worktree_hold_notice(error: std::io::Error) -> TransientNotice {
    let message = if error.kind() == std::io::ErrorKind::WouldBlock {
        "This worktree is being removed, so it can't be opened."
    } else {
        "Couldn't open this worktree. Try again."
    };
    TransientNotice::warning(Raised::Asked, message).with_cause(error)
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

/// Closes the saved row at `project`'s key, which stood for its main checkout
/// until that was found elsewhere and got a row of its own. The record stays,
/// so the panes that name the key still belong to this project.
pub(super) fn retired_key_row(project: &SidebarProject) -> Option<WorktreeState> {
    retired_main_row(project, &project.repository)
}

/// As [`retired_key_row`], for the row at `path`, where the main checkout no
/// longer is.
pub(super) fn retired_main_row(project: &SidebarProject, path: &Path) -> Option<WorktreeState> {
    let row = project.worktrees.iter().find(|row| row.path == path)?;
    Some(WorktreeState {
        id: row.id,
        project_id: project.id,
        generation: 0,
        path: row.path.clone(),
        branch: row.branch.clone(),
        existence: main_checkout_found(),
    })
}

fn main_checkout_found() -> Existence {
    project_ui::removed_existence("main checkout found in its own folder")
}

/// `project`'s main checkout as [`repository_load::saved_primary`] finds it
/// among the restored records still open.
pub(super) fn restored_primary(
    project: &ProjectState,
    worktrees: &[WorktreeState],
) -> Option<PathBuf> {
    repository_load::saved_primary(
        project,
        worktrees
            .iter()
            .filter(|row| row.project_id == project.id && row.existence.is_open())
            .map(|row| row.path.as_path()),
    )
}

/// As [`retired_key_row`], for the restored records of projects whose main
/// checkout already has a row, returning the ones that changed so they can be
/// saved.
pub(super) fn retire_key_rows(
    projects: &[ProjectState],
    worktrees: &mut [WorktreeState],
) -> Vec<WorktreeState> {
    projects
        .iter()
        .filter(|project| project.existence.is_open())
        .filter_map(|project| {
            restored_primary(project, worktrees)?;
            let row = worktrees.iter_mut().find(|row| {
                row.project_id == project.id
                    && row.existence.is_open()
                    && row.path == project.repository
            })?;
            row.existence = main_checkout_found();
            Some(row.clone())
        })
        .collect()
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
///
/// Of a project whose main checkout is kept apart from its Git directory, the
/// records close only beside one that is there for the main checkout, or for the
/// Git directory in its place. Without one, any of them may be the main
/// checkout's, which nothing else names, and a read of the project settles it.
pub(super) fn retire_missing_worktrees(
    projects: &[ProjectState],
    worktrees: &mut [WorktreeState],
) -> Vec<WorktreeState> {
    let unsettled: Vec<_> = projects
        .iter()
        .filter(|project| {
            let repository = project.repository.as_path();
            project.existence.is_open()
                && repository_load::keeps_git_directory_apart(project)
                && !worktrees.iter().any(|row| {
                    row.project_id == project.id
                        && row.existence.is_open()
                        && ((row.path == repository && worktree_directory_available(repository))
                            || crate::project_location::is_primary_checkout(&row.path, repository))
                })
        })
        .map(|project| project.id)
        .collect();
    worktrees
        .iter_mut()
        .filter(|worktree| {
            worktree.existence.is_open()
                && !worktree_directory_available(&worktree.path)
                && !unsettled.contains(&worktree.project_id)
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
                match card_directory(card) {
                    Some(directory) => {
                        worktree_root(directory, roots.iter().copied()).unwrap_or(directory)
                            == scope
                    }
                    // What was open in every folder isn't part of a bot's
                    // place.
                    None => bot_place::BotPlace::at(scope).is_none(),
                }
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
        carried: state.carried,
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
        chat_drafts_sending: HashMap::new(),
        chat_draft_models: HashMap::new(),
        chat_waiting_messages: HashMap::new(),
        chat_update_held: HashMap::new(),
        chat_unconfirmed: HashMap::new(),
        recovered_chat_prompts: Vec::new(),
        kept_chat_drafts: HashMap::new(),
        unsent_text: Default::default(),
        returned_chat_queues: Default::default(),
        drafted_chat_queues: Default::default(),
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
        bot_pages: Default::default(),
        bot_runs: Default::default(),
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
            self.channel_places
                .insert(id, self.workspace.resting_place());
        } else if let Some(path) = &self.active_workspace {
            self.worktree_places
                .insert(path.clone(), self.workspace.resting_place());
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
        if let Some(moved) = &mut self.channel_ui.strip_move {
            moved.note_opened(id, card);
        }
        let durable = Arc::make_mut(&mut self.durable);
        if let Some(channel) = durable.channels.iter_mut().find(|channel| channel.id == id) {
            if !channel.cards.contains(&card) {
                channel.cards.push(card);
            }
            channel.focused = Some(card);
        }
        // A directory under no listed row may lead into one by a link, which
        // decides whether the pane is marked as working elsewhere.
        if let Some(directory) = self.card_state(card).and_then(card_directory)
            && self.worktree_paths.row_of(directory).is_none()
        {
            let directory = directory.to_path_buf();
            self.resolve_pane_directory(&directory, crate::device::is_remote());
        }
    }

    /// The canonical form of a new pane's `directory`, read once and kept.
    fn resolve_pane_directory(&mut self, directory: &Path, remote: bool) -> Option<PathBuf> {
        if let Some(cached) = self
            .known_worktree_roots
            .cached_canonical(directory, remote)
        {
            return cached;
        }
        let resolved = resolve_local_alias(directory, remote);
        self.known_worktree_roots
            .record_directory_alias(directory.to_path_buf(), resolved.clone());
        resolved
    }

    /// The view a new terminal or conversation at `directory` opens in. A
    /// window showing a channel or a view keeps it, and the pane joins it
    /// beside the one the user opened it from, wherever it works (#6967):
    /// switching to the directory's view would hide the window's other
    /// panes behind a view the sidebar need not list. Workspace home keeps
    /// its panes too, and the new one with them, when no worktree claims
    /// the directory, as home keeps such panes. An empty window, or a pane
    /// that home cannot hold, opens the directory's view.
    ///
    /// `None` when the pane can't open now, which the window's notice explains.
    pub(super) fn new_pane_view(&mut self, directory: &Path) -> Option<Task<Message>> {
        let allow_channel_redirect = self.shared_views.creating_default.is_none();
        self.new_pane_view_with_redirect(directory, allow_channel_redirect)
    }

    pub(super) fn new_pane_view_with_redirect(
        &mut self,
        directory: &Path,
        allow_channel_redirect: bool,
    ) -> Option<Task<Message>> {
        if self.durable.active_channel.is_some() || self.slots_shown() {
            return Some(Task::none());
        }
        // A registered worktree's legacy strip (such as one opened to show
        // an adopted terminal) refuses new panes; enter its channel, taking
        // the panes on screen along, so the new pane opens beside them there
        // instead of failing (#7781). Automatic default/ephemeral panes stay
        // in the strip they were requested for.
        if let Some(active) = self.active_workspace.clone() {
            if allow_channel_redirect {
                return match self.open_checkout_channel_for_new_pane(&active) {
                    channel_ui::NewPanePlace::Shown => Some(Task::none()),
                    channel_ui::NewPanePlace::Channel(scope) => Some(scope),
                    channel_ui::NewPanePlace::Refused => None,
                };
            }
            return Some(Task::none());
        }
        if self.workspace.order().next().is_some() && self.worktree_scope_for(directory).is_none() {
            return Some(Task::none());
        }
        if allow_channel_redirect {
            match self.open_checkout_channel_for_new_pane(directory) {
                channel_ui::NewPanePlace::Shown => {}
                channel_ui::NewPanePlace::Channel(scope) => return Some(scope),
                channel_ui::NewPanePlace::Refused => return None,
            }
        }
        Some(self.select_worktree(directory.to_owned(), false))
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
            // A bot's place keeps what is opened there, as a channel does.
            kind if kind.is_utility() && bot_place::BotPlace::at(&view).is_some() => None,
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
            let resolved = self.resolve_pane_directory(&directory, remote);
            directory_owner(
                &self.known_worktree_roots,
                &self.worktree_paths,
                &directory,
                resolved,
            )
        });
        // A bot's folder is no project's, so what opens in its place is told by
        // what is recorded alone, though the folder is the place's own path.
        if owner.as_ref() != Some(&view) || bot_place::BotPlace::at(&view).is_some() {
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
            // that pane already holds it. A change nobody asked for chose
            // nothing, and gives it only where nothing in the window has it.
            return match self.workspace.focused() {
                Some(_) if self.shows_unasked().is_some() => {
                    self.focus_pane_keyboard_on_activation()
                }
                Some(card) if self.card_holds_keyboard(card) => {
                    self.focus_pane_keyboard_after_press(card)
                }
                _ => Task::none(),
            };
        }
        crate::ui_trace::opening("channel shown");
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
        let place = self.channel_places.get(&id).copied();
        self.read_only_history_workspace = None;
        let scope = self.install_workspace_scope(scoped, path, place, change);
        if promoted {
            self.persist();
        }
        // Its drafts may have waited since before a provider changed its models.
        Task::batch([scope, self.load_shown_draft_models()])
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
            .extend_from_paths(self.durable.cards.iter().filter_map(|card| {
                match &card.kind {
                    CardKind::Repository(view) => Some(view.worktree.as_path()),
                    // A project that holds the folders of bots doesn't
                    // hold their chats.
                    _ => card_directory(card)
                        .filter(|folder| crate::automations::folder_bot(folder).is_some()),
                }
            }));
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
        let repository_load_sequence = self.repository_load.sequence;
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
        self.repository_load
            .generations
            .get(&scope.project)
            .copied()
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
                || read.repository_load_sequence != self.repository_load.sequence)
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
                let missing_history =
                    self.history_workspace() == Some(selected) && worktree_is_missing(&active);
                self.unasked(|app| {
                    if missing_history {
                        app.show_worktree_strip(active, false, DurableChange::Content, true)
                    } else {
                        app.show_resolved_worktree(active, false, DurableChange::Content, protected)
                            .1
                    }
                })
            });
        let followed = self.adopt_strip_cards_and_follow();
        let followup = if std::mem::take(&mut self.channel_ui.queued_background_worktree_owners)
            && self.has_unresolved_ownership_paths(None)
        {
            self.start_background_owner_read()
        } else {
            Task::none()
        };
        Task::batch([task, followed, followup])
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

    /// Every open pane that belongs to a listed project, with the project: the
    /// one whose channel holds it, whose files or pull requests it shows, or
    /// whose folder or checkout is nearest above where it works. It reads
    /// nothing from disk, as a project's disk may be what can't be read.
    pub(super) fn open_project_panes(&self) -> impl Iterator<Item = (ProjectId, CardId)> + '_ {
        let channels: HashMap<CardId, ProjectId> = self
            .durable
            .channels
            .iter()
            .flat_map(|channel| channel.cards.iter().map(|card| (*card, channel.project_id)))
            .collect();
        let mut repositories: HashMap<&Path, ProjectId> = HashMap::new();
        // Its checkouts may never have been listed since the window opened.
        let mut roots: HashMap<&Path, ProjectId> = HashMap::new();
        for project in &self.sidebar_model.projects {
            repositories.insert(&project.repository, project.id);
            roots.entry(&project.repository).or_insert(project.id);
            if project.kind == ProjectKind::Git {
                roots
                    .entry(project.primary_worktree())
                    .or_insert(project.id);
            }
        }
        let holding = move |directory: &Path| {
            let listed = self.worktree_paths.row_above(directory);
            let root = directory
                .ancestors()
                .find_map(|ancestor| Some((ancestor, *roots.get(ancestor)?)));
            match (listed, root) {
                (Some((path, project, _)), Some((root, _)))
                    if path.as_os_str().len() >= root.as_os_str().len() =>
                {
                    Some(project)
                }
                (_, Some((_, project))) | (Some((_, project, _)), None) => Some(project),
                (None, None) => None,
            }
        };
        self.durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open() && !card.kind.is_utility())
            .filter_map(move |card| {
                let project = match (channels.get(&card.id), &card.kind) {
                    (Some(project), _) => *project,
                    (None, CardKind::Repository(view)) => view.project,
                    (None, CardKind::PullRequests(view)) => {
                        *repositories.get(view.repository.as_path())?
                    }
                    (None, _) => holding(
                        self.worktree_owners
                            .get(&card.id)
                            .or_else(|| self.durable.card_scopes.get(&card.id))
                            .map(PathBuf::as_path)
                            .or_else(|| card_directory(card))?,
                    )?,
                };
                Some((project, card.id))
            })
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
        // Only a project that can't be read offers to close its panes, and this
        // runs after nearly every update.
        let unreadable: HashSet<ProjectId> = self
            .sidebar_model
            .projects
            .iter()
            .filter(|project| project.unreachable.is_some())
            .map(|project| project.id)
            .collect();
        let unreadable_with_panes = if unreadable.is_empty() {
            BTreeSet::new()
        } else {
            self.open_project_panes()
                .map(|(project, _)| project)
                .filter(|project| unreadable.contains(project))
                .collect()
        };
        self.sidebar_state.set_worktrees_with_panes(worktrees);
        self.sidebar_state
            .set_unreadable_with_panes(unreadable_with_panes);
        self.sidebar_state.set_pane_checkouts(pane_checkouts);
        for (id, owner) in attention {
            self.sidebar_state.reattribute_card_attention(id, owner);
        }
        self.refresh_attention_projection();
        self.refresh_chat_rows(crate::chat::now_ms().unwrap_or_default());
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

    /// Where a session pane works, when that is another project than the one
    /// it is shown in, as "Works in api · main": a pane moved to another
    /// project's channel keeps its checkout (#6630), and one opened in
    /// another directory joins the view it was opened from (#6997). `channel`
    /// is the channel holding it, if any does. A checkout no listed project
    /// holds, such as one whose project has since closed, is named by its
    /// path once the project showing the pane has listed its own rows, so a
    /// list still loading never marks a pane that works at home. A folder has
    /// no rows to wait for. `None` for a pane working in the project it is
    /// shown in, and for a sign-in, an install or a clone, whose work is not
    /// in the folder they run in.
    pub(super) fn pane_works_elsewhere(
        &self,
        card: &CardState,
        channel: Option<&crate::model::ProjectChannel>,
    ) -> Option<String> {
        let directory = match &card.kind {
            CardKind::Terminal(session)
                if !crate::account::login::is_sign_in(&session.launch)
                    && !runs_errand(&session.launch) =>
            {
                &session.launch.working_directory
            }
            CardKind::Chat(session) => &session.launch.recipe.working_directory,
            _ => return None,
        };
        let shown_in = match channel {
            Some(channel) => channel.project_id,
            // Without a filing of its own it is shown where it works.
            None => self
                .worktree_paths
                .project_of(self.durable.card_scopes.get(&card.id)?)?,
        };
        let listed = self.worktree_paths.row_above(directory);
        // A shell may report its directory through a symbolic link, while
        // rows are listed by their real paths.
        let resolved = if listed.is_none() {
            self.known_worktree_roots
                .cached_canonical(directory, crate::device::is_remote())
                .flatten()
        } else {
            None
        };
        let found = listed.or_else(|| self.worktree_paths.row_above(resolved.as_deref()?));
        let Some((at, project, row)) = found else {
            let home = self.sidebar_model.project(shown_in)?;
            let is_folder = home.kind == ProjectKind::Folder;
            let outside = home.unreachable.is_none()
                && (is_folder || !home.worktrees.is_empty())
                && !(is_folder && directory.starts_with(&home.repository))
                && !home
                    .worktrees
                    .iter()
                    .any(|worktree| directory.starts_with(&worktree.path));
            if !outside {
                return None;
            }
            if let Some(closed_repo) = self.card_closed_project(card)
                && closed_repo != home.repository
            {
                let name = crate::workspace_model::repository_display_name(closed_repo, None);
                return Some(format!("Works in {name}, which is closed"));
            }
            return Some(format!(
                "Works in {}",
                crate::ui_controls::display_path(directory)
            ));
        };
        // A checkout two projects list is at home in either.
        if project == shown_in
            || self
                .worktree_paths
                .rows(at)
                .iter()
                .any(|(listed, _)| *listed == shown_in)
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

    /// The open agent record for terminal `card`, if any.
    pub(super) fn open_terminal_agent(
        &self,
        card: CardId,
        session: &TerminalSession,
    ) -> Option<&crate::agent_execution::Agent> {
        let managed = crate::model::AgentId::from_uuid(card.as_uuid());
        self.workspace_model.agents.iter().find(|agent| {
            !agent.closed
                && (agent.id == managed
                    || matches!(
                        &agent.session,
                        Some(crate::agent_execution::HostedSession::Terminal(hosted))
                            if hosted.id == session.id
                                || Some(hosted.id) == session.predecessor
                                || Some(hosted.id) == session.recovery_origin
                    )
                    || agent
                        .console
                        .as_ref()
                        .is_some_and(|console| console.id == session.id))
        })
    }

    /// The closed project repository that `card` works in, if any.
    pub(super) fn card_closed_project(&self, card: &CardState) -> Option<&Path> {
        let (agent_repo, directory) = match &card.kind {
            CardKind::Chat(session) => (
                self.open_agent(card.id, session)
                    .map(|agent| agent.spec.target.repository.as_path()),
                session.launch.recipe.working_directory.as_path(),
            ),
            CardKind::Terminal(session)
                if !crate::account::login::is_sign_in(&session.launch)
                    && !runs_errand(&session.launch) =>
            {
                (
                    self.open_terminal_agent(card.id, session)
                        .map(|agent| agent.spec.target.repository.as_path()),
                    session.launch.working_directory.as_path(),
                )
            }
            _ => return None,
        };
        if let Some(repository) = agent_repo
            && self
                .workspace_model
                .closed_projects
                .iter()
                .any(|closed| closed == repository)
        {
            return Some(repository);
        }
        let resolved = self
            .known_worktree_roots
            .cached_canonical(directory, crate::device::is_remote())
            .flatten();
        self.workspace_model
            .closed_projects
            .iter()
            .filter_map(|closed| {
                let root = crate::workspace_model::primary_checkout(closed);
                let matched = directory.starts_with(root)
                    || resolved
                        .as_deref()
                        .is_some_and(|canonical| canonical.starts_with(root));
                matched.then_some((root.as_os_str().len(), closed.as_path()))
            })
            .max_by_key(|(len, _)| *len)
            .map(|(_, path)| path)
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
        Some(self.nearest_worktree_root(directory).unwrap_or(directory))
    }

    /// The worktree root holding `directory`, for a single lookup: the
    /// deepest of the known roots, which can be thousands of deleted
    /// checkouts, and the worktrees listed now.
    pub(super) fn nearest_worktree_root<'a>(&'a self, directory: &'a Path) -> Option<&'a Path> {
        let known = nearest_root(directory, |ancestor| {
            self.known_worktree_roots
                .roots
                .get(ancestor)
                .map(PathBuf::as_path)
        });
        let listed = self
            .listed_worktree_holding(directory)
            .map(|(_, worktree)| worktree.path.as_path());
        worktree_root(directory, known.into_iter().chain(listed))
    }

    /// The deepest listed worktree that holds `directory`, and its project.
    pub(super) fn listed_worktree_holding(
        &self,
        directory: &Path,
    ) -> Option<(&SidebarProject, &SidebarWorktree)> {
        self.worktree_holding(None, directory)
    }

    /// The deepest of `project`'s worktrees that holds `directory`.
    pub(super) fn project_worktree_holding(
        &self,
        project: ProjectId,
        directory: &Path,
    ) -> Option<&SidebarWorktree> {
        self.worktree_holding(Some(project), directory)
            .map(|(_, worktree)| worktree)
    }

    /// Asked for what is on screen on every frame, so `directory`'s ancestors
    /// are looked up. Only while the rows differ from those last indexed,
    /// partway through an update, is every one compared with it.
    fn worktree_holding(
        &self,
        within: Option<ProjectId>,
        directory: &Path,
    ) -> Option<(&SidebarProject, &SidebarWorktree)> {
        let projects = &self.sidebar_model.projects;
        let index = &self.worktree_paths;
        if !index.describes(&self.known_worktree_roots, projects) {
            return scan_worktrees_holding(projects, within, directory);
        }
        let found = index.worktree_holding(projects, within, directory);
        #[cfg(all(test, debug_assertions))]
        {
            let ids = |found: Option<(&SidebarProject, &SidebarWorktree)>| {
                found.map(|(project, worktree)| (project.id, worktree.id))
            };
            let scanned = scan_worktrees_holding(projects, within, directory);
            assert_eq!(ids(found), ids(scanned), "{directory:?}");
        }
        found
    }

    /// The worktree or folder project listed at exactly `path`, as
    /// [`SidebarModel::worktree_at`] says it. Every inspector on screen asks
    /// several times on each frame.
    pub(super) fn worktree_at(&self, path: &Path) -> Option<ActiveWorktreeKey> {
        let projects = &self.sidebar_model.projects;
        let index = &self.worktree_paths;
        if !index.describes(&self.known_worktree_roots, projects) {
            return self.sidebar_model.worktree_at(path);
        }
        let found = index.worktree_at(projects, path);
        #[cfg(all(test, debug_assertions))]
        assert_eq!(found, self.sidebar_model.worktree_at(path), "{path:?}");
        found
    }

    /// The first project listing this exact checkout. A project folder
    /// takes precedence over its own row, but not an earlier project's row
    /// at the same path. A relocated Git directory is not a checkout.
    pub(super) fn checkout_project(
        &self,
        path: &Path,
    ) -> Option<(&SidebarProject, Option<&SidebarWorktree>)> {
        let listed = self.first_worktree_at(path);
        self.sidebar_model.projects.iter().find_map(|project| {
            if project.kind == ProjectKind::Folder && project.repository == path {
                return Some((project, None));
            }
            listed
                .filter(|(owner, _)| owner.id == project.id)
                .map(|(_, row)| (project, Some(row)))
        })
    }

    /// The first worktree at exactly `path` in Projects' order, and its
    /// project.
    pub(super) fn first_worktree_at(
        &self,
        path: &Path,
    ) -> Option<(&SidebarProject, &SidebarWorktree)> {
        let projects = &self.sidebar_model.projects;
        let index = &self.worktree_paths;
        let scan = || {
            projects.iter().find_map(|project| {
                let mut worktrees = project.worktrees.iter();
                let worktree = worktrees.find(|worktree| worktree.path == path)?;
                Some((project, worktree))
            })
        };
        if !index.describes(&self.known_worktree_roots, projects) {
            return scan();
        }
        let found = index.worktrees_at(projects, path).next();
        #[cfg(all(test, debug_assertions))]
        {
            let ids = |found: Option<(&SidebarProject, &SidebarWorktree)>| {
                found.map(|(project, worktree)| (project.id, worktree.id))
            };
            assert_eq!(ids(found), ids(scan()), "{path:?}");
        }
        found
    }

    /// The first of `project`'s worktrees at `checkout` or at a path known to
    /// lead there. The channels' rows ask on every projection, one after
    /// another, so while the rows differ from those last indexed the caller's
    /// `listed` keeps the project's paths between them.
    pub(super) fn project_worktree_at<'a>(
        &'a self,
        project: &'a SidebarProject,
        checkout: &Path,
        listed: &mut Option<HashMap<&'a Path, usize>>,
    ) -> Option<&'a SidebarWorktree> {
        let aliases = self.known_worktree_roots.aliases(checkout);
        let paths = || std::iter::once(checkout).chain(aliases.iter().map(PathBuf::as_path));
        let mut scan = || {
            let listed = listed.get_or_insert_with(|| {
                let rows = project.worktrees.iter().enumerate();
                rows.map(|(place, row)| (row.path.as_path(), place))
                    .collect()
            });
            let place = paths().filter_map(|path| listed.get(path)).min()?;
            project.worktrees.get(*place)
        };
        let index = &self.worktree_paths;
        if !index.describes(&self.known_worktree_roots, &self.sidebar_model.projects) {
            return scan();
        }
        let found = index.first_worktree_at(project, paths());
        #[cfg(all(test, debug_assertions))]
        assert_eq!(
            found.map(|row| row.id),
            scan().map(|row| row.id),
            "{checkout:?}"
        );
        found
    }

    /// Whether `directory` is in no project: a folder of its own, rather than
    /// one in a checkout that is or was listed. Until Projects has loaded (or
    /// already lists a checkout), nothing can be said to lie outside them.
    pub(super) fn lies_outside_projects(&self, directory: &Path) -> bool {
        let projects_known = !self.worktree_paths.first_row.is_empty()
            || (self.sidebar_model.data_state == crate::sidebar::SidebarDataState::Ready
                && !self.sidebar_model.awaiting_device);
        projects_known
            && self.listed_checkout_holding(directory).is_none()
            && self.worktree_paths.none_holds(directory, |path| {
                self.channel_ui.retired_worktree_projects.contains_key(path)
            })
    }

    /// The listed worktree, or folder project, that holds `directory`: the
    /// deepest one, so a worktree nested in another's checkout, as under
    /// `.worktrees/`, is the one a path inside it names.
    pub(super) fn listed_checkout_holding(&self, directory: &Path) -> Option<ActiveWorktreeKey> {
        let listed = self.listed_worktree_holding(directory);
        self.sidebar_model
            .projects
            .iter()
            .flat_map(|project| {
                let worktree = listed
                    .filter(|(owner, _)| owner.id == project.id)
                    .map(|(_, worktree)| project.key_of(worktree));
                project
                    .folder_key()
                    .filter(|folder| directory.starts_with(&folder.canonical_path))
                    .into_iter()
                    .chain(worktree)
            })
            .max_by_key(|key| key.canonical_path.components().count())
    }

    /// The roots a directory can be in, by path: those kept for the shared
    /// views, unless the rows or the known roots have changed since.
    pub(super) fn indexed_worktree_roots(&self) -> WorktreeRoots<'_> {
        self.kept_worktree_roots().map_or_else(
            || WorktreeRoots::new(self.worktree_root_candidates()),
            WorktreeRoots::indexed,
        )
    }

    /// [`Self::indexed_worktree_roots`], indexed once something is resolved.
    /// Panes with a recorded owner resolve nothing.
    pub(super) fn lazy_worktree_roots(&self) -> LazyWorktreeRoots<'_> {
        LazyWorktreeRoots {
            app: self,
            roots: std::cell::OnceCell::new(),
        }
    }

    fn listed_worktrees(&self) -> impl Iterator<Item = &Path> {
        self.sidebar_model.projects.iter().flat_map(|project| {
            project
                .worktrees
                .iter()
                .map(|worktree| worktree.path.as_path())
        })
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
            .chain(self.listed_worktrees())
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

    /// Opens the worktree at `path` as its row in `project` does.
    pub(super) fn open_project_worktree(
        &mut self,
        project: Option<ProjectId>,
        path: PathBuf,
    ) -> Task<Message> {
        let row = project
            .and_then(|id| self.sidebar_model.project(id))
            .and_then(|project| {
                let worktree = project
                    .worktrees
                    .iter()
                    .find(|worktree| worktree.path == path)?;
                Some(SidebarAction::OpenWorktree {
                    project_id: project.id,
                    worktree_id: worktree.id,
                    path: worktree.path.clone(),
                })
            });
        match row {
            Some(action) => self.dispatch(Message::Sidebar(action)),
            // A worktree the sidebar has not listed yet still opens.
            None => self.navigate_to_worktree(path, false),
        }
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
        if let Some(place) = bot_place::BotPlace::at(&path) {
            return (true, self.show_bot_strip(place, change));
        }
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
            Raised::Asked,
            "Choose an available worktree to start a chat.",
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
        mut create_if_empty: bool,
        change: DurableChange,
        protected: bool,
    ) -> (bool, Task<Message>) {
        if !protected && let Err(error) = self.worktree_protections.protect_next(&path) {
            // A folder that is gone can no longer be removed from under its
            // panes, and they must still open.
            if error.kind() != std::io::ErrorKind::NotFound || !self.legacy_strip_holds_panes(&path)
            {
                self.status = Some(worktree_hold_notice(error));
                return (false, Task::none());
            }
            // Nothing new can start there.
            create_if_empty = false;
        }
        (
            true,
            self.show_worktree_strip(path, create_if_empty, change, false),
        )
    }

    /// Goes to the strip of the main checkout at `path`, with whatever is
    /// open there, for a page that is about to open in it. Returns the
    /// strip's own path, or `None` where the window can't hold it open.
    pub(super) fn show_checkout_strip(&mut self, path: &Path) -> Option<(PathBuf, Task<Message>)> {
        let path = self
            .refresh_worktree_owners(Some(path))
            .expect("selected scope");
        // The page also shows that a folder is gone.
        if let Err(error) = self.worktree_protections.protect_next(&path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            self.status = Some(worktree_hold_notice(error));
            return None;
        }
        let shown = self.show_worktree_strip(path.clone(), false, DurableChange::Navigation, false);
        Some((path, shown))
    }

    pub(super) fn show_worktree_strip(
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
            self.worktree_places
                .insert(key.clone(), self.workspace.resting_place());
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
        let place = self.worktree_places.get(&path).copied();
        let scope = self.install_workspace_scope(scoped, path.clone(), place, change);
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
        place: Option<StripPlace>,
        change: DurableChange,
    ) -> Task<Message> {
        self.active_workspace = Some(path);
        // In the workspace, the scope is where the window returns, and the
        // strip shows the slots, with what the scope was opened for in the
        // focused one.
        if self.slots_ui.ready && self.slots_on() {
            // Set first: the slot an arrival replaces is the marked one.
            self.slots_ui.installed = true;
            // A channel or checkout opened with no open pane leaves the
            // slots as they were, which its opener then says.
            self.slots_ui.arrived_empty = self.slots_ui.arrival == Some(slots::Arrival::ScopeFocus)
                && !scoped
                    .focused
                    .is_some_and(|card| slots::card_is_open(&self.durable, card));
            let strip = self.slots_strip(scoped.focused);
            return self.install_slots_strip(strip, change);
        }
        self.slots_ui.installed = false;
        let strip = Self::rebuild_workspace(&scoped);
        self.input_focus.awaiting_pane =
            (strip.focused().is_none() && self.shows_unasked().is_none()).then(Instant::now);
        self.install_strip(strip, place, change)
    }

    /// Replaces the strip with `strip`, resting at `place` or else at its
    /// focused pane, and tells every pane whether it is now on screen.
    pub(super) fn install_strip(
        &mut self,
        strip: Workspace,
        place: Option<StripPlace>,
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
        // to a strip restores where it rested, unless the pane there has closed,
        // or this window explicitly switched here and the focused pane would be
        // unmounted (offscreen), where it cannot take keyboard focus.
        let revealed = self.workspace.camera().target();
        if !place.is_some_and(|place| self.workspace.rest_at_place(place)) {
            self.workspace.rest_at(revealed);
        }
        if self.shows_unasked().is_none()
            && let Some(focused) = self.workspace.focused()
            && !self
                .workspace
                .visibility(focused)
                .is_some_and(VisibilityClass::is_mounted)
        {
            self.workspace.rest_at(revealed);
        }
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

    /// Whether the strip goes straight to where it is heading rather than
    /// slide there. Nothing of a strip `installed` by this update was drawn
    /// before, so what else the update did there, such as going to a pane
    /// chosen in the sidebar, has nowhere to slide from. With `reduced_motion`
    /// nothing slides.
    pub(super) fn strip_rests_at_once(&self, installed: bool, reduced_motion: bool) -> bool {
        (installed || reduced_motion) && self.workspace.is_animating()
    }

    /// Ends whatever slides in the strip, with its panes where they belong.
    pub(super) fn rest_strip(&mut self) -> Task<Message> {
        let resting = self.workspace.resting_offset();
        let update = self.workspace.rest_at(resting);
        self.apply_viewport(update, true, DurableChange::None)
    }

    /// Where a new terminal or conversation opens: the focused terminal's
    /// directory, then the channel's or worktree's, then the focused pane's.
    /// Each is saved or reported data, so a device window uses them as they
    /// are; it falls back to the device's home.
    pub(super) fn terminal_directory(&self) -> Option<PathBuf> {
        self.scoped_directory()
            .or_else(|| crate::device::home().cloned())
    }

    pub(super) fn scoped_directory(&self) -> Option<PathBuf> {
        // In the workspace, the marked slot's pane stands for the scope: a
        // new pane joins its channel, or its worktree, not the place the
        // window returns to.
        let slots = self.slots_shown();
        let focused = if slots {
            self.slots_target()
        } else {
            self.workspace.focused()
        };
        if let Some(path) = focused.and_then(|card| self.terminal_ui.working_directories.get(&card))
        {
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
        if let Some(place) = self.shown_bot_place() {
            return self.bot_place_directory().or_else(|| {
                (place != bot_place::BotPlace::Shared)
                    .then(|| channel.and_then(|channel| self.channel_directory(channel)))
                    .flatten()
            });
        }
        if let Some(path) = channel
            .and_then(|channel| self.channel_directory(channel))
            .or_else(|| self.active_workspace.clone().filter(|_| !slots))
        {
            return Some(path);
        }
        let card = focused.and_then(|id| self.card_state(id))?;
        let directory = card_directory(card)?;
        let worktree = self.listed_worktree_holding(directory);
        Some(worktree.map_or_else(|| directory.to_path_buf(), |(_, row)| row.path.clone()))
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
                let root = project.primary_worktree();
                if !removed.starts_with(root)
                    && !removed.starts_with(&project.repository)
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
        self.settle_bot_panes();
        // At startup these roots come from every catalog record, including
        // retired ones. Check that evidence before directory-bearing panes add
        // inferred roots: a live unregistered launch directory remains valid.
        let removed_scope = self.durable.active_worktree.clone().filter(|scope| {
            // A bot's strip needs no folder.
            if bot_place::BotPlace::at(scope).is_some() {
                return false;
            }
            let catalogued = self.known_worktree_roots.contains(scope);
            (!worktree_directory_available(scope) && (has_saved_view || catalogued))
                // A Git directory whose checkout was found gives way to it.
                || (catalogued
                    && self
                        .worktree_at(scope)
                        .is_none_or(|key| key.canonical_path != *scope))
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
        let slots = if self.slots_ui.ready && self.slots_on() {
            self.install_slots()
        } else {
            self.slots_ui.installed = false;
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
    /// chooses it before its controls act, and so does one opened with a
    /// shortcut, even where only the pointer had focused the pane. One opened
    /// from the sidebar or a menu opens beside the pane the person was
    /// working in, not one the pointer crossed on its way there; see
    /// [`Self::placement_anchor`].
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
mod tests;
