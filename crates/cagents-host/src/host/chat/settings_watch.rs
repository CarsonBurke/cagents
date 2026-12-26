//! Watches Claude Code settings files for attached Claude conversations and
//! sends [`chat::Command::RefreshPermissions`] when a relevant file changes,
//! so open permissions pickers update live even when edited inside the app
//! (for example in a split terminal, Repository editor, or another agent pane)
//! without requiring window focus or visibility changes (#8249).

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak, mpsc},
};

use cagents::path_watch::PathWatcher;
use cagents_chat_host::chat::runtime::Handle;
use notify::{Event, EventKind, EventKindMask, RecursiveMode, Watcher as _};

use crate::{
    chat,
    model::{LaunchRecipe, TerminalId},
};

/// Directories and files that affect one Claude conversation's permission
/// settings (user, project, local, and managed).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WatchTargets {
    /// Exact settings files to react to (`settings.json`, `settings.local.json`,
    /// `managed-settings.json`).
    files: BTreeSet<PathBuf>,
    /// Directories whose direct `*.json` children (non-dotfiles) are managed
    /// drop-ins (`managed-settings.d`).
    drop_in_dirs: BTreeSet<PathBuf>,
    /// Target directories that hold the settings files or drop-ins (may not
    /// exist yet when the conversation attaches).
    target_dirs: BTreeSet<PathBuf>,
}

impl WatchTargets {
    pub(super) fn for_claude(
        working_directory: &Path,
        env: &BTreeMap<String, String>,
        unset_env: &BTreeSet<String>,
        managed_dir: &Path,
    ) -> Self {
        let mut files = BTreeSet::new();
        let mut drop_in_dirs = BTreeSet::new();
        let mut target_dirs = BTreeSet::new();

        let lookup = |name: &str| -> Option<String> {
            if let Some(value) = env.get(name) {
                return (!value.is_empty()).then(|| value.clone());
            }
            if unset_env.contains(name) {
                return None;
            }
            std::env::var(name).ok().filter(|value| !value.is_empty())
        };

        // User settings: $CLAUDE_CONFIG_DIR or $HOME/.claude.
        let user_dir = lookup("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .map(|dir| {
                if dir.is_relative() && !working_directory.as_os_str().is_empty() {
                    working_directory.join(dir)
                } else {
                    dir
                }
            })
            .or_else(|| lookup("HOME").map(|home| PathBuf::from(home).join(".claude")))
            .or_else(|| directories::BaseDirs::new().map(|dirs| dirs.home_dir().join(".claude")));
        if let Some(dir) = user_dir {
            files.insert(dir.join("settings.json"));
            files.insert(dir.join("settings.local.json"));
            target_dirs.insert(dir);
        }

        // Project & local settings: <working_directory>/.claude/{settings,settings.local}.json.
        if !working_directory.as_os_str().is_empty() {
            let project_claude = working_directory.join(".claude");
            files.insert(project_claude.join("settings.json"));
            files.insert(project_claude.join("settings.local.json"));
            target_dirs.insert(project_claude);
        }

        // Managed settings: <managed>/managed-settings.json and <managed>/managed-settings.d/*.json.
        if !managed_dir.as_os_str().is_empty() {
            let drop_ins = managed_dir.join("managed-settings.d");
            files.insert(managed_dir.join("managed-settings.json"));
            drop_in_dirs.insert(drop_ins.clone());
            target_dirs.insert(managed_dir.to_path_buf());
            target_dirs.insert(drop_ins);
        }

        Self {
            files,
            drop_in_dirs,
            target_dirs,
        }
    }

    /// Directories to watch with `PathWatcher` right now: each existing target
    /// directory, plus the immediate parent directory for any target directory
    /// that does not exist yet so creating `.claude/` or `managed-settings.d/`
    /// is detected and promoted.
    fn watch_dirs(&self) -> BTreeSet<PathBuf> {
        let mut dirs = BTreeSet::new();
        for dir in &self.target_dirs {
            if dir.is_dir() {
                dirs.insert(canonical_or_owned(dir));
            } else if let Some(parent) = dir.parent()
                && parent.is_dir()
            {
                dirs.insert(canonical_or_owned(parent));
            }
        }
        dirs
    }

    fn matches_path(&self, path: &Path) -> bool {
        let candidate = canonical_parent_join(path);
        if self
            .files
            .iter()
            .any(|file| canonical_parent_join(file) == candidate)
        {
            return true;
        }
        if let Some(parent) = candidate.parent()
            && self
                .drop_in_dirs
                .iter()
                .any(|dir| canonical_or_owned(dir) == parent)
            && candidate
                .file_name()
                .is_some_and(|name| !name.as_encoded_bytes().starts_with(b"."))
            && candidate.extension().is_some_and(|ext| ext == "json")
        {
            return true;
        }
        // Creating, removing, or renaming one of the target directories (for
        // example `<project>/.claude` or `managed-settings.d`) means settings
        // files may have just appeared or disappeared inside it.
        self.target_dirs
            .iter()
            .any(|dir| canonical_parent_join(dir) == candidate)
    }
}

