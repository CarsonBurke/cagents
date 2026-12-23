//! What a limited conversation does next, and what stops it.
use super::{
    super::{
        account_selection::tests::Accounts,
        mailbox::Courier,
        process,
        tests::{fixture, isolated, settled as run_ended},
    },
    *,
};
use crate::{
    account::{UsageStatus, routing::AUTOMATIC_MARKER},
    agent_execution::{
        Accepted, Authority, Control, Destination, Operation, Reply, Run, Start, State as RunState,
        Submit,
    },
    host::{
        chat::{
            REACHED, Reached,
            background_close::{Journal, WriteRetry},
        },
        client::process_request,
    },
    model::{AgentId, LaunchRecipe},
    terminal_ipc::{ChatCloseOutcome, ClientRequest},
    test_timing::eventually,
};
use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

const WINDOW: u64 = 1;
/// A command that ran, and its result, as Claude keeps them.
const TOOL_RAN: &str = concat!(
    r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"make release"}}]}}"#,
    "\n",
    r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"released"}]}}"#,
    "\n",
);

/// A conversation a window shows, on the reader's default account, which a
/// provider that refuses `USAGE_LIMIT` as used up runs.
struct Limited {
    host: SharedHost,
    root: PathBuf,
    accounts: Accounts,
    chat: chat::Session,
    /// The ID its provider was given for the conversation.
    conversation: OnceLock<String>,
    /// Dropped first, so no move outlives its host.
    courier: Option<Courier>,
}

impl Drop for Limited {
    fn drop(&mut self) {
        self.courier = None;
        let _ = crate::host::finish_chat_shutdown(&self.host);
    }
}

impl Limited {
    /// Both accounts have a name, and only the second has room.
    fn new() -> Self {
        Self::held("1", |_, _| {})
    }

    /// A daemon with those accounts, and what a new agent there is asked.
    fn installation() -> (SharedHost, Submit, PathBuf, Accounts) {
        let (host, request, path) = fixture();
        let root = path.parent().unwrap().to_owned();
        std::fs::write(root.join("capture-user-frames"), "").unwrap();
        let accounts = Accounts::of(Provider::Claude);
        accounts.edit(|registry| {
            registry.set_label(&accounts.default, Some("Personal".into()));
            registry.set_label(&accounts.other, Some("Work".into()));
        });
        accounts.keep(&accounts.default, UsageStatus::Limited, 1.0);
        accounts.keep(&accounts.other, UsageStatus::Ok, 0.1);
        host.lock().unwrap().register_client(WINDOW);
        (host, request, root, accounts)
    }

    fn held(marker: &str, prepare: impl FnOnce(&Accounts, &Path)) -> Self {
        let (host, _, root, accounts) = Self::installation();
        prepare(&accounts, &root);
        let mut recipe = LaunchRecipe {
            program: root.join("bin/claude").to_str().unwrap().into(),
            arguments: Vec::new(),
            working_directory: root.join("project").canonicalize().unwrap(),
            environment: [
                ("HOME", std::env::var("HOME").unwrap()),
                ("PATH", std::env::var("PATH").unwrap()),
                (AUTOMATIC_MARKER, marker.into()),
            ]
            .map(|(name, value)| (name.to_owned(), value))
            .into(),
            unset_environment: Default::default(),
        };
        accounts.default.bind_launch(&mut recipe).unwrap();
        let started = process_request(
            &host,
            WINDOW,
            ClientRequest::ChatStart {
                session: chat::Session {
                    id: TerminalId::new(),
                    owned_codex_listener: None,
                    native_continuity: Default::default(),
                    proof: None,
                    terminal: None,
                    launch: chat::Launch {
                        provider: Provider::Claude,
                        session_id: None,
                        recipe,
                        draft_model: None,
                    },
                },
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            },
        )
        .unwrap();
        let (ServerResponse::ChatAttached { session: chat, .. }, _, _) = started else {
            panic!("the conversation did not start");
        };
        let courier = Some(Courier::start(&host).unwrap());
        Self {
            host,
            root,
            accounts,
            chat,
            conversation: OnceLock::new(),
            courier,
        }
    }

    fn command(&self, chat: TerminalId, command: Command) {
        process_request(
            &self.host,
            WINDOW,
            ClientRequest::ChatCommand {
                chat_id: chat,
                command,
            },
        )
        .unwrap();
    }

