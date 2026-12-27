//! What is kept of a conversation that ends while someone reads far up in it.
use super::*;
use crate::{
    automations::{Definition, Schedule, SchedulePattern, SessionMode, Trigger, Visibility, When},
    chat::{
        Event,
        protocol::{Adapter, ProcessSpec, Step},
        runtime::Handle,
    },
    model::LaunchRecipe,
};

struct Idle;
impl Adapter for Idle {
    fn initialize(&mut self) -> Result<Step, String> {
        Ok(Step::default())
    }
    fn command(&mut self, _: Command) -> Result<Step, String> {
        Ok(Step::default())
    }
    fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
        Ok(Step::default())
    }
}

/// An idle conversation of 300 messages, which a reader moved back to the
/// first of them. Its provider keeps no history that reopens it.
fn read_back(host: &SharedHost, directory: &Path) -> (chat::Session, Handle) {
    let session = chat::Session {
        id: TerminalId::new(),
        launch: chat::Launch {
            provider: Provider::Omp,
            recipe: LaunchRecipe {
                program: "/bin/cat".into(),
                arguments: Vec::new(),
                working_directory: directory.to_owned(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: Some("omp-session".into()),
            draft_model: None,
        },
        proof: Some(host.lock().unwrap().proof().clone()),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    let items = (0..300)
        .map(|n| chat::Item {
            id: format!("message-{n}"),
            role: chat::Role::Assistant,
            content: chat::ItemContent::Text {
                text: format!("Message {n}"),
                thinking: false,
                phase: Default::default(),
            },
            started_at: None,
            at: None,
        })
        .collect();
    let mut initial = Step {
        events: vec![
            Event::History {
                items,
                has_earlier: false,
                unfetched: None,
            },
            Event::Ready(true),
        ],
        ..Step::default()
    };
    let spec = ProcessSpec::from(&session.launch.recipe);
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let handle = Handle::start(spec, Box::new(Idle), initial, store, None, |_| {}).unwrap();
    eventually(
        || handle.snapshot(None).is_some_and(|shown| shown.ready),
        "the provider never became ready",
    );
    handle.command(Command::Seek { index: 50 }).unwrap();
    let shown = handle.snapshot(None).unwrap();
    assert!(shown.has_later, "the reader is far up");
    (session, handle)
}

fn attach(host: &SharedHost, session: &chat::Session, handle: &Handle) {
    let stream = crate::host::chat::presentation::ChatStream::shared(
        handle.clone(),
        uuid::Uuid::new_v4(),
        session,
        [(EXECUTION_CLIENT, false)].into(),
        Default::default(),
    );
    host.lock().unwrap().chats.insert(
        session.id,
        crate::host::chat::Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: false,
            stream,
        },
    );
}

#[test]
fn a_run_that_ends_while_its_reader_is_far_up_is_saved_with_its_result() {
    if isolated(
        "host::agent_execution::tests::saved_run::a_run_that_ends_while_its_reader_is_far_up_is_saved_with_its_result",
    )
    .is_some()
    {
        return;
    }
    let (host, request, _) = fixture();
    let Destination::New(mut spec) = request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Omp;
    let directory = spec.target.directory.clone();
    let (source, handle) = read_back(&host, &directory);
    let store = registry(&host).unwrap();
    let done = {
        let mut store = store.lock().unwrap();
        let identity = crate::host::automations::target::Identity::capture(
            &std::fs::File::open(&directory).unwrap(),
        )
        .unwrap();
        let automation = store
            .create_automation(
                Definition {
                    name: "Saved run fixture".into(),
                    prompt: "Report what changed".into(),
                    agent: spec,
                    when: When::Schedule(Schedule {
                        pattern: SchedulePattern::Daily { hour: 3, minute: 0 },
                        timezone: "UTC".into(),
                    }),
                    builtin: None,
                    bot: Default::default(),
                    visibility: Some(Visibility::Headless),
                    session_mode: SessionMode::Fresh,
                    reuse_minutes: None,
                    account_chosen: false,
                    precheck: None,
                    command: None,
                },
                now(),
                identity,
            )
            .unwrap();
        let accepted = store
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                Trigger::Manual {
                    request: uuid::Uuid::new_v4(),
                },
                None,
                true,
                None,
                now(),
            )
            .unwrap()
            .accepted
            .unwrap();
        assert!(store.claim_agent_dispatch(&accepted, now()).unwrap());
        let bound = HostedSession::Chat(source.clone());
        store
            .bind_agent(accepted.agent.id, None, bound.clone())
            .unwrap();
        store.register_agent_authority(&bound).unwrap();
        let started = store
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Started {
                    provider_key: "turn".into(),
                },
                now(),
            )
            .unwrap();
        store
            .update_agent_run(
                started.id,
                started.revision,
                Update::Finished {
                    state: State::Succeeded,
                    result: Default::default(),
                },
                now(),
            )
            .unwrap()
    };
    attach(&host, &source, &handle);

    let control = host.lock().unwrap().control_gate.clone();
    let _admission = control.shared();
    eventually(
        || match reconcile_agent_run_under_control(&host, &done, AutomationRelease::Fresh).unwrap()
        {
            Reconciliation::Busy => false,
            settled => {
                assert_eq!(settled, Reconciliation::Idle);
                true
            }
        },
        "the finished run was never let go of",
    );

    let saved = store
        .lock()
        .unwrap()
        .automation_transcript(&source)
        .unwrap()
        .expect("the run's conversation is saved");
    assert_eq!(saved.snapshot.items.last().unwrap().id, "message-299");
    assert_eq!(saved.snapshot.items.len(), 128);
    assert_eq!(
        saved.limitation.as_deref(),
        Some("This is the saved end of the automation conversation.")
    );
    // Saving moves nobody's place.
    assert!(handle.snapshot(None).unwrap().has_later);
}

/// An update keeps the page a close answers with, and tells from its end
/// where the conversation goes on.
#[test]
fn a_chat_closed_while_its_reader_is_far_up_answers_with_its_newest_messages() {
    if isolated(
        "host::agent_execution::tests::saved_run::a_chat_closed_while_its_reader_is_far_up_answers_with_its_newest_messages",
    )
    .is_some()
    {
        return;
    }
    let (host, request, _) = fixture();
    let Destination::New(spec) = request.destination else {
        unreachable!()
    };
    let (source, handle) = read_back(&host, &spec.target.directory);
    attach(&host, &source, &handle);
    let closed = crate::host::chat::process(
        &host,
        EXECUTION_CLIENT,
        ClientRequest::ChatClose { chat_id: source.id },
    )
    .unwrap();
    let ServerResponse::ChatClosed { snapshot, .. } = closed else {
        panic!("the chat did not close");
    };
    assert_eq!(snapshot.items.last().unwrap().id, "message-299");
    assert!(!snapshot.has_later);
}