fn claude_managed_directory() -> PathBuf {
    if cfg!(target_os = "macos") {
        PathBuf::from("/Library/Application Support/ClaudeCode")
    } else {
        PathBuf::from("/etc/claude-code")
    }
}

fn canonical_or_owned(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Canonicalize the existing parent directory while keeping the final filename,
/// so symlinked temp directories (e.g. `/var` -> `/private/var` on macOS) match
/// `notify` event paths even for files that do not exist yet or were just removed.
fn canonical_parent_join(path: &Path) -> PathBuf {
    let Some(name) = path.file_name() else {
        return canonical_or_owned(path);
    };
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => canonical_or_owned(parent).join(name),
        _ => path.to_path_buf(),
    }
}

type Trigger = Arc<dyn Fn(TerminalId, Option<&Handle>) + Send + Sync>;

struct Entry {
    handle: Option<Handle>,
    targets: WatchTargets,
    watched_dirs: BTreeSet<PathBuf>,
}

struct Inner {
    watcher: Option<PathWatcher>,
    entries: HashMap<TerminalId, Entry>,
    dir_refs: HashMap<PathBuf, usize>,
    managed_dir: PathBuf,
    trigger: Trigger,
}

/// Shared host-level watcher for Claude settings files across all attached
/// Claude conversations. Lazily starts a single [`PathWatcher`] and refresh
/// worker thread on the first attached Claude chat, and tears both down as
/// soon as the last watched chat detaches or the host shuts down.
pub(in crate::host) struct Watcher {
    inner: Mutex<Inner>,
}

impl Watcher {
    pub(in crate::host) fn new() -> Arc<Self> {
        Self::with_trigger(
            claude_managed_directory(),
            Arc::new(|_id, handle| {
                if let Some(handle) = handle
                    && handle.provider_running()
                {
                    let _ = handle.try_command(chat::Command::RefreshPermissions);
                }
            }),
        )
    }