    fn prompt(&self, chat: TerminalId, text: &str) {
        self.command(
            chat,
            Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            },
        );
    }

    /// The conversation's turn ends as its account runs out, with its history
    /// where Claude keeps it. A command had run by then.
    fn run_out(&self) {
        self.run_out_with("USAGE_LIMIT");
    }

    fn run_out_with(&self, prompt: &str) {
        // Before the turn, so the move that follows it finds the history.
        let handle = self.handle(self.chat.id);
        eventually("the provider becoming ready", || handle.is_ready());
        let history = self.history(&self.accounts.default);
        std::fs::create_dir_all(history.parent().unwrap()).unwrap();
        std::fs::write(history, TOOL_RAN).unwrap();
        self.prompt(self.chat.id, prompt);
        eventually("the account running out", || {
            handle
                .failure()
                .is_some_and(|failure| failure.contains("limit"))
        });
    }

    /// The conversation's transcript under `account`.
    fn history(&self, account: &Account) -> PathBuf {
        // It confirms that only with its first turn, which comes too late for
        // a move that follows the turn.
        let conversation = self.conversation.get_or_init(|| {
            let arguments = std::fs::read_to_string(self.root.join("claude-arguments")).unwrap();
            arguments
                .lines()
                .find_map(|argument| argument.strip_prefix("--session-id="))
                .expect("a new conversation is given its ID")
                .to_owned()
        });
        let project: String = self
            .chat
            .launch
            .recipe
            .working_directory
            .to_str()
            .unwrap()
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() {
                    character
                } else {
                    '-'
                }
            })
            .collect();
        account
            .resolved_home()
            .unwrap()
            .join("projects")
            .join(project)
            .join(format!("{conversation}.jsonl"))
    }

    fn handle(&self, chat: TerminalId) -> runtime::Handle {
        self.host.chat_presentation().handle(chat).unwrap()
    }

    /// Every prompt a provider was given, as it was given it.
    fn prompts(&self) -> Vec<String> {
        std::fs::read_to_string(self.root.join("user-frames"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The conversations running, and the home each runs under.
    fn running(&self) -> Vec<(TerminalId, String)> {
        let state = self.host.lock().unwrap();
        state
            .chats
            .iter()
            .filter(|(_, record)| !record.handle().is_completed())
            .map(|(id, record)| {
                let recipe = record.current_session().launch.recipe;
                (*id, recipe.environment["CLAUDE_CONFIG_DIR"].clone())
            })
            .collect()
    }

    fn scan(&self) {
        self.courier.as_ref().unwrap().wake_and_wait_for_scan();
    }

    fn continuations(&self) -> mailbox::Handle {
        self.host.services().mailbox().unwrap()
    }

    /// Waits until the conversation has moved, or until its move failed.
    fn settled(&self) {
        let courier = self.continuations();
        eventually("the move ending", || {
            self.scan();
            let state = courier.continuations().state();
            state.moving.is_none() && state.stops.values().all(|stop| stop.next == Next::Settled)
        });
    }

    /// Several looks later, the conversation is where it was and has been
    /// asked nothing more than `prompts`.
    fn assert_stays(&self, prompts: usize) {
        for _ in 0..3 {
            self.scan();
        }
        assert!(!self.continuations().continuations().moving());
        let home = self.accounts.default.resolved_home().unwrap();
        assert_eq!(
            self.running(),
            [(self.chat.id, home.to_str().unwrap().to_owned())]
        );
        assert_eq!(self.prompts().len(), prompts);
    }

    fn assert_moved(&self) -> TerminalId {
        self.settled();
        let home = self.accounts.other.resolved_home().unwrap();
        let running = self.running();
        let [(successor, at)] = running.as_slice() else {
            panic!("one process runs the conversation: {running:?}");
        };
        assert_ne!(*successor, self.chat.id);
        assert_eq!(at, home.to_str().unwrap());
        *successor
    }

    /// Holds the move back, as a window does while it has a follow-up the
    /// person wrote.
    fn hold(&self, held: bool) {
        process_request(
            &self.host,
            WINDOW,
            ClientRequest::ChatHoldsFollowups {
                chat_id: self.chat.id,
                held,
            },
        )
        .unwrap();
    }

    /// Ends the hold where the window's own request would wait for admission.
    fn release_while_nothing_is_admitted(&self) -> mailbox::Handle {
        self.host
            .held_followups()
            .set_held(self.chat.id, WINDOW, false);
        let courier = self.continuations();
        courier.wake();
        courier
    }

    /// The conversation as `chat` runs it, as a window that shows it knows it.
    fn session(&self, chat: TerminalId) -> chat::Session {
        self.host.lock().unwrap().chats[&chat].current_session()
    }

    /// The person sends a message on an account with room, which moves the
    /// conversation there first.
    fn switch(&self) -> Result<TerminalId, ProtocolError> {
        self.switch_to(self.chat.id, &self.accounts.other)
    }

    fn switch_to(&self, chat: TerminalId, account: &Account) -> Result<TerminalId, ProtocolError> {
        let source = self.session(chat);
        let generation = self.handle(chat).snapshot(None).unwrap().generation;
        let mut replacement = source.account_successor();
        account.bind_launch(&mut replacement.launch.recipe).unwrap();
        let request = ClientRequest::ChatRecoverAccount {
            source,
            replacement,
            idle_generation: Some(generation),
            execution_environment: Default::default(),
        };
        process_request(&self.host, WINDOW, request).map(|(response, _, _)| match response {
            ServerResponse::ChatAttached { session, .. } => session.id,
            _ => panic!("the conversation was not opened on the other account"),
        })
    }

    /// Keeps receipts of closed panes, as a serving daemon does.
    fn keep_receipts(&self) -> (Arc<Journal>, WriteRetry) {
        let gate = Arc::clone(&self.host.lock().unwrap().control_gate);
        let (journal, retry) = Journal::start(self.root.join("receipts"), gate);
        self.host
            .services()
            .set_background_chat_closes(Some(Arc::clone(&journal)));
        (journal, retry)
    }

    /// The person closes the pane that shows `session`.
    fn close_pane(&self, session: chat::Session) -> uuid::Uuid {
        let receipt = uuid::Uuid::new_v4();
        process_request(
            &self.host,
            WINDOW,
            ClientRequest::BeginChatClose { receipt, session },
        )
        .unwrap();
        receipt
    }

    /// A conversation on its way, whose original has ended and whose next
    /// process does not open it until [`Self::arrive`].
    fn between_processes() -> Self {
        let chat = Self::held("1", |accounts, _| {
            let home = accounts.other.resolved_home().unwrap();
            std::fs::write(home.join("hold-initialize"), "").unwrap();
        });
        chat.run_out();
        let original = chat.handle(chat.chat.id);
        eventually("the original ending", || {
            chat.scan_unless_moving();
            original.is_completed()
        });
        chat
    }

    fn arrive(&self) {
        std::fs::write(self.root.join("initialize-release"), "").unwrap();
    }

    /// Shows the window the process the conversation moved to, as its pane
    /// does once that names it.
    fn show(&self, successor: TerminalId) {
        let session = self.session(successor);
        process_request(&self.host, WINDOW, ClientRequest::ChatAttach { session }).unwrap();
    }
}

/// The work goes on under the account with room, once. When that one runs
/// out as well, nothing goes back to the first.
#[test]
fn a_limited_conversation_goes_on_under_an_account_with_room_once() {
    if isolated("host::agent_execution::continuation::tests::a_limited_conversation_goes_on_under_an_account_with_room_once").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.run_out();
    let successor = chat.assert_moved();
    eventually("the conversation being asked to go on", || {
        chat.prompts().len() == 2
    });
    // What cagents scheduled for it is kept by its lineage.
    let lineage = registry(&chat.host)
        .unwrap()
        .lock()
        .unwrap()
        .session_lineage(successor)
        .unwrap();
    assert_eq!(lineage, Some(Lineage(chat.chat.id)));
    let asked = &chat.prompts()[1];
    assert!(
        asked.contains("Continued on Work. Personal is out until ")
            && asked.contains(chat::CARRY_ON),
        "{asked}"
    );
    assert!(!asked.contains("example.invalid"), "{asked}");
    // It has the result of the command that ran, and isn't given the message
    // that ran it again.
    let history = std::fs::read_to_string(chat.history(&chat.accounts.other)).unwrap();
    assert!(history.starts_with(TOOL_RAN), "{history}");
    assert!(!asked.contains("USAGE_LIMIT"), "{asked}");
    let handle = chat.handle(successor);
    eventually("the work ending", || handle.is_idle());
    let snapshot = handle.snapshot(None).unwrap();
    assert!(
        snapshot
            .items
            .iter()
            .any(|item| format!("{:?}", item.content)
                .contains("Continued on Work. Personal is out until ")),
        "the transcript says what happened: {:?}",
        snapshot.items
    );

    chat.accounts
        .keep(&chat.accounts.other, UsageStatus::Limited, 1.0);
    // Even where the first is thought to have room again.
    chat.accounts
        .keep(&chat.accounts.default, UsageStatus::Ok, 0.0);
    chat.show(successor);
    chat.prompt(successor, "USAGE_LIMIT");
    eventually("the second account running out", || {
        handle
            .failure()
            .is_some_and(|failure| failure.contains("limit"))
    });
    for _ in 0..3 {
        chat.scan();
    }
    eventually("the look for a third account ending", || {
        !chat.continuations().continuations().moving()
    });
    assert_eq!(chat.running().len(), 1);
    assert_eq!(chat.running()[0].0, successor);
    assert_eq!(chat.prompts().len(), 3);
}

/// An account chosen for a conversation, or for its project, is kept.
#[test]
fn a_conversation_keeps_the_account_chosen_for_it() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_keeps_the_account_chosen_for_it").is_some() {
        return;
    }
    let chat = Limited::held("0", |_, _| {});
    chat.run_out();
    chat.settled();
    chat.assert_stays(1);
}

#[test]
fn a_conversation_keeps_the_account_chosen_for_its_project() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_keeps_the_account_chosen_for_its_project").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, root| {
        accounts.edit(|registry| {
            registry.set_project_default(&root.join("project"), &accounts.default);
        });
    });
    chat.run_out();
    chat.settled();
    chat.assert_stays(1);
}

/// The person stops the work before it goes on by itself.
#[test]
fn an_interrupt_leaves_a_limited_conversation_stopped() {
    if isolated("host::agent_execution::continuation::tests::an_interrupt_leaves_a_limited_conversation_stopped").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.hold(true);
    chat.run_out();
    chat.scan();
    chat.command(chat.chat.id, Command::Interrupt);
    chat.hold(false);
    chat.settled();
    chat.assert_stays(1);
}

/// What the person writes next is the turn that would have been started.
#[test]
fn a_newer_message_goes_ahead_of_the_continuation() {
    if isolated("host::agent_execution::continuation::tests::a_newer_message_goes_ahead_of_the_continuation").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.hold(true);
    chat.run_out();
    chat.scan();
    chat.prompt(chat.chat.id, "something else");
    eventually("the message being read", || chat.prompts().len() == 2);
    chat.hold(false);
    let handle = chat.handle(chat.chat.id);
    eventually("its turn ending", || handle.is_idle());
    chat.settled();
    chat.assert_stays(2);
}

/// With every account out the conversation waits where it is, and goes on
/// once one has room.
#[test]
fn a_conversation_waits_while_every_account_is_out() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_waits_while_every_account_is_out").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    chat.run_out();
    let courier = chat.continuations();
    eventually("the look for an account ending", || {
        chat.scan();
        let state = courier.continuations().state();
        state.moving.is_none()
            && state
                .stops
                .values()
                .any(|stop| matches!(stop.next, Next::Look(Some(_))))
    });
    chat.assert_stays(1);

    chat.accounts
        .keep(&chat.accounts.other, UsageStatus::Ok, 0.0);
    // As a pass a minute later does.
    for stop in courier.continuations().state().stops.values_mut() {
        stop.next = Next::Look(None);
    }
    chat.assert_moved();
    eventually("the conversation being asked to go on", || {
        chat.prompts().len() == 2
    });
}

/// An account that was out when the others were read is read again once its
/// reset has passed.
#[test]
fn a_waiting_conversation_reads_an_account_again_after_its_reset() {
    if isolated("host::agent_execution::continuation::tests::a_waiting_conversation_reads_an_account_again_after_its_reset").is_some() {
        return;
    }
    let hour = 3_600_000;
    let chat = Limited::held("1", |accounts, _| {
        // Back since an hour ago.
        let at = now() - 25 * hour;
        accounts.reported(&accounts.other, UsageStatus::Limited, 1.0, 0.0, at);
    });
    chat.hold(true);
    chat.run_out();
    let courier = chat.continuations();
    let read = now() - 2 * hour;
    eventually("the stop being followed", || {
        chat.scan();
        let mut state = courier.continuations().state();
        let stop = state.stops.get_mut(&chat.chat.id);
        stop.map(|stop| stop.refreshed = Some(read)).is_some()
    });
    chat.hold(false);
    eventually("the account being read again", || {
        chat.scan();
        let state = courier.continuations().state();
        state
            .stops
            .get(&chat.chat.id)
            .is_none_or(|stop| stop.refreshed > Some(read))
    });
}

