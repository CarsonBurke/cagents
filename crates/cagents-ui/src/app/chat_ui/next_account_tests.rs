use super::super::tests::{
    KNOWN_THREAD, account_commit_reply, chat_runtime, chat_runtime_attempt, chat_runtime_mut,
    fixture_handle, flush_session, live_chat, open_session, report_codex_quota, write,
};
use super::*;
use crate::account::routing::Hold;

/// An idle Codex chat whose account has usage left, and another account it
/// could go to.
struct Healthy {
    app: Cagents,
    card: CardId,
    own: AccountId,
    other: AccountId,
    _directory: tempfile::TempDir,
}

impl Healthy {
    fn new() -> Self {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        open_session(&mut app, directory.path());
        let other = app.account_ui.add_managed_fixture(Provider::Codex, 105);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        let own = Account::system(Provider::Codex).id();
        report_codex_quota(&mut app, &own, true);
        report_codex_quota(&mut app, &other, true);
        app.persist();
        flush_session(&app);
        Self {
            app,
            card,
            own,
            other,
            _directory: directory,
        }
    }

    fn target(&self) -> Target {
        chat_runtime(&self.app, self.card).target
    }

    fn snapshot(&mut self) -> &mut Snapshot {
        Arc::make_mut(&mut chat_runtime_mut(&mut self.app, self.card).snapshot)
    }

    fn pick(&mut self, id: &AccountId) {
        let target = self.target();
        drop(
            self.app
                .update(Message::ChatUi(Action::ChooseAccount(target, id.clone()))),
        );
    }

    fn send(&mut self) {
        let target = self.target();
        drop(
            self.app
                .update(Message::ChatUi(Action::Submit(target, PromptMode::Send))),
        );
    }

    /// The account the composer's footer shows.
    fn shown(&self) -> Option<AccountId> {
        let runtime = chat_runtime(&self.app, self.card);
        self.app
            .composer_accounts(runtime)?
            .choices
            .into_iter()
            .find(|choice| choice.selected)
            .map(|choice| choice.id.clone())
    }

    fn moving(&self) -> bool {
        self.app.chat_account_move_pending(self.card)
    }

    fn note(&self) -> Option<&str> {
        chat_runtime(&self.app, self.card).composer_note()
    }
}

/// Picking an account does nothing to the chat by itself. Its next message
/// goes there, once, and the chat keeps that account from then on.
#[test]
fn the_next_message_takes_a_chat_to_the_account_picked_for_it() {
    let mut chat = Healthy::new();
    let (own, other) = (chat.own.clone(), chat.other.clone());
    assert_eq!(chat.shown().as_ref(), Some(&own));

    chat.pick(&other);
    assert_eq!(chat.shown().as_ref(), Some(&other));
    assert!(!chat.moving(), "nothing moves before a message is sent");
    assert_eq!(chat.note(), None);

    write(&mut chat.app, chat.card, "Carry on there");
    chat.send();
    assert!(chat.moving());
    let switch = chat_runtime_attempt(&chat.app, chat.card);
    let handle = fixture_handle(&chat.app, chat.card, Some(KNOWN_THREAD));
    let moved = handle.session();
    assert_eq!(
        Hold::recorded(&moved.launch.recipe),
        Some(Hold::Pinned),
        "the person picked this account"
    );
    let task = chat.app.update(Message::ChatUi(Action::Ready(
        switch,
        Ready(Arc::new(Mutex::new(Some(Ok(handle))))),
    )));
    drop(chat.app.update(account_commit_reply(task)));

    let runtime = chat_runtime(&chat.app, chat.card);
    assert_eq!(runtime.session, moved);
    assert_eq!(
        runtime
            .commands
            .in_flight()
            .and_then(|sent| sent.sent.as_deref())
            .map(str::trim),
        Some("Carry on there")
    );
    assert!(runtime.next_account.is_none());
    assert_eq!(chat.shown().as_ref(), Some(&other));
}

#[test]
fn picking_the_account_a_chat_runs_on_takes_the_choice_back() {
    let mut chat = Healthy::new();
    let (own, other) = (chat.own.clone(), chat.other.clone());
    chat.pick(&other);
    chat.pick(&own);
    assert_eq!(chat.shown().as_ref(), Some(&own));
    write(&mut chat.app, chat.card, "Stay here");
    chat.send();
    assert!(!chat.moving());
    assert!(
        chat_runtime(&chat.app, chat.card)
            .commands
            .in_flight()
            .is_some()
    );
}

