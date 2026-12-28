use super::*;
use crate::agent::Provider;
use crate::app::tests::context_inspector_test_app;
use crate::model::{BootId, WorkspaceId};
use cagents_window_store::SnapshotBase;
use chat_ui::{
    kept_draft_tests::{close, close_confirmed, saved, switch_to_terminal},
    tests::{
        attach_start, chat_runtime, draft_chat, draft_chat_in, hold_for_the_next_turn, live_chat,
        live_chat_for_provider, live_chat_in, settle, starting_chat_in, submit, write,
    },
};
use cosmic::widget::text_editor;
use std::collections::BTreeMap;

/// A conversation that can go on in a terminal.
const THREAD: &str = "68f91b66-a707-41cc-8a69-d55bc9fc1d2e";

/// The files of a window, and the process that saves it.
pub(in crate::app::carried_state) struct Window {
    id: WorkspaceId,
    store: StateStore,
    generation: u64,
    cards: BTreeMap<CardId, u64>,
    directory: tempfile::TempDir,
}

impl Window {
    pub(in crate::app::carried_state) fn new() -> Self {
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
    pub(in crate::app::carried_state) fn open(&self) -> Cagents {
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
        app.restore_unsent_text(app.durable.unsent_text.clone());
        app.restore_carets();
        app.restore_aside_drafts();
        app.restore_owed_to_devices();
        drop(app.initialize_runtimes());
        app.carry_changes();
        app
    }

    /// The window as `app` leaves it if it is killed now. `app` goes on.
    pub(in crate::app::carried_state) fn killed(&self, app: &mut Cagents) -> Self {
        app.carry_changes();
        assert!(app.carried.flush());
        let directory = tempfile::tempdir().unwrap();
        for name in self.pictures() {
            let copy = directory.path().join("carried");
            std::fs::create_dir_all(&copy).unwrap();
            let picture = self.directory.path().join("carried").join(&name);
            // One that nothing names can go at any time.
            let _ = std::fs::copy(picture, copy.join(name));
        }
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

    pub(in crate::app::carried_state) fn save(&mut self, app: &mut Cagents) {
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
    pub(in crate::app::carried_state) fn older(&mut self, card: CardId, text: &str) {
        let mut workspace = self.store.load_workspace(self.id, None).unwrap().unwrap();
        workspace.active_worktree = Some(format!("/{}", CardId::new()).into());
        if text.is_empty() {
            workspace.chat_drafts.remove(&card);
        } else {
            workspace.chat_drafts.insert(card, text.into());
        }
        self.write(&workspace);
    }

    /// The files beside its store that hold pictures.
    pub(in crate::app::carried_state) fn pictures(&self) -> Vec<std::ffi::OsString> {
        let files = std::fs::read_dir(self.directory.path().join("carried"));
        (files.into_iter().flatten())
            .map(|file| file.unwrap().file_name())
            .collect()
    }

    /// The cards that `facet` is carried for.
    pub(in crate::app::carried_state) fn carried_cards(&self, facet: &'static str) -> Vec<CardId> {
        let database = self.directory.path().join("sessions.sqlite3");
        let mut cards = CarriedState::read(&database).unwrap().cards(facet);
        cards.sort_unstable();
        cards
    }

    /// A version without the carried file reopens the closed chat `closed`,
    /// moving its kept draft into the new pane's composer.
    fn older_reopens(&mut self, closed: CardId) -> CardId {
        let mut workspace = self.store.load_workspace(self.id, None).unwrap().unwrap();
        workspace.active_worktree = Some(format!("/{}", CardId::new()).into());
        let draft = workspace.kept_chat_drafts.remove(&closed).unwrap();
        let mut reopened = workspace
            .cards
            .iter()
            .find(|card| card.id == closed)
            .unwrap()
            .clone();
        reopened.id = CardId::new();
        reopened.generation = 0;
        reopened.existence = crate::model::Existence::Open;
        let open = reopened.id;
        workspace.cards.push(reopened);
        if !draft.text.is_empty() {
            workspace.chat_drafts.insert(open, draft.text);
        }
        self.write(&workspace);
        open
    }

    /// A version without the carried file removes `card` from the window's
    /// store.
    pub(in crate::app::carried_state) fn remove_card(&mut self, card: CardId) {
        let mut workspace = self.store.load_workspace(self.id, None).unwrap().unwrap();
        workspace.active_worktree = Some(format!("/{}", CardId::new()).into());
        workspace.cards.retain(|known| known.id != card);
        if workspace.focused == Some(card) {
            workspace.focused = None;
        }
        workspace.chat_drafts.remove(&card);
        workspace.kept_chat_drafts.remove(&card);
        self.write(&workspace);
        let id = card.to_string();
        let connection =
            rusqlite::Connection::open(self.directory.path().join("sessions.sqlite3")).unwrap();
        connection
            .execute_batch("PRAGMA foreign_keys = ON;")
            .unwrap();
        connection
            .execute(
                "DELETE FROM transcript_metadata
                 WHERE terminal_id IN (SELECT terminal_id FROM terminal_recipes WHERE card_id = ?1)",
                [&id],
            )
            .unwrap();
        connection
            .execute("DELETE FROM terminal_recipes WHERE card_id = ?1", [&id])
            .unwrap();
        connection
            .execute("DELETE FROM browser_restore WHERE card_id = ?1", [&id])
            .unwrap();
        connection
            .execute("DELETE FROM cards WHERE card_id = ?1", [&id])
            .unwrap();
        self.cards.remove(&card);
    }

    /// What `facet` carries for `key`, as JSON.
    pub(in crate::app::carried_state) fn carried_json(
        &self,
        key: CarriedKey,
        facet: &'static str,
    ) -> Option<serde_json::Value> {
        let database = self.directory.path().join("sessions.sqlite3");
        let mut read = CarriedState::read(&database).unwrap();
        read.take::<serde_json::Value>(key, facet)
            .map(|(value, _)| value)
    }

    /// Removes `facet` for `key` directly from `carried.sqlite3`.
    pub(in crate::app::carried_state) fn forget_carried(
        &self,
        key: CarriedKey,
        facet: &'static str,
    ) {
        let (carried, _) = Carried::open(&self.store, self.id, &[facet]);
        let carried = carried.unwrap();
        carried.forget(key, facet);
        assert!(carried.flush(std::time::Duration::from_secs(5)));
    }

    /// What gave way in `card`.
    fn aside(&self, card: CardId) -> Option<String> {
        let database = self.directory.path().join("sessions.sqlite3");
        let mut read = CarriedState::read(&database).unwrap();
        let (aside, _) = read.take::<Aside<Composer>>(CarriedKey::Card(card), DRAFT_ASIDE)?;
        Some(aside.text.text)
    }

    /// What closed chats' drafts gave way.
    fn kept_aside(&self) -> Option<HashMap<CardId, KeptChatDraft>> {
        let database = self.directory.path().join("sessions.sqlite3");
        let mut read = CarriedState::read(&database).unwrap();
        let (aside, _) = read.take::<Aside<FoundKept>>(CarriedKey::Window, KEPT_ASIDE)?;
        aside.text.drafts
    }
}

/// What the composer of `card` holds, and the messages it sent without word
/// that they arrived.
fn shown(app: &Cagents, card: CardId) -> (String, Vec<String>) {
    let unsent = app.unsent_in_pane(card);
    let sent = unsent.unconfirmed.into_iter();
    (unsent.text, sent.map(|message| message.text).collect())
}

fn queued(id: &str, text: &str) -> crate::chat::QueuedMessage {
    crate::chat::QueuedMessage {
        id: id.into(),
        text: text.into(),
        editable: true,
        delivery: crate::chat::QueueDelivery::default(),
        attachments: Vec::new(),
    }
}

fn publish_waiting(
    app: &mut Cagents,
    card: CardId,
    busy: bool,
    messages: Vec<crate::chat::QueuedMessage>,
) {
    let handle = chat_runtime(app, card).handle().unwrap().clone();
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.busy = busy;
    snapshot.queued_messages = messages;
    handle.publish_snapshot_for_test(snapshot);
    if let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) {
        runtime.refresh();
    }
}

fn composed(app: &mut Cagents, card: CardId, action: text_editor::Action) {
    let target = chat_runtime(app, card).target;
    drop(app.update(Message::ChatUi(chat_ui::Action::Composer(target, action))));
}

pub(in crate::app::carried_state) fn open_panes(app: &Cagents) -> Vec<CardId> {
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
    let before = app.caret_in_pane(card, TEXT);
    composed(&mut app, card, Action::Select(Motion::Right));
    let caret = app.caret_in_pane(card, TEXT);
    assert!(caret.is_some());
    assert_ne!(caret, before);
    // Also through a process in which nobody touches it.
    for _ in 0..2 {
        window = window.killed(&mut app);
        app = window.open();
        assert_eq!(shown(&app, card).0, TEXT);
        assert_eq!(app.caret_in_pane(card, TEXT), caret);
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
                // One the provider took can still be lost until its
                // conversation shows it.
                let known = match (step, &answer) {
                    (1, _) | (3, Err(_)) => ("do this", 0),
                    _ => ("", 1),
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

/// The window's store doesn't know it yet, has it open, or has it closed.
#[test]
fn what_a_closed_chat_held_is_in_one_place() {
    for known in [false, true] {
        let mut window = Window::new();
        let mut app = window.open();
        window.save(&mut app);
        let card = live_chat(&mut app, Some("a thread"));
        write(&mut app, card, "written");
        if known {
            window.save(&mut app);
        }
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
                let open = known && !saved;
                let expected = if open {
                    ("written more", "")
                } else {
                    ("", "written more")
                };
                assert_eq!((composer.as_str(), kept.as_str()), expected);
                assert_eq!(opened.kept_chat_entry(card).is_some(), !open);
                next = next.killed(&mut opened);
            }
        }
    }
}

/// The window's store has the chat open, with what it held before.
#[test]
fn a_closed_chat_that_opens_again_has_what_closing_it_kept() {
    let mut window = Window::new();
    let mut app = window.open();
    let card = live_chat_for_provider(&mut app, Provider::Claude, Some("asks"));
    write(&mut app, card, "written");
    chat_ui::begin_answers(&mut app, card);
    window.save(&mut app);
    drop(app.begin_chat_close(card));
    let kept = app.durable.kept_chat_drafts[&card].text.clone();
    for text in ["written", "It has the trace"] {
        assert!(kept.contains(text), "{kept:?}");
    }
    for _ in 0..2 {
        window = window.killed(&mut app);
        app = window.open();
        assert_eq!(open_panes(&app), [card]);
        assert_eq!(shown(&app, card).0, kept);
        assert!(app.unsent_text().answers.is_empty());
        assert!(!app.durable.kept_chat_drafts.contains_key(&card));
    }
}

#[test]
fn a_first_message_discarded_as_its_chat_closed_does_not_come_back() {
    for written in ["", "written after it"] {
        let mut window = Window::new();
        let mut app = window.open();
        let directory = Path::new("/workspace/chat-fixture");
        let (card, _) = starting_chat_in(&mut app, Provider::Claude, directory);
        attach_start(&mut app, card, Some("sending"));
        if !written.is_empty() {
            write(&mut app, card, written);
        }
        window.save(&mut app);
        close_confirmed(&mut app, card);
        for _ in 0..2 {
            window = window.killed(&mut app);
            app = window.open();
            assert_eq!(open_panes(&app), [card]);
            assert_eq!(shown(&app, card), (written.to_owned(), Vec::new()));
        }
    }
}

/// It is kept with a closed chat that is made for it.
#[test]
fn what_a_chat_held_that_became_a_terminal_can_be_found() {
    let mut window = Window::new();
    let mut app = window.open();
    let card = live_chat_for_provider(&mut app, Provider::Claude, Some(THREAD));
    write(&mut app, card, "written");
    window.save(&mut app);
    let (_, terminal) = switch_to_terminal(&mut app, card);
    let origin = app.terminal_return_draft(terminal.id, None).unwrap();
    for _ in 0..2 {
        window = window.killed(&mut app);
        app = window.open();
        assert_eq!(app.durable.kept_chat_drafts[&origin].text, "written");
        assert!(app.kept_chat_entry(origin).is_some());
    }
}

/// The service can list a chat under another pane than `from`, which this
/// window opened for it. What that held goes to the pane returned, where no
/// chat has opened yet.
pub(in crate::app::carried_state) fn replaced(app: &mut Cagents, from: CardId) -> CardId {
    let mut listed = app.card_state(from).unwrap().clone();
    listed.id = CardId::new();
    let to = listed.id;
    Arc::make_mut(&mut app.durable).cards.push(listed);
    app.move_unsent_chat(from, to);
    app.cards.remove(&from);
    app.card_state_mut(from).unwrap().existence = project_ui::removed_existence("replaced");
    to
}

#[test]
fn what_goes_to_the_pane_that_takes_the_place_of_another_is_in_one_place() {
    let mut window = Window::new();
    let mut app = window.open();
    let from = draft_chat(&mut app);
    write(&mut app, from, "written");
    window.save(&mut app);
    let to = replaced(&mut app, from);
    for saved in [false, true] {
        if saved {
            window.save(&mut app);
        }
        let mut next = window.killed(&mut app);
        for _ in 0..2 {
            let mut opened = next.open();
            assert_eq!(shown(&opened, from).0, "");
            assert_eq!(shown(&opened, to).0, "written");
            assert!(open_panes(&opened).contains(&to));
            next = next.killed(&mut opened);
        }
    }
}

/// A conversation that comes back from a terminal does so in the same pane,
/// which the window's store has as the terminal for a second more.
#[test]
fn a_message_sent_from_a_chat_that_was_a_terminal_is_known() {
    use crate::chat::failure::delivery;
    const TEXT: &str = "do this";
    // Whether it is still on its way as it moves, or the answer got lost.
    for lost in [false, true] {
        let mut window = Window::new();
        let mut app = window.open();
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some(THREAD));
        let (chat, _) = switch_to_terminal(&mut app, card);
        window.save(&mut app);
        // What another pane held for the conversation comes along.
        let from = live_chat_for_provider(&mut app, Provider::Claude, Some("a thread"));
        write(&mut app, from, TEXT);
        submit(&mut app, from);
        if lost {
            let answer = Err(delivery::LOST_DELIVERY_OUTCOME.into());
            settle(&mut app, from, answer);
        }
        app.card_state_mut(card).unwrap().kind = CardKind::Chat(chat);
        app.move_unsent_chat(from, card);
        let known = |app: &Cagents| {
            let unsent = app.unsent_in_pane(card);
            let unconfirmed = unsent.unconfirmed.first().map(|sent| sent.text.clone());
            (unsent.text, unsent.sending.is_some(), unconfirmed)
        };
        let expected = if lost {
            (String::new(), false, Some(TEXT.to_owned()))
        } else {
            // It is shown with word that it may have arrived.
            (TEXT.to_owned(), true, None)
        };
        assert_eq!(known(&app), expected);
        for _ in 0..2 {
            window = window.killed(&mut app);
            app = window.open();
            assert!(!matches!(
                app.card_state(card).unwrap().kind,
                CardKind::Chat(_)
            ));
            assert_eq!(known(&app), expected);
        }
    }
}

/// Reopening a closed chat takes back what it held before the chat has
/// started.
#[test]
fn what_a_chat_takes_back_as_it_reopens_is_in_one_place() {
    fn places(app: &Cagents) -> (usize, usize) {
        let kept = app.durable.kept_chat_drafts.values();
        let panes = open_panes(app).into_iter();
        (
            kept.filter(|draft| draft.text == "written").count(),
            panes
                .filter(|card| shown(app, *card).0 == "written")
                .count(),
        )
    }
    let project = tempfile::tempdir().unwrap();
    let mut window = Window::new();
    let mut app = window.open();
    let card = live_chat_in(&mut app, Provider::Claude, project.path(), Some("kept"));
    write(&mut app, card, "written");
    close(&mut app, card);
    window.save(&mut app);
    assert_eq!(places(&app), (1, 0));
    drop(app.resume_saved_conversation(saved(&app, card)));
    assert_eq!(places(&app), (0, 1));
    for saved in [false, true] {
        if saved {
            window.save(&mut app);
        }
        let mut next = window.killed(&mut app);
        for _ in 0..2 {
            let mut opened = next.open();
            assert_eq!(places(&opened), (0, 1));
            next = next.killed(&mut opened);
        }
    }
}

/// It leaves the composer as it is held, and another version that has the
/// window next knows only the composer.
#[test]
fn a_message_held_for_the_next_turn_is_in_one_place() {
    const TEXT: &str = "next";
    // What that version left in the composer, if one had the window, what is
    // shown and held then, and what gave way.
    for (left, shows, held, aside) in [
        (None, "", Some(TEXT), None),
        (Some(TEXT), "", Some(TEXT), None),
        (Some(""), "", None, Some(TEXT)),
        (Some("other"), "other", None, Some(TEXT)),
    ] {
        let mut window = Window::new();
        let mut app = window.open();
        let card = live_chat(&mut app, Some("a thread"));
        write(&mut app, card, TEXT);
        window.save(&mut app);
        hold_for_the_next_turn(&mut app, card);
        window = window.killed(&mut app);
        if let Some(left) = left {
            window.older(card, left);
        }
        for _ in 0..2 {
            let mut app = window.open();
            let unsent = app.unsent_in_pane(card);
            assert_eq!(unsent.text, shows, "after {left:?}");
            let texts = unsent.update_held.iter();
            let texts: Vec<_> = texts.map(|prompt| prompt.text.as_str()).collect();
            assert_eq!(texts, Vec::from_iter(held), "after {left:?}");
            window = window.killed(&mut app);
            assert_eq!(window.aside(card).as_deref(), aside);
        }
    }
}

/// Closing a chat with a message waiting for the next turn before the window's
/// store hears of the close opens it again with the queue marked stopped, or
/// keeps it with the closed chat when the store never knew the pane.
#[test]
fn what_a_closed_chat_had_waiting_is_in_one_place() {
    let message = queued("q-1", "waiting for the next turn");
    for known in [false, true] {
        let mut window = Window::new();
        let mut app = window.open();
        window.save(&mut app);
        let card = live_chat(&mut app, Some("a thread"));
        publish_waiting(&mut app, card, true, vec![message.clone()]);
        if known {
            window.save(&mut app);
        }
        close_confirmed(&mut app, card);
        assert!(open_panes(&app).is_empty());
        assert_eq!(
            app.durable.kept_chat_drafts[&card].waiting,
            [message.clone()]
        );
        for saved in [false, true] {
            if saved {
                window.save(&mut app);
            }
            let mut next = window.killed(&mut app);
            for _ in 0..2 {
                let mut opened = next.open();
                let waiting = opened.unsent_in_pane(card).waiting;
                let kept = opened
                    .durable
                    .kept_chat_drafts
                    .get(&card)
                    .map_or_else(Vec::new, |draft| draft.waiting.clone());
                let open = known && !saved;
                if open {
                    assert_eq!(open_panes(&opened), [card], "{known} {saved}");
                    assert!(waiting.stopped, "{known} {saved}");
                    assert_eq!(waiting.messages, [message.clone()], "{known} {saved}");
                    assert!(kept.is_empty(), "{known} {saved}");
                } else {
                    assert!(open_panes(&opened).is_empty(), "{known} {saved}");
                    assert!(waiting.is_empty(), "{known} {saved}");
                    assert_eq!(kept, [message.clone()], "{known} {saved}");
                }
                assert_eq!(opened.kept_chat_entry(card).is_some(), !open);
                next = next.killed(&mut opened);
            }
        }
    }
}

/// A chat that becomes a terminal keeps what it sent with the closed chat made
/// for that terminal, and leaves none of that chat-only state on the terminal.
#[test]
fn a_pane_that_became_a_terminal_drops_sent_chat_state() {
    use crate::chat::failure::delivery;
    const TEXT: &str = "do this";
    for provider in [Provider::Claude, Provider::Codex] {
        let mut window = Window::new();
        let mut app = window.open();
        let card = live_chat_for_provider(&mut app, provider, Some(THREAD));
        write(&mut app, card, TEXT);
        submit(&mut app, card);
        settle(&mut app, card, Err(delivery::LOST_DELIVERY_OUTCOME.into()));
        window.save(&mut app);
        let (_, terminal) = switch_to_terminal(&mut app, card);
        let origin = app.terminal_return_draft(terminal.id, None).unwrap();
        let check = |app: &Cagents, label: &str| {
            let unsent = app.unsent_in_pane(card);
            assert!(unsent.delivery.is_none(), "{label}");
            assert!(unsent.sending.is_none(), "{label}");
            assert!(unsent.unconfirmed.is_empty(), "{label}");
            assert!(unsent.update_held.is_empty(), "{label}");
            assert!(unsent.waiting.is_empty(), "{label}");
            let kept = &app.durable.kept_chat_drafts[&origin];
            assert_eq!(kept.unconfirmed.len(), 1, "{label}");
            assert_eq!(kept.unconfirmed[0].text, TEXT, "{label}");
        };
        check(&app, "after switch");
        for saved in [false, true] {
            if saved {
                window.save(&mut app);
            }
            let mut next = window.killed(&mut app);
            for _ in 0..2 {
                let mut opened = next.open();
                check(&opened, &format!("{provider:?} saved={saved}"));
                next = next.killed(&mut opened);
            }
        }
    }
}

/// A chat that came back from its terminal just before a kill opens as that
/// terminal, keeping its waiting queue through another kill; once the store
/// saves it as a terminal, chat-only state clears.
#[test]
fn a_waiting_message_of_a_chat_that_was_a_terminal_survives_a_second_kill() {
    let message = queued("q-1", "wait for the next turn");
    let mut window = Window::new();
    let mut app = window.open();
    let card = live_chat_for_provider(&mut app, Provider::Claude, Some(THREAD));
    publish_waiting(&mut app, card, false, vec![message.clone()]);
    let (chat, terminal) = switch_to_terminal(&mut app, card);
    window.save(&mut app);

    app.reclaim_shared_terminal_draft(card, terminal.id, &chat);
    app.card_state_mut(card).unwrap().kind = CardKind::Chat(chat);
    let waiting = app.unsent_in_pane(card).waiting;
    assert!(waiting.stopped);
    assert_eq!(waiting.messages, [message.clone()]);
    assert!(app.durable.kept_chat_drafts.is_empty());

    for _ in 0..2 {
        window = window.killed(&mut app);
        app = window.open();
        assert!(!matches!(
            app.card_state(card).unwrap().kind,
            CardKind::Chat(_)
        ));
        let waiting = app.unsent_in_pane(card).waiting;
        assert!(waiting.stopped);
        assert_eq!(waiting.messages, [message.clone()]);
        assert!(app.durable.kept_chat_drafts.is_empty());
    }

    // Once saved while it stays a terminal, nothing keeps the queue alive.
    window.save(&mut app);
    for _ in 0..2 {
        window = window.killed(&mut app);
        app = window.open();
        assert!(app.unsent_in_pane(card).waiting.is_empty());
    }
    window = window.killed(&mut app);
    assert!(!window.carried_cards(DRAFT).contains(&card));
}

/// A terminal that holds state of a message its chat sent or held for an
/// update clears it once the window's store saves it as a terminal.
#[test]
fn a_pane_that_stays_a_terminal_clears_sent_and_update_held_state() {
    use crate::chat::failure::delivery;
    const TEXT: &str = "do this";
    #[derive(Clone, Copy, Debug)]
    enum Kind {
        Sending,
        Unconfirmed,
        UpdateHeld,
    }
    for kind in [Kind::Sending, Kind::Unconfirmed, Kind::UpdateHeld] {
        let mut window = Window::new();
        let mut app = window.open();
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some(THREAD));
        let (chat, _) = switch_to_terminal(&mut app, card);
        window.save(&mut app);
        let from = live_chat_for_provider(&mut app, Provider::Claude, Some("a thread"));
        write(&mut app, from, TEXT);
        match kind {
            Kind::Sending => submit(&mut app, from),
            Kind::Unconfirmed => {
                submit(&mut app, from);
                settle(&mut app, from, Err(delivery::LOST_DELIVERY_OUTCOME.into()));
            }
            Kind::UpdateHeld => {
                hold_for_the_next_turn(&mut app, from);
                window = window.killed(&mut app);
                app = window.open();
            }
        }
        app.card_state_mut(card).unwrap().kind = CardKind::Chat(chat);
        app.move_unsent_chat(from, card);
        for _ in 0..2 {
            window = window.killed(&mut app);
            app = window.open();
            let unsent = app.unsent_in_pane(card);
            match kind {
                Kind::Sending => assert!(unsent.sending.is_some(), "{kind:?}"),
                Kind::Unconfirmed => assert_eq!(unsent.unconfirmed.len(), 1, "{kind:?}"),
                Kind::UpdateHeld => assert_eq!(unsent.update_held.len(), 1, "{kind:?}"),
            }
        }
        window.save(&mut app);
        for _ in 0..2 {
            window = window.killed(&mut app);
            app = window.open();
            let unsent = app.unsent_in_pane(card);
            assert!(unsent.delivery.is_none(), "{kind:?}");
            assert!(unsent.sending.is_none(), "{kind:?}");
            assert!(unsent.unconfirmed.is_empty(), "{kind:?}");
            assert!(unsent.update_held.is_empty(), "{kind:?}");
            assert!(unsent.waiting.is_empty(), "{kind:?}");
        }
        window = window.killed(&mut app);
        if !matches!(kind, Kind::Sending) {
            assert!(!window.carried_cards(DRAFT).contains(&card), "{kind:?}");
        }
    }
}

/// Closed-chat drafts already in the window's store when `KEPT` was written
/// are not put aside if an older version reopens them into the composer, while
/// drafts only in `KEPT` still are.
#[test]
fn a_closed_draft_an_older_version_reopens_is_not_put_aside() {
    // Part 1: `first` was saved in the store; closing `second` rewrote `KEPT`
    // before the next store save, then an older version reopened `first`.
    let mut window = Window::new();
    let mut app = window.open();
    let first = live_chat(&mut app, Some("first"));
    write(&mut app, first, "already saved");
    drop(app.begin_chat_close(first));
    window.save(&mut app);

    let second = live_chat(&mut app, Some("second"));
    write(&mut app, second, "unsaved closed");
    drop(app.begin_chat_close(second));
    window = window.killed(&mut app);

    let reopened = window.older_reopens(first);
    let mut app = window.open();
    assert_eq!(shown(&app, reopened).0, "already saved");
    window = window.killed(&mut app);
    let aside = window
        .kept_aside()
        .expect("unsaved closed draft is kept aside");
    assert!(!aside.contains_key(&first));
    assert_eq!(aside[&second].text, "unsaved closed");

    // Part 2: `KEPT` is rewritten after a missed save with only what the store
    // already had, killed before save, and an older version reopens that chat.
    let mut window = Window::new();
    let mut app = window.open();
    let only = live_chat(&mut app, Some("only"));
    write(&mut app, only, "in store");
    drop(app.begin_chat_close(only));
    window.save(&mut app);
    window = window.killed(&mut app);

    window.older(CardId::new(), "");
    let mut app = window.open();
    window = window.killed(&mut app);

    let reopened = window.older_reopens(only);
    let mut app = window.open();
    assert_eq!(shown(&app, reopened).0, "in store");
    window = window.killed(&mut app);
    assert!(window.kept_aside().is_none());
}

/// A carried `KEPT` value written before the `saved` baseline field existed
/// still deserializes cleanly and puts unseen drafts aside on conflict.
#[test]
fn a_legacy_kept_record_without_saved_still_puts_unsaved_drafts_aside() {
    let mut window = Window::new();
    let mut app = window.open();
    window.save(&mut app);
    let card = CardId::new();
    let mut drafts = HashMap::new();
    drafts.insert(
        card,
        KeptChatDraft {
            text: "from an older build".into(),
            closed_at_unix_ms: unix_millis(),
            ..KeptChatDraft::default()
        },
    );
    let legacy = serde_json::json!({
        "draft": true,
        "drafts": drafts,
        "prompts": [],
        "cards": [],
    });
    app.carried
        .store
        .as_ref()
        .unwrap()
        .keep(CarriedKey::Window, KEPT, &legacy);
    window = window.killed(&mut app);

    window.older(CardId::new(), "");
    let mut app = window.open();
    window = window.killed(&mut app);
    let aside = window.kept_aside().expect("legacy draft is put aside");
    assert_eq!(aside[&card].text, "from an older build");
}

/// An open chat's draft that gave way to an older version's save stays in
/// composer prompt history (Up-arrow) across restarts until edited, sent, or
/// expired, without clobbering the newer text or showing a startup notice.
#[test]
fn older_draft_aside_is_offered_in_composer_history_until_used_or_expired() {
    for later in ["newer", ""] {
        let mut window = Window::new();
        let mut app = window.open();
        let card = draft_chat(&mut app);
        write(&mut app, card, "old");
        window.save(&mut app);
        write(&mut app, card, ", and more");
        window = window.killed(&mut app);
        window.older(card, later);

        // Both on the startup that put it aside and on a subsequent startup
        // within 30 days, Up recalls the older text and Down restores the
        // newer text without consuming the aside entry.
        for _ in 0..2 {
            let mut app = window.open();
            assert!(app.status.is_none());
            assert_eq!(shown(&app, card).0, later);
            let target = chat_runtime(&app, card).target;
            drop(app.update(Message::ChatUi(chat_ui::Action::HistoryOlder(target))));
            assert_eq!(
                app.chat_composer_text(card).as_deref(),
                Some("old, and more")
            );
            drop(app.update(Message::ChatUi(chat_ui::Action::HistoryNewer(target))));
            assert_eq!(app.chat_composer_text(card).as_deref(), Some(later));
            window = window.killed(&mut app);
            assert_eq!(window.aside(card).as_deref(), Some("old, and more"));
        }

        // Editing the recalled older text adopts it and forgets DRAFT_ASIDE.
        let mut app = window.open();
        let target = chat_runtime(&app, card).target;
        drop(app.update(Message::ChatUi(chat_ui::Action::HistoryOlder(target))));
        assert_eq!(
            app.chat_composer_text(card).as_deref(),
            Some("old, and more")
        );
        composed(
            &mut app,
            card,
            text_editor::Action::Edit(text_editor::Edit::Insert('!')),
        );
        window = window.killed(&mut app);
        assert_eq!(window.aside(card), None);
    }

    // Sending identical text in a live chat also forgets DRAFT_ASIDE, and an
    // expired aside is no longer offered.
    let mut window = Window::new();
    let mut app = window.open();
    let card = live_chat(&mut app, Some("a thread"));
    write(&mut app, card, "old");
    window.save(&mut app);
    write(&mut app, card, ", and more");
    window = window.killed(&mut app);
    window.older(card, "newer");

    let mut app = window.open();
    attach_start(&mut app, card, Some("a thread"));
    let target = chat_runtime(&app, card).target;
    drop(app.update(Message::ChatUi(chat_ui::Action::HistoryOlder(target))));
    assert_eq!(
        app.chat_composer_text(card).as_deref(),
        Some("old, and more")
    );
    submit(&mut app, card);
    settle(&mut app, card, Ok(()));
    assert_eq!(app.chat_composer_text(card).as_deref(), Some("newer"));
    window = window.killed(&mut app);
    assert_eq!(window.aside(card), None);

    // After 30 days, an expired DRAFT_ASIDE is dropped and not offered.
    let mut app = window.open();
    let expired = Aside {
        draft: true,
        gave_way_at_unix_ms: unix_millis() - KeptChatDraft::RETENTION_MS - 1,
        text: Composer {
            text: "too old".into(),
            attachments: Vec::new(),
        },
    };
    app.carried
        .store
        .as_ref()
        .unwrap()
        .keep(CarriedKey::Card(card), DRAFT_ASIDE, &expired);
    window = window.killed(&mut app);
    let mut app = window.open();
    attach_start(&mut app, card, Some("a thread"));
    let target = chat_runtime(&app, card).target;
    drop(app.update(Message::ChatUi(chat_ui::Action::HistoryOlder(target))));
    assert_ne!(app.chat_composer_text(card).as_deref(), Some("too old"));
    window = window.killed(&mut app);
    assert_eq!(window.aside(card), None);
}

/// Closed chats' kept drafts that gave way to a later save are offered among
/// the kept drafts when no newer kept draft exists, and in the reopened chat's
/// composer history when a newer kept draft won.
#[test]
fn closed_chat_kept_aside_is_offered_among_kept_drafts_and_composer_history() {
    let project = tempfile::tempdir().unwrap();

    // Part 1: An unsaved closed chat in KEPT_ASIDE appears among kept drafts
    // and reopens with its text when chosen, forgetting KEPT_ASIDE.
    let mut window = Window::new();
    let mut app = window.open();
    let first = live_chat_in(&mut app, Provider::Claude, project.path(), Some("first"));
    write(&mut app, first, "already saved");
    drop(app.begin_chat_close(first));
    window.save(&mut app);

    let second = live_chat_in(&mut app, Provider::Claude, project.path(), Some("second"));
    write(&mut app, second, "unsaved closed");
    drop(app.begin_chat_close(second));
    window = window.killed(&mut app);

    let _reopened_first = window.older_reopens(first);
    let mut app = window.open();
    assert!(app.status.is_none());
    let entry = app
        .kept_chat_entry(second)
        .expect("aside closed chat appears among kept drafts");
    let before = open_panes(&app);
    drop(app.reopen_kept_chat(entry));
    let reopened_second = open_panes(&app)
        .into_iter()
        .find(|card| !before.contains(card))
        .expect("reopening creates a pane");
    assert_eq!(shown(&app, reopened_second).0, "unsaved closed");
    window = window.killed(&mut app);
    assert!(window.kept_aside().is_none());

    // Part 2: When a closed chat has a newer kept draft in sessions.sqlite3
    // and an older draft in KEPT_ASIDE, reopening puts the newer draft in the
    // composer and offers the older one via Up-arrow.
    let mut window = Window::new();
    let mut app = window.open();
    let closed = draft_chat_in(&mut app, Provider::Claude, project.path());
    write(&mut app, closed, "newer closed");
    close(&mut app, closed);
    window.save(&mut app);

    let mut aside_drafts = HashMap::new();
    aside_drafts.insert(
        closed,
        KeptChatDraft {
            text: "older closed".into(),
            closed_at_unix_ms: unix_millis(),
            ..KeptChatDraft::default()
        },
    );
    let kept_aside = Aside {
        draft: true,
        gave_way_at_unix_ms: unix_millis(),
        text: serde_json::json!({
            "draft": true,
            "drafts": aside_drafts,
            "prompts": [],
            "cards": [],
        }),
    };
    app.carried
        .store
        .as_ref()
        .unwrap()
        .keep(CarriedKey::Window, KEPT_ASIDE, &kept_aside);
    window = window.killed(&mut app);

    let mut app = window.open();
    let entry = app
        .kept_chat_entry(closed)
        .expect("closed chat has a kept draft");
    let before = open_panes(&app);
    drop(app.reopen_kept_chat(entry));
    let reopened = open_panes(&app)
        .into_iter()
        .find(|card| !before.contains(card))
        .expect("reopening creates a pane");
    let target = chat_runtime(&app, reopened).target;
    assert_eq!(
        app.chat_composer_text(reopened).as_deref(),
        Some("newer closed")
    );
    drop(app.update(Message::ChatUi(chat_ui::Action::HistoryOlder(target))));
    assert_eq!(
        app.chat_composer_text(reopened).as_deref(),
        Some("older closed")
    );
    drop(app.update(Message::ChatUi(chat_ui::Action::HistoryNewer(target))));
    assert_eq!(
        app.chat_composer_text(reopened).as_deref(),
        Some("newer closed")
    );

    // Adopting the recalled older draft forgets KEPT_ASIDE.
    drop(app.update(Message::ChatUi(chat_ui::Action::HistoryOlder(target))));
    composed(
        &mut app,
        reopened,
        text_editor::Action::Edit(text_editor::Edit::Insert('!')),
    );
    window = window.killed(&mut app);
    assert!(window.kept_aside().is_none());
}

/// Quick chat text that gave way to a later save in `window.unsent.aside` is
/// offered in quick chat's composer history without clobbering the newer save.
#[test]
fn quick_chat_aside_is_offered_in_quick_chat_composer_history() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().to_str().unwrap().to_owned();
    let open_with_project = |window: &Window| {
        let mut app = window.open();
        chat_ui::add_project(&mut app, "repo", &root);
        app
    };
    for later in [Some("newer quick"), None] {
        let mut window = Window::new();
        let mut app = open_with_project(&window);
        let session = app
            .new_draft_session(Provider::Claude, project.path().to_path_buf())
            .unwrap();
        drop(app.open_quick_chat());
        let quick = app.quick_chat.shown_card().expect("quick chat opens");
        write(&mut app, quick, "old quick");
        let _ = app.save_unsent_text_soon();
        window.save(&mut app);
        write(&mut app, quick, ", and more");
        let _ = app.save_unsent_text_soon();
        window = window.killed(&mut app);

        let mut workspace = window
            .store
            .load_workspace(window.id, None)
            .unwrap()
            .unwrap();
        workspace.carried = None;
        workspace.active_worktree = Some(format!("/{}", CardId::new()).into());
        workspace.unsent_text.chat = later.map(|text| crate::model::UnsentChat {
            session: session.clone(),
            text: text.into(),
            attachments: Vec::new(),
        });
        window.write(&workspace);

        for _ in 0..2 {
            let mut app = open_with_project(&window);
            assert!(app.status.is_none());
            drop(app.open_quick_chat());
            let quick = app.quick_chat.shown_card().expect("quick chat opens");
            let target = chat_runtime(&app, quick).target;
            assert_eq!(
                app.chat_composer_text(quick).as_deref(),
                Some(later.unwrap_or(""))
            );
            drop(app.update(Message::ChatUi(chat_ui::Action::HistoryOlder(target))));
            assert_eq!(
                app.chat_composer_text(quick).as_deref(),
                Some("old quick, and more")
            );
            drop(app.update(Message::ChatUi(chat_ui::Action::HistoryNewer(target))));
            assert_eq!(
                app.chat_composer_text(quick).as_deref(),
                Some(later.unwrap_or(""))
            );
            window = window.killed(&mut app);
            assert!(
                window
                    .carried_json(CarriedKey::Window, typed::UNSENT_ASIDE)
                    .is_some()
            );
        }

        let mut app = open_with_project(&window);
        drop(app.open_quick_chat());
        let quick = app.quick_chat.shown_card().expect("quick chat opens");
        let target = chat_runtime(&app, quick).target;
        drop(app.update(Message::ChatUi(chat_ui::Action::HistoryOlder(target))));
        assert_eq!(
            app.chat_composer_text(quick).as_deref(),
            Some("old quick, and more")
        );
        composed(
            &mut app,
            quick,
            text_editor::Action::Edit(text_editor::Edit::Insert('!')),
        );
        window = window.killed(&mut app);
        assert!(
            window
                .carried_json(CarriedKey::Window, typed::UNSENT_ASIDE)
                .is_none()
        );
    }
}

/// What another agent sent isn't among the prompts Up brings to the composer,
/// nor is the beginning of what may be another's.
#[test]
fn a_kept_draft_is_recalled_without_another_agents_messages() {
    let sent = chat_ui::tests::prompt_of_its_owner("sent");
    let long = "x".repeat(crate::chat::QueuedMessage::PREVIEW_BYTES);
    let cut = crate::chat::QueuedMessage::new("cut".into(), format!("{}{long}", sent.text));
    assert!(cut.cut_text().is_some());
    let mut draft = KeptChatDraft {
        waiting: vec![sent, cut],
        ..KeptChatDraft::default()
    };
    assert!(kept_draft_prompt(&draft).is_none());
    draft.waiting.push(queued("mine", "Then the tests"));
    draft.text = "And the docs".into();
    assert_eq!(
        kept_draft_prompt(&draft).unwrap().text,
        "Then the tests\nAnd the docs"
    );
}