/// A turn that never began left no message in the conversation to go on with.
#[test]
fn a_turn_refused_before_it_began_is_not_carried_on() {
    if isolated("host::agent_execution::continuation::tests::a_turn_refused_before_it_began_is_not_carried_on").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.run_out_with("USAGE_LIMIT_BEFORE_TURN");
    chat.settled();
    let id = chat.chat.id;
    assert!(
        chat.continuations()
            .continuations()
            .state()
            .stops
            .contains_key(&id),
        "it is a limit that stopped it"
    );
    chat.assert_stays(1);
}

/// A subagent that still works would end with the process it works in.
#[test]
fn a_move_waits_for_a_subagent_that_still_works() {
    if isolated(
        "host::agent_execution::continuation::tests::a_move_waits_for_a_subagent_that_still_works",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::new();
    chat.run_out_with("USAGE_LIMIT LIMIT_BEHIND_SUBAGENT");
    let handle = chat.handle(chat.chat.id);
    eventually("the subagent working", || {
        !handle.background_subagents().is_empty()
    });
    chat.assert_stays(1);
    std::fs::write(chat.root.join("subagent-release"), "").unwrap();
    eventually("the subagent ending", || {
        handle.background_subagents().is_empty()
    });
    // It looks again within seconds. Here, now.
    for stop in chat
        .continuations()
        .continuations()
        .state()
        .stops
        .values_mut()
    {
        stop.next = Next::Look(None);
    }
    chat.assert_moved();
}

/// A move would cancel what only the provider's own process remembers.
#[test]
fn a_conversation_whose_provider_keeps_its_wakeup_stays() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_whose_provider_keeps_its_wakeup_stays").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.hold(true);
    chat.run_out_with("USAGE_LIMIT LIMIT_BEFORE_WAKEUP");
    let handle = chat.handle(chat.chat.id);
    assert!(!handle.stops_schedule());
    assert!(handle.schedule_pending_until().is_some());
    chat.hold(false);
    chat.settled();
    chat.assert_stays(1);
}

/// A pane closed while its conversation is between its two processes closes
/// both, and nothing is asked of either.
#[test]
fn a_close_during_the_move_closes_where_the_conversation_arrives() {
    if isolated("host::agent_execution::continuation::tests::a_close_during_the_move_closes_where_the_conversation_arrives").is_some() {
        return;
    }
    let chat = Limited::between_processes();
    let (journal, _retry) = chat.keep_receipts();
    let receipt = chat.close_pane(chat.session(chat.chat.id));
    chat.arrive();
    eventually("the close ending", || {
        journal.read(receipt).unwrap() == ChatCloseOutcome::Finished(Ok(()))
    });
    assert_eq!(chat.running(), []);
    chat.settled();
    assert_eq!(
        chat.prompts().len(),
        1,
        "a closed conversation is asked nothing"
    );
}

/// The window can close the pane before it learns that the conversation has
/// already gone on in another process.
#[test]
fn a_close_that_names_the_process_a_conversation_left_closes_the_one_it_has() {
    if isolated("host::agent_execution::continuation::tests::a_close_that_names_the_process_a_conversation_left_closes_the_one_it_has").is_some() {
        return;
    }
    let chat = Limited::new();
    let (journal, _retry) = chat.keep_receipts();
    chat.hold(true);
    chat.run_out();
    let shown = chat.session(chat.chat.id);
    chat.hold(false);
    let successor = chat.assert_moved();
    assert_ne!(successor, chat.chat.id);
    let receipt = chat.close_pane(shown);
    eventually("the close ending", || {
        journal.read(receipt).unwrap() == ChatCloseOutcome::Finished(Ok(()))
    });
    assert_eq!(chat.running(), []);
}

/// The same where the close waits for no move, as when a window closes every
/// conversation of a worktree or a channel that it listed before.
#[test]
fn a_close_that_waits_for_no_move_also_finds_where_the_conversation_went() {
    if isolated("host::agent_execution::continuation::tests::a_close_that_waits_for_no_move_also_finds_where_the_conversation_went").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.run_out();
    let successor = chat.assert_moved();
    assert_ne!(successor, chat.chat.id);
    let close = |chat_id| process_request(&chat.host, WINDOW, ClientRequest::ChatClose { chat_id });
    // Another process of the same conversation is not where it went.
    let candidate = chat.session(successor).account_successor();
    let error = close(candidate.id).unwrap_err();
    assert!(error.message.contains("not hosted"), "{}", error.message);
    let running: Vec<_> = chat.running().into_iter().map(|(id, _)| id).collect();
    assert_eq!(running, [successor]);
    assert!(matches!(
        close(chat.chat.id),
        Ok((ServerResponse::ChatClosed { chat_id, .. }, ..)) if chat_id == chat.chat.id
    ));
    assert_eq!(chat.running(), []);
}

/// A conversation can run in its first process again after it was closed where
/// it went. A close that fails there closed nothing.
#[test]
fn a_failed_close_is_not_taken_for_an_earlier_one_elsewhere() {
    if isolated("host::agent_execution::continuation::tests::a_failed_close_is_not_taken_for_an_earlier_one_elsewhere").is_some() {
        return;
    }
    let chat = Limited::new();
    let went = TerminalId::new();
    {
        let courier = chat.continuations();
        let mut state = courier.continuations().state();
        state.arrived.insert(chat.chat.id, went);
        state.gone.insert(went, now());
    }
    // Another window, which isn't attached to it, is refused.
    let request = ClientRequest::ChatClose {
        chat_id: chat.chat.id,
    };
    let error = process_request(&chat.host, WINDOW + 1, request).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied, "{error:?}");
    let running: Vec<_> = chat.running().into_iter().map(|(id, _)| id).collect();
    assert_eq!(running, [chat.chat.id]);
}

/// The person can move it on themselves after that. A close that still names
/// its first process ends the one it has now.
#[test]
fn a_close_follows_a_conversation_the_person_moved_on() {
    if isolated("host::agent_execution::continuation::tests::a_close_follows_a_conversation_the_person_moved_on").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.run_out();
    let arrived = chat.assert_moved();
    let handle = chat.handle(arrived);
    eventually("the conversation resting where it went", || {
        chat.prompts().len() == 2 && handle.takes_courier()
    });
    chat.show(arrived);
    let moved_on = chat.switch_to(arrived, &chat.accounts.default).unwrap();
    let running: Vec<_> = chat.running().into_iter().map(|(id, _)| id).collect();
    assert_eq!(running, [moved_on]);
    let request = ClientRequest::ChatClose {
        chat_id: chat.chat.id,
    };
    process_request(&chat.host, WINDOW, request).unwrap();
    assert_eq!(chat.running(), []);
}

/// Closing a worktree's sessions leaves none of its conversations running
/// under another account.
#[test]
fn closing_a_worktrees_sessions_closes_one_that_is_moving() {
    if isolated("host::agent_execution::continuation::tests::closing_a_worktrees_sessions_closes_one_that_is_moving").is_some() {
        return;
    }
    let chat = Limited::between_processes();
    let path = chat.chat.launch.recipe.working_directory.clone();
    std::thread::scope(|scope| {
        let closed = scope.spawn(|| {
            process_request(
                &chat.host,
                WINDOW,
                ClientRequest::DeviceOperation {
                    operation: crate::device_service::Operation::CloseSessions(
                        crate::device_service::SessionCloseScope::Worktree { path },
                    ),
                },
            )
            .map(drop)
        });
        eventually("the close waiting for the move", || {
            chat.continuations()
                .continuations()
                .state()
                .moving
                .as_ref()
                .is_some_and(|moving| moving.closed)
        });
        chat.arrive();
        closed.join().unwrap().unwrap();
    });
    assert_eq!(chat.running(), []);
    assert_eq!(chat.prompts().len(), 1);
}

/// A close the daemon refuses leaves the conversation as it was, so its work
/// still goes on.
#[test]
fn a_refused_close_leaves_the_conversation_to_go_on() {
    if isolated("host::agent_execution::continuation::tests::a_refused_close_leaves_the_conversation_to_go_on").is_some() {
        return;
    }
    let chat = Limited::new();
    let (journal, _retry) = chat.keep_receipts();
    chat.hold(true);
    chat.run_out();
    let gate = Arc::clone(&chat.host.lock().unwrap().control_gate);
    let admission = gate.shared().retain(Arc::clone(&gate));
    let session = chat.session(chat.chat.id);
    journal
        .begin(&chat.host, uuid::Uuid::new_v4(), session, admission, || {
            true
        })
        .expect_err("its window is gone");
    chat.hold(false);
    chat.assert_moved();
    assert_eq!(chat.prompts().len(), 2, "it is asked to go on");
}

