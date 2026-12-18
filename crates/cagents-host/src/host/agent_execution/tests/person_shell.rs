//! A shell the person opened is theirs: what they type there acts as the
//! person, as in a terminal outside cagents. An agent CLI they start in it
//! acts as that agent, held to its own mode, and a terminal an agent starts
//! inherits that agent's standing rather than asking for everything.
use super::*;
use crate::{
    agent_execution::{Presenter, permission::Tier},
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
    let under = |terminal, agents| Presenter {
        terminal,
        agents,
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
            person,
        }));
        authority
    };
    let person = presented(true);
    let started = submit(&host, &person, request).unwrap();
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
