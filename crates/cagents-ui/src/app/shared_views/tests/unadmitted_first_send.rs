//! A chat's first Send in a channel whose shared view is not admitted yet
//! waits for that view, and the reconcile that admits it starts it (#2697).
use super::*;
use crate::app::chat_ui::{Action, Target};
use crate::app::workspace_model_sync::ModelUpdate;

struct Window {
    app: Cagents,
    scope: Scope,
    card: CardId,
    target: Target,
    rx: TestModelRequests,
    _storage: tempfile::TempDir,
}

/// An unpublished default chat in an admitted channel, with a session writer
/// so its first Send can be checkpointed.
fn window() -> Window {
    let (mut app, channel, card, target, rx) = unpublished_default_chat();
    let storage = tempfile::tempdir().unwrap();
    let (writer, _) = crate::session::SessionRuntime::open(
        storage.path().join("state.sqlite3"),
        crate::model::BootId::new("unadmitted-first-send"),
    )
    .unwrap();
    app.session = Some(writer);
    Window {
        app,
        scope: Scope::Channel(channel),
        card,
        target,
        rx,
        _storage: storage,
    }
}

/// A composed chat in a channel whose seed is in flight.
fn seeding_channel() -> Window {
    let mut window = window();
    let scope = window.scope.clone();
    window.app.workspace_model.views.clear();
    window.app.shared_views.initialized.remove(&scope);
    window.app.shared_views.baseline.remove(&scope);
    drop(window.app.reconcile_shared_views());
    assert!(window.app.shared_views.seeding.contains(&scope));
    compose_default_chat(&mut window.app, window.target);
    drop(window.app.reconcile_shared_views());
    drain(&window.rx);
    window
}

/// A composed chat in a window whose daemon has yet to answer whether it has
/// a shared registry at all.
fn connecting_window() -> Window {
    let mut window = window();
    window.app.workspace_model.identity = crate::workspace_model::NO_REGISTRY;
    window.app.workspace_model.views.clear();
    compose_default_chat(&mut window.app, window.target);
    drop(window.app.reconcile_shared_views());
    drain(&window.rx);
    window
}

fn drain(rx: &TestModelRequests) {
    while rx.try_recv().is_ok() {}
}

fn inserts(rx: &TestModelRequests, card: CardId) -> usize {
    std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|edit| {
            matches!(edit, ModelEdit::ChangeView { change: Change::Insert { pane, .. }, .. } if pane.id == card)
        })
        .count()
}

/// Runs `save`, a first Send's checkpoint, and hands its receipt back,
/// returning the provider work the receipt queued (dropped unpolled).
fn complete(window: &mut Window, save: Task<Message>) -> Task<Message> {
    assert!(save.units() > 0, "the first Send saves its draft first");
    let completion = first_start_save_completion(save);
    window.app.handle_chat_ui(completion)
}

fn send(window: &mut Window) -> Task<Message> {
    let save = window
        .app
        .handle_chat_ui(Action::Submit(window.target, crate::chat::PromptMode::Send));
    complete(window, save)
}

/// The message waits on the transcript: nothing asked the daemon to start,
/// the draft's source is fixed, and the composer is clear.
fn assert_held(window: &Window, start: Task<Message>) {
    assert_eq!(
        start.units(),
        0,
        "a provider must not start for a pane its channel has not recorded"
    );
    assert!(window.app.first_send_held(window.card));
    assert!(window.app.chat_start_pending(window.card));
    assert!(window.app.chat_start_attempt(window.card).is_none());
    assert_eq!(
        window.app.chat_composer_text(window.card).as_deref(),
        Some("")
    );
    // Its draft is fixed until it goes, as in any first start, so the box
    // takes no typing that would be dropped; a send says what it waits on.
    assert!(window.app.chat_composer_read_only(window.card));
    let waits = match window.scope {
        Scope::Channel(_) => "channel",
        Scope::Worktree { .. } => "project",
    };
    assert_eq!(
        window.app.chat_send_refusal(window.target),
        Some((
            crate::app::chat_ui::SendRefusal::FirstMessagePending,
            format!(
                "Your first message is waiting for this {waits} to load. Send this one after it."
            )
        ))
    );
}

/// The reconcile that admitted the scope started exactly one attempt, and no
/// later pass starts another.
fn assert_started_once(window: &mut Window) {
    let attempt = window
        .app
        .chat_start_attempt(window.card)
        .expect("the admitting reconcile starts the held message");
    assert!(!window.app.first_send_held(window.card));
    for _ in 0..2 {
        drop(window.app.reconcile_shared_views());
        assert_eq!(window.app.chat_start_attempt(window.card), Some(attempt));
    }
}

