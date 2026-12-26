//! Account files can be atomically replaced by any window or CLI.

use super::Handle;
use cagents::path_watch::PathWatcher;
use notify::{Event, EventKind, EventKindMask, RecursiveMode, Watcher, event::ModifyKind};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

fn canonicalize_watched_file(path: &Path) -> PathBuf {
    // Canonicalize only existing ancestors (for example `/var` -> `/private/var`
    // on macOS), never the leaf file itself so a symlinked account file stays
    // aligned with `roots()` across atomic replacement or removal.
    for ancestor in path.ancestors().skip(1) {
        if let Ok(canonical) = ancestor.canonicalize()
            && let Ok(rest) = path.strip_prefix(ancestor)
        {
            return canonical.join(rest);
        }
    }
    path.to_path_buf()
}

pub(super) struct AccountWatch {
    files: Arc<[PathBuf]>,
    changed: Arc<AtomicBool>,
    watcher: Option<PathWatcher>,
}

impl AccountWatch {
    pub(super) fn new() -> Self {
        let files = [
            crate::account::cache::Cache::installation().map(|cache| cache.path()),
            crate::account::registry::Store::installation().map(|store| store.path()),
        ];
        Self::for_files(files.into_iter().flatten().collect())
    }

    pub(super) fn for_files(files: Arc<[PathBuf]>) -> Self {
        Self {
            files,
            changed: Arc::new(AtomicBool::new(true)),
            watcher: None,
        }
    }

    pub(super) fn refresh(&mut self, courier: &Handle) -> bool {
        if self.files.is_empty() {
            return true;
        }
        if !self.changed.swap(false, Ordering::AcqRel) && self.watcher.is_some() {
            return true;
        }
        match self.install(courier) {
            Ok(watcher) => {
                self.watcher = Some(watcher);
                true
            }
            Err(error) => {
                tracing::debug!(%error, "cannot watch account files for message delivery");
                self.watcher = None;
                false
            }
        }
    }

    fn install(&self, courier: &Handle) -> notify::Result<PathWatcher> {
        let files: Arc<[PathBuf]> = self
            .files
            .iter()
            .map(|file| canonicalize_watched_file(file))
            .collect();
        let changed = Arc::clone(&self.changed);
        let notify_courier = courier.clone();
        let roots = self.roots();
        let mut watcher = PathWatcher::new(
            move |event: notify::Result<Event>| {
                let mut rebuild = event.is_err();
                let mut relevant = false;
                if let Ok(event) = event {
                    rebuild = event.need_rescan();
                    let metadata_or_access = matches!(
                        event.kind,
                        EventKind::Access(_) | EventKind::Modify(ModifyKind::Metadata(_))
                    );
                    if !metadata_or_access || rebuild {
                        for path in &event.paths {
                            let canonical = canonicalize_watched_file(path);
                            relevant |= files.iter().any(|file| file == path || file == &canonical);
                            rebuild |= files.iter().any(|file| {
                                (file != path && file.starts_with(path))
                                    || (file != &canonical && file.starts_with(&canonical))
                            });
                        }
                    }
                }
                if rebuild {
                    changed.store(true, Ordering::Release);
                }
                if relevant || rebuild {
                    // The shared event thread must not wait for the
                    // courier's state lock, which can cover fence I/O.
                    notify_courier.0.wait.wake();
                }
            },
            // Reading the private registry can chmod it. A metadata
            // change from that read must not schedule another read.
            notify::Config::default()
                .with_event_kinds(EventKindMask::CORE - EventKindMask::MODIFY_META),
        )?;
        for directory in &roots {
            watcher.watch(directory, RecursiveMode::NonRecursive)?;
        }
        // A file's parent can be created between discovering the existing
        // ancestor and watching it. Re-evaluate the attachment if that won.
        if self.roots() != roots {
            self.changed.store(true, Ordering::Release);
            courier.wake();
        }
        Ok(watcher)
    }

    fn roots(&self) -> BTreeSet<&Path> {
        self.files
            .iter()
            .filter_map(|file| file.ancestors().skip(1).find(|path| path.is_dir()))
            .collect()
    }
}