/// Not every close waits for the move. The process the conversation arrives
/// in still ends.
#[test]
fn a_close_that_does_not_wait_for_the_move_leaves_nothing_running() {
    if isolated("host::agent_execution::continuation::tests::a_close_that_does_not_wait_for_the_move_leaves_nothing_running").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("hold-initialize"), "").unwrap();
    });
    chat.run_out();
    let original = chat.handle(chat.chat.id);
    eventually("the original ending", || {
        chat.scan_unless_moving();
        original.is_completed()
    });
    assert!(chat.continuations().continuations().moving());
    let close = || {
        process_request(
            &chat.host,
            WINDOW,
            ClientRequest::ChatClose {
                chat_id: chat.chat.id,
            },
        )
    };
    // It isn't closed while a process of it is on its way.
    let error = close().unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::DaemonBusy, "{error:?}");
    std::fs::write(chat.root.join("initialize-release"), "").unwrap();
    chat.settled();
    eventually("the next process ending", || chat.running().is_empty());
    assert_eq!(chat.prompts().len(), 1);
}

/// A close that asks again and again is told that the conversation is closed
/// only once nothing of it runs, whatever the move is at: while the next
/// process starts, while that is given its settings, and while the move ends
/// it.
#[test]
fn a_conversation_on_its_way_is_never_closed_while_it_still_runs() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_on_its_way_is_never_closed_while_it_still_runs").is_some() {
        return;
    }
    // Giving the next process its mode takes as long as the move allows.
    let chat = Limited::held("1", |accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("refuse-setting"), "set_permission_mode").unwrap();
    });
    chat.choose_mode(chat.chat.id, "plan");
    let listed = chat.session(chat.chat.id);
    chat.run_out();
    let courier = chat.continuations();
    eventually("the next process being ready", || {
        chat.scan_unless_moving();
        let successor = courier
            .continuations()
            .state()
            .moving
            .as_ref()
            .and_then(|moving| moving.successor);
        successor
            .and_then(|successor| chat.host.chat_presentation().handle(successor))
            .is_some_and(|handle| handle.is_ready())
    });
    let mut refused = 0;
    eventually("the conversation closing", || {
        // As the window does that lists it in its old process.
        let _ = process_request(
            &chat.host,
            WINDOW,
            ClientRequest::ChatAttach {
                session: listed.clone(),
            },
        );
        let close = ClientRequest::ChatClose {
            chat_id: chat.chat.id,
        };
        match process_request(&chat.host, WINDOW, close) {
            Ok(_) => {
                assert_eq!(chat.running(), [], "closed after {refused} refusals");
                true
            }
            Err(error) => {
                assert_eq!(error.code, ProtocolErrorCode::DaemonBusy, "{error:?}");
                refused += 1;
                false
            }
        }
    });
    assert!(refused > 0, "the move was still under way");
    assert_eq!(chat.prompts().len(), 1);
}

/// The window shows the next process before it is asked anything. An interrupt
/// there stops the work just as one of the original does.
#[test]
fn an_interrupt_of_where_the_conversation_arrives_asks_nothing_of_it() {
    if isolated("host::agent_execution::continuation::tests::an_interrupt_of_where_the_conversation_arrives_asks_nothing_of_it").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("hold-initialize"), "").unwrap();
    });
    chat.run_out();
    let original = chat.handle(chat.chat.id);
    eventually("the original ending", || {
        chat.scan_unless_moving();
        original.is_completed()
    });
    let successor = chat
        .continuations()
        .continuations()
        .state()
        .moving
        .as_ref()
        .and_then(|moving| moving.successor)
        .expect("the conversation is moving");
    interrupted(&chat.host, successor);
    std::fs::write(chat.root.join("initialize-release"), "").unwrap();
    assert_eq!(chat.assert_moved(), successor);
    assert_eq!(
        chat.prompts().len(),
        1,
        "an interrupted conversation is asked nothing"
    );
}

/// The person's message takes back a move that hasn't closed the original yet.
#[test]
fn a_message_during_the_move_goes_to_the_original_while_it_is_there() {
    if isolated("host::agent_execution::continuation::tests::a_message_during_the_move_goes_to_the_original_while_it_is_there").is_some() {
        return;
    }
    let chat = Limited::new();
    let id = chat.chat.id;
    chat.hold(true);
    chat.run_out();
    let gate = Arc::clone(&chat.host.lock().unwrap().control_gate);
    // The move can't be admitted, so it waits before it closes anything.
    let exclusive = gate.exclusive();
    let courier = chat.release_while_nothing_is_admitted();
    eventually("the move beginning", || courier.continuations().moving());
    let handle = chat.handle(id);
    let work = super::super::admit_chat_input(&chat.host, id, &handle)
        .map_err(String::from)
        .unwrap();
    handle
        .try_command(Command::Prompt {
            text: "something else".into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        })
        .map_err(String::from)
        .unwrap();
    work.finish(true);
    drop(exclusive);
    eventually("the message being read", || chat.prompts().len() == 2);
    eventually("its turn ending", || handle.is_idle());
    chat.settled();
    chat.assert_stays(2);
}

/// Once the original has closed, a message can't be delivered there. The
/// conversation then waits for the person to send it again.
#[test]
fn a_message_between_the_two_processes_leaves_the_next_word_to_the_person() {
    if isolated("host::agent_execution::continuation::tests::a_message_between_the_two_processes_leaves_the_next_word_to_the_person").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("hold-initialize"), "").unwrap();
    });
    chat.run_out();
    let original = chat.handle(chat.chat.id);
    eventually("the original ending", || {
        chat.scan_unless_moving();
        original.is_completed()
    });
    process_request(
        &chat.host,
        WINDOW,
        ClientRequest::ChatCommand {
            chat_id: chat.chat.id,
            command: Command::Prompt {
                text: "something else".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            },
        },
    )
    .map(drop)
    .expect_err("its process has ended");
    std::fs::write(chat.root.join("initialize-release"), "").unwrap();
    chat.assert_moved();
    assert_eq!(chat.prompts().len(), 1, "it is asked nothing else");
}

/// A message their window could only keep at the limit comes instead of what
/// was stopped, however long the window keeps it, and also where the window
/// held an earlier one already.
#[test]
fn a_message_kept_at_the_limit_is_not_overtaken_by_the_old_task() {
    if isolated("host::agent_execution::continuation::tests::a_message_kept_at_the_limit_is_not_overtaken_by_the_old_task").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.hold(true);
    chat.run_out();
    chat.scan();
    chat.hold(true);
    chat.continuations().yielded_long_ago(chat.chat.id);
    chat.assert_stays(1);
    chat.hold(false);
    chat.assert_stays(1);
}

/// One lined up while the turn still ran was to follow it. A window that
/// can't send it doesn't keep the turn from being finished first.
#[test]
fn a_message_lined_up_before_the_limit_follows_the_old_task() {
    if isolated("host::agent_execution::continuation::tests::a_message_lined_up_before_the_limit_follows_the_old_task").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.hold(true);
    chat.run_out();
    chat.scan();
    assert!(!chat.continuations().continuations().moving());
    chat.continuations().yielded_long_ago(chat.chat.id);
    chat.assert_moved();
    eventually("the conversation being asked to go on", || {
        chat.prompts().len() == 2
    });
}

/// The courier reads the limits before it looks at the turns they stopped. A
/// turn the person began and finished in between is not the one that ran out.
#[test]
fn a_turn_finished_since_the_limits_were_read_is_not_carried_on() {
    if isolated("host::agent_execution::continuation::tests::a_turn_finished_since_the_limits_were_read_is_not_carried_on").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.hold(true);
    chat.run_out();
    let id = chat.chat.id;
    let limits = std::collections::BTreeMap::from([(
        id,
        UsageLimit {
            summary: "Claude usage limit reached".into(),
            reset: None,
            resets_at: None,
        },
    )]);
    let ran_out = Turn::of(&chat.host, id).unwrap();
    chat.prompt(id, "something else");
    let handle = chat.handle(id);
    eventually("the person's turn finishing", || {
        Turn::of(&chat.host, id) != Some(ran_out) && handle.finished_at().is_some()
    });
    chat.hold(false);
    let courier = chat.continuations();
    courier
        .continuations()
        .step(&courier, &chat.host, &limits, now());
    chat.assert_stays(2);
}