/// The registry's receipt for the scope's in-flight seed.
fn seed_applied(window: &mut Window, panes: Vec<Pane>, retired: Vec<CardId>) {
    let scope = window.scope.clone();
    let before = window.app.workspace_model.clone();
    let mut model = before.clone();
    let mut view = View::empty(scope.clone());
    view.panes = panes;
    view.retired.extend(retired);
    model.views.retain(|view| view.scope != scope);
    model.views.push(view);
    advance_views(&mut model, std::slice::from_ref(&scope));
    let request = seed_request(
        &window.app,
        &scope,
        window.app.shared_views.seed_attempts[&scope],
    );
    let receipt = seeded_view(request, &before, &model);
    drop(window.app.apply_workspace_model_update(receipt));
}

#[test]
fn first_send_in_a_seeding_channel_waits_and_starts_once_the_seed_is_admitted() {
    let mut window = seeding_channel();
    let start = send(&mut window);
    assert_held(&window, start);
    assert_eq!(inserts(&window.rx, window.card), 0);
    drop(window.app.reconcile_shared_views());
    assert!(window.app.first_send_held(window.card));
    assert_eq!(inserts(&window.rx, window.card), 0);

    seed_applied(&mut window, Vec::new(), Vec::new());
    // Published by Insert, not migrated by the seed, before its start.
    assert_eq!(inserts(&window.rx, window.card), 1);
    assert_started_once(&mut window);
    assert_eq!(inserts(&window.rx, window.card), 0);
}

#[test]
fn first_send_in_a_blocked_channel_waits_until_the_block_clears() {
    let mut window = window();
    compose_default_chat(&mut window.app, window.target);
    // A terminal here whose canonical pane is listed by a view this window
    // cannot project holds this channel back until that view goes. The
    // previous pass already found it held back.
    window.app.shared_views.blocked.insert(window.scope.clone());
    let session = fresh_terminal_session(LaunchRecipe::shell(PathBuf::from("/repo")).unwrap());
    drop(window.app.insert_terminal_card(session, None));
    let alias = window.app.workspace.focused().unwrap();
    assert_ne!(alias, window.card);
    let mut canonical = Pane::from_card(window.app.card_state(alias).unwrap(), None).unwrap();
    canonical.id = CardId::new();
    let mut elsewhere = View::empty(ChannelId::new());
    elsewhere.panes.push(canonical);
    window.app.workspace_model.views.push(elsewhere);
    drop(window.app.reconcile_shared_views());
    assert!(window.app.shared_views.blocked.contains(&window.scope));
    assert_eq!(inserts(&window.rx, window.card), 0);

    let start = send(&mut window);
    assert_held(&window, start);
    drop(window.app.reconcile_shared_views());
    assert!(window.app.first_send_held(window.card));
    assert_eq!(inserts(&window.rx, window.card), 0);

    window
        .app
        .workspace_model
        .views
        .retain(|view| view.scope == window.scope);
    drop(window.app.reconcile_shared_views());
    assert!(!window.app.shared_views.blocked.contains(&window.scope));
    // Published, not kept as a local-only pane its provider could start in.
    assert!(!window.app.durable.local_only_cards.contains(&window.card));
    assert_eq!(inserts(&window.rx, window.card), 1);
    assert_started_once(&mut window);
}

#[test]
fn a_refused_channel_returns_the_message_and_retry_sends_it_once_admitted() {
    let mut window = seeding_channel();
    let start = send(&mut window);
    assert_held(&window, start);

    let scope = window.scope.clone();
    drop(
        window
            .app
            .apply_workspace_model_update(ModelUpdate::SeedRefused {
                scope: scope.clone(),
                attempt: window.app.shared_views.seed_attempts[&scope],
                error: "The registry could not store these panes".into(),
            }),
    );
    assert!(!window.app.first_send_held(window.card));
    assert!(!window.app.chat_start_pending(window.card));
    assert_eq!(
        window.app.chat_composer_text(window.card).as_deref(),
        Some("first message")
    );
    assert!(!window.app.chat_composer_read_only(window.card));
    let error = window.app.chat_error(window.card).unwrap();
    assert!(error.starts_with("This channel couldn't load"), "{error}");
    assert!(!error.contains("published"), "{error}");

    // A Send while the channel is still refused says so at once.
    let start = send(&mut window);
    assert_eq!(start.units(), 0);
    assert!(!window.app.first_send_held(window.card));
    assert!(window.app.chat_error(window.card).is_some());

    drain(&window.rx);
    let save = window
        .app
        .handle_chat_ui(Action::RetryRefusedView(window.target));
    assert!(window.app.shared_views.seeding.contains(&scope));
    let start = complete(&mut window, save);
    assert_held(&window, start);
    assert!(window.app.chat_error(window.card).is_none());

    let pane = Pane::from_card(window.app.card_state(window.card).unwrap(), None).unwrap();
    seed_applied(&mut window, vec![pane], Vec::new());
    assert_started_once(&mut window);
}

