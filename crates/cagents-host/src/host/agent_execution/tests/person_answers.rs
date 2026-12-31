//! Which answers to an agent's request the daemon takes from another agent, or
//! from a console, where the person, or an agent with full access, types.

use super::{
    acp_mode::{install_fixture_provider, install_fixture_scripts},
    *,
};
use crate::{agent_execution::ConsoleCommand, host::agent_execution::console_operator::Rights};

/// An agent nothing asks.
const FULL: Rights = Rights {
    limited: false,
    linked: false,
};

/// The request each of these waits on offers to allow an edit once or always,
/// and only always while the agent's state holds this file.
const LASTS: &str = "permission-lasts";

fn install_antigravity(root: &Path) -> std::path::PathBuf {
    install_fixture_scripts(root);
    install_fixture_provider(root, "agy", "agy")
}

/// `request` for an Antigravity agent that asks before it edits.
fn asking(request: &Submit, key: &str, surface: Surface) -> Submit {
    let mut request = request.clone();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Antigravity;
    spec.permission_mode = Some("default".into());
    spec.surface = surface;
    request.prompt = "Ask permission".into();
    request.idempotency_key = key.into();
    request
}

fn answer(
    host: &SharedHost,
    authority: &Authority,
    agent: AgentId,
    request: &chat::Request,
    action: &str,
) -> Result<Reply, String> {
    process(
        host,
        authority.clone(),
        Operation::Control {
            agent,
            command: Control::Answer {
                request_id: request.id.clone(),
                action: action.into(),
                answers: Vec::new(),
            },
        },
    )
}

/// Sends `command` as the agent's console process does for what `operator`
/// typed there.
fn in_console(
    host: &SharedHost,
    agent: AgentId,
    operator: Operator,
    command: ConsoleCommand,
) -> Result<Reply, String> {
    let registry = registry(host)?;
    let agent = registry.lock().unwrap().agent(agent)?;
    operate_console(
        host,
        &Authority::default(),
        &registry,
        &agent,
        command,
        operator,
    )
    .map_err(|error| error.to_string())
}

fn session_of(host: &SharedHost, agent: AgentId) -> TerminalId {
    let agent = registry(host).unwrap().lock().unwrap().agent(agent);
    agent.unwrap().session.unwrap().id()
}

fn typed_answer(request: &chat::Request, action: &str) -> ConsoleCommand {
    ConsoleCommand::Control(Command::Answer {
        request_id: request.id.clone(),
        action: action.into(),
        answers: Vec::new(),
    })
}

/// An ACP agent names its own options, including the ones a person gives
/// while a change of mode is still on the way.
#[test]
fn a_lasting_approval_waits_for_the_mode_even_with_a_refusals_id() {
    let widens = |id: &str, description: &str| {
        let request = chat::Request {
            kind: chat::RequestKind::Approval,
            id: "ask".into(),
            title: "Edit a file".into(),
            description: String::new(),
            fields: Vec::new(),
            actions: vec![chat::Choice {
                id: id.into(),
                label: "Proceed".into(),
                description: description.into(),
            }],
            subject: None,
        };
        answer_widens(&request, id)
    };
    for id in ["deny", "reject", "decline", "abort", "cancel"] {
        assert!(widens(id, chat::ACP_LASTING_DESCRIPTION), "{id}");
        assert!(widens(id, chat::subject::UNKNOWN_ANSWER), "{id}");
        assert!(!widens(id, chat::ACP_ALLOW_ONCE_DESCRIPTION), "{id}");
    }
    assert!(!widens(
        "approve:default",
        chat::ACP_REJECT_ONCE_DESCRIPTION
    ));
}

/// An agent that runs with nothing asking may do by itself what any answer
/// allows, so it gives each a person could.
#[test]
fn an_agent_with_full_access_gives_its_child_any_answer() {
    if isolated("host::agent_execution::tests::person_answers::an_agent_with_full_access_gives_its_child_any_answer").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let state = install_antigravity(path.parent().unwrap());
    let person = Authority::default();
    let mut lead = request.clone();
    let Destination::New(spec) = &mut lead.destination else {
        unreachable!()
    };
    spec.permission_mode = Some("bypassPermissions".into());
    let lead = submit(&host, &person, lead).unwrap();
    assert_eq!(settled(&host, lead.run.id).state, State::Succeeded);
    let lead = agent_authority(&host, lead.agent.id);

    let child = submit(&host, &lead, asking(&request, "once", Surface::Chat)).unwrap();
    let agent = child.agent.id;
    let [asked]: [chat::Request; 1] = pending(&host, &lead, agent).try_into().unwrap();
    assert!(!asked.only_a_person_answers(), "{asked:?}");
    let refused = answer(&host, &lead, agent, &asked, "another-action").unwrap_err();
    assert!(refused.contains("accepts the actions"), "{refused}");
    assert_eq!(pending(&host, &lead, agent), std::slice::from_ref(&asked));
    answer(&host, &lead, agent, &asked, "proceed_always").unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);

    std::fs::write(state.join(LASTS), "").unwrap();
    let child = submit(&host, &lead, asking(&request, "lasts", Surface::Chat)).unwrap();
    let agent = child.agent.id;
    let [asked]: [chat::Request; 1] = pending(&host, &lead, agent).try_into().unwrap();
    answer(&host, &lead, agent, &asked, "proceed_always").unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
}

