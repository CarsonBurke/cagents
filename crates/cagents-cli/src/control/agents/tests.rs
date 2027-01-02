use super::*;
use cagents::agent::Provider;

/// The words of the refusal are what says that it may be on another device.
#[test]
fn an_unknown_handle_says_where_else_to_look() {
    let message = resolve(&[], "tests").unwrap_err().message;
    let missing = crate::control::device_handles::Missing::from(&message, &["tests".into()]);
    assert!(missing.is_some(), "{message}");
}

#[test]
fn spawn_help_names_each_provider_s_own_permission_modes() {
    use clap::CommandFactory;
    let mut command = cagents::control::grammar::Cli::command();
    command.build();
    let spawn = command
        .find_subcommand("agent")
        .and_then(|agent| agent.find_subcommand("spawn"))
        .unwrap();
    let argument = spawn
        .get_arguments()
        .find(|argument| argument.get_id() == "permission_mode")
        .unwrap();
    // The parser takes exactly the names some provider takes; the
    // request's own provider refuses the rest of them.
    for provider in Provider::ALL {
        for mode in provider
            .permission_modes()
            .iter()
            .chain(provider.permission_mode_aliases())
        {
            assert_eq!(permission_mode(mode).as_deref(), Ok(*mode));
        }
    }
    for mode in ["on-request/read-only", "never/danger-full-access"] {
        assert_eq!(permission_mode(mode).as_deref(), Ok(mode));
    }
    for portable in cagents::agent_execution::permission::PortablePermission::NAMES {
        assert_eq!(permission_mode(portable).as_deref(), Ok(portable));
    }
    for mode in ["Default", "", "yolo/read-only", "never/full", "never/"] {
        assert!(permission_mode(mode).is_err(), "{mode}");
    }
    let help = argument.get_help().unwrap().to_string();
    for portable in cagents::agent_execution::permission::PortablePermission::NAMES {
        assert!(help.contains(portable), "{help} lacks {portable}");
    }
    for example in [
        "acceptEdits",
        "on-request",
        "always-ask",
        "bypassPermissions",
    ] {
        assert!(help.contains(example), "{help} lacks {example}");
    }
}

#[test]
fn mailbox_requests_wait_for_store_replies_beyond_the_ordinary_socket_timeout() {
    use cagents::agent_execution::mailbox::{Inbox, Outgoing, Receipt, To};
    use cagents::terminal::ipc::ProtocolError;
    let outgoing = Outgoing {
        to: To::Session("27420000".into()),
        body: "fixture message".into(),
        wait_ms: None,
    };
    for operation in [
        Operation::SendMessage(outgoing.clone()),
        Operation::Send(outgoing),
        Operation::Inbox(Inbox {
            all: false,
            replies_to: None,
        }),
        Operation::PeekInbox(Inbox {
            all: false,
            replies_to: None,
        }),
        Operation::AcknowledgeInbox(Receipt {
            ids: vec![cagents::model::MessageId::new()],
        }),
    ] {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || {
            answer(&mut server_stream, |_| true, connected());
            let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            // Make the ordinary socket timeout elapse before the store
            // reply, without spending a real five seconds per operation.
            thread::sleep(Duration::from_millis(100));
            let _ = write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: proof(),
                    message: ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::StoreBusy,
                        "fixture contention",
                        true,
                    )),
                },
            );
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        client
            .test_stream()
            .set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        let result = client.agent(Authority::default(), operation);
        server.join().unwrap();
        assert!(
            matches!(
                result,
                Err(ControlError::Remote {
                    code: ProtocolErrorCode::StoreBusy,
                    retryable: true,
                    ..
                })
            ),
            "{result:?}"
        );
        assert_eq!(
            client.test_stream().read_timeout().unwrap(),
            Some(IO_TIMEOUT)
        );
    }
}

/// A submission refused for the runs holding agent slots reads as
/// `limit_reached`, retryable, with its counts and holders as details,
/// and a person sees the holders named and what frees a slot. No retry
/// key is attached: nothing was accepted.
#[test]
fn a_full_agent_limit_reports_its_counts_holders_and_remedy() {
    use cagents::agent_execution::{
        State,
        concurrency::{Holder, LimitReached},
    };
    use cagents::terminal::ipc::ProtocolErrorCode;
    let (mine, theirs) = (AgentId::new(), AgentId::new());
    let refusal = LimitReached {
        running: 3,
        limit: 3,
        yours: 3,
        holders: vec![
            Holder {
                agent: mine,
                run: RunId::new(),
                state: State::Running,
            },
            Holder {
                agent: theirs,
                run: RunId::new(),
                state: State::Interrupted,
            },
        ],
        interrupted: 1,
    };
    let remote = |retryable| ControlError::Remote {
        code: ProtocolErrorCode::QueueFull,
        message: refusal.to_string(),
        retryable,
    };
    assert_eq!(remote(true).to_string(), refusal.to_string());
    let error = with_retry_key(protocol_error(remote(true)), "k1");
    assert_eq!(error.kind, "limit_reached");
    assert_eq!(error.message, refusal.to_string());
    let details = error.details.unwrap();
    assert_eq!(details["retryable"], true);
    assert_eq!(details["running"], 3);
    assert_eq!(details["limit"], 3);
    assert_eq!(details["yours"], 3);
    assert_eq!(details["holders"][1]["agent"], theirs.to_string());
    assert_eq!(details["holders"][1]["state"], "interrupted");
    assert!(details.get("idempotency_key").is_none());

    let names = std::collections::HashMap::from([(mine, "reviewer".to_owned())]);
    let text = limit_message(&refusal, Handles::default(), &names);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[0],
        "Agent limit reached: 3 agent runs are active or unconfirmed, and 3 may be at once. Nothing was started."
    );
    assert_eq!(lines[1], "Yours:");
    let handle = |id: AgentId| Handles::default().name(id);
    assert_eq!(lines[2], format!("  {}  reviewer  running", handle(mine)));
    assert_eq!(lines[3], format!("  {}  interrupted", handle(theirs)));
    assert_eq!(lines[4], "  and 1 more");
    assert!(lines[5].contains("agent close --interrupted"), "{text}");
    // Nothing sends an agent to a person for a higher limit.
    assert_eq!(lines.len(), 6, "{text}");

    // Another caller's runs are counted, never named.
    let global = LimitReached {
        running: 32,
        limit: 32,
        yours: 0,
        holders: Vec::new(),
        interrupted: 0,
    };
    let text = limit_message(&global, Handles::default(), &names);
    assert!(!text.contains("Yours"), "{text}");
    assert!(
        text.contains("32 agent runs are active or unconfirmed, and 32 may be at once"),
        "{text}"
    );
    assert!(!text.contains("interrupted"), "{text}");

    // Another session's interrupted runs holding slots are explained even when
    // none of the caller's own agents are interrupted.
    let other_interrupted = LimitReached {
        running: 32,
        limit: 32,
        yours: 0,
        holders: Vec::new(),
        interrupted: 28,
    };
    let text = limit_message(&other_interrupted, Handles::default(), &names);
    assert!(
        text.contains("28 of 32 agent slots are held by interrupted runs in other sessions."),
        "{text}"
    );
    assert!(!text.contains("agent close --interrupted"), "{text}");

    // A sentence that only looks like one, or a final refusal, is not.
    assert_eq!(protocol_error(remote(false)).kind, "protocol");
}

#[test]
fn slot_wait_explanation_distinguishes_own_other_and_active_slot_holders() {
    use cagents::agent_execution::concurrency::SlotOccupancy;

    let other_only = SlotOccupancy {
        running: 32,
        limit: 32,
        interrupted: 28,
        your_interrupted: 0,
    };
    let note = slot_wait_note(Some(other_only)).expect("explains other sessions' interrupted runs");
    assert!(
        note.contains("28 of 32 agent slots are held by interrupted runs in other sessions."),
        "{note}"
    );
    let steps = slot_steps("cagents", &[], Some(other_only));
    assert!(
        steps.iter().any(|(cmd, _)| cmd == "cagents ls"),
        "names `cagents ls` for other sessions' slots: {steps:?}"
    );
    assert!(
        !steps
            .iter()
            .any(|(cmd, _)| cmd.contains("close --interrupted")),
        "does not suggest closing own interrupted agents when caller has none: {steps:?}"
    );

    let own_only = SlotOccupancy {
        running: 4,
        limit: 4,
        interrupted: 2,
        your_interrupted: 2,
    };
    let note = slot_wait_note(Some(own_only)).expect("explains caller's own interrupted runs");
    assert!(
        note.contains("2 of 4 agent slots are held by interrupted runs of yours."),
        "{note}"
    );
    let steps = slot_steps("cagents", &[], Some(own_only));
    assert!(
        steps
            .iter()
            .any(|(cmd, _)| cmd == "cagents agent close --interrupted"),
        "{steps:?}"
    );
    assert!(
        !steps.iter().any(|(cmd, _)| cmd == "cagents ls"),
        "{steps:?}"
    );

    let mixed = SlotOccupancy {
        running: 8,
        limit: 8,
        interrupted: 5,
        your_interrupted: 2,
    };
    let note = slot_wait_note(Some(mixed)).expect("explains mixed interrupted runs");
    assert!(
        note.contains(
            "5 of 8 agent slots are held by interrupted runs (2 yours, 3 in other sessions)."
        ),
        "{note}"
    );
    let steps = slot_steps("cagents", &[], Some(mixed));
    assert!(
        steps
            .iter()
            .any(|(cmd, _)| cmd == "cagents agent close --interrupted"),
        "{steps:?}"
    );
    assert!(
        steps.iter().any(|(cmd, _)| cmd == "cagents ls"),
        "{steps:?}"
    );

    let active_only = SlotOccupancy {
        running: 8,
        limit: 8,
        interrupted: 0,
        your_interrupted: 0,
    };
    assert_eq!(slot_wait_note(Some(active_only)), None);
    let steps = slot_steps("cagents", &[], Some(active_only));
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].0, "cagents agent list");
}

#[test]
fn accepted_wait_recovery_keeps_device_routing_and_original_error_details() {
    let (_, reply) = running();
    let ObservedStatus { agent, run, .. } = status_reply(reply).unwrap();
    let accepted = Accepted {
        agent,
        run,
        created: false,
    };
    for device in ["remote-a", "-secondary"] {
        for cause in [
            json!({"code": "fixture", "retryable": true}),
            json!(["opaque", 17]),
        ] {
            let error = accepted_wait_error(
                AppError {
                    kind: "protocol",
                    message: "original observation failure".into(),
                    details: Some(cause.clone()),
                },
                &accepted,
                "same supplied key",
                device,
            );
            assert_eq!(error.kind, "protocol");
            assert!(error.message.starts_with("original observation failure;"));
            // A chat showing the command reads back that the work went ahead.
            let read = read_run(&format!("cagents: {}", error.message)).unwrap();
            assert_eq!(
                read.agent,
                cagents::agent_execution::mailbox::short(accepted.agent.id)
            );
            assert_eq!(read.state, None);
            let details = error.details.unwrap();
            assert_eq!(details["acceptance"]["device"], device);
            assert_eq!(details["acceptance"]["run"], json!(accepted.run));
            if cause.is_object() {
                assert_eq!(details["code"], cause["code"]);
                assert_eq!(details["retryable"], cause["retryable"]);
            } else {
                assert_eq!(details["cause_details"], cause);
            }
            let selection = format!("--device={device}");
            let run = accepted.run.id.to_string();
            assert!(
                error
                    .message
                    .contains(&format!("cagents {selection} agent wait {run}"))
            );
            let cli = Cli::try_parse_from(["cagents", &selection, "agent", "wait", &run]).unwrap();
            assert_eq!(cli.global.device.as_deref(), Some(device));
            assert!(
                matches!(cli.command, TopCommand::Agent { command: AgentCommand::Wait { handles, .. } } if handles == [run])
            );
        }
    }
}

#[test]
fn readable_provider_flags_accept_cli_and_legacy_json_casing() {
    for (name, expected) in [
        ("claude", Provider::Claude),
        ("Claude", Provider::Claude),
        ("CLAUDE", Provider::Claude),
        ("CoDeX", Provider::Codex),
        ("Omp", Provider::Omp),
        ("agy", Provider::Antigravity),
        ("Muse", Provider::Muse),
    ] {
        let parsed =
            Cli::try_parse_from(["cagents", "account", "list", "--provider", name]).unwrap();
        assert!(matches!(parsed.command, TopCommand::Account {
            command: cagents::control::grammar::AccountCommand::List { provider: Some(provider), .. }
        } if provider == expected));
    }
    assert!(parse_provider("unknown").is_err());
}

#[test]
fn wait_contract_has_one_shape_and_outcome_exit_codes() {
    use cagents::agent_execution::State;
    for (state, timed_out, code, outcome) in [
        (State::Succeeded, false, 0, "succeeded"),
        (State::Failed, false, 4, "failed"),
        (State::Cancelled, false, 4, "failed"),
        (State::Interrupted, false, 4, "failed"),
        (State::Running, true, 3, "timed_out"),
        (State::Waiting, false, 5, "waiting"),
    ] {
        let (_, reply) = running();
        let mut status = status_reply(reply).unwrap();
        status.run.state = state;
        status.state = state;
        let one = vec![status];
        let data = wait_data(&one, false, timed_out, "runs");
        assert_eq!(data["results"][0]["outcome"], outcome);
        let two = wait_data(&[one[0].clone(), one[0].clone()], false, timed_out, "runs");
        assert_eq!(
            data.as_object().unwrap().keys().collect::<Vec<_>>(),
            two.as_object().unwrap().keys().collect::<Vec<_>>()
        );
        assert_eq!(
            CommandOutput {
                command: "agent.wait",
                data,
                human: String::new()
            }
            .exit_code(),
            ExitCode::from(code)
        );
        // Spawn and send use this same outcome calculation after acceptance.
        for command in ["agent.spawn", "agent.send"] {
            let outcome = wait_outcome(&[state], false, timed_out, false);
            assert_eq!(
                CommandOutput {
                    command,
                    data: json!({"outcome": outcome}),
                    human: String::new()
                }
                .exit_code(),
                ExitCode::from(code)
            );
        }
    }
}

#[test]
fn wait_any_uses_first_ready_run_and_all_uses_worst_outcome() {
    use cagents::agent_execution::State::*;
    assert_eq!(
        wait_outcome(&[Running, Succeeded, Failed], true, false, false),
        WaitOutcome::Succeeded
    );
    assert_eq!(
        wait_outcome(&[Running, Waiting, Failed], true, false, false),
        WaitOutcome::Waiting
    );
    assert_eq!(
        wait_outcome(&[Succeeded, Failed, Waiting], false, false, false),
        WaitOutcome::Failed
    );
    assert_eq!(
        wait_outcome(&[Succeeded, Running], false, true, false),
        WaitOutcome::TimedOut
    );
    assert_eq!(
        wait_outcome(&[Running], false, false, true),
        WaitOutcome::Waiting
    );
}

#[test]
fn wait_help_documents_every_exit_code() {
    let error = Cli::parse_arguments(["cagents", "agent", "wait", "--help"]).unwrap_err();
    let help = error.to_string();
    for text in ["0 succeeded", "3 timed out", "4 failed", "5 waiting"] {
        assert!(help.contains(text), "missing {text}: {help}");
    }
}

fn proof() -> HostSessionProof {
    HostSessionProof {
        host_session_id: cagents::model::HostSessionId::new("agent-wait"),
        boot_id: cagents::model::BootId::new("boot"),
        host_incarnation: cagents::model::HostIncarnation::new("incarnation"),
    }
}

fn running() -> (RunId, Reply) {
    use cagents::agent_execution::{Agent, Origin, Run, State};
    let agent = Agent {
        name: None,
        id: AgentId::new(),
        origin: Origin::User,
        placement: cagents::agent_execution::Placement::Channel(cagents::model::ChannelId::new()),
        spec: Spec {
            provider: Provider::Claude,
            account: None,
            target: Target {
                repository: "/repo".into(),
                directory: "/repo".into(),
                placement: None,
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        },
        session: None,
        console: None,
        created_ms: 0,
        closed: false,
    };
    let run = Run {
        id: RunId::new(),
        agent: agent.id,
        state: State::Running,
        revision: 1,
        accepted_ms: 0,
        started_ms: Some(1),
        finished_ms: None,
        provider_key: Some("exact-turn".into()),
        result: Default::default(),
    };
    (run.id, Reply::Status { agent, run })
}

/// Answers the next request, which `expected` must accept.
fn answer(
    stream: &mut UnixStream,
    expected: impl FnOnce(&ClientRequest) -> bool,
    response: ServerResponse,
) {
    let request: ClientEnvelope = read_frame(stream).unwrap().unwrap();
    assert!(expected(&request.request), "{:?}", request.request);
    write_frame(
        stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(request.request_id),
            proof: proof(),
            message: ServerMessage::Response { response },
        },
    )
    .unwrap();
}

fn connected() -> ServerResponse {
    ServerResponse::Connected {
        proof: proof(),
        resumed: Vec::new(),
    }
}

fn inbox_message(
    state: cagents::agent_execution::mailbox::State,
) -> cagents::agent_execution::mailbox::Message {
    use cagents::agent_execution::mailbox::{Message, Party};
    Message {
        id: cagents::model::MessageId::new(),
        from: Party::user(),
        to: Party {
            lineage: None,
            session: Some(cagents::model::TerminalId::new()),
            title: None,
            device: None,
        },
        reply_to: None,
        body: "Received body and recipient session must survive receipt handling".into(),
        wait_until_ms: None,
        state,
        created_ms: 1,
    }
}

#[test]
fn inbox_receipts_chunk_unread_ids_and_preserve_read_state_and_session() {
    use cagents::agent_execution::mailbox::{Inbox, MAX_PENDING, State};
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let mut messages: Vec<_> = (0..MAX_PENDING + 6)
        .map(|_| inbox_message(State::Pending))
        .collect();
    messages.insert(3, inbox_message(State::Read));
    messages.insert(9, inbox_message(State::Delivered));
    // Pending messages, and one handed to the conversation whose
    // hand-over may yet be refused, are acknowledged; one already read is
    // not.
    let unread = |state| matches!(state, State::Pending | State::Delivered);
    let ids: Vec<_> = messages
        .iter()
        .filter(|message| unread(message.state))
        .map(|message| message.id)
        .collect();
    let mut expected = messages.clone();
    for message in &mut expected {
        if unread(message.state) {
            message.state = State::Read;
        }
    }
    let server = thread::spawn(move || {
        answer(&mut server_stream, |_| true, connected());
        answer(
            &mut server_stream,
            |request| {
                matches!(
                    request,
                    ClientRequest::Agent {
                        operation: Operation::PeekInbox(Inbox {
                            all: true,
                            replies_to: None
                        }),
                        ..
                    }
                )
            },
            ServerResponse::Agent(Reply::Inbox(messages)),
        );
        for chunk in ids.chunks(MAX_PENDING) {
            answer(
                &mut server_stream,
                |request| matches!(request, ClientRequest::Agent { operation: Operation::AcknowledgeInbox(receipt), .. } if receipt.ids == chunk),
                ServerResponse::Agent(Reply::InboxAcknowledged),
            );
        }
        assert!(
            read_frame::<ClientEnvelope>(&mut server_stream)
                .unwrap()
                .is_none(),
            "read messages must not generate receipts"
        );
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    let reply = client
        .agent(
            Authority::default(),
            Operation::Inbox(Inbox {
                all: true,
                replies_to: None,
            }),
        )
        .unwrap();
    assert_eq!(reply, Reply::Inbox(expected));
    let Reply::Inbox(messages) = reply else {
        panic!("expected received inbox messages");
    };
    assert!(messages.iter().all(|message| {
        !super::super::messages::message_lines(message).contains("Receipt not confirmed")
    }));
    drop(client);
    server.join().unwrap();
}

#[test]
fn lost_or_stalled_inbox_receipts_return_received_bodies_and_retire_the_socket() {
    use cagents::agent_execution::mailbox::{Inbox, State};
    use std::sync::mpsc;
    for stalled in [false, true] {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let message = inbox_message(State::Pending);
        let received = message.clone();
        let (release_tx, release_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            answer(&mut server_stream, |_| true, connected());
            answer(
                &mut server_stream,
                |request| {
                    matches!(
                        request,
                        ClientRequest::Agent {
                            operation: Operation::PeekInbox(_),
                            ..
                        }
                    )
                },
                ServerResponse::Agent(Reply::Inbox(vec![message.clone()])),
            );
            let receipt: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(
                matches!(receipt.request, ClientRequest::Agent { operation: Operation::AcknowledgeInbox(ref receipt), .. } if receipt.ids == vec![message.id])
            );
            if stalled {
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                assert!(
                    write_frame(
                        &mut server_stream,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(receipt.request_id),
                            proof: proof(),
                            message: ServerMessage::Response {
                                response: ServerResponse::Agent(Reply::InboxAcknowledged)
                            },
                        }
                    )
                    .is_err(),
                    "a late receipt must not reach a reusable socket"
                );
            }
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let reply = client
            .agent_before(
                Authority::default(),
                Operation::Inbox(Inbox {
                    all: false,
                    replies_to: None,
                }),
                Some(Instant::now() + Duration::from_millis(250)),
            )
            .unwrap();
        assert_eq!(reply, Reply::Inbox(vec![received]));
        let Reply::Inbox(messages) = reply else {
            panic!("expected received inbox messages");
        };
        assert!(
            super::super::messages::message_lines(&messages[0])
                .contains("Receipt not confirmed; this message may appear again.")
        );
        // Darwin clears the receive timeout when the retired socket's
        // read side is shut down; nothing can read it after that.
        #[cfg(target_os = "linux")]
        assert_eq!(
            client.test_stream().read_timeout().unwrap(),
            Some(IO_TIMEOUT)
        );
        assert!(
            client
                .agent(Authority::default(), Operation::Run(RunId::new()))
                .is_err(),
            "the retired socket must reject later requests"
        );
        if stalled {
            release_tx.send(()).unwrap();
        }
        drop(client);
        server.join().unwrap();
    }
}

#[test]
fn a_submission_answered_after_a_slow_durable_commit_is_still_accepted() {
    slow_durable_submission(false);
}

#[test]
fn a_console_submission_answered_after_a_slow_durable_commit_is_still_accepted() {
    slow_durable_submission(true);
}

#[test]
fn console_reads_and_controls_keep_ordinary_reply_budget() {
    use cagents::agent_execution::ConsoleCommand;

    struct ReleasePeer {
        stream: UnixStream,
        release: crossbeam_channel::Sender<()>,
    }
    impl Drop for ReleasePeer {
        fn drop(&mut self) {
            // Also unblock both threads if setup, observation or an
            // assertion unwinds. Cleanup cannot supply a successful reply.
            let _ = self.stream.shutdown(std::net::Shutdown::Both);
            let _ = self.release.try_send(());
        }
    }

    for command in [
        ConsoleCommand::Read {
            after_generation: None,
            after_run: None,
        },
        ConsoleCommand::Interrupt {
            including_subagents: false,
        },
        ConsoleCommand::Control(cagents::chat::Command::Refresh),
    ] {
        let expected = command.clone();
        let sent = command.clone();
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let (seen, observed, server, caller) = thread::scope(|scope| {
            let (release, released) = crossbeam_channel::bounded(1);
            let cleanup = ReleasePeer {
                stream: server_stream.try_clone().unwrap(),
                release,
            };
            let (received, request_seen) = crossbeam_channel::bounded(1);
            let (finished, result) = crossbeam_channel::bounded(1);
            let server = scope.spawn(move || {
                answer(&mut server_stream, |_| true, connected());
                let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert!(matches!(request.request, ClientRequest::Agent {
                    operation: Operation::Console { command, .. }, ..
                } if command == expected));
                let _ = received.send(());
                // A finite sleep after receipt cannot establish when the
                // caller entered its socket read. Keep the response held
                // until its result has actually been observed instead.
                let _ = released.recv();
                let _ = write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request.request_id),
                        proof: proof(),
                        message: ServerMessage::Response {
                            response: ServerResponse::Agent(Reply::Console(None)),
                        },
                    },
                );
            });
            let caller = scope.spawn(move || {
                let _budget = ordinary_budget::quick();
                let mut client = ControlClient::from_stream(client_stream).unwrap();
                let before = client.test_stream().read_timeout().unwrap();
                let read = client.agent(
                    Authority::default(),
                    Operation::Console {
                        agent: cagents::model::AgentId::new(),
                        command: sent,
                    },
                );
                let after = client.test_stream().read_timeout().unwrap();
                let _ = finished.send((read, before, after));
            });
            // This is a fixture guard, not the client's reply budget.
            // An accidentally extended budget must fail observation,
            // rather than wait forever or accept a cleanup-induced EOF.
            let guard = ordinary_budget::QUICK + Duration::from_secs(5);
            let seen = request_seen.recv_timeout(guard);
            let observed = seen.is_ok().then(|| result.recv_timeout(guard));
            drop(cleanup);
            (seen, observed, server.join(), caller.join())
        });
        assert!(server.is_ok(), "console peer failed for {command:?}");
        assert!(caller.is_ok(), "console caller failed for {command:?}");
        assert!(
            seen.is_ok(),
            "console request was not received: {command:?}"
        );
        let observed = observed.unwrap();
        assert!(
            observed.is_ok(),
            "console reply exceeded the fixture guard for {command:?}: {observed:?}"
        );
        let (read, before, after) = observed.unwrap();
        assert_eq!(before, Some(ordinary_budget::QUICK), "before {command:?}");
        assert_eq!(after, Some(ordinary_budget::QUICK), "after {command:?}");
        assert!(
            matches!(&read, Err(ControlError::ReplyTimeout { timeout, .. }) if *timeout == ordinary_budget::QUICK),
            "a stalled console command must keep the ordinary timeout: {command:?}: {read:?}"
        );
    }
}

