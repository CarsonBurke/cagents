//! End-to-end host tests for person approval of sandboxed agents' terminal and
//! browser requests (#7864).

use super::*;
use crate::host::agent_execution::directory::context;
use crate::{
    agent::ActivityState,
    agent_execution::permission::Restriction,
    browser_agent::Request as BrowserRequest,
    chat::{Command as ChatCommand, Request as ChatRequest, RequestKind},
    host::client::{process_request, process_wire_request},
    model::{LaunchRecipe, TerminalContinuity, TerminalId, TerminalSession},
    terminal_ipc::{
        ClientRequest, PreparedResponse, ProtocolError, ProtocolErrorCode, ServerResponse,
        TerminalSpawnOptions,
    },
};
// Only Linux serves `Browser::Endpoint`; elsewhere it is refused.
#[cfg(target_os = "linux")]
use crate::browser_agent::Reply as BrowserReply;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn shell_session(working_directory: &Path) -> TerminalSession {
    let recipe = LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "exec cat".into()],
        working_directory: working_directory.to_path_buf(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    }
}

fn sandboxed_chat_fixture() -> (SharedHost, TerminalId, PathBuf, Submit, Authority, u64, u64) {
    let (host, request, path) = fixture();
    let project = path.parent().unwrap().to_path_buf();
    let accepted = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let chat_id = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap()
        .session
        .unwrap()
        .id();

    const WINDOW: u64 = 1;
    const AGENT: u64 = 2;
    {
        let mut state = host.lock().unwrap();
        state.register_client(WINDOW);
        state.register_client(AGENT);
        // Mark the live chat as running inside its provider's sandbox and
        // subscribe `WINDOW` as visible so `read_presentation` works.
        let record = state.chats.get(&chat_id).unwrap();
        let mut stream = record.stream();
        stream.launched_sandbox = Some(Restriction::Sandbox);
        stream.subscribers.insert(WINDOW, true);
    }
    let authority = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(chat_id)
        .expect("chat session must have a capability");
    process_request(
        &host,
        AGENT,
        ClientRequest::Authenticate {
            authority: authority.clone(),
        },
    )
    .unwrap();
    (host, chat_id, project, request, authority, WINDOW, AGENT)
}

fn wait_for_pending(host: &SharedHost, chat_id: TerminalId) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if host.services().sandbox_approvals().has_pending(chat_id) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for sandbox approval prompt on chat {chat_id}");
}

fn read_chat_requests(
    host: &SharedHost,
    window: u64,
    chat_id: TerminalId,
    after: Option<u64>,
) -> (u64, Vec<ChatRequest>) {
    let (response, _, _) = process_wire_request(
        host,
        window,
        ClientRequest::ChatRead {
            chat_id,
            after_generation: after,
        },
        None,
        None,
    )
    .unwrap();
    let decoded = match response {
        PreparedResponse::Decoded(response) => response,
        PreparedResponse::EncodedChat { bytes, .. } => postcard::from_bytes(&bytes).unwrap(),
    };
    match decoded {
        ServerResponse::ChatSnapshot {
            snapshot: Some(snapshot),
            ..
        } => (snapshot.generation, snapshot.requests),
        ServerResponse::ChatUpdate { update, .. } => {
            (update.metadata.generation, update.metadata.requests)
        }
        other => panic!("unexpected chat read reply: {other:?}"),
    }
}