/// An answer that waited is checked against what its giver may do by then.
#[test]
fn an_answer_that_waited_counts_only_while_its_givers_permissions_hold() {
    if isolated("host::agent_execution::tests::person_answers::an_answer_that_waited_counts_only_while_its_givers_permissions_hold").is_some() {
        return;
    }
    let (host, mut request, _path) = fixture();
    let person = Authority::default();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.permission_mode = Some("bypassPermissions".into());
    let lead = submit(&host, &person, request).unwrap();
    assert_eq!(settled(&host, lead.run.id).state, State::Succeeded);
    let session = session_of(&host, lead.agent.id);
    let handle = host.lock().unwrap().chats[&session].handle();
    let lead = agent_authority(&host, lead.agent.id);
    let rights = |authority: &Authority| AnswerRights {
        ceiling: caller_ceiling(&host, authority).unwrap(),
        reaches_any: Answerer::of(&host, authority).unwrap().reaches_any(),
    };
    let (before, persons) = (rights(&lead), rights(&person));
    assert!(before.reaches_any);
    assert!(before.still_hold(&host, &lead).is_ok());
    handle
        .try_command(Command::SetPermissionMode {
            mode: "acceptEdits".into(),
        })
        .map_err(String::from)
        .unwrap();
    eventually(
        || handle.permission_mode().as_deref() == Some("acceptEdits"),
        "the mode changing",
    );
    let refused = before.still_hold(&host, &lead).map_err(String::from);
    assert_eq!(refused.unwrap_err(), ANSWER_RIGHTS_CHANGED);
    assert!(persons.still_hold(&host, &person).is_ok());
}

/// An agent that is asked itself may only refuse what its child asks for.
#[test]
fn an_agent_without_full_access_refuses_what_it_cant_allow_once() {
    if isolated("host::agent_execution::tests::person_answers::an_agent_without_full_access_refuses_what_it_cant_allow_once").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let state = install_antigravity(path.parent().unwrap());
    std::fs::write(state.join(LASTS), "").unwrap();
    let person = Authority::default();
    let mut lead = request.clone();
    let Destination::New(spec) = &mut lead.destination else {
        unreachable!()
    };
    spec.permission_mode = Some("acceptEdits".into());
    let lead = submit(&host, &person, lead).unwrap();
    assert_eq!(settled(&host, lead.run.id).state, State::Succeeded);
    let lead = agent_authority(&host, lead.agent.id);

    let child = submit(&host, &lead, asking(&request, "refused", Surface::Chat)).unwrap();
    let agent = child.agent.id;
    let [asked]: [chat::Request; 1] = pending(&host, &lead, agent).try_into().unwrap();
    let refused = answer(&host, &lead, agent, &asked, "proceed_always").unwrap_err();
    assert!(refused.contains("lasts past this request"), "{refused}");
    assert_eq!(pending(&host, &lead, agent), std::slice::from_ref(&asked));
    answer(&host, &lead, agent, &asked, "cancel").unwrap();
    settled(&host, child.run.id);
}

