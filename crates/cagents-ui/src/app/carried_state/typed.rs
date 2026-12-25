//! What a person typed into the window and hasn't sent.
//!
//! The window's store has it too, up to two seconds later. Here it is on disk
//! within a tenth of a second.

use super::*;
use crate::model::UnsentText;

/// What is typed outside the chats.
pub(super) const UNSENT: &str = "window.unsent";

/// What was handed over last, to hand over only what changed.
#[derive(Default)]
pub(in crate::app) struct Typed {
    unsent: Option<UnsentText>,
    /// What is typed outside the chats as it was last looked at, if that was
    /// since it was handed over.
    looked_at: Option<UnsentText>,
}

#[derive(serde::Serialize)]
struct Outside<'a> {
    /// See [`cagents_window_store::Carried`].
    unsent: bool,
    text: &'a UnsentText,
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct FoundOutside {
    text: UnsentText,
}

impl State {
    /// Has `workspace`, as the window's store has it, say what was carried.
    pub(in crate::app) fn put_back_typed(&mut self, workspace: &mut WorkspaceState) {
        let was_saved = self.found.was_saved(CarriedKey::Window, UNSENT);
        match self
            .found
            .take::<FoundOutside>(CarriedKey::Window, UNSENT)
        {
            Some((found, false)) => {
                workspace.unsent_text = found.text;
                self.typed.unsent = Some(workspace.unsent_text.clone());
            }
            // A version without this file had the window since. What it never
            // saw is still unsent; of the rest, the store knows better. All of
            // it is handed over anew.
            Some((found, true)) => {
                if !was_saved {
                    workspace.unsent_text.add_missing(found.text);
                }
            }
            None => self.typed.unsent = Some(workspace.unsent_text.clone()),
        }
    }

    /// Hands over what a snapshot of the window being made has of it, so that
    /// the snapshot can say so.
    pub(in crate::app) fn carry_snapshot(&mut self, snapshot: &WorkspaceState) {
        self.typed.looked_at = None;
        self.carry_unsent(&snapshot.unsent_text);
    }

    fn carry_unsent(&mut self, text: &UnsentText) {
        if self.typed.unsent.as_ref() != Some(text) {
            let outside = Outside {
                unsent: !text.is_empty(),
                text,
            };
            self.set(CarriedKey::Window, UNSENT, Some(&outside));
            self.typed.unsent = Some(text.clone());
        }
    }
}

impl Cagents {
    pub(super) fn carry_typed(&mut self) {
        if let Some(text) = self.carried.typed.looked_at.take() {
            self.carried.carry_unsent(&text);
        }
    }

    /// Looks at what is typed outside the chats, and says whether that is
    /// something else than what the window was last saved with.
    pub(in crate::app) fn note_unsent_text(&mut self) -> bool {
        let text = self.unsent_text();
        let changed = text != self.durable.unsent_text;
        self.carried.typed.looked_at = Some(text);
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::alt_tab_test_app;
    use crate::model::{BootId, UnsentCommit};
    use cagents_window_store::SnapshotBase;

    /// A window's store, and what the window saves in it.
    struct Window {
        store: StateStore,
        saved: WorkspaceState,
        _directory: tempfile::TempDir,
    }

    impl Window {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let database = directory.path().join("sessions.sqlite3");
            Self {
                store: StateStore::open(database, BootId::new("test")).unwrap(),
                saved: WorkspaceState::default(),
                _directory: directory,
            }
        }

        fn save(&mut self, snapshot: &WorkspaceState) {
            let generation = self.saved.generation;
            self.saved = snapshot.clone();
            self.saved.generation = self
                .store
                .save_workspace(
                    &self.saved,
                    SnapshotBase {
                        workspace: generation,
                        cards: &Default::default(),
                    },
                )
                .unwrap()
                .generation;
        }

        /// The window is opened by another process, and has these messages.
        fn open(&self) -> (State, WorkspaceState) {
            let mut workspace = self.saved.clone();
            let mut carried = State::open(&self.store, workspace.id);
            carried.put_back_typed(&mut workspace);
            (carried, workspace)
        }
    }

    /// The process is killed once what it handed over is on disk.
    fn kill(carried: State) {
        assert!(carried.flush());
        std::mem::forget(carried);
    }

    fn write(workspace: &mut WorkspaceState, checkout: &str, message: &str) {
        let commits = &mut workspace.unsent_text.commits;
        if message.is_empty() {
            commits.remove(Path::new(checkout));
        } else {
            commits.insert(
                checkout.into(),
                UnsentCommit {
                    message: message.into(),
                    amend: false,
                    amends: None,
                    prepared: None,
                },
            );
        }
    }

    fn messages(workspace: &WorkspaceState) -> Vec<(&str, &str)> {
        (workspace.unsent_text.commits.iter())
            .map(|(checkout, commit)| (checkout.to_str().unwrap(), commit.message.as_str()))
            .collect()
    }

    #[test]
    fn text_typed_since_the_last_save_survives_a_kill() {
        let (mut app, _) = alt_tab_test_app();
        let mut window = Window::new();
        window.saved.id = app.durable.id;
        app.carried = window.open().0;
        let typed = |app: &mut Cagents, body: &str| {
            app.dialogs.unsent_pull_requests = vec![crate::model::UnsentPullRequest {
                project: ProjectId::new(),
                worktree: None,
                branch: "topic".into(),
                base: "main".into(),
                head: "topic".into(),
                title: String::new(),
                body: body.into(),
                draft: false,
                candidate: None,
                sent: false,
            }];
            let _ = app.save_unsent_text_soon();
            app.carry_changes();
        };
        typed(&mut app, "Half a");
        typed(&mut app, "Half a sentence");
        kill(std::mem::take(&mut app.carried));
        let (carried, workspace) = window.open();
        let written = &workspace.unsent_text.pull_requests;
        assert_eq!(written.len(), 1);
        assert_eq!(written[0].body, "Half a sentence");

        // Created, which the store hasn't heard of yet.
        app.carried = carried;
        app.dialogs.unsent_pull_requests.clear();
        app.save_unsent_text();
        app.carry_changes();
        kill(std::mem::take(&mut app.carried));
        assert!(window.open().1.unsent_text.is_empty());
    }

    #[test]
    fn what_a_version_that_carries_nothing_saved_since_wins() {
        let mut window = Window::new();
        let (mut carried, mut workspace) = window.open();
        for (checkout, message) in [("/edited", "old"), ("/sent", "old")] {
            write(&mut workspace, checkout, message);
        }
        carried.carry_snapshot(&workspace);
        let mut snapshot = Arc::new(workspace);
        carried.mark(&mut snapshot);
        window.save(&snapshot);
        // Typed too late for the store.
        let mut workspace = Arc::unwrap_or_clone(snapshot);
        write(&mut workspace, "/late", "never saved");
        write(&mut workspace, "/edited", "old, and a bit");
        carried.carry_unsent(&workspace.unsent_text);
        kill(carried);

        // It doesn't show the late one, and saves without a mark.
        let mut older = window.saved.clone();
        older.carried = None;
        write(&mut older, "/edited", "newer");
        write(&mut older, "/sent", "");
        window.save(&older);
        for _ in 0..2 {
            let (carried, workspace) = window.open();
            assert_eq!(
                messages(&workspace),
                [
                    ("/edited", "newer"),
                    ("/late", "never saved"),
                    ("/sent", "old")
                ]
            );
            kill(carried);
        }
    }
}
