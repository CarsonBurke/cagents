//! Where the caret, the selection and the text in view are in each editor.
//!
//! The window's store has it too, up to two seconds later.

use super::*;
use crate::model::RepositoryNavigation;

/// The [`RepositoryNavigation`] of an editor's pane.
pub(super) const PLACE: &str = "editor.place";

impl State {
    /// Has `workspace`, as the window's store has it, say where each editor
    /// was. The store has more cards, `unrestored` as it couldn't read them:
    /// their places stay for a version that can.
    pub(in crate::app) fn put_back_editor_places(
        &mut self,
        workspace: &mut WorkspaceState,
        unrestored: &HashSet<CardId>,
    ) {
        for card in self.found.cards(PLACE) {
            if unrestored.contains(&card) {
                continue;
            }
            let key = CarriedKey::Card(card);
            let Some((place, missed)) = self.found.take::<RepositoryNavigation>(key, PLACE) else {
                continue;
            };
            // A pane that was saved with another file opens that one, where
            // the store says.
            let shown = workspace.cards.iter().any(|state| {
                state.id == card
                    && matches!(&state.kind, CardKind::Repository(view)
                        if view.project == place.project
                            && view.worktree == place.worktree
                            && (view.selected_file.is_none()
                                || view.selected_file == place.selected_file))
            });
            if missed || !shown {
                self.set::<()>(key, PLACE, None);
                continue;
            }
            workspace.repository_navigation.insert(card, place.clone());
            self.editor_places.insert(card, place);
        }
    }
}

impl Cagents {
    pub(super) fn carry_editor_places(&mut self) {
        let places = &self.durable.repository_navigation;
        let before = &self.carried.editor_places;
        if before == places {
            return;
        }
        for (card, place) in places {
            if before.get(card) != Some(place) {
                (self.carried).set(CarriedKey::Card(*card), PLACE, Some(place));
            }
        }
        for card in before.keys().filter(|card| !places.contains_key(*card)) {
            (self.carried).set::<()>(CarriedKey::Card(*card), PLACE, None);
        }
        self.carried.editor_places = places.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::context_inspector_test_app;
    use crate::model::{BootId, EditorNavigation, EditorPosition, RepositoryView};
    use cagents_window_store::SnapshotBase;

    /// A window with one editor, which shows `notes.md`.
    struct Window {
        app: Cagents,
        card: CardId,
        view: RepositoryView,
        store: StateStore,
        saved: WorkspaceState,
        cards: BTreeMap<CardId, u64>,
        unrestored: HashSet<CardId>,
        _directory: tempfile::TempDir,
    }

    impl Window {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let database = directory.path().join("sessions.sqlite3");
            let store = StateStore::open(database, BootId::new("test")).unwrap();
            let mut app = context_inspector_test_app(true);
            let view = RepositoryView {
                project: ProjectId::new(),
                repository: "/repo/.git".into(),
                worktree: "/repo".into(),
                selected_file: Some("notes.md".into()),
                reveal: None,
            };
            let durable = Arc::make_mut(&mut app.durable);
            durable.cards.iter_mut().next().unwrap().kind = CardKind::Repository(view.clone());
            app.carried = State::open(&store, app.durable.id);
            Self {
                card: app.durable.focused.unwrap(),
                saved: WorkspaceState::default(),
                cards: BTreeMap::new(),
                unrestored: HashSet::new(),
                _directory: directory,
                app,
                view,
                store,
            }
        }

        fn place(&self, file: &str, line: usize) -> RepositoryNavigation {
            RepositoryNavigation {
                project: self.view.project,
                worktree: self.view.worktree.clone(),
                selected_file: Some(file.into()),
                editor: Some(EditorNavigation {
                    caret: EditorPosition { line, column: 4 },
                    selection: Some(EditorPosition { line, column: 1 }),
                    scroll_line: line / 2,
                    scroll_vertical: 3.0,
                    scroll_horizontal: 0.0,
                }),
            }
        }

        fn moved(&mut self, place: Option<&RepositoryNavigation>) {
            let places = &mut Arc::make_mut(&mut self.app.durable).repository_navigation;
            match place {
                Some(place) => places.insert(self.card, place.clone()),
                None => places.remove(&self.card),
            };
            self.app.carry_changes();
        }

        fn save(&mut self, snapshot: &WorkspaceState) {
            let base = SnapshotBase {
                workspace: self.saved.generation,
                cards: &self.cards,
            };
            let commit = self.store.save_workspace(snapshot, base).unwrap();
            self.saved = snapshot.clone();
            self.saved.generation = commit.generation;
            self.cards = commit.card_generations;
        }

        /// The window saves itself.
        fn saves(&mut self) {
            self.app.carried.mark(&mut self.app.durable);
            let snapshot = self.app.durable.clone();
            self.save(&snapshot);
        }

        /// The process is killed once what it handed over is on disk, and the
        /// next one opens the window. Returns where the editor is then.
        fn killed(&mut self) -> Option<RepositoryNavigation> {
            assert!(self.app.carried.flush());
            std::mem::forget(std::mem::take(&mut self.app.carried));
            let mut workspace = self.saved.clone();
            self.app.carried = State::open(&self.store, workspace.id);
            (self.app.carried).put_back_editor_places(&mut workspace, &self.unrestored);
            self.app.durable = Arc::new(workspace);
            self.app.carry_changes();
            (self.app.durable.repository_navigation.get(&self.card)).cloned()
        }
    }

    #[test]
    fn an_editor_is_where_it_was_after_a_kill() {
        let mut window = Window::new();
        window.moved(Some(&window.place("notes.md", 7)));
        window.saves();
        let last = window.place("notes.md", 30);
        window.moved(Some(&last));
        for _ in 0..2 {
            assert_eq!(window.killed().as_ref(), Some(&last));
        }
    }

    #[test]
    fn an_editor_that_was_saved_with_another_file_opens_that() {
        let mut window = Window::new();
        let saved = window.place("notes.md", 7);
        window.moved(Some(&saved));
        window.saves();
        window.moved(Some(&window.place("other.md", 3)));
        for _ in 0..2 {
            assert_eq!(window.killed().as_ref(), Some(&saved));
        }
    }

    #[test]
    fn where_an_older_version_left_an_editor_wins() {
        let mut window = Window::new();
        window.saves();
        window.moved(Some(&window.place("notes.md", 30)));
        assert!(window.app.carried.flush());
        let later = window.place("notes.md", 2);
        let mut snapshot = window.saved.clone();
        snapshot.carried = None;
        (snapshot.repository_navigation).insert(window.card, later.clone());
        window.save(&snapshot);
        for _ in 0..2 {
            assert_eq!(window.killed().as_ref(), Some(&later));
        }
    }

    #[test]
    fn an_editor_that_could_not_be_read_keeps_its_place_for_a_version_that_can() {
        let mut window = Window::new();
        window.saves();
        let last = window.place("notes.md", 30);
        window.moved(Some(&last));
        let cards = std::mem::take(&mut window.saved.cards);
        window.unrestored.insert(window.card);
        for _ in 0..2 {
            assert_eq!(window.killed(), None);
        }
        window.saved.cards = cards;
        window.unrestored.clear();
        assert_eq!(window.killed().as_ref(), Some(&last));
    }

    #[test]
    fn a_closed_editor_leaves_no_place() {
        let mut window = Window::new();
        window.moved(Some(&window.place("notes.md", 7)));
        window.moved(None);
        window.saves();
        assert_eq!(window.killed(), None);
    }
}
