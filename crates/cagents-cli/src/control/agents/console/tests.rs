use super::*;

/// A terminal drops what a line holds past its limit and says nothing, so half
/// a prompt would be sent as if it were all of it.
#[test]
fn a_line_the_terminal_may_have_cut_is_not_sent() {
    let mut cut = vec![b'a'; TERMINAL_LINE_BYTES];
    cut.extend_from_slice(b"\nnext\n");
    let mut reader = cut.as_slice();
    assert_eq!(read_line(&mut reader, true), Line::Cut);
    assert_eq!(read_line(&mut reader, true), Line::Text("next".into()));
    assert_eq!(read_line(&mut reader, true), Line::Ended(None));

    // Cut inside a character, it closed the console.
    let mut split = vec![b'a'; TERMINAL_LINE_BYTES - 1];
    split.extend_from_slice(&"é".as_bytes()[..1]);
    split.push(b'\n');
    assert_eq!(read_line(&mut split.as_slice(), true), Line::Cut);
    assert_eq!(read_line(&mut split.as_slice(), false), Line::NotText);

    // A shorter line is whole, and so is any that didn't come by a terminal.
    let whole = |length| format!("{}\r\n", "a".repeat(length));
    assert_eq!(
        read_line(&mut whole(TERMINAL_LINE_BYTES - 2).as_bytes(), true),
        Line::Text("a".repeat(TERMINAL_LINE_BYTES - 2))
    );
    assert_eq!(
        read_line(&mut whole(TERMINAL_LINE_BYTES).as_bytes(), false),
        Line::Text("a".repeat(TERMINAL_LINE_BYTES))
    );
}

/// Feeds the transcript through `frames` and returns what each one prints.
fn console_output(frames: &[&str]) -> Vec<String> {
    let mut transcript = ConsoleTranscript::default();
    frames.iter().map(|text| transcript.advance(text)).collect()
}

#[test]
fn console_prints_a_growing_line_once_it_is_complete() {
    assert_eq!(
        console_output(&[
            "User: Build it\nAssistant: Star",
            "User: Build it\nAssistant: Starting the build.",
            "User: Build it\nAssistant: Starting the build.\nSecond li",
            "User: Build it\nAssistant: Starting the build.\nSecond line.\n",
        ]),
        [
            "User: Build it\n",
            "",
            "Assistant: Starting the build.\n",
            "Second line.\n",
        ]
    );
}

#[test]
fn console_prints_late_settled_steps_without_replaying_the_transcript() {
    let built = "User: Build it\nAssistant: Started the build.\n";
    assert_eq!(
        console_output(&[
            built,
            // A background tool settles before text already printed.
            "User: Build it\nCalled Agent\nAssistant: Started the build.\n",
            // Growth at the end still streams as a plain suffix.
            "User: Build it\nCalled Agent\nAssistant: Started the build.\nAssistant: Done\n",
            // A second step with the same name is a new line.
            "User: Build it\nCalled Agent\nCalled Agent\nAssistant: Started the build.\nAssistant: Done\n",
        ]),
        [
            built,
            "Called Agent\n",
            "Assistant: Done\n",
            "Called Agent\n"
        ]
    );
}

/// Lines leaving the front of a bounded transcript print nothing, and a
/// recurring line arriving at its end is still new. Counting occurrences
/// without their position would take one for the other.
#[test]
fn console_keeps_new_lines_when_the_front_of_the_transcript_drops() {
    assert_eq!(
        console_output(&["Ran tests\nEdited a.rs\n", "Edited a.rs\nRan tests\n"]),
        ["Ran tests\nEdited a.rs\n", "Ran tests\n"]
    );
    assert_eq!(
        console_output(&["Ran tests\nEdited a.rs\nRead b.rs\n", "Read b.rs\n"]),
        ["Ran tests\nEdited a.rs\nRead b.rs\n", ""]
    );
}

/// Recurring steps must not make a sliding transcript print out of order.
#[test]
fn console_keeps_order_while_a_long_transcript_slides() {
    let round = |n: u32| format!("Assistant: Round {n}\nRan test {n}\nCalled Agent\n");
    let window = |rounds: std::ops::Range<u32>| rounds.map(round).collect::<String>();
    let mut transcript = ConsoleTranscript::default();
    let mut printed = transcript.advance(&window(0..40));
    for end in 41..=80 {
        printed.push_str(&transcript.advance(&window(end - 40..end)));
    }
    assert_eq!(printed, window(0..80));
}

