use super::*;
use crate::app::tests::context_inspector_test_app;
use crate::model::{BootId, WorkspaceId};
use cagents_window_store::SnapshotBase;
use chat_ui::tests::{chat_runtime, draft_chat, live_chat, settle, submit, write};
use cosmic::widget::text_editor;
use std::collections::BTreeMap;

/// The files of a window, and the process that saves it.
struct Window {
    id: WorkspaceId,
    store: StateStore,
    generation: u64,
    cards: BTreeMap<CardId, u64>,
    directory: tempfile::TempDir,
}

impl Window {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        Self {
            id: WorkspaceState::default().id,
            store: Self::store(&directory),
            generation: 0,
            cards: BTreeMap::new(),
            directory,
        }
    }

    fn store(directory: &tempfile::TempDir) -> StateStore {
        let database = directory.path().join("sessions.sqlite3");
        StateStore::open(database, BootId::new("test")).unwrap()
    }

    /// Opens the window as its next process does.
    fn open(&self) -> Cagents {
        let mut app = context_inspector_test_app(false);
        let mut workspace = (self.store.load_workspace(self.id, None).unwrap())
            .unwrap_or_else(|| WorkspaceState::clone(&app.durable));
        workspace.id = self.id;
        let mut carried = State::open(&self.store, self.id);
        carried.put_back_typed(&mut workspace);
        carried.put_back_chats(&mut workspace, &HashSet::new());
        app.carried = carried;
        app.chat_ui = chat_ui::State::for_workspace(&workspace);
        app.shared_views = shared_views::State::for_workspace(&workspace);
        app.workspace = Cagents::rebuild_workspace(&workspace);
        app.durable = Arc::new(workspace);
        app.restore_carets();
        drop(app.initialize_runtimes());
        app.carry_changes();
        app
    }

    /// The window as `app` leaves it if it is killed now. `app` goes on.
    fn killed(&self, app: &mut Cagents) -> Self {
        app.carry_changes();
        assert!(app.carried.flush());
        let directory = tempfile::tempdir().unwrap();
        for file in std::fs::read_dir(self.directory.path()).unwrap() {
            let file = file.unwrap();
            // SQLite makes the shared memory of a log again.
            if file.file_type().unwrap().is_file()
                && !file.file_name().to_string_lossy().ends_with("-shm")
            {
                std::fs::copy(file.path(), directory.path().join(file.file_name())).unwrap();
            }
        }
        Self {
            id: self.id,
            store: Self::store(&directory),
            generation: self.generation,
            cards: self.cards.clone(),
            directory,
        }
    }

    fn save(&mut self, app: &mut Cagents) {
        let snapshot = app.persistent_workspace();
        self.write(&snapshot);
    }

    fn write(&mut self, snapshot: &WorkspaceState) {
        let base = SnapshotBase {
            workspace: self.generation,
            cards: &self.cards,
        };
        let commit = self.store.save_workspace(snapshot, base).unwrap();
        assert!(commit.refused.is_empty(), "{:?}", commit.refused);
        self.generation = commit.generation;
        self.cards = commit.card_generations;
    }

    /// A version without the carried file has the window, and leaves `text` in
    /// the composer of `card`.
    fn older(&mut self, card: CardId, text: &str) {
        let mut workspace = self.store.load_workspace(self.id, None).unwrap().unwrap();
        workspace.active_worktree = Some(format!("/{}", CardId::new()).into());
        if text.is_empty() {
            workspace.chat_drafts.remove(&card);
        } else {
            workspace.chat_drafts.insert(card, text.into());
        }
        self.write(&workspace);
    }

    /// What gave way in `card`.
    fn aside(&self, card: CardId) -> Option<String> {
        let database = self.directory.path().join("sessions.sqlite3");
        let mut read = CarriedState::read(&database).unwrap();
        let (aside, _) = read.take::<Aside<Composer>>(CarriedKey::Card(card), DRAFT_ASIDE)?;
        Some(aside.text.text)
    }
}

/// What the composer of `card` holds, and the messages it sent without word
/// that they arrived.
fn shown(app: &Cagents, card: CardId) -> (String, Vec<String>) {
    let unsent = app.unsent_in_pane(card);
    let sent = unsent.unconfirmed.into_iter();
    (unsent.text, sent.map(|message| message.text).collect())
}

fn composed(app: &mut Cagents, card: CardId, action: text_editor::Action) {
    let target = chat_runtime(app, card).target;
    drop(app.update(Message::ChatUi(chat_ui::Action::Composer(target, action))));
}

fn open_panes(app: &Cagents) -> Vec<CardId> {
    (app.durable.cards.iter())
        .filter(|card| card.existence.is_open())
        .map(|card| card.id)
        .collect()
}