#[test]
fn a_refused_saved_checkout_returns_the_first_message_to_the_composer() {
    let mut window = window();
    let scope = window.scope.clone();
    let Scope::Channel(channel) = scope else {
        unreachable!("the window's scope is its channel");
    };
    let attempt = uuid::Uuid::new_v4();
    window.app.workspace_model.views.clear();
    window.app.shared_views.initialized.remove(&scope);
    window.app.shared_views.baseline.remove(&scope);
    window.app.shared_views.awaiting_saved_checkouts.insert(
        scope,
        SavedCheckoutWait::Publication {
            attempt,
            retry: false,
        },
    );
    compose_default_chat(&mut window.app, window.target);
    drop(window.app.reconcile_shared_views());
    let start = send(&mut window);
    assert_held(&window, start);

    drop(
        window
            .app
            .apply_workspace_model_update(ModelUpdate::SavedCheckoutRefused {
                channel,
                attempt,
                refusal: CheckoutRefusal::Failed {
                    error: "The saved checkout belongs to another repository".into(),
                    present: false,
                },
            }),
    );

    let assert_returned_to_composer = |window: &Window| {
        assert!(!window.app.first_send_held(window.card));
        assert!(!window.app.chat_start_pending(window.card));
        assert!(window.app.chat_start_attempt(window.card).is_none());
        assert_eq!(
            window.app.chat_composer_text(window.card).as_deref(),
            Some("first message")
        );
        assert_eq!(
            window.app.chat_error(window.card),
            Some("Not sent: this channel isn't shared yet. The notice above says why.")
        );
    };
    assert_returned_to_composer(&window);
    // Send while the refusal is already known follows the same path.
    assert_eq!(send(&mut window).units(), 0);
    assert_returned_to_composer(&window);
}

#[test]
fn a_pane_retired_elsewhere_while_it_waits_starts_nothing_and_keeps_the_message() {
    let mut window = seeding_channel();
    let start = send(&mut window);
    assert_held(&window, start);

    let card = window.card;
    seed_applied(&mut window, Vec::new(), vec![card]);
    assert!(window.app.chat_start_attempt(window.card).is_none());
    assert!(!window.app.first_send_held(window.card));
    // Returned to its composer, whether as a refused start or as a pane
    // closed elsewhere that keeps its unsent message.
    assert_eq!(
        window.app.chat_composer_text(window.card).as_deref(),
        Some("first message")
    );
}

#[test]
fn taking_a_held_message_back_cancels_its_start() {
    let mut window = seeding_channel();
    let start = send(&mut window);
    assert_held(&window, start);
    drop(
        window
            .app
            .handle_chat_ui(Action::CancelQueued(window.target)),
    );
    assert!(!window.app.first_send_held(window.card));
    assert_eq!(
        window.app.chat_composer_text(window.card).as_deref(),
        Some("first message")
    );
    seed_applied(&mut window, Vec::new(), Vec::new());
    assert!(window.app.chat_start_attempt(window.card).is_none());
}

#[test]
fn deleting_a_channel_whose_first_message_waits_deletes_it_and_starts_nothing() {
    let mut window = seeding_channel();
    let start = send(&mut window);
    assert_held(&window, start);
    let Scope::Channel(channel) = window.scope.clone() else {
        unreachable!("the window's scope is its channel")
    };
    // A held message has started nothing, so deleting its channel goes on to
    // close the channel's chat, as for any draft, rather than waiting for a
    // start that only the channel's admission could release.
    drop(window.app.delete_channel(channel));
    assert!(
        window.app.channel_ui.closing_sessions(channel),
        "deleting the channel does not wait on the held message"
    );
    // Until its chat closes with it, a channel being deleted admits nothing.
    seed_applied(&mut window, Vec::new(), Vec::new());
    assert!(window.app.chat_start_attempt(window.card).is_none());
}

#[test]
fn a_first_message_returned_during_an_outage_stays_unsent_after_reconnecting() {
    let mut window = connecting_window();
    let start = send(&mut window);
    assert_held(&window, start);
    drop(
        window
            .app
            .apply_workspace_model_update(test_server::unavailable_registry()),
    );
    assert!(!window.app.first_send_held(window.card));
    assert!(window.app.chat_start_attempt(window.card).is_none());

    let mut model = window.app.workspace_model.clone();
    model.identity = uuid::Uuid::new_v4();
    model.sequence += 1;
    drop(
        window
            .app
            .apply_workspace_model_update(test_server::connected(model)),
    );
    assert!(!window.app.shared_views.registry_unavailable);
    assert!(window.app.chat_start_attempt(window.card).is_none());
    assert_eq!(
        window.app.chat_composer_text(window.card).as_deref(),
        Some("first message")
    );
}

