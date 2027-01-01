//! A conversation that moves to another account, and what everyone else meets
//! while it does.
use super::{
    account_recovery::{GIVEN, REACHED, Reached},
    lost_agent_close_tests::{agent_open, close_agent, lost_agent},
    *,
};
use crate::{
    chat::{
        Command, Event,
        protocol::{Adapter, ProcessSpec, Step},
    },
    host::{
        agent_execution::continuation::choosing_mode,
        client::{control_gate, process_request},
    },
    model::LaunchRecipe,
};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
};

pub(super) const CONVERSATION: &str = "12345678-1234-4234-8234-123456789abc";

/// An idle Claude conversation hosted for client 1, and the session that takes
/// it over on another account.
pub(super) struct AccountMove {
    pub(super) host: SharedHost,
    pub(super) handle: Handle,
    pub(super) source: Session,
    pub(super) replacement: Session,
    pub(super) generation: u64,
    pub(super) original_home: PathBuf,
    pub(super) alternate_home: PathBuf,
    /// The conversation's history on its own account, and where it goes on the
    /// other.
    pub(super) transcript: PathBuf,
    pub(super) moved: PathBuf,
    /// Dropped in this order, also by a failing test.
    pub(super) _kept: (CloseOnDrop, tempfile::TempDir),
}

pub(super) struct CloseOnDrop(Handle);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        let _ = self.0.close();
    }
}

struct Idle {
    conversation: String,
    /// Ends by writing to the history, and to the other account's copy as
    /// another process would, when it is given both.
    ending: Option<(PathBuf, PathBuf)>,
    /// Holds back the mode chosen last, as background work holds one that
    /// needs a new process.
    waits: bool,
}

const WAIT: &str = "Claude waits for its background work. Choose another mode";

impl Drop for Idle {
    fn drop(&mut self) {
        if let Some((transcript, moved)) = &self.ending {
            use std::io::Write;
            writeln!(
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(transcript)
                    .unwrap(),
                "{{\"shutdown\":true}}"
            )
            .unwrap();
            std::fs::write(moved, "{\"conflict\":true}\n").unwrap();
        }
    }
}

impl Adapter for Idle {
    fn initialize(&mut self) -> Result<Step, String> {
        Ok(Step::default())
    }
    fn command(&mut self, command: Command) -> Result<Step, String> {
        match command {
            Command::SetModel { .. } => {}
            Command::SetPermissionMode { mode } => {
                self.waits = mode == "bypassPermissions";
                return Ok(Step {
                    events: vec![Event::PermissionMode(Some(mode))],
                    ..Step::default()
                });
            }
            // The turn stays open.
            Command::Prompt { .. } => {
                return Ok(Step {
                    events: vec![
                        Event::TurnStarted,
                        Event::Status {
                            busy: true,
                            detail: "Working".into(),
                        },
                    ],
                    ..Step::default()
                });
            }
            // Closing one with a turn open waits for its end.
            Command::Interrupt => {
                return Ok(Step {
                    events: vec![Event::Status {
                        busy: false,
                        detail: String::new(),
                    }],
                    ..Step::default()
                });
            }
            _ => return Err("No other work is issued by this fixture".into()),
        }
        Ok(Step {
            events: vec![Event::Session {
                id: self.conversation.clone(),
                title: Some("Changed".into()),
            }],
            ..Step::default()
        })
    }
    fn mode_pending(&self) -> bool {
        self.waits
    }
    fn mode_wait(&self) -> Option<String> {
        self.waits.then(|| WAIT.to_owned())
    }
    fn receive(&mut self, _: Value) -> Result<Step, String> {
        Ok(Step {
            events: vec![
                Event::Ready(true),
                Event::Session {
                    id: self.conversation.clone(),
                    title: None,
                },
            ],
            ..Step::default()
        })
    }
}

/// Hosts `session` for client 1 and waits until its conversation is confirmed.
fn open(host: &SharedHost, session: &Session, ending: Option<(PathBuf, PathBuf)>) -> Handle {
    let conversation = session.launch.session_id.clone().unwrap();
    let mut recipe = session.launch.recipe.clone();
    recipe.program = "/bin/cat".into();
    let spec = ProcessSpec::from(&recipe);
    let mut initial = Step {
        writes: vec![json!({"ready": true})],
        events: vec![
            Event::Ready(true),
            Event::Session {
                id: conversation.clone(),
                title: None,
            },
        ],
        ..Step::default()
    };
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let handle = Handle::start_owned(
        &host.services().chat_workers(),
        spec,
        Box::new(Idle {
            conversation,
            ending,
            waits: false,
        }),
        initial,
        store,
        session.clone(),
        Default::default(),
        None,
        |_| {},
    )
    .unwrap();
    let stream = crate::host::chat::presentation::ChatStream::shared(
        handle.clone(),
        uuid::Uuid::new_v4(),
        session,
        BTreeMap::from([(1, false)]),
        BTreeMap::new(),
    );
    host.lock().unwrap().chats.insert(
        session.id,
        Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: false,
            stream,
        },
    );
    crate::test_timing::eventually("the confirmed conversation", || {
        handle.confirmed_session_id().is_some()
    });
    handle
}

/// Sends `request` as client 1 does from its own connection. A move runs its
/// steps on the thread that asked for it, so this returns before it goes on.
fn meanwhile(host: &SharedHost, request: ClientRequest) -> Result<ServerResponse, ProtocolError> {
    let (sender, answer) = std::sync::mpsc::channel();
    let host = Arc::clone(host);
    std::thread::spawn(move || {
        let _ = sender.send(process_request(&host, 1, request).map(|(response, _, _)| response));
    });
    answer
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the request waited for the move")
}

impl AccountMove {
    /// With `conflict`, the other account gains a different copy of the history
    /// as the original closes.
    pub(super) fn new(conflict: bool) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().canonicalize().unwrap();
        let provider = directory.path().join("claude");
        std::fs::write(&provider, format!(r#"#!/bin/sh
[ ! -e "$CLAUDE_CONFIG_DIR/refuses" ] || exit 1
if [ -e "$CLAUDE_CONFIG_DIR/silent" ]; then
    while IFS= read -r frame; do :; done
    exit 0
fi
printf '%s\n' '{{"type":"system","subtype":"init","session_id":"{CONVERSATION}"}}'
while IFS= read -r frame; do
    case "$frame" in *'"type":"user"'*) printf '%s\n' "$frame" >> "$CLAUDE_CONFIG_DIR/messages" ;; esac
    request=$(printf '%s' "$frame" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
    case "$frame" in *'"subtype":"interrupt"'*) printf '%s\n' '{{"type":"result","uuid":"interrupted","subtype":"success","is_error":false,"terminal_reason":"aborted_streaming","session_id":"{CONVERSATION}"}}' ;; esac
    case "$frame" in *'"subtype":"set_permission_mode"'*)
        printf '%s\n' "$frame" >> "$CLAUDE_CONFIG_DIR/modes"
        if [ -e "$CLAUDE_CONFIG_DIR/refuses-modes" ]; then
            printf '{{"type":"control_response","response":{{"subtype":"error","request_id":"%s","error":"not now"}}}}\n' "$request"
            continue
        fi ;;
    esac
    if [ -n "$request" ]; then
        printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"commands":[],"models":[]}}}}}}\n' "$request"
    fi
