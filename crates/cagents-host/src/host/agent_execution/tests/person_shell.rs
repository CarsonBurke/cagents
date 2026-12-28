//! A shell the person opened is theirs: what they type there acts as the
//! person, as in a terminal outside cagents. An agent CLI they start in it
//! acts as that agent, held to its own mode, and a terminal an agent starts
//! inherits that agent's standing rather than asking for everything.
use super::*;
use crate::{
    agent_execution::{PresentedAgent, Presenter, permission::Tier},
    host::client::process_request,
    model::{
        CardId, CardKind, ChannelId, LaunchRecipe, TerminalContinuity, TerminalId, TerminalSession,
    },
    terminal_ipc::TerminalSpawnOptions,
    workspace_model::{
        RenameTarget,
        views::{Pane, Scope},
    },
};
use std::sync::Arc;

const USER: u64 = 1;
const LEAD: u64 = 2;
/// The CLI the person ran in their shell.
const PERSON: u64 = 3;
/// An agent CLI running in the person's shell.
const GUEST: u64 = 4;

/// A program can run a cagents command before the terminal it was started in
/// is here. It waits for that instead of being told that its session ended.
#[test]
fn a_terminals_first_command_waits_for_its_terminal() {
    if isolated(
        "host::agent_execution::tests::person_shell::a_terminals_first_command_waits_for_its_terminal",
    )
    .is_some()
    {
        return;
    }
    let (host, _, path) = fixture();
    host.lock().unwrap().register_client(USER);
    let launch = LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".into(),
        arguments: vec![],
        working_directory: path.parent().unwrap().join("project"),
        environment: Default::default(),
    };
    let session = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: launch.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: None,
        },
    };
    let id = session.id;
    let (answer, answered) = std::sync::mpsc::channel();
    let asked = host.clone();
    crate::host::state::BEFORE_TERMINAL_IS_HERE.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            let authority = registry(&asked)
                .unwrap()
                .lock()
                .unwrap()
                .retained_agent_authority(id)
                .unwrap();
            let (looks, looking) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                looks.send(()).unwrap();
                answer.send(caller(&asked, &authority)).unwrap();
            });
            looking.recv().unwrap();
            // Time for it to look, which finds no terminal here.
            std::thread::sleep(std::time::Duration::from_millis(50));
        }));
    });
    process_request(
        &host,
        USER,
        ClientRequest::Spawn {
            session,
            options: TerminalSpawnOptions::default(),
        },
    )
    .unwrap();
    assert_eq!(answered.recv().unwrap().unwrap().1, Some(id));
}

/// Who runs a command in a terminal that is starting is known once that has
/// started. A chat's agent runs in none, so its commands don't wait for one.
#[cfg(target_os = "linux")]
#[test]
fn only_a_command_in_a_terminal_waits_for_the_terminals_that_are_starting() {
    use crate::host::state::LONGEST_START;
    use std::{
        os::unix::net::UnixListener,
        process::{Command, Stdio},
        time::{Duration, Instant},
    };

    if isolated(
        "host::agent_execution::tests::person_shell::only_a_command_in_a_terminal_waits_for_the_terminals_that_are_starting",
    )
    .is_some()
    {
        return;
    }
    let (host, _, path) = fixture();
    let directory = path.parent().unwrap();
    // A process of that name, whose child connects.
    let connected = |name: &str| {
        let program = directory.join(name);
        std::os::unix::fs::symlink("/usr/bin/python3", &program).unwrap();
        let socket = directory.join(format!("{name}.sock"));
        let listener = UnixListener::bind(&socket).unwrap();
        let hosting = Command::new(program)
            .args([
                "-c",
                "import os, socket, sys
if os.fork():
    os.wait()
else:
    peer = socket.socket(socket.AF_UNIX)
    peer.connect(sys.argv[1])
    peer.recv(1)",
            ])
            .arg(socket)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        (listener.accept().unwrap().0, hosting)
    };
    let observe = |host: &SharedHost, socket: &std::os::unix::net::UnixStream| {
        let peer = crate::daemon::peer_credentials(socket).unwrap();
        presenter::observe(host, socket, peer)
    };
    let id = TerminalId::new();
    let failed = host.presentation().starting(id);
    // It is tried again under the same ID before the first try is over.
    let starting = host.presentation().starting(id);
    drop(failed);

    let (socket, mut hosting) = connected("cagents-native");
    let asked = Instant::now();
    assert!(observe(&host, &socket).is_none());
    assert!(asked.elapsed() < LONGEST_START);
    drop(socket);
    hosting.wait().unwrap();

    let (socket, mut hosting) = connected("cagents-holder");
    std::thread::scope(|scope| {
        let observed = scope.spawn(|| {
            assert!(observe(&host, &socket).is_none());
            Instant::now()
        });
        // Time for it to look, which finds no terminal here.
        std::thread::sleep(Duration::from_millis(50));
        let started = Instant::now();
        drop(starting);
        assert!(observed.join().unwrap() >= started);
    });
    drop(socket);
    hosting.wait().unwrap();
}