/// A pass that saw the person's window hold a message looks again once the
/// window lets go of it, not at the end of the longest wait for one.
#[test]
fn a_released_hold_lets_the_conversation_go_on_at_once() {
    if isolated("host::agent_execution::continuation::tests::a_released_hold_lets_the_conversation_go_on_at_once").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.hold(true);
    chat.run_out();
    let id = chat.chat.id;
    let handle = chat.handle(id);
    eventually("the turn settling", || handle.finished_at().is_some());
    chat.scan();
    let courier = chat.continuations();
    let next = courier.continuations().state().stops[&id].next;
    assert!(
        matches!(next, Next::Look(None)),
        "a later look outlives the hold"
    );
    chat.hold(false);
    chat.assert_moved();
}

/// The person's own switch can end the original while a move that was not yet
/// admitted waits. What runs next is theirs, so that move opens nothing.
#[test]
fn a_move_never_admitted_reopens_nothing() {
    if isolated("host::agent_execution::continuation::tests::a_move_never_admitted_reopens_nothing")
        .is_some()
    {
        return;
    }
    let chat = Limited::new();
    chat.hold(true);
    chat.run_out();
    let id = chat.chat.id;
    let source = chat.session(id);
    let original = chat.handle(id);
    let snapshot = original.snapshot(None).unwrap();
    let courier = chat.continuations();
    // The turn settles after its failure is known.
    eventually("the turn settling", || original.finished_at().is_some());
    let stop = Stop::new(
        Turn::of(&chat.host, id).unwrap(),
        original.finished_at().unwrap(),
    );
    courier.continuations().state().moving = Some(Moving {
        source: id,
        turn: stop.turn,
        successor: None,
        closed: false,
        ends: false,
        wrote: false,
        done: Arc::default(),
    });
    let limit = UsageLimit {
        summary: "Claude usage limit reached".into(),
        reset: None,
        resets_at: None,
    };
    let attempt = Attempt {
        host: &chat.host,
        continuations: courier.continuations(),
        chat: id,
        stop,
        run: None,
        limit: &limit,
    };
    let mut replacement = source.account_successor();
    chat.accounts
        .other
        .bind_launch(&mut replacement.launch.recipe)
        .unwrap();
    let host = Arc::clone(&chat.host);
    let closing = original.clone();
    let generation = snapshot.generation;
    REACHED.set(Some(Box::new(move |step| {
        assert_eq!(step, Reached::Staging, "it goes no further");
        assert!(wrote(&host, id));
        closing
            .close_if_idle_for_resume(generation, Default::default())
            .unwrap();
        eventually("the original ending", || closing.is_completed());
    })));
    let outcome = attempt
        .recover(&source, &original, replacement, &Kept::of(&snapshot))
        .expect_err("the person came first");
    REACHED.set(None);
    assert!(outcome.successor.is_none());
    assert_eq!(chat.running(), []);
    courier.continuations().state().moving = None;
}

/// A window that can't send to a process that has ended, or one still
/// starting, keeps the message and says it holds one.
#[test]
fn a_message_a_window_could_not_send_keeps_the_conversation_from_going_on() {
    if isolated("host::agent_execution::continuation::tests::a_message_a_window_could_not_send_keeps_the_conversation_from_going_on").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("hold-initialize"), "").unwrap();
    });
    chat.run_out();
    let original = chat.handle(chat.chat.id);
    eventually("the original ending", || {
        chat.scan_unless_moving();
        original.is_completed()
    });
    process_request(
        &chat.host,
        WINDOW,
        ClientRequest::ChatHoldsFollowups {
            chat_id: chat.chat.id,
            held: true,
        },
    )
    .unwrap();
    std::fs::write(chat.root.join("initialize-release"), "").unwrap();
    chat.assert_moved();
    assert_eq!(chat.prompts().len(), 1, "it is asked nothing else");
}

/// One sent to the next process waits until that has the permission mode the
/// conversation had, and is the only one it gets.
#[test]
fn a_message_to_the_next_process_waits_for_the_settings_it_had() {
    if isolated("host::agent_execution::continuation::tests::a_message_to_the_next_process_waits_for_the_settings_it_had").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("hold-initialize"), "").unwrap();
    });
    let mode = |handle: &runtime::Handle| handle.snapshot(None).unwrap().permission_mode;
    let original = chat.handle(chat.chat.id);
    eventually("the provider becoming ready", || original.is_ready());
    chat.command(
        chat.chat.id,
        Command::SetPermissionMode {
            mode: "plan".into(),
        },
    );
    eventually("the mode changing", || {
        mode(&original).as_deref() == Some("plan")
    });
    chat.run_out();
    eventually("the original ending", || {
        chat.scan_unless_moving();
        original.is_completed()
    });
    let courier = chat.continuations();
    let moving = |look: &dyn Fn(&Moving) -> bool| {
        courier
            .continuations()
            .state()
            .moving
            .as_ref()
            .is_some_and(look)
    };
    let successor = courier
        .continuations()
        .state()
        .moving
        .as_ref()
        .and_then(|moving| moving.successor)
        .expect("the conversation is moving");
    eventually("the next process starting", || {
        chat.host.chat_presentation().handle(successor).is_some()
    });
    let handle = chat.handle(successor);
    std::thread::scope(|scope| {
        let sent = scope.spawn(|| {
            super::super::admit_chat_input(&chat.host, successor, &handle)
                .map_err(String::from)
                .map(|work| (work, mode(&handle)))
        });
        eventually("the message waiting", || moving(&|moving| moving.wrote));
        std::fs::write(chat.root.join("initialize-release"), "").unwrap();
        let (work, mode) = sent.join().unwrap().unwrap();
        work.finish(false);
        assert_eq!(mode.as_deref(), Some("plan"));
    });
    assert_eq!(chat.assert_moved(), successor);
    assert_eq!(chat.prompts().len(), 1, "it is asked nothing else");
}

/// A move already closing the original's input off yields to a message too.
#[test]
fn a_message_waits_for_the_move_it_takes_back() {
    if isolated(
        "host::agent_execution::continuation::tests::a_message_waits_for_the_move_it_takes_back",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::new();
    let id = chat.chat.id;
    let handle = chat.handle(id);
    let courier = chat.continuations();
    courier.continuations().state().moving = Some(Moving {
        source: id,
        turn: Turn::of(&chat.host, id).unwrap(),
        successor: None,
        closed: false,
        ends: false,
        wrote: false,
        done: Arc::default(),
    });
    chat.host
        .lock()
        .unwrap()
        .account_moves
        .insert(id, TerminalId::new());
    std::thread::scope(|scope| {
        let sent = scope.spawn(|| {
            super::super::admit_chat_input(&chat.host, id, &handle).map_err(String::from)
        });
        eventually("the move being taken back", || {
            courier
                .continuations()
                .state()
                .moving
                .as_ref()
                .is_some_and(|moving| moving.wrote)
        });
        assert!(!sent.is_finished());
        courier.continuations().state().moving = None;
        chat.host.lock().unwrap().account_moves.remove(&id);
        sent.join().unwrap().unwrap().finish(false);
    });
}

/// A window sends to a conversation whose account is out by moving it itself.
/// That takes a move of its own back as well.
#[test]
fn a_message_sent_on_another_account_takes_the_move_back() {
    if isolated("host::agent_execution::continuation::tests::a_message_sent_on_another_account_takes_the_move_back").is_some() {
        return;
    }
    let chat = Limited::new();
    let id = chat.chat.id;
    chat.hold(true);
    chat.run_out();
    let courier = chat.continuations();
    courier.continuations().state().moving = Some(Moving {
        source: id,
        turn: Turn::of(&chat.host, id).unwrap(),
        successor: None,
        closed: false,
        ends: false,
        wrote: false,
        done: Arc::default(),
    });
    let mut state = chat.host.lock().unwrap();
    state.account_moves.insert(id, TerminalId::new());
    drop(state);
    let successor = std::thread::scope(|scope| {
        let switched = scope.spawn(|| chat.switch());
        eventually("the move being taken back", || {
            let state = courier.continuations().state();
            state.moving.as_ref().is_some_and(|moving| moving.wrote)
        });
        assert!(!switched.is_finished());
        chat.host.lock().unwrap().account_moves.remove(&id);
        courier.continuations().state().moving = None;
        switched.join().unwrap().unwrap()
    });
    chat.scan();
    let home = chat.accounts.other.resolved_home().unwrap();
    assert_eq!(
        chat.running(),
        [(successor, home.to_str().unwrap().to_owned())]
    );
    assert_eq!(chat.prompts().len(), 1, "the next word is the person's");
}

/// Once the original has closed, the window's own switch comes too late. It
/// keeps the message, and the conversation waits for it where it arrives.
#[test]
fn a_message_sent_on_another_account_between_the_two_processes_comes_first() {
    if isolated("host::agent_execution::continuation::tests::a_message_sent_on_another_account_between_the_two_processes_comes_first").is_some() {
        return;
    }
    let chat = Limited::between_processes();
    let refused = chat.switch().expect_err("its process has ended");
    assert_eq!(refused.code, ProtocolErrorCode::NotAdmitted);
    assert_eq!(refused.message, super::super::CHANGING_ACCOUNTS);
    chat.arrive();
    chat.assert_moved();
    assert_eq!(chat.prompts().len(), 1, "it is asked nothing else");
}

/// The settings that count are those the conversation has when it moves.
#[test]
fn settings_changed_while_an_account_is_chosen_come_along() {
    if isolated("host::agent_execution::continuation::tests::settings_changed_while_an_account_is_chosen_come_along").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.hold(true);
    chat.run_out();
    let gate = Arc::clone(&chat.host.lock().unwrap().control_gate);
    let exclusive = gate.exclusive();
    let courier = chat.release_while_nothing_is_admitted();
    eventually("the move beginning", || courier.continuations().moving());
    let handle = chat.handle(chat.chat.id);
    handle
        .try_command(Command::SetPermissionMode {
            mode: "plan".into(),
        })
        .map_err(String::from)
        .unwrap();
    let mode = |handle: &runtime::Handle| handle.snapshot(None).unwrap().permission_mode;
    eventually("the mode changing", || {
        mode(&handle).as_deref() == Some("plan")
    });
    drop(exclusive);
    let successor = chat.assert_moved();
    eventually("the conversation being asked to go on", || {
        chat.prompts().len() == 2
    });
    assert_eq!(mode(&chat.handle(successor)).as_deref(), Some("plan"));
}

/// An account that can't run the conversation leaves it where it was.
#[test]
fn a_move_that_fails_reopens_the_conversation_where_it_was() {
    if isolated("host::agent_execution::continuation::tests::a_move_that_fails_reopens_the_conversation_where_it_was").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("refuse-start"), "").unwrap();
    });
    chat.run_out();
    chat.settled();
    let home = chat.accounts.default.resolved_home().unwrap();
    let running = chat.running();
    assert_eq!(running.len(), 1, "{running:?}");
    assert_eq!(running[0].1, home.to_str().unwrap());
    assert_eq!(chat.prompts().len(), 1);
    let spawns = std::fs::read_to_string(chat.root.join("spawns")).unwrap();
    assert_eq!(
        spawns.lines().count(),
        3,
        "the original, the other account's and the reopened one"
    );
}

