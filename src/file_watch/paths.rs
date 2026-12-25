//! One watch subscription for open documents and listed folders. No scans or
//! timer.
//! Parent/ancestor watches survive atomic saves and missing path components.
use notify::{Event, EventKind, RecursiveMode, Watcher};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak, mpsc},
};

use super::Target;

/// Reports that some of its targets changed, by calling its `wake`.
#[derive(Clone)]
pub struct PathWatch(Arc<State>);
struct State {
    id: uuid::Uuid,
    /// Runs on the watching thread, so it may only signal.
    wake: Box<dyn Fn() + Send + Sync>,
    status: Mutex<Status>,
}
#[derive(Debug, Default)]
struct Status {
    revision: u64,
    unwatched: Unwatched,
}
/// Whose changes go unnoticed, and why.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Unwatched {
    every: Option<String>,
    some: BTreeMap<Target, String>,
}
impl Unwatched {
    fn every(reason: String) -> Self {
        Self {
            every: Some(reason),
            some: BTreeMap::new(),
        }
    }
}
impl State {
    fn signal(&self, unwatched: Unwatched) {
        let mut status = self.status.lock().unwrap_or_else(|p| p.into_inner());
        status.revision = status.revision.wrapping_add(1);
        status.unwatched = unwatched;
        drop(status);
        (self.wake)();
    }
}
impl std::fmt::Debug for PathWatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("PathWatch")
            .field(&self.0.id)
            .finish()
    }
}
impl Drop for State {
    fn drop(&mut self) {
        if let Some(service) = SERVICE.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            let _ = service.send(Command::Remove(self.id));
        }
    }
}
impl PathWatch {
    /// `wake` must only signal: it runs on the thread every watch shares.
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(State {
            id: uuid::Uuid::new_v4(),
            wake: Box::new(wake),
            status: Mutex::new(Status::default()),
        }))
    }
    pub fn id(&self) -> uuid::Uuid {
        self.0.id
    }
    pub fn revision(&self) -> u64 {
        self.0
            .status
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .revision
    }
    fn unwatched(&self) -> Unwatched {
        let status = self.0.status.lock().unwrap_or_else(|p| p.into_inner());
        status.unwatched.clone()
    }
    /// Why changes to some of its targets go unnoticed, if they do.
    pub fn error(&self) -> Option<String> {
        let Unwatched { every, some } = self.unwatched();
        every.or_else(|| some.into_values().next())
    }
    /// Why changes to `target` go unnoticed, if they do.
    pub fn error_of(&self, target: &Target) -> Option<String> {
        let Unwatched { every, mut some } = self.unwatched();
        every.or_else(|| some.remove(target))
    }
    /// None of its targets is watched.
    fn failed(&self, reason: String) {
        let unwatched = Unwatched::every(reason);
        if self.unwatched() != unwatched {
            self.0.signal(unwatched);
        }
    }
    /// Watches `targets` in place of those before, and returns once it does:
    /// a read that follows sees every change that isn't reported. Only files
    /// and folders; whoever watches a checkout does that by other means.
    pub fn arm(&self, targets: Vec<Target>) {
        let service = {
            let mut slot = SERVICE.lock().unwrap_or_else(|p| p.into_inner());
            if slot.is_none() {
                match start() {
                    Ok(service) => *slot = Some(service),
                    Err(error) => {
                        self.failed(error);
                        return;
                    }
                }
            }
            slot.as_ref().unwrap().clone()
        };
        let (reply, response) = mpsc::sync_channel(1);
        let result = service
            .send(Command::Register(Arc::downgrade(&self.0), targets, reply))
            .map_err(|error| error.to_string())
            .and_then(|()| response.recv().map_err(|error| error.to_string()));
        if let Err(error) = result {
            // A terminated coordinator must be restartable on explicit retry.
            *SERVICE.lock().unwrap_or_else(|p| p.into_inner()) = None;
            self.failed(error);
        }
    }
}
static SERVICE: Mutex<Option<mpsc::Sender<Command>>> = Mutex::new(None);
enum Command {
    Register(Weak<State>, Vec<Target>, mpsc::SyncSender<()>),
    Remove(uuid::Uuid),
    Events,
    #[cfg(all(any(test, feature = "test-support"), target_os = "linux"))]
    InspectNativeWatches(PathBuf, mpsc::SyncSender<usize>),
}