/// A session of a linked computer with full access answers its child as one
/// here does, but keeps nothing here for later chats.
#[test]
fn a_linked_session_with_full_access_gives_no_answer_kept_for_later_chats() {
    if isolated("host::agent_execution::tests::person_answers::a_linked_session_with_full_access_gives_no_answer_kept_for_later_chats").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    install_antigravity(path.parent().unwrap());
    let ceiling = crate::agent_execution::permission::Ceiling::from_stated(
        &crate::agent_execution::permission::StatedCeiling {
            provider: Some(Provider::Claude),
            mode: Some("bypassPermissions".into()),
        },
    )
    .unwrap();
    assert!(ceiling.may_approve());
    let linked = Authority::session(host.peers().issue(
        41,
        uuid::Uuid::new_v4(),
        crate::agent_execution::Lineage(TerminalId::new()),
        ceiling,
    ));

    let child = submit(&host, &linked, asking(&request, "linked", Surface::Chat)).unwrap();
    let agent = child.agent.id;
    let [asked]: [chat::Request; 1] = pending(&host, &linked, agent).try_into().unwrap();
    let refused = answer(&host, &linked, agent, &asked, "proceed_always").unwrap_err();
    assert!(refused.contains("is kept for later chats"), "{refused}");
    assert_eq!(pending(&host, &linked, agent), std::slice::from_ref(&asked));
    answer(&host, &linked, agent, &asked, "proceed_once").unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
}

/// The person at a console gives every answer the request offers. An agent
/// typing there gives what it may with `cagents agent answer`.
#[test]
fn a_console_gives_the_person_every_answer_and_an_agent_its_own() {
    if isolated_with_console_cli("host::agent_execution::tests::person_answers::a_console_gives_the_person_every_answer_and_an_agent_its_own").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    install_console(root);
    let state = install_antigravity(root);
    let person = Authority::default();
    let first = submit(&host, &person, asking(&request, "once", Surface::Terminal)).unwrap();
    let agent = first.agent.id;
    let [asked]: [chat::Request; 1] = pending(&host, &person, agent).try_into().unwrap();
    let linked = Operator::Typist(Rights {
        limited: false,
        linked: true,
    });
    let limited = Operator::Typist(Rights {
        limited: true,
        linked: false,
    });
    for (operator, action, why) in [
        (linked, "proceed_always", "is kept for later chats"),
        (limited, "proceed_once", "An agent without full access"),
        (Operator::Person, "another-action", "accepts the actions"),
    ] {
        let refused = in_console(&host, agent, operator, typed_answer(&asked, action));
        let refused = refused.unwrap_err();
        assert!(refused.contains(why), "{refused}");
        assert_eq!(pending(&host, &person, agent), std::slice::from_ref(&asked));
    }
    in_console(&host, agent, linked, typed_answer(&asked, "proceed_once")).unwrap();
    assert_eq!(settled(&host, first.run.id).state, State::Succeeded);

    let ask_again = |key: &str| {
        let next = Submit {
            name: None,
            destination: Destination::Existing(agent),
            prompt: "Ask permission again".into(),
            idempotency_key: key.into(),
        };
        let next = submit(&host, &person, next).unwrap();
        let [asked]: [chat::Request; 1] = pending(&host, &person, agent).try_into().unwrap();
        (next.run.id, asked)
    };
    std::fs::write(state.join(LASTS), "").unwrap();
    let (run, asked) = ask_again("refused");
    in_console(&host, agent, limited, typed_answer(&asked, "cancel")).unwrap();
    settled(&host, run);
    let (run, asked) = ask_again("lasts");
    let lasting = typed_answer(&asked, "proceed_always");
    in_console(&host, agent, Operator::Person, lasting).unwrap();
    assert_eq!(settled(&host, run).state, State::Succeeded);

    // Only a message of the person's own counts as them writing there.
    let session = session_of(&host, agent);
    let written = || host.services().written().so_far(session);
    for (operator, key, more) in [(limited, "typed", 0), (Operator::Person, "written", 1)] {
        let before = written();
        let sent = crate::agent_execution::ConsoleCommand::Submit {
            prompt: "Go on".into(),
            idempotency_key: key.into(),
        };
        let sent = in_console(&host, agent, operator, sent).unwrap();
        let crate::agent_execution::Reply::Accepted(sent) = sent else {
            panic!("{sent:?}");
        };
        assert_eq!(written(), before + more);
        assert_eq!(settled(&host, sent.run.id).state, State::Succeeded);
    }
    assert!(close(&host, &person, agent).unwrap().closed);
}

