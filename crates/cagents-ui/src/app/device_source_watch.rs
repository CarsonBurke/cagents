//! Hearing from a device when what Changes and Files show there changes.
//!
//! The device is asked once and answers when something happens, so a panel in
//! view costs a slow link nothing while nothing does. Until it is known to
//! say so, and with a device too old to, the panel is read on the timer of
//! [`source_control_ui`](super::source_control_ui).
use super::*;
use crate::file_watch::{FileWatch, Target};
use std::collections::BTreeSet;

#[derive(Default)]
pub(super) struct DeviceSourceWatch {
    watch: Option<FileWatch>,
    targets: BTreeSet<Target>,
    /// A worker is telling the device what to watch.
    arming: bool,
    /// The panel was read since the device began to watch every target, so
    /// it shows every change that isn't reported.
    caught_up: bool,
}

/// What a worker tells the device to watch. That waits for its answer.
#[must_use]
pub(super) struct Arming {
    watch: FileWatch,
    targets: BTreeSet<Target>,
}

impl Arming {
    pub(super) fn run(self) -> uuid::Uuid {
        self.watch.arm(self.targets.into_iter().collect());
        self.watch.id()
    }

    fn task(self) -> Task<Message> {
        cosmic::task::future(async move {
            let id = self.watch.id();
            if let Err(error) = tokio::task::spawn_blocking(move || self.run()).await {
                tracing::warn!(%error, "could not watch a device's files");
            }
            Message::RefreshUi(refresh_ui::Action::DeviceSourceWatched(id))
        })
    }
}

impl DeviceSourceWatch {
    #[cfg(test)]
    pub(super) fn through(watch: FileWatch) -> Self {
        Self {
            watch: Some(watch),
            ..Self::default()
        }
    }

    /// Watches `wanted` in place of what was watched, one worker at a time:
    /// what is wanted by the time it is done follows then.
    pub(super) fn follow(&mut self, wanted: BTreeSet<Target>) -> Option<Arming> {
        if self.arming || self.targets == wanted {
            return None;
        }
        self.caught_up &= wanted.is_subset(&self.targets);
        self.targets.clone_from(&wanted);
        self.arming = true;
        Some(Arming {
            watch: self.watch.get_or_insert_with(FileWatch::on_device).clone(),
            targets: wanted,
        })
    }

    /// The worker telling watch `id` what to watch is done.
    pub(super) fn armed(&mut self, id: uuid::Uuid) {
        if self.is(id) {
            self.arming = false;
        }
    }

    fn is(&self, id: uuid::Uuid) -> bool {
        self.watch.as_ref().is_some_and(|watch| watch.id() == id)
    }

    /// A read of the panel begins.
    pub(super) fn read_started(&mut self) {
        self.caught_up |= !self.arming && self.watch.as_ref().is_some_and(FileWatch::live);
    }

    /// Whether any change the panel doesn't show would be reported.
    pub(super) fn reports(&self) -> bool {
        self.caught_up && !self.arming && self.watch.as_ref().is_some_and(FileWatch::live)
    }

    /// Nothing it watched is shown any more.
    pub(super) fn release(&mut self) {
        *self = Self::default();
    }

    pub(super) fn subscription(&self) -> Subscription<Message> {
        self.watch
            .as_ref()
            .map_or_else(Subscription::none, |watch| {
                changes_of(watch, |id| {
                    Message::RefreshUi(refresh_ui::Action::DeviceSourceChanged(id))
                })
            })
    }
}

/// A `message` with the ID of `watch` whenever something it follows changes.
pub(super) fn changes_of(
    watch: &FileWatch,
    message: fn(uuid::Uuid) -> Message,
) -> Subscription<Message> {
    Subscription::run_with(Changes(watch.clone(), message), changes)
}

#[derive(Clone)]
struct Changes(FileWatch, fn(uuid::Uuid) -> Message);

impl std::hash::Hash for Changes {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.id().hash(state);
    }
}

/// Holds only the receiver, so it ends when its owner releases the watch.
fn changes(watch: &Changes) -> impl cosmic::iced::futures::Stream<Item = Message> + use<> {
    let (id, message) = (watch.0.id(), watch.1);
    cosmic::iced::futures::stream::unfold(watch.0.receiver(), move |receiver| async move {
        receiver.recv().await.ok()?;
        Some((message(id), receiver))
    })
}

impl Cagents {
    /// Has the device watch what the panels in view show of it.
    pub(super) fn follow_device_sources(&mut self) -> Task<Message> {
        let wanted = self.device_source_targets();
        self.refresh_ui
            .device_source_watch
            .follow(wanted)
            .map_or_else(Task::none, Arming::task)
    }