/// A process that can't be given the permission mode the conversation had
/// takes no message, nor mail, until it has one the person chose.
#[test]
fn nothing_runs_in_the_launch_mode_where_the_one_it_had_is_refused() {
    if isolated("host::agent_execution::continuation::tests::nothing_runs_in_the_launch_mode_where_the_one_it_had_is_refused").is_some() {
        return;
    }
    let chat = Limited::held("1", |_, _| {});
    let refusal = refuse_modes(&chat.accounts.other);
    chat.choose_mode(chat.chat.id, "plan");
    chat.run_out();
    let successor = chat.assert_moved();
    let handle = chat.handle(successor);
    assert_ne!(handle.permission_mode().as_deref(), Some("plan"));
    assert_eq!(chat.prompts().len(), 1, "it is not asked to go on");
    let send = || super::super::admit_chat_input(&chat.host, successor, &handle);
    assert_eq!(
        send().map(drop).map_err(String::from),
        Err(MODE_NOT_RESTORED.into())
    );
    assert!(super::super::begin_courier_work(&chat.host, successor, &handle).is_none());
    assert_eq!(chat.prompts().len(), 1);

    // The provider can refuse that one too, after it was asked.
    chat.show(successor);
    let choose = || {
        chat.command(
            successor,
            Command::SetPermissionMode {
                mode: "acceptEdits".into(),
            },
        );
    };
    choose();
    assert_eq!(
        send().map(drop).map_err(String::from),
        Err(MODE_NOT_RESTORED.into())
    );
    assert!(super::super::begin_courier_work(&chat.host, successor, &handle).is_none());

    std::fs::remove_file(refusal).unwrap();
    choose();
    let work = send().map_err(String::from).unwrap();
    assert_eq!(handle.permission_mode().as_deref(), Some("acceptEdits"));
    work.finish(false);
    super::super::begin_courier_work(&chat.host, successor, &handle)
        .unwrap()
        .finish(false);
}

/// One reopened under its own account gets the mode back too, with the next
/// message where it could not be set before.
#[test]
fn a_conversation_reopened_after_a_failed_move_has_the_mode_it_had() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_reopened_after_a_failed_move_has_the_mode_it_had").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("refuse-start"), "").unwrap();
    });
    chat.choose_mode(chat.chat.id, "plan");
    let refusal = refuse_modes(&chat.accounts.default);
    let left = Turn::of(&chat.host, chat.chat.id).unwrap();
    chat.run_out();
    chat.settled();
    let running = chat.running();
    let [(reopened, _)] = running.as_slice() else {
        panic!("one process runs the conversation: {running:?}");
    };
    assert_eq!(*reopened, chat.chat.id, "a direct process keeps its ID");
    let handle = chat.handle(*reopened);
    assert_ne!(handle.permission_mode().as_deref(), Some("plan"));
    // While the move still ends, mail for that ID is no longer for the process
    // that had the mode.
    let courier = chat.continuations();
    let moving = |moving| courier.continuations().state().moving = moving;
    moving(Some(Moving {
        source: *reopened,
        turn: left,
        successor: None,
        closed: false,
        ends: false,
        wrote: false,
        done: Arc::default(),
    }));
    assert!(super::super::begin_courier_work(&chat.host, *reopened, &handle).is_none());
    moving(None);
    std::fs::remove_file(refusal).unwrap();
    let work = super::super::admit_chat_input(&chat.host, *reopened, &handle)
        .map_err(String::from)
        .unwrap();
    assert_eq!(handle.permission_mode().as_deref(), Some("plan"));
    work.finish(false);
    assert_eq!(chat.prompts().len(), 1);
}

/// A provider under `account` changes no permission mode while this is there.
fn refuse_modes(account: &Account) -> PathBuf {
    let refusal = account.resolved_home().unwrap().join("refuse-setting");
    std::fs::write(&refusal, "set_permission_mode").unwrap();
    refusal
}

impl Limited {
    fn choose_mode(&self, chat: TerminalId, mode: &str) {
        let handle = self.handle(chat);
        eventually("the provider becoming ready", || handle.is_ready());
        self.command(chat, Command::SetPermissionMode { mode: mode.into() });
        eventually("the mode changing", || {
            handle.permission_mode().as_deref() == Some(mode)
        });
    }

    fn scan_unless_moving(&self) {
        if !self.continuations().continuations().moving() {
            self.scan();
        }
    }
}

/// An agent someone asked for, whose account runs out during its second run.
struct LimitedAgent {
    chat: Limited,
    agent: AgentId,
}

impl LimitedAgent {
    /// Its first run ends well under the reader's default account, or under
    /// `account` where its owner named one.
    fn new(prepare: impl FnOnce(&Accounts, &mut Submit)) -> Self {
        let (host, mut request, root, accounts) = Limited::installation();
        // Out only once the agent is under way there.
        accounts.keep(&accounts.default, UsageStatus::Ok, 0.9);
        prepare(&accounts, &mut request);
        let courier = Some(Courier::start(&host).unwrap());
        let run = submitted(&host, request);
        assert_eq!(run_ended(&host, run.id).state, RunState::Succeeded);
        let agent = run.agent;
        let id = session(&host, agent);
        let chat = {
            let mut state = host.lock().unwrap();
            let record = state.chats.get_mut(&id).unwrap();
            // A window shows it.
            record.stream().subscribers.insert(WINDOW, false);
            record.current_session()
        };
        accounts.keep(&accounts.default, UsageStatus::Limited, 1.0);
        let chat = Limited {
            host,
            root,
            accounts,
            chat,
            conversation: OnceLock::new(),
            courier,
        };
        let history = chat.history(&chat.accounts.default);
        std::fs::create_dir_all(history.parent().unwrap()).unwrap();
        std::fs::write(history, "{}\n").unwrap();
        Self { chat, agent }
    }

    fn submit(&self, prompt: &str) -> RunId {
        submitted(&self.chat.host, follow_up(self.agent, prompt)).id
    }

    /// Runs out, and holds the decision about it back.
    fn stopped_and_undecided(&self) -> RunId {
        self.chat.hold(true);
        let run = self.submit("USAGE_LIMIT");
        eventually("the run being held", || self.is_held(run));
        run
    }