#[test]
fn the_persons_shell_acts_for_them_and_an_agents_terminal_inherits_its_standing() {
    if isolated("host::agent_execution::tests::person_shell::the_persons_shell_acts_for_them_and_an_agents_terminal_inherits_its_standing").is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let project = root.join("project");
    let recipe = |program: String, arguments: Vec<&str>| LaunchRecipe {
        unset_environment: Default::default(),
        program,
        arguments: arguments.into_iter().map(Into::into).collect(),
        working_directory: project.clone(),
        environment: Default::default(),
    };
    let claude = |arguments| {
        recipe(
            root.join("bin/claude").to_string_lossy().into_owned(),
            arguments,
        )
    };
    let shell = || recipe("/bin/sh".into(), vec![]);
    let terminal = |launch: LaunchRecipe| TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: launch.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: None,
        },
    };
    for client in [USER, LEAD, PERSON, GUEST] {
        host.lock().unwrap().register_client(client);
    }
    let request_as = |client: u64, request: ClientRequest| {
        process_request(&host, client, request).map(|(response, _, _)| response)
    };
    let spawn_as = |client: u64, session: TerminalSession| match request_as(
        client,
        ClientRequest::Spawn {
            session,
            options: TerminalSpawnOptions::default(),
        },
    ) {
        Ok(ServerResponse::Spawned { terminal }) => terminal.session,
        other => panic!("unexpected spawn reply {other:?}"),
    };
    let authority = |session: TerminalId| {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .retained_agent_authority(session)
            .unwrap()
    };
    let presented = |session: TerminalId, presenter: Presenter| {
        let mut authority = authority(session);
        authority.presented_by(Arc::new(presenter));
        authority
    };
    let tier = |authority: &Authority| {
        caller_ceiling(&host, authority)
            .unwrap()
            .map(|ceiling| ceiling.tier())
    };

    // A shell the person opened, and a lead they started with nothing asking.
    let mine = spawn_as(USER, terminal(shell()));
    let lead = spawn_as(
        USER,
        terminal(claude(vec!["--dangerously-skip-permissions"])),
    );
    assert!(super::presenter::opened_by_person(
        &host,
        mine.id,
        &mine.launch
    ));
    assert!(!super::presenter::opened_by_person(
        &host,
        lead.id,
        &lead.launch
    ));

    // Nor is a terminal the person opened to run a command, which may be an
    // agent cagents doesn't recognise.
    let command = spawn_as(USER, terminal(recipe("/bin/sh".into(), vec!["-c", "cat"])));
    assert!(!super::presenter::opened_by_person(
        &host,
        command.id,
        &command.launch
    ));

    // The lead starts a shell of its own: that one isn't the person's.
    request_as(
        LEAD,
        ClientRequest::Authenticate {
            authority: authority(lead.id),
        },
    )
    .unwrap();
    let started = spawn_as(LEAD, terminal(shell()));
    assert!(!super::presenter::opened_by_person(
        &host,
        started.id,
        &started.launch
    ));

    // Without the kernel's word on who typed, a shell asks, as before.
    assert_eq!(tier(&authority(mine.id)), Some(Tier::Ask));
    assert_eq!(tier(&authority(started.id)), Some(Tier::Ask));

    // The person typing in their own shell is the person.
    let person = |terminal| Presenter {
        terminal,
        agents: vec![],
        root_is_agent: false,
        person: true,
    };
    assert_eq!(tier(&presented(mine.id, person(mine.id))), None);
    // Their word for another terminal counts for nothing.
    assert_eq!(
        tier(&presented(mine.id, person(started.id))),
        Some(Tier::Ask)
    );

    // An agent CLI they started there is held to its own mode, and nested
    // ones to the strictest among them.
    let under = |terminal, agents: Vec<LaunchRecipe>| Presenter {
        terminal,
        agents: agents.into_iter().map(PresentedAgent::launch).collect(),
        root_is_agent: false,
        person: false,
    };
    let plan = claude(vec!["--permission-mode", "plan"]);
    let bypass = claude(vec!["--dangerously-skip-permissions"]);
    let default = claude(vec!["--permission-mode", "default"]);
    assert_eq!(
        tier(&presented(mine.id, under(mine.id, vec![plan.clone()]))),
        Some(Tier::ReadOnly)
    );
    assert_eq!(
        tier(&presented(mine.id, under(mine.id, vec![bypass.clone()]))),
        Some(Tier::Full)
    );
    assert_eq!(
        tier(&presented(
            mine.id,
            under(mine.id, vec![bypass.clone(), plan.clone()])
        )),
        Some(Tier::ReadOnly)
    );

    // An Antigravity CLI under cagents' review policy asks, and may start its
    // own terminals unless its account's settings sandbox it.
    let agy_home = root.join("agy-person-home");
    let agy_settings = agy_home.join(".gemini/antigravity-cli/settings.json");
    std::fs::create_dir_all(agy_settings.parent().unwrap()).unwrap();
    let reviewed = LaunchRecipe {
        environment: [("HOME".into(), agy_home.to_string_lossy().into_owned())].into(),
        ..recipe(
            "agy".into(),
            vec![
                "--mode",
                "auto",
                "--settings",
                crate::agent::antigravity::TERMINAL_REVIEW_SETTINGS,
            ],
        )
    };
    let ceiling = |agents| {
        caller_ceiling(&host, &presented(mine.id, under(mine.id, agents)))
            .unwrap()
            .unwrap()
    };
    let unsandboxed = ceiling(vec![reviewed.clone()]);
    assert_eq!(unsandboxed.tier(), Tier::Ask);
    assert_eq!(unsandboxed.sandbox(), None);
    std::fs::write(&agy_settings, r#"{"enableTerminalSandbox": true}"#).unwrap();
    assert_eq!(
        ceiling(vec![reviewed]).sandbox().as_deref(),
        Some("inside Antigravity's sandbox")
    );

    // A shell the lead started stands where the lead does, and an agent CLI
    // run in it no higher than its own mode.
    assert_eq!(
        tier(&presented(started.id, under(started.id, vec![]))),
        Some(Tier::Full)
    );
    assert_eq!(
        tier(&presented(started.id, under(started.id, vec![bypass]))),
        Some(Tier::Full)
    );
    assert_eq!(
        tier(&presented(started.id, under(started.id, vec![default]))),
        Some(Tier::Ask)
    );
    assert_eq!(
        tier(&presented(started.id, under(started.id, vec![plan]))),
        Some(Tier::ReadOnly)
    );

    // No agent types into the person's shell, not even one running in it
    // with nothing asking: the shell would run what it typed as the person.
    request_as(
        GUEST,
        ClientRequest::Authenticate {
            authority: authority(mine.id),
        },
    )
    .unwrap();
    let typing = ClientRequest::Input {
        terminal_id: mine.id,
        bytes: b"cagents device link\n".to_vec(),
    };
    let error = super::terminals::admit(&host, GUEST, &typing).unwrap_err();
    assert!(
        error.message.contains("the person's own shell"),
        "{}",
        error.message
    );
    // A shell the lead started is the lead's to type in.
    super::terminals::admit(
        &host,
        LEAD,
        &ClientRequest::Input {
            terminal_id: started.id,
            bytes: b"ls\n".to_vec(),
        },
    )
    .unwrap();

    // The CLI the person runs in their shell proves its session without
    // binding its connection to it, and names that shell's pane as theirs.
    host.lock()
        .unwrap()
        .record_client_peer(PERSON, None, false, Some(Arc::new(person(mine.id))));
    request_as(
        PERSON,
        ClientRequest::Authenticate {
            authority: authority(mine.id),
        },
    )
    .unwrap();
    assert!(!host.client_standing().is_agent(PERSON));
    let channel = ChannelId::new();
    request_as(
        USER,
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::CreateChannel {
                id: channel,
                repository: project.clone(),
                title: "Home".into(),
                title_source: Default::default(),
                checkout: None,
            },
        },
    )
    .unwrap();
    let shown = Pane {
        id: CardId::new(),
        title: "pane".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        kind: CardKind::Terminal(mine.clone()),
        scope: None,
    };
    request_as(
        USER,
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::SeedView {
                scope: Scope::Channel(channel),
                panes: vec![shown.clone()],
                closed: vec![],
            },
        },
    )
    .unwrap();
    let Ok(ServerResponse::Renamed(renamed)) = request_as(
        PERSON,
        ClientRequest::Rename {
            target: RenameTarget::Pane(None),
            name: "Scratch".into(),
        },
    ) else {
        panic!("the person names the pane of the shell they type in");
    };
    assert!(!renamed.by_agent);
    let pane = renamed.pane.unwrap();
    assert_eq!(pane.id, shown.id);
    assert_eq!(pane.user_title.as_deref(), Some("Scratch"));
    assert_eq!(pane.agent_title, None);
}

/// The person runs `cagents agent spawn`, then `cagents agent send`, in a
/// shell they opened: the follow-up is their own words, not a message from
/// the shell, while an agent CLI running in that shell sends as its session.
#[test]
fn what_the_person_sends_from_their_shell_is_their_own() {
    if isolated("host::agent_execution::tests::person_shell::what_the_person_sends_from_their_shell_is_their_own").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let project = path.parent().unwrap().join("project");
    let shell = LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".into(),
        arguments: vec![],
        working_directory: project,
        environment: Default::default(),
    };
    host.lock().unwrap().register_client(USER);
    let mine = match process_request(
        &host,
        USER,
        ClientRequest::Spawn {
            session: TerminalSession {
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                id: TerminalId::new(),
                launch: shell.clone(),
                transcript_path: None,
                resume_hint: None,
                continuity: TerminalContinuity::RelaunchAvailable {
                    recipe: shell,
                    last_exit: None,
                },
            },
            options: TerminalSpawnOptions::default(),
        },
    ) {
        Ok((ServerResponse::Spawned { terminal }, _, _)) => terminal.session.id,
        other => panic!("unexpected spawn reply {other:?}"),
    };
    let presented = |person| {
        let mut authority = registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .retained_agent_authority(mine)
            .unwrap();
        authority.presented_by(Arc::new(Presenter {
            terminal: mine,
            agents: vec![],
            root_is_agent: false,
            person,
        }));
        authority
    };
    let person = presented(true);
    let started = submit(&host, &person, request.clone()).unwrap();
    assert_eq!(settled(&host, started.run.id).state, State::Succeeded);
    let send = |authority: &Authority, key: &str| {
        let accepted = submit(
            &host,
            authority,
            Submit {
                name: None,
                destination: Destination::Existing(started.agent.id),
                prompt: "Carry on".into(),
                idempotency_key: key.into(),
            },
        )
        .unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    };
    send(&person, "typed");
    send(&presented(false), "from-an-agent");
    let kept = |key: &str| {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .submitted_request(&started.agent.origin, key)
            .unwrap()
            .is_some()
    };
    assert!(kept("typed"), "the person's key is kept as they gave it");
    assert!(!kept(&crate::agent_execution::owner_run_key(mine, "typed")));
    assert!(
        kept(&crate::agent_execution::owner_run_key(
            mine,
            "from-an-agent"
        )),
        "an agent CLI in the shell sends as its session"
    );
    // So with a new agent's first task: the person's is theirs, and one an
    // agent CLI in the shell asks for is its session's.
    let task = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent_request(started.run.id)
        .unwrap();
    assert_eq!(task.idempotency_key, request.idempotency_key);
    let spawned = submit(
        &host,
        &presented(false),
        Submit {
            idempotency_key: "agent-spawn".into(),
            ..request
        },
    )
    .unwrap();
    assert_eq!(settled(&host, spawned.run.id).state, State::Succeeded);
    let task = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent_request(spawned.run.id)
        .unwrap();
    assert_eq!(
        task.idempotency_key,
        crate::agent_execution::owner_run_key(mine, "agent-spawn")
    );
}