    fn with_trigger(managed_dir: PathBuf, trigger: Trigger) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Inner {
                watcher: None,
                entries: HashMap::new(),
                dir_refs: HashMap::new(),
                managed_dir,
                trigger,
            }),
        })
    }

    /// Watch Claude settings files for `chat_id` while it has subscribers.
    /// Safe to call repeatedly for the same chat; fails open on watcher errors.
    pub(in crate::host) fn watch(
        self: &Arc<Self>,
        chat_id: TerminalId,
        handle: Handle,
        recipe: &LaunchRecipe,
    ) {
        if handle.is_read_only_history() || !handle.provider_running() {
            return;
        }
        let mut env = recipe.environment.clone();
        env.extend(handle.execution_environment().0);
        self.register(
            chat_id,
            Some(handle),
            &recipe.working_directory,
            &env,
            &recipe.unset_environment,
        );
    }

    fn register(
        self: &Arc<Self>,
        chat_id: TerminalId,
        handle: Option<Handle>,
        working_directory: &Path,
        env: &BTreeMap<String, String>,
        unset_env: &BTreeSet<String>,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let targets =
            WatchTargets::for_claude(working_directory, env, unset_env, &inner.managed_dir);
        let desired_dirs = targets.watch_dirs();
        if desired_dirs.is_empty() {
            return;
        }
        if inner.watcher.is_none() {
            match start_watcher(Arc::downgrade(self)) {
                Ok(watcher) => inner.watcher = Some(watcher),
                Err(error) => {
                    tracing::warn!(%error, "could not start Claude settings watcher");
                    return;
                }
            }
        }
        let previous_dirs = inner
            .entries
            .remove(&chat_id)
            .map(|entry| entry.watched_dirs)
            .unwrap_or_default();
        let watched_dirs = acquire_dirs(&mut inner, desired_dirs);
        release_dirs(&mut inner, &previous_dirs);
        inner.entries.insert(
            chat_id,
            Entry {
                handle,
                targets,
                watched_dirs,
            },
        );
    }

    /// Stop watching Claude settings files for `chat_id`.
    pub(in crate::host) fn unwatch(&self, chat_id: TerminalId) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = inner.entries.remove(&chat_id) {
            release_dirs(&mut inner, &entry.watched_dirs);
        }
        if inner.entries.is_empty() {
            inner.watcher = None;
            inner.dir_refs.clear();
        }
    }

    /// Drop all watches (for example during host shutdown).
    pub(in crate::host) fn clear(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.entries.clear();
        inner.dir_refs.clear();
        inner.watcher = None;
    }

    fn handle_batch(&self, events: Vec<notify::Result<Event>>) {
        let mut rescan = false;
        let mut paths = Vec::new();
        for event in events {
            match event {
                Ok(event) => {
                    if !is_change_event(&event) {
                        continue;
                    }
                    if event.need_rescan() {
                        rescan = true;
                    } else {
                        paths.extend(event.paths);
                    }
                }
                Err(error) => {
                    tracing::debug!(%error, "Claude settings watcher error");
                    rescan = true;
                }
            }
        }
        if !rescan && paths.is_empty() {
            return;
        }

        let (trigger, to_notify) = {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let mut dead = Vec::new();
            let mut matched: Vec<(TerminalId, Option<Handle>)> = Vec::new();
            let mut dir_updates: Vec<(TerminalId, BTreeSet<PathBuf>)> = Vec::new();

            for (&chat_id, entry) in &inner.entries {
                if let Some(handle) = &entry.handle
                    && !handle.provider_running()
                {
                    dead.push(chat_id);
                    continue;
                }
                let hit = rescan || paths.iter().any(|path| entry.targets.matches_path(path));
                if hit {
                    matched.push((chat_id, entry.handle.clone()));
                    let desired = entry.targets.watch_dirs();
                    if desired != entry.watched_dirs {
                        dir_updates.push((chat_id, desired));
                    }
                }
            }

            for chat_id in dead {
                if let Some(entry) = inner.entries.remove(&chat_id) {
                    release_dirs(&mut inner, &entry.watched_dirs);
                }
            }

            // If a target directory (such as `<project>/.claude`) was just
            // created or removed, promote/demote its directory watches.
            for (chat_id, desired) in dir_updates {
                let Some(previous) = inner
                    .entries
                    .get(&chat_id)
                    .map(|entry| entry.watched_dirs.clone())
                else {
                    continue;
                };
                let updated = acquire_dirs(&mut inner, desired);
                release_dirs(&mut inner, &previous);
                if let Some(entry) = inner.entries.get_mut(&chat_id) {
                    entry.watched_dirs = updated;
                }
            }

            if inner.entries.is_empty() {
                inner.watcher = None;
                inner.dir_refs.clear();
            }

            (inner.trigger.clone(), matched)
        };

        for (chat_id, handle) in to_notify {
            trigger(chat_id, handle.as_ref());
        }
    }
}

fn acquire_dirs(inner: &mut Inner, desired: BTreeSet<PathBuf>) -> BTreeSet<PathBuf> {
    let Inner {
        watcher, dir_refs, ..
    } = inner;
    let mut watched = BTreeSet::new();
    for dir in desired {
        let count = dir_refs.entry(dir.clone()).or_insert(0);
        if *count == 0
            && let Some(watcher) = watcher.as_mut()
            && let Err(error) = watcher.watch(&dir, RecursiveMode::NonRecursive)
        {
            tracing::debug!(
                %error,
                path = %dir.display(),
                "could not watch Claude settings directory"
            );
            dir_refs.remove(&dir);
            continue;
        }
        *count += 1;
        watched.insert(dir);
    }
    watched
}

fn release_dirs(inner: &mut Inner, dirs: &BTreeSet<PathBuf>) {
    for dir in dirs {
        let remove = if let Some(count) = inner.dir_refs.get_mut(dir) {
            *count = count.saturating_sub(1);
            *count == 0
        } else {
            false
        };
        if remove {
            inner.dir_refs.remove(dir);
            if let Some(watcher) = inner.watcher.as_mut() {
                let _ = watcher.unwatch(dir);
            }
        }
    }
}

fn is_change_event(event: &Event) -> bool {
    if event.need_rescan() {
        return true;
    }
    matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) | EventKind::Any
    )
}