    fn is_held(&self, run: RunId) -> bool {
        self.registry(|registry| registry.agent_run_is_held(run).unwrap())
    }

    fn registry<T>(&self, read: impl FnOnce(&crate::host::model::Registry) -> T) -> T {
        read(&registry(&self.chat.host).unwrap().lock().unwrap())
    }

    /// Its owner learns that the limit stopped the run, which was asked
    /// nothing more.
    fn assert_failed_at_the_limit(&self, run: RunId) {
        let ended = run_ended(&self.chat.host, run);
        assert_eq!(ended.state, RunState::Failed, "{ended:?}");
        let said = ended.result.diagnostic.unwrap();
        assert!(said.contains("hit your weekly limit"), "{said}");
        assert_eq!(self.chat.prompts().len(), 2);
    }
}

fn follow_up(agent: AgentId, prompt: &str) -> Submit {
    Submit {
        name: None,
        destination: Destination::Existing(agent),
        prompt: prompt.into(),
        idempotency_key: prompt.into(),
    }
}

fn submitted(host: &SharedHost, request: Submit) -> Run {
    super::super::submit(host, &Authority::default(), request)
        .unwrap()
        .run
}

fn session(host: &SharedHost, agent: AgentId) -> TerminalId {
    let registry = registry(host).unwrap();
    let agent = registry.lock().unwrap().agent(agent).unwrap();
    agent.session.unwrap().id()
}

/// Its owner waits for one run, and that run is what goes on and ends. What
/// was asked of the agent after it still comes after it.
#[test]
fn an_agents_run_goes_on_under_an_account_with_room_as_the_same_run() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_goes_on_under_an_account_with_room_as_the_same_run").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    let next = agent.submit("and then this");
    agent.chat.scan();
    // Its owner asking again learns that it was sent, and sends it no more.
    let (again, start) = super::super::prompt(
        &agent.chat.host,
        &Authority::default(),
        follow_up(agent.agent, "USAGE_LIMIT"),
        false,
    )
    .unwrap();
    assert_eq!((again.run.id, again.created), (run, false));
    assert_eq!(start, Start::Sent { resumed: false });
    assert!(agent.is_held(run));
    assert_eq!(agent.chat.prompts().len(), 2);

    agent.chat.hold(false);
    let successor = agent.chat.assert_moved();
    assert_eq!(session(&agent.chat.host, agent.agent), successor);
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    assert_eq!(run_ended(&agent.chat.host, next).state, RunState::Succeeded);
    let prompts = agent.chat.prompts();
    let [_, _, on, then] = prompts.as_slice() else {
        panic!("each prompt is sent once: {prompts:?}");
    };
    assert!(
        on.contains("Continued on Work. Personal is out until ") && on.contains(chat::CARRY_ON),
        "{on}"
    );
    assert!(then.contains("and then this"), "{then}");
}

/// Nothing holds the decision back here, so it may be made before the run's
/// end is recorded.
#[test]
fn an_agents_run_goes_on_whichever_is_seen_first_its_end_or_the_limit() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_goes_on_whichever_is_seen_first_its_end_or_the_limit").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.submit("USAGE_LIMIT");
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    assert_eq!(agent.chat.prompts().len(), 3);
    agent.chat.assert_moved();
}

/// A move that arrives without asking for more leaves no run waiting to be
/// sent on later.
#[test]
fn an_interrupt_while_an_agent_moves_ends_its_run() {
    if isolated("host::agent_execution::continuation::tests::an_interrupt_while_an_agent_moves_ends_its_run").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("hold-initialize"), "").unwrap();
    });
    let run = agent.stopped_and_undecided();
    agent.chat.hold(false);
    let original = agent.chat.handle(agent.chat.chat.id);
    eventually("the original ending", || {
        agent.chat.scan_unless_moving();
        original.is_completed()
    });
    interrupted(&agent.chat.host, agent.chat.chat.id);
    std::fs::write(agent.chat.root.join("initialize-release"), "").unwrap();
    agent.assert_failed_at_the_limit(run);
    agent.chat.assert_moved();
    assert_eq!(agent.chat.prompts().len(), 2);
}

/// The owner is told at once where the agent can't go on, and can decide.
#[test]
fn an_agents_run_fails_where_it_must_keep_its_account() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_fails_where_it_must_keep_its_account").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|accounts, request| {
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.account = Some(accounts.default.id());
    });
    let run = agent.submit("USAGE_LIMIT");
    agent.assert_failed_at_the_limit(run);
    agent.chat.settled();
    agent.chat.assert_stays(2);
}

#[test]
fn an_agents_run_fails_where_every_account_is_out() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_fails_where_every_account_is_out").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    let run = agent.submit("USAGE_LIMIT");
    agent.assert_failed_at_the_limit(run);
    agent.chat.settled();
    agent.chat.assert_stays(2);
}

/// Taking back the prompt that carries a run on, as a Stop does while its
/// provider gets ready, doesn't make a run that already worked one that was
/// never sent.
#[test]
fn a_run_stopped_before_it_goes_on_keeps_what_the_limit_left() {
    if isolated("host::agent_execution::continuation::tests::a_run_stopped_before_it_goes_on_keeps_what_the_limit_left").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let host = &agent.chat.host;
    let run = agent.stopped_and_undecided();
    let control = host.lock().unwrap().control_gate.clone();
    let gate = super::super::agent_gate(host, agent.agent);
    let mut dispatch = gate.lock().unwrap();
    {
        // As its dispatcher does, once the conversation has another account.
        let registry = registry(host).unwrap();
        let mut registry = registry.lock().unwrap();
        let chat = agent.chat.chat.id;
        assert!(registry.carry_on_held_run(run, chat, "Go on").unwrap());
        let accepted = Accepted {
            agent: registry.agent(agent.agent).unwrap(),
            run: registry.agent_run(run).unwrap(),
            created: true,
        };
        assert!(registry.claim_agent_dispatch(&accepted, now()).unwrap());
    }
    *dispatch = Some(super::super::Undelivered {
        run,
        admission: Some(control.shared().retain(std::sync::Arc::clone(&control))),
    });
    assert!(super::super::withdraw_undelivered(host, &mut dispatch, Some(run)).unwrap());
    *dispatch = None;
    drop(dispatch);
    let ended = run_ended(host, run);
    assert_eq!(ended.state, RunState::Cancelled);
    let said = ended.result.diagnostic.unwrap();
    assert!(said.contains("hit your weekly limit"), "{said}");
    assert_eq!(agent.chat.prompts().len(), 2);
}

#[test]
fn an_owners_interrupt_ends_a_run_a_limit_stopped() {
    if isolated("host::agent_execution::continuation::tests::an_owners_interrupt_ends_a_run_a_limit_stopped").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    let reply = process(
        &agent.chat.host,
        Authority::default(),
        Operation::Control {
            agent: agent.agent,
            command: Control::Interrupt {
                including_subagents: false,
            },
        },
    )
    .unwrap();
    assert!(matches!(reply, Reply::Requests(requests) if requests.is_empty()));
    assert_eq!(run_ended(&agent.chat.host, run).state, RunState::Cancelled);
    agent.chat.hold(false);
    agent.chat.settled();
    agent.chat.assert_stays(2);
}

/// A person who writes to the agent decides what it does next.
#[test]
fn a_person_who_takes_an_agent_over_ends_its_limited_run() {
    if isolated("host::agent_execution::continuation::tests::a_person_who_takes_an_agent_over_ends_its_limited_run").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    agent.chat.prompt(agent.chat.chat.id, "something else");
    eventually("the message being read", || agent.chat.prompts().len() == 3);
    agent.chat.hold(false);
    agent.chat.scan();
    assert_eq!(run_ended(&agent.chat.host, run).state, RunState::Failed);
    agent.chat.settled();
    agent.chat.assert_stays(3);
}

/// The turn the person began there ran out as well. It is theirs, not the
/// run's, and goes on as in any conversation of theirs.
#[test]
fn a_persons_own_turn_goes_on_after_the_run_they_took_over_ended() {
    if isolated("host::agent_execution::continuation::tests::a_persons_own_turn_goes_on_after_the_run_they_took_over_ended").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    agent.chat.prompt(agent.chat.chat.id, "USAGE_LIMIT again");
    eventually("the message being read", || agent.chat.prompts().len() == 3);
    agent.chat.hold(false);
    assert_eq!(run_ended(&agent.chat.host, run).state, RunState::Failed);
    eventually("the person's turn going on", || {
        agent.chat.scan();
        agent.chat.prompts().len() == 4
    });
    agent.chat.assert_moved();
    let prompts = agent.chat.prompts();
    assert!(prompts[3].contains(chat::CARRY_ON), "{prompts:?}");
}