#[test]
fn a_first_message_sent_while_connecting_waits_for_the_registry_it_joins() {
    let mut window = connecting_window();
    let start = send(&mut window);
    assert_held(&window, start);
    let mut model = window.app.workspace_model.clone();
    model.identity = uuid::Uuid::new_v4();
    model.sequence += 1;
    drop(
        window
            .app
            .apply_workspace_model_update(test_server::connected(model)),
    );
    // Joining seeds the channel, chat and all, in that registry; the message
    // waits for the seed's receipt rather than starting before the registry
    // has the pane.
    assert!(window.app.shared_views.seeding.contains(&window.scope));
    assert!(window.app.first_send_held(window.card));
    assert!(window.app.chat_start_attempt(window.card).is_none());
    let seeded = std::iter::from_fn(|| window.rx.try_recv().ok())
        .find_map(|edit| match edit {
            ModelEdit::SeedView { scope, panes, .. } if scope == window.scope => Some(panes),
            _ => None,
        })
        .expect("joining seeds the channel");
    assert!(seeded.iter().any(|pane| pane.id == window.card));

    seed_applied(&mut window, seeded, Vec::new());
    assert_started_once(&mut window);
}

#[test]
fn retry_loads_its_own_channel_while_another_channel_still_retries() {
    let mut window = seeding_channel();
    let start = send(&mut window);
    assert_held(&window, start);
    let scope = window.scope.clone();
    drop(
        window
            .app
            .apply_workspace_model_update(ModelUpdate::SeedRefused {
                scope: scope.clone(),
                attempt: window.app.shared_views.seed_attempts[&scope],
                error: "The registry could not store these panes".into(),
            }),
    );
    assert!(window.app.chat_error(window.card).is_some());
    // Another channel's retry still awaits its receipt, which keeps the
    // notice's Retry for every refused channel unavailable meanwhile.
    let other = Scope::Channel(ChannelId::new());
    window.app.shared_views.seed_failures.insert(
        other.clone(),
        "The registry could not store these panes".into(),
    );
    window.app.shared_views.seeding.insert(other);
    assert!(!window.app.can_retry_view_seeds());

    drain(&window.rx);
    let save = window
        .app
        .handle_chat_ui(Action::RetryRefusedView(window.target));
    assert!(window.app.shared_views.seeding.contains(&scope));
    let start = complete(&mut window, save);
    assert_held(&window, start);
    let pane = Pane::from_card(window.app.card_state(window.card).unwrap(), None).unwrap();
    seed_applied(&mut window, vec![pane], Vec::new());
    assert_started_once(&mut window);
}

#[test]
fn a_held_message_waits_out_the_removal_of_its_worktree() {
    let mut window = seeding_channel();
    let start = send(&mut window);
    assert_held(&window, start);
    let deleting = window.app.project_ui.begin_deleting(PathBuf::from("/repo"));
    assert!(window.app.deleting_card_reason(window.card).is_some());
    // The channel loads while the chat's worktree is being deleted: nothing
    // starts in a directory being emptied.
    seed_applied(&mut window, Vec::new(), Vec::new());
    assert!(window.app.first_send_held(window.card));
    assert!(window.app.chat_start_attempt(window.card).is_none());

    // The deletion fails, so the worktree stays and the message starts,
    // without waiting for an unrelated change to the shared workspace.
    let capture = window.app.capture_worktree_removal(&deleting);
    drop(window.app.update(Message::ProjectUi(
        crate::app::project_ui::Action::Deleted {
            target: deleting,
            capture: Box::new(capture),
            result: Err(crate::app::worktree_deletion::Failure::retry(
                "the worktree has changes",
            )),
        },
    )));
    assert!(window.app.deleting_card_reason(window.card).is_none());
    assert_started_once(&mut window);
}

#[test]
fn a_refusal_settled_by_the_workspace_notice_takes_its_retry_off_the_pane() {
    let mut window = seeding_channel();
    let start = send(&mut window);
    assert_held(&window, start);
    let scope = window.scope.clone();
    drop(
        window
            .app
            .apply_workspace_model_update(ModelUpdate::SeedRefused {
                scope: scope.clone(),
                attempt: window.app.shared_views.seed_attempts[&scope],
                error: "The registry could not store these panes".into(),
            }),
    );
    assert!(window.app.chat_error(window.card).is_some());

    // The workspace notice's Retry loads every refused channel.
    window.app.retry_view_seeds();
    assert!(window.app.shared_views.seeding.contains(&scope));
    assert!(
        window.app.chat_error(window.card).is_some(),
        "the refusal stands until the new seed's receipt"
    );
    let pane = Pane::from_card(window.app.card_state(window.card).unwrap(), None).unwrap();
    seed_applied(&mut window, vec![pane], Vec::new());
    assert!(window.app.chat_error(window.card).is_none());
    assert_eq!(
        window.app.chat_composer_text(window.card).as_deref(),
        Some("first message"),
        "the message waits in the composer for the user to send"
    );
    // No Retry is left to press.
    let retry = window
        .app
        .handle_chat_ui(Action::RetryRefusedView(window.target));
    assert_eq!(retry.units(), 0);
    assert!(window.app.chat_start_attempt(window.card).is_none());
}