/// A window that slides by a part of a round can start on any of its lines.
#[test]
fn console_keeps_order_when_the_window_slides_by_single_lines() {
    let lines = (0..300)
        .flat_map(|n| {
            [
                format!("Assistant: Round {n}\n"),
                "Called Agent\n".to_owned(),
                "Called Agent\n".to_owned(),
            ]
        })
        .collect::<Vec<_>>();
    let mut transcript = ConsoleTranscript::default();
    let mut printed = String::new();
    for end in 1..=lines.len() {
        printed.push_str(&transcript.advance(&lines[end.saturating_sub(128)..end].concat()));
    }
    assert_eq!(printed, lines.concat());
}

#[test]
fn console_rereads_periodically_only_while_a_run_is_working() {
    let unchanged = |working| {
        (1..=16)
            .filter(|reads| console_read_cursor(Some(7), working, *reads).is_none())
            .count()
    };
    assert_eq!(unchanged(false), 0);
    assert_eq!(unchanged(true), 2);
    assert_eq!(console_read_cursor(None, false, 1), None);
}

/// A question's context prints before it; a line that goes on being written
/// afterwards prints complete, once.
#[test]
fn console_prints_the_held_line_before_a_question() {
    let mut transcript = ConsoleTranscript::default();
    assert_eq!(transcript.advance("Ran x\nAssistant: Which"), "Ran x\n");
    assert_eq!(
        transcript.advance_to_question("Ran x\nAssistant: Which"),
        "Assistant: Which\n"
    );
    assert_eq!(transcript.advance("Ran x\nAssistant: Which"), "");
    assert_eq!(
        transcript.advance("Ran x\nAssistant: Which one?\n"),
        "Assistant: Which one?\n"
    );
    assert_eq!(transcript.advance_to_question("Ran x\n"), "");
}

/// A line it has shown going back to being held open prints nothing new,
/// and nothing twice when it completes.
#[test]
fn console_does_not_reprint_a_line_held_open_again() {
    assert_eq!(
        console_output(&[
            "Ran x\n",
            "Ran x",
            "Ran x\nAssistant: Lo",
            "Ran x\nAssistant: Long\n"
        ]),
        ["Ran x\n", "", "", "Assistant: Long\n"]
    );
}

/// A step settling while the front drops prints only that step and what
/// was appended.
#[test]
fn console_prints_a_late_step_while_the_window_slides() {
    let round = |n: u32| format!("Assistant: Round {n}\nCalled Agent\n");
    let window = |rounds: std::ops::Range<u32>| rounds.map(round).collect::<String>();
    let mut transcript = ConsoleTranscript::default();
    transcript.advance(&window(0..40));
    let settled = format!("{}Ran late step\n{}", window(1..39), window(39..41),);
    assert_eq!(
        transcript.advance(&settled),
        format!("Ran late step\n{}", round(40)),
    );
}

#[test]
fn console_run_outcomes_name_no_transport_identifier() {
    use cagents::agent_execution::{ResultSummary, Run, State};
    let mut run = Run {
        id: cagents::model::RunId::new(),
        agent: AgentId::new(),
        state: State::Running,
        revision: 1,
        accepted_ms: 0,
        started_ms: None,
        finished_ms: None,
        provider_key: None,
        result: ResultSummary::default(),
    };
    assert_eq!(console_run_outcome(&run), None);
    run.state = State::Succeeded;
    assert_eq!(console_run_outcome(&run).unwrap(), "Finished");
    run.result.usage.input_tokens = 12;
    run.result.usage.output_tokens = 3;
    assert_eq!(
        console_run_outcome(&run).unwrap(),
        "Finished (12 input, 3 output tokens)"
    );
}