/// The next daemon doesn't host the conversation, and tells the owner so
/// rather than starting work nobody watches.
#[test]
fn a_run_held_when_its_daemon_ended_fails_at_the_limit() {
    if isolated("host::agent_execution::continuation::tests::a_run_held_when_its_daemon_ended_fails_at_the_limit").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    agent.chat.courier = None;
    crate::host::finish_chat_shutdown(&agent.chat.host).unwrap();
    assert!(agent.is_held(run));

    let (next, _, path) = fixture();
    crate::host::model::Registry::at(&path)
        .unwrap()
        .interrupt_unproven_agent_runs(now())
        .unwrap();
    let courier = Courier::start(&next).unwrap();
    agent.assert_failed_at_the_limit(run);
    drop(courier);
}

/// Sent on, but with its daemon gone before it went: the process it would go
/// in now may run with other permissions than the one it was in.
#[test]
fn a_run_sent_on_when_its_daemon_ended_does_not_start_in_another_process() {
    if isolated("host::agent_execution::continuation::tests::a_run_sent_on_when_its_daemon_ended_does_not_start_in_another_process").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    let chat = agent.chat.chat.id;
    agent.chat.courier = None;
    assert!(
        registry(&agent.chat.host)
            .unwrap()
            .lock()
            .unwrap()
            .carry_on_held_run(run, chat, "Go on")
            .unwrap()
    );
    crate::host::finish_chat_shutdown(&agent.chat.host).unwrap();

    let (next, _, path) = fixture();
    crate::host::model::Registry::at(&path)
        .unwrap()
        .interrupt_unproven_agent_runs(now())
        .unwrap();
    let courier = Courier::start(&next).unwrap();
    let ended = run_ended(&next, run);
    assert_eq!(ended.state, RunState::Failed, "{ended:?}");
    let said = ended.result.diagnostic.unwrap();
    assert!(said.contains("could not carry it on"), "{said}");
    assert_eq!(agent.chat.prompts().len(), 2);
    drop(courier);
}

/// What was queued before the limit was reached is refused as what is sent
/// after it, rather than used up on an account that is out.
#[test]
fn a_prompt_queued_behind_a_limited_run_is_not_sent_to_a_spent_account() {
    if isolated("host::agent_execution::continuation::tests::a_prompt_queued_behind_a_limited_run_is_not_sent_to_a_spent_account").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    let run = agent.stopped_and_undecided();
    let next = agent.submit("and then this");
    agent.chat.hold(false);
    agent.assert_failed_at_the_limit(run);
    let ended = run_ended(&agent.chat.host, next);
    assert_eq!(ended.state, RunState::Failed, "{ended:?}");
    let said = ended.result.diagnostic.unwrap();
    assert!(said.contains("the prompt was not sent"), "{said}");
    assert_eq!(agent.chat.prompts().len(), 2);
}

/// The account can have room again before anything moved the work: more was
/// bought, or its owner signed in to another.
#[test]
fn a_run_goes_on_where_it_was_once_no_limit_stops_it() {
    if isolated("host::agent_execution::continuation::tests::a_run_goes_on_where_it_was_once_no_limit_stops_it").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    let held = held_runs(&agent.chat.host).unwrap();
    let since = held[&agent.chat.chat.id].stopped_ms;
    let look = |at| {
        Continuations::default().settle_held(
            &agent.chat.host,
            &mut held.clone(),
            &BTreeMap::new(),
            at,
        )
    };
    let sure = after(since, RETRY);
    assert_eq!(look(since), Some(sure), "the limit may not have been read");
    assert!(agent.is_held(run));
    assert_eq!(look(sure), None);
    assert!(!agent.is_held(run));
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    let prompts = agent.chat.prompts();
    assert_eq!(prompts.len(), 3, "{prompts:?}");
    assert!(prompts[2].contains(chat::CARRY_ON), "{prompts:?}");
}

/// A person who reopens the conversation, as to move it, may give it other
/// settings, and has it in front of them. The run ends rather than start there
/// by itself.
#[test]
fn a_held_run_ends_once_its_conversation_has_another_process() {
    if isolated("host::agent_execution::continuation::tests::a_held_run_ends_once_its_conversation_has_another_process").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    let chat = agent.chat.chat.id;
    let mut held = held_runs(&agent.chat.host).unwrap();
    let waiting = held.get_mut(&chat).unwrap();
    // The one there now is idle and shows no limit, which is what lets a run
    // go on in the process it stopped in.
    waiting.session = TerminalId::new();
    let sure = after(waiting.stopped_ms, RETRY);
    let due =
        Continuations::default().settle_held(&agent.chat.host, &mut held, &BTreeMap::new(), sure);
    assert_eq!((due, held.len()), (None, 0));
    agent.assert_failed_at_the_limit(run);
}

/// Its owner is told that the run failed and may send the work again, so the
/// conversation doesn't go on with it by itself, however long it is looked at.
#[test]
fn a_run_ended_by_a_takeover_is_not_carried_on() {
    if isolated(
        "host::agent_execution::continuation::tests::a_run_ended_by_a_takeover_is_not_carried_on",
    )
    .is_some()
    {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    agent.chat.choose_mode(agent.chat.chat.id, "plan");
    agent.chat.hold(false);
    agent.assert_failed_at_the_limit(run);
    agent.chat.settled();
    agent.chat.assert_stays(2);
    // Its stop is seen anew where work in the background ends after it.
    let courier = agent.chat.continuations();
    courier.continuations().state().stops.clear();
    agent.chat.settled();
    agent.chat.assert_stays(2);
}

/// Only a conversation without a run is left with a refused message for the
/// person to send again.
#[test]
fn a_run_refused_before_it_began_moves_too() {
    if isolated(
        "host::agent_execution::continuation::tests::a_run_refused_before_it_began_moves_too",
    )
    .is_some()
    {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.submit("USAGE_LIMIT_BEFORE_TURN");
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    agent.chat.assert_moved();
    assert_eq!(agent.chat.prompts().len(), 3);
}

#[test]
fn a_held_run_ends_when_it_is_too_old_to_start_by_itself() {
    if isolated("host::agent_execution::continuation::tests::a_held_run_ends_when_it_is_too_old_to_start_by_itself").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    let held = held_runs(&agent.chat.host).unwrap();
    let limits = BTreeMap::from([(
        agent.chat.chat.id,
        UsageLimit {
            summary: "Claude weekly limit reached".into(),
            reset: None,
            resets_at: None,
        },
    )]);
    let look =
        |at| Continuations::default().settle_held(&agent.chat.host, &mut held.clone(), &limits, at);
    let last = after(held[&agent.chat.chat.id].stopped_ms, RECENT);
    assert_eq!(look(last), Some(last + 1));
    assert!(agent.is_held(run));
    assert_eq!(look(last + 1), None);
    agent.assert_failed_at_the_limit(run);
}

#[test]
fn a_run_ends_at_the_limit_where_nothing_would_decide_how_it_goes_on() {
    if isolated("host::agent_execution::continuation::tests::a_run_ends_at_the_limit_where_nothing_would_decide_how_it_goes_on").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    // Holds back the courier this daemon does have.
    agent.chat.hold(true);
    without_courier(&agent.chat.host);
    let run = agent.submit("USAGE_LIMIT");
    agent.assert_failed_at_the_limit(run);
}

#[test]
fn the_notice_names_accounts_only_as_the_reader_does() {
    let calendar = Calendar::now();
    assert_eq!(
        notice(Some("Work"), Some("Personal"), None, &calendar),
        "Continued on Work. Personal is out."
    );
    assert_eq!(
        notice(None, None, None, &calendar),
        "Continued on another account. The last one is out."
    );
}

#[test]
fn a_moved_conversation_is_told_only_the_settings_it_lost() {
    let had = Kept {
        model: Some("opus".into()),
        reasoning: Some("high".into()),
        permission_mode: Some("plan".into()),
    };
    assert!(had.commands(&had).is_empty());
    let shown = Kept {
        reasoning: None,
        ..had.clone()
    };
    assert!(matches!(
        had.commands(&shown).as_slice(),
        [Command::SetModel { model, reasoning: Some(reasoning) }]
            if model == "opus" && reasoning == "high"
    ));
    let shown = Kept {
        permission_mode: Some("default".into()),
        ..had.clone()
    };
    assert!(matches!(
        had.commands(&shown).as_slice(),
        [Command::SetPermissionMode { mode }] if mode == "plan"
    ));
    // What it never reported can't be asked for.
    let unknown = Kept {
        model: None,
        reasoning: None,
        permission_mode: None,
    };
    assert!(unknown.commands(&had).is_empty());
}