/// Start one `PathWatcher` whose callback only forwards events into a
/// dedicated worker thread so the shared `PathWatcher` event thread never
/// blocks on mutexes, watch updates, or retained-actor RPCs.
fn start_watcher(weak: Weak<Watcher>) -> notify::Result<PathWatcher> {
    let (tx, rx) = mpsc::channel::<notify::Result<Event>>();
    let watcher = PathWatcher::new(
        move |event| {
            let _ = tx.send(event);
        },
        notify::Config::default()
            .with_event_kinds(EventKindMask::CORE - EventKindMask::MODIFY_META),
    )?;
    if let Err(error) = std::thread::Builder::new()
        .name("claude-settings-watch".into())
        .spawn(move || {
            while let Ok(first) = rx.recv() {
                let mut batch = vec![first];
                while let Ok(next) = rx.try_recv() {
                    batch.push(next);
                }
                let Some(watcher) = weak.upgrade() else {
                    break;
                };
                watcher.handle_batch(batch);
            }
        })
    {
        return Err(notify::Error::io(error));
    }
    Ok(watcher)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn test_watcher(managed: &Path) -> (Arc<Watcher>, crossbeam_channel::Receiver<TerminalId>) {
        let (tx, rx) = crossbeam_channel::unbounded();
        let watcher = Watcher::with_trigger(
            managed.to_path_buf(),
            Arc::new(move |id, _| {
                let _ = tx.send(id);
            }),
        );
        (watcher, rx)
    }

    fn wait_for(rx: &crossbeam_channel::Receiver<TerminalId>, expected: TerminalId) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) {
            match rx.recv_timeout(remaining) {
                Ok(id) if id == expected => return,
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        panic!("timed out waiting for Claude settings refresh for {expected}");
    }

    fn drain(rx: &crossbeam_channel::Receiver<TerminalId>) {
        while rx.try_recv().is_ok() {}
    }

    #[test]
    fn watches_project_local_user_and_managed_claude_settings_files() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let user_dir = root.path().join("user-claude");
        let managed_dir = root.path().join("managed");
        let managed_drop_ins = managed_dir.join("managed-settings.d");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&user_dir).unwrap();
        std::fs::create_dir_all(&managed_drop_ins).unwrap();

        let (watcher, rx) = test_watcher(&managed_dir);
        let chat_id = TerminalId::new();
        let mut env = BTreeMap::new();
        env.insert(
            "CLAUDE_CONFIG_DIR".into(),
            user_dir.to_string_lossy().into_owned(),
        );
        watcher.register(chat_id, None, &project, &env, &BTreeSet::new());

        // FSEvents on macOS can deliver directory creation events from the
        // fixture setup above after the stream starts; drain them before
        // checking unrelated file writes.
        #[cfg(target_os = "macos")]
        {
            std::thread::sleep(Duration::from_millis(300));
            drain(&rx);
        }

        // Unrelated file in project root must not trigger a refresh.
        std::fs::write(project.join("README.md"), "hello").unwrap();
        assert!(
            rx.recv_timeout(Duration::from_millis(150)).is_err(),
            "unrelated project files must not trigger RefreshPermissions"
        );

        // Creating `<project>/.claude` and writing `settings.json` after attach
        // must promote the directory watch and trigger a refresh.
        let project_claude = project.join(".claude");
        std::fs::create_dir_all(&project_claude).unwrap();
        std::fs::write(
            project_claude.join("settings.json"),
            r#"{"permissions":{}}"#,
        )
        .unwrap();
        wait_for(&rx, chat_id);
        std::thread::sleep(Duration::from_millis(50));
        drain(&rx);

        // Editing `<project>/.claude/settings.local.json` triggers a refresh.
        std::fs::write(
            project_claude.join("settings.local.json"),
            r#"{"permissions":{"allow":["Bash(git status)"]}}"#,
        )
        .unwrap();
        wait_for(&rx, chat_id);
        std::thread::sleep(Duration::from_millis(50));
        drain(&rx);

        // Editing user `$CLAUDE_CONFIG_DIR/settings.json` triggers a refresh.
        std::fs::write(user_dir.join("settings.json"), r#"{"permissions":{}}"#).unwrap();
        wait_for(&rx, chat_id);
        std::thread::sleep(Duration::from_millis(50));
        drain(&rx);

        // Editing managed drop-in JSON triggers a refresh.
        std::fs::write(
            managed_drop_ins.join("01-policy.json"),
            r#"{"permissions":{}}"#,
        )
        .unwrap();
        wait_for(&rx, chat_id);
        std::thread::sleep(Duration::from_millis(50));
        drain(&rx);

        // After detaching (unwatch), further edits must not trigger anything.
        watcher.unwatch(chat_id);
        std::fs::write(
            project_claude.join("settings.json"),
            r#"{"permissions":{"allow":["Read"]}}"#,
        )
        .unwrap();
        assert!(
            rx.recv_timeout(Duration::from_millis(150)).is_err(),
            "unwatched chat must stop receiving refreshes"
        );
    }
}