/// Samples the kernel between coordinator operations. A test thread reading
/// fdinfo directly can otherwise catch a rebuild between unwatch and watch.
#[cfg(all(any(test, feature = "test-support"), target_os = "linux"))]
pub fn native_watch_count(path: &Path) -> usize {
    let service = SERVICE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .expect("document watch service is running")
        .clone();
    let (reply, response) = mpsc::sync_channel(1);
    service
        .send(Command::InspectNativeWatches(path.to_owned(), reply))
        .expect("document watch service accepts inspection");
    response
        .recv()
        .expect("document watch inspection completed")
}

#[cfg(all(any(test, feature = "test-support"), target_os = "linux"))]
fn count_kernel_watches(path: &Path) -> usize {
    use std::os::unix::fs::MetadataExt;

    let inode = path.metadata().unwrap().ino();
    std::fs::read_dir("/proc/self/fdinfo")
        .unwrap()
        .filter_map(Result::ok)
        .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
        .map(|text| {
            text.lines()
                .filter(|line| {
                    line.starts_with("inotify wd:")
                        && line.split_whitespace().any(|part| {
                            part.strip_prefix("ino:")
                                .and_then(|value| u64::from_str_radix(value, 16).ok())
                                == Some(inode)
                        })
                })
                .count()
        })
        .sum()
}