fn slow_durable_submission(console: bool) {
    use cagents::agent_execution::ConsoleCommand;
    let _budget = ordinary_budget::quick();
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let (_, reply) = running();
    let ObservedStatus { agent, run, .. } = status_reply(reply).unwrap();
    let accepted = Accepted {
        agent,
        run,
        created: true,
    };
    let operation = if console {
        Operation::Console {
            agent: accepted.agent.id,
            command: ConsoleCommand::Submit {
                prompt: "durable work".into(),
                idempotency_key: "slow-commit".into(),
            },
        }
    } else {
        Operation::Submit(Submit {
            name: None,
            destination: Destination::New(accepted.agent.spec.clone()),
            prompt: "durable work".into(),
            idempotency_key: "slow-commit".into(),
        })
    };
    let expected = operation.clone();
    let answered = accepted.clone();
    let server = thread::spawn(move || {
        answer(&mut server_stream, |_| true, connected());
        let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert!(matches!(request.request,
            ClientRequest::Agent { operation, .. } if operation == expected));
        // The acceptance's commit waits on a loaded disk for longer than
        // an ordinary reply may take.
        thread::sleep(ordinary_budget::QUICK + Duration::from_millis(500));
        let sent = write_frame(
            &mut server_stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request.request_id),
                proof: proof(),
                message: ServerMessage::Response {
                    response: ServerResponse::Agent(Reply::Accepted(answered)),
                },
            },
        );
        if sent.is_err() {
            return;
        }
        // The next read uses this same connection: a late acceptance must
        // not be mistaken for a later console response or cause a resend.
        answer(
            &mut server_stream,
            |request| {
                matches!(
                    request,
                    ClientRequest::Agent {
                        operation: Operation::Console {
                            command: ConsoleCommand::Read { .. },
                            ..
                        },
                        ..
                    }
                )
            },
            ServerResponse::Agent(Reply::Console(None)),
        );
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    let reply = client.agent(Authority::default(), operation);
    if reply.is_ok() {
        assert_eq!(
            client.test_stream().read_timeout().unwrap(),
            Some(ordinary_budget::QUICK)
        );
        let read = client
            .agent(
                Authority::default(),
                Operation::Console {
                    agent: accepted.agent.id,
                    command: ConsoleCommand::Read {
                        after_generation: None,
                        after_run: None,
                    },
                },
            )
            .unwrap();
        assert_eq!(read, Reply::Console(None));
    }
    let timeout = client.test_stream().read_timeout().unwrap();
    // Close even a timed-out connection before joining the peer: a late
    // acceptance may have been written successfully but never read.
    drop(client);
    server.join().unwrap();
    assert_eq!(reply.unwrap(), Reply::Accepted(accepted));
    assert_eq!(timeout, Some(ordinary_budget::QUICK));
}

/// `agent send` lists the sessions, then sends its prompt whatever became of
/// the list. On the connection a late list still comes to, the prompt's
/// acceptance would read as a failure of a run that goes on.
#[test]
fn a_session_leaves_a_connection_an_answer_may_still_come_to() {
    let _budget = ordinary_budget::quick();
    let after = |response: Option<ServerMessage>| {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let server = thread::spawn(move || {
            answer(&mut server_stream, |_| true, connected());
            let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(matches!(
                request.request,
                ClientRequest::Agent {
                    operation: Operation::Sessions(_),
                    ..
                }
            ));
            if let Some(message) = response {
                write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request.request_id),
                        proof: proof(),
                        message,
                    },
                )
                .unwrap();
            }
            // Open until the caller has given up on the answer.
            let _ = released.recv();
        });
        let mut session = Session::new(&ServiceRequestContext {
            authority: Authority::default(),
            person_in_shell: Some(false),
        });
        session.connection = Some(ControlClient::from_stream(client_stream).unwrap());
        assert!(session.members(&[AgentId::new()]).is_empty());
        let kept = session.connection.is_some();
        drop(release);
        server.join().unwrap();
        kept
    };
    assert!(!after(None), "a late list would answer the prompt");
    let refused = ServerMessage::Error(cagents::terminal::ipc::ProtocolError::new(
        ProtocolErrorCode::InvalidRequest,
        "not now",
        false,
    ));
    assert!(after(Some(refused)), "a refusal is the answer");
}