/// A message for the turn under way belongs to it, so it goes where that runs.
#[test]
fn a_running_turn_ends_before_the_chat_moves() {
    let mut chat = Healthy::new();
    let other = chat.other.clone();
    chat.snapshot().busy = true;
    chat.pick(&other);
    assert_eq!(chat.shown().as_ref(), Some(&other));
    write(&mut chat.app, chat.card, "One more thing");
    chat.send();
    assert!(!chat.moving());
    assert!(
        chat_runtime(&chat.app, chat.card).next_account.is_some(),
        "the choice stands"
    );
}

/// One queued behind that turn comes after it, so it goes where the chat then
/// does, though the provider would have taken it.
#[test]
fn a_queued_message_moves_the_chat_once_the_turn_has_ended() {
    let mut chat = Healthy::new();
    let other = chat.other.clone();
    let working = {
        let snapshot = chat.snapshot();
        snapshot.ready = true;
        snapshot.busy = true;
        snapshot.capabilities.queue = true;
        snapshot.clone()
    };
    chat.pick(&other);
    write(&mut chat.app, chat.card, "Then do this");
    let target = chat.target();
    drop(
        chat.app
            .update(Message::ChatUi(Action::Submit(target, PromptMode::Queue))),
    );
    let runtime = chat_runtime(&chat.app, chat.card);
    assert!(runtime.commands.is_idle(), "the provider wasn't handed it");
    assert_eq!(runtime.followups.len(), 1);
    assert!(!chat.moving());

    let rested = Snapshot {
        busy: false,
        ..working
    };
    let runtime = chat_runtime_mut(&mut chat.app, chat.card);
    let handle = runtime.handle().unwrap().clone();
    handle.replace_snapshot_for_test(rested.clone());
    runtime.snapshot = Arc::new(rested);
    drop(
        chat.app
            .update(Message::ChatUi(Action::DispatchQueued(target))),
    );
    assert!(chat.moving());
}

/// A command the agent left running may be wanted, and never ends by itself
/// if it is a server. Only the person can say.
#[test]
fn commands_left_running_are_ended_only_once_the_person_was_told() {
    use crate::agent::background::{Task as Left, Tasks};
    let mut chat = Healthy::new();
    let other = chat.other.clone();
    chat.snapshot().left_running = Tasks::new([Left::new(None, "npm run dev", true)]);
    chat.pick(&other);
    write(&mut chat.app, chat.card, "Carry on there");
    chat.send();
    assert!(!chat.moving());
    assert!(
        chat.note()
            .is_some_and(|note| note.contains("ends a background command")),
        "{:?}",
        chat.note()
    );

    // One it wasn't told of asks again.
    chat.snapshot().left_running = Tasks::new([
        Left::new(None, "npm run dev", true),
        Left::new(None, "npm test", true),
    ]);
    chat.send();
    assert!(!chat.moving());
    assert!(
        chat.note()
            .is_some_and(|note| note.contains("ends 2 background commands"))
    );
    chat.send();
    assert!(chat.moving());
}

/// What the provider itself scheduled ends with its process, and nothing
/// brings it back on another account.
#[test]
fn a_chat_with_something_scheduled_by_its_provider_stays() {
    let mut chat = Healthy::new();
    let (own, other) = (chat.own.clone(), chat.other.clone());
    let at = chat::now_ms().unwrap() + 60 * 60 * 1000;
    chat.snapshot().schedule.wakeup = Some(chat::Wakeup {
        at,
        ..Default::default()
    });
    chat.pick(&other);
    assert_eq!(chat.shown().as_ref(), Some(&own));
    assert!(chat.note().is_some_and(|note| note.contains("scheduled")));

    // cagents takes along what it keeps itself.
    chat.snapshot().capabilities.stops_schedule = true;
    chat.pick(&other);
    assert_eq!(chat.shown().as_ref(), Some(&other));
}

/// The cost is said only while there is one: after its provider forgot the
/// conversation, going on costs the same on any account.
#[test]
fn rereading_is_told_only_while_the_own_account_remembers() {
    let mut chat = Healthy::new();
    let now = chat::now_ms().unwrap();
    let minutes = |count: u64| Some(now - count * 60 * 1000);
    let told = |chat: &Healthy| chat_runtime(&chat.app, chat.card).reread_on_move();
    chat.snapshot().usage.context_tokens = 180_000;
    chat.snapshot().finished_at = minutes(10);
    assert_eq!(told(&chat), Some(180_000));
    chat.snapshot().finished_at = minutes(40);
    assert_eq!(told(&chat), None);
    chat.snapshot().busy = true;
    assert_eq!(told(&chat), Some(180_000));
    chat.snapshot().usage.context_tokens = 9_000;
    assert_eq!(told(&chat), None);
}