/// The daemon knows whose input reaches a console, however it is typed. This
/// console never asks for news, so nothing typed there settles.
#[test]
fn what_an_agent_types_in_a_console_is_not_the_persons() {
    if isolated_with_console_cli(
        "host::agent_execution::tests::person_answers::what_an_agent_types_in_a_console_is_not_the_persons",
    )
    .is_some()
    {
        return;
    }
    use crate::{
        host::client::process_request as client_request, terminal::PasteOrigin,
        terminal_ipc::ClientRequest,
    };
    const PERSON: u64 = 1;
    const AGENT: u64 = 2;
    let (host, request, path) = fixture();
    install_console(path.parent().unwrap());
    let person = Authority::default();
    let in_mode = |mode: &str, surface, prompt: &str, key: &str| {
        let mut request = request.clone();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.permission_mode = Some(mode.into());
        spec.surface = surface;
        request.prompt = prompt.into();
        request.idempotency_key = key.into();
        request
    };
    let lead = in_mode("bypassPermissions", Surface::Chat, "Lead", "lead");
    let lead = submit(&host, &person, lead).unwrap();
    assert_eq!(settled(&host, lead.run.id).state, State::Succeeded);
    let lead = agent_authority(&host, lead.agent.id);
    let child = in_mode("default", Surface::Terminal, "ASK_PERMISSION", "child");
    let agent = submit(&host, &lead, child).unwrap().agent.id;
    pending(&host, &lead, agent);
    let console = registry(&host).unwrap().lock().unwrap().agent(agent);
    let console = console.unwrap().console.unwrap().id;

    for client in [PERSON, AGENT] {
        host.lock().unwrap().register_client(client);
    }
    client_request(
        &host,
        AGENT,
        ClientRequest::Authenticate {
            authority: lead.clone(),
        },
    )
    .unwrap();
    for client in [PERSON, AGENT] {
        client_request(
            &host,
            client,
            ClientRequest::Attach {
                terminal_id: console,
                after_generation: 0,
                after_event_sequence: 0,
            },
        )
        .unwrap();
    }
    let typed = || {
        host.presentation()
            .with_console(console, |_, typing| typing.command(AGENT))
            .unwrap()
    };
    let input = |client, bytes: &[u8]| {
        let request = ClientRequest::Input {
            terminal_id: console,
            bytes: bytes.to_vec(),
        };
        client_request(&host, client, request).unwrap();
    };
    input(PERSON, b"mine\n");
    assert_eq!(typed(), None);
    client_request(
        &host,
        AGENT,
        ClientRequest::Paste {
            terminal_id: console,
            text: "/answer ".into(),
            origin: PasteOrigin::Clipboard,
        },
    )
    .unwrap();
    assert_eq!(typed(), Some(FULL));
    input(PERSON, b"\n");
    assert_eq!(typed(), Some(FULL), "a line both typed in is the agent's");
    assert!(close(&host, &lead, agent).unwrap().closed);
}

#[test]
fn a_console_approves_a_plan_into_any_mode_it_offers() {
    if isolated_with_console_cli("host::agent_execution::tests::person_answers::a_console_approves_a_plan_into_any_mode_it_offers").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    install_console(root);
    let person = Authority::default();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.permission_mode = Some("default".into());
    spec.surface = Surface::Terminal;
    request.prompt = "ASK_PLAN".into();
    request.idempotency_key = "plan".into();
    let accepted = submit(&host, &person, request).unwrap();
    let agent = accepted.agent.id;
    let [plan]: [chat::Request; 1] = pending(&host, &person, agent).try_into().unwrap();
    assert_eq!(plan.kind, chat::RequestKind::Plan);
    // The mode chosen last arrives ahead of the one the plan is approved into.
    let session = session_of(&host, agent);
    let conversation = {
        let state = host.lock().unwrap();
        let session = state.chats[&session].current_session();
        let named = session.launch.session_id.clone();
        named.unwrap_or_else(|| session.id.to_string())
    };
    owed_modes::owe(&host, &conversation, Some("plan")).unwrap();
    let approve = typed_answer(&plan, "approve:acceptEdits");
    in_console(&host, agent, Operator::Person, approve).unwrap();
    let given = std::fs::read_to_string(root.join("permission-modes")).unwrap();
    assert_eq!(given.lines().next(), Some("plan"));
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    assert!(close(&host, &person, agent).unwrap().closed);
}