#[test]
fn a_held_message_follows_the_conversation_another_window_started() {
    let mut window = seeding_channel();
    let start = send(&mut window);
    assert_held(&window, start);

    // Another window, whose registry had the channel, sent its own first
    // message from the same shared draft: its own new conversation.
    let mut pane = Pane::from_card(window.app.card_state(window.card).unwrap(), None).unwrap();
    let CardKind::Chat(session) = &mut pane.kind else {
        unreachable!("the pane is a chat")
    };
    session.id = TerminalId::new();
    session.launch.session_id = Some("peer-conversation".into());
    assert!(!session.is_unstarted());
    let accepted = session.clone();
    seed_applied(&mut window, vec![pane], Vec::new());

    assert!(!window.app.first_send_held(window.card));
    assert!(
        window.app.chat_start_matches(window.card, &accepted),
        "the window connects to the running conversation, starting none"
    );
    assert_eq!(
        window.app.held_chat_draft(window.card),
        Some("first message"),
        "the message waits in that conversation's composer"
    );
    // No later pass starts the held message after all.
    drop(window.app.reconcile_shared_views());
    assert!(window.app.chat_start_matches(window.card, &accepted));
}

#[test]
fn a_held_message_never_starts_outside_the_channel_it_was_sent_in() {
    let mut window = seeding_channel();
    let start = send(&mut window);
    assert_held(&window, start);
    // While the message waits, its pane comes to be listed by another
    // channel, one already loaded.
    let Scope::Channel(channel) = window.scope.clone() else {
        unreachable!("the window's scope is its channel")
    };
    let other = ChannelId::new();
    let durable = Arc::make_mut(&mut window.app.durable);
    let mut moved = durable
        .channels
        .iter()
        .find(|candidate| candidate.id == channel)
        .unwrap()
        .clone();
    for candidate in &mut durable.channels {
        candidate.cards.retain(|card| *card != window.card);
    }
    moved.id = other;
    moved.cards = vec![window.card];
    durable.channels.push(moved);
    window.app.workspace_model.views.push(View::empty(other));
    window
        .app
        .shared_views
        .initialized
        .insert(Scope::Channel(other));
    drop(window.app.reconcile_shared_views());

    assert!(!window.app.first_send_held(window.card));
    // The pane is that channel's draft now; its message is not sent there
    // unasked.
    assert!(window.app.chat_start_attempt(window.card).is_none());
    assert_eq!(
        window.app.chat_composer_text(window.card).as_deref(),
        Some("first message")
    );
}

/// A message the registry refused for a channel still seeding.
fn refused_channel() -> Window {
    let mut window = seeding_channel();
    let start = send(&mut window);
    assert_held(&window, start);
    let scope = window.scope.clone();
    drop(
        window
            .app
            .apply_workspace_model_update(ModelUpdate::SeedRefused {
                scope: scope.clone(),
                attempt: window.app.shared_views.seed_attempts[&scope],
                error: "The registry could not store these panes".into(),
            }),
    );
    assert!(window.app.chat_error(window.card).is_some());
    window
}

#[test]
fn a_refused_pane_moved_to_another_channel_loses_the_refusal() {
    let mut window = refused_channel();
    let Scope::Channel(channel) = window.scope.clone() else {
        unreachable!("the window's scope is its channel")
    };
    let other = ChannelId::new();
    let durable = Arc::make_mut(&mut window.app.durable);
    let mut moved = durable
        .channels
        .iter()
        .find(|candidate| candidate.id == channel)
        .unwrap()
        .clone();
    for candidate in &mut durable.channels {
        candidate.cards.retain(|card| *card != window.card);
    }
    moved.id = other;
    moved.cards = vec![window.card];
    durable.channels.push(moved);
    window.app.workspace_model.views.push(View::empty(other));
    window
        .app
        .shared_views
        .initialized
        .insert(Scope::Channel(other));
    drop(window.app.reconcile_shared_views());

    assert!(window.app.chat_error(window.card).is_none());
    assert_eq!(
        window.app.chat_composer_text(window.card).as_deref(),
        Some("first message")
    );
    // No Retry is left: pressing it does nothing, neither offering the
    // channel the pane left nor sending the message.
    let retry = window
        .app
        .handle_chat_ui(Action::RetryRefusedView(window.target));
    assert_eq!(retry.units(), 0);
    assert!(!window.app.shared_views.seeding.contains(&window.scope));
    assert!(!window.app.first_send_held(window.card));
    assert_eq!(
        window.app.chat_composer_text(window.card).as_deref(),
        Some("first message")
    );
}

