//! Answering an automation's run that waits for the person leaves the
//! conversation with the automation.
use super::*;
use crate::model::CardId;

const WINDOW: u64 = 17;

#[test]
fn answering_a_waiting_run_leaves_it_with_its_automation() {
    if isolated(
        "host::agent_execution::tests::waiting_automation::answering_a_waiting_run_leaves_it_with_its_automation",
    )
    .is_some()
    {
        return;
    }
    let (host, mut request, _) = fixture();
    request.prompt = "ASK_PERMISSION before running".into();
    let store = registry(&host).unwrap();
    let automation = automation_fixture(&host, &request);
    let accepted = claim_fixture(&host, &automation);
    let agent = accepted.agent.id;
    dispatch_accepted(&host, accepted).unwrap();
    eventually(
        || {
            store
                .lock()
                .unwrap()
                .pane_view(CardId::from_uuid(agent.as_uuid()))
                .unwrap()
                .is_some()
        },
        "the run was not shown",
    );
    let Some(HostedSession::Chat(session)) = store.lock().unwrap().agent(agent).unwrap().session
    else {
        panic!("expected the automation's chat");
    };
    let chat_id = session.id;
    crate::host::chat::process(&host, WINDOW, ClientRequest::ChatAttach { session }).unwrap();
    let send = |command| {
        let _: ServerResponse = interactive_unless(
            &host,
            WINDOW,
            ClientRequest::ChatCommand { chat_id, command },
            |_| Ok(false),
            |_| Ok(ServerResponse::Accepted),
        )
        .unwrap();
    };
    let kept = || {
        let store = store.lock().unwrap();
        assert_eq!(
            store.automation_chat_detached(agent).unwrap(),
            store.agent_is_interactive(agent).unwrap()
        );
        store.automation(automation.id).unwrap().reuse_agent == Some(agent)
            && !store.automation_chat_detached(agent).unwrap()
    };
    assert!(kept());

    // Scrolling off the live end and back, and asking for older history.
    for command in [
        Command::Seek { index: 0 },
        Command::LoadLater,
        Command::LoadEarlier,
    ] {
        let read = format!("{command:?}");
        send(command);
        assert!(kept(), "{read} took the conversation over");
    }

    // No pending approval has this ID, so it is answered as a question is.
    send(Command::Answer {
        request_id: "a-question".into(),
        action: "submit".into(),
        answers: Vec::new(),
    });
    assert!(kept(), "an answer took the conversation over");

    send(Command::Prompt {
        text: "Something else".into(),
        attachments: Vec::new(),
        mode: chat::PromptMode::Queue,
    });
    assert!(!kept(), "a message of their own makes it the person's");
    crate::host::chat::process(
        &host,
        EXECUTION_CLIENT,
        ClientRequest::ChatClose { chat_id },
    )
    .unwrap();
}
