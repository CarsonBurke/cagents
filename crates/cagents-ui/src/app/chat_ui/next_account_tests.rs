use super::super::tests::{
    KNOWN_THREAD, account_commit_reply, answer_start, chat_runtime, chat_runtime_attempt,
    chat_runtime_mut, draft_chat, fixture_handle, flush_session, live_chat, open_session,
    report_codex_quota, retired, write,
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

    /// Has the agent work on a turn that began before anything was picked.
    fn work(&mut self) {
        let snapshot = self.snapshot();
        snapshot.ready = true;
        snapshot.busy = true;
        snapshot.capabilities.queue = true;
    }

    fn queue(&mut self, text: &str) {
        write(&mut self.app, self.card, text);
        let target = self.target();
        drop(
            self.app
                .update(Message::ChatUi(Action::Submit(target, PromptMode::Queue))),
        );
    }

    /// Changes what the agent reports, and has what waits look again.
    fn report(&mut self, change: impl FnOnce(&mut Snapshot)) {
        let runtime = chat_runtime_mut(&mut self.app, self.card);
        let mut snapshot = Snapshot::clone(&runtime.snapshot);
        change(&mut snapshot);
        let handle = runtime.handle().unwrap().clone();
        handle.replace_snapshot_for_test(snapshot.clone());
        runtime.snapshot = Arc::new(snapshot);
        let target = self.target();
        drop(
            self.app
                .update(Message::ChatUi(Action::DispatchQueued(target))),
        );
    }

    fn end_turn(&mut self) {
        self.report(|snapshot| snapshot.busy = false);
    }

    /// Answers the move that was asked for.
    fn answer(&mut self, result: Result<Arc<ClientHandle>, chat::StartFailure>) {
        let switch = chat_runtime_attempt(&self.app, self.card);
        let moved = result.is_ok();
        let task = self.app.update(Message::ChatUi(Action::Ready(
            switch,
            Ready(Arc::new(Mutex::new(Some(result)))),
        )));
        if moved {
            drop(self.app.update(account_commit_reply(task)));
        }
    }

    fn arrive(&mut self) {
        let handle = fixture_handle(&self.app, self.card, Some(KNOWN_THREAD));
        self.answer(Ok(handle));
    }

    fn remove(&mut self, key: u128) {
        self.app.choose_accounts_for_test(|registry| {
            registry.archive_signed_out(uuid::Uuid::from_u128(key));
        });
        drop(self.app.leave_removed_choices());
    }

    fn sends_queue(&self) -> bool {
        chat_runtime(&self.app, self.card).followups_sending()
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
    chat.work();
    chat.pick(&other);
    chat.queue("Then do this");
    let runtime = chat_runtime(&chat.app, chat.card);
    assert!(runtime.commands.is_idle(), "the provider wasn't handed it");
    assert_eq!(runtime.followups.len(), 1);
    assert!(!chat.moving());

    chat.end_turn();
    assert!(chat.moving());
    chat.arrive();
    assert!(chat.sends_queue());
}

/// What is being written, and a command among what waits, have no part in
/// where the messages go.
#[test]
fn a_draft_or_a_queued_command_doesnt_keep_the_queue_on_the_old_account() {
    for queued in ["Then do this", "/triage"] {
        let mut chat = Healthy::new();
        let other = chat.other.clone();
        chat.work();
        chat.snapshot().commands = vec![chat::SlashCommand {
            name: "/triage".into(),
            description: "Sort what is new".into(),
        }];
        chat.pick(&other);
        chat.queue(queued);
        chat.queue("And this");
        write(&mut chat.app, chat.card, "Still writing");
        chat.end_turn();
        assert!(chat.moving(), "{queued}");
        assert!(!chat.sends_queue(), "nothing goes to the old account");
        chat.arrive();
        assert!(chat.sends_queue(), "{queued}");
        let runtime = chat_runtime(&chat.app, chat.card);
        assert_eq!(runtime.composer.text().trim(), "Still writing");
        assert_eq!(chat.shown().as_ref(), Some(&other));
    }
}

/// The chat leaves the account that ran out, so it doesn't wait for that one.
#[test]
fn a_queue_for_another_account_doesnt_wait_for_the_spent_one() {
    let mut chat = Healthy::new();
    let other = chat.other.clone();
    let now = chat::now_ms().unwrap();
    chat.work();
    chat.snapshot().capabilities.queue = false;
    chat.queue("Then do this");
    chat.report(|snapshot| {
        snapshot.busy = false;
        snapshot.finished_at = Some(now);
        snapshot.error = Some("You've hit your usage limit.".into());
    });
    assert!(
        !chat.moving() && !chat.sends_queue(),
        "its own account is out"
    );
    chat.pick(&other);
    assert!(chat.moving());
    chat.arrive();
    assert!(chat.sends_queue());
}

/// Commands left running keep the queue here, not on the old account, until
/// they end or the person goes ahead.
#[test]
fn a_queue_waits_rather_than_end_commands_or_go_on_the_old_account() {
    use crate::agent::background::{Task as Left, Tasks};
    let left = || Tasks::new([Left::new(None, "npm run dev", true)]);
    for goes_ahead in [true, false] {
        let mut chat = Healthy::new();
        let other = chat.other.clone();
        chat.work();
        chat.pick(&other);
        chat.queue("Then do this");
        chat.report(|snapshot| {
            snapshot.busy = false;
            snapshot.left_running = left();
        });
        assert!(!chat.moving() && !chat.sends_queue());
        assert_eq!(chat.shown().as_ref(), Some(&other));
        assert!(
            chat.note()
                .is_some_and(|note| note.contains("ends a background command")),
            "{:?}",
            chat.note()
        );
        chat.report(|_| {});
        assert!(!chat.moving() && !chat.sends_queue());
        if goes_ahead {
            let target = chat.target();
            drop(
                chat.app
                    .update(Message::ChatUi(Action::SendQueuedNow(target))),
            );
        } else {
            chat.report(|snapshot| snapshot.left_running = Tasks::default());
        }
        assert!(chat.moving(), "goes ahead: {goes_ahead}");
        assert_eq!(chat.note(), None);
    }
}

#[test]
fn picking_the_own_account_again_lets_a_held_queue_go_there() {
    use crate::agent::background::{Task as Left, Tasks};
    let mut chat = Healthy::new();
    let (own, other) = (chat.own.clone(), chat.other.clone());
    chat.work();
    chat.pick(&other);
    chat.queue("Then do this");
    chat.report(|snapshot| {
        snapshot.busy = false;
        snapshot.left_running = Tasks::new([Left::new(None, "npm run dev", true)]);
    });
    assert!(!chat.sends_queue());
    chat.pick(&own);
    assert!(chat.sends_queue() && !chat.moving());
    assert_eq!(chat.note(), None);
}

/// Once the picked account is gone the footer shows the old one, and that is
/// where the message goes.
#[test]
fn removing_the_picked_account_leaves_the_chat_where_it_is() {
    let mut chat = Healthy::new();
    let (own, other) = (chat.own.clone(), chat.other.clone());
    chat.app
        .account_ui
        .add_managed_fixture(Provider::Codex, 106);
    chat.pick(&other);
    chat.remove(105);
    assert_eq!(chat.shown().as_ref(), Some(&own));
    assert!(
        chat.note().is_some_and(|note| note.contains("was removed")),
        "{:?}",
        chat.note()
    );
    write(&mut chat.app, chat.card, "Carry on");
    chat.send();
    assert!(!chat.moving());
    assert!(
        chat_runtime(&chat.app, chat.card)
            .commands
            .in_flight()
            .is_some()
    );
}

/// A refused move says only that: nothing is wrong with the chat's own
/// account. What waited stays, and isn't tried again by itself.
#[test]
fn a_refused_move_says_what_was_refused_and_keeps_the_message() {
    const REASON: &str = "The conversation changed and can't move now.";
    let refusal = || {
        Err(chat::StartFailure {
            message: REASON.into(),
            recovery: chat::Recovery::NotAdmitted,
        })
    };
    for queued in [false, true] {
        let mut chat = Healthy::new();
        let other = chat.other.clone();
        if queued {
            chat.work();
            chat.pick(&other);
            chat.queue("Carry on there");
            chat.end_turn();
        } else {
            chat.pick(&other);
            write(&mut chat.app, chat.card, "Carry on there");
            chat.send();
        }
        assert!(chat.moving());
        chat.answer(refusal());
        let label = chat.app.account_label(&other).unwrap();
        assert_eq!(
            chat.note(),
            Some(chat::failure::account_move_refused(&label, REASON).as_str())
        );
        chat.report(|_| {});
        assert!(!chat.moving() && !chat.sends_queue());
        let runtime = chat_runtime(&chat.app, chat.card);
        if queued {
            assert_eq!(runtime.followups.len(), 1);
        } else {
            assert_eq!(runtime.composer.text().trim(), "Carry on there");
        }
        assert_eq!(chat.shown().as_ref(), Some(&other));
    }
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

/// A saved chat whose own account was removed since, opened again.
struct Removed {
    app: Cagents,
    card: CardId,
    source: chat::Session,
    /// The account a new chat would start on, unless there is none.
    system: AccountId,
    _directory: tempfile::TempDir,
}

impl Removed {
    fn new(another: bool) -> Self {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let system = Account::system(Provider::Codex).id();
        app.account_ui.set_cli_for_test(Provider::Codex, another);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        let mut source = chat_runtime(&app, card).session.clone();
        source
            .launch
            .recipe
            .environment
            .insert("CODEX_HOME".into(), "/removed-account".into());
        Hold::Pinned.record(&mut source.launch.recipe);
        app.install_chat_session(card, source.clone());
        // Saved from the start as it is on that account.
        let directory = tempfile::tempdir().unwrap();
        open_session(&mut app, directory.path());
        app.persist();
        flush_session(&app);
        app.chat_forget(card);
        app.cards.insert(card, CardRuntime::Loading);
        drop(app.open_chat(card, source.clone(), chat::Intent::Restore));
        let mut chat = Self {
            app,
            card,
            source,
            system,
            _directory: directory,
        };
        chat.refuse();
        chat
    }

    /// The daemon refuses the start under way, as the account is gone.
    fn refuse(&mut self) {
        let attempt = chat_runtime_attempt(&self.app, self.card);
        answer_start(
            &mut self.app,
            attempt,
            Err(chat::StartFailure {
                message: "This Codex account was removed.".into(),
                recovery: chat::Recovery::Account(None),
            }),
        );
    }

    fn send(&mut self, text: &str) {
        write(&mut self.app, self.card, text);
        let target = chat_runtime(&self.app, self.card).target;
        drop(
            self.app
                .update(Message::ChatUi(Action::Submit(target, PromptMode::Send))),
        );
    }

    fn asks(&self) -> bool {
        self.app.account_recovery_controls(self.card).is_some()
    }
}

/// Nothing is asked about a chat whose account was removed, and nothing looks
/// wrong with it: its next message takes it to another account.
#[test]
fn a_chat_whose_account_was_removed_goes_on_with_its_next_message() {
    let mut chat = Removed::new(true);
    assert!(!chat.asks());
    let runtime = chat_runtime(&chat.app, chat.card);
    assert_eq!(runtime.error, None);
    let next = runtime.next_account.as_ref().expect("somewhere to go");
    assert_eq!(next.account.id(), chat.system);
    assert!(
        !chat.app.chat_account_move_pending(chat.card),
        "it stays as it is until then"
    );

    chat.send("Carry on");
    assert!(chat.app.chat_account_move_pending(chat.card));
    let attempt = chat_runtime_attempt(&chat.app, chat.card);
    let handle = fixture_handle(&chat.app, chat.card, Some(KNOWN_THREAD));
    let moved = handle.session();
    assert_eq!(moved.launch.session_id, chat.source.launch.session_id);
    assert_eq!(
        Hold::recorded(&moved.launch.recipe),
        Some(Hold::Pinned),
        "a chat that someone keeps on one account stays that way"
    );
    let task = chat.app.update(Message::ChatUi(Action::Ready(
        attempt,
        Ready(Arc::new(Mutex::new(Some(Ok(handle))))),
    )));
    drop(chat.app.update(account_commit_reply(task)));
    let runtime = chat_runtime(&chat.app, chat.card);
    assert_eq!(runtime.session, moved);
    let sent = runtime
        .commands
        .in_flight()
        .and_then(|sent| sent.sent.clone())
        .or_else(|| Some(runtime.followups.first()?.text.clone()));
    assert_eq!(sent.as_deref().map(str::trim), Some("Carry on"));
}

/// With nowhere to go by itself, or when going there failed, the person gets
/// the ways on, and the message is still theirs.
#[test]
fn a_chat_that_cannot_go_on_by_itself_offers_the_ways_on() {
    assert!(Removed::new(false).asks(), "there is no other account");

    let mut chat = Removed::new(true);
    chat.send("Carry on");
    let attempt = chat_runtime_attempt(&chat.app, chat.card);
    answer_start(
        &mut chat.app,
        attempt,
        Err(chat::StartFailure::retry("The other account did not start")),
    );
    let retirement = retired(&mut chat.app, chat.card);
    drop(
        chat.app
            .update(Message::ChatUi(Action::Retired(retirement, Ok(())))),
    );
    assert!(chat.asks());
    let runtime = chat_runtime(&chat.app, chat.card);
    let kept = runtime.composer.text().contains("Carry on")
        || runtime
            .followups
            .iter()
            .any(|message| message.text.contains("Carry on"));
    assert!(kept, "the message isn't lost");
}

/// A chat that rests stays open while its account is removed, and so does a
/// draft, so neither is in the way. One that works would lose its turn.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "a running Codex is in the way there even while it rests"
)]
fn only_a_chat_that_works_is_in_the_way_of_a_removal() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let removed = app.account_ui.add_managed_fixture(Provider::Codex, 105);
    let account = app.known_account(&removed).unwrap();
    let card = live_chat(&mut app, Some(KNOWN_THREAD));
    let mut session = chat_runtime(&app, card).session.clone();
    bind_chat_account(&mut session.launch.recipe, &account).unwrap();
    app.install_chat_session(card, session);
    let draft = draft_chat(&mut app);
    let target = chat_runtime(&app, draft).target;
    drop(
        app.select_chat_draft_account(target, &account, false)
            .unwrap(),
    );

    let on_it = app.cards_on_account(&removed);
    assert!(on_it.contains(&card) && on_it.contains(&draft), "{on_it:?}");
    assert_eq!(app.cards_in_the_way(&removed), []);

    let handle = chat_runtime(&app, card).handle().unwrap().clone();
    handle.replace_snapshot_for_test(Snapshot {
        ready: true,
        busy: true,
        ..(*handle.snapshot()).clone()
    });
    assert_eq!(app.cards_in_the_way(&removed), [card]);
}

/// A draft shows the account it would start on, so it leaves one that was
/// removed right away.
#[test]
fn a_draft_leaves_an_account_that_was_removed() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let system = Account::system(Provider::Codex).id();
    app.account_ui.set_cli_for_test(Provider::Codex, true);
    let gone = Account::managed(
        Provider::Codex,
        uuid::Uuid::from_u128(7),
        "/removed-account".into(),
    );
    let card = draft_chat(&mut app);
    let target = chat_runtime(&app, card).target;
    drop(app.select_chat_draft_account(target, &gone, false).unwrap());

    drop(app.leave_removed_accounts(vec![(target, gone.id())]));
    let launch = &chat_runtime(&app, card).session.launch;
    assert_eq!(
        app.chat_account(launch.provider, &launch.recipe),
        Some(system)
    );
    assert_eq!(Hold::recorded(&launch.recipe), Some(Hold::Preferred));
}