#[test]
fn retry_while_its_worktree_is_removed_keeps_the_refusal() {
    let mut window = refused_channel();
    let refusal = window.app.chat_error(window.card).unwrap().to_owned();
    window.app.project_ui.begin_deleting(PathBuf::from("/repo"));
    let retry = window
        .app
        .handle_chat_ui(Action::RetryRefusedView(window.target));
    assert_eq!(retry.units(), 0);
    assert!(!window.app.shared_views.seeding.contains(&window.scope));
    assert_eq!(window.app.chat_error(window.card), Some(refusal.as_str()));
    assert_eq!(
        window.app.chat_composer_text(window.card).as_deref(),
        Some("first message")
    );
}

const TAKE_BACK: &str = "Take the message back to edit it";

/// `window`'s chat waiting in a channel that shares a terminal with
/// `elsewhere`, whose view can't show here yet.
fn held_behind(mut window: Window, elsewhere: ChannelId) -> Window {
    compose_default_chat(&mut window.app, window.target);
    // The previous pass already found the channel held back.
    window.app.shared_views.blocked.insert(window.scope.clone());
    let mut view = View::empty(elsewhere);
    view.panes.push(replaced_terminal(&mut window).1);
    window.app.workspace_model.views.push(view);
    drop(window.app.reconcile_shared_views());
    assert!(window.app.shared_views.blocked.contains(&window.scope));
    let start = send(&mut window);
    assert_held(&window, start);
    window
}

/// Opens a terminal in the window's channel, and returns it with the shared
/// pane that is to take its place.
fn replaced_terminal(window: &mut Window) -> (CardId, Pane) {
    let session = fresh_terminal_session(LaunchRecipe::shell(PathBuf::from("/repo")).unwrap());
    drop(window.app.insert_terminal_card(session, None));
    let alias = window.app.workspace.focused().unwrap();
    assert_ne!(alias, window.card);
    let mut canonical = Pane::from_card(window.app.card_state(alias).unwrap(), None).unwrap();
    canonical.id = CardId::new();
    (alias, canonical)
}

fn wait_long(window: &mut Window) {
    window.app.age_first_send_hold(window.card);
    window.app.explain_first_send_holds();
}

/// Shows the chat: one out of sight draws no transcript.
fn show(window: &mut Window) {
    window
        .app
        .cards
        .get_mut(&window.card)
        .expect("the chat is open")
        .set_visible(true)
        .expect("the chat can be shown");
}

fn assert_says(window: &mut Window, line: &str) {
    show(window);
    let said = chat_ui::test_support::texts(
        &mut window.app.chat_view(window.card),
        iced::Size::new(900.0, 800.0),
    );
    assert!(said.iter().any(|text| text == line), "{line}: {said:?}");
}

/// Presses the button labelled `label` in the chat drawn `width` wide, and
/// returns what that published. None when there is no such button in view.
fn press(window: &mut Window, label: &str, width: f32) -> Option<Vec<Message>> {
    use chat_ui::test_support::{button_bounds, centre, click, laid_out};
    use iced::{advanced::Layout, mouse::Cursor};

    show(window);
    let renderer = crate::app::tests::headless_renderer();
    let viewport = iced::Rectangle::with_size(iced::Size::new(width, 800.0));
    let mut view = window.app.chat_view(window.card);
    let (mut tree, node) = laid_out(&mut view, &renderer, viewport.size());
    let accessible = view
        .as_widget()
        .a11y_nodes(Layout::new(&node), &tree, Cursor::Unavailable);
    let bounds = button_bounds(&accessible, label)?;
    assert!(bounds.x0 >= 0.0 && bounds.x1 <= f64::from(width), "{label}");
    let mut messages = Vec::new();
    click(
        &mut view,
        &mut tree,
        Layout::new(&node),
        &renderer,
        Cursor::Available(centre(bounds)),
        &viewport,
        &mut messages,
    );
    Some(messages)
}

#[test]
fn a_channel_that_stays_blocked_says_why_and_keeps_take_back() {
    let mut window = held_behind(window(), ChannelId::new());
    window.app.explain_first_send_holds();
    assert_says(&mut window, "Waiting for this channel to load…");

    wait_long(&mut window);
    assert_says(
        &mut window,
        "This channel shares a pane with another channel, which isn't open in this window.",
    );
    for width in [900.0, 360.0] {
        assert!(press(&mut window, "Copy queued message", width).is_some());
        assert!(press(&mut window, "Show", width).is_none());
        assert!(press(&mut window, "Retry", width).is_none());
        let pressed = press(&mut window, TAKE_BACK, width).expect("the message can be taken back");
        assert!(pressed.iter().any(|message| matches!(
            message,
            Message::ChatUi(Action::CancelQueued(target)) if *target == window.target
        )));
    }
    drop(
        window
            .app
            .handle_chat_ui(Action::CancelQueued(window.target)),
    );
    assert_eq!(
        window.app.chat_composer_text(window.card).as_deref(),
        Some("first message")
    );
}