/// The person runs `cagents message send` / `cagents reply` in a shell they
/// opened: the message comes from the person (not the shell's session),
/// replies go to the user's inbox, and reading/replying from that shell works
/// on the user's inbox — while an agent CLI in that shell still acts as its
/// session.
#[test]
fn what_the_person_messages_from_their_shell_is_from_the_person() {
    use crate::agent_execution::mailbox::{Inbox, Outgoing, To};
    if isolated("host::agent_execution::tests::person_shell::what_the_person_messages_from_their_shell_is_from_the_person").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let project = path.parent().unwrap().join("project");
    let shell = LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".into(),
        arguments: vec![],
        working_directory: project,
        environment: Default::default(),
    };
    host.lock().unwrap().register_client(USER);
    let mine = match process_request(
        &host,
        USER,
        ClientRequest::Spawn {
            session: TerminalSession {
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                id: TerminalId::new(),
                launch: shell.clone(),
                transcript_path: None,
                resume_hint: None,
                continuity: TerminalContinuity::RelaunchAvailable {
                    recipe: shell,
                    last_exit: None,
                },
            },
            options: TerminalSpawnOptions::default(),
        },
    ) {
        Ok((ServerResponse::Spawned { terminal }, _, _)) => terminal.session.id,
        other => panic!("unexpected spawn reply {other:?}"),
    };
    let presented = |person| {
        let mut authority = registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .retained_agent_authority(mine)
            .unwrap();
        authority.presented_by(Arc::new(Presenter {
            terminal: mine,
            agents: vec![],
            root_is_agent: false,
            person,
        }));
        authority
    };
    let person = presented(true);
    let agent_in_shell = presented(false);
    let started = submit(&host, &person, request).unwrap();
    assert_eq!(settled(&host, started.run.id).state, State::Succeeded);
    let recipient_session = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(started.agent.id)
        .expect("spawned agent is recorded")
        .session
        .as_ref()
        .expect("spawned agent has a session")
        .id();

    let from_person = mailbox::send(
        &host,
        &person,
        Outgoing {
            to: To::Session(started.agent.id.to_string()),
            body: "Check the build".into(),
            wait_ms: None,
        },
    )
    .expect("person sends from their shell");
    assert_eq!(
        from_person.message.from.lineage, None,
        "person's message must not carry the shell's lineage"
    );
    assert_eq!(
        from_person.message.from.session, None,
        "person's message must not carry the shell's session"
    );
    assert_eq!(
        from_person.message.from.title, None,
        "person's message must not be labelled with the shell's title"
    );

    let from_agent_cli = mailbox::send(
        &host,
        &agent_in_shell,
        Outgoing {
            to: To::Session(started.agent.id.to_string()),
            body: "Automated note".into(),
            wait_ms: None,
        },
    )
    .expect("agent CLI in the shell sends as its session");
    assert_eq!(from_agent_cli.message.from.session, Some(mine));
    assert_eq!(from_agent_cli.message.from.lineage, Some(Lineage(mine)));

    // The recipient replies to the person's message: it routes to the user's inbox.
    let recipient_authority = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(recipient_session)
        .unwrap();
    let reply = mailbox::send(
        &host,
        &recipient_authority,
        Outgoing {
            to: To::Sender(from_person.message.id.to_string()),
            body: "Build is green".into(),
            wait_ms: None,
        },
    )
    .expect("recipient replies to the person");
    assert_eq!(
        reply.message.to.lineage, None,
        "reply to the person goes to the user's inbox"
    );

    // The person sees the reply from their own shell and can answer it as the person.
    let person_inbox = mailbox::peek(
        &host,
        &person,
        Inbox {
            all: true,
            replies_to: None,
        },
    )
    .unwrap();
    assert!(
        person_inbox.iter().any(|msg| msg.id == reply.message.id),
        "person's shell reads the user's inbox: {person_inbox:?}"
    );
    let shell_inbox = mailbox::peek(
        &host,
        &agent_in_shell,
        Inbox {
            all: true,
            replies_to: None,
        },
    )
    .unwrap();
    assert!(
        !shell_inbox.iter().any(|msg| msg.id == reply.message.id),
        "agent CLI in the shell reads the shell's own inbox, not the user's"
    );

    let follow_up = mailbox::send(
        &host,
        &person,
        Outgoing {
            to: To::Sender(reply.message.id.to_string()),
            body: "Thanks".into(),
            wait_ms: None,
        },
    )
    .expect("person replies from their shell");
    assert_eq!(follow_up.message.from.lineage, None);
    assert_eq!(follow_up.message.from.session, None);
    assert_eq!(follow_up.message.from.title, None);
}