#[test]
fn stalled_initial_wait_read_returns_timeout_without_inventing_a_run() {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let (run_id, _) = running();
    let server = thread::spawn(move || {
        answer(&mut server_stream, |_| true, connected());
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        thread::sleep(Duration::from_millis(150));
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    let waited = client
        .wait_agents(
            Authority::default(),
            &[WaitTarget::Run(run_id)],
            false,
            false,
            Duration::from_millis(25),
        )
        .unwrap();
    assert!(waited.timed_out);
    assert!(waited.statuses.is_empty());
    let data = wait_data(&[], false, waited.timed_out, waited.ended_by());
    assert_eq!(
        CommandOutput {
            command: "agent.wait",
            data,
            human: String::new()
        }
        .exit_code(),
        ExitCode::from(3)
    );
    drop(client);
    server.join().unwrap();
}

#[test]
fn any_wait_returns_the_first_ready_initial_status_without_querying_later_runs() {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let (run_id, mut response) = running();
    let Reply::Status { run, .. } = &mut response else {
        panic!("expected status");
    };
    run.state = cagents::agent_execution::State::Succeeded;
    let server = thread::spawn(move || {
        answer(&mut server_stream, |_| true, connected());
        answer(
            &mut server_stream,
            |request| matches!(request, ClientRequest::Agent { operation: Operation::Run(id), .. } if *id == run_id),
            ServerResponse::Agent(response),
        );
        assert!(
            read_frame::<ClientEnvelope>(&mut server_stream)
                .unwrap()
                .is_none()
        );
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    let waited = client
        .wait_agents(
            Authority::default(),
            &[WaitTarget::Run(run_id), WaitTarget::Run(RunId::new())],
            true,
            false,
            Duration::from_secs(1),
        )
        .unwrap();
    assert!(!waited.timed_out);
    assert_eq!(waited.statuses.len(), 1);
    assert_eq!(waited.ended_by(), "runs");
    drop(client);
    server.join().unwrap();
}

#[test]
fn live_activity_preserves_the_stored_result_and_status_headline() {
    let (_, reply) = running();
    let mut status = status_reply(reply).unwrap();
    status.run.state = State::Failed;
    status.run.result.text = "Result from the earlier run.".into();
    status.observe_turn(Some(&Summary {
        agent: status.agent.clone(),
        run: status.run.id,
        state: State::Running,
    }));
    let human = status.lines(
        false,
        ShowArgs {
            full: false,
            tail: 20,
        },
        Handles::default(),
        false,
    );
    let recorded = read_run(&human).unwrap();
    assert_eq!(recorded.state, Some(State::Failed));
    assert!(human.contains("The provider is working."));
    assert_eq!(recorded.result, status.run.result.text);
    let data = wait_data(&[status], false, true, "timeout");
    assert_eq!(data["results"][0]["state"], "Running");
    assert_eq!(data["results"][0]["run"]["state"], "Failed");
    assert_eq!(data["outcome"], "timed_out");
}

#[test]
fn a_crashed_providers_run_says_how_it_ended() {
    use cagents::agent_execution::ProviderExit;
    let (_, reply) = running();
    let mut status = status_reply(reply).unwrap();
    let reason = ProviderExit::Status(3).diagnostic();
    status.run.state = State::Failed;
    status.state = State::Failed;
    status.run.result.diagnostic = Some(reason.clone());
    status.run.result.text = "Partial answer".into();
    let show = ShowArgs {
        full: false,
        tail: 20,
    };
    let human = status.lines(false, show, Handles::default(), false);
    let mut lines = human.lines();
    assert!(lines.next().unwrap().ends_with(" Failed (exit 3)"));
    assert_eq!(lines.next(), Some(reason.as_str()));
    let read = read_run(&human).unwrap();
    assert_eq!(read.state, Some(State::Failed));
    assert_eq!(read.result, "Partial answer");
    let data = status.data();
    assert_eq!(data["run"]["state"], "Failed");
    assert_eq!(data["run"]["result"]["diagnostic"], reason);
}

#[test]
fn wait_on_agent_rechecks_a_live_turn_after_its_standing_run_settled() {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let (_, reply) = running();
    let ObservedStatus { agent, mut run, .. } = status_reply(reply).unwrap();
    run.state = State::Succeeded;
    run.finished_ms = Some(2);
    let target = WaitTarget::Agent {
        agent: agent.id,
        run: run.id,
    };
    let run_id = run.id;
    let server = thread::spawn(move || {
        answer(&mut server_stream, |_| true, connected());
        answer(
            &mut server_stream,
            |request| {
                matches!(
                    request,
                    ClientRequest::Agent { operation: Operation::Run(id), .. } if *id == run_id
                )
            },
            ServerResponse::Agent(Reply::Status {
                agent: agent.clone(),
                run,
            }),
        );
        for state in [State::Running, State::Succeeded] {
            answer(
                &mut server_stream,
                |request| {
                    matches!(
                        request,
                        ClientRequest::Agent {
                            operation: Operation::List,
                            ..
                        }
                    )
                },
                ServerResponse::Agent(Reply::Listed(vec![Summary {
                    agent: agent.clone(),
                    run: run_id,
                    state,
                }])),
            );
        }
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    let waited = client
        .wait_agents(
            Authority::default(),
            &[target],
            false,
            false,
            Duration::from_secs(3),
        )
        .unwrap();
    assert_eq!(waited.ended_by(), "runs");
    assert!(
        matches!(&waited.statuses[..], [ObservedStatus { run, state: State::Succeeded, .. }]
            if run.id == run_id && run.finished_ms == Some(2))
    );
    server.join().unwrap();
}

/// A Codex agent whose run succeeded, waited for while its listings say
/// `listed`, one after the other.
fn wait_for_codex(listed: Vec<State>, timeout: Duration) -> Waited {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let (_, reply) = running();
    let ObservedStatus {
        mut agent, mut run, ..
    } = status_reply(reply).unwrap();
    agent.spec.provider = Provider::Codex;
    run.state = State::Succeeded;
    run.finished_ms = Some(2);
    let run_id = run.id;
    let target = WaitTarget::Agent {
        agent: agent.id,
        run: run_id,
    };
    let server = thread::spawn(move || {
        answer(&mut server_stream, |_| true, connected());
        answer(
            &mut server_stream,
            |request| matches!(request, ClientRequest::Agent { operation: Operation::Run(id), .. } if *id == run_id),
            ServerResponse::Agent(Reply::Status {
                agent: agent.clone(),
                run,
            }),
        );
        for state in listed {
            answer(
                &mut server_stream,
                |request| {
                    matches!(
                        request,
                        ClientRequest::Agent {
                            operation: Operation::List,
                            ..
                        }
                    )
                },
                ServerResponse::Agent(Reply::Listed(vec![Summary {
                    agent: agent.clone(),
                    run: run_id,
                    state,
                }])),
            );
        }
        assert!(
            read_frame::<ClientEnvelope>(&mut server_stream)
                .unwrap()
                .is_none(),
            "nothing more is asked"
        );
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    let waited = client
        .wait_agents(Authority::default(), &[target], false, false, timeout)
        .unwrap();
    drop(client);
    server.join().unwrap();
    waited
}

#[test]
fn agent_wait_outlasts_the_moment_between_two_turns_of_a_goal() {
    let waited = wait_for_codex(
        vec![
            State::Succeeded,
            State::Running,
            State::Succeeded,
            State::Succeeded,
        ],
        Duration::from_secs(10),
    );
    assert_eq!(waited.ended_by(), "runs");
    assert_eq!(waited.statuses[0].state, State::Succeeded);
}

#[test]
fn agent_wait_that_ends_at_an_idle_codex_agent_has_not_timed_out() {
    let waited = wait_for_codex(vec![State::Succeeded], Duration::from_millis(400));
    assert!(!waited.timed_out);
    assert_eq!(waited.ended_by(), "runs");
}

#[test]
fn agent_wait_reports_input_needed_ahead_of_an_unsent_prompt() {
    // Whether another prompt was queued behind it since the wait began.
    for queued_since in [false, true] {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let (_, response) = running();
        let ObservedStatus { agent, mut run, .. } = status_reply(response).unwrap();
        run.state = State::Accepted;
        let target = WaitTarget::Agent {
            agent: agent.id,
            run: run.id,
        };
        let run_id = run.id;
        let newest = if queued_since { RunId::new() } else { run_id };
        let server = thread::spawn(move || {
            answer(&mut server_stream, |_| true, connected());
            answer(
                &mut server_stream,
                |request| matches!(request, ClientRequest::Agent { operation: Operation::Run(id), .. } if *id == run_id),
                ServerResponse::Agent(Reply::Status {
                    agent: agent.clone(),
                    run,
                }),
            );
            answer(
                &mut server_stream,
                |request| {
                    matches!(
                        request,
                        ClientRequest::Agent {
                            operation: Operation::List,
                            ..
                        }
                    )
                },
                ServerResponse::Agent(Reply::Listed(vec![Summary {
                    agent,
                    run: newest,
                    state: State::Waiting,
                }])),
            );
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let waited = client
            .wait_agents(
                Authority::default(),
                &[target],
                false,
                false,
                Duration::from_secs(3),
            )
            .unwrap();
        assert_eq!(waited.ended_by(), "runs");
        assert_eq!(waited.statuses[0].run.state, State::Accepted);
        assert_eq!(waited.statuses[0].state, State::Waiting);
        server.join().unwrap();
    }
}

#[test]
fn agent_wait_keeps_its_last_observation_when_the_live_read_times_out() {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let (_, reply) = running();
    let ObservedStatus { agent, mut run, .. } = status_reply(reply.clone()).unwrap();
    let target = WaitTarget::Agent {
        agent: agent.id,
        run: run.id,
    };
    let run_id = run.id;
    run.state = State::Failed;
    run.finished_ms = Some(2);
    let server = thread::spawn(move || {
        answer(&mut server_stream, |_| true, connected());
        let run_request = |request: &ClientRequest| {
            matches!(
                request,
                ClientRequest::Agent { operation: Operation::Run(id), .. } if *id == run_id
            )
        };
        answer(
            &mut server_stream,
            run_request,
            ServerResponse::Agent(reply),
        );
        answer(
            &mut server_stream,
            run_request,
            ServerResponse::Agent(Reply::Status { agent, run }),
        );
        let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert!(matches!(
            request.request,
            ClientRequest::Agent {
                operation: Operation::List,
                ..
            }
        ));
        assert!(
            read_frame::<ClientEnvelope>(&mut server_stream)
                .unwrap()
                .is_none()
        );
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    let waited = client
        .wait_agents(
            Authority::default(),
            &[target],
            false,
            false,
            Duration::from_secs(1),
        )
        .unwrap();
    assert!(waited.timed_out);
    assert_eq!(waited.statuses[0].run.state, State::Running);
    assert_eq!(
        wait_data(&waited.statuses, false, true, "timeout")["outcome"],
        "timed_out"
    );
    drop(client);
    server.join().unwrap();
}

#[test]
fn bounded_wait_returns_last_known_run_without_polling_after_deadline() {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let (run_id, expected) = running();
    let response = expected.clone();
    let server = thread::spawn(move || {
        answer(&mut server_stream, |_| true, connected());
        answer(
            &mut server_stream,
            |request| matches!(request, ClientRequest::Agent { operation: Operation::Run(id), .. } if *id == run_id),
            ServerResponse::Agent(response),
        );
        assert!(
            read_frame::<ClientEnvelope>(&mut server_stream)
                .unwrap()
                .is_none(),
            "no request after the polling deadline"
        );
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    let waited = client
        .wait_agents(
            Authority::default(),
            &[WaitTarget::Run(run_id)],
            false,
            false,
            Duration::from_millis(100),
        )
        .unwrap();
    assert!(waited.timed_out);
    assert_eq!(waited.ended_by(), "timeout");
    assert_eq!(waited.statuses, vec![status_reply(expected).unwrap()]);
    assert_eq!(
        client.test_stream().read_timeout().unwrap(),
        Some(IO_TIMEOUT)
    );
    drop(client);
    server.join().unwrap();
}

#[test]
fn wait_error_names_last_known_state_on_connection_loss() {
    let (_, expected) = running();
    let status = status_reply(expected).unwrap();
    let lost = wait_error(ControlError::ConnectionClosed, &[status]);
    assert_eq!(lost.kind, "connection");
    assert_eq!(error_exit_code(&lost), ExitCode::FAILURE);
    assert!(
        lost.message.contains("last known state: Running"),
        "{}",
        lost.message
    );

    let without_status = wait_error(ControlError::ConnectionClosed, &[]);
    assert_eq!(without_status.kind, "connection");
    assert_eq!(error_exit_code(&without_status), ExitCode::FAILURE);
    assert!(
        !without_status.message.contains("last known"),
        "{}",
        without_status.message
    );
}

#[test]
fn a_message_for_a_waiting_agent_ends_its_wait() {
    use cagents::agent_execution::mailbox::{Inbox, Message, Party, State};
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let (run_id, status) = running();
    let message = Message {
        id: cagents::model::MessageId::new(),
        from: Party::user(),
        to: Party::user(),
        reply_to: None,
        body: "Use the staging database".into(),
        wait_until_ms: None,
        state: State::Read,
        created_ms: 0,
    };
    let delivered = vec![message.clone()];
    let inbox = |request: &ClientRequest| {
        matches!(
            request,
            ClientRequest::Agent {
                operation: Operation::PeekInbox(Inbox {
                    all: false,
                    replies_to: None
                }),
                ..
            }
        )
    };
    let server = thread::spawn(move || {
        answer(&mut server_stream, |_| true, connected());
        answer(
            &mut server_stream,
            |request| {
                matches!(
                    request,
                    ClientRequest::Agent {
                        operation: Operation::Run(_),
                        ..
                    }
                )
            },
            ServerResponse::Agent(status),
        );
        answer(
            &mut server_stream,
            inbox,
            ServerResponse::Agent(Reply::Inbox(Vec::new())),
        );
        answer(
            &mut server_stream,
            |request| {
                matches!(
                    request,
                    ClientRequest::Agent {
                        operation: Operation::Run(_),
                        ..
                    }
                )
            },
            ServerResponse::Agent(running().1),
        );
        answer(
            &mut server_stream,
            inbox,
            ServerResponse::Agent(Reply::Inbox(delivered)),
        );
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    let waited = client
        .wait_agents(
            Authority::default(),
            &[WaitTarget::Run(run_id)],
            false,
            true,
            Duration::from_secs(30),
        )
        .unwrap();
    assert!(!waited.timed_out);
    assert_eq!(waited.ended_by(), "messages");
    assert_eq!(waited.messages, vec![message]);
    server.join().unwrap();
    let printed = arrived_lines(&waited.messages);
    assert!(
        printed.contains("Messages arrived while waiting"),
        "{printed}"
    );
    assert!(printed.contains("  Use the staging database"), "{printed}");
    assert_eq!(
        super::super::format::hint(&arrived_steps(
            "cagents",
            &waited.messages,
            "cagents agent wait 1a2b3c4d".into()
        )),
        format!(
            "hint: `cagents reply {} MESSAGE` answers it; \
                 `cagents agent wait 1a2b3c4d` waits again",
            cagents::agent_execution::mailbox::short(waited.messages[0].id)
        )
    );
    assert!(arrived_steps("cagents", &[], "again".into()).is_empty());
}

/// An agent reading another's requests sees what each action does, as
/// a plan's approvals differ only in the mode they name, and the whole
/// of a description that runs to several lines.
#[test]
fn requests_say_what_each_action_does() {
    use cagents::chat::{Choice, Field, Request, RequestKind};
    let choice = |id: &str, label: &str, description: &str| Choice {
        id: id.into(),
        label: label.into(),
        description: description.into(),
    };
    let request = Request {
        kind: RequestKind::Plan,
        id: "plan-1".into(),
        title: "Claude proposed a plan".into(),
        description: "# Plan\n\n1. Edit".into(),
        fields: vec![Field {
            id: "feedback".into(),
            label: "What should change?".into(),
            description: "Optional.".into(),
            choices: vec![],
            multiple: false,
            secret: false,
            initial: String::new(),
            choices_only: false,
        }],
        actions: vec![
            choice("approve:manual", "Approve", "Asks first."),
            choice("deny", "Deny", ""),
        ],
        subject: None,
    };
    let agent = AgentId::new();
    let claude = Request {
        kind: RequestKind::Question,
        title: "Claude questions".into(),
        description: cagents::chat::CLAUDE_QUESTION_WAITING.into(),
        fields: vec![Field {
            id: "Which crash report?".into(),
            label: "Report".into(),
            description: "Which crash report?".into(),
            ..request.fields[0].clone()
        }],
        ..request.clone()
    };
    let text = requests_lines(agent, std::slice::from_ref(&request), Handles::default());
    assert!(
        text.starts_with(
            "request plan-1: Claude proposed a plan\n  # Plan\n\n  1. Edit\n  actions:\n    approve:manual  Approve: Asks first.\n    deny\n  --field feedback=…  What should change? Optional.\n"
        ),
        "{text}"
    );
    let text = requests_lines(agent, std::slice::from_ref(&claude), Handles::default());
    assert!(
        text.contains("  --field Report=…  Which crash report?\n"),
        "{text}"
    );

    // One says when its choices aren't the only answers, and what is secret.
    let field = |id: &str, choices_only, secret| Field {
        id: id.into(),
        label: String::new(),
        description: String::new(),
        choices: if secret {
            vec![]
        } else {
            vec![choice("pg", "", ""), choice("sqlite", "", "")]
        },
        multiple: false,
        secret,
        initial: String::new(),
        choices_only,
    };
    let form = Request {
        kind: RequestKind::Question,
        fields: vec![
            field("database", false, false),
            field("engine", true, false),
            field("password", false, true),
        ],
        ..request.clone()
    };
    let text = requests_lines(agent, &[form], Handles::default());
    assert!(
        text.contains(
            "\n  --field database=… (one of pg, sqlite, or an answer of your own)\
             \n  --field engine=… (one of pg, sqlite)\
             \n  --field password=… (secret, and this command shows what you type)\n"
        ),
        "{text}"
    );

    // What it asked to save is named with where to decide it, before what can
    // be answered here.
    let saved = Some("Save the command “Release notes”");
    let decide = "waits for the person's approval: Save the command “Release notes”\n  \
        They decide it with Review request in its chat, in the cagents window on its computer";
    let untimed = BTreeMap::new();
    assert_eq!(
        asks_lines(agent, &[], saved, Handles::default(), &untimed, 0),
        decide
    );
    let both = asks_lines(
        agent,
        std::slice::from_ref(&request),
        saved,
        Handles::default(),
        &untimed,
        0,
    );
    assert!(
        both.starts_with(&format!("{decide}\nrequest plan-1: ")),
        "{both}"
    );
    assert!(
        asks_lines(agent, &[], None, Handles::default(), &untimed, 0)
            .ends_with("is not waiting on anything")
    );

    // One the caller has no answer to give offers none, and still says what
    // is asked.
    let unanswerable = Request {
        id: "theirs".into(),
        description: "Ask the person to answer it.".into(),
        actions: vec![],
        ..claude
    };
    assert_eq!(
        requests_lines(
            agent,
            std::slice::from_ref(&unanswerable),
            Handles::default()
        ),
        "request theirs: Claude questions\n  Ask the person to answer it.\n  actions: (none accepted here)\n  asks:  Report: Which crash report?"
    );
    let text = requests_lines(agent, &[unanswerable, request.clone()], Handles::default());
    assert!(text.contains(" plan-1 ACTION"), "{text}");
    // A patch keeps its tabs and shows what would act on the terminal.
    let patch = Request {
        kind: RequestKind::Approval,
        title: "File change approval".into(),
        description: "/work/a.rs\n\n```diff\n+\tlet a = 1;\u{1b}[2K\u{202e}\n```".into(),
        fields: vec![],
        actions: vec![choice(
            "accept",
            "Allow this folder in this chat",
            cagents::chat::subject::ACCEPTS_FOLDER,
        )],
        ..request
    };
    let text = requests_lines(agent, &[patch], Handles::default());
    assert!(
        text.contains(
            "\n    accept  Allow this folder in this chat: Codex may keep writing in that folder \
             until this chat closes.\n"
        ),
        "{text}"
    );
    assert!(
        text.contains("\n  +\tlet a = 1;\\u{1b}[2K\\u{202e}\n  ```\n"),
        "{text}"
    );
}

#[test]
fn requests_shell_quote_multi_word_field_keys_and_prefer_unique_headers() {
    use cagents::chat::{Choice, Field, Request, RequestKind};
    let choice = |id: &str| Choice {
        id: id.into(),
        label: id.into(),
        description: String::new(),
    };
    let question = |id: &str, label: &str, description: &str, choices: Vec<Choice>| Field {
        id: id.into(),
        label: label.into(),
        description: description.into(),
        choices,
        multiple: false,
        secret: false,
        initial: String::new(),
        choices_only: false,
    };
    let base = Request {
        kind: RequestKind::Question,
        id: "fw-qreq-1".into(),
        title: "Claude questions".into(),
        description: cagents::chat::CLAUDE_QUESTION_WAITING.into(),
        fields: Vec::new(),
        actions: vec![choice("allow"), choice("deny")],
        subject: None,
    };
    let agent = AgentId::new();

    // Unique short header is shown unquoted; multi-word unique header is quoted;
    // simple single-word IDs stay unquoted.
    let single = Request {
        fields: vec![
            question(
                "Which style should the How to run it section use?",
                "Style",
                "Which style should the How to run it section use?",
                vec![choice("Brief"), choice("Detailed")],
            ),
            question(
                "Which rate limiting algorithm should we implement?",
                "Rate limit",
                "Which rate limiting algorithm should we implement?",
                vec![choice("Token bucket"), choice("Sliding window")],
            ),
            question("engine", "Engine", "Pick one.", vec![choice("pg")]),
        ],
        ..base.clone()
    };
    let text = requests_lines(agent, &[single], Handles::default());
    assert!(
        text.contains(
            "  --field Style=…  Which style should the How to run it section use? (one of Brief, Detailed, or an answer of your own)\n"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "  --field 'Rate limit=…'  Which rate limiting algorithm should we implement? (one of Token bucket, Sliding window, or an answer of your own)\n"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "  --field engine=…  Engine: Pick one. (one of pg, or an answer of your own)\n"
        ),
        "{text}"
    );

    // Ambiguous duplicate headers, unlabeled multi-word keys, apostrophes, shell
    // metacharacters, hyphen-prefixed keys, '=' in IDs, and headers that collide
    // with another field's ID all format as valid, pasteable `--field` flags.
    let quoted = Request {
        fields: vec![
            question(
                "Which header style?",
                "Style",
                "Which header style?",
                vec![],
            ),
            question(
                "Which footer style?",
                "Style",
                "Which footer style?",
                vec![],
            ),
            question("What's the target?", "", "What's the target?", vec![]),
            question("foo$bar", "", "", vec![]),
            question("-foo", "", "", vec![]),
            question("- Which option?", "", "- Which option?", vec![]),
            question("a=b", "Equation", "Set a=b", vec![]),
            question("mode", "Mode", "", vec![]),
            question(
                "Which mode should it use?",
                "Mode",
                "Which mode should it use?",
                vec![],
            ),
        ],
        ..base
    };
    let text = requests_lines(agent, &[quoted], Handles::default());
    assert!(
        text.contains("  --field 'Which header style?=…'  Style\n"),
        "{text}"
    );
    assert!(
        text.contains("  --field 'Which footer style?=…'  Style\n"),
        "{text}"
    );
    assert!(
        text.contains("  --field 'What'\\''s the target?=…'\n"),
        "{text}"
    );
    assert!(text.contains("  --field 'foo$bar=…'\n"), "{text}");
    assert!(text.contains("  --field=-foo=…\n"), "{text}");
    assert!(text.contains("  --field='- Which option?=…'\n"), "{text}");
    assert!(text.contains("  --field Equation=…  Set a=b\n"), "{text}");
    assert!(text.contains("  --field mode=…  Mode\n"), "{text}");
    assert!(
        text.contains("  --field 'Which mode should it use?=…'  Mode\n"),
        "{text}"
    );
}

fn parse(arguments: &[&str]) -> AgentCommand {
    let cli = Cli::try_parse_from(["cagents", "agent"].iter().chain(arguments)).unwrap();
    let TopCommand::Agent { command } = cli.command else {
        panic!("agent command")
    };
    command
}

#[test]
fn text_sources_enforce_byte_limits_without_truncation() {
    let text = "éé";
    assert_eq!(
        read_bounded_text(text.as_bytes(), "prompt", 4).unwrap(),
        text
    );
    let error = read_bounded_text(text.as_bytes(), "prompt", 3).unwrap_err();
    assert!(error.message.contains("exceeds 3 bytes"));
    assert!(read_bounded_text(&b"\xff"[..], "message", 8).is_err());
    assert!(read_text(Some("12345".into()), None, "message", "", 4).is_err());
    let prompt = PromptArgs {
        text: None,
        prompt_file: None,
        flag: Some("x".repeat(cagents::agent_execution::MAX_PROMPT_BYTES + 1)),
    };
    assert!(read(prompt).unwrap_err().message.contains("exceeds"));
    let legacy_literal = PromptArgs {
        text: None,
        prompt_file: None,
        flag: Some("-".into()),
    };
    assert_eq!(read(legacy_literal).unwrap(), "-");
}

#[test]
fn oversized_reader_consumes_only_the_limit_and_one_sentinel_byte() {
    let mut reader = io::Cursor::new(vec![b'x'; 4096]);
    assert!(read_bounded_text(&mut reader, "message", 16).is_err());
    assert_eq!(reader.position(), 17);
}

#[test]
fn prompt_and_message_files_share_bounded_reads_and_keep_path_errors() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("input.txt");
    std::fs::write(&path, "éé").unwrap();
    assert_eq!(
        read_text(None, Some(path.clone()), "prompt", "", 4).unwrap(),
        "éé"
    );
    let dashed = directory.path().join("dashed.txt");
    std::fs::write(&dashed, "--not-a-flag\n- item").unwrap();
    assert_eq!(
        read_text(None, Some(dashed), "message", "", 64).unwrap(),
        "--not-a-flag\n- item"
    );
    let error = read_text(None, Some(path.clone()), "message", "", 3).unwrap_err();
    assert!(error.message.contains("exceeds 3 bytes"));
    assert!(error.message.contains("input.txt"));
    std::fs::remove_file(&path).unwrap();
    assert!(
        read_text(None, Some(path), "prompt", "", 4)
            .unwrap_err()
            .message
            .contains("input.txt")
    );
}

#[test]
fn spawn_preserves_exact_prompt_target_and_retry_key() {
    let AgentCommand::Spawn {
        prompt,
        provider,
        repository,
        directory,
        retry,
        account,
        surface,
        wait,
        ..
    } = parse(&[
        "spawn",
        "--provider",
        "codex",
        "--project",
        "/repo",
        "--directory",
        "/repo/worktree",
        "--idempotency-key",
        "task-42",
        "--account",
        "codex/system",
        "--surface",
        "terminal",
        "--wait",
        "Investigate and report",
    ])
    else {
        panic!("agent spawn")
    };
    assert_eq!(read(prompt).unwrap(), "Investigate and report");
    assert_eq!(provider, Some(Provider::Codex));
    assert_eq!(repository.unwrap(), Path::new("/repo"));
    assert_eq!(directory.unwrap(), Path::new("/repo/worktree"));
    assert_eq!(retry_key(retry), "task-42");
    assert_eq!(account.unwrap().to_string(), "codex/system");
    assert_eq!(surface, "terminal");
    assert!(wait.wait);
}

#[test]
fn spawn_needs_only_a_prompt_and_keys_each_attempt() {
    let AgentCommand::Spawn {
        prompt,
        provider,
        repository,
        directory,
        retry,
        wait,
        ..
    } = parse(&["spawn", "Review the diff"])
    else {
        panic!("agent spawn")
    };
    assert_eq!(read(prompt).unwrap(), "Review the diff");
    assert!(provider.is_none() && repository.is_none() && directory.is_none());
    assert!(!wait.wait);
    let key = retry_key(retry);
    assert!(uuid::Uuid::parse_str(&key).is_ok(), "{key}");
    let AgentCommand::Spawn { prompt, .. } = parse(&["spawn", "--prompt", "legacy flag"]) else {
        panic!("agent spawn")
    };
    assert_eq!(read(prompt).unwrap(), "legacy flag");
    assert!(
        Cli::try_parse_from(["cagents", "agent", "spawn", "--provider", "gpt", "work"]).is_err()
    );
    assert!(
        Cli::try_parse_from(["cagents", "agent", "spawn", "a", "--prompt", "b"]).is_err(),
        "one prompt source"
    );
    let AgentCommand::Spawn {
        worktree,
        directory,
        ..
    } = parse(&["spawn", "--worktree", "/repo-linked", "work"])
    else {
        panic!("agent spawn")
    };
    assert_eq!(worktree.as_deref(), Some(Path::new("/repo-linked")));
    assert!(
        directory.is_none(),
        "the checkout supplies it when spawning"
    );
    assert!(
        Cli::try_parse_from([
            "cagents",
            "agent",
            "spawn",
            "--worktree",
            "/repo",
            "--channel",
            &ChannelId::new().to_string(),
            "work",
        ])
        .is_err(),
        "one placement"
    );
    for refused in [
        &["spawn", "--provider", "claude", "--fake-flag"][..],
        &["spawn", "--flag-like", "--wait"],
        &["spawn", "-z"],
        &["send", "1a2b", "--bogus-flag"],
        &["send", "1a2b", "-z"],
    ] {
        let error = Cli::try_parse_from(["cagents", "agent"].iter().chain(refused)).unwrap_err();
        assert_eq!(error.exit_code(), 2, "{refused:?}");
    }
    let AgentCommand::Spawn { prompt, wait, .. } =
        parse(&["spawn", "--wait", "--", "- fix the parser\n- add tests"])
    else {
        panic!("agent spawn")
    };
    assert_eq!(read(prompt).unwrap(), "- fix the parser\n- add tests");
    assert!(wait.wait);
    let AgentCommand::Spawn { prompt, wait, .. } = parse(&["spawn", "--wait", "--", "--flag-like"])
    else {
        panic!("agent spawn")
    };
    assert_eq!(read(prompt).unwrap(), "--flag-like");
    assert!(wait.wait);
    assert!(
        Cli::try_parse_from(["cagents", "agent", "spawn", "--timeout", "5", "work"]).is_err(),
        "a timeout means nothing without --wait"
    );
    let AgentCommand::Spawn { prompt, .. } = parse(&["spawn", "--provider", "codex"]) else {
        panic!("agent spawn")
    };
    assert!(
        read(prompt).is_err(),
        "standard input is read only when asked for"
    );
}

#[test]
fn continuation_names_the_interrupted_run_and_cannot_interrupt() {
    let id = RunId::new().to_string();
    for given in [&id, &id[..8], &id.to_ascii_uppercase()[..12]] {
        assert!(matches!(
            parse(&["send", "1a2b", "Continue", "--acknowledge-interrupted", given]),
            AgentCommand::Send { acknowledge_interrupted: Some(run), .. } if id.starts_with(&run)
        ));
    }
    for flags in [
        // A prompt in the ID's place, or too little of it, is no ID.
        vec!["--acknowledge-interrupted", "Go on"],
        vec!["--acknowledge-interrupted", &id[..3]],
        vec!["--acknowledge-interrupted", &id, "--interrupt"],
    ] {
        let mut args = vec!["cagents", "agent", "send", "1a2b", "Continue"];
        args.extend(flags);
        assert!(Cli::try_parse_from(args).is_err());
    }
}

/// The start of a run's ID acknowledges only the interruption its agent
/// stands at.
#[test]
fn a_shortened_run_id_acknowledges_only_the_agents_own_interruption() {
    let mut mine = summary(
        "abcdef00-0000-4000-8000-000000000001",
        "12345678-0000-4000-8000-000000000001",
    );
    mine.state = cagents::agent_execution::State::Interrupted;
    let mut other = summary(
        "abcdef00-0000-4000-8000-000000000002",
        "22345678-0000-4000-8000-000000000001",
    );
    other.state = cagents::agent_execution::State::Interrupted;
    let mut session = Session::new(&ServiceRequestContext::capture());
    session.summaries = Some(vec![mine.clone(), other.clone()]);
    assert_eq!(
        session.interrupted_run(mine.agent.id, "12345678").unwrap(),
        mine.run
    );
    for given in ["22345678", "9999"] {
        let error = session.interrupted_run(mine.agent.id, given).unwrap_err();
        assert!(error.message.contains("no interrupted run"), "{given}");
    }
    // A whole ID goes to the daemon as it is.
    assert_eq!(
        session
            .interrupted_run(mine.agent.id, &other.run.to_string())
            .unwrap(),
        other.run
    );
    mine.state = cagents::agent_execution::State::Succeeded;
    let agent = mine.agent.id;
    session.summaries = Some(vec![mine]);
    assert!(session.interrupted_run(agent, "12345678").is_err());
}

#[test]
fn a_follow_up_says_whether_it_went_now_or_waits() {
    use cagents::agent_execution::Start;
    let AgentCommand::Send { interrupt, .. } = parse(&["send", "1a2b", "Stop that"]) else {
        panic!("agent send")
    };
    assert!(
        !interrupt,
        "a busy agent's follow-up waits unless asked to interrupt"
    );
    let AgentCommand::Send { interrupt, .. } = parse(&["send", "1a2b", "Stop that", "--interrupt"])
    else {
        panic!("agent send")
    };
    assert!(interrupt);

    let mut standing = Run {
        id: cagents::model::RunId::new(),
        agent: cagents::model::AgentId::new(),
        state: State::Accepted,
        revision: 1,
        accepted_ms: 0,
        started_ms: None,
        finished_ms: None,
        provider_key: None,
        result: Default::default(),
    };
    assert_eq!(
        start_phrase(
            &Start::Sent { resumed: false },
            &standing,
            Handles::default()
        ),
        "; sending it to the agent"
    );
    assert!(
        start_phrase(
            &Start::Sent { resumed: true },
            &standing,
            Handles::default()
        )
        .contains("reopened")
    );
    let run = cagents::model::RunId::new();
    assert_eq!(
        start_phrase(
            &Start::Queued { behind: Some(run) },
            &standing,
            Handles::default()
        ),
        format!(
            "; it waits, unsent, until run {} ends, then starts",
            Handles::default().name(run)
        )
    );
    assert_eq!(
        start_phrase(
            &Start::Queued { behind: None },
            &standing,
            Handles::default()
        ),
        "; it waits, unsent, and starts once the agent can take it"
    );
    standing.result.diagnostic = Some(cagents::agent_execution::WAITS_FOR_SLOT.into());
    assert_eq!(
        start_phrase(
            &Start::Queued { behind: None },
            &standing,
            Handles::default()
        ),
        "; no agent slot is free, so it waits, unsent, and starts once one is"
    );
}

#[test]
fn an_interrupt_says_what_it_withdrew_and_what_runs_next() {
    use cagents::{agent_execution::Interrupted, model::RunId};
    let said = |withdrawn: &[RunId], next| {
        interrupted_queue(
            &Interrupted {
                withdrawn: withdrawn.to_vec(),
                next,
            },
            Handles::default(),
        )
    };
    let [one, two, message] = [RunId::new(), RunId::new(), RunId::new()];
    let name = |run| Handles::default().name(run);
    assert_eq!(said(&[], None), "");
    assert_eq!(
        said(&[one], Some(message)),
        format!(
            "\nWithdrew your waiting prompt, never sent: run {}\nWhat was waiting runs next: run {}",
            name(one),
            name(message)
        )
    );
    assert_eq!(
        said(&[one, two], None),
        format!(
            "\nWithdrew your 2 waiting prompts, never sent: runs {}, {}",
            name(one),
            name(two)
        )
    );
}

#[test]
fn an_interrupt_says_what_it_left_running_once_the_turn_has_ended() {
    use cagents::agent::{
        ActivityState,
        background::{Background, Task, Tasks},
        standing::Standing,
    };
    let sample = |state, standing, command: Option<&str>| {
        let mut entry = super::super::sessions::tests::entry();
        entry.state = state;
        let mut member = super::super::sessions::tests::live(entry);
        member.standing = standing;
        member.background = command.map(|command| Background {
            tasks: Tasks::new([Task::new(None, command, true)]),
            ..Default::default()
        });
        member
    };
    // What is said, with how many times the agent was read.
    let said = |samples: Vec<Member>, timeout| {
        let mut reads = 0;
        let member = once_interrupted(
            |_| {
                let member = samples.get(reads).or(samples.last()).cloned();
                reads += 1;
                member
            },
            Duration::ZERO,
            timeout,
        );
        let (mut human, mut data) = ("Interrupted agent 1234".to_owned(), json!({}));
        tell_left_running(&mut human, &mut data, member.as_ref(), 0);
        (human, data, reads)
    };
    let long = Duration::from_secs(60);
    let stopping = || sample(ActivityState::Working, Some(Standing::Stopping), None);
    let idle = || sample(ActivityState::Idle, Some(Standing::Idle), None);
    let left = |standing| sample(ActivityState::LeftRunning, standing, Some("npm run dev"));
    let says = "A background command is still running: npm run dev";

    // The turn ends, and only then is what still runs known.
    let (human, data, reads) = said(
        vec![stopping(), idle(), left(Some(Standing::Background))],
        long,
    );
    assert_eq!(human, format!("Interrupted agent 1234\n{says}"));
    assert_eq!(
        data,
        json!({"standing": Standing::Background.name(), "background": says})
    );
    assert_eq!(reads, 3);

    // A turn that waited for the command no longer does once it ended.
    let waiting = sample(
        ActivityState::Background,
        Some(Standing::Background),
        Some("npm run dev"),
    );
    let (human, ..) = said(vec![waiting, left(Some(Standing::Background))], long);
    assert_eq!(human, format!("Interrupted agent 1234\n{says}"));

    // A daemon that predates standings.
    let working = |standing| sample(ActivityState::Working, standing, None);
    let (human, data, _) = said(vec![working(None), left(None)], long);
    assert_eq!(human, format!("Interrupted agent 1234\n{says}"));
    assert_eq!(data, json!({"background": says}));

    // A saved request is named ahead of the turn that was told to stop.
    let hidden = || working(Some(Standing::Approval));
    let (human, _, reads) = said(
        vec![hidden(), hidden(), left(Some(Standing::Background))],
        long,
    );
    assert_eq!(human, format!("Interrupted agent 1234\n{says}"));
    assert_eq!(reads, 3);

    // Nothing left, other work under way, or an agent that can't be read.
    for (samples, count) in [
        (vec![idle()], 2),
        (vec![working(Some(Standing::Working))], 2),
        (Vec::new(), 1),
    ] {
        let (human, data, reads) = said(samples, long);
        assert_eq!(human, "Interrupted agent 1234");
        assert!(data.get("background").is_none(), "{data}");
        assert_eq!(reads, count);
    }

    let (human, data, _) = said(vec![stopping()], Duration::ZERO);
    assert_eq!(
        human,
        "Interrupted agent 1234\nIt was told to stop, and its turn hasn't ended yet."
    );
    assert_eq!(data["standing"], Standing::Stopping.name());

    // Once it can't be read any more, what was read last is told.
    let mut samples = [stopping()].into_iter();
    let last = once_interrupted(|_| samples.next(), Duration::ZERO, long);
    assert_eq!(last, Some(stopping()));
}

/// A service that stops answering, at either of the two reads, holds up an
/// interrupt that worked no longer than its look-again may take. It isn't
/// asked again, and no other is started for it.
#[test]
fn an_interrupt_waits_only_briefly_for_a_service_that_stopped_answering() {
    use cagents::{
        agent::{
            ActivityState,
            background::{Background, Task, Tasks},
        },
        agent_execution::directory::Sessions,
        terminal::ipc::capabilities::Capabilities,
    };
    use std::io::Read as _;

    let mut entry = super::super::sessions::tests::entry();
    entry.state = ActivityState::LeftRunning;
    let agent = entry.delegation.as_ref().unwrap().agent;
    let mut member = super::super::sessions::tests::live(entry);
    member.background = Some(Background {
        tasks: Tasks::new([Task::new(None, "npm run dev", true)]),
        ..Default::default()
    });
    for listed in [None, Some(member)] {
        let (client, mut stream) = UnixStream::pair().unwrap();
        let sessions = listed.clone();
        let service = thread::spawn(move || {
            let hello: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            let welcome = ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(hello.request_id),
                proof: proof(),
                message: ServerMessage::Response {
                    response: connected(),
                },
            };
            let offer = Capabilities::only(Capability::AgentStandings);
            write_frame(&mut stream, &offer.with_frame(welcome)).unwrap();
            if let Some(member) = sessions {
                answer(
                    &mut stream,
                    |request| {
                        matches!(
                            request,
                            ClientRequest::Agent {
                                operation: Operation::Sessions(Scope::All),
                                ..
                            }
                        )
                    },
                    ServerResponse::Agent(Reply::Sessions(Sessions {
                        caller: None,
                        scope: Scope::All,
                        sessions: vec![member],
                    })),
                );
            }
            // The next request gets no answer, and then the caller is gone.
            let mut unanswered = Vec::new();
            stream.read_to_end(&mut unanswered).unwrap();
            assert!(!unanswered.is_empty());
        });

        let mut session = Session::new(&ServiceRequestContext::capture());
        session.connection = Some(ControlClient::from_stream(client).unwrap());
        let started = Instant::now();
        let mut reads = 0;
        let last = once_interrupted(
            |deadline| {
                reads += 1;
                session.members_before(&[agent], Some(deadline)).pop()
            },
            Duration::ZERO,
            Duration::from_millis(300),
        );
        assert!(started.elapsed() < IO_TIMEOUT, "{:?}", started.elapsed());
        assert_eq!(reads, 1);
        // What the first read said is still told.
        assert_eq!(last, listed);
        assert!(session.connection.is_none());
        let deadline = Instant::now() + Duration::from_secs(60);
        assert!(session.members_before(&[agent], Some(deadline)).is_empty());
        assert!(session.connection.is_none(), "it started none");
        service.join().unwrap();
    }
}

#[test]
fn an_interrupting_prompt_that_stopped_nothing_is_not_to_be_retried() {
    let run = cagents::model::RunId::new();
    let message = format!(
        "Nothing was stopped: the reason. Run {run} {}",
        cagents::agent_execution::WAITS_NEXT
    );
    let error = with_retry_key(AppError::new("daemon", message.clone()), "k1");
    assert_eq!(error.message, message);
    assert_eq!(error.details, Some(json!({ "run": run })));
}

#[test]
fn only_a_retry_that_can_still_start_the_work_names_its_key() {
    use cagents::agent_execution::{ENDED, NOT_SENT, OUTCOME_UNKNOWN};
    let lost = with_retry_key(AppError::new("daemon", "The connection closed"), "k1");
    assert!(
        lost.message
            .ends_with("retry with --idempotency-key k1 to avoid starting the work twice"),
        "{}",
        lost.message
    );
    assert_eq!(lost.details.unwrap()["idempotency_key"], "k1");
    for ended in [
        format!("{NOT_SENT}run 1 ended before the agent received it. Resume it from its pane."),
        format!(
            "{OUTCOME_UNKNOWN}run 1 was interrupted without proof of whether the agent received it."
        ),
        format!("{ENDED}run 1 ended cancelled after the agent received it. Interrupted."),
    ] {
        let error = with_retry_key(AppError::new("daemon", ended.clone()), "k1");
        assert_eq!(
            error.message, ended,
            "retrying its key reports the same end"
        );
        assert!(error.details.is_none());
    }
    let refused = |message: &str| {
        with_retry_key(
            protocol_error(ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                message: message.into(),
                retryable: false,
            }),
            "k1",
        )
    };
    let taken = refused("You already have an open agent named three");
    assert_eq!(taken.message, "You already have an open agent named three");
    assert_eq!(taken.details.unwrap()["idempotency_key"], "k1");
    assert!(
        refused("Run 1a2b3c4d has not started: the reason")
            .message
            .contains("--idempotency-key k1"),
        "an accepted run that waits can still be started"
    );
}

#[test]
fn a_client_cannot_mint_a_message_run_key() {
    let mut request = cagents::agent_execution::Submit {
        name: None,
        destination: cagents::agent_execution::Destination::Existing(cagents::model::AgentId::new()),
        prompt: "Carry on".into(),
        idempotency_key: format!(
            "{}{}",
            cagents::agent_execution::MESSAGE_RUN_KEY,
            cagents::model::MessageId::new()
        ),
    };
    // The daemon's courier makes such requests itself, so they are well
    // formed; only a client is refused them.
    assert!(request.validate().is_ok());
    assert!(
        request
            .validate_client()
            .unwrap_err()
            .contains("reserved for messages")
    );
    // Nor can a client claim a session's message as its own.
    request.idempotency_key =
        cagents::agent_execution::owner_run_key(cagents::model::TerminalId::new(), "retry-1");
    assert!(request.validate().is_ok());
    assert!(
        request
            .validate_client()
            .unwrap_err()
            .contains("reserved for messages")
    );
    request.idempotency_key = "retry-1".into();
    assert!(request.validate_client().is_ok());
}

#[test]
fn follow_ups_and_controls_take_handles_positionally() {
    let AgentCommand::Send { agent, prompt, .. } = parse(&["send", "1a2b", "Now add tests"]) else {
        panic!("agent send")
    };
    assert_eq!(agent, "1a2b");
    assert_eq!(read(prompt).unwrap(), "Now add tests");
    let AgentCommand::Wait {
        handles,
        any,
        timeout,
        show,
    } = parse(&["wait", "1a2b", "9f8e", "--any", "--timeout", "5", "--full"])
    else {
        panic!("agent wait")
    };
    assert_eq!(handles, ["1a2b", "9f8e"]);
    assert!(any && show.full);
    assert_eq!(timeout, 5.0);
    assert_eq!(show.tail, 400);
    assert!(matches!(parse(&["wait"]), AgentCommand::Wait { handles, .. } if handles.is_empty()));
    assert!(
        matches!(parse(&["close", "1a2b", "9f8e"]), AgentCommand::Close { agents, interrupted: false } if agents == ["1a2b", "9f8e"])
    );
    assert!(Cli::try_parse_from(["cagents", "agent", "close"]).is_err());
    assert!(
        matches!(parse(&["status", "1a2b", "9f8e"]), AgentCommand::Status { agents, .. } if agents == ["1a2b", "9f8e"])
    );
    assert!(Cli::try_parse_from(["cagents", "agent", "status"]).is_err());
    assert!(matches!(
        parse(&["requests"]),
        AgentCommand::Requests {
            agent: None,
            all: false
        }
    ));
    assert!(matches!(
        parse(&["requests", "--all"]),
        AgentCommand::Requests {
            agent: None,
            all: true
        }
    ));
    assert!(Cli::try_parse_from(["cagents", "agent", "requests", "1a2b", "--all"]).is_err());
    assert!(
        Cli::try_parse_from([
            "cagents", "agent", "status", "1a2b", "--full", "--tail", "3"
        ])
        .is_err()
    );
    let AgentCommand::Answer {
        agent,
        request,
        action,
        fields,
    } = parse(&[
        "answer",
        "1a2b",
        "request-1",
        "submit",
        "--field",
        "scope=api",
        "--field",
        "scope=ui",
    ])
    else {
        panic!("agent answer")
    };
    assert_eq!((agent.as_str(), request.as_str()), ("1a2b", "request-1"));
    assert_eq!(action, "submit");
    assert_eq!(
        answers(&fields).unwrap(),
        vec![cagents::chat::Answer {
            field: "scope".into(),
            values: vec!["api".into(), "ui".into()],
        }]
    );
    assert!(answers(&["scope".into()]).is_err());
    assert!(
        matches!(parse(&["interrupt", "1a2b"]), AgentCommand::Interrupt { agent, including_subagents: false } if agent == "1a2b")
    );
}

#[test]
fn an_answer_names_its_prompt_and_a_refused_one_says_how_to_read_the_next() {
    assert_eq!(
        answered_line(Some("Claude: Bash\u{1b}[2J"), "r0f", "allow"),
        "Answered \"Claude: Bash\\u{1b}[2J\" with allow"
    );
    for untitled in [None, Some(" ")] {
        assert_eq!(
            answered_line(untitled, "r0f", "allow"),
            "Answered r0f with allow"
        );
    }
    let gone = unanswered(AppError::new("agent", cagents::chat::PROMPT_GONE), "1a2b");
    assert!(gone.message.starts_with(cagents::chat::PROMPT_GONE));
    assert!(
        gone.message
            .ends_with(" agent requests 1a2b` lists what it asks now"),
        "{}",
        gone.message
    );
    let other = unanswered(AppError::new("agent", "Try again"), "1a2b");
    assert_eq!(other.message, "Try again");
}

#[test]
fn interrupt_requires_explicit_background_permission() {
    assert!(
        matches!(parse(&["interrupt", "1a2b", "--including-subagents"]),
        AgentCommand::Interrupt { agent, including_subagents: true } if agent == "1a2b")
    );
}

#[test]
fn set_and_send_name_the_settings_they_change() {
    use cagents::agent_execution::Settings;
    let settings = |arguments: &[&str]| match parse(arguments) {
        AgentCommand::Set { agent, settings } => {
            assert_eq!(agent, "1a2b");
            settings.settings()
        }
        AgentCommand::Send { settings, .. } => settings.settings(),
        command => panic!("{command:?}"),
    };
    assert_eq!(
        settings(&["set", "1a2b", "--model", "opus", "--effort", "high"]),
        Some(Settings {
            model: Some("opus".into()),
            reasoning_effort: Some("high".into()),
            fast: None,
        })
    );
    // Spawn's name for the effort works too.
    assert_eq!(
        settings(&["set", "1a2b", "--reasoning-effort", "low", "--no-fast"]),
        Some(Settings {
            model: None,
            reasoning_effort: Some("low".into()),
            fast: Some(false),
        })
    );
    assert_eq!(
        settings(&["set", "1a2b", "--fast"]).and_then(|settings| settings.fast),
        Some(true)
    );
    assert_eq!(
        settings(&["send", "1a2b", "go on", "--model", "haiku"]).and_then(|s| s.model),
        Some("haiku".into())
    );
    assert_eq!(settings(&["send", "1a2b", "go on"]), None);
    // `set` changes something, and fast mode one way.
    for arguments in [
        &["cagents", "agent", "set", "1a2b"][..],
        &["cagents", "agent", "set", "1a2b", "--fast", "--no-fast"],
    ] {
        assert!(Cli::try_parse_from(arguments).is_err(), "{arguments:?}");
    }
    assert!(matches!(parse(&["spawn", "--effort", "high", "go"]),
        AgentCommand::Spawn { reasoning_effort: Some(effort), .. } if effort == "high"));
}

#[test]
fn a_settings_change_says_what_the_agent_uses_and_when() {
    use cagents::agent_execution::AppliedSettings;
    let applied = AppliedSettings {
        model: Some("opus".into()),
        reasoning_effort: Some("high".into()),
        fast: Some(false),
        confirmed: true,
        reopened: false,
        busy: false,
    };
    assert_eq!(
        settings_line("reviewer", &applied),
        "Agent reviewer now uses model opus, effort high, fast mode off"
    );
    // A chat showing the command still reads the run it was sent as.
    for human in [
        "Accepted agent 1a2b3c4d run 5e6f7a8b",
        "agent 1a2b3c4d (claude) run 5e6f7a8b Succeeded\n\nDone",
    ] {
        let mut output = CommandOutput {
            command: "agent.send",
            data: json!({}),
            human: human.into(),
        };
        add_settings(&mut output, "1a2b3c4d", &applied);
        assert!(
            output
                .human
                .contains("\nAgent 1a2b3c4d now uses model opus")
        );
        assert_eq!(output.data["settings"]["model"], "opus");
        assert_eq!(read_run(&output.human), read_run(human));
        assert_eq!(read_run(human).unwrap().agent, "1a2b3c4d");
    }
    assert_eq!(
        settings_line(
            "reviewer",
            &AppliedSettings {
                busy: true,
                ..applied.clone()
            }
        ),
        "Agent reviewer now uses model opus, effort high, fast mode off. A turn is under way; its next turn uses these"
    );
    assert_eq!(
        settings_line(
            "reviewer",
            &AppliedSettings {
                model: None,
                reasoning_effort: None,
                fast: None,
                confirmed: false,
                reopened: true,
                busy: false,
            }
        ),
        "Agent reviewer's provider took the change but hasn't confirmed it yet; it still reports its provider's default model. Its stopped chat was reopened to take them"
    );
}

fn summary(agent: &str, run: &str) -> Summary {
    Summary {
        agent: Agent {
            name: None,
            id: agent.parse().unwrap(),
            origin: cagents::agent_execution::Origin::User,
            placement: cagents::agent_execution::Placement::Channel(ChannelId::new()),
            spec: Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: "/repo".into(),
                    directory: "/repo".into(),
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            session: None,
            console: None,
            created_ms: 0,
            closed: false,
        },
        run: run.parse().unwrap(),
        state: cagents::agent_execution::State::Running,
    }
}

#[test]
fn a_wait_without_handles_is_for_agents_whose_run_is_unfinished() {
    use cagents::agent_execution::State;
    let listed = |number: u8, state| {
        let id = format!("{number:08}-0000-4000-8000-000000000001");
        Summary {
            state,
            ..summary(&id, &id)
        }
    };
    let targets = unfinished(&[
        listed(1, State::Running),
        listed(2, State::Succeeded),
        listed(3, State::Waiting),
        listed(4, State::Accepted),
        listed(5, State::Failed),
    ]);
    let named: Vec<_> = targets
        .iter()
        .map(|target| match target {
            WaitTarget::Agent { agent, .. } => agent.to_string()[..8].to_owned(),
            WaitTarget::Run(run) => panic!("{run} instead of its agent"),
        })
        .collect();
    assert_eq!(named, ["00000001", "00000003", "00000004"]);
}

#[test]
fn a_partial_close_names_what_closed_and_what_did_not() {
    let one = summary(
        "11111111-0000-4000-8000-000000000001",
        "21111111-0000-4000-8000-000000000001",
    );
    let two = summary(
        "33333333-0000-4000-8000-000000000001",
        "43333333-0000-4000-8000-000000000001",
    );
    let (closed, kept) = (one.agent.id, two.agent.id);
    let error = not_closed(
        Handles::among(&[one, two], &[]),
        &[closed],
        vec![(kept, AppError::new("agent.close", "It is still working."))],
    );
    assert_eq!(
        error.message,
        "Could not close 33333333: It is still working. Closed: 11111111"
    );
    assert_eq!(error.details, Some(json!({"failed": [kept]})));
}

#[test]
fn readable_agent_list_labels_waiting_and_unknown_results_with_an_empty_state() {
    assert_eq!(
        list_human(&[], &[], &[], &[], &[], "cagents", None, 200),
        "No open agents"
    );
    let mut entry = summary(
        "abcdef00-0000-4000-8000-000000000001",
        "12345678-0000-4000-8000-000000000001",
    );
    entry.agent.name = Some("reviewer\nnext".into());
    entry.state = cagents::agent_execution::State::Waiting;
    let human = list_human(
        std::slice::from_ref(&entry),
        &[],
        &[],
        &[],
        &[],
        "cagents",
        None,
        200,
    );
    assert_eq!(
        human,
        "AGENT     NAME           PROVIDER  STATE              RUN\n\
             abcdef00  reviewer next  claude    Waiting for input  12345678\n\
             (project at /repo)\n\
             hint: `cagents agent status abcdef00` shows its latest result; \
             `cagents agent requests abcdef00` lists what it asks"
    );
    entry.state = cagents::agent_execution::State::Interrupted;
    assert!(
        list_human(&[entry], &[], &[], &[], &[], "cagents", None, 200).contains("Outcome unknown")
    );
}

/// A listing says how a provider ended that failed its agent's run, as
/// `agent status` does, and only of that run.
#[test]
fn an_agent_whose_provider_crashed_says_how_it_ended() {
    let mut entry = summary(
        "abcdef00-0000-4000-8000-000000000001",
        "12345678-0000-4000-8000-000000000001",
    );
    let stopped = [AgentLost {
        agent: entry.agent.id,
        why: "crashed while it was working".into(),
        name: None,
        exit: Some("signal 9".into()),
    }];
    entry.state = State::Failed;
    let human = list_human(
        std::slice::from_ref(&entry),
        &[],
        &stopped,
        &[],
        &[],
        "cagents",
        None,
        200,
    );
    assert!(human.contains("Failed (signal 9)"), "{human}");
    let row = summary_row(&entry, &[], &stopped, &[], &[], false, Detail::Sparse);
    assert_eq!(
        (&row["state"], &row["exit"]),
        (&json!("failed"), &json!("signal 9"))
    );
    // Even after a crash is absent from `stopped` (settled or crashed on
    // startup), the listing still shows how the provider ended from status.
    let exits = [(entry.agent.id, "exit 2".into())];
    let human = list_human(
        std::slice::from_ref(&entry),
        &[],
        &[],
        &[],
        &exits,
        "cagents",
        None,
        200,
    );
    assert!(human.contains("Failed (exit 2)"), "{human}");
    assert!(!human.contains("STOPPED"), "{human}");
    let row = summary_row(&entry, &[], &[], &[], &exits, false, Detail::Sparse);
    assert_eq!(
        (&row["state"], &row["exit"]),
        (&json!("failed"), &json!("exit 2"))
    );
    assert!(row.get("stopped").is_none());
    for state in [State::Running, State::Succeeded, State::Cancelled] {
        entry.state = state;
        let human = list_human(
            std::slice::from_ref(&entry),
            &[],
            &stopped,
            &[],
            &exits,
            "cagents",
            None,
            200,
        );
        assert!(
            !human.contains("signal 9") && !human.contains("exit 2"),
            "{human}"
        );
        let row = summary_row(&entry, &[], &stopped, &[], &exits, false, Detail::Sparse);
        assert!(row.get("exit").is_none());
    }
}

#[test]
fn failed_exit_reads_only_a_matching_failed_run_with_a_provider_exit() {
    use cagents::agent_execution::ProviderExit;
    let (_, reply) = running();
    let mut status = status_reply(reply).unwrap();
    let run_id = status.run.id;
    status.run.state = State::Failed;
    status.state = State::Failed;
    status.run.result.diagnostic = Some(ProviderExit::Status(2).diagnostic());
    assert_eq!(failed_exit(&status, run_id).as_deref(), Some("exit 2"));
    assert_eq!(failed_exit(&status, RunId::new()), None);

    status.run.result.diagnostic = Some(ProviderExit::Signal(9).diagnostic());
    assert_eq!(failed_exit(&status, run_id).as_deref(), Some("signal 9"));

    status.run.result.diagnostic = Some("You've hit your limit".into());
    assert_eq!(failed_exit(&status, run_id), None);

    status.run.state = State::Cancelled;
    status.run.result.diagnostic = Some(ProviderExit::Status(2).diagnostic());
    assert_eq!(failed_exit(&status, run_id), None);
}

/// What an agent lost when the computer stopped shows beside a run that
/// succeeded, and not while a run of its own goes on.
#[test]
fn an_agent_cut_off_after_its_run_says_so() {
    let mut entry = summary(
        "abcdef00-0000-4000-8000-000000000001",
        "12345678-0000-4000-8000-000000000001",
    );
    let why = "cut off; 1 command was still running: Run host tests";
    let lost = |agent, name: Option<&str>| AgentLost {
        agent,
        why: why.to_owned(),
        name: name.map(str::to_owned),
        exit: None,
    };
    let stopped = [lost(entry.agent.id, None)];
    entry.state = cagents::agent_execution::State::Succeeded;
    let human = list_human(
        std::slice::from_ref(&entry),
        &[],
        &stopped,
        &[],
        &[],
        "cagents",
        None,
        200,
    );
    assert_eq!(
        human,
        "AGENT     PROVIDER  STATE      RUN       STOPPED\n\
             abcdef00  claude    Succeeded  12345678  cut off; 1 command was still running: Run host tests\n\
             (project at /repo)\n\
             hint: `cagents agent status abcdef00` shows its latest result; \
             `cagents agent send abcdef00 PROMPT` goes on with one that stopped"
    );
    let row = summary_row(&entry, &[], &stopped, &[], &[], false, Detail::Sparse);
    assert_eq!(row["stopped"], why);
    entry.state = cagents::agent_execution::State::Interrupted;
    assert!(
        list_human(
            std::slice::from_ref(&entry),
            &[],
            &[],
            &[],
            &[],
            "cagents",
            None,
            200,
        )
        .contains("`cagents agent send abcdef00 PROMPT` goes on with one that stopped")
    );
    entry.state = cagents::agent_execution::State::Running;
    assert!(
        !list_human(&[entry], &[], &stopped, &[], &[], "cagents", None, 200).contains("STOPPED")
    );
    assert_eq!(
        with_second_line("Agent a: Succeeded\nDone", "Stopped"),
        "Agent a: Succeeded\nStopped\nDone"
    );

    let (_, Reply::Status { agent, .. }) = running() else {
        unreachable!()
    };
    assert_eq!(
        go_on(&agent, true, false, "cagents").unwrap(),
        format!("cagents agent send {} PROMPT", agent.id)
    );
    // Nobody else's agent, with no conversation to reopen.
    assert_eq!(go_on(&agent, false, false, "cagents"), None);

    // One the caller didn't start has no row of its own to say it in.
    let other = "00000000-0000-4000-8000-000000000009".parse().unwrap();
    assert_eq!(
        list_human(
            &[],
            &[],
            &[lost(other, Some("fixer"))],
            &[],
            &[],
            "cagents",
            None,
            200,
        ),
        format!(
            "No open agents started from here\n\nOther agents that stopped:\n\
             AGENT                                 NAME   STOPPED\n\
             {other}  fixer  {why}\n\
             hint: `cagents resume` lists the other conversations that can be reopened"
        )
    );
}

#[test]
fn an_owner_is_told_whose_interrupted_work_a_person_may_have_gone_on_with() {
    assert_eq!(taken_over_note(&[]), None);
    let one = taken_over_note(&["abcdef00".into()]).unwrap();
    assert!(one.contains("took over abcdef00 and may have had it carry on"));
    let two = taken_over_note(&["abcdef00".into(), "12345678".into()]).unwrap();
    assert!(two.contains("took over abcdef00, 12345678 and may have had them carry on"));

    let entry = summary(
        "abcdef00-0000-4000-8000-000000000001",
        "12345678-0000-4000-8000-000000000001",
    );
    let row = |taken_over| summary_row(&entry, &[], &[], &[], &[], taken_over, Detail::Sparse);
    assert_eq!(row(true)["taken_over"], true);
    assert_eq!(row(false).get("taken_over"), None);

    // `--fields` offers every field a row can carry.
    let complete = summary_row(&entry, &[], &[], &[], &[], true, Detail::Complete);
    let mut carried: Vec<_> = complete.as_object().unwrap().keys().collect();
    let mut offered = LIST_FIELDS.to_vec();
    carried.sort();
    offered.sort();
    assert_eq!(carried, offered);
}

/// Agents of one project are listed relative to it, under its name;
/// across projects each row names its project and shows its directory.
#[test]
fn agent_rows_are_placed_by_project() {
    let mut first = summary(
        "abcdef00-0000-4000-8000-000000000001",
        "12345678-0000-4000-8000-000000000001",
    );
    first.agent.spec.target.repository = "/repo/.git".into();
    first.agent.spec.target.directory = "/repo/.worktrees/fix".into();
    let mut second = summary(
        "abcdef00-1000-4000-8000-000000000001",
        "99999999-0000-4000-8000-000000000001",
    );
    second.agent.spec.target.repository = "/repo/.git".into();
    second.agent.spec.target.directory = "/repo".into();
    second.state = cagents::agent_execution::State::Succeeded;
    let projects = [ModelProject {
        repository: "/repo/.git".into(),
        name: "Repo".into(),
        kind: Default::default(),
        ordinal: 0,
    }];
    let human = list_human(
        &[first.clone(), second.clone()],
        &projects,
        &[],
        &[],
        &[],
        "cagents",
        None,
        200,
    );
    assert_eq!(
        human,
        "AGENT       PROVIDER  STATE      RUN         DIRECTORY\n\
             abcdef00-0  claude    Running    12345678-0  .worktrees/fix\n\
             abcdef00-1  claude    Succeeded  99999999-0\n\
             (project Repo at /repo)\n\
             hint: `cagents agent status AGENT` shows its latest result; \
             `cagents agent wait abcdef00-0` waits for its run",
        "prefixes never end at a hyphen, and the primary checkout needs no directory"
    );
    let mut elsewhere = second;
    elsewhere.agent.spec.target.repository = "/other".into();
    elsewhere.agent.spec.target.directory = "/other/sub".into();
    let human = list_human(
        &[first, elsewhere],
        &projects,
        &[],
        &[],
        &[],
        "cagents",
        None,
        200,
    );
    assert!(
        human.starts_with("AGENT       PROVIDER  STATE      RUN         PROJECT  DIRECTORY\n"),
        "{human}"
    );
    assert!(
        human.contains("  Repo     /repo/.worktrees/fix\n"),
        "{human}"
    );
    assert!(human.contains("  other    /other/sub\n"), "{human}");
    assert!(!human.contains("(project"), "{human}");
}

#[test]
fn agent_list_respects_limit_and_fits_narrow_widths() {
    let entries: Vec<Summary> = (0..25)
        .map(|index| {
            let mut item = summary(
                &format!("aa{index:06}-0000-4000-8000-000000000001"),
                &format!("bb{index:06}-0000-4000-8000-000000000001"),
            );
            item.agent.spec.target.directory =
                format!("/repo/{}deep/worktree-{index}", "nested/".repeat(12)).into();
            item
        })
        .collect();
    // Default page shows 20 and reports the rest.
    let default_page = list_human(&entries, &[], &[], &[], &[], "cagents", None, 100);
    assert!(
        default_page.contains("\n+5 more agents\n"),
        "{default_page}"
    );
    assert!(
        default_page.contains("`cagents agent list --limit 0` lists them all"),
        "{default_page}"
    );
    // Every table line fits within the requested width (100 columns).
    for line in default_page.lines().take(21) {
        assert!(
            unicode_width::UnicodeWidthStr::width(line) <= 100,
            "line exceeded 100 columns ({}): {line}",
            unicode_width::UnicodeWidthStr::width(line)
        );
    }
    assert!(default_page.contains("…/"), "{default_page}");

    // `--limit 3` shows 3 and counts 22 omitted; `--limit 0` shows all 25.
    let small = list_human(&entries, &[], &[], &[], &[], "cagents", Some(3), 120);
    assert!(small.contains("\n+22 more agents\n"), "{small}");
    assert!(
        small.contains("aa000002") && !small.contains("aa000003"),
        "{small}"
    );

    let all = list_human(&entries, &[], &[], &[], &[], "cagents", Some(0), 120);
    assert!(!all.contains("more agent"), "{all}");
    assert!(all.contains("aa000024"), "{all}");

    // Long stopped notes clip from the end to fit within width.
    let stopped = [AgentLost {
        agent: entries[0].agent.id,
        why: "cut off while executing a very long background command that would otherwise overflow the terminal line".into(),
        name: None,
        exit: None,
    }];
    let mut ended = entries[0].clone();
    ended.state = State::Succeeded;
    let fitted = list_human(&[ended], &[], &stopped, &[], &[], "cagents", None, 90);
    for line in fitted.lines().take(2) {
        assert!(
            unicode_width::UnicodeWidthStr::width(line) <= 90,
            "line exceeded 90 columns ({}): {line}",
            unicode_width::UnicodeWidthStr::width(line)
        );
    }
    assert!(fitted.contains('…'), "{fitted}");
}

#[test]
fn exact_names_win_over_prefixes_and_spawn_accepts_a_name() {
    let mut summaries = [
        summary(
            "abcdef00-0000-4000-8000-000000000001",
            "12345678-0000-4000-8000-000000000001",
        ),
        summary(
            "98765432-0000-4000-8000-000000000002",
            "abcdef11-0000-4000-8000-000000000002",
        ),
    ];
    summaries[1].agent.name = Some("abcdef".into());
    assert_eq!(
        resolve(&summaries, "ABCDEF").unwrap(),
        Some(Handle::Agent(summaries[1].agent.id))
    );
    assert!(
        resolve(&summaries, "abcde").is_err(),
        "names are exact, ID prefixes remain ambiguous"
    );
    assert_eq!(
        resolve(&summaries, &summaries[0].agent.id.to_string()).unwrap(),
        Some(Handle::Agent(summaries[0].agent.id))
    );
    assert!(
        matches!(parse(&["spawn", "--name", "reviewer", "Review this"]), AgentCommand::Spawn { name: Some(name), .. } if name == "reviewer")
    );
}

#[test]
fn a_status_names_the_limit_and_account_without_moving_its_run_line() {
    use cagents::agent_execution::directory::{
        Delegation, Entry, Member, Owner, Relation, SessionAccount, Surface, UsageLimit,
    };
    let agent = AgentId::new();
    let id = cagents::model::TerminalId::new();
    let member = Member {
        session: Entry {
            id,
            surface: Surface::Chat,
            provider: Some(Provider::Claude),
            title: None,
            channel: None,
            view_scope: None,
            channel_repository: None,
            lineage_channel: None,
            state: cagents::agent::ActivityState::Idle,
            directory: None,
            worktree: None,
            project: None,
            project_name: None,
            delegation: Some(Delegation {
                agent,
                owner: Owner::User,
                run: None,
                run_state: None,
            }),
            relation: Relation::Child,
            lineage: cagents::agent_execution::Lineage(id),
        },
        exited: false,
        failure: None,
        active_at: None,
        limit: Some(UsageLimit {
            summary: "Claude weekly limit reached".into(),
            reset: Some("3pm".into()),
            resets_at: None,
        }),
        account: Some(SessionAccount {
            id: "claude/system".parse().unwrap(),
            label: None,
            status: None,
            remaining: Vec::new(),
            stale: false,
            observed_at: None,
            ordinary_usage_allowed: None,
        }),
        cache: None,
        context: None,
        request: None,
        background: None,
        standing: None,
    };
    // Any session's agent has its session's ID for a handle, and a chat no
    // agent record is of has only that.
    let mut other = member.clone();
    other.session.id = cagents::model::TerminalId::new();
    other.session.lineage = cagents::agent_execution::Lineage(other.session.id);
    other.session.delegation = None;
    let listed = || vec![member.clone(), other.clone()];
    for handle in [id.to_string(), agent.to_string()] {
        assert_eq!(
            named_elsewhere(listed(), &handle).unwrap(),
            Some(Named::Agent(agent))
        );
    }
    let chat = other.session.id.to_string();
    let named = named_elsewhere(listed(), &chat).unwrap().unwrap();
    assert_eq!(named, Named::Chat(Box::new(other.clone())));
    assert_eq!(named.id().to_string(), chat);
    assert_eq!(named_elsewhere(listed(), &chat[..3]).unwrap(), None);
    assert_eq!(
        named_elsewhere(listed(), &AgentId::new().to_string()).unwrap(),
        None
    );
    assert!(named_elsewhere(vec![other.clone(), other.clone()], &chat).is_err());

    // A wait takes a session's ID, but an agent's run names only itself.
    let run = RunId::new();
    let mut working = member.clone();
    working.session.delegation.as_mut().unwrap().run = Some(run);
    let members = [working.clone(), other.clone()];
    assert_eq!(
        of_session(&members, &id.to_string()).unwrap(),
        Some(&working)
    );
    assert_eq!(of_session(&members, &chat).unwrap(), Some(&other));
    assert_eq!(of_session(&members, &run.to_string()).unwrap(), None);
    assert_eq!(of_session(&members, &agent.to_string()).unwrap(), None);
    assert!(
        not_an_agent(&chat, &other)
            .message
            .contains(&format!("send {chat} MESSAGE"))
    );
    other.session.relation = Relation::Myself;
    assert_eq!(named_elsewhere(vec![other], &chat).unwrap(), None);

    let members = [member];
    assert!(member_of(&members, AgentId::new()).is_none());
    let found = member_of(&members, agent);
    let status = "agent 1234 (claude) run 5678 Failed\n\nActual result";
    let human = with_standing(status.into(), found, None, super::super::sessions::now_ms());
    assert_eq!(
        human,
        "agent 1234 (claude) run 5678 Failed\nStopped by a usage limit: Claude weekly limit reached, resets 3pm\nAccount claude own login: usage limit unknown\n\nActual result"
    );
    {
        let run = read_run(&human).unwrap();
        assert_eq!(run.state, Some(cagents::agent_execution::State::Failed));
        assert_eq!(run.result, "Actual result");
    }
    {
        use cagents::agent::{
            ActivityState,
            standing::{Failure, Standing},
        };
        let mut agent = found.unwrap().clone();
        (agent.limit, agent.account) = (None, None);
        let status = "agent 1234 (claude) run 5678 Succeeded\n\nActual result";
        for (reported, standing, says) in [
            (ActivityState::Idle, Standing::Idle, None),
            (
                ActivityState::Working,
                Standing::Stopping,
                Some("It was told to stop, and its turn hasn't ended yet."),
            ),
            (
                ActivityState::Idle,
                Standing::Starting,
                Some("The provider is starting."),
            ),
            (
                ActivityState::Unknown,
                Standing::NotConnected,
                Some("The provider can't be reached. It may still be working."),
            ),
            (
                ActivityState::Idle,
                Standing::Approval,
                Some(
                    "It asked to save or schedule something, which waits for the person's approval in the cagents window.",
                ),
            ),
            (
                ActivityState::Idle,
                Standing::Failed(Failure::Failed),
                Some("The agent failed and hasn't been tried again."),
            ),
        ] {
            agent.session.state = reported;
            agent.standing = Some(standing);
            let human = with_standing(status.into(), Some(&agent), None, 0);
            let expected = match says {
                Some(says) => {
                    format!("agent 1234 (claude) run 5678 Succeeded\n{says}\n\nActual result")
                }
                None => status.to_owned(),
            };
            assert_eq!(human, expected);
            // Its run is what it was.
            let run = read_run(&human).unwrap();
            assert_eq!(run.state, Some(cagents::agent_execution::State::Succeeded));
            let mut data = json!({});
            standing_json(&mut data, Some(&agent), 0);
            assert_eq!(data["standing"], standing.name());
        }
    }
    {
        use cagents::agent::{
            ActivityState,
            background::{Background, Task, Tasks},
        };
        let mut agent = found.unwrap().clone();
        (agent.limit, agent.account) = (None, None);
        agent.session.state = ActivityState::LeftRunning;
        agent.background = Some(Background {
            tasks: Tasks::new([Task::new(None, "npm run dev", true)]),
            ..Default::default()
        });
        let says = "A background command is still running: npm run dev";
        assert_eq!(
            with_standing(status.into(), Some(&agent), None, 0),
            format!("agent 1234 (claude) run 5678 Failed\n{says}\n\nActual result")
        );
        let mut data = json!({});
        standing_json(&mut data, Some(&agent), 0);
        assert_eq!(data["background"], says);
        let mut waited = status_reply(running().1).unwrap();
        waited.agent.id = agent.session.delegation.as_ref().unwrap().agent;
        let waited = [waited];
        let mut data = wait_data(&waited, false, false, "runs");
        results_background(&mut data, &waited, std::slice::from_ref(&agent), 0);
        assert_eq!(data["results"][0]["background"], says);
        agent.limit = found.unwrap().limit.clone();
        assert!(!with_standing(status.into(), Some(&agent), None, 0).contains(says));
        agent.limit = None;
        agent.exited = true;
        assert_eq!(with_standing(status.into(), Some(&agent), None, 0), status);
    }
    let mut held = found.unwrap().clone();
    held.session.delegation.as_mut().unwrap().run_state =
        Some(cagents::agent_execution::State::Accepted);
    let waiting = with_standing(
        "agent 1234 (claude) run 5678 Accepted".into(),
        Some(&held),
        None,
        super::super::sessions::now_ms(),
    );
    assert!(
        waiting
            .contains("resets 3pm\nThe run goes on by itself once there is usage again\nAccount "),
        "{waiting}"
    );
    assert_eq!(
        with_standing(status.into(), None, None, super::super::sessions::now_ms()),
        status
    );
    let mut data = json!({});
    standing_json(&mut data, found, super::super::sessions::now_ms());
    assert_eq!(data["limit"]["reset"], "3pm");
    assert_eq!(data["account"]["id"], "claude/system");
    assert!(data.get("cache").is_none(), "no estimate");

    // Without a limit, the account is named only when its standing
    // could change what the caller does; JSON names it either way.
    let mut unlimited = found.unwrap().clone();
    unlimited.limit = None;
    for (usage, shown) in [
        (None, false),
        (Some(cagents::account::UsageStatus::Ok), false),
        (Some(cagents::account::UsageStatus::Unavailable), false),
        (Some(cagents::account::UsageStatus::Warning), true),
        (Some(cagents::account::UsageStatus::Limited), true),
        (Some(cagents::account::UsageStatus::NeedsLogin), true),
    ] {
        unlimited.account.as_mut().unwrap().status = usage;
        let human = with_standing(status.into(), Some(&unlimited), None, 0);
        assert_eq!(
            human.contains("\nAccount claude own login"),
            shown,
            "{usage:?}: {human}"
        );
        let mut data = json!({});
        standing_json(&mut data, Some(&unlimited), 0);
        assert_eq!(data["account"]["id"], "claude/system", "{usage:?}");
    }
    let account = unlimited.account.as_mut().unwrap();
    account.status = Some(cagents::account::UsageStatus::Ok);
    account.ordinary_usage_allowed = Some(false);
    assert!(with_standing(status.into(), Some(&unlimited), None, 0).contains("\nAccount "));

    // A stale Limited reading counts while a window it saw spent has not
    // reset, and not once every such window has.
    let spent = |reset_elapsed| cagents::account::info::RemainingWindow {
        window: cagents::account::UsageWindow {
            key: "weekly".into(),
            kind: cagents::account::WindowKind::Weekly,
            label: "Weekly".into(),
            used: 1.0,
            resets_at: None,
            span_secs: None,
            binding: false,
        },
        remaining_fraction: 0.0,
        reset_elapsed,
    };
    let account = unlimited.account.as_mut().unwrap();
    account.ordinary_usage_allowed = None;
    account.status = Some(cagents::account::UsageStatus::Limited);
    account.stale = true;
    account.remaining = vec![spent(false)];
    assert!(
        account_needs_attention(account, None, None),
        "not reset yet"
    );
    account.remaining = vec![spent(true)];
    assert!(
        !account_needs_attention(account, None, None),
        "reset since the reading"
    );
    account.remaining = vec![spent(true), spent(false)];
    assert!(
        account_needs_attention(account, None, None),
        "another window still spent"
    );
    let mut unspent = spent(false);
    unspent.window.used = 0.1;
    unspent.remaining_fraction = 0.9;
    account.remaining = vec![spent(true), unspent];
    assert!(
        !account_needs_attention(account, None, None),
        "the other window has room"
    );
    // Unless the refusal came after that reset.
    account.remaining[0].window.resets_at = Some(100);
    account.ordinary_usage_allowed = Some(false);
    account.observed_at = Some(200_000);
    assert!(
        account_needs_attention(account, None, None),
        "refused since the reset"
    );
    account.ordinary_usage_allowed = None;
    account.observed_at = None;
    // A reading that is only old, with no window reset, is believed:
    // a provider's own Limited or Warning, or its refusal of ordinary
    // use, needs no spent window behind it.
    account.remaining = Vec::new();
    assert!(
        account_needs_attention(account, None, None),
        "provider-limited, old"
    );
    account.status = Some(cagents::account::UsageStatus::Warning);
    assert!(
        account_needs_attention(account, None, None),
        "provider warning, old"
    );
    let mut healthy = spent(false);
    healthy.window.used = 0.1;
    healthy.remaining_fraction = 0.9;
    account.remaining = vec![healthy];
    account.status = Some(cagents::account::UsageStatus::Ok);
    account.ordinary_usage_allowed = Some(false);
    assert!(
        account_needs_attention(account, None, None),
        "refused ordinary use, old"
    );
    account.ordinary_usage_allowed = None;
    account.status = Some(cagents::account::UsageStatus::Limited);
    account.stale = false;

    // Antigravity: an agent on Gemini ignores an exhausted third-party pool,
    // while an agent on a Claude model reports that pool's week instead.
    {
        let mut agy = unlimited.clone();
        agy.session.provider = Some(Provider::Antigravity);
        let agy_win = |pool: &str, bucket: &str, period: &str, used: f32, span: u64| {
            cagents::account::info::RemainingWindow {
                window: cagents::account::UsageWindow {
                    key: format!("agy:{pool}:{bucket}"),
                    kind: cagents::account::WindowKind::Scoped,
                    label: format!("{pool} · {period}"),
                    used,
                    resets_at: Some(600_000),
                    span_secs: Some(span),
                    binding: false,
                },
                remaining_fraction: (1.0 - used).clamp(0.0, 1.0),
                reset_elapsed: false,
            }
        };
        let acc = agy.account.as_mut().unwrap();
        acc.id = "agy/system".parse().unwrap();
        acc.status = Some(cagents::account::UsageStatus::Warning);
        acc.ordinary_usage_allowed = None;
        acc.remaining = vec![
            agy_win("Gemini Models", "gemini-5h", "5-hour", 0.20, 5 * 3_600),
            agy_win("Gemini Models", "gemini-weekly", "Weekly", 0.69, 7 * 86_400),
            agy_win(
                "Claude and GPT models",
                "3p-weekly",
                "Weekly",
                1.0,
                7 * 86_400,
            ),
        ];
        // Gemini has 31% of its week left: no warning line for a Gemini agent.
        assert_eq!(
            with_standing(status.into(), Some(&agy), Some("gemini-3.8-flash"), 0),
            status
        );
        // On a Claude model through Antigravity, the 3p pool is 0% left and
        // is reported by its own pool's name.
        let on_claude = with_standing(status.into(), Some(&agy), Some("claude-sonnet-4-5"), 0);
        assert!(
            on_claude.contains("Account agy own login: 0% of Claude and GPT models · Weekly left"),
            "{on_claude}"
        );
        // Gemini's 5-hour window running low does not trigger an account
        // warning while Gemini's week still has 31% left.
        agy.account.as_mut().unwrap().remaining[0].window.used = 0.94;
        agy.account.as_mut().unwrap().remaining[0].remaining_fraction = 0.06;
        assert_eq!(
            with_standing(status.into(), Some(&agy), Some("gemini-3.8-flash"), 0),
            status
        );
        // Once Gemini's week itself runs low, the Gemini agent reports the
        // week followed by the 5-hour warning.
        agy.account.as_mut().unwrap().remaining[1].window.used = 0.85;
        agy.account.as_mut().unwrap().remaining[1].remaining_fraction = 0.15;
        let low_week = with_standing(status.into(), Some(&agy), Some("gemini-3.8-flash"), 0);
        assert!(
            low_week.contains("Account agy own login: 15% of Weekly left")
                && low_week.contains("; 5-hour: 6% left"),
            "{low_week}"
        );
    }

    // Several runs on one account name it once among them.
    let mut named = Vec::new();
    let first = with_standing_once(status.into(), Some(&unlimited), None, 0, &mut named);
    let second = with_standing_once(status.into(), Some(&unlimited), None, 0, &mut named);
    assert!(first.contains("\nAccount claude own login"), "{first}");
    assert_eq!(second, status);

    // A cache that likely expired gets a line among the standing, and
    // the same `now` decides the text and the JSON.
    let mut cold = found.unwrap().clone();
    cold.limit = None;
    cold.account = None;
    cold.cache = Some(cagents::agent_execution::directory::PromptCache {
        requested_at: 0,
        ttl_ms: 60_000,
        basis: cagents::agent_execution::directory::TtlBasis::Reported,
        context_tokens: 120_000,
    });
    assert_eq!(
        with_standing(status.into(), Some(&cold), None, 60_000),
        "agent 1234 (claude) run 5678 Failed\nPrompt cache likely expired: a message makes its provider read all 120k tokens of its context again\n\nActual result"
    );
    assert_eq!(
        with_standing(status.into(), Some(&cold), None, 59_999),
        status
    );
    let mut data = json!({});
    standing_json(&mut data, Some(&cold), 60_000);
    assert_eq!(data["cache"]["cold"], true);
    assert_eq!(data["cache"]["basis"], "reported");
    let mut data = json!({});
    standing_json(&mut data, Some(&cold), 59_999);
    assert!(data.get("cache").is_none(), "warm");
}

#[test]
fn a_send_woke_its_agent_unless_the_waited_run_left_the_same_cache() {
    let before = json!({"cold": true, "expires_at": 60});
    assert!(woke(None, &before), "not waited");
    assert!(woke(Some(&json!({})), &before), "warm after the run");
    assert!(
        woke(Some(&json!({"cache": {"expires_at": 900}})), &before),
        "a later request, though cold again"
    );
    assert!(!woke(Some(&json!({"cache": before.clone()})), &before));
}

fn hosted_chat(provider: Provider) -> HostedSession {
    HostedSession::Chat(cagents::chat::Session {
        id: TerminalId::new(),
        launch: cagents::chat::Launch {
            provider,
            recipe: LaunchRecipe {
                program: provider.executable().into(),
                arguments: Vec::new(),
                working_directory: "/repo".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    })
}

/// Each state suggests what follows from it, on a line the native app
/// does not take for the agent's result.
#[test]
fn a_run_names_what_to_run_next() {
    use cagents::agent::Provider;
    use cagents::agent_execution::State;
    let started = |provider| {
        let mut entry = summary(
            "1a2b3c4d-0000-4000-8000-000000000001",
            "5e6f7a8b-0000-4000-8000-000000000001",
        )
        .agent;
        entry.spec.provider = provider;
        entry.session = Some(hosted_chat(provider));
        entry
    };
    let hint = |program: &str, provider, state| {
        super::super::format::hint(&run_steps(program, "1a2b3c4d", &started(provider), state))
    };
    // What follows a working or finished run goes without saying.
    for state in [State::Accepted, State::Running, State::Succeeded] {
        assert!(run_steps("cagents", "1a2b3c4d", &started(Provider::Claude), state).is_empty());
    }
    assert_eq!(
        hint("cagents --device fw16", Provider::Codex, State::Waiting),
        "hint: `cagents --device fw16 agent requests 1a2b3c4d` lists what it asks"
    );
    for state in [State::Failed, State::Cancelled, State::Interrupted] {
        assert_eq!(
            hint("cagents", Provider::Claude, state),
            "hint: `cagents transcript 1a2b3c4d` reads its chat"
        );
    }
    // An Omp conversation cannot be read back, so none is suggested.
    assert!(
        run_steps(
            "cagents",
            "1a2b3c4d",
            &started(Provider::Omp),
            State::Failed
        )
        .is_empty()
    );
    {
        let status = format!(
            "agent 1a2b3c4d (claude) run 5e6f7a8b Failed\n{}\n\nDone.",
            hint("cagents", Provider::Claude, State::Failed)
        );
        let run = read_run(&status).unwrap();
        assert_eq!(run.state, Some(State::Failed));
        assert_eq!(run.result, "Done.");
        let accepted = format!(
            "Accepted agent 1a2b3c4d run 5e6f7a8b\n{}",
            hint("cagents", Provider::Claude, State::Waiting)
        );
        assert_eq!(read_run(&accepted).unwrap().agent, "1a2b3c4d");
    }
}

/// A wait on several runs prints one hint for them all, naming an agent
/// only when it alone calls for a step.
#[test]
fn several_runs_share_one_hint() {
    use cagents::agent_execution::State;
    let summaries: Vec<Summary> = [
        ("1a2b3c4d", State::Failed),
        ("5e6f7a8b", State::Cancelled),
        ("9c0d1e2f", State::Waiting),
        ("0f1e2d3c", State::Succeeded),
    ]
    .into_iter()
    .map(|(agent, state)| {
        let mut entry = summary(
            &format!("{agent}-0000-4000-8000-000000000001"),
            // Runs whose prefixes no agent shares.
            &format!(
                "{}-1111-4000-8000-000000000001",
                agent.chars().rev().collect::<String>()
            ),
        );
        entry.agent.session = Some(hosted_chat(Provider::Claude));
        entry.state = state;
        entry
    })
    .collect();
    let statuses: Vec<ObservedStatus> = summaries
        .iter()
        .map(|summary| {
            let run = cagents::agent_execution::Run {
                id: summary.run,
                agent: summary.agent.id,
                state: summary.state,
                revision: 1,
                accepted_ms: 0,
                started_ms: None,
                finished_ms: None,
                provider_key: None,
                result: Default::default(),
            };
            ObservedStatus {
                agent: summary.agent.clone(),
                run,
                state: summary.state,
            }
        })
        .collect();
    let handles = Handles::among(&summaries, &[]);
    assert_eq!(
        super::super::format::hint(&runs_steps("cagents", &statuses, handles)),
        "hint: `cagents transcript AGENT` reads its chat; \
             `cagents agent requests 9c0d1e2f` lists what it asks"
    );
    let status = statuses[0].lines(
        false,
        ShowArgs {
            full: false,
            tail: 20,
        },
        handles,
        false,
    );
    assert!(!status.contains("hint:"), "{status}");
}

/// Every output names an agent as `agent list` does: long enough to
/// tell it from every other agent and run.
#[test]
fn handles_are_lengthened_until_they_are_unique() {
    let summaries = vec![
        summary(
            "abcdef00-0000-4000-8000-000000000001",
            "12345678-0000-4000-8000-000000000001",
        ),
        summary(
            "abcdef00-1111-4000-8000-000000000002",
            "99999999-0000-4000-8000-000000000001",
        ),
    ];
    let handles = Handles::among(&summaries, &[]);
    assert_eq!(handles.name(summaries[0].agent.id), "abcdef00-0");
    // What a command prints about an agent, it takes back: a prefix of one the
    // caller can list, and otherwise the whole ID.
    let unlisted = AgentId::from(uuid::Uuid::from_u128(0xabcdef99 << 96));
    for agent in [summaries[0].agent.id, unlisted] {
        let name = handles.about(agent, Some(&summaries)).name(agent);
        let read = resolve(&summaries, &name).unwrap();
        assert!(
            read == Some(Handle::Agent(agent)) || (read.is_none() && name == agent.to_string()),
            "{name} was read as {read:?}"
        );
    }
    let alone = Handles::among(&[], &["abcdef00-0000-4000-8000-000000000001".into()]);
    assert_eq!(alone.name(summaries[0].agent.id), "abcdef00");
}

#[test]
fn unknown_placement_is_visible_in_human_and_json_without_polluting_run_output() {
    let output = with_warnings(
        CommandOutput {
            command: "agent.spawn",
            data: json!({}),
            human: "agent 1234 (claude) run 5678 Succeeded\n\nActual result".into(),
        },
        &["No unambiguous shared view".into()],
    );
    assert_eq!(
        output.data["warnings"],
        json!(["No unambiguous shared view"])
    );
    assert!(
        output
            .human
            .contains("\nWarning: No unambiguous shared view\n")
    );
    assert_eq!(output.human.split_once("\n\n").unwrap().1, "Actual result");
    assert_eq!(read_run(&output.human).unwrap().result, "Actual result");
}

#[test]
fn a_new_agent_s_permission_mode_follows_the_receipt() {
    let accepted = |provider: &str, mode: Option<&str>| CommandOutput {
        command: "agent.spawn",
        data: json!({"agent": {"spec": {"provider": provider, "permission_mode": mode}}}),
        human: "Accepted agent 1a2b3c4d run 5e6f7a8b\nNext: wait".into(),
    };
    let human = |provider, mode| with_requested_settings(accepted(provider, mode)).human;
    let provider = |provider: cagents::agent::Provider| {
        serde_json::to_value(provider)
            .unwrap()
            .as_str()
            .unwrap()
            .to_owned()
    };
    let codex = provider(cagents::agent::Provider::Codex);
    assert_eq!(
        human(&codex, Some("never/danger-full-access")),
        "Accepted agent 1a2b3c4d run 5e6f7a8b\nPermissions requested: never/danger-full-access\nNext: wait"
    );
    assert_eq!(
        human(&codex, Some("on-request/workspace-write")),
        "Accepted agent 1a2b3c4d run 5e6f7a8b\nPermissions requested: on-request/workspace-write, which asks for approval beyond it\nNext: wait"
    );
    assert_eq!(
        human(&codex, None),
        "Accepted agent 1a2b3c4d run 5e6f7a8b\nPermissions requested: none, so Codex's configured default\nNext: wait"
    );
    let run = read_run(&human(&codex, Some("never/danger-full-access"))).unwrap();
    assert_eq!(run.agent, "1a2b3c4d");

    let mut chosen = accepted(&codex, Some("never/danger-full-access"));
    chosen.data["agent"]["spec"]["model"] = json!("gpt-5.5");
    assert!(
        with_requested_settings(chosen)
            .human
            .contains("\nModel requested: gpt-5.5\nPermissions requested: never")
    );
}

#[test]
fn a_shell_s_agent_starts_on_the_default_set_for_new_chats() {
    use cagents::agent::Provider;
    let snapshot = |standing: serde_json::Value| {
        let mut snapshot = json!({
            "new_agents": {"start_with": "fixed", "harness": "claude"},
            "installed": {},
        });
        snapshot
            .as_object_mut()
            .unwrap()
            .extend(standing.as_object().unwrap().clone());
        snapshot
    };
    assert_eq!(
        chosen_harness(&snapshot(json!({}))).unwrap(),
        (Provider::Claude, None)
    );
    let claude = serde_json::to_value(Provider::Claude).unwrap();
    let (provider, said) = chosen_harness(&snapshot(json!({"signed_out": [claude]}))).unwrap();
    assert_eq!(provider, Provider::Codex);
    assert_eq!(
        said.as_deref(),
        Some("Claude Code is signed out, so this chat starts on Codex.")
    );
    // A default permission mode names no harness.
    let mut mode = snapshot(json!({}));
    mode["new_agents"]["made"] = json!({"permission_modes": ["claude"]});
    assert_eq!(chosen_harness(&mode).unwrap_err().message, CHOOSE_PROVIDER);
    // What was used last is no default the person set for their commands, and
    // an older daemon doesn't say, so the provider has to be named.
    let mut last_used = snapshot(json!({}));
    last_used["new_agents"]["start_with"] = json!("last_used");
    assert_eq!(
        chosen_harness(&last_used).unwrap_err().message,
        CHOOSE_PROVIDER
    );
    assert_eq!(
        chosen_harness(&json!({"installed": {}}))
            .unwrap_err()
            .message,
        CHOOSE_PROVIDER
    );
}

/// A daemon from before `agent.start.v1` reports the fixed mode but starts an
/// agent that names none in the provider's own, so the command names it.
#[test]
fn an_older_daemon_is_told_the_permission_mode_fixed_for_new_chats() {
    use cagents::agent::Provider;
    let snapshot = |start_with: &str, codex: &str| {
        json!({"new_agents": {
            "start_with": start_with,
            "choices": {
                "claude": {"permission_mode": "manual"},
                "codex": {"permission_mode": codex},
            },
        }})
    };
    let fixed = snapshot("fixed", "readOnly");
    for (provider, mode) in [
        (Provider::Claude, Some("manual")),
        // As its launch spells it.
        (Provider::Codex, Some("on-request/read-only")),
        // Nothing was fixed for it.
        (Provider::Antigravity, None),
    ] {
        assert_eq!(
            fixed_permission_mode(&fixed, provider).unwrap().as_deref(),
            mode,
            "{provider:?}"
        );
    }
    // A mode only used last is none they set for their commands.
    for unset in [snapshot("last_used", "yolo"), json!({"installed": {}})] {
        assert_eq!(
            fixed_permission_mode(&unset, Provider::Codex).unwrap(),
            None
        );
    }
    let mut one = snapshot("fixed", "yolo");
    one["new_agents"]["made"] = json!({"permission_modes": ["claude"]});
    assert_eq!(fixed_permission_mode(&one, Provider::Codex).unwrap(), None);
    assert_eq!(
        fixed_permission_mode(&one, Provider::Claude)
            .unwrap()
            .as_deref(),
        Some("manual")
    );
    // One that can't be named is never left for the provider to choose.
    let refused = fixed_permission_mode(&snapshot("fixed", "future"), Provider::Codex).unwrap_err();
    assert!(refused.message.contains("Choose --permission-mode"));
}

#[test]
fn a_person_is_told_that_problems_go_back_to_the_agent_they_handed_work() {
    use cagents::agent_execution::Origin;
    let human = |origin: Origin, surface: Surface, on| {
        let output = CommandOutput {
            command: "agent.spawn",
            data: json!({"agent": {"origin": origin, "spec": {"surface": surface}}}),
            human: "Accepted agent 1a2b3c4d run 5e6f7a8b\nNext: wait".into(),
        };
        with_problems_sent_back(output, on).human
    };
    let plain = "Accepted agent 1a2b3c4d run 5e6f7a8b\nNext: wait";
    let told = human(Origin::User, Surface::Chat, true);
    assert_eq!(
        told,
        "Accepted agent 1a2b3c4d run 5e6f7a8b\nIf its pull request conflicts or a check fails, the agent is told and carries on.\nNext: wait"
    );
    assert_eq!(read_run(&told).unwrap().agent, "1a2b3c4d");
    let parent = cagents::agent_execution::Lineage(cagents::model::TerminalId::new());
    for (origin, surface, on) in [
        (Origin::User, Surface::Chat, false),
        (Origin::User, Surface::Terminal, true),
        (Origin::Child { parent }, Surface::Chat, true),
    ] {
        assert_eq!(human(origin, surface, on), plain);
    }
}

#[test]
fn spawn_model_resolution_infers_provider_refuses_ambiguity_and_preserves_unlisted_passthrough() {
    use cagents::agent::Provider;
    use cagents::model_catalog::{ModelEntry, ProviderModels, Report};

    let report = Report {
        sampled_at: 1_000,
        providers: vec![
            ProviderModels {
                provider: Provider::Antigravity,
                installed: true,
                accounts: 1,
                available_accounts: 1,
                observed_at: Some(1_000),
                default_model: Some("gemini-4-neon".into()),
                models: vec![
                    ModelEntry {
                        id: "gemini-4-neon".into(),
                        label: "Gemini Neon".into(),
                        reasoning: vec!["low".into(), "high".into()],
                        default: true,
                        accounts: vec!["system login".into()],
                        available_accounts: 1,
                    },
                    ModelEntry {
                        id: "gemini-pro-orchestrator-neon".into(),
                        label: "Orchestrator (Neon)".into(),
                        reasoning: vec![],
                        default: false,
                        accounts: vec!["system login".into()],
                        available_accounts: 1,
                    },
                    ModelEntry {
                        id: "gemini-pro-orchestrator".into(),
                        label: "Orchestrator (Carbon)".into(),
                        reasoning: vec![],
                        default: false,
                        accounts: vec!["system login".into()],
                        available_accounts: 1,
                    },
                ],
            },
            ProviderModels {
                provider: Provider::Codex,
                installed: true,
                accounts: 1,
                available_accounts: 1,
                observed_at: Some(1_000),
                default_model: Some("gpt-6.3-astra".into()),
                models: vec![ModelEntry {
                    id: "gpt-6.3-astra".into(),
                    label: "GPT-6.3-Astra".into(),
                    reasoning: vec!["low".into(), "high".into()],
                    default: true,
                    accounts: vec!["pro".into()],
                    available_accounts: 1,
                }],
            },
            ProviderModels {
                provider: Provider::Claude,
                installed: true,
                accounts: 1,
                available_accounts: 1,
                observed_at: Some(1_000),
                default_model: Some("opus".into()),
                models: vec![ModelEntry {
                    id: "opus".into(),
                    label: "Opus 5.6".into(),
                    reasoning: vec!["low".into(), "high".into()],
                    default: true,
                    accounts: vec!["plan4".into()],
                    available_accounts: 1,
                }],
            },
        ],
        diagnostics: Vec::new(),
    };

    // Infers Antigravity and Codex from short family names even when called from a Claude session.
    assert_eq!(
        resolve_spawn_model_in_report("neon", None, Some(Provider::Claude), &report).unwrap(),
        (Some(Provider::Antigravity), Some("gemini-4-neon".into()))
    );
    assert_eq!(
        resolve_spawn_model_in_report("astra", None, Some(Provider::Claude), &report).unwrap(),
        (Some(Provider::Codex), Some("gpt-6.3-astra".into()))
    );
    // Ambiguous family name refuses with actionable retry command.
    let err = resolve_spawn_model_in_report("orchestrator", None, None, &report).unwrap_err();
    assert_eq!(err.kind, "ambiguous_model");
    assert!(err.message.contains("agy/gemini-pro-orchestrator-neon"));
    // Explicit `--provider` still passes unlisted full IDs through.
    assert_eq!(
        resolve_spawn_model_in_report("claude-fable-5-9", Some(Provider::Claude), None, &report)
            .unwrap(),
        (Some(Provider::Claude), Some("claude-fable-5-9".into()))
    );
    // Another agent's own unlisted ID stays with its provider too, and
    // `default` is the provider's own choice.
    for (own, provider) in [
        ("gpt-5.5", Provider::Codex),
        ("gemini-4-neon-high", Provider::Antigravity),
        ("default", Provider::Claude),
    ] {
        assert_eq!(
            resolve_spawn_model_in_report(own, None, Some(provider), &report).unwrap(),
            (Some(provider), Some(own.into()))
        );
    }
    // Oh My Pi's agent leaves the vendor of a bare ID to it, and a listed ID
    // with its vendor is Oh My Pi's even for a Claude agent.
    let mut resold = report.clone();
    let mut omp = resold.providers[1].clone();
    omp.provider = Provider::Omp;
    omp.default_model = None;
    omp.models = [
        "openai/gpt-5.5",
        "openrouter/gpt-5.5",
        "anthropic/claude-fable-5-1",
    ]
    .map(|id| ModelEntry {
        id: id.into(),
        label: id.into(),
        reasoning: vec![],
        default: false,
        accounts: vec![],
        available_accounts: 0,
    })
    .into();
    resold.providers.push(omp);
    for (model, caller) in [
        ("gpt-5.5", Provider::Omp),
        ("anthropic/claude-fable-5-1", Provider::Claude),
    ] {
        assert_eq!(
            resolve_spawn_model_in_report(model, None, Some(caller), &resold).unwrap(),
            (Some(Provider::Omp), Some(model.into()))
        );
    }
    // A Claude agent's own alias or full ID stays with Claude, listed or not.
    for own in ["claude-fable-5-9", "opus", "claude-opus-5-6[1m]"] {
        assert_eq!(
            resolve_spawn_model_in_report(own, None, Some(Provider::Claude), &report).unwrap(),
            (Some(Provider::Claude), Some(own.into()))
        );
    }
    // Typo without `--provider` from a populated catalog is refused with a suggestion.
    let typo =
        resolve_spawn_model_in_report("noen", None, Some(Provider::Claude), &report).unwrap_err();
    assert_eq!(typo.kind, "unknown_model");
    assert!(
        typo.message.contains("agy/gemini-4-neon"),
        "{}",
        typo.message
    );
}

#[test]
fn spawn_accepts_portable_permissions_flag_alias() {
    let parsed = Cli::parse_arguments([
        "cagents",
        "agent",
        "spawn",
        "--model",
        "astra",
        "--permissions",
        "full",
        "Investigate",
    ])
    .unwrap();
    match parsed.command {
        TopCommand::Agent {
            command:
                AgentCommand::Spawn {
                    model,
                    permission_mode,
                    ..
                },
        } => {
            assert_eq!(model.as_deref(), Some("astra"));
            assert_eq!(permission_mode.as_deref(), Some("full"));
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn has_pull_request_remote_filters_local_and_other_forge_remotes() {
    let remote =
        |name: &str, fetch: Option<&str>, push: Option<&str>| cagents::repository::RemoteRecord {
            name: name.into(),
            fetch_url: fetch.map(str::to_owned),
            push_url: push.map(str::to_owned),
            gh_resolved: None,
        };
    assert!(!has_pull_request_remote(&[]));
    for rejected in [
        remote("origin", Some("/tmp/bare.git"), None),
        remote("origin", Some("file:///tmp/bare.git"), None),
        remote("origin", Some("https://gitlab.com/org/repo.git"), None),
        remote("origin", Some("git@gitlab.com:org/repo.git"), None),
        remote(
            "origin",
            Some("ssh://git@altssh.gitlab.com:443/org/repo.git"),
            None,
        ),
        remote("origin", Some("https://bitbucket.org/org/repo.git"), None),
        remote("origin", Some("https://codeberg.org/org/repo.git"), None),
    ] {
        assert!(
            !has_pull_request_remote(std::slice::from_ref(&rejected)),
            "{rejected:?}"
        );
    }
    for accepted in [
        remote("origin", Some("https://github.com/org/repo.git"), None),
        remote("origin", Some("git@github.com:org/repo.git"), None),
        remote("origin", Some("https://github.acme.com/org/repo.git"), None),
        remote(
            "origin",
            Some("/tmp/local-mirror"),
            Some("git@github.com:org/repo.git"),
        ),
    ] {
        assert!(
            has_pull_request_remote(std::slice::from_ref(&accepted)),
            "{accepted:?}"
        );
    }
    assert!(has_pull_request_remote(&[
        remote("local", Some("/tmp/bare.git"), None),
        remote("upstream", Some("https://github.com/org/repo.git"), None),
    ]));
}

#[test]
fn pull_request_send_back_notice_requires_a_git_repository_with_a_pr_remote() {
    use cagents::agent_execution::Origin;
    use std::process::{Command, Stdio};

    let plain = "Accepted agent 1a2b3c4d run 5e6f7a8b\nNext: wait";
    let told = "Accepted agent 1a2b3c4d run 5e6f7a8b\nIf its pull request conflicts or a check fails, the agent is told and carries on.\nNext: wait";
    let spawn_human = |repository: &Path, origin: Origin, surface: Surface, setting_on: bool| {
        let output = CommandOutput {
            command: "agent.spawn",
            data: json!({
                "agent": {
                    "origin": origin,
                    "spec": {
                        "surface": surface,
                        "target": {
                            "repository": repository,
                            "directory": repository,
                        }
                    }
                }
            }),
            human: plain.into(),
        };
        with_problems_sent_back_for_workspace(output, setting_on).human
    };

    // A plain folder has no Git repository and must not print PR boilerplate.
    let plain_folder = tempfile::tempdir().unwrap();
    assert_eq!(
        spawn_human(plain_folder.path(), Origin::User, Surface::Chat, true),
        plain
    );

    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let mut command = Command::new("git");
        for (name, _) in std::env::vars_os() {
            if name.as_encoded_bytes().starts_with(b"GIT_") {
                command.env_remove(name);
            }
        }
        command
            .args(args)
            .current_dir(repo.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
    };
    if !git(&["init", "--quiet"]).is_ok_and(|status| status.success()) {
        return;
    }
    let git_dir = repo.path().join(".git");

    // A local-only Git repository has no remote and must not print PR boilerplate.
    for target in [repo.path(), git_dir.as_path()] {
        assert_eq!(
            spawn_human(target, Origin::User, Surface::Chat, true),
            plain
        );
    }

    // Local filesystem and non-GitHub remotes do not host GitHub pull requests.
    assert!(
        git(&["remote", "add", "local", "/tmp/bare.git"])
            .unwrap()
            .success()
    );
    assert!(
        git(&["remote", "add", "gitlab", "https://gitlab.com/org/repo.git"])
            .unwrap()
            .success()
    );
    assert_eq!(
        spawn_human(&git_dir, Origin::User, Surface::Chat, true),
        plain
    );

    // Once a GitHub remote exists, the notice is printed for the person's chat agent.
    assert!(
        git(&["remote", "add", "origin", "https://github.com/org/repo.git"])
            .unwrap()
            .success()
    );
    for target in [repo.path(), git_dir.as_path()] {
        assert_eq!(spawn_human(target, Origin::User, Surface::Chat, true), told);
    }
    assert_eq!(
        spawn_human(&git_dir, Origin::User, Surface::Chat, false),
        plain
    );
    let parent = cagents::agent_execution::Lineage(cagents::model::TerminalId::new());
    for (origin, surface) in [
        (Origin::User, Surface::Terminal),
        (Origin::Child { parent }, Surface::Chat),
    ] {
        assert_eq!(spawn_human(&git_dir, origin, surface, true), plain);
    }
}

#[test]
fn an_agent_placed_elsewhere_names_its_channel_after_the_receipt() {
    let channel = ChannelId::new();
    let accepted = |human: &str| CommandOutput {
        command: "agent.spawn",
        data: json!({}),
        human: human.into(),
    };
    let placed = PlacedIn {
        channel,
        title: Some("casmi \"review\"".into()),
    };
    let output = with_placed_in(
        with_warnings(
            accepted("Accepted agent 1a2b3c4d run 5e6f7a8b"),
            &["The caller's view belongs to another project".into()],
        ),
        Some(placed.clone()),
    );
    assert_eq!(
        output.human,
        format!(
            "Accepted agent 1a2b3c4d run 5e6f7a8b\nIn channel \"casmi \\\"review\\\"\" ({channel})\nWarning: The caller's view belongs to another project"
        )
    );
    assert_eq!(
        serde_json::from_value::<PlacedIn>(output.data["placed_in"].clone()).unwrap(),
        placed
    );
    {
        let run = read_run(&output.human).unwrap();
        assert_eq!(run.agent, "1a2b3c4d");
        assert_eq!(run.placed_in, Some(placed));
        // A waited run's status lines and result keep their shape.
        let waited = with_placed_in(
            accepted("agent 1a2b3c4d (claude) run 5e6f7a8b Succeeded\n\nDone"),
            Some(PlacedIn {
                channel,
                title: None,
            }),
        );
        let run = read_run(&waited.human).unwrap();
        assert_eq!(run.result, "Done");
        assert_eq!(run.placed_in.unwrap().channel, channel);
    }
    assert_eq!(
        with_placed_in(accepted("Accepted agent 1a2b3c4d run 5e6f7a8b"), None).human,
        "Accepted agent 1a2b3c4d run 5e6f7a8b",
        "an agent beside its caller adds nothing"
    );
}

#[test]
fn spawn_placement_keeps_the_agent_with_its_callers_view_or_lineage() {
    use cagents::agent_execution::{
        Placement,
        directory::{Entry, Relation, Surface},
    };
    let channel = ChannelId::new();
    let explicit = ChannelId::new();
    let mut caller = Entry {
        id: cagents::model::TerminalId::new(),
        surface: Surface::Chat,
        provider: Some(Provider::Claude),
        title: None,
        channel: Some(channel),
        view_scope: Some(Placement::Channel(channel)),
        channel_repository: Some("/repo".into()),
        lineage_channel: None,
        state: cagents::agent::ActivityState::Idle,
        directory: Some("/repo".into()),
        worktree: Some("/repo".into()),
        project: Some("/repo".into()),
        project_name: None,
        delegation: None,
        relation: Relation::Myself,
        lineage: cagents::agent_execution::Lineage(cagents::model::TerminalId::new()),
    };
    let repository = std::path::Path::new("/repo");
    assert_eq!(
        spawn_placement(None, Some(&caller), repository, true),
        (Some(Placement::Channel(channel)), None)
    );
    assert_eq!(
        spawn_placement(
            Some(Placement::Channel(explicit)),
            Some(&caller),
            repository,
            true
        ),
        (Some(Placement::Channel(explicit)), None)
    );
    caller.project = Some("/other-cwd-project".into());
    assert_eq!(
        spawn_placement(None, Some(&caller), repository, true).0,
        Some(Placement::Channel(channel)),
        "view ownership is independent of cwd"
    );
    // #6630: a caller moved to /repo's channel while it works in
    // /other-cwd-project keeps an agent for its own project beside it,
    // unless the daemon is too old to place one there.
    let moved = std::path::Path::new("/other-cwd-project");
    assert_eq!(
        spawn_placement(None, Some(&caller), moved, true),
        (Some(Placement::Channel(channel)), None)
    );
    let (scope, warning) = spawn_placement(None, Some(&caller), moved, false);
    assert!(scope.is_none());
    assert!(warning.unwrap().contains("another project"));
    let strip = Placement::Worktree {
        repository: repository.into(),
        path: "/repo/linked-view".into(),
    };
    caller.channel = None;
    caller.channel_repository = None;
    caller.view_scope = Some(strip.clone());
    assert_eq!(
        spawn_placement(None, Some(&caller), repository, true),
        (Some(strip), None)
    );
    assert_eq!(
        spawn_placement(
            Some(Placement::Channel(explicit)),
            Some(&caller),
            repository,
            true
        )
        .0,
        Some(Placement::Channel(explicit))
    );
    // A checkout named for it wins over the caller's view, as a channel does.
    let named = Placement::Worktree {
        repository: repository.into(),
        path: "/repo".into(),
    };
    assert_eq!(
        spawn_placement(Some(named.clone()), Some(&caller), repository, true),
        (Some(named.clone()), None)
    );
    assert_eq!(
        spawn_placement(Some(named.clone()), None, repository, true),
        (Some(named), None),
        "an external caller can name a checkout as it names a channel"
    );
    let (scope, warning) =
        spawn_placement(None, Some(&caller), std::path::Path::new("/other"), true);
    assert!(scope.is_none());
    assert!(warning.unwrap().contains("another project"));
    // A missing or ambiguous view falls back to the lineage's channel.
    caller.view_scope = None;
    let lineage = ChannelId::new();
    caller.lineage_channel = Some(cagents::agent_execution::directory::ChannelHome {
        id: lineage,
        repository: repository.into(),
    });
    assert_eq!(
        spawn_placement(None, Some(&caller), repository, true),
        (Some(Placement::Channel(lineage)), None)
    );
    assert_eq!(
        spawn_placement(
            Some(Placement::Channel(explicit)),
            Some(&caller),
            repository,
            true
        )
        .0,
        Some(Placement::Channel(explicit)),
        "an explicit channel still wins over the lineage's"
    );
    // Another project's lineage channel is no home for this one's agent.
    let (scope, warning) =
        spawn_placement(None, Some(&caller), std::path::Path::new("/other"), true);
    assert!(scope.is_none());
    assert!(warning.unwrap().contains("another project"));
    // Only a lineage that never belonged to a channel gets a new one.
    caller.lineage_channel = None;
    let (scope, warning) = spawn_placement(None, Some(&caller), repository, true);
    assert!(scope.is_none());
    assert!(warning.unwrap().contains("belongs to no channel"));
    let mut legacy = serde_json::to_value(&caller).unwrap();
    legacy.as_object_mut().unwrap().remove("view_scope");
    legacy.as_object_mut().unwrap().remove("channel");
    legacy.as_object_mut().unwrap().remove("channel_repository");
    legacy.as_object_mut().unwrap().remove("lineage_channel");
    let legacy: Entry = serde_json::from_value(legacy).unwrap();
    assert!(legacy.lineage_channel.is_none());
    assert!(legacy.view_scope.is_none());
    assert!(legacy.channel.is_none());
    assert!(legacy.channel_repository.is_none());
}

#[test]
fn handles_resolve_by_unique_prefix_and_name_their_rivals() {
    let summaries = [
        summary(
            "1a2b3c4d-0000-4000-8000-000000000001",
            "9f8e7d6c-0000-4000-8000-000000000001",
        ),
        summary(
            "1a2b9999-0000-4000-8000-000000000002",
            "5555aaaa-0000-4000-8000-000000000002",
        ),
    ];
    let first = summaries[0].agent.id;
    let resolved = |handle: &str| resolve(&summaries, handle).unwrap();
    assert_eq!(resolved("1a2b3"), Some(Handle::Agent(first)));
    assert_eq!(resolved(" 1A2B3C "), Some(Handle::Agent(first)));
    assert_eq!(resolved("9f8e"), Some(Handle::Run(summaries[0].run)));
    assert_eq!(resolved(&first.to_string()), Some(Handle::Agent(first)));
    assert_eq!(
        resolved(&summaries[1].run.to_string()),
        Some(Handle::Run(summaries[1].run)),
        "a whole run ID is a run, though it parses as an agent ID too"
    );
    let ambiguous = resolve(&summaries, "1a2b").unwrap_err().message;
    assert!(
        ambiguous.contains("agent 1a2b3c4d-000") && ambiguous.contains("agent 1a2b9999-000"),
        "{ambiguous}"
    );
    assert_eq!(
        resolved("77777777-0000-4000-8000-000000000003"),
        None,
        "a whole ID outside the list is left to the command"
    );
    for missing in ["zzzz", "", "9", "9f8"] {
        assert!(resolve(&summaries, missing).is_err(), "{missing:?}");
    }

    // One that starts several of the caller's own is not looked up among
    // other sessions, where it could name exactly one.
    assert!(begins_one(&summaries, " 1A2B"));
    assert!(!begins_one(&summaries, "zzzz"));
}

#[test]
fn projects_are_named_or_located() {
    let name = super::super::project_argument("no-such-project-here".into()).unwrap();
    assert_eq!(name, Path::new("no-such-project-here"), "a word is a name");
    let nested = super::super::project_argument("no/such/place".into()).unwrap();
    assert!(nested.is_absolute(), "a path is a path, existing or not");
    let here = super::super::project_argument("src".into()).unwrap();
    assert!(
        here.is_absolute() && here.ends_with("src"),
        "an existing word is a path"
    );
    assert_eq!(
        primary_checkout(Path::new("/repo/.git")),
        Path::new("/repo")
    );
    assert_eq!(primary_checkout(Path::new("/notes")), Path::new("/notes"));
}

/// #3432: an explicit directory is refused unless the open project
/// containing it is the one named, including when no open project
/// contains it at all, such as the home directory.
#[test]
fn an_explicit_directory_must_be_in_the_named_project() {
    let project = Path::new("/srv/app/.git");
    assert!(inside_project(Path::new("/srv/app/src"), project, Some(project), false).is_ok());
    let other = Some(Path::new("/srv/other/.git"));
    for (containing, keyed) in [(None, false), (other, false), (other, true)] {
        let error = inside_project(Path::new("/srv"), project, containing, keyed).unwrap_err();
        assert_eq!(error.kind, "target");
        assert_eq!(
            error.message,
            "/srv is not in the project /srv/app; pass a directory inside it"
        );
    }
    // A keyed retry whose directory is gone is the daemon's to judge.
    assert!(inside_project(Path::new("/srv/gone"), project, None, true).is_ok());
}

#[test]
fn results_show_their_end_unless_asked_for_all() {
    let text = (1..=30)
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let tail = ShowArgs {
        full: false,
        tail: 2,
    };
    assert_eq!(
        tail.result(&text),
        "… 28 earlier lines (--full for all)\n29\n30"
    );
    assert_eq!(tail.result("one\ntwo\n"), "one\ntwo");
    let full = ShowArgs {
        full: true,
        tail: 2,
    };
    assert_eq!(full.result(&text), text);
}

#[test]
fn a_results_end_still_names_the_pictures_before_it() {
    let tail = ShowArgs {
        full: false,
        tail: 2,
    };
    let inline = format!("![Inline](data:image/png;base64,{})", "A".repeat(2_000));
    let text = format!(
        "The button is blue now.\n![Before](/a/before.png)\n![After](/a/after.png)\n{inline}\n\nNot checked:\nthe phone"
    );
    assert_eq!(
        tail.result(&text),
        "… 5 earlier lines (--full for all), with these pictures:\n\
         ![Before](/a/before.png)\n![After](/a/after.png)\n\n\
         Not checked:\nthe phone"
    );
    // One the end shows is not named twice.
    assert_eq!(
        tail.result("Done\n\n![After](/a/after.png)\nNot checked: the phone"),
        "… 2 earlier lines (--full for all)\n![After](/a/after.png)\nNot checked: the phone"
    );
}

fn serve_spawn_target_model(model: WorkspaceModel) -> (Session, thread::JoinHandle<()>) {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    server_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let server = thread::spawn(move || {
        answer(
            &mut server_stream,
            |request| matches!(request, ClientRequest::Connect { .. }),
            connected(),
        );
        while let Some(request) = read_frame::<ClientEnvelope>(&mut server_stream).unwrap() {
            let response = match request.request {
                ClientRequest::ReadWorkspaceModel => ServerResponse::WorkspaceModel {
                    model: model.clone(),
                },
                ClientRequest::Agent {
                    operation: Operation::Context { scope, .. },
                    ..
                } => {
                    let resolved = match scope {
                        Scope::Containing(path) => {
                            match cagents::project_location::place_among(&path, &model.projects)
                                .project
                            {
                                Some(project) => Scope::Project(project),
                                None => Scope::All,
                            }
                        }
                        Scope::Project(path) => {
                            let found = model
                                .projects
                                .iter()
                                .find(|project| {
                                    project.repository == path
                                        || primary_checkout(&project.repository) == path
                                        || project.name == path.to_string_lossy()
                                })
                                .map(|project| project.repository.clone())
                                .or_else(|| {
                                    cagents::project_location::place_among(&path, &model.projects)
                                        .project
                                });
                            match found {
                                Some(project) => Scope::Project(project),
                                None => Scope::All,
                            }
                        }
                        Scope::All => Scope::All,
                    };
                    ServerResponse::Agent(Reply::Context(directory::Context {
                        sessions: directory::Sessions {
                            caller: None,
                            scope: resolved,
                            sessions: Vec::new(),
                        },
                        lineage_channel: None,
                    }))
                }
                other => panic!("unexpected spawn target request: {other:?}"),
            };
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: proof(),
                    message: ServerMessage::Response { response },
                },
            )
            .unwrap();
        }
    });
    let mut session = Session::new(&ServiceRequestContext {
        authority: Authority::default(),
        person_in_shell: Some(false),
    });
    session.connection = Some(ControlClient::from_stream(client_stream).unwrap());
    (session, server)
}

fn spawn_target_fixture(
    checkout: &cagents::workspace_model::CheckoutFixture,
    other: &cagents::workspace_model::CheckoutFixture,
) -> (WorkspaceModel, ChannelId) {
    let channel_id = ChannelId::new();
    let model = WorkspaceModel {
        identity: uuid::Uuid::new_v4(),
        sequence: 1,
        projects: vec![
            ModelProject {
                repository: checkout.repository.clone(),
                name: "atlas".into(),
                kind: cagents::model::ProjectKind::Git,
                ordinal: 0,
            },
            ModelProject {
                repository: other.repository.clone(),
                name: "docs".into(),
                kind: cagents::model::ProjectKind::Git,
                ordinal: 1,
            },
        ],
        channels: vec![ModelChannel {
            id: channel_id,
            repository: checkout.repository.clone(),
            title: "Auth middleware".into(),
            title_source: Default::default(),
            ordinal: 1,
            checkout: Some(checkout.linked.clone()),
            internal: false,
            agent_title: None,
        }],
        ..WorkspaceModel::default()
    };
    (model, channel_id)
}

#[test]
fn agent_spawn_in_channel_with_bound_checkout_starts_in_worktree() {
    use cagents::control::grammar::Handle as GrammarHandle;
    let checkout = cagents::workspace_model::CheckoutFixture::new();
    let other = cagents::workspace_model::CheckoutFixture::new();
    let outside = tempfile::tempdir().unwrap();
    let (model, channel_id) = spawn_target_fixture(&checkout, &other);
    let (mut session, server) = serve_spawn_target_model(model);

    // Invoked from main checkout, outside any project, or another project:
    // `--channel` without `--directory` starts in the channel's bound worktree.
    for (handle, cwd) in [
        (GrammarHandle::Id(channel_id), checkout.main.clone()),
        (
            GrammarHandle::Named("Auth middleware".into()),
            outside.path().to_path_buf(),
        ),
        (GrammarHandle::Id(channel_id), other.main.clone()),
    ] {
        let target =
            resolve_spawn_target(&mut session, None, None, Some(handle), None, false, || {
                Ok(cwd)
            })
            .unwrap();
        assert_eq!(target.repository, checkout.repository);
        assert_eq!(target.directory, checkout.linked);
        assert_eq!(target.placement, Some(Placement::Channel(channel_id)));
    }

    // Naming the channel's own project without `--directory` still uses the
    // channel's bound worktree.
    let same_project = resolve_spawn_target(
        &mut session,
        Some(checkout.main.clone()),
        None,
        Some(GrammarHandle::Id(channel_id)),
        None,
        false,
        || Ok(checkout.main.clone()),
    )
    .unwrap();
    assert_eq!(same_project.repository, checkout.repository);
    assert_eq!(same_project.directory, checkout.linked);
    assert_eq!(same_project.placement, Some(Placement::Channel(channel_id)));

    // Naming a different project preserves cross-project placement rather than
    // forcing the channel's own worktree.
    let cross_project = resolve_spawn_target(
        &mut session,
        Some(other.main.clone()),
        None,
        Some(GrammarHandle::Id(channel_id)),
        None,
        false,
        || Ok(checkout.main.clone()),
    )
    .unwrap();
    assert_eq!(cross_project.repository, other.repository);
    assert_eq!(cross_project.directory, other.main);
    assert_eq!(
        cross_project.placement,
        Some(Placement::Channel(channel_id))
    );

    drop(session);
    server.join().unwrap();
}

#[test]
fn agent_spawn_with_explicit_directory_overrides_channel_checkout() {
    use cagents::control::grammar::Handle as GrammarHandle;
    let checkout = cagents::workspace_model::CheckoutFixture::new();
    let other = cagents::workspace_model::CheckoutFixture::new();
    let (model, channel_id) = spawn_target_fixture(&checkout, &other);
    let (mut session, server) = serve_spawn_target_model(model);

    for handle in [
        GrammarHandle::Id(channel_id),
        GrammarHandle::Named("Auth middleware".into()),
    ] {
        let target = resolve_spawn_target(
            &mut session,
            None,
            Some(checkout.main.clone()),
            Some(handle),
            None,
            false,
            || Ok(checkout.linked.clone()),
        )
        .unwrap();
        assert_eq!(target.repository, checkout.repository);
        assert_eq!(target.directory, checkout.main);
        assert_eq!(target.placement, Some(Placement::Channel(channel_id)));
    }

    // Even after the channel's bound worktree is deleted, an explicit
    // `--directory` still wins.
    std::fs::remove_dir_all(&checkout.linked).unwrap();
    let target = resolve_spawn_target(
        &mut session,
        None,
        Some(checkout.main.clone()),
        Some(GrammarHandle::Id(channel_id)),
        None,
        false,
        || Ok(checkout.main.clone()),
    )
    .unwrap();
    assert_eq!(target.repository, checkout.repository);
    assert_eq!(target.directory, checkout.main);
    assert_eq!(target.placement, Some(Placement::Channel(channel_id)));

    drop(session);
    server.join().unwrap();
}

#[test]
fn agent_spawn_in_channel_with_deleted_checkout_refuses_without_falling_back_to_main() {
    use cagents::control::grammar::Handle as GrammarHandle;
    let checkout = cagents::workspace_model::CheckoutFixture::new();
    let other = cagents::workspace_model::CheckoutFixture::new();
    let (model, channel_id) = spawn_target_fixture(&checkout, &other);
    std::fs::remove_dir_all(&checkout.linked).unwrap();
    let (mut session, server) = serve_spawn_target_model(model);

    for repository in [None, Some(checkout.main.clone())] {
        let error = resolve_spawn_target(
            &mut session,
            repository,
            None,
            Some(GrammarHandle::Id(channel_id)),
            None,
            false,
            || Ok(checkout.main.clone()),
        )
        .err()
        .unwrap();
        assert_eq!(error.kind, "target");
        assert!(
            error.message.contains("no longer available") && error.message.contains("--directory"),
            "{}",
            error.message
        );
    }

    // Recreating a plain non-worktree directory at the old path is also refused.
    std::fs::create_dir(&checkout.linked).unwrap();
    let error = resolve_spawn_target(
        &mut session,
        None,
        None,
        Some(GrammarHandle::Id(channel_id)),
        None,
        false,
        || Ok(checkout.main.clone()),
    )
    .err()
    .unwrap();
    assert_eq!(error.kind, "target");
    assert!(
        error.message.contains("no longer available"),
        "{}",
        error.message
    );
    std::fs::remove_dir(&checkout.linked).unwrap();

    // A keyed retry preserves the channel's checkout path so the daemon can
    // match an earlier acceptance (or reject a fresh key itself).
    let keyed = resolve_spawn_target(
        &mut session,
        None,
        None,
        Some(GrammarHandle::Id(channel_id)),
        None,
        true,
        || Ok(checkout.main.clone()),
    )
    .unwrap();
    assert_eq!(keyed.repository, checkout.repository);
    assert_eq!(keyed.directory, checkout.linked);
    assert_eq!(keyed.placement, Some(Placement::Channel(channel_id)));

    drop(session);
    server.join().unwrap();
}

#[test]
fn agent_spawn_without_channel_keeps_cwd_or_directory() {
    let checkout = cagents::workspace_model::CheckoutFixture::new();
    let other = cagents::workspace_model::CheckoutFixture::new();
    let (model, _) = spawn_target_fixture(&checkout, &other);
    let (mut session, server) = serve_spawn_target_model(model);

    let target = resolve_spawn_target(&mut session, None, None, None, None, false, || {
        Ok(checkout.main.clone())
    })
    .unwrap();
    assert_eq!(target.repository, checkout.repository);
    assert_eq!(target.directory, checkout.main);
    assert_eq!(target.placement, None);

    drop(session);
    server.join().unwrap();
}

#[test]
fn answers_against_fields_preserves_equals_in_claude_question_id() {
    use cagents::chat::{Answer, Choice, Field, Request, RequestKind};
    use cagents::terminal::ipc::ProtocolError;

    let field = |id: &str| Field {
        id: id.into(),
        label: String::new(),
        description: id.into(),
        choices: Vec::new(),
        multiple: false,
        secret: false,
        initial: String::new(),
        choices_only: false,
    };
    let question = "Use timeout=60 or timeout=300?";
    let known = vec![field(question), field("a"), field("a=b"), field("scope")];

    // Claude question IDs containing `=` stay whole, including repeated values.
    assert_eq!(
        answers_against_fields(
            &[
                format!("{question}=timeout=60"),
                format!("{question}=timeout=300"),
            ],
            &known,
        )
        .unwrap(),
        vec![Answer {
            field: question.into(),
            values: vec!["timeout=60".into(), "timeout=300".into()],
        }]
    );
    // Longest known `{id}=` prefix wins over a shorter prefix.
    assert_eq!(
        answers_against_fields(&["a=b=c".into(), "a=x".into()], &known).unwrap(),
        vec![
            Answer {
                field: "a=b".into(),
                values: vec!["c".into()],
            },
            Answer {
                field: "a".into(),
                values: vec!["x".into()],
            },
        ]
    );
    // Unknown fields fall back to `split_once('=')` for daemon validation.
    assert_eq!(
        answers_against_fields(&["other=value=1".into()], &known).unwrap(),
        vec![Answer {
            field: "other".into(),
            values: vec!["value=1".into()],
        }]
    );
    assert!(answers_against_fields(&["scope".into()], &known).is_err());

    // End-to-end: `answer_command` fetches pending requests once to match `=` in field IDs.
    let entry = summary(
        "11111111-0000-4000-8000-000000000001",
        "22222222-0000-4000-8000-000000000001",
    );
    let agent_id = entry.agent.id;
    let pending = Request {
        kind: RequestKind::Question,
        id: "q-1".into(),
        title: "Claude questions".into(),
        description: cagents::chat::CLAUDE_QUESTION_WAITING.into(),
        fields: vec![field(question)],
        actions: vec![Choice {
            id: "submit".into(),
            label: "Submit".into(),
            description: String::new(),
        }],
        subject: None,
    };
    let expected_answer = vec![Answer {
        field: question.into(),
        values: vec!["timeout=300".into()],
    }];
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let server = thread::spawn(move || {
        answer(&mut server_stream, |_| true, connected());
        answer(
            &mut server_stream,
            |request| {
                matches!(
                    request,
                    ClientRequest::Agent {
                        operation: Operation::Requests(id),
                        ..
                    } if *id == agent_id
                )
            },
            ServerResponse::Agent(Reply::Requests(vec![pending])),
        );
        answer(
            &mut server_stream,
            |request| {
                matches!(
                    request,
                    ClientRequest::Agent {
                        operation: Operation::Control {
                            agent,
                            command: Control::Answer {
                                request_id,
                                action,
                                answers,
                            },
                        },
                        ..
                    } if *agent == agent_id
                        && request_id == "q-1"
                        && action == "submit"
                        && *answers == expected_answer
                )
            },
            ServerResponse::Agent(Reply::Requests(Vec::new())),
        );
        assert!(
            read_frame::<ClientEnvelope>(&mut server_stream)
                .unwrap()
                .is_none()
        );
    });
    let mut session = Session::new(&ServiceRequestContext {
        authority: Authority::default(),
        person_in_shell: Some(false),
    });
    session.summaries = Some(vec![entry.clone()]);
    session.connection = Some(ControlClient::from_stream(client_stream).unwrap());
    let output = answer_command(
        &mut session,
        &agent_id.to_string(),
        "q-1".into(),
        "submit".into(),
        &[format!("{question}=timeout=300")],
    )
    .unwrap();
    assert_eq!(output.human, "Answered \"Claude questions\" with submit");
    drop(session);
    server.join().unwrap();

    // If fetching pending requests fails, `answer_command` falls back to `split_once('=')`.
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let server = thread::spawn(move || {
        answer(&mut server_stream, |_| true, connected());
        let req: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert!(matches!(
            req.request,
            ClientRequest::Agent {
                operation: Operation::Requests(id),
                ..
            } if id == agent_id
        ));
        write_frame(
            &mut server_stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(req.request_id),
                proof: proof(),
                message: ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "requests unavailable",
                    false,
                )),
            },
        )
        .unwrap();
        answer(
            &mut server_stream,
            |request| {
                matches!(
                    request,
                    ClientRequest::Agent {
                        operation: Operation::Control {
                            agent,
                            command: Control::Answer {
                                request_id,
                                action,
                                answers,
                            },
                        },
                        ..
                    } if *agent == agent_id
                        && request_id == "q-1"
                        && action == "submit"
                        && *answers
                            == [Answer {
                                field: "scope".into(),
                                values: vec!["api=v2".into()],
                            }]
                )
            },
            ServerResponse::Agent(Reply::Requests(Vec::new())),
        );
        assert!(
            read_frame::<ClientEnvelope>(&mut server_stream)
                .unwrap()
                .is_none()
        );
    });
    let mut session = Session::new(&ServiceRequestContext {
        authority: Authority::default(),
        person_in_shell: Some(false),
    });
    session.summaries = Some(vec![entry]);
    session.connection = Some(ControlClient::from_stream(client_stream).unwrap());
    let output = answer_command(
        &mut session,
        &agent_id.to_string(),
        "q-1".into(),
        "submit".into(),
        &["scope=api=v2".into()],
    )
    .unwrap();
    assert_eq!(output.human, "Answered q-1 with submit");
    drop(session);
    server.join().unwrap();
}

#[test]
fn requests_lines_includes_choice_descriptions_and_separates_field_label_and_description() {
    use cagents::chat::{Choice, Field, Request, RequestKind};
    let choice = |id: &str, label: &str, description: &str| Choice {
        id: id.into(),
        label: label.into(),
        description: description.into(),
    };
    let request = Request {
        kind: RequestKind::Question,
        id: "q-1".into(),
        title: "Claude questions".into(),
        description: cagents::chat::CLAUDE_QUESTION_WAITING.into(),
        fields: vec![
            Field {
                id: "Use timeout=60 or timeout=300?".into(),
                label: "Timeout".into(),
                description: "Use timeout=60 or timeout=300?".into(),
                choices: vec![
                    choice("60s", "60s", "Fail fast on CI."),
                    choice("300s", "300s", "Allow cold caches."),
                ],
                multiple: false,
                secret: false,
                initial: String::new(),
                choices_only: false,
            },
            Field {
                id: "store".into(),
                label: String::new(),
                description: String::new(),
                choices: vec![
                    choice("pg", "PostgreSQL", "Production default."),
                    choice("sqlite", "SQLite", ""),
                ],
                multiple: false,
                secret: false,
                initial: String::new(),
                choices_only: true,
            },
            Field {
                id: "targets".into(),
                label: String::new(),
                description: String::new(),
                choices: vec![
                    choice("ci", "CI checks", ""),
                    choice("docs", "Docs", "Build reference."),
                ],
                multiple: true,
                secret: false,
                initial: String::new(),
                choices_only: true,
            },
            Field {
                id: "tags".into(),
                label: String::new(),
                description: String::new(),
                choices: vec![
                    choice("smoke", "Smoke", "Fast subset."),
                    choice("full", "Full", "Complete suite."),
                ],
                multiple: true,
                secret: false,
                initial: String::new(),
                choices_only: false,
            },
            Field {
                id: "plain_multi".into(),
                label: String::new(),
                description: String::new(),
                choices: vec![choice("a", "", ""), choice("b", "", "")],
                multiple: true,
                secret: false,
                initial: String::new(),
                choices_only: true,
            },
            Field {
                id: "plain_custom_multi".into(),
                label: String::new(),
                description: String::new(),
                choices: vec![choice("a", "a", ""), choice("b", "B", "")],
                multiple: true,
                secret: false,
                initial: String::new(),
                choices_only: false,
            },
            Field {
                id: cagents::chat::DENIAL_NOTE.into(),
                label: "Note to Claude".into(),
                description: "Sent only if you deny: why, or what to do instead.".into(),
                choices: Vec::new(),
                multiple: false,
                secret: false,
                initial: String::new(),
                choices_only: false,
            },
            Field {
                id: "Use mode=fast?".into(),
                label: "Mode".into(),
                description: "Use mode=fast?".into(),
                choices: Vec::new(),
                multiple: false,
                secret: false,
                initial: String::new(),
                choices_only: false,
            },
            Field {
                id: "Use mode=safe?".into(),
                label: "Mode".into(),
                description: "Use mode=safe?".into(),
                choices: Vec::new(),
                multiple: false,
                secret: false,
                initial: String::new(),
                choices_only: false,
            },
        ],
        actions: vec![choice("submit", "Submit", "")],
        subject: None,
    };
    let text = requests_lines(AgentId::new(), &[request], Handles::default());
    assert!(
        text.contains(
            "\n  --field Timeout=…  Use timeout=60 or timeout=300? (or an answer of your own)\
             \n    60s  Fail fast on CI.\
             \n    300s  Allow cold caches.\
             \n  --field store=…\
             \n    pg  PostgreSQL: Production default.\
             \n    sqlite\
             \n  --field targets=… (repeatable)\
             \n    ci  CI checks\
             \n    docs  Build reference.\
             \n  --field tags=… (or an answer of your own; repeatable)\
             \n    smoke  Fast subset.\
             \n    full  Complete suite.\
             \n  --field plain_multi=… (one of a, b; repeatable)\
             \n  --field plain_custom_multi=… (one of a, b, or an answer of your own; repeatable)\
             \n  --field denial_note=…  Note to Claude: Sent only if you deny: why, or what to do instead.\
             \n  --field 'Use mode=fast?=…'  Mode\
             \n  --field 'Use mode=safe?=…'  Mode\n"
        ),
        "{text}"
    );
}

#[test]
fn person_in_shell_wait_does_not_poll_personal_inbox() {
    use cagents::agent_execution::mailbox::{Inbox, Message, Party, State as MailState};

    // A person's interactive shell inside cagents carries a session token,
    // and an external shell carries none; neither polls the mailbox while waiting.
    for context in [
        ServiceRequestContext {
            authority: Authority::session("shell-token".into()),
            person_in_shell: Some(true),
        },
        ServiceRequestContext {
            authority: Authority::default(),
            person_in_shell: None,
        },
    ] {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let (run_id, running_reply) = running();
        let mut done_reply = running_reply.clone();
        let Reply::Status { run, .. } = &mut done_reply else {
            panic!("expected status");
        };
        run.state = State::Succeeded;
        let server = thread::spawn(move || {
            answer(&mut server_stream, |_| true, connected());
            for reply in [running_reply, done_reply] {
                answer(
                    &mut server_stream,
                    |request| {
                        matches!(
                            request,
                            ClientRequest::Agent {
                                operation: Operation::Run(id),
                                ..
                            } if *id == run_id
                        )
                    },
                    ServerResponse::Agent(reply),
                );
            }
            assert!(
                read_frame::<ClientEnvelope>(&mut server_stream)
                    .unwrap()
                    .is_none(),
                "person shell wait must not poll the personal inbox"
            );
        });
        let mut session = Session::new(&context);
        session.connection = Some(ControlClient::from_stream(client_stream).unwrap());
        let waited = session
            .wait(&[WaitTarget::Run(run_id)], false, 5.0)
            .unwrap();
        assert_eq!(waited.ended_by(), "runs");
        assert!(waited.messages.is_empty());
        assert_eq!(waited.statuses[0].state, State::Succeeded);
        drop(session);
        server.join().unwrap();
    }

    // A hosted agent (person_in_shell == Some(false)) still wakes on arrived mail.
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let (run_id, running_reply) = running();
    let message = Message {
        id: cagents::model::MessageId::new(),
        from: Party::user(),
        to: Party::user(),
        reply_to: None,
        body: "Stop and check".into(),
        wait_until_ms: None,
        state: MailState::Read,
        created_ms: 1,
    };
    let delivered = vec![message.clone()];
    let server = thread::spawn(move || {
        answer(&mut server_stream, |_| true, connected());
        answer(
            &mut server_stream,
            |request| {
                matches!(
                    request,
                    ClientRequest::Agent {
                        operation: Operation::Run(id),
                        ..
                    } if *id == run_id
                )
            },
            ServerResponse::Agent(running_reply),
        );
        answer(
            &mut server_stream,
            |request| {
                matches!(
                    request,
                    ClientRequest::Agent {
                        operation: Operation::PeekInbox(Inbox {
                            all: false,
                            replies_to: None
                        }),
                        ..
                    }
                )
            },
            ServerResponse::Agent(Reply::Inbox(delivered)),
        );
        assert!(
            read_frame::<ClientEnvelope>(&mut server_stream)
                .unwrap()
                .is_none()
        );
    });
    let mut session = Session::new(&ServiceRequestContext {
        authority: Authority::session("agent-token".into()),
        person_in_shell: Some(false),
    });
    session.connection = Some(ControlClient::from_stream(client_stream).unwrap());
    let waited = session
        .wait(&[WaitTarget::Run(run_id)], false, 5.0)
        .unwrap();
    assert_eq!(waited.ended_by(), "messages");
    assert_eq!(waited.messages, vec![message]);
    drop(session);
    server.join().unwrap();
}

#[test]
fn wait_any_immediate_success_leaves_unresolved_runs_empty() {
    use cagents::terminal::ipc::ProtocolError;

    let mut first = summary(
        "11111111-0000-4000-8000-000000000001",
        "aaaa1111-0000-4000-8000-000000000001",
    );
    first.state = State::Succeeded;
    let second = summary(
        "22222222-0000-4000-8000-000000000002",
        "bbbb2222-0000-4000-8000-000000000002",
    );
    let first_run = Run {
        id: first.run,
        agent: first.agent.id,
        state: State::Succeeded,
        revision: 1,
        accepted_ms: 0,
        started_ms: Some(1),
        finished_ms: Some(2),
        provider_key: None,
        result: Default::default(),
    };
    let first_agent = first.agent.clone();
    let first_agent_id = first.agent.id;
    let first_run_id = first.run;
    let listed = vec![first.clone(), second.clone()];
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let server = thread::spawn(move || {
        answer(&mut server_stream, |_| true, connected());
        answer(
            &mut server_stream,
            |request| {
                matches!(
                    request,
                    ClientRequest::Agent {
                        operation: Operation::Run(id),
                        ..
                    } if *id == first_run_id
                )
            },
            ServerResponse::Agent(Reply::Status {
                agent: first_agent,
                run: first_run,
            }),
        );
        answer(
            &mut server_stream,
            |request| {
                matches!(
                    request,
                    ClientRequest::Agent {
                        operation: Operation::List,
                        ..
                    }
                )
            },
            ServerResponse::Agent(Reply::Listed(listed)),
        );
        let sessions: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert!(matches!(
            sessions.request,
            ClientRequest::Agent {
                operation: Operation::Sessions(_),
                ..
            }
        ));
        write_frame(
            &mut server_stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(sessions.request_id),
                proof: proof(),
                message: ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "no sessions",
                    false,
                )),
            },
        )
        .unwrap();
        assert!(
            read_frame::<ClientEnvelope>(&mut server_stream)
                .unwrap()
                .is_none(),
            "second handle must not be polled once the first is ready"
        );
    });
    let mut session = Session::new(&ServiceRequestContext {
        authority: Authority::default(),
        person_in_shell: Some(false),
    });
    session.summaries = Some(vec![first.clone(), second.clone()]);
    session.connection = Some(ControlClient::from_stream(client_stream).unwrap());
    let output = wait_command(
        &mut session,
        &[first.agent.id.to_string(), second.agent.id.to_string()],
        true,
        5.0,
        ShowArgs {
            full: false,
            tail: 20,
        },
    )
    .unwrap();
    assert_eq!(output.data["timed_out"], false);
    assert_eq!(output.data["ended_by"], "runs");
    assert_eq!(output.data["outcome"], "succeeded");
    assert_eq!(output.data["results"].as_array().unwrap().len(), 1);
    assert_eq!(output.data["unresolved_runs"], json!([]));
    drop(session);
    server.join().unwrap();

    // Timed-out waits still report runs whose initial status was never read.
    let targets = [WaitTarget::Run(first.run), WaitTarget::Run(second.run)];
    let first_status = ObservedStatus {
        agent: first.agent,
        run: Run {
            id: first.run,
            agent: first_agent_id,
            state: State::Running,
            revision: 1,
            accepted_ms: 0,
            started_ms: Some(1),
            finished_ms: None,
            provider_key: None,
            result: Default::default(),
        },
        state: State::Running,
    };
    assert_eq!(
        unresolved_runs(&targets, std::slice::from_ref(&first_status), true),
        vec![second.run]
    );
    assert!(unresolved_runs(&targets, &[first_status], false).is_empty());
}

#[test]
fn never_started_cancelled_agent_omits_transcript_hint() {
    let unstarted = summary(
        "06d754f7-0000-4000-8000-000000000001",
        "11112222-0000-4000-8000-000000000001",
    );
    assert!(unstarted.agent.session.is_none());
    assert!(unstarted.agent.console.is_none());
    for state in [State::Cancelled, State::Failed, State::Interrupted] {
        assert!(
            run_steps("cagents", "06d754f7", &unstarted.agent, state).is_empty(),
            "{state:?}"
        );
    }
    let status = ObservedStatus {
        agent: unstarted.agent.clone(),
        run: Run {
            id: unstarted.run,
            agent: unstarted.agent.id,
            state: State::Cancelled,
            revision: 1,
            accepted_ms: 0,
            started_ms: None,
            finished_ms: Some(1),
            provider_key: None,
            result: Default::default(),
        },
        state: State::Cancelled,
    };
    let show = ShowArgs {
        full: false,
        tail: 20,
    };
    let rendered = status.lines(false, show, Handles::default(), true);
    assert!(rendered.contains("Cancelled"), "{rendered}");
    assert!(!rendered.contains("transcript"), "{rendered}");
    assert!(!rendered.contains("hint:"), "{rendered}");
    assert!(runs_steps("cagents", std::slice::from_ref(&status), Handles::default()).is_empty());

    // Once an agent has a hosted session, its transcript hint returns, and
    // a mixed batch names only the started agent.
    let mut started = status.clone();
    started.agent.id = "99998888-0000-4000-8000-000000000002".parse().unwrap();
    started.run.agent = started.agent.id;
    started.agent.session = Some(hosted_chat(Provider::Claude));
    let rendered = started.lines(false, show, Handles::default(), true);
    assert!(
        rendered.contains("hint: `cagents transcript 99998888` reads its chat"),
        "{rendered}"
    );
    assert_eq!(
        super::super::format::hint(&runs_steps(
            "cagents",
            &[status, started],
            Handles::default()
        )),
        "hint: `cagents transcript 99998888` reads its chat"
    );
}

#[test]
fn requests_and_answer_commands_render_daemon_filtered_requests_without_extra_rpcs() {
    use cagents::chat::{Choice, Field, Request, RequestKind};

    let entry = summary(
        "11111111-0000-4000-8000-000000000001",
        "22222222-0000-4000-8000-000000000001",
    );
    let agent_id = entry.agent.id;
    let choice = |id: &str, label: &str| Choice {
        id: id.into(),
        label: label.into(),
        description: String::new(),
    };
    let filtered_request = Request {
        kind: RequestKind::Approval,
        id: "req-1".into(),
        title: "Allow Bash?".into(),
        description: "cargo test\n\nThe child's run has ended (Succeeded), so you can only refuse this request. Refuse it, then send the child a new message with `cagents agent send`, or ask the person or an agent with Full approvals to answer it in cagents.".into(),
        fields: Vec::new(),
        actions: vec![choice("deny", "Deny")],
        subject: None,
    };

    // `agent requests` makes a single `Operation::Requests` call, emits no
    // `decline_only` JSON fields, and shows the daemon's explanation from
    // `request.description`.
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let reply = filtered_request.clone();
    let server = thread::spawn(move || {
        answer(&mut server_stream, |_| true, connected());
        answer(
            &mut server_stream,
            |request| {
                matches!(
                    request,
                    ClientRequest::Agent {
                        operation: Operation::Requests(id),
                        ..
                    } if *id == agent_id
                )
            },
            ServerResponse::Agent(Reply::Requests(vec![reply])),
        );
        assert!(
            read_frame::<ClientEnvelope>(&mut server_stream)
                .unwrap()
                .is_none()
        );
    });
    let mut session = Session::new(&ServiceRequestContext {
        authority: Authority::session("limited-agent".into()),
        person_in_shell: Some(false),
    });
    session.summaries = Some(vec![entry.clone()]);
    session.connection = Some(ControlClient::from_stream(client_stream).unwrap());
    let output = requests_command(&mut session, &agent_id.to_string()).unwrap();
    assert!(!output.human.contains("\n    allow"), "{}", output.human);
    assert!(output.human.contains("\n    deny\n"), "{}", output.human);
    assert!(
        output
            .human
            .contains("The child's run has ended (Succeeded)"),
        "{}",
        output.human
    );
    assert!(
        output.human.contains("agent answer 11111111 req-1 ACTION"),
        "{}",
        output.human
    );
    assert!(output.data.get("decline_only").is_none(), "{}", output.data);
    assert!(
        output.data.get("decline_only_reason").is_none(),
        "{}",
        output.data
    );
    drop(session);
    server.join().unwrap();

    // A request with no accepted actions prints `asks:` instead of `--field`
    // flags and omits the `agent answer` hint, still with a single RPC.
    let unanswerable = Request {
        kind: RequestKind::Question,
        id: "req-2".into(),
        title: "Codex questions".into(),
        description: "The child's run has ended (Interrupted), so you could only refuse this request, and cagents knows none of its answers to do that. Ask the person or an agent with Full approvals to answer it in cagents.".into(),
        fields: vec![Field {
            id: "target".into(),
            label: "Target".into(),
            description: "Which branch?".into(),
            choices: Vec::new(),
            multiple: false,
            secret: false,
            initial: String::new(),
            choices_only: false,
        }],
        actions: Vec::new(),
        subject: None,
    };
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let server = thread::spawn(move || {
        answer(&mut server_stream, |_| true, connected());
        answer(
            &mut server_stream,
            |request| {
                matches!(
                    request,
                    ClientRequest::Agent {
                        operation: Operation::Requests(id),
                        ..
                    } if *id == agent_id
                )
            },
            ServerResponse::Agent(Reply::Requests(vec![unanswerable])),
        );
        assert!(
            read_frame::<ClientEnvelope>(&mut server_stream)
                .unwrap()
                .is_none()
        );
    });
    let mut session = Session::new(&ServiceRequestContext {
        authority: Authority::session("limited-agent".into()),
        person_in_shell: Some(false),
    });
    session.summaries = Some(vec![entry.clone()]);
    session.connection = Some(ControlClient::from_stream(client_stream).unwrap());
    let output = requests_command(&mut session, &agent_id.to_string()).unwrap();
    assert!(
        output.human.contains("actions: (none accepted here)"),
        "{}",
        output.human
    );
    assert!(
        output.human.contains("  asks:  Target: Which branch?"),
        "{}",
        output.human
    );
    assert!(!output.human.contains("--field"), "{}", output.human);
    assert!(!output.human.contains("agent answer"), "{}", output.human);
    assert!(output.data.get("decline_only").is_none(), "{}", output.data);
    drop(session);
    server.join().unwrap();

    // `agent answer` renders remaining daemon-filtered requests directly with
    // no extra `Operation::Status` probe and no `decline_only` JSON keys.
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let remaining = filtered_request;
    let server = thread::spawn(move || {
        answer(&mut server_stream, |_| true, connected());
        loop {
            let req: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            match req.request {
                ClientRequest::Agent {
                    operation: Operation::Requests(id),
                    ..
                } if id == agent_id => {
                    write_frame(
                        &mut server_stream,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(req.request_id),
                            proof: proof(),
                            message: ServerMessage::Response {
                                response: ServerResponse::Agent(Reply::Requests(Vec::new())),
                            },
                        },
                    )
                    .unwrap();
                }
                ClientRequest::Agent {
                    operation:
                        Operation::Control {
                            agent,
                            command:
                                Control::Answer {
                                    request_id, action, ..
                                },
                        },
                    ..
                } if agent == agent_id && request_id == "req-0" && action == "deny" => {
                    write_frame(
                        &mut server_stream,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(req.request_id),
                            proof: proof(),
                            message: ServerMessage::Response {
                                response: ServerResponse::Agent(Reply::Requests(vec![remaining])),
                            },
                        },
                    )
                    .unwrap();
                    break;
                }
                other => panic!("unexpected request: {other:?}"),
            }
        }
        assert!(
            read_frame::<ClientEnvelope>(&mut server_stream)
                .unwrap()
                .is_none()
        );
    });
    let mut session = Session::new(&ServiceRequestContext {
        authority: Authority::session("limited-agent".into()),
        person_in_shell: Some(false),
    });
    session.summaries = Some(vec![entry]);
    session.connection = Some(ControlClient::from_stream(client_stream).unwrap());
    let output = answer_command(
        &mut session,
        &agent_id.to_string(),
        "req-0".into(),
        "deny".into(),
        &[],
    )
    .unwrap();
    assert!(
        output
            .human
            .contains("The child's run has ended (Succeeded)"),
        "{}",
        output.human
    );
    assert!(output.data.get("decline_only").is_none(), "{}", output.data);
    assert!(
        output.data.get("decline_only_reason").is_none(),
        "{}",
        output.data
    );
    drop(session);
    server.join().unwrap();
}

/// `cagents agent status` surfaces wait diagnostics for sign-in, usage/no-allowance,
/// and launch failures — including when a later prompt is queued behind the held
/// head — in both human output and `--json`, without duplicating the usage-limit
/// continuation boilerplate.
#[test]
fn status_shows_wait_reasons_for_held_and_queued_runs_without_duplicating_usage_line() {
    use cagents::agent_execution::{
        State,
        directory::{Delegation, Entry, Member, Owner, Relation, Surface, UsageLimit},
    };

    let cases = [
        (
            "sign-in on held head",
            "Waiting for Claude Code sign-in. Sign in under Accounts and this run goes on by itself, or withdraw with `cagents agent interrupt`.",
        ),
        (
            "usage/no-allowance behind held head",
            "Queued behind an earlier run: Waiting because this Muse login has no usage allowance (No active subscription). Add a subscription or switch logins and retry, or withdraw with `cagents agent interrupt`.",
        ),
        (
            "launch failure behind held head",
            "Queued behind an earlier run: Waiting because Claude Code could not start (executable not found). Install or fix `claude` and this run goes on by itself, or withdraw with `cagents agent interrupt`.",
        ),
    ];

    let show = ShowArgs {
        full: false,
        tail: 20,
    };

    for (label, diagnostic) in cases {
        let (_, Reply::Status { agent, mut run }) = running() else {
            unreachable!()
        };
        run.state = State::Accepted;
        run.result.diagnostic = Some(diagnostic.into());
        let observed = ObservedStatus {
            agent: agent.clone(),
            run: run.clone(),
            state: run.state,
        };
        let rendered = observed.lines(false, show, Handles::default(), true);
        assert!(rendered.contains("Accepted"), "{label}: {rendered}");
        assert!(rendered.contains(diagnostic), "{label}: {rendered}");
        let data = observed.data();
        assert_eq!(
            data["run"]["result"]["diagnostic"], diagnostic,
            "{label}: {data}"
        );

        // When a usage limit is also reported on the member, `with_standing`
        // keeps the daemon's explicit wait diagnostic without duplicating the
        // older generic continuation line.
        let id = cagents::model::TerminalId::new();
        let mut member = Member {
            session: Entry {
                id,
                surface: Surface::Chat,
                provider: Some(Provider::Claude),
                title: None,
                channel: None,
                view_scope: None,
                channel_repository: None,
                lineage_channel: None,
                state: cagents::agent::ActivityState::Idle,
                directory: None,
                worktree: None,
                project: None,
                project_name: None,
                delegation: Some(Delegation {
                    agent: agent.id,
                    owner: Owner::User,
                    run: Some(run.id),
                    run_state: Some(State::Accepted),
                }),
                relation: Relation::Child,
                lineage: cagents::agent_execution::Lineage(id),
            },
            exited: false,
            failure: None,
            active_at: None,
            limit: Some(UsageLimit {
                summary: "Claude weekly limit reached".into(),
                reset: Some("3pm".into()),
                resets_at: None,
            }),
            account: None,
            cache: None,
            context: None,
            request: None,
            background: None,
            standing: None,
        };
        let standing_output = with_standing(rendered.clone(), Some(&member), None, 0);
        assert!(
            standing_output.contains(diagnostic),
            "{label}: {standing_output}"
        );
        assert!(
            !standing_output.contains("The run goes on by itself once there is usage again"),
            "{label}: should not duplicate generic line: {standing_output}"
        );

        // Without a member limit (e.g., sign-in, no-allowance, or launch
        // failure), the wait diagnostic is still clearly shown.
        member.limit = None;
        let without_limit = with_standing(rendered, Some(&member), None, 0);
        assert!(
            without_limit.contains(diagnostic),
            "{label}: {without_limit}"
        );
    }
}

#[test]
fn requests_lines_and_json_include_wait_age_and_asked_at_ms_only_when_known() {
    use cagents::chat::{Choice, Request, RequestKind};
    let agent = AgentId::new();
    let chat_id = TerminalId::new();
    let other_chat = TerminalId::new();
    let request = Request {
        kind: RequestKind::Approval,
        id: "r0123456789abcdef0123456789abcdef".into(),
        title: "Bash: cargo test".into(),
        description: "Run tests".into(),
        fields: Vec::new(),
        actions: vec![Choice {
            id: "allow".into(),
            label: "Allow".into(),
            description: String::new(),
        }],
        subject: None,
    };
    let other = Request {
        id: "rfedcba9876543210fedcba9876543210".into(),
        title: "Bash: cargo clippy".into(),
        ..request.clone()
    };

    let now = 20 * 60_000;
    let asked_at_ms = 8 * 60_000;
    let times = BTreeMap::from([
        ((chat_id, request.id.clone()), asked_at_ms),
        ((other_chat, "shared".into()), 1_000),
        ((chat_id, "shared".into()), 2_000),
    ]);

    // Exact chat_id lookup resolves even when another chat shares a raw id;
    // unique request_id fallback resolves when chat_id is None; ambiguous raw
    // id with chat_id None is left unknown.
    let matched = request_asked_at_for(&[request.clone(), other.clone()], &times, Some(chat_id));
    assert_eq!(matched.get(&request.id), Some(&asked_at_ms));
    assert_eq!(matched.get(&other.id), None);
    let fallback = request_asked_at_for(&[request.clone()], &times, None);
    assert_eq!(fallback.get(&request.id), Some(&asked_at_ms));
    let shared = Request {
        id: "shared".into(),
        ..request.clone()
    };
    assert!(request_asked_at_for(&[shared.clone()], &times, None).is_empty());
    assert_eq!(
        request_asked_at_for(&[shared], &times, Some(chat_id)).get("shared"),
        Some(&2_000)
    );

    // Human output appends ` (waiting {elapsed})` only when timestamp is known.
    let with_age = requests_lines_at(
        agent,
        &[request.clone(), other.clone()],
        Handles::default(),
        &matched,
        now,
    );
    assert!(
        with_age.contains(&format!(
            "request {}: Bash: cargo test (waiting 12 min)\n",
            request.id
        )),
        "{with_age}"
    );
    assert!(
        with_age.contains(&format!("request {}: Bash: cargo clippy\n", other.id)),
        "{with_age}"
    );

    let without_age = requests_lines(agent, std::slice::from_ref(&request), Handles::default());
    assert!(
        without_age.starts_with(&format!("request {}: Bash: cargo test\n", request.id)),
        "{without_age}"
    );

    // JSON includes `asked_at_ms` when known and omits it when absent.
    let json_rows = requests_json(&[request, other], &matched);
    assert_eq!(json_rows[0]["asked_at_ms"], json!(asked_at_ms));
    assert!(json_rows[1].get("asked_at_ms").is_none());
}