/// A console's own session and its agent's provider hold the same token. An
/// agent that uses it as its console would may still only refuse what it asks
/// for, and stays in the mode the person chose.
#[test]
fn an_agents_own_token_does_not_drive_its_console() {
    if isolated_with_console_cli(
        "host::agent_execution::tests::person_answers::an_agents_own_token_does_not_drive_its_console",
    )
    .is_some()
    {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    install_console(root);
    let person = Authority::default();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.permission_mode = Some("default".into());
    spec.surface = Surface::Terminal;
    request.prompt = "ASK_PERMISSION".into();
    let accepted = submit(&host, &person, request).unwrap();
    let agent = accepted.agent.id;
    let [asked]: [chat::Request; 1] = pending(&host, &person, agent).try_into().unwrap();
    // What the provider's environment holds.
    let own = agent_authority(&host, agent);
    let handle = {
        let session = registry(&host).unwrap().lock().unwrap().agent(agent);
        let session = session.unwrap().session.unwrap().id();
        host.lock().unwrap().chats[&session].handle()
    };

    // The agent may not answer itself with `cagents agent answer`.
    let refused = answer(&host, &own, agent, &asked, "allow").unwrap_err();
    assert!(refused.contains("does not own the agent"), "{refused}");

    let through_console = |command| {
        process(
            &host,
            own.clone(),
            Operation::Console {
                agent,
                command: ConsoleCommand::Control(command),
            },
        )
    };
    let mode = handle.permission_mode();
    let set_mode = || Command::SetPermissionMode {
        mode: "acceptEdits".into(),
    };
    let choose = |action: &str| Command::Answer {
        request_id: asked.id.clone(),
        action: action.into(),
        answers: Vec::new(),
    };
    let refused = through_console(set_mode()).unwrap_err();
    assert!(
        refused.contains("can't change its permission mode"),
        "{refused}"
    );
    let refused = through_console(choose("allow")).unwrap_err();
    assert!(
        refused.contains("may only refuse this request"),
        "{refused}"
    );
    let instead = format!("`cagents agent answer {agent} ");
    assert!(refused.contains(&instead), "{refused}");
    assert_eq!(handle.permission_mode(), mode);
    assert_eq!(pending(&host, &person, agent), std::slice::from_ref(&asked));
    through_console(choose("deny")).unwrap();
    settled(&host, accepted.run.id);
    assert_eq!(
        std::fs::read_to_string(root.join("decisions")).unwrap(),
        "deny\n"
    );

    // The person at the console takes the agent over, and an agent there
    // doesn't.
    let taken_over = || {
        let registry = registry(&host).unwrap();
        let registry = registry.lock().unwrap();
        registry.agent_is_interactive(agent).unwrap()
    };
    let set_mode = || ConsoleCommand::Control(set_mode());
    assert!(!taken_over());
    in_console(&host, agent, Operator::Typist(FULL), set_mode()).unwrap();
    assert!(!taken_over());
    in_console(&host, agent, Operator::Person, set_mode()).unwrap();
    assert!(taken_over());
    assert!(close(&host, &person, agent).unwrap().closed);
}

/// What Codex marks for a person no other agent allows, not even one with full
/// access, nor one that types in a console; either may refuse it.
#[test]
fn what_codex_marks_for_a_person_is_only_refused_by_others() {
    let choice = |id: &str, label: &str| chat::Choice {
        id: id.into(),
        label: label.into(),
        description: String::new(),
    };
    let request = |notes: Vec<String>, unshown: &str| chat::Request {
        kind: chat::RequestKind::Approval,
        id: "ask".into(),
        title: "Command approval".into(),
        description: "Run: make release".into(),
        fields: Vec::new(),
        actions: vec![choice("accept", "Allow once"), choice("decline", "Deny")],
        subject: Some(Box::new(chat::Subject {
            notes,
            unshown: unshown.into(),
            ..Default::default()
        })),
    };
    let withheld = |request: &chat::Request, limited| {
        withheld_from_agent(request, &request.actions[0], &[], Provider::Codex, limited)
    };
    let marked = request(vec![chat::subject::PERSON_DECIDES.into()], "");
    for limited in [false, true] {
        let refused = withheld(&marked, limited).unwrap();
        assert!(refused.starts_with(chat::PERSON_ONLY), "{refused}");
        assert!(refused.contains("Codex marks it for a person"), "{refused}");
    }
    let in_console = |operator: Operator, request: &chat::Request| {
        operator.withheld(
            AgentId::new(),
            Provider::Codex,
            request,
            &request.actions[0],
        )
    };
    let withheld_there = in_console(Operator::Typist(FULL), &marked).unwrap();
    let refused = withheld_there.refusal;
    assert!(refused.contains("Codex marks this request"), "{refused}");
    assert!(withheld_there.may_decline);
    assert!(in_console(Operator::Person, &marked).is_none());

    // A kind of request cagents doesn't know, Codex marks for nobody.
    let unknown = request(Vec::new(), chat::subject::UNKNOWN_KIND);
    assert_eq!(withheld(&unknown, false), None);
    assert!(withheld(&unknown, true).unwrap().contains("full access"));
    assert!(in_console(Operator::Typist(FULL), &unknown).is_none());
}