/// What keeps a channel from loading that is no pane's or view's doing.
#[test]
fn a_line_says_that_the_disk_is_full_or_the_project_is_not_loaded() {
    let mut window = seeding_channel();
    let start = send(&mut window);
    assert_held(&window, start);
    let update = |window: &mut Window, full| {
        drop(
            window
                .app
                .apply_workspace_model_update(ModelUpdate::DiskFull(full)),
        );
        window.app.explain_first_send_holds();
    };
    update(&mut window, true);
    assert_says(&mut window, "Waiting for this channel to load…");
    wait_long(&mut window);
    assert_says(
        &mut window,
        "The disk is full. This sends once there is space.",
    );
    assert!(press(&mut window, TAKE_BACK, 360.0).is_some());
    // Once there is, the line no longer says so.
    update(&mut window, false);
    assert_says(
        &mut window,
        "This channel is taking a while to load. This sends once it does.",
    );

    // A saved worktree's channel is published before its view is seeded.
    let scope = window.scope.clone();
    window.app.shared_views.pending.clear();
    assert!(!window.app.shared_views.is_seeding(&scope));
    let publication = SavedCheckoutWait::Publication {
        attempt: uuid::Uuid::new_v4(),
        retry: false,
    };
    let waits = &mut window.app.shared_views.awaiting_saved_checkouts;
    waits.insert(scope.clone(), publication);
    update(&mut window, true);
    assert_says(
        &mut window,
        "The disk is full. This sends once there is space.",
    );
    update(&mut window, false);
    assert_says(
        &mut window,
        "This channel is taking a while to load. This sends once it does.",
    );

    let waits = &mut window.app.shared_views.awaiting_saved_checkouts;
    waits.insert(scope, SavedCheckoutWait::Project);
    window.app.explain_first_send_holds();
    assert_says(
        &mut window,
        "This channel's project hasn't loaded yet. This sends once it does.",
    );

    window
        .app
        .set_workspace_reopening(Some(WorkspaceReopening::Unverified));
    window.app.explain_first_send_holds();
    assert_says(
        &mut window,
        "Your projects are still loading. This sends once they have.",
    );
    assert!(window.app.first_send_held(window.card));
}

/// Puts `canonical`, with text of its own kept here, in the window's channel
/// to take `alias`'s place, and has the window's chat wait behind the two.
fn hold_behind_pane(window: &mut Window, alias: CardId, canonical: Pane) {
    let (scope, shared) = (window.scope.clone(), canonical.id);
    chat_ui::leave_unsent_for_test(&mut window.app, shared, "written there");
    window.app.shared_views.pending.clear();
    window
        .app
        .workspace_model
        .views
        .iter_mut()
        .find(|view| view.scope == scope)
        .unwrap()
        .panes
        .push(canonical);
    drop(window.app.reconcile_shared_views());
    assert_eq!(
        window.app.shared_views.blockers.get(&scope),
        Some(&ScopeBlocker::Pane {
            alias,
            shared,
            taken: false
        })
    );
    let start = send(window);
    assert_held(window, start);
}

/// A window whose chat waits behind another chat there, which has unsent text
/// and is to give way to a shared pane. Returns that other chat too.
fn held_behind_chat() -> (Window, CardId) {
    let mut window = window();
    compose_default_chat(&mut window.app, window.target);
    window.app.shared_views.blocked.insert(window.scope.clone());
    drop(
        window
            .app
            .new_native_chat(crate::agent::Provider::Claude, Some(PathBuf::from("/repo"))),
    );
    let alias = window.app.workspace.focused().unwrap();
    assert_ne!(alias, window.card);
    chat_ui::tests::write(&mut window.app, alias, "written here");
    let mut canonical = Pane::from_card(window.app.card_state(alias).unwrap(), None).unwrap();
    canonical.id = CardId::new();
    hold_behind_pane(&mut window, alias, canonical);
    (window, alias)
}

#[test]
fn a_line_held_by_a_pane_with_unsent_text_shows_that_pane() {
    let (mut window, alias) = held_behind_chat();
    wait_long(&mut window);
    let name = window.app.alias_name(alias);
    assert_says(
        &mut window,
        &format!(
            "{name} has something unsent or unfinished and is holding this channel back. Finish or discard it there."
        ),
    );
    for width in [900.0, 360.0] {
        assert!(press(&mut window, TAKE_BACK, width).is_some());
        let pressed = press(&mut window, "Show", width).expect("the line leads to the pane");
        assert!(pressed.iter().any(|message| matches!(
            message,
            Message::Palette(crate::app::palette_ui::Action::FocusPane(pane)) if *pane == alias
        )));
    }
}