/// A reader with a window of its own sees what waits for the person as the
/// readers of the shared window do, and is held to the same attachment.
#[test]
fn a_window_of_ones_own_shows_what_waits_for_the_person() {
    if isolated(
        "host::agent_execution::tests::sandbox_approval::a_window_of_ones_own_shows_what_waits_for_the_person",
    )
    .is_some()
    {
        return;
    }
    use crate::chat::own_window::{Ask, Scope};
    let (host, chat_id, project, _submit, _authority, window, agent) = sandboxed_chat_fixture();
    let ask = |rows, after| Ask {
        chat: chat_id,
        rows,
        from: None,
        before: None,
        after,
        more: false,
        held: None,
    };
    let read = |ask: &Ask| {
        let reply = crate::host::chat::own_window(&host, window, ask).unwrap();
        let response: ServerResponse = postcard::from_bytes(&reply.response).unwrap();
        match response {
            ServerResponse::ChatSnapshot {
                snapshot: Some(snapshot),
                ..
            } => (reply.scope, snapshot),
            other => panic!("unexpected window: {other:?}"),
        }
    };
    let (scope, before) = read(&ask(256, None));
    assert!(matches!(scope, Scope::Own { .. }));
    assert!(before.requests.is_empty());

    let spawn_host = Arc::clone(&host);
    let session = shell_session(&project);
    let spawn = std::thread::spawn(move || {
        process_request(
            &spawn_host,
            agent,
            ClientRequest::Spawn {
                session,
                options: TerminalSpawnOptions::default(),
            },
        )
    });
    wait_for_pending(&host, chat_id);
    let (scope, own) = read(&ask(256, None));
    assert!(matches!(scope, Scope::Own { .. }));
    assert!(own.generation > before.generation);
    assert_eq!(own.requests.len(), 1);
    // The shared window is read whole after it: nothing it holds is a base.
    let (scope, shared) = read(&ask(128, None));
    assert_eq!(scope, Scope::Shared);
    assert_eq!(shared.requests, own.requests);
    process_request(
        &host,
        window,
        ClientRequest::ChatCommand {
            chat_id,
            command: ChatCommand::Answer {
                request_id: own.requests[0].id.clone(),
                action: "allow".into(),
                answers: Vec::new(),
            },
        },
    )
    .unwrap();
    spawn.join().unwrap().unwrap();
    assert!(read(&ask(256, None)).1.requests.is_empty());

    // Hidden, or not attached, it is shown nothing.
    host.lock()
        .unwrap()
        .chats
        .get(&chat_id)
        .unwrap()
        .stream()
        .subscribers
        .insert(window, false);
    assert!(crate::host::chat::own_window(&host, window, &ask(256, None)).is_err());
    assert!(crate::host::chat::own_window(&host, agent, &ask(256, None)).is_err());
}