done
"#)).unwrap();
        std::fs::set_permissions(&provider, std::fs::Permissions::from_mode(0o700)).unwrap();
        let original_home = directory.path().join("original");
        let alternate_home = directory.path().join("alternate");
        std::fs::create_dir_all(&alternate_home).unwrap();
        let project: String = cwd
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
        let history = PathBuf::from("projects")
            .join(project)
            .join(format!("{CONVERSATION}.jsonl"));
        let transcript = original_home.join(&history);
        let moved = alternate_home.join(&history);
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(&transcript, "{}\n").unwrap();
        let proof = HostSessionProof {
            host_session_id: "account-handoff".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let host = Arc::new(HostLock::new(HostState::new(proof.clone())));
        let source = Session {
            id: TerminalId::new(),
            owned_codex_listener: None,
            native_continuity: Default::default(),
            proof: Some(proof),
            terminal: None,
            launch: chat::Launch {
                provider: Provider::Claude,
                session_id: Some(CONVERSATION.into()),
                recipe: LaunchRecipe {
                    program: provider.to_str().unwrap().into(),
                    arguments: Vec::new(),
                    working_directory: cwd,
                    environment: BTreeMap::from([
                        ("HOME".into(), directory.path().to_str().unwrap().into()),
                        (
                            "CLAUDE_CONFIG_DIR".into(),
                            original_home.to_str().unwrap().into(),
                        ),
                        (crate::account::routing::AUTOMATIC_MARKER.into(), "1".into()),
                    ]),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            },
        };
        host.lock().unwrap().register_client(1);
        let handle = open(
            &host,
            &source,
            conflict.then(|| (transcript.clone(), moved.clone())),
        );
        let mut replacement = source.clone();
        replacement.id = TerminalId::new();
        replacement.proof = None;
        replacement.launch.recipe.environment.insert(
            "CLAUDE_CONFIG_DIR".into(),
            alternate_home.to_str().unwrap().into(),
        );
        let generation = handle.snapshot(None).unwrap().generation;
        Self {
            host,
            source,
            replacement,
            generation,
            original_home,
            alternate_home,
            transcript,
            moved,
            _kept: (CloseOnDrop(handle.clone()), directory),
            handle,
        }
    }

    /// The same for a Codex conversation, whose rollout starts with `meta`
    /// besides naming the thread.
    fn of_codex(meta: Value) -> Self {
        let mut chat = Self::new(false);
        for (session, home) in [
            (&mut chat.source, &chat.original_home),
            (&mut chat.replacement, &chat.alternate_home),
        ] {
            session.id = TerminalId::new();
            session.launch.provider = Provider::Codex;
            let environment = &mut session.launch.recipe.environment;
            environment.remove("CLAUDE_CONFIG_DIR");
            environment.insert("CODEX_HOME".into(), home.to_str().unwrap().into());
        }
        let history = PathBuf::from("sessions/2026/12/20")
            .join(format!("rollout-2026-12-20T10-00-00-{CONVERSATION}.jsonl"));
        chat.transcript = chat.original_home.join(&history);
        chat.moved = chat.alternate_home.join(&history);
        let mut payload = json!({"id": CONVERSATION, "history_mode": "paginated"});
        payload
            .as_object_mut()
            .unwrap()
            .extend(meta.as_object().unwrap().clone());
        std::fs::create_dir_all(chat.transcript.parent().unwrap()).unwrap();
        std::fs::write(
            &chat.transcript,
            format!("{}\n", json!({"type": "session_meta", "payload": payload})),
        )
        .unwrap();
        chat.handle = open(&chat.host, &chat.source, None);
        chat._kept.0 = CloseOnDrop(chat.handle.clone());
        chat.generation = chat.handle.snapshot(None).unwrap().generation;
        chat
    }

    /// The person picks `mode` in the original, then sends from what it shows.
    fn choose_mode(&mut self, mode: &str) {
        self.handle
            .command(Command::SetPermissionMode { mode: mode.into() })
            .unwrap();
        crate::test_timing::eventually("the chosen mode", || {
            self.handle.permission_mode().as_deref() == Some(mode)
        });
        self.generation = self.handle.snapshot(None).unwrap().generation;
    }

    fn request(&self) -> ClientRequest {
        ClientRequest::ChatRecoverAccount {
            source: self.source.clone(),
            replacement: self.replacement.clone(),
            idle_generation: Some(self.generation),
            execution_environment: Default::default(),
        }
    }

    /// Moves the conversation as a window asks for it, running `meet` at each
    /// step as someone else would act there. Returns the steps it reached too.
    fn run(
        &self,
        mut meet: impl FnMut(Reached) + 'static,
    ) -> (Result<ServerResponse, ProtocolError>, Vec<Reached>) {
        let steps = Rc::new(RefCell::new(Vec::new()));
        let reached = Rc::clone(&steps);
        REACHED.set(Some(Box::new(move |step| {
            reached.borrow_mut().push(step);
            meet(step);
        })));
        let response = process_request(&self.host, 1, self.request());
        REACHED.set(None);
        (
            response.map(|(response, _, _)| response),
            steps.borrow().clone(),
        )
    }

    fn assert_moved(&self, response: Result<ServerResponse, ProtocolError>) {
        let ServerResponse::ChatAttached { session, snapshot } = response.unwrap() else {
            panic!("the conversation was not opened on the other account")
        };
        assert_eq!(session.id, self.replacement.id);
        assert_eq!(snapshot.session_id.as_deref(), Some(CONVERSATION));
        assert_eq!(std::fs::read(&self.moved).unwrap(), b"{}\n");
        assert!(self.handle.is_completed());
        self.assert_unreserved();
        process(
            &self.host,
            1,
            ClientRequest::ChatClose {
                chat_id: session.id,
            },
        )
        .unwrap();
    }

    /// The original goes on with its turn as if nobody had asked.
    fn assert_working(&self) {
        assert!(!self.handle.is_idle());
        self.assert_untouched();
    }

    /// The original goes on as if nobody had asked.
    fn assert_untouched(&self) {
        assert!(!self.handle.is_completed());
        self.assert_unreserved();
        let state = self.host.lock().unwrap();
        assert!(!state.chats.contains_key(&self.replacement.id));
        assert!(
            state.chats[&self.source.id]
                .handle()
                .same_actor(&self.handle)
        );
        drop(state);
        let moved = self.moved.parent().unwrap();
        assert!(
            !moved.exists() || std::fs::read_dir(moved).unwrap().next().is_none(),
            "the copy of the history stayed behind"
        );
    }

    fn assert_unreserved(&self) {
        let state = self.host.lock().unwrap();
        assert!(state.chat_spawning.is_empty());
        assert!(state.account_moves.is_empty());
        assert!(state.retiring_providers.is_empty());
        drop(state);
        assert!(control_gate(&self.host).try_exclusive().is_some());
    }
}