#[test]
fn console_requests_read_as_questions_with_the_ids_to_answer_them() {
    use cagents::chat::{Choice, Field, Request, RequestKind};
    let choice = |id: &str, label: &str| Choice {
        id: id.into(),
        label: label.into(),
        description: String::new(),
    };
    let mut request = Request {
        kind: RequestKind::Question,
        id: "request-1".into(),
        title: "Which branch?".into(),
        description: "Pick the base.".into(),
        fields: vec![Field {
            id: "base".into(),
            label: "Base".into(),
            description: "Where it lands".into(),
            choices: vec![choice("main", "Main branch")],
            multiple: true,
            secret: false,
            initial: String::new(),
            choices_only: false,
        }],
        actions: vec![choice("submit", "Submit"), choice("deny", "deny")],
        subject: None,
    };
    assert_eq!(
        console_request(&request),
        "Input requested: Which branch?\n\
         Pick the base.\n\
         Field base (Base): Where it lands\n\
         Choices: main (Main branch). Or an answer of your own.\n\
         Several values allowed.\n\
         Actions: submit (Submit); deny\n\
         Use /answer request-1 ACTION [{\"field\":\"base\",\"values\":[\"VALUE\"]}]"
    );
    let mut second = request.fields[0].clone();
    second.id = "head".into();
    request.fields.push(second);
    assert!(
        console_request(&request).ends_with(
            r#"[{"field":"base","values":["VALUE"]},{"field":"head","values":["VALUE"]}]"#
        ),
        "every field has to be answered"
    );
    request.fields.pop();
    request.actions[1].description = "Stop here".into();
    request.fields[0].label = String::new();
    request.fields[0].initial = "main".into();
    let text = console_request(&request);
    assert!(
        text.contains("Actions: submit (Submit); deny: Stop here\n"),
        "{text}"
    );
    assert!(text.contains("Field base: Where it lands"), "{text}");
    assert!(text.contains("\nCurrently: main."), "{text}");
    let mut claude = request.clone();
    claude.fields[0].id = "Which crash report?".into();
    claude.fields[0].label = "Report".into();
    claude.fields[0].description = "Which crash report?".into();
    let text = console_request(&claude);
    assert!(
        text.contains("Field Which crash report? (Report)\n"),
        "{text}"
    );
    assert!(text.ends_with(r#"[{"field":"Which crash report?","values":["VALUE"]}]"#));
    request.fields[0].choices_only = true;
    let text = console_request(&request);
    assert!(
        text.contains("Choices: main (Main branch).\n"),
        "only the choices are offered: {text}"
    );
    request.fields[0].secret = true;
    let text = console_request(&request);
    assert!(text.contains("this console shows what you type"), "{text}");
    assert!(
        !text.contains("Currently"),
        "a secret's value stays hidden: {text}"
    );
    request.fields.clear();
    assert!(console_request(&request).ends_with("Use /answer request-1 ACTION"));
}

#[test]
fn replacement_console_waits_for_the_daemons_initial_listener_and_handshake() {
    use cagents::terminal_ipc::{
        ClientEnvelope, PROTOCOL_VERSION, ServerEnvelope, ServerMessage, ServerResponse,
        read_frame, write_frame,
    };
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("daemon.sock");
    let server_socket = socket.clone();
    let server = thread::spawn(move || {
        thread::sleep(Duration::from_millis(30));
        let listener = cagents::descriptor::bind(&server_socket).unwrap();
        let (mut stream, _) = cagents::descriptor::accept(&listener).unwrap();
        let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        thread::sleep(Duration::from_millis(30));
        let proof = cagents::model::HostSessionProof {
            host_session_id: cagents::model::HostSessionId::new("console"),
            boot_id: cagents::model::BootId::new("console"),
            host_incarnation: cagents::model::HostIncarnation::new("restored"),
        };
        write_frame(
            &mut stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof,
                        resumed: Vec::new(),
                    },
                },
            },
        )
        .unwrap();
    });
    connect_console(&socket, Instant::now() + Duration::from_secs(2)).unwrap();
    server.join().unwrap();
    assert!(!console_connection_transient(
        &ControlError::UnsupportedVersion { actual: 1 }
    ));
    assert!(!console_connection_transient(&ControlError::ProofMismatch));
}

