use super::*;
use crate::{
    chat::{Command, PromptMode},
    host::{
        agent_execution::tests::{fixture, isolated},
        client::process_request,
    },
    model::{LaunchRecipe, TerminalContinuity},
    terminal_ipc::{ServerResponse, TerminalSpawnOptions},
};
use std::{
    path::Path,
    time::{Duration, Instant},
};

const DETAIL: &str = "Upgrade restore retained original ownership: Codex server did not open its local socket within 15 seconds";

#[test]
fn command_requests_wait_for_startup_recovery() {
    use crate::commands::Request;

    for operation in [
        Request::List {
            after: None,
            limit: 10,
        },
        Request::ConfirmRun {
            id: crate::model::RunId::new(),
            approved: true,
        },
    ] {
        let request = ClientRequest::Command {
            authority: crate::agent_execution::Authority::default(),
            operation,
        };
        assert!(matches!(access(&request), Access::Held));
    }
}

fn claude(root: &Path, session_id: Option<String>) -> Session {
    Session {
        id: TerminalId::new(),
        proof: None,
        terminal: None,
        native_continuity: crate::chat::NativeContinuity::ReconnectOnly,
        owned_codex_listener: None,
        launch: crate::chat::Launch {
            provider: Provider::Claude,
            session_id,
            recipe: LaunchRecipe {
                program: root.join("bin/claude").to_str().unwrap().into(),
                arguments: Vec::new(),
                working_directory: root.join("project"),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            draft_model: None,
        },
    }
}

/// A Codex conversation the update checkpointed and the failed restore never
/// reached. Its provider and holder are outside this daemon's inventory.
fn unrestored_codex(
    root: &Path,
    proof: &crate::model::HostSessionProof,
) -> crate::upgrade::handoff::Chat {
    let launch = crate::chat::Launch {
        provider: Provider::Codex,
        session_id: Some("019a0000-0000-7000-8000-000000000001".into()),
        recipe: LaunchRecipe {
            program: root.join("bin/codex").to_str().unwrap().into(),
            arguments: Vec::new(),
            working_directory: root.join("project"),
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        draft_model: None,
    };
    crate::upgrade::handoff::Chat {
        source: Session {
            id: TerminalId::new(),
            proof: Some(proof.clone()),
            terminal: None,
            native_continuity: crate::chat::NativeContinuity::ReconnectOnly,
            owned_codex_listener: None,
            launch: launch.clone(),
        },
        previous_sources: Vec::new(),
        launch,
    }
}

#[test]
fn direct_resume_admits_only_an_independent_chat_during_startup_recovery() {
    let proof = crate::model::HostSessionProof {
        host_session_id: "direct-resume".into(),
        boot_id: "boot".into(),
        host_incarnation: "incarnation".into(),
    };
    let mut held = unrestored_codex(Path::new("/"), &proof).source;
    held.native_continuity = crate::chat::NativeContinuity::Durable {
        provider_version: "fixture".into(),
    };
    let mut independent = held.clone();
    independent.id = TerminalId::new();
    independent.launch.session_id = Some("019a0000-0000-7000-8000-000000000002".into());
    let mut state = HostState::new(proof);
    state.retain_startup_recovery(DETAIL.into());
    state.recovery_independence.insert(independent.id);
    let host = std::sync::Arc::new(crate::host::state::HostLock::new(state));
    let resume = |source| ClientRequest::ChatResumeDirect {
        source,
        execution_environment: Default::default(),
    };

    assert_eq!(
        admit(&host, &resume(held)).unwrap_err().code,
        ProtocolErrorCode::StartupRecoveryHeld
    );
    assert!(admit(&host, &resume(independent)).is_ok());
}

fn refused_by_hold(host: &SharedHost, client: u64, request: ClientRequest) {
    let description = format!("{request:?}");
    let refusal = process_request(host, client, request)
        .map(|_| ())
        .expect_err(&format!("the hold admitted {description}"));
    assert_eq!(
        refusal.code,
        ProtocolErrorCode::StartupRecoveryHeld,
        "{description}"
    );
    assert!(!refusal.retryable, "{description}");
    assert!(
        refusal
            .message
            .starts_with(crate::chat::STARTUP_RECOVERY_REFUSAL),
        "{description}: {refusal:?}"
    );
    assert!(refusal.message.ends_with(DETAIL), "{refusal:?}");
}

fn prompt(text: &str) -> Command {
    Command::Prompt {
        text: text.into(),
        attachments: Vec::new(),
        mode: PromptMode::Send,
    }
}

/// Sends once the provider has finished initializing, as a window's
/// composer waits to.
fn send(host: &SharedHost, client: crate::host::state::ClientId, chat_id: TerminalId, text: &str) {
    wait_for(
        "the conversation never accepted its prompt",
        || match process_request(
            host,
            client,
            ClientRequest::ChatCommand {
                chat_id,
                command: prompt(text),
            },
        ) {
            Ok((ServerResponse::Accepted, ..)) => true,
            Err(error) if error.message == "Claude is still initializing" => false,
            other => panic!("the prompt was not accepted: {other:?}"),
        },
    );
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// #3082: an update stopped partway through its restore when one Codex server
/// missed its socket deadline, and its daemon kept the originals it had
/// adopted. A fresh Claude conversation was refused before its provider
/// started. A new conversation on another provider touches none of those
/// originals, so it starts, sends, closes and reopens; requests that name a
/// retained original still meet the hold.
#[test]
fn a_fresh_conversation_sends_and_reopens_while_recovery_holds_retained_owners() {
    if isolated(
        "host::recovery_admission::tests::a_fresh_conversation_sends_and_reopens_while_recovery_holds_retained_owners",
    )
    .is_some()
    {
        return;
    }
    let (host, _, registry) = fixture();
    let root = registry.parent().unwrap().to_owned();
    let user = 1;
    host.lock().unwrap().register_client(user);
    let proof = host.lock().unwrap().proof().clone();

    // An original the restore adopted before it failed: a live terminal.
    let recipe = LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "exec sleep 1000".into()],
        working_directory: root.join("project"),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let original = TerminalSession {
        id: TerminalId::new(),
        launch: recipe.clone(),
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
        resume_hint: None,
        transcript_path: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
    };
    process_request(
        &host,
        user,
        ClientRequest::Spawn {
            session: original.clone(),
            options: TerminalSpawnOptions::default(),
        },
    )
    .unwrap();
    let codex = unrestored_codex(&root, &proof);
    {
        let mut state = host.lock().unwrap();
        state.retain_startup_checkpoint_for_test(crate::upgrade::handoff::Checkpoint::new(
            proof.clone(),
            Vec::new(),
            Vec::new(),
            vec![codex.clone()],
        ));
        state.retain_startup_recovery(DETAIL.into());
        assert!(state.recovery_owns_work());
    }

    // Status and the reads a window and a Close make are answered.
    assert!(matches!(
        process_request(&host, user, ClientRequest::BuildInfo)
            .unwrap()
            .0,
        ServerResponse::BuildInfo { .. }
    ));
    assert!(matches!(
        process_request(
            &host,
            user,
            ClientRequest::ReadWorkspaceMetadata {
                query: crate::workspace_model::metadata::Query::Agents,
            },
        )
        .unwrap()
        .0,
        ServerResponse::WorkspaceMetadata(_)
    ));

    // What names a retained original keeps the hold's refusal.
    refused_by_hold(
        &host,
        user,
        ClientRequest::Input {
            terminal_id: original.id,
            bytes: b"echo".to_vec(),
        },
    );
    refused_by_hold(
        &host,
        user,
        ClientRequest::ChatStart {
            session: codex.source.clone(),
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    );
    refused_by_hold(
        &host,
        user,
        ClientRequest::ChatAttach {
            session: codex.source.clone(),
        },
    );
    // Nor is a terminal that resumes the original's provider conversation,
    // or one the provider picks for it, under a new allocation.
    let codex_terminal = |arguments: &[&str]| {
        let recipe = LaunchRecipe {
            program: root.join("bin/codex").to_str().unwrap().into(),
            arguments: arguments
                .iter()
                .map(|argument| (*argument).into())
                .collect(),
            working_directory: root.join("project"),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        TerminalSession {
            id: TerminalId::new(),
            launch: recipe.clone(),
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
            resume_hint: None,
            transcript_path: None,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
        }
    };
    let held_thread = codex.launch.session_id.clone().unwrap();
    for arguments in [
        vec!["resume", held_thread.as_str()],
        vec!["exec", "resume", held_thread.as_str()],
        vec!["resume", "--last"],
    ] {
        refused_by_hold(
            &host,
            user,
            ClientRequest::Spawn {
                session: codex_terminal(&arguments),
                options: TerminalSpawnOptions::default(),
            },
        );
    }
    // A terminal that opens no saved conversation starts beside them.
    let mut shell = original.clone();
    shell.id = TerminalId::new();
    assert!(matches!(
        process_request(
            &host,
            user,
            ClientRequest::Spawn {
                session: shell.clone(),
                options: TerminalSpawnOptions::default(),
            },
        )
        .unwrap()
        .0,
        ServerResponse::Spawned { .. }
    ));
    // An unstarted draft reusing the checkpointed allocation is no fresh start.
    let mut reused = claude(&root, None);
    reused.id = codex.source.id;
    refused_by_hold(
        &host,
        user,
        ClientRequest::ChatStart {
            session: reused,
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    );
    // Nor is a resume of a provider conversation nothing started during the hold.
    refused_by_hold(
        &host,
        user,
        ClientRequest::ChatStart {
            session: claude(&root, Some("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb".into())),
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    );
    refused_by_hold(&host, user, ClientRequest::ChatCapacitySet { limit: 1 });

    // A fresh conversation on another provider starts and sends.
    let fresh = claude(&root, None);
    let started = process_request(
        &host,
        user,
        ClientRequest::ChatStart {
            session: fresh.clone(),
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap()
    .0;
    assert!(
        matches!(&started, ServerResponse::ChatAttached { session, .. } if session.id == fresh.id),
        "{started:?}"
    );
    send(&host, user, fresh.id, "first");
    let prompts = || std::fs::read_to_string(root.join("prompts")).unwrap_or_default();
    wait_for("the fresh conversation's prompt never arrived", || {
        prompts() == "prompt\n"
    });
    let conversation = {
        let mut conversation = None;
        wait_for(
            "the fresh conversation never confirmed its identity",
            || {
                conversation = host.lock().unwrap().chats[&fresh.id].handle().session_id();
                conversation.is_some()
            },
        );
        conversation.unwrap()
    };
    // The streaming provider fixture needs its saved history for a disk resume.
    let project: String = fresh
        .launch
        .recipe
        .working_directory
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let history = root.join("home/.claude/projects").join(project);
    std::fs::create_dir_all(&history).unwrap();
    std::fs::write(history.join(format!("{conversation}.jsonl")), b"").unwrap();
    assert!(matches!(
        process_request(
            &host,
            user,
            ClientRequest::ChatVisibility {
                chat_id: fresh.id,
                visible: true,
            },
        )
        .unwrap()
        .0,
        ServerResponse::Accepted
    ));
    process_request(
        &host,
        user,
        ClientRequest::ChatRead {
            chat_id: fresh.id,
            after_generation: None,
        },
    )
    .unwrap();

    // It closes, then reopens from its saved conversation.
    let handle = host.lock().unwrap().chats[&fresh.id].handle();
    process_request(&host, user, ClientRequest::ChatClose { chat_id: fresh.id }).unwrap();
    wait_for("Close did not retire the fresh provider", || {
        handle.is_completed()
    });
    let mut reopened = claude(&root, Some(conversation.clone()));
    reopened.proof = Some(proof.clone());
    let attached = process_request(
        &host,
        user,
        ClientRequest::ChatStart {
            session: reopened.clone(),
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap()
    .0;
    assert!(
        matches!(&attached, ServerResponse::ChatAttached { session, .. } if session.id == reopened.id),
        "{attached:?}"
    );
    wait_for(
        "the reopened provider did not resume its conversation",
        || {
            std::fs::read_to_string(root.join("claude-arguments")).is_ok_and(|arguments| {
                arguments
                    .lines()
                    .any(|argument| argument == format!("--resume={conversation}"))
            })
        },
    );
    send(&host, user, reopened.id, "second");
    wait_for("the reopened conversation's prompt never arrived", || {
        prompts() == "prompt\nprompt\n"
    });

    // None of this released the hold or touched the originals.
    {
        let state = host.lock().unwrap();
        assert_eq!(state.startup_recovery(), Some(DETAIL));
        assert!(!state.terminals[&original.id].handle.is_completed());
    }
    // The retained original's explicit Close stays available.
    let original_handle = host.lock().unwrap().terminals[&original.id].handle.clone();
    process_request(
        &host,
        user,
        ClientRequest::CloseTerminalChecked {
            terminal_id: original.id,
            allow_active: true,
        },
    )
    .unwrap();
    // Once it has ended, the conversation started beside it does not hold
    // the daemon open.
    wait_for("Close did not end the retained original", || {
        original_handle.is_completed()
    });
    let shell_handle = {
        let state = host.lock().unwrap();
        assert!(state.chats[&reopened.id].handle().owns_work());
        let shell = state.terminals[&shell.id].handle.clone();
        assert!(!shell.is_completed());
        // Neither does the terminal started beside it.
        assert!(!state.recovery_owns_work());
        shell
    };
    assert!(matches!(
        process_request(
            &host,
            user,
            ClientRequest::CloseTerminalChecked {
                terminal_id: shell.id,
                allow_active: true,
            },
        )
        .unwrap()
        .0,
        ServerResponse::TerminalCloseChecked {
            outcome: crate::terminal_ipc::TerminalCloseResult::Closed,
            ..
        }
    ));
    wait_for("Close did not end the independent terminal", || {
        shell_handle.is_completed()
    });
    // Its conversation returns to a terminal beside the hold as well.
    let ServerResponse::ChatTerminal {
        session: terminal, ..
    } = process_request(
        &host,
        user,
        ClientRequest::ChatReturnTerminal {
            chat_id: reopened.id,
        },
    )
    .unwrap()
    .0
    else {
        panic!("the independent conversation did not return to its terminal");
    };
    let terminal_handle = host.lock().unwrap().terminals[&terminal.id].handle.clone();
    assert_eq!(
        terminal_handle.close_checked(true),
        crate::terminal_ipc::TerminalCloseResult::Closed
    );
    wait_for("Close did not end the returned terminal", || {
        terminal_handle.is_completed()
    });
}

/// A terminal names the conversation it opens only through its provider's
/// own selectors, wherever they appear among its arguments.
#[test]
fn a_terminal_launch_names_the_conversation_its_provider_opens() {
    const ID: &str = "019a0000-0000-7000-8000-000000000001";
    let launch = |program: &str, arguments: &[&str]| LaunchRecipe {
        program: program.into(),
        arguments: arguments
            .iter()
            .map(|argument| (*argument).into())
            .collect(),
        working_directory: "/nonexistent".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let existing = |provider| Selection::Existing(provider, ID.into());
    let session_id = format!("--session-id={ID}");
    for (program, arguments, expected) in [
        (
            "/bin/sh",
            vec!["-c", "claude --resume x"],
            Selection::Nothing,
        ),
        ("/usr/bin/claude", vec![], Selection::Nothing),
        (
            "/usr/bin/claude",
            vec!["--resume", ID],
            existing(Provider::Claude),
        ),
        (
            "/usr/bin/claude",
            vec!["-r", ID],
            existing(Provider::Claude),
        ),
        (
            "/usr/bin/claude",
            vec![session_id.as_str()],
            Selection::New(Provider::Claude, ID.into()),
        ),
        ("/usr/bin/claude", vec!["--continue"], Selection::Unknown),
        (
            "/usr/bin/claude",
            vec!["--from-pr", "12"],
            Selection::Unknown,
        ),
        ("/usr/bin/claude", vec!["--resume"], Selection::Unknown),
        (
            "/usr/bin/claude",
            vec!["--resume", "a-name"],
            Selection::Unknown,
        ),
        (
            "/usr/bin/claude",
            vec!["--resume", ID, "--session-id", ID],
            Selection::Unknown,
        ),
        ("codex", vec!["-c", "model=\"o3\""], Selection::Nothing),
        ("codex", vec!["resume", ID], existing(Provider::Codex)),
        (
            "codex",
            vec!["exec", "resume", ID],
            existing(Provider::Codex),
        ),
        ("codex", vec!["resume", "--last"], Selection::Unknown),
        ("codex", vec!["exec", "--last"], Selection::Unknown),
        (
            "agy",
            vec!["--conversation", ID],
            existing(Provider::Antigravity),
        ),
        ("agy", vec!["-c"], Selection::Unknown),
        ("agy", vec!["--continue"], Selection::Unknown),
        // For Muse `-c` is configuration, not the latest conversation.
        ("muse", vec!["-c", "model=m"], Selection::Nothing),
        (
            "muse-upstream",
            vec!["resume", ID],
            existing(Provider::Muse),
        ),
        ("muse", vec!["resume", "--last"], Selection::Unknown),
        ("muse", vec!["resume"], Selection::Unknown),
    ] {
        assert_eq!(
            selection(&launch(program, &arguments)),
            expected,
            "{program} {arguments:?}"
        );
    }
}

/// Only an unstarted session with no terminal, retained provider or listener
/// is a fresh start; and the checkpoint names each source, earlier source and
/// paired terminal it carries.
#[test]
fn recovery_holds_every_identity_its_checkpoint_names() {
    let root = Path::new("/nonexistent");
    let proof = crate::model::HostSessionProof {
        host_session_id: "recovery-admission".into(),
        boot_id: "boot".into(),
        host_incarnation: "incarnation".into(),
    };
    let mut codex = unrestored_codex(root, &proof);
    let earlier = unrestored_codex(root, &proof);
    codex
        .previous_sources
        .push(crate::upgrade::handoff::ChatSource {
            source: earlier.source.clone(),
            launch: earlier.launch.clone(),
        });
    let checkpoint = crate::upgrade::handoff::Checkpoint::new(
        proof.clone(),
        Vec::new(),
        Vec::new(),
        vec![codex.clone()],
    );
    assert!(checkpoint_names(&checkpoint, codex.source.id));
    assert!(checkpoint_names(&checkpoint, earlier.source.id));
    assert!(!checkpoint_names(&checkpoint, TerminalId::new()));

    let mut state = HostState::new(proof);
    state.retain_startup_checkpoint_for_test(checkpoint);
    state.retain_startup_recovery(DETAIL.into());
    assert!(held_by_recovery(&state, codex.source.id));
    assert!(!held_by_recovery(&state, TerminalId::new()));
    assert!(conversation_held_by_recovery(
        &state,
        Provider::Codex,
        codex.launch.session_id.as_deref().unwrap()
    ));
    assert!(!conversation_held_by_recovery(
        &state,
        Provider::Claude,
        codex.launch.session_id.as_deref().unwrap()
    ));
}

#[test]
fn a_confirmed_project_close_waits_for_the_hold_like_any_project_close() {
    let repository = std::path::PathBuf::from("/fixture/project");
    for edit in [
        ModelEdit::CloseProject {
            repository: repository.clone(),
        },
        ModelEdit::CloseConfirmedProject {
            repository: repository.clone(),
            channels: Default::default(),
        },
    ] {
        assert!(
            matches!(model_access(&edit), Access::Everything),
            "{edit:?} removes the project's panes, retained originals' among them"
        );
    }
}

/// #8777: one terminal whose own restore failed refused every conversation
/// the update carried over. Held by itself, it refuses only what reaches it,
/// and never with the code a window answers by waiting for Ready.
#[test]
fn a_single_held_terminal_refuses_only_what_reaches_it() {
    if isolated(
        "host::recovery_admission::tests::a_single_held_terminal_refuses_only_what_reaches_it",
    )
    .is_some()
    {
        return;
    }
    const REASON: &str = "Terminal startup is unconfirmed: fixture";
    const HELD: &str = "019a0000-0000-7000-8000-00000000000a";
    const OTHER: &str = "019a0000-0000-7000-8000-00000000000b";
    let (host, _, registry) = fixture();
    let root = registry.parent().unwrap().to_owned();
    host.lock().unwrap().register_client(1);
    let terminal = |program: &str, arguments: &[&str]| {
        let recipe = LaunchRecipe {
            program: program.into(),
            arguments: arguments
                .iter()
                .map(|argument| (*argument).into())
                .collect(),
            working_directory: root.join("project"),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        TerminalSession {
            id: TerminalId::new(),
            launch: recipe.clone(),
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
            resume_hint: None,
            transcript_path: None,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
        }
    };
    let shell = terminal("/bin/sh", &["-c", "exec sleep 1000"]);
    let held = shell.id;
    let spawn = |session| ClientRequest::Spawn {
        session,
        options: TerminalSpawnOptions::default(),
    };
    process_request(&host, 1, spawn(shell)).unwrap();
    let claude_program = root.join("bin/claude").to_str().unwrap().to_owned();
    let resume = |id: &str| terminal(&claude_program, &["--resume", id]);
    {
        let mut state = host.lock().unwrap();
        // The program it runs is the fixture's; only what it names matters.
        state.terminals.get_mut(&held).unwrap().session.launch = resume(HELD).launch;
        state.hold_original(held, REASON.into());
    }
    assert_eq!(
        host.startup_state(),
        crate::terminal_ipc::StartupState::Ready,
        "the other restored conversations reopen"
    );

    let input = |terminal_id| ClientRequest::Input {
        terminal_id,
        bytes: b"typed".to_vec(),
    };
    let start = |id: Option<&str>| ClientRequest::ChatStart {
        session: claude(&root, id.map(str::to_owned)),
        source: None,
        terminate_source: false,
        execution_environment: Default::default(),
    };
    let handed_off = |id| {
        let mut session = claude(&root, None);
        session.id = id;
        session
    };
    let proof = host.lock().unwrap().proof().clone();
    for request in [
        input(held),
        ClientRequest::ChatAttach {
            session: handed_off(held),
        },
        // Moving it to a chat would drop its record with the hold unresolved.
        ClientRequest::ChatPreview {
            session: handed_off(held),
            source: proof.clone(),
        },
        ClientRequest::ChatStart {
            session: handed_off(held),
            source: Some(proof.clone()),
            terminate_source: true,
            execution_environment: Default::default(),
        },
        ClientRequest::ChatStartSelected {
            session: handed_off(held),
            source: proof.clone(),
            token: String::new(),
        },
        start(Some(HELD)),
        spawn(resume(HELD)),
        // The provider picks one, which could be the held terminal's.
        spawn(terminal(&claude_program, &["--continue"])),
        ClientRequest::Shutdown,
    ] {
        let refusal = admit(&host, &request).expect_err(&format!("admitted {request:?}"));
        assert_eq!(refusal.code, ProtocolErrorCode::TerminalUnavailable);
        assert!(!refusal.retryable);
        assert!(refusal.message.ends_with(REASON), "{refusal:?}");
        // It may have no pane, so the refusal carries the way to end the hold.
        assert!(
            refusal
                .message
                .contains(&format!("`cagents terminal close {held}`")),
            "{refusal:?}"
        );
    }
    for request in [
        input(TerminalId::new()),
        ClientRequest::ChatPreview {
            session: handed_off(TerminalId::new()),
            source: proof.clone(),
        },
        start(None),
        start(Some(OTHER)),
        spawn(resume(OTHER)),
        spawn(terminal("/bin/sh", &[])),
        ClientRequest::ChatCapacitySet { limit: 4 },
        ClientRequest::CloseTerminalChecked {
            terminal_id: held,
            allow_active: true,
        },
        ClientRequest::ShutdownTerminal { terminal_id: held },
    ] {
        admit(&host, &request).unwrap_or_else(|error| panic!("{request:?}: {error:?}"));
    }

    // A pending start or a retry names no launch the admission above can read,
    // so the reservation every start takes refuses a second writer.
    {
        let mut state = host.lock().unwrap();
        for second in [resume(HELD), terminal(&claude_program, &["--continue"])] {
            let refusal = state.reserve_spawn_of(&second).unwrap_err();
            assert!(refusal.message.ends_with(REASON), "{refusal:?}");
            assert!(!state.is_live(&second.id));
        }
        // A picker is how an update reopens an agent it can't resume exactly.
        let picker = agent_recovery::picker_recipe(&resume(HELD).launch).unwrap();
        let picker = TerminalSession {
            launch: picker,
            ..terminal(&claude_program, &[])
        };
        for beside in [resume(OTHER), picker] {
            state.reserve_spawn_of(&beside).unwrap();
            state.cancel_spawn(beside.id);
        }
        // An agent typed into a held shell counts, though its launch can't be
        // resumed exactly, and one that couldn't be identified could be any.
        let shell = terminal("/bin/sh", &[]).launch;
        let observed = terminal(&claude_program, &["--resume", HELD, "--fixture-option"]).launch;
        let observed = agent_recovery::observed_hint_from_launch(&observed).unwrap();
        assert!(agent_recovery::recipe_from_hint(&observed).is_none());
        let resumed = std::mem::replace(
            &mut state.terminals.get_mut(&held).unwrap().session.launch,
            shell,
        );
        let latest = terminal(&claude_program, &["--continue"]);
        for (hint, refused) in [
            (observed.as_str(), vec![resume(HELD), latest.clone()]),
            (r#"{"version":4}"#, vec![latest]),
        ] {
            state.terminals.get_mut(&held).unwrap().session.resume_hint = Some(hint.into());
            for second in refused {
                let refusal = state.reserve_spawn_of(&second).unwrap_err();
                assert!(refusal.message.ends_with(REASON), "{hint}: {refusal:?}");
            }
        }
        let session = &mut state.terminals.get_mut(&held).unwrap().session;
        session.launch = resumed;
        session.resume_hint = None;
    }
    // Resuming a stopped agent starts the conversation it last ran, which the
    // request names only by its agent, so the reservation refuses that too.
    let second = claude(&root, Some(HELD.into()));
    let refusal = crate::host::chat::process(
        &host,
        1,
        ClientRequest::ChatStart {
            session: second.clone(),
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .expect_err("a resume opened a second writer");
    assert!(refusal.message.ends_with(REASON), "{refusal:?}");
    {
        let state = host.lock().unwrap();
        assert!(!state.is_live(&second.id));
        admit_chat(&state, &claude(&root, Some(OTHER.into()))).unwrap();
    }
    let channel = crate::model::ChannelId::new();
    let pending = |session: TerminalSession| crate::workspace_model::views::Pane {
        id: crate::model::CardId::new(),
        title: "terminal".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: true,
        width_fraction: 0.5,
        scope: None,
        kind: crate::model::CardKind::Terminal(session),
    };
    let panes = vec![
        pending(resume(HELD)),
        pending(terminal(&claude_program, &["--continue"])),
    ];
    for edit in [
        ModelEdit::CreateChannel {
            id: channel,
            repository: root.join("project"),
            title: "fixture".into(),
            title_source: Default::default(),
            checkout: None,
        },
        ModelEdit::SeedView {
            scope: crate::workspace_model::views::Scope::Channel(channel),
            panes: panes.clone(),
            closed: Vec::new(),
        },
    ] {
        process_request(&host, 1, ClientRequest::EditWorkspaceModel { edit }).unwrap();
    }
    for pane in panes {
        let crate::model::CardKind::Terminal(session) = &pane.kind else {
            unreachable!()
        };
        let refusal = process_request(
            &host,
            1,
            ClientRequest::CompletePendingTerminal {
                pane: pane.id,
                terminal_id: session.id,
                options: TerminalSpawnOptions::default(),
            },
        )
        .expect_err("a saved pane opened a second writer");
        assert!(refusal.message.ends_with(REASON), "{refusal:?}");
        assert!(!host.lock().unwrap().is_live(&session.id));
    }

    // The request `cagents terminal close` makes, as the refusals tell people to.
    process_request(
        &host,
        1,
        ClientRequest::ShutdownTerminal { terminal_id: held },
    )
    .unwrap();
    assert!(
        !host.lifecycle().holds_originals(),
        "its Close ends the hold"
    );
    admit(&host, &ClientRequest::Shutdown).unwrap();

    // One whose outcome is known owes nothing once it exits by itself. One
    // whose outcome is unknown does, until its record leaves, as when it
    // closes with the chat it is paired with.
    for unknown in [false, true] {
        let exiting = terminal("/bin/sh", &["-c", "read line"]);
        let id = exiting.id;
        process_request(&host, 1, spawn(exiting)).unwrap();
        let handle = {
            let mut state = host.lock().unwrap();
            if unknown {
                state.await_startup_for_test(id);
            }
            state.hold_original(id, REASON.into());
            state.terminals[&id].handle.clone()
        };
        admit(&host, &input(id)).unwrap_err();
        handle.input(b"\n".to_vec()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !handle.is_completed() {
            assert!(Instant::now() < deadline, "the fixture shell never exited");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(admit(&host, &input(id)).is_err(), unknown);
        // A stop admitted while it still owes its Close would never finish.
        assert_eq!(host.lock().unwrap().startup_blocks_shutdown(), unknown);
        assert_eq!(admit(&host, &ClientRequest::Shutdown).is_err(), unknown);
        let mut state = host.lock().unwrap();
        state.retire_terminal(id).unwrap();
        assert!(state.original_hold(id).is_none());
        assert!(!state.startup_blocks_shutdown());
        drop(state);
        assert!(
            !host.lifecycle().holds_originals(),
            "its record takes the hold with it"
        );
    }
}

fn spawn_shell(root: &Path, id: TerminalId) -> ClientRequest {
    let recipe = LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "exec sleep 1000".into()],
        working_directory: root.join("project"),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    ClientRequest::Spawn {
        session: TerminalSession {
            id,
            launch: recipe.clone(),
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
            resume_hint: None,
            transcript_path: None,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
        },
        options: TerminalSpawnOptions::default(),
    }
}

/// Clients are answered while a start still takes sessions up, so what is back
/// must not be refused because of what isn't yet: that refusal is for good.
#[test]
fn a_terminal_that_is_back_takes_input_while_another_is_adopted() {
    if isolated(
        "host::recovery_admission::tests::a_terminal_that_is_back_takes_input_while_another_is_adopted",
    )
    .is_some()
    {
        return;
    }
    let (host, _, registry) = fixture();
    let root = registry.parent().unwrap().to_owned();
    host.lock().unwrap().register_client(1);
    let (back, adopted) = (TerminalId::new(), TerminalId::new());
    for id in [back, adopted] {
        process_request(&host, 1, spawn_shell(&root, id)).unwrap();
    }
    host.lock().unwrap().await_startup_for_test(adopted);
    assert_eq!(
        host.startup_state(),
        crate::terminal_ipc::StartupState::Restoring { awaiting: 1 }
    );
    let input = |terminal_id| ClientRequest::Input {
        terminal_id,
        bytes: b"typed".to_vec(),
    };
    admit(&host, &input(back)).unwrap();
    // The rest can ask again, since that ends by itself: what is for the one
    // that isn't back, and what concerns more than one.
    for request in [
        input(adopted),
        input(TerminalId::new()),
        ClientRequest::ChatCapacitySet { limit: 4 },
    ] {
        let refusal = admit(&host, &request).expect_err(&format!("admitted {request:?}"));
        assert_eq!(refusal, ask_again(), "{request:?}");
    }

    // A recovery that failed as a whole holds that one too.
    host.lock().unwrap().retain_startup_recovery(DETAIL.into());
    refused_by_hold(&host, 1, input(back));
}

/// The chat is stopped before its terminal starts, so refusing the terminal
/// because of another session would leave the conversation in neither.
#[test]
fn a_chat_that_is_back_becomes_a_terminal_while_another_is_adopted() {
    if isolated(
        "host::recovery_admission::tests::a_chat_that_is_back_becomes_a_terminal_while_another_is_adopted",
    )
    .is_some()
    {
        return;
    }
    let (host, _, registry) = fixture();
    let root = registry.parent().unwrap().to_owned();
    host.lock().unwrap().register_client(1);
    let chat = claude(&root, None);
    process_request(
        &host,
        1,
        ClientRequest::ChatStart {
            session: chat.clone(),
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap();
    send(&host, 1, chat.id, "first");
    let handle = host.lock().unwrap().chats[&chat.id].handle();
    wait_for("the conversation never confirmed its identity", || {
        handle.confirmed_session_id().is_some()
    });
    host.lock()
        .unwrap()
        .await_startup_for_test(TerminalId::new());
    let returned = process_request(
        &host,
        1,
        ClientRequest::ChatReturnTerminal { chat_id: chat.id },
    )
    .unwrap()
    .0;
    let ServerResponse::ChatTerminal {
        session: terminal, ..
    } = returned
    else {
        panic!("the chat did not return to a terminal: {returned:?}");
    };
    let terminal = host.lock().unwrap().terminals[&terminal.id].handle.clone();
    assert_eq!(
        terminal.close_checked(true),
        crate::terminal_ipc::TerminalCloseResult::Closed
    );
    wait_for("Close did not end the returned terminal", || {
        terminal.is_completed()
    });
}

fn held_agent(
    source: Session,
    title: Option<&str>,
    agent: Option<crate::model::AgentId>,
) -> HeldAgent {
    HeldAgent {
        agent,
        title: title.map(str::to_owned),
        reason: "the console did not start".into(),
        helper: crate::daemon::holder_registry::Process {
            pid: i32::MAX - 1,
            start: 1,
        },
        sources: vec![source],
        runs: None,
    }
}

/// The refusal names the agent as its pane does, and only ways on that work:
/// closing the pane of a held agent is refused.
#[test]
fn a_refusal_beside_a_held_agent_names_it_and_what_can_be_done() {
    let source = claude(Path::new("/"), None);
    let said = |title, agent| {
        refusal_beside_held(Hold::Agent(&held_agent(source.clone(), title, agent))).message
    };
    let agent = crate::model::AgentId::new();
    let named = said(Some("Fix sign-in"), Some(agent));
    assert!(
        named.starts_with(
            "The agent “Fix sign-in” may still be working, but its console could not reconnect."
        ),
        "{named}"
    );
    assert!(
        named.contains(&format!("run `cagents agent close {agent}`")),
        "{named}"
    );
    assert!(named.ends_with(": the console did not start"), "{named}");
    let unknown = said(None, None);
    assert!(
        unknown.starts_with("An agent may still be working, but its console could not reconnect."),
        "{unknown}"
    );
    assert!(unknown.contains("Press Try again on its pane"), "{unknown}");
    assert!(!unknown.contains("close"), "{unknown}");
}

/// An update that couldn't be verified pauses what it lost. A held agent was
/// not lost: its console is left out of what the daemon records, as it is of
/// what a client is listed, and Retry can start it another one.
#[test]
fn an_incomplete_update_neither_records_nor_pauses_a_held_agents_console() {
    if isolated(
        "host::recovery_admission::tests::an_incomplete_update_neither_records_nor_pauses_a_held_agents_console",
    )
    .is_some()
    {
        return;
    }
    let (host, _, registry) = fixture();
    let root = registry.parent().unwrap().to_owned();
    host.lock().unwrap().register_client(1);
    let spawn = |id| spawn_shell(&root, id);
    let (shell, console, unstarted, lost) = (
        TerminalId::new(),
        TerminalId::new(),
        TerminalId::new(),
        TerminalId::new(),
    );
    process_request(&host, 1, spawn(shell)).unwrap();
    process_request(&host, 1, spawn(console)).unwrap();
    {
        let mut state = host.lock().unwrap();
        for id in [console, unstarted] {
            let mut source = claude(&root, None);
            source.id = id;
            state.hold_agent(id, held_agent(source, None, None));
        }
        let recorded: Vec<_> = state
            .list_with_lineage(1)
            .into_iter()
            .map(|terminal| terminal.session.id)
            .collect();
        assert_eq!(recorded, [shell]);
        state.pause_update_terminals(&[unstarted, lost]);
        state.settle_native_adoption(unstarted);
    }
    process_request(&host, 1, spawn(unstarted)).unwrap();
    let refused = process_request(&host, 1, spawn(lost)).unwrap_err();
    assert!(
        refused
            .message
            .contains("paused after an incomplete update"),
        "{}",
        refused.message
    );
}