const STEPS: [Reached; 4] = [
    Reached::Staging,
    Reached::Closing,
    Reached::Closed,
    Reached::Confirming,
];

/// Copying the history and opening it again take seconds. Whoever types, opens
/// a chat or stops the daemon then finds nobody at the control gate.
#[test]
fn the_slow_parts_of_a_move_hold_nobody_up() {
    let chat = AccountMove::new(false);
    let host = Arc::clone(&chat.host);
    let (response, steps) = chat.run(move |step| {
        if matches!(step, Reached::Staging | Reached::Confirming) {
            assert!(control_gate(&host).try_exclusive().is_some(), "{step:?}");
        }
    });
    assert_eq!(steps, STEPS);
    chat.assert_moved(response);
}

/// Its client has waited since it asked, so the new process gets what is left
/// of one limit for the whole switch, and any other conversation its own.
#[test]
fn a_moved_conversation_opens_within_what_its_client_has_left() {
    let chat = AccountMove::new(false);
    let host = Arc::clone(&chat.host);
    let (original, successor) = (chat.source.id, chat.replacement.id);
    let before = Instant::now();
    let mut first = None;
    let (response, steps) = chat.run(move |step| {
        let deadline = opening_deadline(&host, successor);
        assert!(deadline >= before + chat::ACCOUNT_SWITCH_LIMIT, "{step:?}");
        // Every step has the same one, however late it comes.
        assert_eq!(*first.get_or_insert(deadline), deadline, "{step:?}");
        assert!(
            deadline <= Instant::now() + chat::ACCOUNT_SWITCH_LIMIT,
            "{step:?}"
        );
        let other = opening_deadline(&host, original);
        assert!(other > Instant::now() + OPENING_SAVED - Duration::from_secs(5));
    });
    assert_eq!(steps, STEPS);
    chat.assert_moved(response);
    let state = chat.host.lock().unwrap();
    assert!(state.account_move_deadlines.is_empty());
}

/// A switch that waited long before the original closed answers in the time
/// its client still has. The conversation keeps the mode it is owed, so what
/// the person sends once it opens again runs in that one.
#[test]
fn a_switch_out_of_time_answers_and_still_owes_the_permission_mode() {
    let mut chat = AccountMove::new(false);
    chat.choose_mode("plan");
    std::fs::write(chat.alternate_home.join("silent"), "").unwrap();
    let after_close = chat::ACCOUNT_SWITCH_LIMIT - crate::host::client::ACCOUNT_SWITCH_PATIENCE;
    let asked = Instant::now();
    let failure = recover_account(
        &chat.host,
        1,
        chat.source.clone(),
        chat.replacement.clone(),
        Some(AutomaticSwitch {
            generation: chat.generation,
            shared: None,
            until: asked + Duration::from_secs(1) - after_close,
            withdrawn: &|| false,
            chosen: false,
            keeps_settings: true,
            carried_queue: None,
        }),
        Default::default(),
    )
    .unwrap_err();
    assert!(
        asked.elapsed() < OPENING_MOVED,
        "it took the whole of another step's time"
    );
    assert_ne!(failure.code, ProtocolErrorCode::NotAdmitted, "{failure:?}");
    assert!(chat.handle.is_completed());
    chat.assert_unreserved();

    let mut again = chat.source.clone();
    again.id = TerminalId::new();
    again.proof = None;
    let id = again.id;
    start(&chat.host, 1, again, None, false, None, Default::default()).unwrap();
    let reopened = chat.host.lock().unwrap().chats[&id].handle();
    crate::test_timing::eventually("the reopened conversation", || reopened.is_ready());
    send(&chat.host, id).unwrap();
    assert_eq!(reopened.permission_mode().as_deref(), Some("plan"));
    reopened.close().unwrap();
}

/// Only the conversation that moves waits, also between its two processes.
#[test]
fn other_panes_take_input_at_every_step_of_a_move() {
    let chat = AccountMove::new(false);
    let host = Arc::clone(&chat.host);
    let shell = TerminalId::new();
    let worker = crate::terminal::RenderStreamFixture::new(|_| {});
    host.lock()
        .unwrap()
        .finish_spawn(
            1,
            crate::terminal_ipc::TerminalDescriptor::relaunchable(
                shell,
                chat.source.launch.recipe.clone(),
                None,
            )
            .session,
            worker.handle.clone(),
            false,
        )
        .unwrap();
    // One for each step, so that each prompt starts a turn.
    let others = STEPS.map(|step| {
        let mut other = chat.source.clone();
        other.id = TerminalId::new();
        other.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        let handle = CloseOnDrop(open(&host, &other, None));
        (step, other.id, handle)
    });
    let (response, steps) = chat.run(move |step| {
        let queued = worker.queued_commands();
        meanwhile(
            &host,
            ClientRequest::Input {
                terminal_id: shell,
                bytes: b"ls\n".to_vec(),
            },
        )
        .unwrap_or_else(|error| panic!("{step:?}: {error:?}"));
        assert_eq!(worker.queued_commands(), queued + 1, "{step:?}");
        let (_, chat_id, other) = others.iter().find(|(at, ..)| *at == step).unwrap();
        meanwhile(
            &host,
            ClientRequest::ChatCommand {
                chat_id: *chat_id,
                command: Command::Prompt {
                    text: "Carry on".into(),
                    attachments: Vec::new(),
                    mode: chat::PromptMode::Send,
                },
            },
        )
        .unwrap_or_else(|error| panic!("{step:?}: {error:?}"));
        crate::test_timing::eventually("the other turn starting", || !other.0.is_idle());
    });
    assert_eq!(steps, STEPS);
    chat.assert_moved(response);
}

