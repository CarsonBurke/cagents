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
        if !unrestored.is_empty() {
            workspace
                .repository_navigation
                .retain(|card, _| !unrestored.contains(card));
        }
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
    pub(in crate::app) fn carry_editor_places(&mut self) {
        if self.carried.store.is_none() {
            return;
        }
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

        fn open_editor(&mut self, text: &str) {
            let (runtime, _) =
                repository_widget::RepositoryRuntime::open_fixture(self.card, "notes.md", text);
            self.view = runtime.descriptor.clone();
            let durable = Arc::make_mut(&mut self.app.durable);
            durable.cards.iter_mut().next().unwrap().kind = CardKind::Repository(self.view.clone());
            self.app.index_cards();
            self.app
                .cards
                .insert(self.card, CardRuntime::Repository(Box::new(runtime)));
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
            self.reopen()
        }

        /// The next process opens the window from what reached disk.
        fn reopen(&mut self) -> Option<RepositoryNavigation> {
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
    fn a_save_carries_editor_places_before_marking_the_snapshot() {
        let caret_line = |place: Option<&RepositoryNavigation>| {
            place
                .and_then(|place| place.editor)
                .map(|editor| editor.caret.line)
        };
        for crashed_before_carried_wrote in [true, false] {
            let mut window = Window::new();
            window.open_editor(&"line\n".repeat(40));
            let CardRuntime::Repository(runtime) = window.app.cards.get_mut(&window.card).unwrap()
            else {
                unreachable!();
            };
            drop(runtime.go_to_line(window.card, 7, None));
            let initial = window.app.persistent_workspace();
            window.save(&initial);
            assert!(window.app.carried.flush());

            // The editor moves without going through `carry_changes`, and the
            // window then saves itself (as on a timer or on `Drop`).
            let CardRuntime::Repository(runtime) = window.app.cards.get_mut(&window.card).unwrap()
            else {
                unreachable!();
            };
            drop(runtime.go_to_line(window.card, 30, None));
            if crashed_before_carried_wrote {
                window.app.carried.store.as_ref().unwrap().hold();
            }
            let saved = window.app.persistent_workspace();
            assert_eq!(
                caret_line(saved.repository_navigation.get(&window.card)),
                Some(29)
            );
            window.save(&saved);
            if crashed_before_carried_wrote {
                // Process dies after the store commit, before the carried write.
                std::mem::forget(std::mem::take(&mut window.app.carried));
            } else {
                // Process drops the window with no following `carry_changes`.
                drop(std::mem::take(&mut window.app.carried));
            }
            assert_eq!(caret_line(window.reopen().as_ref()), Some(29));
            assert_eq!(caret_line(window.killed().as_ref()), Some(29));
        }
    }

    #[test]
    fn jumps_within_the_open_file_are_carried_at_once() {
        let lines = "line\n".repeat(40);
        let caret_line = |place: Option<&RepositoryNavigation>| {
            place
                .and_then(|place| place.editor)
                .map(|editor| editor.caret.line)
        };

        // `go_to_line` updates durable navigation and carries immediately.
        let mut window = Window::new();
        window.open_editor(&lines);
        let initial = window.app.persistent_workspace();
        window.save(&initial);
        window.app.navigation_save = None;
        drop(
            window
                .app
                .update(Message::Palette(palette_ui::Action::GoToLine(
                    window.card,
                    crate::line_target::LineTarget {
                        line: 15,
                        column: Some(2),
                    },
                ))),
        );
        assert_eq!(
            caret_line(window.app.durable.repository_navigation.get(&window.card)),
            Some(14)
        );
        assert!(window.app.navigation_save.is_some());
        assert_eq!(caret_line(window.killed().as_ref()), Some(14));

        // `move_lsp_caret` (via `land_lsp_caret` / `reveal_position`) carries immediately.
        let mut window = Window::new();
        window.open_editor(&lines);
        let initial = window.app.persistent_workspace();
        window.save(&initial);
        window.app.navigation_save = None;
        window
            .app
            .lsp_ui
            .contexts
            .entry(window.card)
            .or_default()
            .path = Some(PathBuf::from("/repo/notes.md"));
        drop(window.app.update(Message::ContextInspector(
            InspectorAction::JumpToLspLocation {
                card: window.card,
                path: PathBuf::from("/repo/notes.md"),
                at: LspPosition::new(24, 2),
                coordinates: LspCoordinates::Scalar,
            },
        )));
        assert_eq!(
            caret_line(window.app.durable.repository_navigation.get(&window.card)),
            Some(24)
        );
        assert!(window.app.navigation_save.is_some());
        assert_eq!(caret_line(window.killed().as_ref()), Some(24));

        // `flush_pending_lsp_jump` (via `land_lsp_caret` / `arrive_at`) carries immediately.
        let mut window = Window::new();
        window.open_editor(&lines);
        let initial = window.app.persistent_workspace();
        window.save(&initial);
        window.app.navigation_save = None;
        window.app.lsp_ui.pending_jumps.insert(
            window.card,
            PendingLspJump {
                path: PathBuf::from("/repo/notes.md"),
                at: LspPosition::new(19, 1),
                coordinates: LspCoordinates::Scalar,
            },
        );
        drop(
            window
                .app
                .flush_pending_lsp_jump(window.card, Path::new("/repo/notes.md")),
        );
        window.app.carry_changes();
        assert_eq!(
            caret_line(window.app.durable.repository_navigation.get(&window.card)),
            Some(19)
        );
        assert!(window.app.navigation_save.is_some());
        assert_eq!(caret_line(window.killed().as_ref()), Some(19));
    }

    #[test]
    fn an_editor_that_could_not_be_read_keeps_its_place_for_a_version_that_can() {
        let mut window = Window::new();
        window.moved(Some(&window.place("notes.md", 7)));
        window.saves();
        let last = window.place("notes.md", 30);
        window.moved(Some(&last));
        let cards = std::mem::take(&mut window.saved.cards);
        let focused = window.saved.focused.take();
        window.unrestored.insert(window.card);
        for _ in 0..2 {
            assert_eq!(window.killed(), None);
            // Saving while the pane is unread still leaves its carried place.
            window.saves();
        }
        window.saved.cards = cards;
        window.saved.focused = focused;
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