#[test]
fn replacement_console_connection_has_a_bounded_startup_deadline() {
    let root = tempfile::tempdir().unwrap();
    let start = Instant::now();
    assert!(
        connect_console(
            &root.path().join("absent.sock"),
            start + Duration::from_millis(30)
        )
        .is_err()
    );
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn replacement_console_waits_for_its_exact_startup_owner_then_reads_console_rpc() {
    use cagents::terminal_ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
        ServerResponse, read_frame, write_frame,
    };
    let root = tempfile::tempdir().unwrap();
    let paths = cagents::daemon::RuntimePaths {
        directory: root.path().into(),
        socket: root.path().join("daemon.sock"),
        lock: root.path().join("cagentsd.lock"),
    };
    let proof = cagents::model::HostSessionProof {
        host_session_id: cagents::model::HostSessionId::new("console"),
        boot_id: cagents::daemon::read_boot_id().unwrap(),
        host_incarnation: cagents::model::HostIncarnation::new("slow-startup"),
    };
    let _lease = cagents::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let listener = cagents::descriptor::bind(&paths.socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let peer = proof.clone();
    let server = thread::spawn(move || {
        // Later unrelated restores outlast both the initial grace and
        // multiple handshake attempts. This is the actual RPC codec.
        thread::sleep(Duration::from_millis(180));
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            assert!(
                Instant::now() < deadline,
                "the startup console never reconnected"
            );
            let (mut stream, _) = match cagents::descriptor::accept(&listener) {
                Ok(pair) => pair,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(error) => panic!("{error}"),
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let Ok(Some(request)) = read_frame::<ClientEnvelope>(&mut stream) else {
                continue;
            };
            // Discard attempts which ended before the daemon began serving.
            stream.set_nonblocking(true).unwrap();
            let mut byte = [0u8; 1];
            if matches!(std::io::Read::read(&mut stream, &mut byte), Ok(0)) {
                continue;
            }
            stream.set_nonblocking(false).unwrap();
            if write_frame(
                &mut stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: peer.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: peer.clone(),
                            resumed: Vec::new(),
                        },
                    },
                },
            )
            .is_err()
            {
                continue;
            }
            let Ok(Some(request)) = read_frame::<ClientEnvelope>(&mut stream) else {
                continue;
            };
            assert!(matches!(
                request.request,
                ClientRequest::Agent {
                    operation: cagents::agent_execution::Operation::Console {
                        command: cagents::agent_execution::ConsoleCommand::Read { .. },
                        ..
                    },
                    ..
                }
            ));
            write_frame(
                &mut stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: peer,
                    message: ServerMessage::Response {
                        response: ServerResponse::Agent(cagents::agent_execution::Reply::Console(
                            None,
                        )),
                    },
                },
            )
            .unwrap();
            break;
        }
    });
    let started = Instant::now();
    let startup = ConsoleStartup {
        deadline: started + Duration::from_millis(20),
        owner: Some((paths.lock, proof)),
        attempt_timeout: Duration::from_millis(30),
    };
    let mut client = startup.connect(&paths.socket).unwrap();
    let response = client
        .agent(
            Authority::default(),
            cagents::agent_execution::Operation::Console {
                agent: AgentId::new(),
                command: cagents::agent_execution::ConsoleCommand::Read {
                    after_generation: None,
                    after_run: None,
                },
            },
        )
        .unwrap();
    assert!(matches!(
        response,
        cagents::agent_execution::Reply::Console(None)
    ));
    assert!(started.elapsed() > Duration::from_millis(180));
    server.join().unwrap();
}

#[test]
fn replacement_console_stops_waiting_when_its_exact_startup_owner_leaves() {
    let root = tempfile::tempdir().unwrap();
    let paths = cagents::daemon::RuntimePaths {
        directory: root.path().into(),
        socket: root.path().join("absent.sock"),
        lock: root.path().join("cagentsd.lock"),
    };
    let proof = cagents::model::HostSessionProof {
        host_session_id: cagents::model::HostSessionId::new("console"),
        boot_id: cagents::daemon::read_boot_id().unwrap(),
        host_incarnation: cagents::model::HostIncarnation::new("gone-startup"),
    };
    let lease = cagents::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let startup = ConsoleStartup {
        deadline: Instant::now() + Duration::from_secs(45),
        owner: Some((paths.lock, proof)),
        attempt_timeout: Duration::from_millis(30),
    };
    let reader = thread::spawn(move || startup.connect(&paths.socket).is_err());
    thread::sleep(Duration::from_millis(80));
    drop(lease);
    let stopped = Instant::now();
    assert!(reader.join().unwrap());
    assert!(stopped.elapsed() < Duration::from_secs(1));
}