#[derive(Default)]
struct Pending {
    queued: bool,
    events: Vec<Event>,
    fault: Option<String>,
    overflow: bool,
}
struct Entry {
    state: Weak<State>,
    targets: Vec<Target>,
    matched: Vec<Matched>,
}
/// A target as a watched directory's events name it.
struct Matched {
    path: PathBuf,
    /// Its entries coming and going count too.
    folder: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum DirectoryKey {
    #[cfg(unix)]
    Native(u64, u64),
    #[cfg(not(unix))]
    Path(PathBuf),
}
fn directory_key(path: &Path) -> Option<DirectoryKey> {
    let metadata = path.metadata().ok().filter(|metadata| metadata.is_dir())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(DirectoryKey::Native(metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        Some(DirectoryKey::Path(path.canonicalize().ok()?))
    }
}
struct Directory {
    path: PathBuf,
    /// Each watch that needs it, and which of its targets does.
    owners: BTreeSet<(uuid::Uuid, usize)>,
}
fn plan(
    entries: &mut BTreeMap<uuid::Uuid, Entry>,
    registered: &BTreeMap<DirectoryKey, PathBuf>,
) -> BTreeMap<DirectoryKey, Directory> {
    let mut desired: BTreeMap<DirectoryKey, Directory> = BTreeMap::new();
    for (&id, entry) in entries {
        entry.matched.clear();
        for (index, target) in entry.targets.iter().enumerate() {
            let (target, folder) = match target {
                Target::File(path) => (path, false),
                Target::Folder(path) => (path, true),
                Target::Checkout(_) => continue,
            };
            // A folder's own watch reports its entries.
            for ancestor in target.ancestors().skip(usize::from(!folder)) {
                let Ok(canonical) = ancestor.canonicalize() else {
                    continue;
                };
                let Some(key) = directory_key(&canonical) else {
                    continue;
                };
                // notify indexes native descriptors by path: two aliases of
                // one directory would steal routing and unwatch each other.
                // Keep one representative per physical directory, including
                // bind mounts, and project every owner's path onto it.
                let representative = registered
                    .get(&key)
                    .filter(|path| directory_key(path).as_ref() == Some(&key))
                    .cloned()
                    .unwrap_or(canonical);
                let directory = desired.entry(key).or_insert_with(|| Directory {
                    path: representative,
                    owners: BTreeSet::new(),
                });
                directory.owners.insert((id, index));
                if let Ok(suffix) = target.strip_prefix(ancestor) {
                    entry.matched.push(Matched {
                        path: directory.path.join(suffix),
                        folder,
                    });
                }
            }
        }
    }
    desired
}
fn relevant(event: &Event, targets: &[Matched]) -> bool {
    use notify::event::ModifyKind;
    let entries_moved = !matches!(
        event.kind,
        EventKind::Access(_) | EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Metadata(_))
    );
    event.need_rescan()
        || event.paths.iter().any(|path| {
            targets.iter().any(|target| {
                target.path.starts_with(path)
                    || (target.folder
                        && entries_moved
                        && path.parent() == Some(target.path.as_path()))
            })
        })
}
fn start() -> Result<mpsc::Sender<Command>, String> {
    let (sender, commands) = mpsc::channel();
    let wake = sender.clone();
    std::thread::Builder::new()
        .name("document-watch".into())
        .spawn(move || run(commands, wake))
        .map_err(|error| error.to_string())?;
    Ok(sender)
}
fn run(commands: mpsc::Receiver<Command>, wake: mpsc::Sender<Command>) {
    let pending = Arc::new(Mutex::new(Pending::default()));
    let create = || {
        let pending = pending.clone();
        let wake = wake.clone();
        // Reads of a watched directory's other files, by Git status or a
        // build, would otherwise wake this thread only to be discarded: ask
        // the kernel for changes and completed writes alone.
        crate::path_watch::PathWatcher::new(
            move |event: notify::Result<Event>| {
                if event.as_ref().is_ok_and(|event| {
                    !event.need_rescan()
                        && matches!(event.kind,
                EventKind::Access(kind) if !matches!(kind,
                    notify::event::AccessKind::Close(notify::event::AccessMode::Write)))
                }) {
                    return;
                }
                let mut pending = pending.lock().unwrap_or_else(|p| p.into_inner());
                let event = match event {
                    Err(error)
                        if matches!(error.kind, notify::ErrorKind::WatchNotFound)
                            && !error.paths.is_empty() =>
                    {
                        // A moved ancestor can retire a descendant's watch.
                        // Reconcile that subtree like a removal so sibling
                        // documents keep their existing watches and status.
                        let mut event =
                            Event::new(EventKind::Remove(notify::event::RemoveKind::Any));
                        event.paths = error.paths;
                        Ok(event)
                    }
                    event => event,
                };
                match event {
                    Ok(event) if pending.events.len() < 256 => pending.events.push(event),
                    Ok(_) => pending.overflow = true,
                    Err(error) => pending.fault = Some(error.to_string()),
                }
                if !pending.queued {
                    pending.queued = true;
                    let _ = wake.send(Command::Events);
                }
            },
            notify::Config::default().with_event_kinds(
                notify::EventKindMask::CORE | notify::EventKindMask::ACCESS_CLOSE,
            ),
        )
    };
    let mut watcher = create();
    let mut entries: BTreeMap<uuid::Uuid, Entry> = BTreeMap::new();
    let mut registered = BTreeMap::<DirectoryKey, PathBuf>::new();
    while let Ok(command) = commands.recv() {
        let mut reply = None;
        let mut changes = None;
        match command {
            Command::Register(state, targets, ack) => {
                if let Some(live) = state.upgrade() {
                    let matched = entries
                        .remove(&live.id)
                        .map(|entry| entry.matched)
                        .unwrap_or_default();
                    entries.insert(
                        live.id,
                        Entry {
                            state,
                            targets,
                            matched,
                        },
                    );
                }
                reply = Some(ack);
            }
            Command::Remove(id) => {
                entries.remove(&id);
            }
            Command::Events => {
                changes = Some(std::mem::take(
                    &mut *pending.lock().unwrap_or_else(|p| p.into_inner()),
                ));
            }
            #[cfg(all(any(test, feature = "test-support"), target_os = "linux"))]
            Command::InspectNativeWatches(path, reply) => {
                let _ = reply.send(count_kernel_watches(&path));
                continue;
            }
        }
        entries.retain(|_, entry| entry.state.strong_count() > 0);
        let changed: BTreeSet<_> = entries
            .iter()
            .filter(|(_, entry)| {
                changes.as_ref().is_some_and(|pending| {
                    pending.overflow
                        || pending.fault.is_some()
                        || pending
                            .events
                            .iter()
                            .any(|event| relevant(event, &entry.matched))
                })
            })
            .map(|(&id, _)| id)
            .collect();
        if changes.as_ref().is_some_and(|pending| {
            !pending.overflow
                && pending.fault.is_none()
                && !pending.events.iter().any(Event::need_rescan)
        }) && changed.is_empty()
        {
            // Ancestor watches also see siblings. Unrelated repository or
            // temporary-file traffic must not cause path probes or reads.
            continue;
        }
        let fault = changes.as_ref().and_then(|pending| pending.fault.clone());
        let lost = changes.as_ref().is_some_and(|pending| {
            pending.overflow || pending.events.iter().any(Event::need_rescan)
        });
        if watcher.is_err() || fault.is_some() || lost {
            // Release the old watches before trying to register a new set.
            drop(watcher);
            watcher = create();
            registered.clear();
        }
        let desired = plan(&mut entries, &registered);
        let mut failures: BTreeMap<uuid::Uuid, Unwatched> = BTreeMap::new();
        match &mut watcher {
            Ok(watcher) => {
                let removed: Vec<_> = registered
                    .iter()
                    .filter(|(key, path)| {
                        desired
                            .get(*key)
                            .is_none_or(|directory| directory.path != **path)
                            || changes.as_ref().is_some_and(|pending| {
                                pending.events.iter().any(|event| {
                                    matches!(
                                        event.kind,
                                        EventKind::Create(_)
                                            | EventKind::Remove(_)
                                            | EventKind::Modify(notify::event::ModifyKind::Name(_))
                                    ) && event.paths.iter().any(|changed| path.starts_with(changed))
                                })
                            })
                    })
                    .map(|(key, path)| (key.clone(), path.clone()))
                    .collect();
                for (key, path) in removed {
                    let _ = watcher.unwatch(&path);
                    registered.remove(&key);
                }
                for (key, directory) in &desired {
                    if registered.contains_key(key) {
                        continue;
                    }
                    match watcher.watch(&directory.path, RecursiveMode::NonRecursive) {
                        Ok(()) => {
                            registered.insert(key.clone(), directory.path.clone());
                        }
                        Err(error) => {
                            for (id, index) in &directory.owners {
                                failures
                                    .entry(*id)
                                    .or_default()
                                    .some
                                    .insert(entries[id].targets[*index].clone(), error.to_string());
                            }
                        }
                    }
                }
            }
            Err(error) => {
                for &id in entries.keys() {
                    failures.insert(id, Unwatched::every(error.to_string()));
                }
            }
        }
        for (&id, entry) in &entries {
            let mut unwatched = failures.remove(&id).unwrap_or_default();
            unwatched.every = unwatched.every.or_else(|| fault.clone());
            if let Some(state) = entry.state.upgrade() {
                let relevant_now = changes.as_ref().is_some_and(|pending| {
                    pending
                        .events
                        .iter()
                        .any(|event| relevant(event, &entry.matched))
                });
                let status_changed = state
                    .status
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .unwatched
                    != unwatched;
                if changed.contains(&id) || relevant_now || status_changed {
                    state.signal(unwatched);
                }
            }
        }
        if let Some(reply) = reply {
            let _ = reply.send(());
        }
    }
}