/// A move uses the slot its conversation already has, so it goes through on a
/// daemon that has none to spare, and gives nobody else one meanwhile.
#[test]
fn a_move_needs_no_second_slot() {
    let chat = AccountMove::new(false);
    chat.host.lock().unwrap().native_chat_capacity = 1;
    let host = Arc::clone(&chat.host);
    let (response, steps) = chat.run(move |step| {
        let state = host.lock().unwrap();
        assert_eq!(capacity::usage(&state), 1, "{step:?}");
        assert!(capacity::require_available(&state).is_err(), "{step:?}");
    });
    assert_eq!(steps, STEPS);
    chat.assert_moved(response);
}

/// A conversation keeps the account picked for it, until the person picks
/// another. Their window says so in what the conversation is to go on with.
#[test]
fn a_conversation_leaves_the_account_picked_for_it_only_when_told_to() {
    use crate::account::routing::Hold;
    let mut chat = AccountMove::new(false);
    chat.source.id = TerminalId::new();
    Hold::Pinned.record(&mut chat.source.launch.recipe);
    chat.handle = open(&chat.host, &chat.source, None);
    chat._kept.0 = CloseOnDrop(chat.handle.clone());
    chat.generation = chat.handle.snapshot(None).unwrap().generation;
    let (refused, _) = chat.run(|_| {});
    let refused = refused.unwrap_err();
    assert_eq!(refused.code, ProtocolErrorCode::NotAdmitted, "{refused:?}");
    chat.assert_untouched();

    Hold::Pinned.record(&mut chat.replacement.launch.recipe);
    let (moved, _) = chat.run(|_| {});
    chat.assert_moved(moved);
}

/// Whoever takes a switch back can use the conversation at once, so one taken
/// back in time never reserves it.
#[test]
fn a_switch_taken_back_before_it_starts_reserves_nothing() {
    let chat = AccountMove::new(false);
    let steps = Rc::new(RefCell::new(Vec::new()));
    let reached = Rc::clone(&steps);
    REACHED.set(Some(Box::new(move |step| reached.borrow_mut().push(step))));
    let refused = recover_account(
        &chat.host,
        1,
        chat.source.clone(),
        chat.replacement.clone(),
        Some(AutomaticSwitch {
            generation: chat.generation,
            shared: None,
            until: Instant::now() + Duration::from_secs(5),
            withdrawn: &|| true,
            chosen: false,
            keeps_settings: true,
            carried_queue: None,
        }),
        Default::default(),
    )
    .unwrap_err();
    REACHED.set(None);
    assert_eq!(refused.code, ProtocolErrorCode::NotAdmitted);
    assert_eq!(*steps.borrow(), []);
    chat.assert_untouched();
}

/// Between its two processes a conversation has no live owner that would keep
/// another one out.
#[test]
fn nothing_else_opens_a_conversation_between_its_accounts() {
    let chat = AccountMove::new(false);
    let host = Arc::clone(&chat.host);
    let source = chat.source.clone();
    let (response, steps) = chat.run(move |step| {
        if step != Reached::Closed {
            return;
        }
        host.lock().unwrap().register_client(2);
        let mut another = source.clone();
        another.id = TerminalId::new();
        another.proof = None;
        for session in [another, source.clone()] {
            let refused =
                start(&host, 2, session, None, false, None, Default::default()).unwrap_err();
            assert!(refused.retryable, "{refused:?}");
            assert!(refused.message.contains("already starting"), "{refused:?}");
        }
        let refused = process(
            &host,
            2,
            ClientRequest::ChatResumeDirect {
                source: source.clone(),
                execution_environment: Default::default(),
            },
        )
        .unwrap_err();
        assert!(refused.message.contains("is changing"), "{refused:?}");
    });
    assert_eq!(steps, STEPS);
    chat.assert_moved(response);
}

/// A window whose answer was lost looks for the conversation on its new
/// account. Until the move has ended, the process there may still be closed
/// again, and lacks the settings the conversation had.
#[test]
fn a_moved_conversation_is_attached_only_once_its_move_has_ended() {
    let chat = AccountMove::new(false);
    let host = Arc::clone(&chat.host);
    let mut moved = chat.replacement.clone();
    moved.proof = chat.source.proof.clone();
    let (response, steps) = chat.run(move |step| {
        if step != Reached::Confirming {
            return;
        }
        host.lock().unwrap().register_client(2);
        let session = moved.clone();
        let refused = process(&host, 2, ClientRequest::ChatAttach { session }).unwrap_err();
        assert!(refused.retryable, "{refused:?}");
        assert!(
            refused.message.contains("ownership is changing"),
            "{refused:?}"
        );
    });
    assert_eq!(steps, STEPS);
    let Ok(ServerResponse::ChatAttached { session, .. }) = &response else {
        panic!("the conversation was not opened on the other account")
    };
    let session = session.clone();
    process(&chat.host, 1, ClientRequest::ChatAttach { session }).unwrap();
    chat.assert_moved(response);
}

/// An update hands every conversation over as it finds it. One between its two
/// processes is neither running nor stopped, so the update asks again.
#[test]
fn an_update_waits_for_a_move() {
    let chat = AccountMove::new(false);
    let host = Arc::clone(&chat.host);
    let (response, steps) = chat.run(move |step| {
        if matches!(step, Reached::Closing | Reached::Closed) {
            return;
        }
        let capability = host
            .lock()
            .unwrap()
            .shutdown_preflight(Instant::now())
            .unwrap()
            .capability;
        let refused = process_request(
            &host,
            2,
            ClientRequest::PrepareUpgrade {
                capability,
                relaunch_agents: false,
            },
        )
        .unwrap_err();
        assert!(refused.is_daemon_busy(), "{step:?}: {refused:?}");
    });
    assert_eq!(steps, STEPS);
    chat.assert_moved(response);
}

/// Someone else still writing to the original learns at once that it is
/// changing accounts, or has closed, and keeps no lock its agent needs to
/// follow the conversation.
#[test]
fn input_for_a_conversation_changing_accounts_is_refused_at_once() {
    let chat = AccountMove::new(false);
    let host = Arc::clone(&chat.host);
    let id = chat.source.id;
    let (response, steps) = chat.run(move |step| {
        let refused = process(
            &host,
            1,
            ClientRequest::ChatCommand {
                chat_id: id,
                command: Command::Prompt {
                    text: "One more thing".into(),
                    attachments: Vec::new(),
                    mode: chat::PromptMode::Send,
                },
            },
        )
        .unwrap_err();
        assert!(
            !refused.message.contains("still pausing"),
            "{step:?}: {refused:?}"
        );
        assert_eq!(
            refused.message.contains("is changing accounts"),
            matches!(step, Reached::Staging | Reached::Closing),
            "{step:?}: {refused:?}"
        );
    });
    assert_eq!(steps, STEPS);
    chat.assert_moved(response);
}

