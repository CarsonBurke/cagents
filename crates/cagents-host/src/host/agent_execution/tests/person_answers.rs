//! Which answers to an agent's request the daemon takes from another agent or
//! from a console, which can't tell one from a person.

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

#[test]
fn an_agent_answers_its_child_only_for_one_request_a_person_need_not_answer() {
    if isolated("host::agent_execution::tests::person_answers::an_agent_answers_its_child_only_for_one_request_a_person_need_not_answer").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let state = install_antigravity(path.parent().unwrap());
    let person = Authority::default();
    // With full access, nothing but the request itself holds it back.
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
    let refused = answer(&host, &lead, agent, &asked, "proceed_always").unwrap_err();
    assert!(
        refused.starts_with("Only a person can give the answer proceed_always"),
        "{refused}"
    );
    let refused = answer(&host, &lead, agent, &asked, "another-action").unwrap_err();
    assert!(refused.contains("accepts the actions"), "{refused}");
    assert_eq!(pending(&host, &lead, agent), std::slice::from_ref(&asked));
    answer(&host, &lead, agent, &asked, "proceed_once").unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);

    std::fs::write(state.join(LASTS), "").unwrap();
    let child = submit(&host, &lead, asking(&request, "lasts", Surface::Chat)).unwrap();
    let agent = child.agent.id;
    let [asked]: [chat::Request; 1] = pending(&host, &lead, agent).try_into().unwrap();
    assert!(asked.only_a_person_answers(), "{asked:?}");
    for action in ["proceed_always", "cancel"] {
        let refused = answer(&host, &lead, agent, &asked, action).unwrap_err();
        assert!(
            refused.starts_with(chat::PERSON_ONLY),
            "{action}: {refused}"
        );
    }
    assert_eq!(pending(&host, &lead, agent), std::slice::from_ref(&asked));
    answer(&host, &person, agent, &asked, "proceed_always").unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
}

#[test]
fn a_console_answers_only_for_one_request_a_person_need_not_answer() {
    if isolated_with_console_cli("host::agent_execution::tests::person_answers::a_console_answers_only_for_one_request_a_person_need_not_answer").is_some() {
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
    assert!(refused.contains("lasts past this request"), "{refused}");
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
    for action in ["proceed_always", "cancel"] {
        let refused = type_answer(&asked, action).unwrap_err();
        assert!(
            refused.starts_with(chat::PERSON_ONLY),
            "{action}: {refused}"
        );
    }
    assert_eq!(pending(&host, &person, agent), std::slice::from_ref(&asked));
    answer(&host, &person, agent, &asked, "proceed_always").unwrap();
    assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
    assert!(close(&host, &person, agent).unwrap().closed);
}

/// Nothing in a console says which modes whoever types there may choose, so a
/// plan is approved only into the one that asks before each edit.
#[test]
fn a_console_approves_a_plan_only_into_the_mode_that_asks() {
    if isolated_with_console_cli("host::agent_execution::tests::person_answers::a_console_approves_a_plan_only_into_the_mode_that_asks").is_some() {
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
    let refused = type_answer("approve:acceptEdits").unwrap_err();
    assert!(refused.contains("lasts past this request"), "{refused}");
    assert_eq!(pending(&host, &person, agent), std::slice::from_ref(&plan));
    type_answer("approve:manual").unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    assert!(close(&host, &person, agent).unwrap().closed);
}