#[test]
fn a_console_outlasts_a_late_answer_while_its_daemon_runs() {
    use cagents::terminal_ipc::{
        ClientEnvelope, FrameError, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
        ServerResponse, read_frame, write_frame,
    };
    let root = tempfile::tempdir().unwrap();
    let paths = cagents::daemon::RuntimePaths {
        directory: root.path().into(),
        socket: root.path().join("daemon.sock"),
        lock: root.path().join("cagentsd.lock"),
    };
    let proof = cagents::model::HostSessionProof {
        host_session_id: cagents::model::HostSessionId::new("console"),
        boot_id: cagents::daemon::read_boot_id().unwrap(),
        host_incarnation: cagents::model::HostIncarnation::new("busy"),
    };
    let lease = cagents::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let listener = cagents::descriptor::bind(&paths.socket).unwrap();
    let server = thread::spawn(move || {
        // The connection the late reply belongs to, then the one replacing it.
        (0..2)
            .map(|_| {
                let (mut stream, _) = cagents::descriptor::accept(&listener).unwrap();
                let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                write_frame(
                    &mut stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request.request_id),
                        proof: proof.clone(),
                        message: ServerMessage::Response {
                            response: ServerResponse::Connected {
                                proof: proof.clone(),
                                resumed: Vec::new(),
                            },
                        },
                    },
                )
                .unwrap();
                stream
            })
            .collect::<Vec<_>>()
    });
    let first = connect_console(&paths.socket, Instant::now() + Duration::from_secs(5)).unwrap();
    let serving = ConsoleStartup::serving(&paths.socket, &first);
    let late = ControlError::ReplyTimeout {
        timeout: Duration::from_secs(5),
        error: FrameError::Io(io::ErrorKind::TimedOut.into()),
    };
    let second = serving.after_timeout(&paths.socket, &late).unwrap();
    assert_eq!(second.unwrap().proof(), first.proof());
    server.join().unwrap();

    // A daemon that hung up, or is gone, still ends the console.
    let ended = serving.after_timeout(&paths.socket, &ControlError::ConnectionClosed);
    assert!(ended.unwrap().is_none());
    drop(lease);
    assert!(
        serving
            .after_timeout(&paths.socket, &late)
            .unwrap()
            .is_none()
    );
}

#[test]
fn console_refusal_names_no_protocol_code() {
    let refusal = console_refusal(&ControlError::Remote {
        code: cagents::terminal::ipc::ProtocolErrorCode::InvalidRequest,
        message: "The agent is busy".into(),
        retryable: false,
    });
    assert_eq!(refusal, "The agent is busy");
}

#[test]
fn printed_answer_template_accepts_values_for_every_field() {
    use cagents::chat::{Answer, Choice, Command, Field, Request, RequestKind};

    let request = Request {
        kind: RequestKind::Question,
        id: "request-2".into(),
        title: "How should this land?".into(),
        description: String::new(),
        fields: ["base", "note"]
            .map(|id| Field {
                id: id.into(),
                label: String::new(),
                description: String::new(),
                choices: Vec::new(),
                multiple: false,
                secret: false,
                initial: String::new(),
                choices_only: false,
            })
            .into(),
        actions: vec![Choice {
            id: "submit".into(),
            label: "Submit".into(),
            description: String::new(),
        }],
        subject: None,
    };
    let rendered = console_request(&request);
    let command = rendered
        .lines()
        .last()
        .and_then(|line| line.strip_prefix("Use "))
        .expect("answer instructions")
        .replace("ACTION", "submit")
        .replacen("VALUE", "main", 1)
        .replacen("VALUE", "review first", 1);
    let ConsoleCommand::Control(Command::Answer {
        request_id,
        action,
        answers,
    }) = console_input(&command).unwrap()
    else {
        panic!("expected an answer");
    };
    assert_eq!(request_id, request.id);
    assert_eq!(action, "submit");
    assert_eq!(
        answers,
        [
            Answer {
                field: "base".into(),
                values: vec!["main".into()],
            },
            Answer {
                field: "note".into(),
                values: vec!["review first".into()],
            },
        ],
    );
}

#[test]
fn console_answers_require_explicit_request_action_and_structured_fields() {
    use cagents::agent_execution::ConsoleCommand;
    let ConsoleCommand::Control(cagents::chat::Command::Answer {
        request_id,
        action,
        answers,
    }) =
        console_input(r#"/answer request-1 submit [{"field":"choice","values":["review first"]}]"#)
            .unwrap()
    else {
        panic!()
    };
    assert_eq!(request_id, "request-1");
    assert_eq!(action, "submit");
    assert_eq!(
        answers,
        vec![cagents::chat::Answer {
            field: "choice".into(),
            values: vec!["review first".into()]
        }]
    );
    assert!(console_input("/answer request-1").is_err());
    assert!(console_input("/answer request-1 allow not-json").is_err());
    assert!(console_input("/allow-everything").is_err());
    assert!(matches!(
        console_input("/interrupt").unwrap(),
        ConsoleCommand::Interrupt {
            including_subagents: false
        }
    ));
    assert!(matches!(
        console_input("/interrupt --including-subagents").unwrap(),
        ConsoleCommand::Interrupt {
            including_subagents: true
        }
    ));
    assert!(console_input("/interrupt --unknown").is_err());
    assert!(
        matches!(console_input("ordinary follow-up").unwrap(), ConsoleCommand::Submit { prompt, .. } if prompt == "ordinary follow-up")
    );
}
