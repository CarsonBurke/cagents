//! Which answers to an agent's request the daemon takes from another agent, or
//! from a console, where a person or an agent with full access types.

use super::{
    acp_mode::{install_fixture_provider, install_fixture_scripts},
    *,
};
use crate::agent_execution::ConsoleCommand;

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

#[test]
fn a_console_gives_any_answer_not_kept_for_later_chats() {
    if isolated_with_console_cli("host::agent_execution::tests::person_answers::a_console_gives_any_answer_not_kept_for_later_chats").is_some() {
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
    let console = {
        let registry = registry(&host).unwrap();
        let registry = registry.lock().unwrap();
        let console = registry.agent(agent).unwrap().console.unwrap();
        registry.retained_agent_authority(console.id).unwrap()
    };
    let type_answer = |request: &chat::Request, action: &str| {
        process(
            &host,
            console.clone(),
            Operation::Console {
                agent,
                command: ConsoleCommand::Control(Command::Answer {
                    request_id: request.id.clone(),
                    action: action.into(),
                    answers: Vec::new(),
                }),
            },
        )
    };
    let refused = type_answer(&asked, "proceed_always").unwrap_err();
    assert!(refused.contains("is kept for later chats"), "{refused}");
    let refused = type_answer(&asked, "another-action").unwrap_err();
    assert!(refused.contains("accepts the actions"), "{refused}");
    assert_eq!(pending(&host, &person, agent), std::slice::from_ref(&asked));
    type_answer(&asked, "proceed_once").unwrap();
    assert_eq!(settled(&host, first.run.id).state, State::Succeeded);

    std::fs::write(state.join(LASTS), "").unwrap();
    let next = Submit {
        name: None,
        destination: Destination::Existing(agent),
        prompt: "Ask permission again".into(),
        idempotency_key: "lasts".into(),
    };
    let next = submit(&host, &person, next).unwrap();
    let [asked]: [chat::Request; 1] = pending(&host, &person, agent).try_into().unwrap();
    let refused = type_answer(&asked, "proceed_always").unwrap_err();
    assert!(refused.contains("is kept for later chats"), "{refused}");
    assert_eq!(pending(&host, &person, agent), std::slice::from_ref(&asked));
    type_answer(&asked, "cancel").unwrap();
    settled(&host, next.run.id);
    assert!(close(&host, &person, agent).unwrap().closed);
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
    let console = {
        let registry = registry(&host).unwrap();
        let registry = registry.lock().unwrap();
        let console = registry.agent(agent).unwrap().console.unwrap();
        registry.retained_agent_authority(console.id).unwrap()
    };
    let type_answer = |action: &str| {
        process(
            &host,
            console.clone(),
            Operation::Console {
                agent,
                command: ConsoleCommand::Control(Command::Answer {
                    request_id: plan.id.clone(),
                    action: action.into(),
                    answers: Vec::new(),
                }),
            },
        )
    };
    type_answer("approve:acceptEdits").unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    assert!(close(&host, &person, agent).unwrap().closed);
}

/// What Codex marks for a person no other agent allows, not even one with full
/// access, nor a console, where an agent may type; either may refuse it.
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
    let refused = withheld_from_console(&marked, &marked.actions[0]).unwrap();
    assert!(refused.starts_with(chat::PERSON_ONLY), "{refused}");
    assert_eq!(withheld_from_console(&marked, &marked.actions[1]), None);

    // A kind of request cagents doesn't know, Codex marks for nobody.
    let unknown = request(Vec::new(), chat::subject::UNKNOWN_KIND);
    assert_eq!(withheld(&unknown, false), None);
    assert!(withheld(&unknown, true).unwrap().contains("full access"));
    assert_eq!(withheld_from_console(&unknown, &unknown.actions[0]), None);
}