/// A window sends the message that asked for the move once the conversation is
/// on its new account. The provider there gets it, once.
#[test]
fn a_message_sent_after_a_move_reaches_the_new_accounts_provider_once() {
    let chat = AccountMove::new(false);
    let (response, _) = chat.run(|_| {});
    assert!(matches!(
        response.unwrap(),
        ServerResponse::ChatAttached { .. }
    ));
    let successor = chat.replacement.id;
    let handle = chat.host.lock().unwrap().chats[&successor].handle();
    crate::test_timing::eventually("the new provider becoming ready", || handle.is_ready());
    process(
        &chat.host,
        1,
        ClientRequest::ChatCommand {
            chat_id: successor,
            command: Command::Prompt {
                text: "One more thing".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            },
        },
    )
    .unwrap();
    let messages = |home: &Path| {
        std::fs::read_to_string(home.join("messages"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    crate::test_timing::eventually("the message arriving", || {
        !messages(&chat.alternate_home).is_empty()
    });
    // Whatever was written to the provider is read before it ends.
    handle.close().unwrap();
    let arrived = messages(&chat.alternate_home);
    assert_eq!(arrived.len(), 1, "{arrived:?}");
    assert!(arrived[0].contains("One more thing"), "{arrived:?}");
    assert!(chat.handle.is_completed());
}

fn send(host: &SharedHost, chat_id: TerminalId) -> Result<ServerResponse, ProtocolError> {
    let command = Command::Prompt {
        text: "One more thing".into(),
        attachments: Vec::new(),
        mode: chat::PromptMode::Send,
    };
    process_request(host, 1, ClientRequest::ChatCommand { chat_id, command })
        .map(|(response, _, _)| response)
}

/// The process on the other account starts with what the conversation was
/// launched with, which can allow more than the person has let it since.
#[test]
fn a_move_keeps_the_permission_mode_chosen_since_the_launch() {
    let mut chat = AccountMove::new(false);
    chat.choose_mode("plan");
    let (response, steps) = chat.run(|_| {});
    assert_eq!(steps, STEPS);
    let ServerResponse::ChatAttached { session, snapshot } = response.unwrap() else {
        panic!("the conversation was not opened on the other account")
    };
    // The window sends what the person typed only once it sees this.
    assert_eq!(snapshot.permission_mode.as_deref(), Some("plan"));
    send(&chat.host, session.id).unwrap();
    crate::test_timing::eventually("the message arriving", || {
        chat.alternate_home.join("messages").exists()
    });
    let successor = chat.host.lock().unwrap().chats[&session.id].handle();
    successor.close().unwrap();
}

/// The original never took the mode, but the person chose it.
#[test]
fn a_move_gives_a_narrower_mode_the_original_never_took() {
    let chat = AccountMove::new(false);
    drop(choosing_mode(&chat.host, chat.source.id, "plan").unwrap());
    assert_ne!(chat.handle.permission_mode().as_deref(), Some("plan"));
    let (response, _) = chat.run(|_| {});
    let ServerResponse::ChatAttached { session, snapshot } = response.unwrap() else {
        panic!("the conversation was not opened on the other account")
    };
    assert_eq!(snapshot.permission_mode.as_deref(), Some("plan"));
    let successor = chat.host.lock().unwrap().chats[&session.id].handle();
    successor.close().unwrap();
}

/// An agent that plans in the first turn on the other account goes on planning:
/// the mode the conversation brought is older than that.
#[test]
fn a_mode_the_agent_enters_after_a_move_is_not_set_back() {
    let mut chat = AccountMove::new(false);
    chat.choose_mode("acceptEdits");
    let host = Arc::clone(&chat.host);
    let id = chat.replacement.id;
    // The mode is still held here, which is as early as a turn can begin.
    GIVEN.set(Some(Box::new(move || {
        let successor = host.lock().unwrap().chats[&id].handle();
        assert_eq!(successor.permission_mode().as_deref(), Some("acceptEdits"));
        // As the agent does it, which nobody chose.
        let plan = Command::SetPermissionMode {
            mode: "plan".into(),
        };
        successor.command(plan).unwrap();
        crate::test_timing::eventually("the agent planning", || {
            successor.permission_mode().as_deref() == Some("plan")
        });
        send(&host, id).unwrap();
    })));
    let (response, _) = chat.run(|_| {});
    assert!(GIVEN.take().is_none(), "nothing was given");
    let ServerResponse::ChatAttached { session, snapshot } = response.unwrap() else {
        panic!("the conversation was not opened on the other account")
    };
    assert_eq!(snapshot.permission_mode.as_deref(), Some("plan"));
    crate::test_timing::eventually("the message arriving", || {
        chat.alternate_home.join("messages").exists()
    });
    let successor = chat.host.lock().unwrap().chats[&session.id].handle();
    assert_eq!(successor.permission_mode().as_deref(), Some("plan"));
    // Whatever was written to the provider is read before it ends.
    successor.close().unwrap();
    let modes = std::fs::read_to_string(chat.alternate_home.join("modes")).unwrap();
    let modes: Vec<_> = modes.lines().collect();
    assert_eq!(modes.len(), 2, "the older mode was set again: {modes:?}");
    assert!(modes[0].contains("acceptEdits"), "{modes:?}");
    assert!(modes[1].contains("plan"), "{modes:?}");
}

/// A process from an earlier version can show a mode only after the person went
/// back to the one before.
#[test]
fn a_move_keeps_the_last_choice_while_an_earlier_one_shows() {
    let mut chat = AccountMove::new(false);
    chat.choose_mode("manual");
    for mode in ["acceptEdits", "manual"] {
        drop(choosing_mode(&chat.host, chat.source.id, mode).unwrap());
    }
    // The provider gets to the first of the two.
    chat.choose_mode("acceptEdits");
    let (response, _) = chat.run(|_| {});
    let ServerResponse::ChatAttached { session, snapshot } = response.unwrap() else {
        panic!("the conversation was not opened on the other account")
    };
    assert_eq!(snapshot.permission_mode.as_deref(), Some("manual"));
    let successor = chat.host.lock().unwrap().chats[&session.id].handle();
    successor.close().unwrap();
}

/// The person can do nothing about the mode there yet, but wait.
#[test]
fn a_message_sent_before_the_settings_arrive_is_told_of_the_move() {
    let mut chat = AccountMove::new(false);
    chat.choose_mode("manual");
    let host = Arc::clone(&chat.host);
    let id = chat.replacement.id;
    let (response, steps) = chat.run(move |step| {
        if step == Reached::Confirming {
            let successor = host.lock().unwrap().chats[&id].handle();
            crate::test_timing::eventually("the new provider becoming ready", || {
                successor.is_ready()
            });
            let refused = send(&host, id).unwrap_err();
            assert!(
                refused.message.contains("is changing accounts"),
                "{refused:?}"
            );
        }
    });
    assert_eq!(steps, STEPS);
    chat.assert_moved(response);
}

/// Where the new process doesn't take the mode, nothing the person sends runs
/// in the one it was launched with.
#[test]
fn a_message_waits_while_the_chosen_permission_mode_is_missing_after_a_move() {
    let mut chat = AccountMove::new(false);
    chat.choose_mode("plan");
    let refuses = chat.alternate_home.join("refuses-modes");
    std::fs::write(&refuses, "").unwrap();
    let (response, _) = chat.run(|_| {});
    let ServerResponse::ChatAttached { session, snapshot } = response.unwrap() else {
        panic!("the conversation was not opened on the other account")
    };
    assert_ne!(snapshot.permission_mode.as_deref(), Some("plan"));
    let refused = send(&chat.host, session.id).unwrap_err();
    assert!(
        refused.message.contains("Choose a permission mode"),
        "{refused:?}"
    );
    let messages = chat.alternate_home.join("messages");
    assert!(!messages.exists(), "the message ran in another mode");

    std::fs::remove_file(refuses).unwrap();
    send(&chat.host, session.id).unwrap();
    crate::test_timing::eventually("the message arriving", || messages.exists());
    let successor = chat.host.lock().unwrap().chats[&session.id].handle();
    assert_eq!(successor.permission_mode().as_deref(), Some("plan"));
    successor.close().unwrap();
}

/// An original that isn't left is owed nothing: the person can choose another
/// mode there, or approve a plan that does.
#[test]
fn a_move_that_is_refused_leaves_the_permission_mode_to_the_original() {
    let mut chat = AccountMove::new(false);
    chat.choose_mode("plan");
    let handle = chat.handle.clone();
    let (response, steps) = chat.run(move |step| {
        if step == Reached::Closing {
            let another = Command::SetModel {
                model: "another".into(),
                reasoning: None,
            };
            handle.command(another).unwrap();
        }
    });
    assert_eq!(steps, STEPS[..2]);
    assert_eq!(response.unwrap_err().code, ProtocolErrorCode::NotAdmitted);
    chat.choose_mode("manual");
    send(&chat.host, chat.source.id).unwrap();
    assert_eq!(chat.handle.permission_mode().as_deref(), Some("manual"));
}

/// A mode that waits for background work can wait long, so the refusal names
/// what it waits for and what lets the move go through.
#[test]
fn a_move_refused_for_a_mode_that_waits_says_what_it_waits_for() {
    let mut chat = AccountMove::new(false);
    chat.choose_mode("bypassPermissions");
    let (response, steps) = chat.run(|_| {});
    assert_eq!(steps, STEPS[..2]);
    let refusal = response.unwrap_err();
    assert_eq!(refusal.code, ProtocolErrorCode::NotAdmitted);
    assert!(refusal.message.contains(WAIT), "{refusal:?}");
    chat.assert_untouched();

    chat.choose_mode("manual");
    let (response, steps) = chat.run(|_| {});
    assert_eq!(steps, STEPS);
    chat.assert_moved(response);
}

/// Starts a turn that stays open.
fn work(handle: &Handle) {
    handle
        .command(Command::Prompt {
            text: "Carry on".into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        })
        .unwrap();
    crate::test_timing::eventually("the turn starting", || !handle.is_idle());
}

/// Closing the original would end the turn and whatever tool it runs.
#[test]
fn a_move_leaves_a_conversation_whose_turn_is_running() {
    let mut chat = AccountMove::new(false);
    work(&chat.handle);
    // Whoever asks has seen the turn, so only the turn itself refuses.
    chat.generation = chat.handle.snapshot(None).unwrap().generation;
    let (response, steps) = chat.run(|_| {});
    let refused = response.unwrap_err();
    assert_eq!(steps, STEPS[..2], "{refused:?}");
    assert_eq!(refused.code, ProtocolErrorCode::NotAdmitted, "{refused:?}");
    assert!(refused.message.contains("busy"), "{refused:?}");
    chat.assert_working();
}

/// A turn can start by itself after the last look, such as when a background
/// task ends. The original goes on with it, and is not reported as lost.
#[test]
fn a_move_leaves_a_conversation_whose_turn_starts_just_before_the_close() {
    let chat = AccountMove::new(false);
    let handle = chat.handle.clone();
    let (response, steps) = chat.run(move |step| {
        if step == Reached::Closing {
            work(&handle);
        }
    });
    let refused = response.unwrap_err();
    assert_eq!(steps, STEPS[..2], "{refused:?}");
    assert_eq!(refused.code, ProtocolErrorCode::NotAdmitted, "{refused:?}");
    chat.assert_working();
}

#[test]
fn a_move_leaves_a_conversation_whose_turn_starts_while_its_history_is_copied() {
    let chat = AccountMove::new(false);
    let handle = chat.handle.clone();
    let (response, steps) = chat.run(move |_| work(&handle));
    let refused = response.unwrap_err();
    assert_eq!(steps, STEPS[..1], "{refused:?}");
    assert_eq!(refused.code, ProtocolErrorCode::NotAdmitted, "{refused:?}");
    chat.assert_working();
}

/// A prompt on its way to the original when it was reserved is not left behind.
#[test]
fn a_move_leaves_a_conversation_whose_input_is_on_its_way() {
    let chat = AccountMove::new(false);
    let submitted = Rc::new(RefCell::new(Some(
        crate::host::agent_execution::begin_work(&chat.host, chat.source.id, &chat.handle),
    )));
    let (response, steps) = chat.run(|_| {});
    let refused = response.unwrap_err();
    assert_eq!(steps, STEPS[..1]);
    assert_eq!(refused.code, ProtocolErrorCode::NotAdmitted);
    assert!(refused.message.contains("work under way"), "{refused:?}");
    chat.assert_untouched();
    submitted.take().unwrap().finish(false);
    let (response, _) = chat.run(|_| {});
    chat.assert_moved(response);
}

/// The settings the move would take along are those it was chosen with.
#[test]
fn a_model_chosen_while_the_history_is_copied_keeps_the_original() {
    let chat = AccountMove::new(false);
    let host = Arc::clone(&chat.host);
    let id = chat.source.id;
    let (response, steps) = chat.run(move |_| {
        process(
            &host,
            1,
            ClientRequest::ChatCommand {
                chat_id: id,
                command: Command::SetModel {
                    model: "another".into(),
                    reasoning: None,
                },
            },
        )
        .unwrap();
    });
    assert_eq!(steps, STEPS[..1]);
    assert_eq!(response.unwrap_err().code, ProtocolErrorCode::NotAdmitted);
    chat.assert_untouched();
}

/// What follows a turn's end can come as late as the close itself. The
/// original declines it whole, so the refusal says nothing changed and the
/// move can be asked for again from what the conversation shows now.
#[test]
fn a_change_just_before_the_close_leaves_the_original_to_be_asked_again() {
    let mut chat = AccountMove::new(false);
    let host = Arc::clone(&chat.host);
    let id = chat.source.id;
    let (response, steps) = chat.run(move |step| {
        if step == Reached::Closing {
            process(
                &host,
                1,
                ClientRequest::ChatCommand {
                    chat_id: id,
                    command: Command::SetModel {
                        model: "another".into(),
                        reasoning: None,
                    },
                },
            )
            .unwrap();
        }
    });
    assert_eq!(steps, STEPS[..2]);
    let refused = response.unwrap_err();
    assert_eq!(refused.code, ProtocolErrorCode::NotAdmitted, "{refused:?}");
    assert_eq!(refused.message, chat::failure::ACCOUNT_SWITCH_OUTDATED);
    chat.assert_untouched();

    // Asked from the same state it is out of date before anything is copied.
    let (response, steps) = chat.run(|_| {});
    assert_eq!(steps, []);
    let refused = response.unwrap_err();
    assert_eq!(refused.code, ProtocolErrorCode::NotAdmitted, "{refused:?}");
    assert_eq!(refused.message, chat::failure::ACCOUNT_SWITCH_OUTDATED);
    chat.assert_untouched();

    chat.generation = chat.handle.snapshot(None).unwrap().generation;
    let (response, steps) = chat.run(|_| {});
    assert_eq!(steps, STEPS);
    chat.assert_moved(response);
}

/// Codex would go on without what another file holds and say nothing, so the
/// move is refused while the original still runs.
#[test]
fn a_move_leaves_a_codex_conversation_whose_history_is_not_all_in_one_file() {
    let whole = AccountMove::of_codex(json!({}));
    let revision = whole.transcript.with_file_name(format!(
        "rollout-2026-12-20T11-00-00-{CONVERSATION}_{}.jsonl",
        uuid::Uuid::new_v4()
    ));
    std::fs::copy(&whole.transcript, revision).unwrap();
    let branch = AccountMove::of_codex(json!({"history_base": {
        "thread_id": uuid::Uuid::new_v4(), "end_ordinal_exclusive": 2, "end_byte_offset": 100
    }}));
    for chat in [whole, branch] {
        let (response, steps) = chat.run(|_| {});
        assert_eq!(steps, [Reached::Staging]);
        let refused = response.unwrap_err();
        assert_eq!(refused.code, ProtocolErrorCode::NotAdmitted, "{refused:?}");
        assert!(
            refused.message.contains("stays on its original account"),
            "{refused:?}"
        );
        chat.assert_untouched();
    }
}

/// Two windows can ask for the same move.
#[test]
fn a_conversation_changes_accounts_once_at_a_time() {
    let chat = AccountMove::new(false);
    let host = Arc::clone(&chat.host);
    let again = chat.request();
    let (response, steps) = chat.run(move |step| {
        // The first move runs on this thread, and its steps with it.
        let host = Arc::clone(&host);
        let again = again.clone();
        std::thread::spawn(move || {
            assert!(process_request(&host, 1, again).is_err(), "{step:?}");
        })
        .join()
        .unwrap();
    });
    assert_eq!(steps, STEPS);
    chat.assert_moved(response);
}

/// Between its two processes an agent has none a close could end. Closing it
/// then would leave the next one running for nobody.
#[test]
fn an_agent_is_closed_before_or_after_it_changes_accounts() {
    let chat = AccountMove::new(false);
    let directory = &chat.source.launch.recipe.working_directory;
    let registry =
        super::super::model::Registry::at(&directory.join("account-move.sqlite")).unwrap();
    chat.host
        .services()
        .set_execution_registry(Some(Arc::new(std::sync::Mutex::new(registry))));
    let agent = lost_agent(&chat.host, directory, &chat.source).agent.id;
    let host = Arc::clone(&chat.host);
    let (response, steps) = chat.run(move |step| {
        let refused = close_agent(&host, agent).unwrap_err();
        assert!(
            refused.contains("is changing accounts"),
            "{step:?}: {refused}"
        );
        assert!(agent_open(&host, agent), "{step:?}");
    });
    response.unwrap();
    assert_eq!(steps, STEPS);
    chat.assert_unreserved();
    let successor = chat.host.lock().unwrap().chats[&chat.replacement.id].handle();
    assert!(!successor.is_completed());
    close_agent(&chat.host, agent).unwrap();
    assert!(successor.is_completed());
    assert!(!agent_open(&chat.host, agent));
}

/// The other account's provider can fail to open the conversation. It is still
/// there on its own account.
#[test]
fn a_successor_that_ends_at_once_leaves_the_original_to_open_again() {
    let chat = AccountMove::new(false);
    std::fs::write(chat.alternate_home.join("refuses"), "").unwrap();
    let (response, _) = chat.run(|_| {});
    assert!(response.is_err());
    assert!(chat.handle.is_completed());
    chat.assert_unreserved();
    let state = chat.host.lock().unwrap();
    let successor = state.chats.get(&chat.replacement.id);
    assert!(successor.is_none_or(|record| record.handle().is_completed()));
    drop(state);
    assert_eq!(std::fs::read(&chat.transcript).unwrap(), b"{}\n");
    let mut again = chat.source.clone();
    again.id = TerminalId::new();
    again.proof = None;
    let id = again.id;
    start(&chat.host, 1, again, None, false, None, Default::default()).unwrap();
    process(&chat.host, 1, ClientRequest::ChatClose { chat_id: id }).unwrap();
}

/// Whoever asked for the move can take it back while the history is copied.
#[test]
fn a_move_withdrawn_before_the_close_changes_nothing() {
    let chat = AccountMove::new(false);
    let withdrawn = Rc::new(Cell::new(false));
    let withdraw = Rc::clone(&withdrawn);
    REACHED.set(Some(Box::new(move |_| withdraw.set(true))));
    let gate = control_gate(&chat.host);
    let refused = recover_account(
        &chat.host,
        1,
        chat.source.clone(),
        chat.replacement.clone(),
        Some(AutomaticSwitch {
            generation: chat.generation,
            shared: Some(gate.shared()),
            until: Instant::now() + Duration::from_secs(30),
            withdrawn: &|| withdrawn.get(),
            chosen: false,
            keeps_settings: true,
            carried_queue: None,
        }),
        Default::default(),
    )
    .unwrap_err();
    REACHED.set(None);
    assert!(withdrawn.get(), "the move never copied the history");
    assert_eq!(refused.code, ProtocolErrorCode::NotAdmitted);
    chat.assert_untouched();
}

/// What the move asked first can change while it is outside the gate. Only
/// Linux reopens a workspace beside a running daemon.
#[cfg(target_os = "linux")]
#[test]
fn a_move_asks_again_after_copying_the_history() {
    let chat = AccountMove::new(false);
    let host = Arc::clone(&chat.host);
    let (response, steps) = chat.run(move |_| host.lock().unwrap().workspace_reopening = true);
    let refused = response.unwrap_err();
    assert_eq!(steps, STEPS[..1]);
    assert_eq!(refused.code, ProtocolErrorCode::NotAdmitted);
    assert_eq!(
        refused.message,
        crate::workspace_model::WORKSPACE_WRITER_UNAVAILABLE
    );
    chat.assert_untouched();
}

#[test]
fn a_daemon_that_exits_before_the_close_leaves_the_original_alone() {
    let chat = AccountMove::new(false);
    let host = Arc::clone(&chat.host);
    let (response, steps) = chat.run(move |_| host.lock().unwrap().request_shutdown());
    assert_eq!(steps, STEPS[..1]);
    assert_eq!(response.unwrap_err().code, ProtocolErrorCode::NotAdmitted);
    chat.assert_untouched();
}

/// The exit closes the successor with every other chat.
#[test]
fn a_daemon_that_exits_after_the_close_keeps_the_successor_hosted() {
    let chat = AccountMove::new(false);
    let host = Arc::clone(&chat.host);
    let (response, steps) = chat.run(move |step| {
        if step == Reached::Confirming {
            host.lock().unwrap().request_shutdown();
        }
    });
    assert_eq!(steps, STEPS);
    assert_eq!(
        response.unwrap_err().code,
        ProtocolErrorCode::DaemonShutdownCommitted
    );
    chat.assert_unreserved();
    let state = chat.host.lock().unwrap();
    let successor = state.chats[&chat.replacement.id].handle();
    drop(state);
    assert!(!successor.is_completed());
    successor.close().unwrap();
}

/// Another window shows the same conversation with something typed in it. It
/// keeps that only where the daemon says which process goes on for which.
#[test]
fn windows_keep_what_is_typed_through_an_account_change() {
    use crate::{
        model::{CardId, CardKind, ProjectKind},
        workspace_model::{
            ModelEdit,
            views::{Change, Pane, Scope},
        },
    };
    // A pane can lack the conversation its provider named since it was saved.
    for named in [true, false] {
        let chat = AccountMove::new(false);
        let directory = chat.source.launch.recipe.working_directory.clone();
        let registry =
            super::super::model::Registry::at(&directory.join("account-move.sqlite")).unwrap();
        let registry = Arc::new(std::sync::Mutex::new(registry));
        chat.host
            .services()
            .set_execution_registry(Some(registry.clone()));
        chat.host
            .services()
            .set_workspace_registry(Some(registry.clone()));
        let mut shown = chat.source.clone();
        if !named {
            shown.launch.session_id = None;
        }
        let pane = Pane {
            id: CardId::new(),
            title: "Chat".into(),
            user_title: None,
            agent_title: None,
            kind: CardKind::Chat(shown.clone()),
            width_fraction: 1.0,
            scope: Some(directory.clone()),
            pending_terminal_start: false,
        };
        let scope = Scope::Worktree {
            repository: directory.clone(),
            path: directory.clone(),
        };
        let revision = {
            let mut registry = registry.lock().unwrap();
            registry
                .apply(&ModelEdit::OpenProject {
                    repository: directory.clone(),
                    name: "Account change".into(),
                    kind: ProjectKind::Folder,
                })
                .unwrap();
            registry
                .apply(&ModelEdit::SeedView {
                    scope: scope.clone(),
                    panes: vec![pane.clone()],
                    closed: vec![],
                })
                .unwrap();
            registry.view_revision(&scope).unwrap()
        };
        let save = |to: &Session, revision| {
            super::super::workspace::edit_delta(
                &chat.host,
                1,
                ModelEdit::ChangeView {
                    scope: scope.clone(),
                    expected_revision: revision,
                    operation: uuid::Uuid::new_v4(),
                    change: Change::Update {
                        before: pane.clone(),
                        pane: Pane {
                            kind: CardKind::Chat(to.clone()),
                            ..pane.clone()
                        },
                    },
                },
            )
        };
        let watcher = {
            let mut state = chat.host.lock().unwrap();
            let queue = state.register_client(2);
            state.watchers_state.subscribe_model(2);
            queue
        };
        let (response, _) = chat.run(|_| {});
        let ServerResponse::ChatAttached { session: moved, .. } = response.unwrap() else {
            panic!("the conversation was not opened on the other account")
        };
        assert_eq!(
            registry
                .lock()
                .unwrap()
                .chat_pane_descriptor(moved.id)
                .unwrap(),
            Some(moved.clone()),
            "named: {named}"
        );
        let current_revision = registry.lock().unwrap().view_revision(&scope).unwrap();
        assert!(current_revision > revision, "named: {named}");
        watcher.close_after_drain();
        assert!(
            std::iter::from_fn(|| watcher.pop()).any(|delivery| matches!(
                delivery.into_message(),
                ServerMessage::WorkspaceModelEdited { effects, .. }
                    if effects
                        .views
                        .iter()
                        .any(|view| view.scope == scope && view.after == Some(current_revision))
            )),
            "peer windows are notified when account recovery adopts the pane (named: {named})"
        );
        assert_eq!(
            save(&moved, revision).unwrap_err().code,
            ProtocolErrorCode::ViewConflict,
            "named: {named}"
        );
        let saved = save(&moved, current_revision).unwrap();
        assert!(saved.effects.views.is_empty(), "named: {named}");
        assert!(
            registry
                .lock()
                .unwrap()
                .model()
                .unwrap()
                .chat_pane_keeps_draft(pane.id, &shown, &moved),
            "named: {named}"
        );
        process(
            &chat.host,
            1,
            ClientRequest::ChatClose { chat_id: moved.id },
        )
        .unwrap();
    }
}
