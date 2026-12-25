//! Watch the directories that contain the transcripts of open inspectors.
//! Watching the containing directory keeps file replacement observable.

use super::{Located, TerminalId};
use cagents::path_watch::PathWatcher;
use notify::{Event, EventKind, RecursiveMode, Watcher as _, event::ModifyKind};
use std::{
    collections::{BTreeMap, BTreeSet},
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const MAX_PENDING: usize = 256;
type Notify = dyn Fn() + Send + Sync;

pub(super) struct Watches {
    watcher: Option<PathWatcher>,
    sources: BTreeMap<TerminalId, Located>,
    // None means the next pass must reread and rearm every transcript.
    pending: Arc<Mutex<Option<Vec<Event>>>>,
    registered: BTreeMap<PathBuf, (u64, u64)>,
    wake: Arc<Notify>,
    faulted: bool,
}

impl Watches {
    pub(super) fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            watcher: None,
            sources: BTreeMap::new(),
            pending: Arc::new(Mutex::new(Some(Vec::new()))),
            registered: BTreeMap::new(),
            wake: Arc::new(wake),
            faulted: false,
        }
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(TerminalId) -> bool) {
        let before = self.sources.len();
        self.sources.retain(|id, _| keep(*id));
        if self.sources.len() != before {
            self.reconcile();
        }
    }

    /// Register before scanning so writes racing watch admission are seen
    /// either in that read or in the next notification.
    pub(super) fn cover(&mut self, id: TerminalId, source: &Located) -> bool {
        self.sources.insert(id, source.clone());
        self.reconcile();
        self.watcher.is_some()
            && directories(source).all(|path| {
                self.registered.contains_key(path)
                    && cagents::fs_watch::filesystem::reliable_filesystem_events(path)
            })
    }

    pub(super) fn drain(&mut self) -> BTreeSet<TerminalId> {
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .replace(Vec::new());
        if pending.as_ref().is_some_and(Vec::is_empty) {
            return BTreeSet::new();
        }
        let rebuild = pending.as_ref().is_none_or(|events| {
            events.iter().any(|event| {
                matches!(
                    event.kind,
                    EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
                ) && event.paths.iter().any(|path| {
                    self.sources
                        .values()
                        .any(|source| directory_ancestor(source, path))
                })
            })
        });
        if rebuild {
            // Rebuilding can miss a write to any of the subscribed transcripts.
            self.faulted = true;
        }
        self.sources
            .iter()
            .filter_map(|(id, source)| {
                (rebuild
                    || pending.as_ref().is_some_and(|events| {
                        events
                            .iter()
                            .any(|event| event.paths.iter().any(|path| relevant(source, path)))
                    }))
                .then_some(*id)
            })
            .collect()
    }

    fn reconcile(&mut self) {
        let desired = self
            .sources
            .values()
            .flat_map(directories)
            .filter_map(|path| identity(path).map(|id| (path.to_owned(), id)))
            .collect::<BTreeMap<_, _>>();
        if desired.is_empty() {
            self.watcher = None;
            self.registered.clear();
            return;
        }
        if std::mem::take(&mut self.faulted) {
            self.watcher = None;
            self.registered.clear();
        }
        if self.watcher.is_none() {
            let pending = self.pending.clone();
            let wake = self.wake.clone();
            self.watcher = PathWatcher::new(
                move |event: notify::Result<Event>| {
                    let mut pending = pending.lock().unwrap_or_else(|p| p.into_inner());
                    let Some(events) = pending.as_mut() else {
                        return;
                    };
                    let signal = events.is_empty();
                    match event {
                        Ok(event) if !event.need_rescan() && events.len() < MAX_PENDING => {
                            events.push(event)
                        }
                        _ => *pending = None,
                    }
                    drop(pending);
                    if signal {
                        wake();
                    }
                },
                notify::Config::default().with_event_kinds(notify::EventKindMask::CORE),
            )
            .ok();
        }
        let Some(watcher) = &mut self.watcher else {
            return;
        };
        self.registered.retain(|path, before| {
            let keep = desired.get(path) == Some(before);
            if !keep {
                let _ = watcher.unwatch(path);
            }
            keep
        });
        for (path, before) in desired {
            if let std::collections::btree_map::Entry::Vacant(entry) = self.registered.entry(path)
                && watcher
                    .watch(entry.key(), RecursiveMode::NonRecursive)
                    .is_ok()
            {
                if identity(entry.key()) == Some(before) {
                    entry.insert(before);
                } else {
                    let _ = watcher.unwatch(entry.key());
                }
            }
        }
    }
}

fn directories(source: &Located) -> impl Iterator<Item = &Path> {
    std::iter::once(source.transcript.as_path())
        .chain(source.subagents.as_deref())
        .filter_map(|path| path.parent()?.ancestors().find(|dir| dir.is_dir()))
        .chain(source.subagents.as_deref().filter(|dir| dir.is_dir()))
}

fn identity(path: &Path) -> Option<(u64, u64)> {
    let metadata = std::fs::metadata(path).ok()?;
    metadata.is_dir().then(|| (metadata.dev(), metadata.ino()))
}

fn relevant(source: &Located, path: &Path) -> bool {
    source.transcript.starts_with(path)
        || source
            .subagents
            .as_ref()
            .is_some_and(|dir| dir.starts_with(path) || path.starts_with(dir))
}

fn directory_ancestor(source: &Located, path: &Path) -> bool {
    source
        .transcript
        .parent()
        .is_some_and(|parent| parent.starts_with(path))
        || source
            .subagents
            .as_ref()
            .is_some_and(|dir| dir.starts_with(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::work::conversations::Format;
    use std::{fs, sync::mpsc, time::Duration};

    #[test]
    fn transcript_replacement_and_late_subagents_wake_their_inspector() {
        let root = tempfile::tempdir().unwrap();
        let transcript = root.path().join("conversation.jsonl");
        let subagents = root.path().join("conversation/subagents");
        fs::write(&transcript, "").unwrap();
        let id = TerminalId::new();
        let (send, recv) = mpsc::channel();
        let mut watches = Watches::new(move || {
            let _ = send.send(());
        });
        let source = Located {
            format: Format::Claude,
            directory: root.path().to_owned(),
            transcript: transcript.clone(),
            earlier: Vec::new(),
            lacks_earlier: false,
            subagents: Some(subagents.clone()),
        };
        let wake = |watches: &mut Watches| {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            loop {
                recv.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .unwrap();
                if watches.drain().contains(&id) {
                    break;
                }
            }
        };

        assert!(watches.cover(id, &source));
        let replacement = root.path().join("new.jsonl");
        fs::write(&replacement, "replacement").unwrap();
        fs::rename(replacement, &transcript).unwrap();
        wake(&mut watches);

        fs::create_dir_all(&subagents).unwrap();
        wake(&mut watches);
        assert!(watches.cover(id, &source));
        // Drain any further topology notifications from this change.
        for _ in recv.try_iter() {}
        watches.drain();
        fs::write(subagents.join("agent-1.jsonl"), "new subagent output").unwrap();
        wake(&mut watches);
    }
}