    pub(super) fn device_source_targets(&self) -> BTreeSet<Target> {
        let mut targets = BTreeSet::new();
        let shown = self
            .sidebar_model
            .source_control
            .iter()
            .chain(
                self.inspector_sources
                    .entries
                    .values()
                    .map(|entry| &entry.model),
            )
            .map(|source| &source.key);
        for key in shown {
            let root = &key.canonical_path;
            targets.insert(if self.folder_scope(key) {
                Target::Folder(root.clone())
            } else {
                Target::Checkout(root.clone())
            });
        }
        let Some(source) = self.sidebar_model.source_control.as_ref() else {
            return targets;
        };
        // Git says nothing of what it ignores, so an open ignored folder is
        // watched as a folder project's are.
        let ignored = source
            .source_snapshot()
            .map(|snapshot| &snapshot.files.ignored_directories);
        let folder = self.folder_scope(&source.key);
        targets.extend(
            self.sidebar_state
                .expanded_directory_paths()
                .filter(|path| folder || ignored.is_some_and(|ignored| ignored.contains(path)))
                .map(|path| Target::Folder(source.key.canonical_path.join(path.as_path()))),
        );
        targets
    }

    /// The device watches what it was told to, or can't.
    pub(super) fn device_sources_watched(&mut self, id: uuid::Uuid) -> Task<Message> {
        self.refresh_ui.device_source_watch.armed(id);
        if !self.refresh_ui.device_source_watch.reports() {
            // The next read owed catches these up too.
            for entry in self.inspector_sources.entries.values_mut() {
                entry.dirty = true;
            }
        }
        self.schedule_device_source_read()
    }

    /// Reads the panels again because the device said that something changed.
    pub(super) fn device_sources_changed(&mut self, id: uuid::Uuid) {
        // What was under way when the panel closed is no news.
        if !self.refresh_ui.device_source_watch.is(id) || !self.any_source_on_screen() {
            return;
        }
        for entry in self.inspector_sources.entries.values_mut() {
            entry.dirty = true;
        }
        // A folder's search results stand while its filter does.
        let searched = self
            .sidebar_model
            .source_control
            .as_ref()
            .and_then(|source| source.folder_listing())
            .is_some_and(|listing| !listing.query.is_empty());
        let reload = &mut self.refresh_ui.source_reload;
        if !searched {
            reload.owe(Instant::now(), false);
        } else if !self.inspector_sources.entries.is_empty() {
            reload.owe_others(Instant::now(), false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_watch::{Observed, Reply, device::DeviceWatches};
    use std::sync::Mutex;

    fn folder(path: &str) -> BTreeSet<Target> {
        BTreeSet::from([Target::Folder(path.into())])
    }

    /// The panel leaves its timer only once it was read after the device
    /// began to watch, and takes it up again for a folder opened since.
    #[test]
    fn a_device_is_relied_on_only_for_what_was_read_since_it_watches() {
        let watches = DeviceWatches::asking(|request, cancel| {
            if request.targets.iter().all(|target| target.seen.is_some()) {
                let (wake, woken) = std::sync::mpsc::sync_channel(1);
                let _signal = cancel.register_signal(wake);
                if !cancel.is_cancelled() {
                    let _ = woken.recv();
                }
            }
            Ok(Reply {
                observed: request
                    .targets
                    .iter()
                    .map(|_| Observed::At("1".into()))
                    .collect(),
            })
        });
        let mut watch = DeviceSourceWatch::through(FileWatch::through(&watches));
        watch.read_started();
        assert!(!watch.reports(), "nothing is watched yet");

        let arming = watch.follow(folder("/work")).expect("a folder is shown");
        assert!(watch.follow(folder("/work/src")).is_none(), "one at a time");
        watch.read_started();
        watch.armed(arming.run());
        assert!(!watch.reports(), "the read began before it was watched");
        watch.read_started();
        assert!(watch.reports());
        assert!(watch.follow(folder("/work")).is_none());

        let mut both = folder("/work");
        both.extend(folder("/work/src"));
        let arming = watch.follow(both).expect("a folder was opened");
        watch.armed(arming.run());
        assert!(!watch.reports());
        watch.read_started();
        assert!(watch.reports());

        let arming = watch.follow(folder("/work")).expect("it was closed");
        watch.armed(arming.run());
        assert!(watch.reports(), "watching less misses nothing");
    }

    #[test]
    fn a_device_that_cannot_say_leaves_the_panel_on_its_timer() {
        let asked = Arc::new(Mutex::new(0));
        let asks = Arc::clone(&asked);
        let watches = DeviceWatches::asking(move |_, _| {
            *asks.lock().unwrap() += 1;
            Err(crate::device_service::Unanswered::Outdated("old".into()))
        });
        let mut watch = DeviceSourceWatch::through(FileWatch::through(&watches));
        let arming = watch.follow(folder("/work")).unwrap();
        watch.armed(arming.run());
        watch.read_started();
        assert!(!watch.reports());
        assert!(
            watch.follow(folder("/work")).is_none(),
            "it isn't asked again"
        );
        assert_eq!(*asked.lock().unwrap(), 1);
    }
}