#[test]
fn a_line_whose_pane_was_emptied_stops_blaming_it_and_the_channel_opens() {
    use iced::widget::text_editor::{Action as Editing, Edit};

    let (mut window, alias) = held_behind_chat();
    wait_long(&mut window);
    let target = chat_ui::tests::chat_runtime_mut(&mut window.app, alias).target;
    for edit in [Editing::SelectAll, Editing::Edit(Edit::Backspace)] {
        drop(
            window
                .app
                .update(Message::ChatUi(Action::Composer(target, edit))),
        );
    }
    // No pass has looked again yet, and the line already lets the pane be.
    assert!(window.app.shared_views.blocked.contains(&window.scope));
    assert_says(&mut window, "Waiting for this channel to load…");
    assert!(press(&mut window, "Show", 900.0).is_none());
    let now = std::time::Instant::now();
    assert!(
        window
            .app
            .refresh_deadline(now)
            .is_some_and(|wake| wake <= now + std::time::Duration::from_secs(1)),
        "the channel is looked at again soon"
    );

    drop(
        window
            .app
            .update(Message::RefreshUi(crate::app::refresh_ui::Action::Tick)),
    );
    assert!(!window.app.shared_views.blocked.contains(&window.scope));
    assert!(
        !window
            .app
            .card_state(alias)
            .is_some_and(|card| card.existence.is_open())
    );
}

/// A terminal's own unsent text goes with it to the shared pane, so it is
/// never what holds the channel back.
#[test]
fn a_terminal_is_not_blamed_for_text_kept_for_the_pane_replacing_it() {
    let mut window = window();
    compose_default_chat(&mut window.app, window.target);
    window.app.shared_views.blocked.insert(window.scope.clone());
    let (alias, canonical) = replaced_terminal(&mut window);
    chat_ui::leave_unsent_for_test(&mut window.app, alias, "written here");
    hold_behind_pane(&mut window, alias, canonical);

    wait_long(&mut window);
    let name = window.app.alias_name(alias);
    assert_says(
        &mut window,
        &format!("{name} has a newer copy with unsent work, which is holding this channel back."),
    );
    // The copy isn't open here, so there is nothing to show.
    assert!(press(&mut window, "Show", 900.0).is_none());
}

#[test]
fn a_line_names_a_channel_only_other_windows_have() {
    let mut window = window();
    let elsewhere = ChannelId::new();
    let mut channel = window.app.workspace_model.channels[0].clone();
    channel.id = elsewhere;
    channel.title = "Release notes".into();
    window.app.workspace_model.channels.push(channel);
    let mut window = held_behind(window, elsewhere);

    wait_long(&mut window);
    assert_says(
        &mut window,
        "This channel shares a pane with “Release notes”, which isn't open in this window.",
    );
}

#[test]
fn a_line_held_by_a_refused_channel_retries_it() {
    let mut window = window();
    let Scope::Channel(own) = window.scope else {
        unreachable!("the window's scope is its channel");
    };
    let elsewhere = window
        .app
        .durable
        .channels
        .iter()
        .map(|channel| channel.id)
        .find(|id| *id != own)
        .unwrap();
    let refused = Scope::Channel(elsewhere);
    window.app.shared_views.initialized.remove(&refused);
    window.app.shared_views.seed_failures.insert(
        refused.clone(),
        "The registry could not store these panes".into(),
    );
    let mut window = held_behind(window, elsewhere);

    wait_long(&mut window);
    assert_says(
        &mut window,
        "This channel shares a pane with “view”, which couldn't load.",
    );
    let pressed = press(&mut window, "Retry", 900.0).expect("the line retries the channel");
    assert!(
        pressed
            .iter()
            .any(|message| matches!(message, Message::RetrySharedViewSeeds))
    );

    // Its new offer is on the way: there is nothing to press until it answers.
    window.app.shared_views.seeding.insert(refused);
    window.app.explain_first_send_holds();
    assert_says(
        &mut window,
        "This channel shares a pane with “view”, which is still loading.",
    );
    assert!(press(&mut window, "Retry", 900.0).is_none());
}

#[test]
fn a_first_message_says_the_background_service_has_not_answered() {
    let mut window = connecting_window();
    let start = send(&mut window);
    assert_held(&window, start);
    assert_says(&mut window, "Waiting for this channel to load…");

    wait_long(&mut window);
    assert_says(
        &mut window,
        "cagents' background service hasn't answered yet. This sends once it does.",
    );
    assert!(press(&mut window, TAKE_BACK, 360.0).is_some());
}

#[test]
fn a_slow_channel_wakes_the_window_once_to_say_so() {
    let mut window = seeding_channel();
    assert!(window.app.first_send_reason_due().is_none());
    let start = send(&mut window);
    assert_held(&window, start);
    let due = window
        .app
        .first_send_reason_due()
        .expect("the window wakes to say why the message still waits");
    assert!(
        window
            .app
            .refresh_deadline(std::time::Instant::now())
            .is_some_and(|wake| wake <= due)
    );

    // Any update looks; this one has nothing else to do.
    window.app.age_first_send_hold(window.card);
    drop(window.app.update(Message::RetrySharedViewSeeds));
    assert_says(
        &mut window,
        "This channel is taking a while to load. This sends once it does.",
    );
    assert!(window.app.first_send_reason_due().is_none());
}