/// A terminal's settings-derived ceiling is snapshotted at launch, and each
/// request takes the stricter of that snapshot and the current settings file
/// (#7875).
#[test]
fn terminal_permission_ceiling_keeps_the_stricter_of_launch_snapshot_and_live_settings() {
    if isolated("host::agent_execution::tests::person_shell::terminal_permission_ceiling_keeps_the_stricter_of_launch_snapshot_and_live_settings").is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let project = root.join("project");
    let home = root.join("terminal-home");
    let agy_dir = home.join(".gemini/antigravity-cli");
    let claude_dir = root.join("terminal-claude");
    std::fs::create_dir_all(&agy_dir).unwrap();
    std::fs::create_dir_all(&claude_dir).unwrap();
    let agy_settings = agy_dir.join("settings.json");
    let claude_settings = claude_dir.join("settings.json");

    // Stub executable named `agy` that stays alive while open.
    let agy_bin = root.join("bin/agy");
    std::fs::write(&agy_bin, "#!/bin/sh\nexec cat\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&agy_bin).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&agy_bin, perms).unwrap();
    }

    host.lock().unwrap().register_client(USER);
    let spawn = |launch: LaunchRecipe| {
        let session = TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: launch.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: launch,
                last_exit: None,
            },
        };
        match process_request(
            &host,
            USER,
            ClientRequest::Spawn {
                session,
                options: TerminalSpawnOptions::default(),
            },
        ) {
            Ok((ServerResponse::Spawned { terminal }, _, _)) => terminal.session,
            other => panic!("unexpected spawn reply {other:?}"),
        }
    };
    let authority = |session: TerminalId| {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .retained_agent_authority(session)
            .unwrap()
    };
    let presented = |session: TerminalId, launch: LaunchRecipe| {
        let mut auth = authority(session);
        auth.presented_by(Arc::new(Presenter {
            terminal: session,
            agents: vec![PresentedAgent::launch(launch)],
            root_is_agent: true,
            person: false,
        }));
        auth
    };
    let presented_agents = |session: TerminalId, agents: Vec<LaunchRecipe>, root_is_agent: bool| {
        let mut auth = authority(session);
        auth.presented_by(Arc::new(Presenter {
            terminal: session,
            agents: agents.into_iter().map(PresentedAgent::launch).collect(),
            root_is_agent,
            person: false,
        }));
        auth
    };
    let ceiling = |auth: &Authority| caller_ceiling(&host, auth).unwrap().unwrap();

    // 1. Antigravity terminal launched under `deny` rules stays capped at Ask
    //    even after the rules are removed from settings.json.
    std::fs::write(&agy_settings, r#"{"permissions":{"deny":["command(rm)"]}}"#).unwrap();
    let agy_recipe = LaunchRecipe {
        program: agy_bin.to_string_lossy().into_owned(),
        arguments: vec!["--dangerously-skip-permissions".into()],
        working_directory: project.clone(),
        environment: [("HOME".into(), home.display().to_string())].into(),
        unset_environment: Default::default(),
    };
    let capped_agy = spawn(agy_recipe.clone());
    assert_eq!(ceiling(&authority(capped_agy.id)).tier(), Tier::Ask);

    std::fs::write(&agy_settings, r#"{}"#).unwrap();
    assert_eq!(
        ceiling(&authority(capped_agy.id)).tier(),
        Tier::Ask,
        "removing deny rules after launch must not raise an already-running terminal's ceiling"
    );
    assert_eq!(
        ceiling(&presented(capped_agy.id, agy_recipe.clone())).tier(),
        Tier::Ask,
        "presenter carrying the terminal's own launch must not bypass the launch snapshot"
    );
    assert!(!ceiling(&authority(capped_agy.id)).may_approve());

    // 2. Antigravity terminal launched without restrictions starts at Full and
    //    tightens to Ask if deny rules are added later.
    let unrestricted_agy = spawn(agy_recipe.clone());
    assert_eq!(ceiling(&authority(unrestricted_agy.id)).tier(), Tier::Full);
    std::fs::write(&agy_settings, r#"{"permissions":{"deny":["command(rm)"]}}"#).unwrap();
    assert_eq!(
        ceiling(&authority(unrestricted_agy.id)).tier(),
        Tier::Ask,
        "tightening settings after launch still tightens the ceiling"
    );

    // 3. Claude terminal whose mode comes from settings.json stays held to its
    //    launch snapshot when settings loosen, and tightens when settings tighten.
    std::fs::write(
        &claude_settings,
        r#"{"permissions":{"defaultMode":"dontAsk"}}"#,
    )
    .unwrap();
    let claude_recipe = LaunchRecipe {
        program: root.join("bin/claude").to_string_lossy().into_owned(),
        arguments: Vec::new(),
        working_directory: project,
        environment: [("CLAUDE_CONFIG_DIR".into(), claude_dir.display().to_string())].into(),
        unset_environment: ["CLAUDE_CODE_PERMISSION_MODE".into()].into(),
    };
    let strict_claude = spawn(claude_recipe.clone());
    assert_eq!(ceiling(&authority(strict_claude.id)).tier(), Tier::Ask);
    assert!(
        ceiling(&authority(strict_claude.id))
            .child(crate::agent::Provider::Claude, Some("default"))
            .is_err(),
        "dontAsk refuses default"
    );

    std::fs::write(
        &claude_settings,
        r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#,
    )
    .unwrap();
    assert_eq!(
        ceiling(&authority(strict_claude.id)).tier(),
        Tier::Ask,
        "loosening Claude defaultMode after launch must not raise an existing terminal"
    );
    assert!(
        ceiling(&authority(strict_claude.id))
            .child(crate::agent::Provider::Claude, Some("default"))
            .is_err(),
        "launch snapshot keeps dontAsk even after settings loosen"
    );

    let full_claude = spawn(claude_recipe.clone());
    assert_eq!(ceiling(&authority(full_claude.id)).tier(), Tier::Full);
    // A directly launched Claude terminal snapshotted at Full stays Full when
    // presented by its own root process, while a nested child flagless Claude
    // observed beneath it is still capped at Ask (#7870).
    assert_eq!(
        ceiling(&presented(full_claude.id, claude_recipe.clone())).tier(),
        Tier::Full
    );
    assert_eq!(
        ceiling(&presented_agents(
            full_claude.id,
            vec![claude_recipe.clone(), claude_recipe.clone()],
            true,
        ))
        .tier(),
        Tier::Ask
    );

    // 4. An observed flagless Claude running inside the person's shell cannot
    //    reach Full via settings.json defaultMode, whether spawned as a child
    //    or via `exec claude` replacing the shell (#7870).
    let shell_recipe = LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: Vec::new(),
        working_directory: claude_recipe.working_directory.clone(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let person_shell = spawn(shell_recipe);
    assert_eq!(
        ceiling(&presented_agents(
            person_shell.id,
            vec![claude_recipe.clone()],
            false,
        ))
        .tier(),
        Tier::Ask
    );
    assert_eq!(
        ceiling(&presented_agents(
            person_shell.id,
            vec![claude_recipe.clone()],
            true,
        ))
        .tier(),
        Tier::Ask
    );
    let mut explicit_bypass = claude_recipe.clone();
    explicit_bypass
        .arguments
        .push("--dangerously-skip-permissions".into());
    assert_eq!(
        ceiling(&presented_agents(
            person_shell.id,
            vec![explicit_bypass],
            false,
        ))
        .tier(),
        Tier::Full
    );

    std::fs::write(
        &claude_settings,
        r#"{"permissions":{"defaultMode":"plan"}}"#,
    )
    .unwrap();
    assert_eq!(
        ceiling(&authority(full_claude.id)).tier(),
        Tier::ReadOnly,
        "tightening Claude defaultMode after launch still tightens the ceiling"
    );
    assert_eq!(
        ceiling(&presented_agents(
            person_shell.id,
            vec![claude_recipe],
            false
        ))
        .tier(),
        Tier::ReadOnly,
        "observed flagless Claude still honors stricter settings-derived plan mode"
    );

    for id in [
        capped_agy.id,
        unrestricted_agy.id,
        strict_claude.id,
        full_claude.id,
        person_shell.id,
    ] {
        let _ = process_request(
            &host,
            USER,
            ClientRequest::ShutdownTerminal { terminal_id: id },
        );
    }
}

#[test]
fn claude_sandbox_enabled_refuses_terminals_and_browsers_even_after_settings_edit() {
    if isolated("host::agent_execution::tests::person_shell::claude_sandbox_enabled_refuses_terminals_and_browsers_even_after_settings_edit").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let project = root.join("project");
    let claude_dir = root.join("claude-sandbox-config");
    std::fs::create_dir_all(&claude_dir).unwrap();
    let claude_settings = claude_dir.join("settings.json");
    std::fs::write(&claude_settings, r#"{"sandbox":{"enabled":true}}"#).unwrap();

    host.lock().unwrap().register_client(USER);
    host.lock().unwrap().register_client(LEAD);
    host.lock().unwrap().register_client(GUEST);

    // The fake Claude writes beside `$HOME` and exits at once without one, so
    // give it an empty home of its own: the terminal must stay live for the
    // whole test, or its authority lapses and the refusals below race it.
    let claude_home = claude_dir.join("home");
    std::fs::create_dir_all(&claude_home).unwrap();

    let claude_recipe = LaunchRecipe {
        program: root.join("bin/claude").to_string_lossy().into_owned(),
        arguments: vec!["--dangerously-skip-permissions".into()],
        working_directory: project.clone(),
        environment: [
            ("CLAUDE_CONFIG_DIR".into(), claude_dir.display().to_string()),
            ("HOME".into(), claude_home.display().to_string()),
        ]
        .into(),
        unset_environment: ["CLAUDE_CODE_PERMISSION_MODE".into()].into(),
    };
    let sandboxed_terminal = match process_request(
        &host,
        USER,
        ClientRequest::Spawn {
            session: TerminalSession {
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                id: TerminalId::new(),
                launch: claude_recipe.clone(),
                transcript_path: None,
                resume_hint: None,
                continuity: TerminalContinuity::RelaunchAvailable {
                    recipe: claude_recipe.clone(),
                    last_exit: None,
                },
            },
            options: TerminalSpawnOptions::default(),
        },
    ) {
        Ok((ServerResponse::Spawned { terminal }, _, _)) => terminal.session,
        other => panic!("unexpected spawn reply {other:?}"),
    };
    let term_auth = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(sandboxed_terminal.id)
        .unwrap();
    let term_ceiling = caller_ceiling(&host, &term_auth).unwrap().unwrap();
    assert_eq!(
        term_ceiling.sandbox().as_deref(),
        Some("inside Claude Code's sandbox")
    );
    assert_eq!(term_ceiling.tier(), Tier::AutoEdit);
    assert!(!term_ceiling.may_approve());
    assert_eq!(term_ceiling.stated().mode, None);
    assert!(
        term_ceiling
            .child(crate::agent::Provider::Claude, Some("bypassPermissions"))
            .is_err()
    );
    assert!(
        term_ceiling
            .child(
                crate::agent::Provider::Codex,
                Some("never/danger-full-access")
            )
            .is_err()
    );
    assert!(!super::terminals::may_drive_browsers(&host, &term_auth));

    process_request(
        &host,
        LEAD,
        ClientRequest::Authenticate {
            authority: term_auth.clone(),
        },
    )
    .unwrap();
    let shell_recipe = LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: Vec::new(),
        working_directory: project.clone(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let spawn_shell_as = |client: u64| {
        process_request(
            &host,
            client,
            ClientRequest::Spawn {
                session: TerminalSession {
                    owned_codex_listener: None,
                    recovery_origin: None,
                    predecessor: None,
                    id: TerminalId::new(),
                    launch: shell_recipe.clone(),
                    transcript_path: None,
                    resume_hint: None,
                    continuity: TerminalContinuity::RelaunchAvailable {
                        recipe: shell_recipe.clone(),
                        last_exit: None,
                    },
                },
                options: TerminalSpawnOptions::default(),
            },
        )
    };
    let err = spawn_shell_as(LEAD).unwrap_err();
    assert!(
        err.message.contains("inside Claude Code's sandbox"),
        "expected sandbox refusal, got: {err:?}"
    );

    // Editing sandbox.enabled to false after launch must not unsandbox the
    // running Claude terminal or lift its delegation/peer cap (#8594).
    std::fs::write(&claude_settings, r#"{"sandbox":{"enabled":false}}"#).unwrap();
    let edited_term_ceiling = caller_ceiling(&host, &term_auth).unwrap().unwrap();
    assert_eq!(edited_term_ceiling.tier(), Tier::AutoEdit);
    assert!(!edited_term_ceiling.may_approve());
    assert_eq!(edited_term_ceiling.stated().mode, None);
    assert!(!super::terminals::may_drive_browsers(&host, &term_auth));
    let err = spawn_shell_as(LEAD).unwrap_err();
    assert!(
        err.message.contains("inside Claude Code's sandbox"),
        "post-launch settings edit must not lift terminal sandbox, got: {err:?}"
    );

    // Native Claude chat launched with project `.claude/settings.local.json`
    // enabling sandbox.enabled stays sandboxed even after the file is removed.
    std::fs::create_dir_all(project.join(".claude")).unwrap();
    let local_settings = project.join(".claude/settings.local.json");
    std::fs::write(&local_settings, r#"{"sandbox":{"enabled":true}}"#).unwrap();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let chat_agent = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap();
    let HostedSession::Chat(chat_session) = chat_agent.session.unwrap() else {
        panic!("expected native chat session");
    };
    let chat_auth = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(chat_session.id)
        .unwrap();
    assert!(host.chat_presentation().has_live_chat_source(&chat_session));
    assert_eq!(
        caller_ceiling(&host, &chat_auth)
            .unwrap()
            .unwrap()
            .sandbox()
            .as_deref(),
        Some("inside Claude Code's sandbox")
    );
    assert!(caller(&host, &chat_auth).is_ok());
    assert!(!super::terminals::may_drive_browsers(&host, &chat_auth));

    std::fs::remove_file(&local_settings).unwrap();
    let edited_chat_ceiling = caller_ceiling(&host, &chat_auth).unwrap().unwrap();
    assert_eq!(
        edited_chat_ceiling.sandbox().as_deref(),
        Some("inside Claude Code's sandbox"),
        "removing sandbox.enabled after launch must not unsandbox a running native Claude chat"
    );
    assert!(edited_chat_ceiling.tier() <= Tier::AutoEdit);
    assert!(!edited_chat_ceiling.may_approve());
    assert_eq!(edited_chat_ceiling.stated().mode, None);
    assert!(
        caller(&host, &chat_auth).is_ok(),
        "removing local settings must keep the native Claude chat live"
    );
    assert!(!super::terminals::may_drive_browsers(&host, &chat_auth));
    // Verify the live native chat is still held to its sandbox through the real
    // request handler after the local settings file is removed: it prompts the
    // person for sandbox approval instead of running `/bin/sh`, and denying the
    // prompt returns the sandbox refusal while the chat stays live.
    process_request(
        &host,
        USER,
        ClientRequest::ChatAttach {
            session: chat_session.clone(),
        },
    )
    .unwrap();
    process_request(
        &host,
        USER,
        ClientRequest::ChatVisibility {
            chat_id: chat_session.id,
            visible: true,
        },
    )
    .unwrap();
    process_request(
        &host,
        GUEST,
        ClientRequest::Authenticate {
            authority: chat_auth.clone(),
        },
    )
    .unwrap();
    let spawn_host = Arc::clone(&host);
    let spawn_recipe = shell_recipe.clone();
    let spawn_thread = std::thread::spawn(move || {
        process_request(
            &spawn_host,
            GUEST,
            ClientRequest::Spawn {
                session: TerminalSession {
                    owned_codex_listener: None,
                    recovery_origin: None,
                    predecessor: None,
                    id: TerminalId::new(),
                    launch: spawn_recipe.clone(),
                    transcript_path: None,
                    resume_hint: None,
                    continuity: TerminalContinuity::RelaunchAvailable {
                        recipe: spawn_recipe,
                        last_exit: None,
                    },
                },
                options: TerminalSpawnOptions::default(),
            },
        )
    });
    eventually(
        || {
            host.services()
                .sandbox_approvals()
                .has_pending(chat_session.id)
        },
        "sandboxed native chat terminal spawn never prompted for approval",
    );
    let requests = match process_request(
        &host,
        USER,
        ClientRequest::ChatRead {
            chat_id: chat_session.id,
            after_generation: None,
        },
    )
    .unwrap()
    .0
    {
        ServerResponse::ChatSnapshot {
            snapshot: Some(snapshot),
            ..
        } => snapshot.requests,
        other => panic!("unexpected chat snapshot reply {other:?}"),
    };
    assert_eq!(requests.len(), 1, "expected one pending sandbox approval");
    process_request(
        &host,
        USER,
        ClientRequest::ChatCommand {
            chat_id: chat_session.id,
            command: chat::Command::Answer {
                request_id: requests[0].id.clone(),
                action: chat::DENY.into(),
                answers: Vec::new(),
            },
        },
    )
    .unwrap();
    let err = spawn_thread.join().unwrap().unwrap_err();
    assert!(
        err.message.contains("inside Claude Code's sandbox"),
        "expected native chat terminal spawn refusal, got: {err:?}"
    );
    assert!(
        host.chat_presentation().has_live_chat_source(&chat_session),
        "native Claude chat should still be live after sandbox refusal"
    );

    // Observed Claude CLI running inside a person's shell with user
    // `sandbox.enabled: true` cannot escape by writing
    // `.claude/settings.local.json` `{"sandbox":{"enabled":false}}`.
    std::fs::write(&claude_settings, r#"{"sandbox":{"enabled":true}}"#).unwrap();
    std::fs::write(&local_settings, r#"{"sandbox":{"enabled":false}}"#).unwrap();
    let person_shell = match process_request(
        &host,
        USER,
        ClientRequest::Spawn {
            session: TerminalSession {
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                id: TerminalId::new(),
                launch: shell_recipe.clone(),
                transcript_path: None,
                resume_hint: None,
                continuity: TerminalContinuity::RelaunchAvailable {
                    recipe: shell_recipe.clone(),
                    last_exit: None,
                },
            },
            options: TerminalSpawnOptions::default(),
        },
    ) {
        Ok((ServerResponse::Spawned { terminal }, _, _)) => terminal.session,
        other => panic!("unexpected shell spawn reply {other:?}"),
    };
    let mut observed_auth = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(person_shell.id)
        .unwrap();
    observed_auth.presented_by(Arc::new(Presenter {
        terminal: person_shell.id,
        agents: vec![PresentedAgent::launch(claude_recipe)],
        root_is_agent: false,
        person: false,
    }));
    let observed_ceiling = caller_ceiling(&host, &observed_auth).unwrap().unwrap();
    assert_eq!(
        observed_ceiling.sandbox().as_deref(),
        Some("inside Claude Code's sandbox")
    );
    assert_eq!(observed_ceiling.tier(), Tier::AutoEdit);
    assert!(!observed_ceiling.may_approve());
    assert_eq!(observed_ceiling.stated().mode, None);
    assert!(!super::terminals::may_drive_browsers(&host, &observed_auth));

    for id in [sandboxed_terminal.id, person_shell.id] {
        let _ = process_request(
            &host,
            USER,
            ClientRequest::ShutdownTerminal { terminal_id: id },
        );
    }
    let _ = process(
        &host,
        Authority::default(),
        Operation::Close(accepted.agent.id),
    );
}

/// A process as Claude Code's in a terminal, so that what the kernel says of it
/// is real.
#[cfg(target_os = "linux")]
struct LiveClaude {
    config: std::path::PathBuf,
    transcript: std::path::PathBuf,
    process: (i32, u64),
}

#[cfg(target_os = "linux")]
impl LiveClaude {
    const CONVERSATION: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

    /// This test's own process, which has a conversation in `project`, and its
    /// account's directory in `config`.
    fn new(config: std::path::PathBuf, project: &std::path::Path) -> Self {
        let pid = std::process::id() as i32;
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let after_comm = stat.rsplit_once(") ").unwrap().1;
        let start: u64 = after_comm
            .split_whitespace()
            .nth(19)
            .unwrap()
            .parse()
            .unwrap();
        Self::of((pid, start), config, project)
    }

    /// The same of `process`, by its PID and when it started.
    fn of(process: (i32, u64), config: std::path::PathBuf, project: &std::path::Path) -> Self {
        let (pid, start) = process;
        // `sessions/<pid>.json` binds the process to the conversation.
        let sessions = config.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join(format!("{pid}.json")),
            serde_json::json!({
                "pid": pid,
                "procStart": start.to_string(),
                "sessionId": Self::CONVERSATION,
                "kind": "interactive",
                "parkedJobId": null,
            })
            .to_string(),
        )
        .unwrap();
        // Claude Code names a project's history by its canonical directory.
        let key: String = std::fs::canonicalize(project)
            .unwrap()
            .to_string_lossy()
            .encode_utf16()
            .map(|unit| {
                char::from_u32(u32::from(unit))
                    .filter(|ch| ch.is_ascii_alphanumeric())
                    .unwrap_or('-')
            })
            .collect();
        let history = config.join("projects").join(key);
        std::fs::create_dir_all(&history).unwrap();
        Self {
            config,
            transcript: history.join(format!("{}.jsonl", Self::CONVERSATION)),
            process,
        }
    }

    /// Somebody writes to it while it is in `mode`.
    fn is_written_to_in(&self, mode: &str) {
        let written = serde_json::json!({
            "type": "user",
            "uuid": uuid::Uuid::new_v4().to_string(),
            "sessionId": Self::CONVERSATION,
            "permissionMode": mode,
            "timestamp": jiff::Timestamp::now().to_string(),
            "message": {"role": "user", "content": "Go on"},
        });
        std::fs::write(&self.transcript, format!("{written}\n")).unwrap();
    }

    /// Somebody approves the plan it made.
    fn has_its_plan_approved(&self) {
        use std::io::Write as _;
        let said = |kind: &str, content: serde_json::Value| {
            serde_json::json!({
                "type": kind,
                "uuid": uuid::Uuid::new_v4().to_string(),
                "sessionId": Self::CONVERSATION,
                "timestamp": jiff::Timestamp::now().to_string(),
                "message": {"role": kind, "content": [content]},
            })
        };
        let asked = serde_json::json!({
            "type": "tool_use", "id": "plan", "name": "ExitPlanMode", "input": {},
        });
        let approved = serde_json::json!({
            "type": "tool_result", "tool_use_id": "plan", "content": "Approved",
        });
        let mut transcript = std::fs::OpenOptions::new()
            .append(true)
            .open(&self.transcript)
            .unwrap();
        for line in [said("assistant", asked), said("user", approved)] {
            writeln!(transcript, "{line}").unwrap();
        }
    }
}

/// #7856: Claude terminals follow live `permissionMode` changes from their
/// transcript (both direct Claude terminals and Claude CLIs started in a shell),
/// while an agent-started Claude terminal stays capped at its starter's ceiling
/// even if its transcript switches to `bypassPermissions`.
#[cfg(target_os = "linux")]
#[test]
fn claude_terminals_follow_live_transcript_mode_and_stay_within_starter_ceiling() {
    if isolated(
        "host::agent_execution::tests::person_shell::claude_terminals_follow_live_transcript_mode_and_stay_within_starter_ceiling",
    )
    .is_some()
    {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let project = root.join("project");
    let claude_bin = root.join("bin/claude");
    let live = LiveClaude::new(root.join("claude-live-config"), &project);
    let (pid, start) = live.process;
    let write_live_mode = |mode: &str| live.is_written_to_in(mode);

    for client in [USER, LEAD] {
        host.lock().unwrap().register_client(client);
    }
    let spawn_as = |client: u64, launch: LaunchRecipe| match process_request(
        &host,
        client,
        ClientRequest::Spawn {
            session: TerminalSession {
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                id: TerminalId::new(),
                launch: launch.clone(),
                transcript_path: None,
                resume_hint: None,
                continuity: TerminalContinuity::RelaunchAvailable {
                    recipe: launch,
                    last_exit: None,
                },
            },
            options: TerminalSpawnOptions::default(),
        },
    ) {
        Ok((ServerResponse::Spawned { terminal }, _, _)) => terminal.session,
        other => panic!("unexpected spawn reply {other:?}"),
    };
    let authority = |session: TerminalId| {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .retained_agent_authority(session)
            .unwrap()
    };

    let claude_default = LaunchRecipe {
        program: claude_bin.to_string_lossy().into_owned(),
        arguments: vec!["--permission-mode".into(), "default".into()],
        working_directory: project.clone(),
        environment: [(
            "CLAUDE_CONFIG_DIR".into(),
            live.config.to_string_lossy().into_owned(),
        )]
        .into(),
        unset_environment: Default::default(),
    };
    let shell_recipe = LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec![],
        working_directory: project.clone(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };

    // 1. Direct Claude terminal opened by the person in `default` mode.
    let direct = spawn_as(USER, claude_default.clone());
    let mut direct_auth = authority(direct.id);
    direct_auth.presented_by(Arc::new(Presenter {
        terminal: direct.id,
        agents: vec![PresentedAgent {
            launch: claude_default.clone(),
            process: Some((pid, start)),
        }],
        root_is_agent: true,
        person: false,
    }));
    // No transcript yet: stays at Ask.
    assert_eq!(
        caller_ceiling(&host, &direct_auth).unwrap().unwrap().tier(),
        Tier::Ask
    );
    // Person presses Shift+Tab -> bypassPermissions: live ceiling loosens to Full.
    write_live_mode("bypassPermissions");
    assert_eq!(
        caller_ceiling(&host, &direct_auth).unwrap().unwrap().tier(),
        Tier::Full
    );
    // Person presses Shift+Tab -> plan: live ceiling tightens to ReadOnly.
    write_live_mode("plan");
    assert_eq!(
        caller_ceiling(&host, &direct_auth).unwrap().unwrap().tier(),
        Tier::ReadOnly
    );

    // 2. Claude CLI started inside a shell the person opened also follows Shift+Tab.
    let shell = spawn_as(USER, shell_recipe);
    let mut shell_claude_auth = authority(shell.id);
    shell_claude_auth.presented_by(Arc::new(Presenter {
        terminal: shell.id,
        agents: vec![PresentedAgent {
            launch: claude_default.clone(),
            process: Some((pid, start)),
        }],
        root_is_agent: false,
        person: false,
    }));
    write_live_mode("bypassPermissions");
    assert_eq!(
        caller_ceiling(&host, &shell_claude_auth)
            .unwrap()
            .unwrap()
            .tier(),
        Tier::Full
    );

    // 3. A `default` agent spawns a child Claude terminal: even if the child's
    //    transcript switches to `bypassPermissions`, the starter's `Ask` ceiling
    //    caps the child at `Ask` so it cannot escalate above its starter.
    let starter = spawn_as(
        USER,
        LaunchRecipe {
            arguments: vec!["--permission-mode".into(), "default".into()],
            environment: Default::default(),
            ..claude_default.clone()
        },
    );
    process_request(
        &host,
        LEAD,
        ClientRequest::Authenticate {
            authority: authority(starter.id),
        },
    )
    .unwrap();
    let child_claude = spawn_as(LEAD, claude_default.clone());
    let mut child_auth = authority(child_claude.id);
    child_auth.presented_by(Arc::new(Presenter {
        terminal: child_claude.id,
        agents: vec![PresentedAgent {
            launch: claude_default,
            process: Some((pid, start)),
        }],
        root_is_agent: true,
        person: false,
    }));
    write_live_mode("bypassPermissions");
    assert_eq!(
        caller_ceiling(&host, &child_auth).unwrap().unwrap().tier(),
        Tier::Ask,
        "an agent-started Claude terminal must never exceed its starter's ceiling"
    );

    for id in [direct.id, shell.id, starter.id, child_claude.id] {
        let _ = process_request(
            &host,
            USER,
            ClientRequest::ShutdownTerminal { terminal_id: id },
        );
    }
}

/// The person typing in an interactive shell they opened lists and resumes
/// their own stopped chats as `Origin::User`, while an agent CLI inside that
/// same shell (or an unpresented / mismatched-terminal presenter) remains
/// bound to the shell's session origin and cannot list or resume user chats.
#[test]
fn the_person_lists_and_resumes_stopped_chats_from_their_shell_while_agents_are_refused() {
    use crate::agent_execution::{directory::Scope as Sessions, resume::Scope as ResumeScope};
    if isolated("host::agent_execution::tests::person_shell::the_person_lists_and_resumes_stopped_chats_from_their_shell_while_agents_are_refused").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let project = path.parent().unwrap().join("project");
    request.name = Some("reviewer".into());
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    resume::show_in_a_channel(&host, &path, &accepted);
    let before = resume::session_of(&host, accepted.agent.id);
    crate::host::finish_chat_shutdown(&host).unwrap();
    drop(host);

    // Restart the daemon on the same boot so the chat stays stopped.
    let mut state = HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("restarted-person-shell-resume"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new("restarted-person-shell-resume"),
    });
    state.install_model(Registry::at(&path).unwrap());
    let host = Arc::new(crate::host::state::HostLock::new(state));

    let shell = LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".into(),
        arguments: vec![],
        working_directory: project,
        environment: Default::default(),
    };
    host.lock().unwrap().register_client(USER);
    let mine = match process_request(
        &host,
        USER,
        ClientRequest::Spawn {
            session: TerminalSession {
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                id: TerminalId::new(),
                launch: shell.clone(),
                transcript_path: None,
                resume_hint: None,
                continuity: TerminalContinuity::RelaunchAvailable {
                    recipe: shell,
                    last_exit: None,
                },
            },
            options: TerminalSpawnOptions::default(),
        },
    ) {
        Ok((ServerResponse::Spawned { terminal }, _, _)) => terminal.session.id,
        other => panic!("unexpected spawn reply {other:?}"),
    };

    let unpresented = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(mine)
        .unwrap();
    let presented = |terminal, person| {
        let mut authority = unpresented.clone();
        authority.presented_by(Arc::new(Presenter {
            terminal,
            agents: vec![],
            root_is_agent: false,
            person,
        }));
        authority
    };
    let agent_in_shell = presented(mine, false);
    let wrong_terminal = presented(TerminalId::new(), true);
    let person = presented(mine, true);

    let list = |authority: &Authority| match process(
        &host,
        authority.clone(),
        Operation::Stopped(ResumeScope::Sessions(Sessions::All)),
    )
    .unwrap()
    {
        Reply::Stopped(found) => found.sessions,
        other => panic!("unexpected stopped reply {other:?}"),
    };

    // An agent CLI in the terminal, an unpresented token, and a presenter
    // naming another terminal see no stopped user chats and cannot resume them.
    for denied in [&agent_in_shell, &unpresented, &wrong_terminal] {
        assert!(
            list(denied).is_empty(),
            "non-person caller must not list user-owned stopped chats"
        );
        for handle in [before.id.to_string(), "reviewer".to_owned()] {
            let error = process(&host, denied.clone(), Operation::Resume(handle)).unwrap_err();
            assert!(error.contains("is not yours to resume"), "{error}");
        }
    }

    // The verified person in their shell sees the stopped chat and can resume it by name.
    let found = list(&person);
    assert_eq!(
        found.iter().map(|stopped| stopped.id).collect::<Vec<_>>(),
        [before.id],
        "{found:?}"
    );
    let Reply::Resumed(resumed) =
        process(&host, person, Operation::Resume("REVIEWER".into())).unwrap()
    else {
        panic!("expected person in shell to resume stopped chat");
    };
    assert_eq!(resumed.stopped, before.id);
    assert_eq!(resumed.session, before.id);
    assert!(!resumed.already_running);
    assert_eq!(resumed.agent, Some(accepted.agent.id));

    let _ = process_request(
        &host,
        USER,
        ClientRequest::ShutdownTerminal { terminal_id: mine },
    );
    crate::host::finish_chat_shutdown(&host).unwrap();
}

/// Somebody can choose a mode in Claude Code's terminal that allows less than it
/// was started with, and then goes on in a chat.
#[cfg(target_os = "linux")]
#[test]
fn a_chat_goes_on_in_the_narrower_mode_somebody_chose_in_its_terminal() {
    use crate::{
        agent::Provider, host::agent_execution::continuation::narrowed_in_terminal,
        model::agent_recovery::AgentProcess,
    };

    let directory = tempfile::tempdir().unwrap();
    let project = directory.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let live = LiveClaude::new(directory.path().join("account"), &project);
    let narrowed = |arguments: &[&str]| {
        let recipe = LaunchRecipe {
            program: "claude".into(),
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: project.clone(),
            environment: [
                ("HOME", directory.path()),
                ("CLAUDE_CONFIG_DIR", live.config.as_path()),
            ]
            .map(|(name, path)| (name.into(), path.to_string_lossy().into_owned()))
            .into(),
            unset_environment: Default::default(),
        };
        let process = AgentProcess {
            pid: live.process.0,
            start: live.process.1,
            provider: Provider::Claude,
            launch: recipe.clone(),
            recovery: recipe.clone(),
        };
        let launch = crate::chat::Launch {
            provider: Provider::Claude,
            session_id: Some(LiveClaude::CONVERSATION.into()),
            recipe,
            draft_model: None,
        };
        narrowed_in_terminal(&process, &launch)
    };
    let bypassing = || narrowed(&["--dangerously-skip-permissions"]);
    let planning = || narrowed(&["--permission-mode", "plan"]);
    // Its account's own settings say which mode that is.
    let unnamed = || narrowed(&[]);
    let settings = live.config.join("settings.json");
    let account_starts_in = |mode: &str| {
        let chosen = serde_json::json!({"permissions": {"defaultMode": mode}});
        std::fs::write(&settings, chosen.to_string()).unwrap();
    };

    // Nobody wrote to it yet, so it still is in the one it was started with.
    assert_eq!(bypassing(), None);
    let named = ["plan", "manual", "acceptEdits"];
    for (written, mode) in ["plan", "default", "acceptEdits"].into_iter().zip(named) {
        live.is_written_to_in(written);
        assert_eq!(bypassing().as_deref(), Some(mode));
    }
    assert_eq!(unnamed(), None);
    account_starts_in("bypassPermissions");
    assert_eq!(unnamed().as_deref(), Some("acceptEdits"));
    account_starts_in("acceptEdits");
    assert_eq!(unnamed(), None);
    // Settings that the command line names can say otherwise.
    account_starts_in("manual");
    live.is_written_to_in("default");
    assert_eq!(unnamed(), None);
    let with_settings = narrowed(&["--settings", "own.json"]);
    assert_eq!(with_settings.as_deref(), Some("manual"));
    live.is_written_to_in("bypassPermissions");
    assert_eq!(bypassing(), None);
    // One that allows more is chosen again in the chat.
    assert_eq!(planning(), None);

    // Which one follows a plan, nothing says before the next message.
    live.is_written_to_in("plan");
    live.has_its_plan_approved();
    assert_eq!(bypassing().as_deref(), Some("manual"));
    // Nor does anything else that can't be told, which may be narrower.
    live.is_written_to_in("a mode of a later version");
    assert_eq!(bypassing().as_deref(), Some("manual"));
    assert_eq!(planning(), None);
    std::fs::write(&live.transcript, "{\"permissionMode\": cut\n").unwrap();
    assert_eq!(bypassing().as_deref(), Some("manual"));
    assert_eq!(planning(), None);
    // Nor does a record that has another name as well, except for a mode that
    // allows less than asking.
    live.is_written_to_in("bypassPermissions");
    let other_name = directory.path().join("record.jsonl");
    std::fs::hard_link(&live.transcript, &other_name).unwrap();
    assert_eq!(bypassing().as_deref(), Some("manual"));
    assert_eq!(planning(), None);
    live.is_written_to_in("plan");
    assert_eq!(bypassing().as_deref(), Some("plan"));
    std::fs::remove_file(&other_name).unwrap();
    live.is_written_to_in("bypassPermissions");
    assert_eq!(bypassing(), None);

    // Not every Claude Code says which conversation its process holds.
    let says = format!("sessions/{}.json", live.process.0);
    std::fs::remove_file(live.config.join(says)).unwrap();
    assert_eq!(bypassing(), None);
    live.is_written_to_in("plan");
    assert_eq!(bypassing().as_deref(), Some("plan"));
}

/// Claude Code in a terminal, which only stays open there. It lists what
/// `SESSIONS` says is open, and in a chat it is the fixture `CHAT`.
#[cfg(target_os = "linux")]
const CLAUDE_IN_A_TERMINAL: &str = r#"
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {
    char typed;
    if (argc > 1 && strcmp(argv[1], "agents") == 0)
        return execl("/bin/cat", "cat", SESSIONS, (char *)0);
    if (!isatty(0))
        return execv(CHAT, argv);
    while (read(0, &typed, 1) > 0)
        ;
    return 0;
}
"#;

/// A chat that takes the place of a terminal has the mode somebody chose there.
#[cfg(target_os = "linux")]
#[test]
fn a_terminal_that_becomes_a_chat_keeps_the_mode_chosen_in_it() {
    if isolated("host::agent_execution::tests::person_shell::a_terminal_that_becomes_a_chat_keeps_the_mode_chosen_in_it").is_some() {
        return;
    }
    use crate::repository::{
        CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor,
    };
    let (host, _, path) = fixture();
    let root = path.parent().unwrap();
    let project = root.join("project").canonicalize().unwrap();
    let program = root.join("bin/claude");
    let chat = root.join("claude-in-a-chat");
    std::fs::rename(&program, &chat).unwrap();
    let source = root.join("claude-in-a-terminal.c");
    std::fs::write(&source, CLAUDE_IN_A_TERMINAL).unwrap();
    let sessions = root.join("claude-sessions.json");
    let command = CommandSpec::new("cc")
        .arg(format!("-DSESSIONS={sessions:?}"))
        .arg(format!("-DCHAT={chat:?}"))
        .arg("-o")
        .args([&program, &source])
        .timeout(Duration::from_secs(30))
        .output_limits(64 * 1024, 64 * 1024);
    SystemProcessExecutor
        .execute(&command, &CancellationToken::new())
        .unwrap()
        .require_success(&command.program)
        .unwrap();

    host.lock().unwrap().register_client(USER);
    let recipe = LaunchRecipe {
        program: program.to_string_lossy().into_owned(),
        arguments: vec!["--dangerously-skip-permissions".into()],
        working_directory: project.clone(),
        environment: [(
            "HOME".into(),
            root.join("home").to_string_lossy().into_owned(),
        )]
        .into(),
        unset_environment: Default::default(),
    };
    let request = ClientRequest::Spawn {
        session: TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: recipe.clone(),
                last_exit: None,
            },
        },
        options: TerminalSpawnOptions::default(),
    };
    let terminal = match process_request(&host, USER, request) {
        Ok((ServerResponse::Spawned { terminal }, _, _)) => terminal.session,
        other => panic!("unexpected spawn reply {other:?}"),
    };
    let handle = host.lock().unwrap().terminals[&terminal.id].handle.clone();
    let mut agent = None;
    eventually(
        || {
            agent = handle
                .observe_conversation()
                .ok()
                .and_then(|seen| seen.agent);
            agent.is_some()
        },
        "the terminal showed no agent",
    );
    let agent = agent.unwrap();
    let listed = serde_json::json!([{
        "kind": "interactive", "pid": agent.pid, "sessionId": LiveClaude::CONVERSATION,
        "cwd": project, "status": "idle",
    }]);
    std::fs::write(&sessions, listed.to_string()).unwrap();
    LiveClaude::of(
        (agent.pid, agent.start),
        root.join("home/.claude"),
        &project,
    )
    .is_written_to_in("acceptEdits");

    let id = terminal.id;
    let proof = host.lock().unwrap().proof().clone();
    let request = ClientRequest::ChatStart {
        session: crate::chat::Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe,
                session_id: None,
                draft_model: None,
            },
            proof: None,
            terminal: Some(Box::new(terminal)),
        },
        source: Some(proof),
        terminate_source: true,
        execution_environment: Default::default(),
    };
    crate::host::chat::process(&host, USER, request).unwrap();
    assert!(handle.is_completed(), "the terminal is still open");
    let chat = host.chat_presentation().handle(id).unwrap();
    eventually(|| chat.is_ready(), "the chat never got ready");
    let started = std::fs::read_to_string(root.join("claude-arguments")).unwrap();
    let resumes = format!("--resume={}", LiveClaude::CONVERSATION);
    assert!(started.lines().any(|line| line == resumes), "{started}");
    assert!(
        started.contains("--permission-mode\nacceptEdits\n"),
        "{started}"
    );
    assert!(
        !started.contains("--dangerously-skip-permissions"),
        "{started}"
    );
    // It says which mode it runs in a moment after it says that it is ready.
    eventually(
        || chat.permission_mode().as_deref() == Some("acceptEdits"),
        "the chat isn't in the mode chosen in the terminal",
    );
    crate::host::finish_chat_shutdown(&host).unwrap();
}