#[test]
fn a_draft_and_its_selection_survive_a_kill() {
    use text_editor::{Action, Motion};
    const TEXT: &str = "first line\nsecond line";
    let mut window = Window::new();
    let mut app = window.open();
    let card = draft_chat(&mut app);
    window.save(&mut app);
    write(&mut app, card, TEXT);
    composed(&mut app, card, Action::Move(Motion::DocumentStart));
    composed(&mut app, card, Action::Move(Motion::Down));
    composed(&mut app, card, Action::Select(Motion::Right));
    let caret = chat_runtime(&app, card).composer.cursor();
    assert!(caret.selection.is_some());
    // Also through a process in which nobody touches it.
    for _ in 0..2 {
        window = window.killed(&mut app);
        app = window.open();
        assert_eq!(shown(&app, card).0, TEXT);
        assert_eq!(chat_runtime(&app, card).composer.cursor(), caret);
    }

    composed(&mut app, card, Action::SelectAll);
    composed(&mut app, card, Action::Edit(text_editor::Edit::Backspace));
    window = window.killed(&mut app);
    assert_eq!(shown(&window.open(), card).0, "");
}

/// The window's store hears of a new pane a second later.
#[test]
fn a_pane_opened_and_written_in_just_before_a_kill_comes_back() {
    let mut window = Window::new();
    let mut app = window.open();
    let first = draft_chat(&mut app);
    write(&mut app, first, "first");
    window.save(&mut app);
    let second = draft_chat(&mut app);
    write(&mut app, second, "second");
    let third = draft_chat(&mut app);
    write(&mut app, third, "third");
    let panes = open_panes(&app);
    assert_eq!(panes, [first, second, third]);
    for saved in [false, false, true, true] {
        window = window.killed(&mut app);
        app = window.open();
        assert_eq!(open_panes(&app), panes);
        assert_eq!(app.workspace.focused(), Some(third));
        for (card, text) in [(first, "first"), (second, "second"), (third, "third")] {
            assert_eq!(shown(&app, card).0, text);
        }
        if saved {
            window.save(&mut app);
        }
    }
}

/// Whenever the window was saved last, and whenever it is killed.
#[test]
fn a_message_is_in_the_composer_or_sent_and_never_both() {
    use crate::chat::failure::delivery;
    let refused = Err(delivery::DELIVERY_NOT_SENT.to_owned());
    for answer in [Ok(()), refused] {
        for saved_after in 0..4 {
            let mut window = Window::new();
            let mut app = window.open();
            let card = live_chat(&mut app, Some("a thread"));
            window.save(&mut app);
            for step in 1..4 {
                match step {
                    1 => write(&mut app, card, "do this"),
                    2 => submit(&mut app, card),
                    _ => settle(&mut app, card, answer.clone()),
                }
                if step == saved_after {
                    window.save(&mut app);
                }
                let (composer, sent) = shown(&app, card);
                let known = match (step, &answer) {
                    (1, _) | (3, Err(_)) => ("do this", 0),
                    (2, _) => ("", 1),
                    _ => ("", 0),
                };
                assert_eq!((composer.trim(), sent.len()), known, "at {step}");
                // And after a kill of the one that took it over.
                let next = window.killed(&mut app);
                let mut opened = next.open();
                assert_eq!(shown(&opened, card), (composer.clone(), sent.clone()));
                let next = next.killed(&mut opened);
                assert_eq!(shown(&next.open(), card), (composer, sent));
            }
        }
    }
}

#[test]
fn what_an_older_version_left_in_a_composer_wins_if_it_is_newer() {
    const LAST: &str = "old, and more";
    // What the window was saved with, what the older version left, what is
    // shown then and what gave way.
    for (saved, left, shows, aside) in [
        (LAST, "newer", "newer", None),
        (LAST, "", "", None),
        ("old", "old", LAST, None),
        ("old", "newer", "newer", Some(LAST)),
        ("old", "", "", Some(LAST)),
    ] {
        let mut window = Window::new();
        let mut app = window.open();
        let card = draft_chat(&mut app);
        write(&mut app, card, saved);
        window.save(&mut app);
        write(&mut app, card, &LAST[saved.len()..]);
        window = window.killed(&mut app);
        window.older(card, left);
        for _ in 0..2 {
            let mut app = window.open();
            assert_eq!(shown(&app, card).0, shows, "{saved:?} then {left:?}");
            window = window.killed(&mut app);
            assert_eq!(window.aside(card).as_deref(), aside);
        }
        // What was handed over again as the store had it is the store's, and
        // takes no place aside.
        window.older(card, "newest");
        let mut app = window.open();
        assert_eq!(shown(&app, card).0, "newest");
        window = window.killed(&mut app);
        let aside = aside.or((shows == LAST).then_some(LAST));
        assert_eq!(window.aside(card).as_deref(), aside);
    }
}

/// The window's store still has it open, or has it closed.
#[test]
fn what_a_closed_chat_held_is_in_one_place() {
    let mut window = Window::new();
    let mut app = window.open();
    let card = live_chat(&mut app, Some("a thread"));
    write(&mut app, card, "written");
    window.save(&mut app);
    write(&mut app, card, " more");
    drop(app.begin_chat_close(card));
    assert!(open_panes(&app).is_empty());
    for saved in [false, true] {
        if saved {
            window.save(&mut app);
        }
        let mut next = window.killed(&mut app);
        for _ in 0..2 {
            let mut opened = next.open();
            let kept = opened.durable.kept_chat_drafts.get(&card);
            let kept = kept.map_or(String::new(), |draft| draft.text.clone());
            let composer = shown(&opened, card).0;
            let expected = if saved {
                ("", "written more")
            } else {
                ("written more", "")
            };
            assert_eq!((composer.as_str(), kept.as_str()), expected);
            next = next.killed(&mut opened);
        }
    }
}