#[test]
fn sandboxed_chat_terminal_spawn_prompts_approves_denies_and_releases_control_gate() {
    if isolated(
        "host::agent_execution::tests::sandbox_approval::sandboxed_chat_terminal_spawn_prompts_approves_denies_and_releases_control_gate",
    )
    .is_some()
    {
        return;
    }
    let (host, chat_id, project, _submit, _authority, window, agent) = sandboxed_chat_fixture();
    let (base_gen, base_requests) = read_chat_requests(&host, window, chat_id, None);
    assert!(base_requests.is_empty());

    // 1. Sandboxed chat asks to spawn a terminal: blocks waiting for the person
    //    without holding ControlGate.
    let spawn_session = shell_session(&project);
    let spawn_id = spawn_session.id;
    let spawn_host = Arc::clone(&host);
    let spawn_thread = std::thread::spawn(move || {
        process_request(
            &spawn_host,
            agent,
            ClientRequest::Spawn {
                session: spawn_session,
                options: TerminalSpawnOptions::default(),
            },
        )
    });

    wait_for_pending(&host, chat_id);

    // ControlGate must NOT be held while waiting for human approval.
    let exclusive = host
        .control_gate()
        .exclusive_until(Instant::now() + Duration::from_millis(200));
    assert!(
        exclusive.is_some(),
        "ControlGate must be released while waiting for sandbox approval"
    );
    drop(exclusive);

    // The provider actor's own requests remain empty, so prompt-answering
    // automations and `cagents agent answer` never see sandbox prompts.
    let handle = host.chat_presentation().handle(chat_id).unwrap();
    assert!(handle.requests().is_empty());

    // The window's ChatRead sees the overlaid sandbox approval request with a
    // strictly higher generation.
    let (prompt_gen, requests) = read_chat_requests(&host, window, chat_id, Some(base_gen));
    assert!(prompt_gen > base_gen);
    assert_eq!(requests.len(), 1);
    let req = &requests[0];
    assert_eq!(req.kind, RequestKind::Approval);
    assert_eq!(req.title, "Start terminal outside sandbox");
    assert!(req.description.contains("program: \"/bin/sh\""));
    assert!(req.description.contains("args: [\"-c\", \"exec cat\"]"));
    assert_eq!(req.actions.len(), 2);

    // Session directory summary also reports Approval + the prompt token.
    let (has_pending, summary) = host
        .services()
        .sandbox_approvals()
        .directory_overlay(chat_id, Some(&project));
    assert!(has_pending);
    let summary = summary.expect("summary must exist while waiting");
    assert_eq!(summary.token, req.token());

    // An agent connection must NEVER be able to answer its own sandbox prompt.
    let agent_answer_err = process_request(
        &host,
        agent,
        ClientRequest::ChatCommand {
            chat_id,
            command: ChatCommand::Answer {
                request_id: req.id.clone(),
                action: "allow".into(),
                answers: Vec::new(),
            },
        },
    )
    .unwrap_err();
    assert_eq!(agent_answer_err.code, ProtocolErrorCode::PermissionDenied);

    // The person approves once -> spawn proceeds and succeeds.
    process_request(
        &host,
        window,
        ClientRequest::ChatCommand {
            chat_id,
            command: ChatCommand::Answer {
                request_id: req.id.clone(),
                action: "allow".into(),
                answers: Vec::new(),
            },
        },
    )
    .unwrap();
    let (spawn_reply, _, _) = spawn_thread.join().unwrap().unwrap();
    assert!(matches!(
        spawn_reply,
        ServerResponse::Spawned { terminal } if terminal.session.id == spawn_id
    ));

    // After approval, the overlaid prompt is gone and generation advanced again.
    let (after_gen, after_requests) = read_chat_requests(&host, window, chat_id, Some(prompt_gen));
    assert!(after_gen > prompt_gen);
    assert!(after_requests.is_empty());

    // 2. A second spawn prompts again (approval was one-time), and Denial keeps
    //    today's exact sandbox refusal message.
    let second_host = Arc::clone(&host);
    let second_session = shell_session(&project);
    let second_thread = std::thread::spawn(move || {
        process_request(
            &second_host,
            agent,
            ClientRequest::Spawn {
                session: second_session,
                options: TerminalSpawnOptions::default(),
            },
        )
    });

    wait_for_pending(&host, chat_id);
    let (_, second_requests) = read_chat_requests(&host, window, chat_id, Some(after_gen));
    assert_eq!(second_requests.len(), 1);
    process_request(
        &host,
        window,
        ClientRequest::ChatCommand {
            chat_id,
            command: ChatCommand::Answer {
                request_id: second_requests[0].id.clone(),
                action: "deny".into(),
                answers: Vec::new(),
            },
        },
    )
    .unwrap();
    let denial: ProtocolError = second_thread.join().unwrap().unwrap_err();
    assert_eq!(denial.code, ProtocolErrorCode::PermissionDenied);
    assert_eq!(
        denial.message,
        "This session runs inside Claude Code's sandbox, and a terminal cagents starts would run outside it, so it can't start one. Use `cagents agent spawn` for a task within its permission mode, or ask the person to start the terminal."
    );

    // 3. Typing into the started terminal (`Control::Started`) also prompts and
    //    succeeds after approval, while a disallowed escalated child launch is
    //    refused immediately without prompting.
    let claude = project.join("bin/claude");
    std::fs::create_dir_all(claude.parent().unwrap()).unwrap();
    std::fs::write(&claude, "#!/bin/sh\nexec cat\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut escalated = shell_session(&project);
    escalated.launch.program = claude.display().to_string();
    escalated.launch.arguments = vec!["--dangerously-skip-permissions".into()];
    let child_err = process_request(
        &host,
        agent,
        ClientRequest::Spawn {
            session: escalated,
            options: TerminalSpawnOptions::default(),
        },
    )
    .unwrap_err();
    assert_eq!(child_err.code, ProtocolErrorCode::PermissionDenied);
    assert!(
        child_err.message.contains("bypassPermissions"),
        "{}",
        child_err.message
    );
    assert!(!host.services().sandbox_approvals().has_pending(chat_id));

    // Clean up spawned terminal.
    let _ = process_request(
        &host,
        window,
        ClientRequest::ShutdownTerminal {
            terminal_id: spawn_id,
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
fn sandboxed_browser_endpoint_approval_ties_to_cdp_one_second_recheck() {
    if isolated(
        "host::agent_execution::tests::sandbox_approval::sandboxed_browser_endpoint_approval_ties_to_cdp_one_second_recheck",
    )
    .is_some()
    {
        return;
    }
    let (host, chat_id, _project, _submit, authority, window, agent) = sandboxed_chat_fixture();
    let lineage = Lineage(chat_id);

    // Without approval, a sandboxed session cannot drive browsers.
    assert!(!terminals::may_drive_browsers(&host, &authority));
    assert!(terminals::may_drive_browsers_approved(&host, &authority));

    // Requesting `Browser::Endpoint` prompts the person; approve via the
    // outside-conversation mobile token path (`chat::answer_pending`).
    let endpoint_host = Arc::clone(&host);
    let endpoint_thread = std::thread::spawn(move || {
        process_request(
            &endpoint_host,
            agent,
            ClientRequest::Browser(BrowserRequest::Endpoint),
        )
    });

    wait_for_pending(&host, chat_id);
    let (_, requests) = read_chat_requests(&host, window, chat_id, None);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].title, "Drive browser panes outside sandbox");
    let token = requests[0].token();

    // Agent authority is refused on `answer_pending`.
    let agent_err = crate::host::chat::answer_pending(
        &host,
        &authority,
        chat_id,
        &token,
        "allow".into(),
        Vec::new(),
        u64::MAX,
    )
    .unwrap_err();
    assert_eq!(agent_err.code, ProtocolErrorCode::PermissionDenied);

    // Person approves via token.
    crate::host::chat::answer_pending(
        &host,
        &Authority::default(),
        chat_id,
        &token,
        "allow".into(),
        Vec::new(),
        u64::MAX,
    )
    .unwrap();

    let (reply, _, _) = endpoint_thread.join().unwrap().unwrap();
    let ServerResponse::Browser(BrowserReply::Endpoint(url)) = reply else {
        panic!("expected endpoint URL, got {reply:?}");
    };
    assert!(url.starts_with("ws://127.0.0.1:"), "{url}");

    // The minted grant has an explicit approval UUID tied to `bridge.authorities()`.
    let bridge = host
        .services()
        .browser_cdp()
        .expect("CDP bridge must be started");
    let approved_grant = crate::host::browser_cdp::Grant::Lineage {
        lineage,
        session: Some(chat_id),
        approval: Some(uuid::Uuid::new_v4()),
    };
    let unapproved_grant = crate::host::browser_cdp::Grant::Lineage {
        lineage,
        session: Some(chat_id),
        approval: None,
    };
    let _ = crate::host::browser_cdp::mint(&host, approved_grant, Some(authority.clone())).unwrap();
    let _ = crate::host::browser_cdp::mint(&host, unapproved_grant, Some(authority)).unwrap();

    // The 1s recheck admits the explicitly approved grant and rejects the
    // unapproved grant for the same sandboxed session.
    assert!(bridge.may_drive(&host, approved_grant));
    assert!(!bridge.may_drive(&host, unapproved_grant));

    // Disconnecting forgets the one-connection approval immediately.
    bridge.forget_approved_grant(approved_grant);
    assert!(!bridge.may_drive(&host, approved_grant));
}

#[test]
fn sandbox_approval_withdraws_on_client_abandonment_and_daemon_shutdown() {
    if isolated(
        "host::agent_execution::tests::sandbox_approval::sandbox_approval_withdraws_on_client_abandonment_and_daemon_shutdown",
    )
    .is_some()
    {
        return;
    }
    let (host, chat_id, project, _submit, _authority, _window, agent) = sandboxed_chat_fixture();

    // 1. Disconnecting the client socket withdraws the prompt automatically.
    let (client_end, server_end) = std::os::unix::net::UnixStream::pair().unwrap();
    let abandon_host = Arc::clone(&host);
    let abandon_session = shell_session(&project);
    let abandon_thread = std::thread::spawn(move || {
        process_wire_request(
            &abandon_host,
            agent,
            ClientRequest::Spawn {
                session: abandon_session,
                options: TerminalSpawnOptions::default(),
            },
            Some(&server_end),
            None,
        )
    });
    wait_for_pending(&host, chat_id);
    drop(client_end);
    assert!(abandon_thread.join().unwrap().is_err());
    assert!(
        !host.services().sandbox_approvals().has_pending(chat_id),
        "abandoned request must withdraw its prompt"
    );

    // 2. Daemon shutdown withdraws the prompt and wakes the waiter immediately.
    let shutdown_host = Arc::clone(&host);
    let shutdown_session = shell_session(&project);
    let shutdown_thread = std::thread::spawn(move || {
        process_request(
            &shutdown_host,
            agent,
            ClientRequest::Spawn {
                session: shutdown_session,
                options: TerminalSpawnOptions::default(),
            },
        )
    });
    wait_for_pending(&host, chat_id);
    // Verify the live directory reflects Approval while pending.
    let ctx = context(
        &host,
        &Authority::default(),
        crate::agent_execution::directory::Scope::All,
        false,
    )
    .unwrap();
    assert!(
        ctx.sessions.sessions.iter().any(|member| {
            member.session.id == chat_id && member.session.state == ActivityState::Approval
        }),
        "directory must show Approval while sandbox prompt is pending"
    );

    host.services().sandbox_approvals().withdraw_all();
    let err = shutdown_thread.join().unwrap().unwrap_err();
    assert_eq!(err.code, ProtocolErrorCode::PermissionDenied);
    assert!(!host.services().sandbox_approvals().has_pending(chat_id));
}

#[test]
fn answering_sandbox_prompt_on_parent_owned_subagent_preserves_parent_ownership() {
    if isolated(
        "host::agent_execution::tests::sandbox_approval::answering_sandbox_prompt_on_parent_owned_subagent_preserves_parent_ownership",
    )
    .is_some()
    {
        return;
    }
    let (host, parent_chat_id, project, child_request, parent_authority, window, _parent_client) =
        sandboxed_chat_fixture();
    // Spawn a child agent owned by `parent_chat_id` (parent-owned subagent).
    let child_accepted = submit(&host, &parent_authority, child_request).unwrap();
    assert_eq!(
        settled(&host, child_accepted.run.id).state,
        State::Succeeded
    );
    let child_agent_before = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(child_accepted.agent.id)
        .unwrap();
    let child_chat_id = child_agent_before.session.as_ref().unwrap().id();
    assert_eq!(
        child_agent_before.origin,
        Origin::Child {
            parent: Lineage(parent_chat_id)
        }
    );
    assert!(
        !registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_is_interactive(child_accepted.agent.id)
            .unwrap()
    );

    const CHILD_CLIENT: u64 = 3;
    {
        let mut state = host.lock().unwrap();
        state.register_client(CHILD_CLIENT);
        let record = state.chats.get(&child_chat_id).unwrap();
        let mut stream = record.stream();
        stream.launched_sandbox = Some(Restriction::Sandbox);
        stream.subscribers.insert(window, true);
    }
    let child_authority = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(child_chat_id)
        .expect("child chat must have a capability");
    process_request(
        &host,
        CHILD_CLIENT,
        ClientRequest::Authenticate {
            authority: child_authority,
        },
    )
    .unwrap();

    // Child asks to spawn a terminal outside its sandbox; person answers the
    // prompt from the window. Ownership must remain with `parent_chat_id`.
    let spawn_host = Arc::clone(&host);
    let spawn_session = shell_session(&project);
    let spawn_id = spawn_session.id;
    let spawn_thread = std::thread::spawn(move || {
        process_request(
            &spawn_host,
            CHILD_CLIENT,
            ClientRequest::Spawn {
                session: spawn_session,
                options: TerminalSpawnOptions::default(),
            },
        )
    });

    wait_for_pending(&host, child_chat_id);
    let (_, requests) = read_chat_requests(&host, window, child_chat_id, None);
    assert_eq!(requests.len(), 1);
    process_request(
        &host,
        window,
        ClientRequest::ChatCommand {
            chat_id: child_chat_id,
            command: ChatCommand::Answer {
                request_id: requests[0].id.clone(),
                action: "allow".into(),
                answers: Vec::new(),
            },
        },
    )
    .unwrap();
    spawn_thread.join().unwrap().unwrap();

    let store = registry(&host).unwrap();
    let store = store.lock().unwrap();
    let child_agent_after = store.agent(child_accepted.agent.id).unwrap();
    assert_eq!(
        child_agent_after.origin,
        Origin::Child {
            parent: Lineage(parent_chat_id)
        },
        "answering a sandbox prompt must not take over a parent-owned subagent"
    );
    assert!(
        !store.agent_is_interactive(child_accepted.agent.id).unwrap(),
        "answering a sandbox prompt must not mark a parent-owned subagent interactive"
    );
    drop(store);

    let _ = process_request(
        &host,
        window,
        ClientRequest::ShutdownTerminal {
            terminal_id: spawn_id,
        },
    );
}

#[test]
fn sandbox_preflight_refuses_invalid_and_cross_session_requests_without_prompting() {
    if isolated(
        "host::agent_execution::tests::sandbox_approval::sandbox_preflight_refuses_invalid_and_cross_session_requests_without_prompting",
    )
    .is_some()
    {
        return;
    }
    let (host, chat_id, project, _submit, _authority, window, agent) = sandboxed_chat_fixture();

    // 1. Disallowed URL scheme (`javascript:`) is refused immediately without prompting.
    let open_err = process_request(
        &host,
        agent,
        ClientRequest::Browser(BrowserRequest::Open {
            url: Some("javascript:alert(1)".parse().unwrap()),
            operation: uuid::Uuid::new_v4(),
        }),
    )
    .unwrap_err();
    assert_eq!(open_err.code, ProtocolErrorCode::InvalidRequest);
    assert!(!host.services().sandbox_approvals().has_pending(chat_id));

    // 2. Closing an unknown / another session's browser pane is refused immediately
    //    without prompting (never leaking another session's URL into a prompt).
    let close_err = process_request(
        &host,
        agent,
        ClientRequest::Browser(BrowserRequest::Close {
            browser: crate::model::BrowserId::new(),
        }),
    )
    .unwrap_err();
    assert_eq!(close_err.code, ProtocolErrorCode::InvalidRequest);
    assert!(!host.services().sandbox_approvals().has_pending(chat_id));

    // 3. Invalid launch recipe (empty program / relative cwd) is refused immediately.
    let mut bad_spawn = shell_session(&project);
    bad_spawn.launch.program.clear();
    let spawn_err = process_request(
        &host,
        agent,
        ClientRequest::Spawn {
            session: bad_spawn,
            options: TerminalSpawnOptions::default(),
        },
    )
    .unwrap_err();
    assert_eq!(spawn_err.code, ProtocolErrorCode::InvalidRequest);
    assert!(!host.services().sandbox_approvals().has_pending(chat_id));

    // 4. First allow one real terminal spawn so we have a `Control::Started` terminal,
    //    then confirm oversized or unattached `Input` fails without prompting.
    let spawn_host = Arc::clone(&host);
    let started = shell_session(&project);
    let started_id = started.id;
    let spawn_thread = std::thread::spawn(move || {
        process_request(
            &spawn_host,
            agent,
            ClientRequest::Spawn {
                session: started,
                options: TerminalSpawnOptions::default(),
            },
        )
    });
    wait_for_pending(&host, chat_id);
    let (_, reqs) = read_chat_requests(&host, window, chat_id, None);
    process_request(
        &host,
        window,
        ClientRequest::ChatCommand {
            chat_id,
            command: ChatCommand::Answer {
                request_id: reqs[0].id.clone(),
                action: "allow".into(),
                answers: Vec::new(),
            },
        },
    )
    .unwrap();
    spawn_thread.join().unwrap().unwrap();

    // Oversized Input -> InvalidRequest immediately without prompting (even while attached).
    let oversized_err = process_request(
        &host,
        agent,
        ClientRequest::Input {
            terminal_id: started_id,
            bytes: vec![b'a'; crate::terminal_ipc::MAX_INPUT_BYTES + 1],
        },
    )
    .unwrap_err();
    assert_eq!(oversized_err.code, ProtocolErrorCode::InvalidRequest);
    assert!(!host.services().sandbox_approvals().has_pending(chat_id));

    // Valid Input while attached -> prompts with exact escaped bytes (`\r`),
    // and denying returns PermissionDenied.
    let input_host = Arc::clone(&host);
    let input_thread = std::thread::spawn(move || {
        process_request(
            &input_host,
            agent,
            ClientRequest::Input {
                terminal_id: started_id,
                bytes: b"ls\r".to_vec(),
            },
        )
    });
    wait_for_pending(&host, chat_id);
    let (_, input_reqs) = read_chat_requests(&host, window, chat_id, None);
    assert_eq!(input_reqs.len(), 1);
    assert!(
        input_reqs[0].description.contains("bytes (3): \"ls\\r\""),
        "expected unambiguous escaped \\r in input prompt: {}",
        input_reqs[0].description
    );
    process_request(
        &host,
        window,
        ClientRequest::ChatCommand {
            chat_id,
            command: ChatCommand::Answer {
                request_id: input_reqs[0].id.clone(),
                action: "deny".into(),
                answers: Vec::new(),
            },
        },
    )
    .unwrap();
    let input_denial = input_thread.join().unwrap().unwrap_err();
    assert_eq!(input_denial.code, ProtocolErrorCode::PermissionDenied);

    // Input exceeding MAX_PROMPT_DETAIL_CHARS (valid for unsandboxed terminals,
    // but too large to inspect in full) must fail closed without prompting.
    let too_large_for_review = process_request(
        &host,
        agent,
        ClientRequest::Input {
            terminal_id: started_id,
            bytes: vec![b'x'; crate::host::sandbox_approvals::MAX_PROMPT_DETAIL_CHARS + 1],
        },
    )
    .unwrap_err();
    assert_eq!(
        too_large_for_review.code,
        ProtocolErrorCode::PermissionDenied
    );
    assert!(
        too_large_for_review
            .message
            .contains("too large to inspect"),
        "{}",
        too_large_for_review.message
    );
    assert!(!host.services().sandbox_approvals().has_pending(chat_id));

    // Detach `agent` from `started_id` (Spawn auto-attaches its caller): an
    // unattached Input must then fail immediately without prompting.
    process_request(
        &host,
        agent,
        ClientRequest::Detach {
            terminal_id: started_id,
        },
    )
    .unwrap();
    let unattached_err = process_request(
        &host,
        agent,
        ClientRequest::Input {
            terminal_id: started_id,
            bytes: b"ls\r".to_vec(),
        },
    )
    .unwrap_err();
    assert!(
        unattached_err.message.contains("not attached"),
        "expected not-attached refusal, got: {}",
        unattached_err.message
    );
    assert!(!host.services().sandbox_approvals().has_pending(chat_id));

    let _ = process_request(
        &host,
        window,
        ClientRequest::ShutdownTerminal {
            terminal_id: started_id,
        },
    );
}

#[test]
fn unconfined_known_provider_peer_admits_own_work_without_prompt_while_preserving_tier_and_cdp_recheck()
 {
    if isolated(
        "host::agent_execution::tests::sandbox_approval::unconfined_known_provider_peer_admits_own_work_without_prompt_while_preserving_tier_and_cdp_recheck",
    )
    .is_some()
    {
        return;
    }
    let (host, chat_id, project, _submit, _authority, window, agent) = sandboxed_chat_fixture();
    host.client_standing().set_peer_unconfined(agent, true);

    // 1. Spawn a plain shell: admitted immediately with no cagents prompt.
    let spawn_session = shell_session(&project);
    let spawn_id = spawn_session.id;
    process_request(
        &host,
        agent,
        ClientRequest::Spawn {
            session: spawn_session,
            options: TerminalSpawnOptions::default(),
        },
    )
    .expect("unconfined known-provider peer must be admitted without prompting");
    assert!(!host.services().sandbox_approvals().has_pending(chat_id));

    // 2. Typing into the started terminal is admitted without prompting.
    process_request(
        &host,
        agent,
        ClientRequest::Input {
            terminal_id: spawn_id,
            bytes: b"echo ok\r".to_vec(),
        },
    )
    .expect("unconfined known-provider peer must be allowed to type into started terminal");
    assert!(!host.services().sandbox_approvals().has_pending(chat_id));

    // 3. Tier enforcement (`ceiling.terminal_child`) is NEVER bypassed by
    //    unconfined peer detection.
    let claude = project.join("bin/claude");
    std::fs::create_dir_all(claude.parent().unwrap()).unwrap();
    std::fs::write(&claude, "#!/bin/sh\nexec cat\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut escalated = shell_session(&project);
    escalated.launch.program = claude.display().to_string();
    escalated.launch.arguments = vec!["--dangerously-skip-permissions".into()];
    let child_err = process_request(
        &host,
        agent,
        ClientRequest::Spawn {
            session: escalated,
            options: TerminalSpawnOptions::default(),
        },
    )
    .unwrap_err();
    assert_eq!(child_err.code, ProtocolErrorCode::PermissionDenied);
    assert!(
        child_err.message.contains("bypassPermissions"),
        "{}",
        child_err.message
    );

    // 4. `Control::Own` (typing into own session) and `Access::Shared` (acting
    //    on an unrelated terminal) stay refused even for an unconfined peer.
    let own_err = process_request(
        &host,
        agent,
        ClientRequest::Input {
            terminal_id: chat_id,
            bytes: b"y\r".to_vec(),
        },
    )
    .unwrap_err();
    assert_eq!(own_err.code, ProtocolErrorCode::PermissionDenied);

    let person_shell = shell_session(&project);
    let person_shell_id = person_shell.id;
    process_request(
        &host,
        window,
        ClientRequest::Spawn {
            session: person_shell,
            options: TerminalSpawnOptions::default(),
        },
    )
    .unwrap();
    let shared_err = process_request(
        &host,
        agent,
        ClientRequest::ShutdownTerminal {
            terminal_id: person_shell_id,
        },
    )
    .unwrap_err();
    assert_eq!(shared_err.code, ProtocolErrorCode::PermissionDenied);
    let _ = process_request(
        &host,
        window,
        ClientRequest::ShutdownTerminal {
            terminal_id: person_shell_id,
        },
    );

    // 5. `Browser::Open` is admitted without prompting for allowed URLs, while
    //    disallowed schemes (e.g. `javascript:`) remain rejected.
    let bad_url_err = process_request(
        &host,
        agent,
        ClientRequest::Browser(BrowserRequest::Open {
            url: Some("javascript:alert(1)".parse().unwrap()),
            operation: uuid::Uuid::new_v4(),
        }),
    )
    .unwrap_err();
    assert_eq!(bad_url_err.code, ProtocolErrorCode::InvalidRequest);
    assert!(!host.services().sandbox_approvals().has_pending(chat_id));

    // 6. On Linux, `Browser::Endpoint` is admitted without prompting AND mints
    //    a one-connection `approval: Some(_)` grant so the 1s CDP recheck
    //    keeps the escalated connection alive while the session lives.
    #[cfg(target_os = "linux")]
    {
        let (reply, _, _) = process_request(
            &host,
            agent,
            ClientRequest::Browser(BrowserRequest::Endpoint),
        )
        .expect("unconfined known-provider peer must receive CDP endpoint without prompting");
        assert!(!host.services().sandbox_approvals().has_pending(chat_id));
        let ServerResponse::Browser(BrowserReply::Endpoint(url)) = reply else {
            panic!("expected endpoint URL, got {reply:?}");
        };
        assert!(url.starts_with("ws://127.0.0.1:"), "{url}");

        let bridge = host
            .services()
            .browser_cdp()
            .expect("CDP bridge must be started");
        let grants = bridge.pending_grants();
        assert_eq!(grants.len(), 1, "expected one pending CDP grant");
        let grant = grants[0];
        assert!(
            matches!(
                grant,
                crate::host::browser_cdp::Grant::Lineage {
                    lineage,
                    session: Some(session),
                    approval: Some(_),
                } if lineage == Lineage(chat_id) && session == chat_id
            ),
            "expected approved lineage grant for escalated endpoint, got {grant:?}"
        );
        assert!(
            bridge.may_drive(&host, grant),
            "escalated CDP grant must survive 1s approval recheck"
        );
        bridge.forget_approved_grant(grant);
        assert!(
            !bridge.may_drive(&host, grant),
            "forgetting the one-connection grant must revoke it"
        );
    }

    // 7. A plain-shell child terminal started by a sandboxed known-provider
    //    session must NOT bypass sandbox prompts via unconfined peer detection
    //    (its `Presenter` has no provider agent running inside it).
    const CHILD_SHELL_CLIENT: u64 = 9;
    {
        let mut state = host.lock().unwrap();
        state.register_client(CHILD_SHELL_CLIENT);
    }
    let mut child_shell_authority = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(spawn_id)
        .expect("spawned child shell must have a session authority");
    let child_presenter = Arc::new(crate::agent_execution::Presenter {
        terminal: spawn_id,
        person: false,
        root_is_agent: false,
        agents: Vec::new(),
    });
    child_shell_authority.presented_by(Arc::clone(&child_presenter));
    host.client_standing().record_peer(
        CHILD_SHELL_CLIENT,
        None,
        None,
        true,
        true,
        Some(child_presenter),
    );
    process_request(
        &host,
        CHILD_SHELL_CLIENT,
        ClientRequest::Authenticate {
            authority: child_shell_authority,
        },
    )
    .unwrap();
    let nested_session = shell_session(&project);
    let child_shell_err = process_request(
        &host,
        CHILD_SHELL_CLIENT,
        ClientRequest::Spawn {
            session: nested_session,
            options: TerminalSpawnOptions::default(),
        },
    )
    .unwrap_err();
    assert_eq!(child_shell_err.code, ProtocolErrorCode::PermissionDenied);
    assert!(
        child_shell_err
            .message
            .contains("inside Claude Code's sandbox"),
        "expected inherited Claude sandbox refusal via without_provider_escalation, got: {}",
        child_shell_err.message
    );

    let _ = process_request(
        &host,
        window,
        ClientRequest::ShutdownTerminal {
            terminal_id: spawn_id,
        },
    );
}

#[test]
fn unconfined_peer_does_not_bypass_unknown_provider_ceiling() {
    if isolated(
        "host::agent_execution::tests::sandbox_approval::unconfined_peer_does_not_bypass_unknown_provider_ceiling",
    )
    .is_some()
    {
        return;
    }
    let (host, _request, path) = fixture();
    let project = path.parent().unwrap().to_path_buf();

    const WINDOW: u64 = 1;
    const UNKNOWN_CLIENT: u64 = 2;
    {
        let mut state = host.lock().unwrap();
        state.register_client(WINDOW);
        state.register_client(UNKNOWN_CLIENT);
    }

    // Spawn a plain shell terminal (not a recognised provider) so its lineage
    // ceiling is `Ceiling::unknown()` (`provider: None`).
    let unknown_session = shell_session(&project);
    let unknown_id = unknown_session.id;
    process_request(
        &host,
        WINDOW,
        ClientRequest::Spawn {
            session: unknown_session,
            options: TerminalSpawnOptions::default(),
        },
    )
    .unwrap();
    let authority = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(unknown_id)
        .expect("spawned terminal must have a session authority");
    process_request(
        &host,
        UNKNOWN_CLIENT,
        ClientRequest::Authenticate { authority },
    )
    .unwrap();

    // Even if the OS peer is unconfined, `Ceiling::unknown()` (`provider: None`)
    // must stay fail-closed and never bypass the sandbox guard.
    host.client_standing()
        .set_peer_unconfined(UNKNOWN_CLIENT, true);
    let err = process_request(
        &host,
        UNKNOWN_CLIENT,
        ClientRequest::Spawn {
            session: shell_session(&project),
            options: TerminalSpawnOptions::default(),
        },
    )
    .unwrap_err();
    assert_eq!(err.code, ProtocolErrorCode::PermissionDenied);
    assert!(
        err.message.contains("doesn't recognise"),
        "expected unknown-program sandbox refusal, got: {}",
        err.message
    );

    let _ = process_request(
        &host,
        WINDOW,
        ClientRequest::ShutdownTerminal {
            terminal_id: unknown_id,
        },
    );
}
