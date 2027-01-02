use super::*;
use crate::{
    chat::{
        Command, Event,
        protocol::{Adapter, ProcessSpec, Step},
    },
    host::fixture_test,
    model::{BootId, HostIncarnation, HostSessionId, LaunchRecipe},
    process::CommandSpec,
};
use serde_json::{Value, json};

// Each case has its own daemon wake pipe, child reaper, and fixture home.
fn isolated_chat_case(marker: &str) -> bool {
    isolated_chat_case_with(marker, &[])
}

fn isolated_chat_case_with(marker: &str, variables: &[(&str, &str)]) -> bool {
    const AUTH_PRESENT: &str = "CAGENTS_COMPLETION_WAKE_AUTH_PRESENT";
    if std::env::var_os(marker).is_some() {
        assert_eq!(
            std::env::var(AUTH_PRESENT).unwrap(),
            std::env::var_os(crate::agent_execution::AUTHORITY_ENV)
                .is_some()
                .to_string()
        );
        return false;
    }
    let directory = fixture_test::root("cw-", &std::env::temp_dir());
    let root = directory.path();
    let thread = thread::current();
    let name = thread.name().unwrap();
    let command = fixture_test::exact(CommandSpec::new(std::env::current_exe().unwrap()), name);
    let mut command = fixture_test::private_paths(command, root, root);
    for &(key, value) in variables {
        command = command.env(key, value);
    }
    let command = command
        .env(marker, "1")
        .env(
            AUTH_PRESENT,
            std::env::var_os(crate::agent_execution::AUTHORITY_ENV)
                .is_some()
                .to_string(),
        )
        .timeout(Duration::from_secs(60));
    let output = fixture_test::run_logged(&command, root, "stdout.log", "stderr.log");
    if !output.passed() {
        eprintln!(
            "saved chat fixture child logs: {}",
            directory.keep().display()
        );
    }
    output.assert_passed(&command);
    print!("{}", String::from_utf8_lossy(&output.stdout));
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    true
}

pub(in crate::host) fn completion_wake_host() -> SharedHost {
    Arc::new(HostLock::new(HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new(uuid::Uuid::new_v4().to_string()),
        host_incarnation: HostIncarnation::new(uuid::Uuid::new_v4().to_string()),
        boot_id: crate::daemon::read_boot_id().unwrap(),
    })))
}

pub(in crate::host) fn completion_wake_record(
    host: &SharedHost,
    id: TerminalId,
    instance: uuid::Uuid,
    handle: Handle,
    launch: chat::Launch,
) -> Session {
    let mut state = host.lock().unwrap();
    let session = Session {
        id,
        launch,
        proof: Some(state.proof().clone()),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    state.chats.insert(id, {
        let __exec_instance = instance;
        let __session = session.clone();
        let __handle = handle;
        let __stream = crate::host::chat::presentation::ChatStream::shared(
            __handle.clone(),
            __exec_instance,
            &__session,
            BTreeMap::new(),
            BTreeMap::new(),
        );
        Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: false,
            stream: __stream,
        }
    });
    session
}

/// Runs `command` in `chat` as the attached client `client` sends it.
pub(in crate::host) fn attached_command(
    host: &SharedHost,
    client: ClientId,
    chat: TerminalId,
    command: Command,
) -> Result<ServerResponse, ProtocolError> {
    host.lock()
        .unwrap()
        .chats
        .get_mut(&chat)
        .unwrap()
        .stream()
        .subscribers
        .insert(client, true);
    chat_command(host, client, chat, command, None, None)
}

pub(super) fn direct_completion_actor(
    script: &str,
    cwd: &std::path::Path,
    notify: impl Fn(Update) + Send + Sync + 'static,
) -> (Handle, chat::Launch) {
    let recipe = LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), script.into()],
        working_directory: cwd.into(),
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    };
    let spec = ProcessSpec::from(&recipe);
    let mut initial = Step::default();
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let handle = Handle::start(
        spec,
        Box::new(Echo::default()),
        initial,
        store,
        None,
        notify,
    )
    .unwrap();
    (
        handle,
        chat::Launch {
            provider: Provider::Claude,
            recipe,
            session_id: None,
            draft_model: None,
        },
    )
}

#[test]
fn a_keyed_send_is_refused_when_its_ledger_or_registry_is_unavailable() {
    use crate::chat::{failure::delivery::DELIVERY_NOT_SENT, runtime::Deliveries};
    use std::sync::Mutex;

    let directory = tempfile::tempdir().unwrap();
    let host = completion_wake_host();
    let chat = TerminalId::new();
    let client = 1;
    let (handle, launch) = direct_completion_actor("exec /bin/cat", directory.path(), |_| {});
    completion_wake_record(&host, chat, uuid::Uuid::new_v4(), handle.clone(), launch);
    let registry =
        super::super::model::Registry::at(&directory.path().join("registry.sqlite3")).unwrap();
    {
        let mut state = host.lock().unwrap();
        state
            .chats
            .get_mut(&chat)
            .unwrap()
            .stream()
            .subscribers
            .insert(client, false);
        let instance = state.chats[&chat].execution_instance();
        let work = state.chat_work(chat, instance);
        state.idle_adoptions.insert(chat, work);
        state
            .services
            .set_execution_registry(Some(Arc::new(Mutex::new(registry))));
    }

    let send = || {
        chat_command(
            &host,
            client,
            chat,
            Command::Compact,
            Some(uuid::Uuid::new_v4()),
            None,
        )
    };
    assert_eq!(send().unwrap_err(), unavailable(DELIVERY_NOT_SENT));
    assert!(host.lock().unwrap().idle_adoptions[&chat].is_idle());

    {
        host.services()
            .set_chat_deliveries(Some(Arc::new(Deliveries::in_memory().unwrap())));
        let state = host.lock().unwrap();
        state.services.set_execution_registry(None);
    }
    assert_eq!(send().unwrap_err(), unavailable(DELIVERY_NOT_SENT));
    assert!(host.lock().unwrap().idle_adoptions[&chat].is_idle());
    handle.close().unwrap();
}

/// The person's Stop stands until a message of theirs is taken.
#[test]
fn only_what_the_person_writes_lifts_their_stop() {
    use crate::host::unfinished;

    let directory = tempfile::tempdir().unwrap();
    let host = completion_wake_host();
    let chat = TerminalId::new();
    let (handle, launch) = direct_completion_actor("exec /bin/cat", directory.path(), |_| {});
    completion_wake_record(&host, chat, uuid::Uuid::new_v4(), handle.clone(), launch);
    let (chats, _writer) = unfinished::Handle::at(&directory.path().join("chats.sqlite3")).unwrap();
    host.services().set_unfinished(Some(chats));
    let registry =
        super::super::model::Registry::at(&directory.path().join("registry.sqlite3")).unwrap();
    let halted = || unfinished::is_halted(&host, &registry, chat).unwrap();

    let _ = attached_command(&host, 1, chat, Command::Interrupt);
    assert_eq!(halted(), Some(true));
    unfinished::turn_started(&host, chat, 1);
    assert_eq!(halted(), Some(true));
    let prompt = Command::Prompt {
        text: "Go on".into(),
        mode: crate::chat::PromptMode::Send,
        attachments: Vec::new(),
    };
    attached_command(&host, 1, chat, prompt).unwrap();
    assert_eq!(halted(), Some(false));

    // Send now lets go what a Stop held back, so it is their word too.
    let _ = attached_command(&host, 1, chat, Command::Interrupt);
    assert_eq!(halted(), Some(true));
    attached_command(&host, 1, chat, Command::SendQueuedNow).unwrap();
    assert_eq!(halted(), Some(false));
    handle.close().unwrap();
}

/// A prompt answered aside lifts a Stop only once the provider accepts it,
/// not while pending, not when refused, and never for a newer Stop.
#[test]
fn unanswered_prompt_lifts_stop_only_when_accepted() {
    use crate::{
        chat::runtime::Deliveries,
        host::unfinished::{self, Who, tests::on_disk},
    };
    use std::sync::mpsc;

    struct GateAdapter {
        gate: mpsc::Receiver<Result<(), String>>,
    }

    impl Adapter for GateAdapter {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }

        fn command(&mut self, command: Command) -> Result<Step, String> {
            match command {
                Command::Prompt { .. } => {
                    self.gate.recv().unwrap()?;
                    Ok(Step::default())
                }
                // Closing the chat waits for its turn to stop.
                Command::Interrupt => Ok(Step {
                    events: vec![Event::Status {
                        busy: false,
                        detail: String::new(),
                    }],
                    ..Step::default()
                }),
                _ => Ok(Step::default()),
            }
        }

        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let host = completion_wake_host();
    let chat = TerminalId::new();
    let (send_answer, gate) = mpsc::channel();
    let recipe = LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "exec /bin/cat".into()],
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    };
    let spec = ProcessSpec::from(&recipe);
    let mut initial = Step::default();
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let handle = Handle::start(
        spec,
        Box::new(GateAdapter { gate }),
        initial,
        store,
        None,
        |_| {},
    )
    .unwrap();
    let launch = chat::Launch {
        provider: Provider::Omp,
        recipe,
        session_id: None,
        draft_model: None,
    };
    completion_wake_record(&host, chat, uuid::Uuid::new_v4(), handle.clone(), launch);
    host.lock()
        .unwrap()
        .chats
        .get_mut(&chat)
        .unwrap()
        .stream()
        .subscribers
        .insert(1, true);
    let chats_path = directory.path().join("chats.sqlite3");
    let (chats, _writer) = unfinished::Handle::at(&chats_path).unwrap();
    host.services().set_unfinished(Some(chats));
    host.services()
        .set_chat_deliveries(Some(Arc::new(Deliveries::in_memory().unwrap())));
    let registry = Arc::new(Mutex::new(
        super::super::model::Registry::at(&directory.path().join("registry.sqlite3")).unwrap(),
    ));
    host.services()
        .set_execution_registry(Some(Arc::clone(&registry)));

    let halted = || unfinished::is_halted(&host, &registry.lock().unwrap(), chat).unwrap();
    let prompt = Command::Prompt {
        text: "Go on".into(),
        mode: crate::chat::PromptMode::Send,
        attachments: Vec::new(),
    };

    let send = || match begin_chat_command(
        &host,
        1,
        chat,
        prompt.clone(),
        Some(uuid::Uuid::new_v4()),
        None,
    )
    .unwrap()
    {
        Begun::Unanswered(unanswered) => unanswered,
        Begun::Done(response) => panic!("expected unanswered delivery, got {response:?}"),
    };

    attached_command(&host, 1, chat, Command::Interrupt).unwrap();
    assert_eq!(halted(), Some(true));
    assert_eq!(on_disk(&chats_path, "halted"), 1);

    // Pending -> Refused: Stop stays intact both while pending and after refusal.
    let unanswered = send();
    assert_eq!(halted(), Some(true));
    assert_eq!(on_disk(&chats_path, "halted"), 1);
    send_answer.send(Err("busy".into())).unwrap();
    let error = unanswered.settle().unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::NotAdmitted);
    assert_eq!(halted(), Some(true));
    assert_eq!(on_disk(&chats_path, "halted"), 1);

    // Pending -> Accepted: Stop stays intact while pending, then lifts on Ok(()).
    let unanswered = send();
    assert_eq!(halted(), Some(true));
    send_answer.send(Ok(())).unwrap();
    assert_eq!(unanswered.settle().unwrap(), ServerResponse::Accepted);
    assert_eq!(halted(), Some(false));
    assert_eq!(on_disk(&chats_path, "halted"), 0);

    // A Stop pressed while the prompt is still unanswered is not lifted when
    // that prompt is later accepted.
    let unanswered = send();
    unfinished::interrupted(&host, chat, Who::Person);
    assert_eq!(halted(), Some(true));
    send_answer.send(Ok(())).unwrap();
    assert_eq!(unanswered.settle().unwrap(), ServerResponse::Accepted);
    assert_eq!(halted(), Some(true));
    assert_eq!(on_disk(&chats_path, "halted"), 1);

    handle.close().unwrap();
}

fn completion_wait_until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "completion fixture did not advance"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

/// An agent that takes one prompt, never answers it, and exits when stopped.
fn exited_acp_launch(directory: &std::path::Path) -> chat::Launch {
    use std::{fs, os::unix::fs::PermissionsExt};

    fs::write(directory.join(".cagents-fixture-root"), "").unwrap();
    fs::create_dir(directory.join("lib")).unwrap();
    fs::write(
        directory.join("lib/fixture-home.sh"),
        include_str!("../../../../../tests/fixtures/lib/fixture-home.sh"),
    )
    .unwrap();
    let provider = directory.join("agy");
    fs::write(
        &provider,
        include_str!("../../../../../tests/fixtures/exited-acp-queue.sh"),
    )
    .unwrap();
    fs::set_permissions(&provider, PermissionsExt::from_mode(0o700)).unwrap();
    chat::Launch {
        provider: Provider::Antigravity,
        session_id: None,
        recipe: LaunchRecipe {
            program: provider.to_string_lossy().into_owned(),
            arguments: Vec::new(),
            working_directory: directory.into(),
            environment: BTreeMap::from([("HOME".into(), directory.to_str().unwrap().into())]),
            unset_environment: Default::default(),
        },
        draft_model: None,
    }
}

/// How the save of what an agent exited holding goes.
#[derive(Clone, Copy, PartialEq)]
enum EndedSave {
    Written,
    /// A window already had the drafts as the exit was announced.
    Returned,
    Refused,
}

/// Exits an agent holding a draft while the daemon stands at the moment
/// before the exit is announced, then restarts the daemon's archive.
fn assert_ended_queue(save: EndedSave) {
    use crate::{chat::PromptMode, test_timing::EVENTUALLY};
    use std::fs;

    let directory = tempfile::tempdir().unwrap();
    let launch = exited_acp_launch(directory.path());
    let host = completion_wake_host();
    let boot = host.proof().boot_id.clone();
    let runtime = directory.path().join("runtime");
    if save == EndedSave::Refused {
        fs::File::create(&runtime).unwrap();
    } else {
        crate::secure_file::prepare_private_directory(&runtime).unwrap();
    }
    host.lock()
        .unwrap()
        .exited_queue_archive
        .replace(Arc::new(queue_transfer::Archive::new(
            &runtime,
            boot.clone(),
        )));

    let id = TerminalId::new();
    let execution = uuid::Uuid::new_v4();
    let weak = Arc::downgrade(&host);
    let (saved, ended) = std::sync::mpsc::channel();
    let (announce, announced) = std::sync::mpsc::channel::<()>();
    let announced = std::sync::Mutex::new(announced);
    let (spec, mut adapter) = chat::protocol::create(&launch).unwrap();
    let mut initial = adapter.initialize().unwrap();
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let handle = Handle::start(spec, adapter, initial, store, None, move |update| {
        let holds = matches!(update, Update::QueueEnded);
        changed_owned(&weak, id, execution, update);
        if holds {
            let _ = saved.send(());
            let _ = announced.lock().unwrap().recv_timeout(EVENTUALLY);
        }
    })
    .unwrap();
    let original = completion_wake_record(&host, id, execution, handle.clone(), launch);
    let client = 17;
    host.lock().unwrap().chats[&id]
        .stream()
        .subscribers
        .insert(client, false);
    completion_wait_until(|| handle.is_ready());
    let prompt = |text: &str, mode| {
        handle
            .command(Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode,
            })
            .unwrap();
    };
    prompt("Hold the current turn open", PromptMode::Send);
    completion_wait_until(|| directory.path().join("received-prompt").is_file());
    let text = "x".repeat(chat::QueuedMessage::PREVIEW_BYTES + 4096);
    prompt(&text, PromptMode::Queue);
    let queued = handle.snapshot(None).unwrap().queued_messages;
    handle.command(Command::Interrupt).unwrap();

    ended.recv_timeout(EVENTUALLY).unwrap();
    assert!(!handle.snapshot(None).unwrap().exited);
    assert!(!handle.is_completed());
    // What a daemon started after a crash at this moment would give back.
    let after_crash = || queue_transfer::Archive::new(&runtime, boot.clone());
    let saved_text = |archive: &queue_transfer::Archive, source: &Session| match archive
        .read(source, Some(execution))
        .unwrap()
    {
        queue_transfer::ReceiptLookup::Found(bytes) => {
            let queue: chat::ExitedQueue = postcard::from_bytes(&bytes).unwrap();
            assert_eq!(queue.messages.len(), 1);
            assert_eq!(queue.messages[0].id, queued[0].id);
            Some(queue.messages[0].text.clone())
        }
        _ => None,
    };
    if save != EndedSave::Refused {
        assert_eq!(saved_text(&after_crash(), &original), Some(text.clone()));
    }
    if save == EndedSave::Returned {
        commit_completed_queue(&host, &original, vec![queued[0].id.clone()]).unwrap();
        assert_eq!(saved_text(&after_crash(), &original), None);
    }
    announce.send(()).unwrap();
    completion_wait_until(|| handle.is_completed());
    assert!(handle.snapshot(None).unwrap().exited);
    assert_eq!(handle.exited_recovery_queue().unwrap()[0].text, text);

    if save == EndedSave::Refused {
        fs::remove_file(&runtime).unwrap();
        crate::secure_file::prepare_private_directory(&runtime).unwrap();
    }
    if save == EndedSave::Returned {
        assert!(
            completed_queue_page(&host, client, &original, Some(execution))
                .unwrap()
                .is_none(),
            "a returned draft must not be offered again"
        );
    }
    // Closing saves what was refused, and nothing twice.
    assert!(matches!(
        process(&host, client, ClientRequest::ChatClose { chat_id: id }).unwrap(),
        ServerResponse::ChatClosed { chat_id, .. } if chat_id == id
    ));
    let restarted = after_crash();
    if save == EndedSave::Returned {
        assert_eq!(saved_text(&restarted, &original), None);
        return;
    }
    assert_eq!(saved_text(&restarted, &original), Some(text));
    restarted
        .commit(
            &original,
            None,
            chat::exited_queue_fingerprint([queued[0].id.as_str()]),
        )
        .unwrap();
    assert_eq!(saved_text(&after_crash(), &original), None);
}

#[test]
fn an_exit_saves_its_held_drafts_before_it_is_announced() {
    if !isolated_chat_case("CAGENTS_ENDED_QUEUE_SAVED_CASE") {
        assert_ended_queue(EndedSave::Written);
    }
}

#[test]
fn drafts_returned_as_an_exit_is_announced_are_not_offered_again() {
    if !isolated_chat_case("CAGENTS_ENDED_QUEUE_RETURNED_CASE") {
        assert_ended_queue(EndedSave::Returned);
    }
}

#[test]
fn an_exit_whose_drafts_cannot_be_saved_is_announced_and_keeps_them() {
    if !isolated_chat_case("CAGENTS_ENDED_QUEUE_REFUSED_CASE") {
        assert_ended_queue(EndedSave::Refused);
    }
}

#[test]
fn close_archives_an_acp_queue_published_during_teardown_and_retries_storage_failure() {
    use crate::{chat::PromptMode, terminal_ipc::ProtocolErrorCode};
    use std::fs;

    if isolated_chat_case("CAGENTS_CLOSE_LATE_ACP_QUEUE_CASE") {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let launch = exited_acp_launch(directory.path());
    let (spec, mut adapter) = chat::protocol::create(&launch).unwrap();
    let mut initial = adapter.initialize().unwrap();
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let handle = Handle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    let host = completion_wake_host();
    let id = TerminalId::new();
    let execution = uuid::Uuid::new_v4();
    let original = completion_wake_record(&host, id, execution, handle.clone(), launch);
    let client = 17;
    host.lock()
        .unwrap()
        .chats
        .get_mut(&id)
        .unwrap()
        .stream()
        .subscribers
        .insert(client, false);
    completion_wait_until(|| handle.is_ready());

    handle
        .command(Command::Prompt {
            text: "Hold the current turn open until Close".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        })
        .unwrap();
    completion_wait_until(|| directory.path().join("received-prompt").is_file());
    let text = "x".repeat(chat::QueuedMessage::PREVIEW_BYTES + 4096);
    handle
        .command(Command::Prompt {
            text: text.clone(),
            attachments: Vec::new(),
            mode: PromptMode::Queue,
        })
        .unwrap();
    let queued = handle.snapshot(None).unwrap().queued_messages;
    assert_eq!(queued.len(), 1);
    assert!(!queued[0].editable);
    assert!(!handle.is_completed());

    // Refuse publication of the archive on the first attempt. This is the
    // isolated child's own runtime directory, never the user's running daemon.
    let runtime = crate::daemon::RuntimePaths::discover().unwrap().directory;
    {
        let state = host.lock().unwrap();
        state
            .exited_queue_archive
            .replace(Arc::new(queue_transfer::Archive::new(
                &runtime,
                state.proof().boot_id.clone(),
            )));
    }
    let saved = runtime.with_extension("archive-test-saved");
    let had_runtime = runtime.exists();
    if had_runtime {
        fs::rename(&runtime, &saved).unwrap();
    }
    fs::File::create(&runtime).unwrap();
    let close = || process(&host, client, ClientRequest::ChatClose { chat_id: id });
    let error = close().unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(error.retryable);
    assert!(
        error
            .message
            .contains("Could not retain ended provider input")
    );
    assert!(directory.path().join("received-close").is_file());
    assert!(handle.is_completed());
    assert_eq!(handle.exited_recovery_queue().unwrap()[0].text, text);
    let current = {
        let state = host.lock().unwrap();
        assert!(state.chat_close_reservations.is_empty());
        state.chats[&id].current_session()
    };
    assert_eq!(
        current.launch.session_id.as_deref(),
        Some("ended-acp-conversation")
    );

    fs::remove_file(&runtime).unwrap();
    if had_runtime {
        fs::rename(saved, &runtime).unwrap();
    } else {
        crate::secure_file::prepare_private_directory(&runtime).unwrap();
    }
    assert!(matches!(close().unwrap(),
        ServerResponse::ChatClosed { chat_id, .. } if chat_id == id));
    assert!(!host.lock().unwrap().chats.contains_key(&id));

    // A later connection need not have received Close or the original wake.
    for source in [original, current] {
        let reply = process(
            &host,
            18,
            ClientRequest::ChatReadExitedQueue {
                source,
                execution: Some(execution),
            },
        )
        .unwrap();
        let ServerResponse::ChatExitedQueue {
            source,
            queued: Some(page),
        } = reply
        else {
            panic!("missing exact recovery queue {reply:?}");
        };
        assert_eq!(source, id);
        assert_eq!(page.offset, 0);
        assert_eq!(page.total as usize, page.bytes.len());
        let recovered: chat::ExitedQueue = postcard::from_bytes(&page.bytes).unwrap();
        assert_eq!(recovered.messages.len(), 1);
        assert_eq!(recovered.messages[0].id, queued[0].id);
        assert!(recovered.messages[0].editable);
        assert_eq!(recovered.messages[0].text, text);
    }
}

#[test]
fn mobile_inventory_and_conversation_watches_see_provider_completion() {
    use crate::terminal_ipc::MobileWatch;

    let directory = tempfile::tempdir().unwrap();
    let host = completion_wake_host();
    let id = TerminalId::new();
    let weak = Arc::downgrade(&host);
    let (handle, launch) = direct_completion_actor(
        "IFS= read -r line; printf '{}\n'",
        directory.path(),
        move |update| changed(&weak, id, update),
    );
    completion_wake_record(&host, id, uuid::Uuid::new_v4(), handle.clone(), launch);
    let (overview, conversation) = {
        let mut state = host.lock().unwrap();
        let overview = state.register_client(1);
        let conversation = state.register_client(2);
        state
            .chats
            .get_mut(&id)
            .unwrap()
            .stream()
            .subscribers
            .insert(2, true);
        state.watch_mobile(1, MobileWatch::Sessions).unwrap();
        state
            .watch_mobile(2, MobileWatch::Conversation(id))
            .unwrap();
        (overview, conversation)
    };
    handle.close().unwrap();
    assert!(host.lock().unwrap().chats.contains_key(&id));
    for (queue, topic) in [
        (overview, MobileWatch::Sessions),
        (conversation, MobileWatch::Conversation(id)),
    ] {
        queue.close_after_drain();
        assert!(std::iter::from_fn(|| queue.pop()).any(|frame|
            matches!(frame.into_message(), ServerMessage::MobileChanged { topic: actual } if actual == topic)));
    }
}

#[test]
fn hidden_completion_wakes_parked_daemon_after_rearm_is_consumed_and_fences_old_owners() {
    if isolated_chat_case("CAGENTS_LOCAL_COMPLETION_WAKE_CASE") {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let listener_path = directory.path().join("idle.sock");
    let listener = crate::descriptor::bind(&listener_path).unwrap();
    let host = completion_wake_host();
    let id = TerminalId::new();
    let instance = uuid::Uuid::new_v4();
    let weak = Arc::downgrade(&host);
    let (updates, received) = std::sync::mpsc::channel();
    let (handle, launch) = direct_completion_actor(
        "printf '{}\\n'; IFS= read -r line; printf '{}\\n'",
        directory.path(),
        move |update| {
            let completed = weak.upgrade().is_some_and(|host| {
                host.lock()
                    .unwrap()
                    .chats
                    .get(&id)
                    .is_some_and(|record| record.handle().is_completed())
            });
            let observed = matches!(update, Update::Observed { .. });
            changed_owned(&weak, id, instance, update);
            if observed {
                let _ = updates.send(completed);
            }
        },
    );
    completion_wake_record(&host, id, instance, handle.clone(), launch);
    handle.set_visible(false);
    // A real provider frame consumed the initial one-shot observation.
    assert!(!received.recv_timeout(Duration::from_secs(5)).unwrap());
    assert!(!handle.is_completed() && handle.owns_work());
    assert!(
        host.lock().unwrap().chats[&id]
            .stream()
            .subscribers
            .is_empty()
    );
    crate::daemon::wake();
    crate::daemon::wait_for_activity(&listener).unwrap(); // drain setup only
    let parked = listener.try_clone().unwrap();
    let (done, returned) = std::sync::mpsc::channel();
    let waiter = thread::spawn(move || {
        done.send(crate::daemon::wait_for_activity(&parked))
            .unwrap();
    });
    assert!(matches!(
        returned.recv_timeout(Duration::from_millis(40)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    ));
    changed_owned(
        &Arc::downgrade(&host),
        id,
        instance,
        Update::Observed { generation: 0 },
    );
    assert!(
        matches!(
            returned.recv_timeout(Duration::from_millis(40)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ),
        "a still-owned actor is not completion"
    );
    // This wakes only the actor's own command pipe, not the daemon listener.
    handle.command(Command::Refresh).unwrap();
    let result = returned.recv_timeout(Duration::from_secs(5));
    if result.is_err() {
        // Bounded fixture cleanup must not disguise the missing product wake.
        let _ = std::os::unix::net::UnixStream::connect(&listener_path);
    }
    waiter.join().unwrap();
    result
        .expect("completion did not wake parked daemon")
        .unwrap();
    completion_wait_until(|| handle.is_completed());
    handle.close().unwrap();
    let post = received.try_iter().filter(|completed| *completed).count();
    assert_eq!(
        post, 1,
        "exactly one local post-completion observation is forced"
    );
    assert!(!handle.owns_work());

    // A genuinely different, completed actor reuses this pane ID. Without
    // the instance fence, the retired callback would wake on its state.
    let (replacement, launch) = direct_completion_actor("printf '{}\\n'", directory.path(), |_| {});
    completion_wait_until(|| replacement.is_completed());
    replacement.close().unwrap();
    let replacement_instance = uuid::Uuid::new_v4();
    completion_wake_record(&host, id, replacement_instance, replacement.clone(), launch);
    crate::daemon::wake();
    crate::daemon::wait_for_activity(&listener).unwrap();
    let parked = listener.try_clone().unwrap();
    let (done, returned) = std::sync::mpsc::channel();
    let waiter = thread::spawn(move || {
        done.send(crate::daemon::wait_for_activity(&parked))
            .unwrap();
    });
    changed_owned(
        &Arc::downgrade(&host),
        id,
        instance,
        Update::Observed {
            generation: u64::MAX,
        },
    );
    assert!(
        matches!(
            returned.recv_timeout(Duration::from_millis(40)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ),
        "retired instance woke for replacement"
    );
    let (failed, launch) =
        direct_completion_actor("printf 'not-json\\n'", directory.path(), |_| {});
    completion_wait_until(|| failed.is_completed());
    assert!(failed.failure().is_some() && failed.owns_work());
    let failed_instance = uuid::Uuid::new_v4();
    completion_wake_record(&host, id, failed_instance, failed.clone(), launch);
    host.lock().unwrap().install_model(
        super::super::model::Registry::at(&directory.path().join("registry.sqlite3")).unwrap(),
    );
    let courier = super::super::agent_execution::mailbox::Courier::start(&host).unwrap();
    courier.wait_for_scan(0);
    changed_owned(
        &Arc::downgrade(&host),
        id,
        failed_instance,
        Update::Observed {
            generation: u64::MAX,
        },
    );
    assert!(
        matches!(
            returned.recv_timeout(Duration::from_millis(40)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ),
        "failed owner announced released work"
    );
    courier.wait_for_scan(1); // Completion nevertheless changes the live mailbox directory.
    let _client = std::os::unix::net::UnixStream::connect(&listener_path).unwrap();
    returned
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    waiter.join().unwrap();
    failed.close().unwrap();
    host.lock().unwrap().chats.clear();
}

#[test]
fn retained_hidden_completion_forwards_final_metadata_and_wakes_parked_daemon() {
    if isolated_chat_case("CAGENTS_RETAINED_COMPLETION_WAKE_CASE") {
        return;
    }
    use std::io::Write;
    use std::os::unix::{
        ffi::OsStrExt,
        fs::{OpenOptionsExt, PermissionsExt},
    };
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("claude");
    std::fs::create_dir(&home).unwrap();
    let gate = directory.path().join("finish");
    let gate_path = std::ffi::CString::new(gate.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(gate_path.as_ptr(), 0o600) }, 0);
    let provider = directory.path().join("claude-fixture");
    std::fs::write(&provider, r#"#!/bin/sh
for arg in "$@"; do
    case "$arg" in --session-id=*) session=${arg#--session-id=} ;; esac
done
IFS= read -r frame || exit 2
id=${frame#*\"request_id\":\"}
id=${id%%\"*}
printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"current_permission_mode":"default"}}}\n' "$id"
printf '{"type":"system","subtype":"init","session_id":"%s"}\n' "$session"
IFS= read -r finish < finish
"#).unwrap();
    std::fs::set_permissions(&provider, std::fs::Permissions::from_mode(0o700)).unwrap();
    let host = completion_wake_host();
    // Semantic close commits the genuine helper journal and retirement;
    // the wake-only bare Host fixture does not install that durable store.
    host.lock().unwrap().install_model(
        super::super::model::Registry::at(&directory.path().join("registry.sqlite3")).unwrap(),
    );
    let proof = host.lock().unwrap().proof().clone();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let id = TerminalId::new();
    let source = Session {
        id,
        proof: Some(proof),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
        launch: chat::Launch {
            provider: Provider::Claude,
            session_id: None,
            recipe: LaunchRecipe {
                program: provider.to_string_lossy().into_owned(),
                arguments: Vec::new(),
                working_directory: directory.path().into(),
                environment: BTreeMap::from([
                    (
                        "HOME".into(),
                        directory.path().to_string_lossy().into_owned(),
                    ),
                    (
                        "CLAUDE_CONFIG_DIR".into(),
                        home.to_string_lossy().into_owned(),
                    ),
                ]),
                unset_environment: Default::default(),
            },
            draft_model: None,
        },
    };
    let (spec, adapter) = chat::protocol::create(&source.launch).unwrap();
    let prepared = chat::protocol::Prepared::of(&source.launch, adapter.as_ref()).unwrap();
    let weak = Arc::downgrade(&host);
    let owner = Arc::new(std::sync::OnceLock::new());
    let callback_owner = owner.clone();
    let handle = Handle::start_remote_owned(
        spec,
        source.clone(),
        prepared,
        BTreeMap::new(),
        Vec::new(),
        move |update| {
            if let Some(instance) = callback_owner.get() {
                changed_owned(&weak, id, *instance, update);
            }
        },
    )
    .unwrap();
    // Use the production authenticated publication boundary: it records
    // pending ownership before installation starts the provider, then
    // promotes the exact confirmed helper/source before exposing input.
    let retained = [crate::agent_execution::HostedSession::Chat(source.clone())];
    let source = retained_actor::publish_authenticated_source(
        &host,
        &handle,
        source,
        &retained,
        None,
        None,
        retained_actor::Publication::Install,
    )
    .unwrap();
    let identity = handle.actor_identity().unwrap();
    let registry = super::super::agent_execution::registry(&host).unwrap();
    let registered = registry
        .lock()
        .unwrap()
        .native_actor_ownership(identity.instance)
        .unwrap()
        .expect("production publication must retain exact durable ownership");
    assert!(!registered.is_pending());
    assert_eq!(registered.owner(), &identity.record);
    assert_eq!(registered.source(), &source);
    assert_eq!(registered.scope(), handle.launch_account_scope());
    owner.set(identity.instance).unwrap();
    host.lock().unwrap().chats.insert(id, {
        let __exec_instance = identity.instance;
        let __session = source.clone();
        let __handle = handle.clone();
        let __stream = crate::host::chat::presentation::ChatStream::shared(
            __handle.clone(),
            __exec_instance,
            &__session,
            BTreeMap::new(),
            BTreeMap::new(),
        );
        Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: false,
            stream: __stream,
        }
    });
    handle.set_visible(false);
    completion_wait_until(|| handle.snapshot(None).is_some_and(|snapshot| snapshot.ready));
    // No subscriber acknowledges/rearms this initial observation. The real
    // helper proxy must still publish final completed/owns_work metadata.
    assert!(!handle.is_completed() && handle.owns_work());
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut finish = loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&gate)
        {
            Ok(file) => break file,
            Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("{error}"),
        }
    };
    let listener_path = directory.path().join("idle.sock");
    let listener = crate::descriptor::bind(&listener_path).unwrap();
    crate::daemon::wake();
    crate::daemon::wait_for_activity(&listener).unwrap();
    let parked = listener.try_clone().unwrap();
    let (done, returned) = std::sync::mpsc::channel();
    let waiter = thread::spawn(move || {
        done.send(crate::daemon::wait_for_activity(&parked))
            .unwrap();
    });
    changed_owned(
        &Arc::downgrade(&host),
        id,
        identity.instance,
        Update::Observed { generation: 0 },
    );
    assert!(
        matches!(
            returned.recv_timeout(Duration::from_millis(60)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ),
        "live retained owner woke as completion"
    );
    finish.write_all(b"finish\n").unwrap();
    drop(finish);
    let result = returned.recv_timeout(Duration::from_secs(5));
    if result.is_err() {
        let _ = std::os::unix::net::UnixStream::connect(&listener_path);
    }
    waiter.join().unwrap();
    result
        .expect("real retained completion did not wake daemon")
        .unwrap();
    assert!(handle.is_completed() && !handle.owns_work());
    assert!(
        !identity.record.root.is_current(),
        "original provider cleanup must precede wake"
    );
    handle.close().unwrap();
    // Use the existing semantic commit-before-retirement path, never ACK
    // discarded outcomes merely to make this fixture exit.
    retained_actor::finish_close(&host, &handle, &source).unwrap();
    let registry = super::super::agent_execution::registry(&host).unwrap();
    let retired = registry
        .lock()
        .unwrap()
        .native_actor_retirement(identity.instance)
        .unwrap()
        .expect("exact helper semantic retirement must be durably committed");
    assert_eq!(retired.actor(), identity.instance);
    assert_eq!(retired.owner(), &identity.record);
    assert_eq!(retired.source().id, source.id);
    // The retirement receipt can precede the startup reaper consuming the
    // original helper's zombie. Observe that exact incarnation disappearing.
    assert!(
        identity.record.holder.reaped(),
        "real helper was not retired"
    );
    host.lock().unwrap().chats.clear();
}

#[test]
fn only_detaching_the_last_visible_chat_subscriber_wakes_the_actor() {
    let (handle, _other_attachment) = Handle::fixture_remote_attachment_pair();
    let identity = handle.actor_identity().unwrap();
    let proof = HostSessionProof {
        host_session_id: "visibility-host".into(),
        boot_id: "visibility-boot".into(),
        host_incarnation: "visibility-incarnation".into(),
    };
    let chat_id = identity.record.terminal;
    let mut state = HostState::new(proof.clone());
    for client in 1..=5 {
        state.register_client(client);
    }
    state.chats.insert(chat_id, {
        let __exec_instance = identity.instance;
        let __session = Session {
            id: chat_id,
            launch: chat::Launch {
                provider: Provider::Claude,
                recipe: LaunchRecipe::shell("/".into()).unwrap(),
                session_id: None,
                draft_model: None,
            },
            proof: Some(proof),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
        };
        let __handle = handle.clone();
        let __stream = crate::host::chat::presentation::ChatStream::shared(
            __handle.clone(),
            __exec_instance,
            &__session,
            BTreeMap::from([(1, true), (2, true), (3, false), (5, false)]),
            BTreeMap::from([
                (1, Observation::default()),
                (2, Observation::default()),
                (3, Observation::default()),
                (5, Observation::default()),
            ]),
        );
        Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: false,
            stream: __stream,
        }
    });

    drop(state.unregister_client(4)); // Control connection with no attachment.
    drop(state.unregister_client(3)); // Hidden subscriber.
    assert_eq!(handle.take_pending_visibility_fixture(), None);

    let host = Arc::new(HostLock::new(state));
    process(&host, 1, ClientRequest::ChatDetach { chat_id }).unwrap();
    assert_eq!(handle.take_pending_visibility_fixture(), None);
    let mut state = host.lock().unwrap();
    // The last visible subscriber hides the chat while a hidden one stays.
    drop(state.unregister_client(2));
    assert_eq!(handle.take_pending_visibility_fixture(), Some(false));
    assert_eq!(
        state.chats[&chat_id].stream().subscribers,
        BTreeMap::from([(5, false)])
    );
    assert_eq!(
        state.chats[&chat_id]
            .stream()
            .observations
            .keys()
            .collect::<Vec<_>>(),
        [&5]
    );
}

fn retained_read_fixture() -> (SharedHost, TerminalId, chat::runtime::ScriptedHelper) {
    retained_fixture(LaunchRecipe::shell("/".into()).unwrap())
}

/// A retained Claude conversation launched by `recipe`, which two clients
/// watch, whose helper is a script.
fn retained_fixture(
    recipe: LaunchRecipe,
) -> (SharedHost, TerminalId, chat::runtime::ScriptedHelper) {
    let host = completion_wake_host();
    let chat_id = TerminalId::new();
    let source = Session {
        id: chat_id,
        launch: chat::Launch {
            provider: Provider::Claude,
            recipe,
            session_id: None,
            draft_model: None,
        },
        proof: Some(host.lock().unwrap().proof().clone()),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
    };
    let (handle, helper) = Handle::fixture_scripted(&source, Err("fixture has no account".into()));
    {
        let mut state = host.lock().unwrap();
        state.register_client(1);
        state.register_client(2);
        state.chats.insert(chat_id, {
            let __exec_instance = handle.actor_identity().unwrap().instance;
            let __session = source;
            let __handle = handle;
            let __stream = crate::host::chat::presentation::ChatStream::shared(
                __handle.clone(),
                __exec_instance,
                &__session,
                BTreeMap::from([(1, true), (2, true)]),
                BTreeMap::new(),
            );
            Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream: __stream,
            }
        });
    }
    (host, chat_id, helper)
}

// The helper confirms a new conversation's identity before the proxy thread
// publishes it to the daemon. Preparing in that gap checkpointed no identity,
// and the publication that followed refused the update after preservation
// (#8715).
#[test]
fn update_checkpoints_the_conversation_a_retained_helper_confirmed_before_publishing_it() {
    use crate::upgrade::handoff::Store;

    // Preparation also checks the process-global child reaper.
    if isolated_chat_case("CAGENTS_RETAINED_PREPARE_REFRESH_CASE") {
        return;
    }
    let (host, chat_id, helper) = retained_claude_fixture();
    let handle = host.lock().unwrap().chats[&chat_id].handle();
    let confirmed = uuid::Uuid::new_v4().to_string();
    helper.script.lock().unwrap().confirmed_session = Some(confirmed.clone());
    assert_eq!(handle.confirmed_session_id(), None, "not yet published");

    let directory = tempfile::tempdir().unwrap();
    prepare_retained_update(&host, directory.path()).unwrap();
    assert_checkpointed_conversation(directory.path(), &confirmed);

    // The proxy thread's own publication can still land before preservation.
    handle.refresh_retained_state().unwrap();
    crate::host::state::finish_upgrade(&host).unwrap();
    let ready = Store::open(directory.path())
        .unwrap()
        .load()
        .unwrap()
        .unwrap();
    ready.require_ready().unwrap();
    assert_eq!(
        ready.chats[0].launch.session_id.as_deref(),
        Some(&*confirmed)
    );
    assert_eq!(helper.script.lock().unwrap().calls_of("preserve"), 1);
}

// A helper that cannot report its state leaves preparation to checkpoint the
// conversation the proxy last published, once the refresh budget runs out,
// rather than refuse the update or wait on that helper.
#[test]
fn update_checkpoints_the_published_conversation_when_a_retained_helper_cannot_report() {
    // Preparation also checks the process-global child reaper.
    if isolated_chat_case("CAGENTS_RETAINED_PREPARE_UNREPORTED_CASE") {
        return;
    }
    for refuses in [false, true] {
        let (host, chat_id, helper) = retained_claude_fixture();
        let published = uuid::Uuid::new_v4().to_string();
        host.lock().unwrap().chats[&chat_id]
            .handle()
            .fixture_confirm_session(published.clone());
        // The helper has since confirmed a conversation it cannot report.
        helper.script.lock().unwrap().confirmed_session = Some(uuid::Uuid::new_v4().to_string());
        let held = helper.hold_next_json("state");

        let directory = tempfile::tempdir().unwrap();
        let started = Instant::now();
        thread::scope(|scope| {
            let preparing = scope.spawn(|| prepare_retained_update(&host, directory.path()));
            let reply = held
                .recv_timeout(crate::test_timing::EVENTUALLY)
                .expect("preparation asks the helper for its state");
            // Without its reply the helper refuses; holding it never answers.
            let unanswered = (!refuses).then_some(reply);
            preparing
                .join()
                .unwrap()
                .unwrap_or_else(|error| panic!("refuses {refuses}: {error:?}"));
            if let Some(reply) = unanswered {
                assert!(started.elapsed() >= Duration::from_secs(1));
                // The helper is still waiting: preparation stopped at its own
                // deadline, not at the helper's.
                reply
                    .send(Value::Null)
                    .expect("the helper still holds the state request");
            }
        });
        assert_checkpointed_conversation(directory.path(), &published);
    }
}

/// [`retained_fixture`] launched as Claude, so a confirmed conversation has
/// an exact resume recipe to checkpoint.
fn retained_claude_fixture() -> (SharedHost, TerminalId, chat::runtime::ScriptedHelper) {
    let mut recipe = LaunchRecipe::shell("/".into()).unwrap();
    recipe.program = "claude".into();
    recipe.arguments.clear();
    retained_fixture(recipe)
}

/// Prepares an update of `host` that checkpoints into `directory`.
fn prepare_retained_update(
    host: &SharedHost,
    directory: &std::path::Path,
) -> Result<(u64, u64), crate::terminal_ipc::ProtocolError> {
    let capability = host
        .lock()
        .unwrap()
        .shutdown_preflight(Instant::now())
        .unwrap()
        .capability;
    crate::host::state::prepare_upgrade_with(host, capability, || {
        crate::upgrade::handoff::Store::open(directory)
    })
}

/// The prepared checkpoint in `directory` holds one conversation, `confirmed`.
fn assert_checkpointed_conversation(directory: &std::path::Path, confirmed: &str) {
    let prepared = crate::upgrade::handoff::Store::open(directory)
        .unwrap()
        .load()
        .unwrap()
        .unwrap();
    let [chat] = prepared.chats.as_slice() else {
        panic!("one retained conversation is checkpointed");
    };
    assert_eq!(chat.source.launch.session_id.as_deref(), Some(confirmed));
    assert_eq!(chat.launch.session_id.as_deref(), Some(confirmed));
}

fn assert_shutdown_preflight_admitted(host: &SharedHost) {
    use crate::terminal_ipc::{SHUTDOWN_VERSION, ShutdownOperation};

    let (preflight, _, _) = super::super::client::process_request(
        host,
        2,
        ClientRequest::ShutdownV1 {
            version: SHUTDOWN_VERSION,
            operation: ShutdownOperation::Preflight,
        },
    )
    .expect("shutdown preflight should be admitted before the retained helper replies");
    assert!(matches!(preflight, ServerResponse::ShutdownPreflight(_)));
}

#[test]
fn chat_read_releases_admission_while_retained_presentation_waits() {
    use crate::host::client::process_request;

    // Shutdown preflight also checks the process-global child reaper.
    if isolated_chat_case("CAGENTS_CHAT_READ_PREFLIGHT_CASE") {
        return;
    }
    let (host, chat_id, helper) = retained_read_fixture();

    for hide_during_read in [false, true] {
        let pending = helper.hold_next_presentation();
        thread::scope(|scope| {
            let read = scope.spawn(|| {
                process_request(
                    &host,
                    1,
                    ClientRequest::ChatRead {
                        chat_id,
                        after_generation: None,
                    },
                )
            });
            let reply = pending
                .recv_timeout(crate::test_timing::EVENTUALLY)
                .expect("the retained helper should receive the transcript request");
            assert_shutdown_preflight_admitted(&host);
            assert!(!read.is_finished());
            if hide_during_read {
                process_request(
                    &host,
                    1,
                    ClientRequest::ChatVisibility {
                        chat_id,
                        visible: false,
                    },
                )
                .unwrap();
            } else {
                // The helper can serve another connection while the transcript
                // is paused. The production transport gives each its own read.
                let pending = helper.hold_next_json("file_query");
                let files = scope.spawn(|| {
                    process_request(
                        &host,
                        2,
                        ClientRequest::ChatCommand {
                            chat_id,
                            command: Command::LoadFileChanges {
                                request_id: 1,
                                after: None,
                            },
                        },
                    )
                });
                let summary = chat::FileChangesSummary {
                    request_id: 1,
                    ..Default::default()
                };
                pending
                    .recv_timeout(crate::test_timing::EVENTUALLY)
                    .expect("the helper should serve file queries while the transcript waits")
                    .send(json!(chat::FileChangeReply::Files(summary.clone())))
                    .unwrap();
                assert!(matches!(
                    files.join().unwrap().unwrap().0,
                    ServerResponse::ChatFileChanges { chat_id: id, summary: reply }
                        if id == chat_id && reply == summary
                ));
                assert!(!read.is_finished());
            }
            reply
                .send(ServerResponse::ChatSnapshot {
                    chat_id,
                    snapshot: Some(chat::Snapshot {
                        generation: 7,
                        ..Default::default()
                    }),
                })
                .unwrap();
            let read = read.join().unwrap();
            if hide_during_read {
                let failure = read.expect_err("a hidden subscriber should receive no transcript");
                assert_eq!(failure.code, ProtocolErrorCode::InvalidRequest);
                assert!(failure.message.contains("attachment changed"));
            } else {
                assert!(matches!(
                    read.unwrap().0,
                    ServerResponse::ChatSnapshot {
                        chat_id: id,
                        snapshot: Some(snapshot),
                    } if id == chat_id && snapshot.generation == 7
                ));
            }
        });
    }
}

fn retained_cache_reads(
    chat_id: TerminalId,
) -> [(Command, &'static str, Value, ServerResponse); 3] {
    let summary = chat::FileChangesSummary {
        request_id: 1,
        ..Default::default()
    };
    let patches = chat::FileChangePage {
        request_id: 2,
        key: chat::FileChangeKey {
            source: chat::FileChangeSource::Conversation,
            path: "src/main.rs".into(),
        },
        revision: 3,
        patches: Vec::new(),
        next: None,
        error: None,
    };
    let copy = chat::TextCopyPage {
        source: chat::TextCopySource {
            cache: uuid::Uuid::new_v4(),
            scope: chat::TextCopyScope::Conversation,
            token: 1,
            revision: 1,
            bytes: 4,
        },
        offset: 0,
        text: "text".into(),
        done: true,
    };

    [
        (
            Command::LoadFileChanges {
                request_id: summary.request_id,
                after: None,
            },
            "file_query",
            json!(chat::FileChangeReply::Files(summary.clone())),
            ServerResponse::ChatFileChanges { chat_id, summary },
        ),
        (
            Command::LoadFileChangePatches {
                request_id: patches.request_id,
                key: patches.key.clone(),
                cursor: None,
                revision: patches.revision,
            },
            "file_query",
            json!(chat::FileChangeReply::Patches(patches.clone())),
            ServerResponse::ChatFileChangePatches {
                chat_id,
                page: patches,
            },
        ),
        (
            Command::ReadTextCopy {
                source: copy.source.clone(),
                offset: copy.offset,
            },
            "text_copy",
            json!(copy),
            ServerResponse::ChatTextCopy {
                chat_id,
                page: copy,
            },
        ),
    ]
}

#[test]
fn retained_cache_reads_release_admission_and_require_the_visible_attachment() {
    use crate::{chat::failure::cache_read, host::client::process_request};

    if isolated_chat_case("CAGENTS_CHAT_CACHE_READ_PREFLIGHT_CASE") {
        return;
    }
    let (host, chat_id, helper) = retained_read_fixture();
    for (command, method, answer, expected) in retained_cache_reads(chat_id) {
        for visible in [true, false] {
            let pending = helper.hold_next_json(method);
            thread::scope(|scope| {
                let read = scope.spawn(|| {
                    process_request(
                        &host,
                        1,
                        ClientRequest::ChatCommand {
                            chat_id,
                            command: command.clone(),
                        },
                    )
                });
                let reply = pending
                    .recv_timeout(crate::test_timing::EVENTUALLY)
                    .expect("the retained helper should receive the cache request");
                assert_shutdown_preflight_admitted(&host);
                assert!(!read.is_finished());
                if !visible {
                    process_request(&host, 1, ClientRequest::ChatVisibility { chat_id, visible })
                        .unwrap();
                }
                reply.send(answer.clone()).unwrap();
                let response = read.join().unwrap();
                if visible {
                    assert_eq!(json!(response.unwrap().0), json!(expected));
                } else {
                    let failure =
                        response.expect_err("a hidden subscriber should receive no cached data");
                    assert_eq!(failure.code, ProtocolErrorCode::InvalidRequest);
                    assert_eq!(failure.message, cache_read::ATTACHMENT_CHANGED);
                }
            });
        }
        process_request(
            &host,
            1,
            ClientRequest::ChatVisibility {
                chat_id,
                visible: true,
            },
        )
        .unwrap();
    }
}

#[test]
fn retained_cache_reads_keep_agent_ownership_for_commands_and_deliveries() {
    use crate::{
        agent_execution::{Destination, HostedSession, Origin, Spec, Submit, Surface, Target},
        chat::failure::cache_read,
        host::{client::process_request, model::Registry},
        workspace_model::ModelEdit,
    };

    let (host, chat_id, helper) = retained_read_fixture();
    let directory = tempfile::tempdir().unwrap();
    let repository = directory.path().canonicalize().unwrap();
    let mut registry = Registry::at(&repository.join("registry.sqlite3")).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: repository.clone(),
            name: "Cache read fixture".into(),
            kind: crate::model::ProjectKind::Folder,
        })
        .unwrap();
    let accepted = registry
        .submit_agent(
            &Origin::User,
            &Submit {
                name: None,
                destination: Destination::New(Spec {
                    provider: Provider::Claude,
                    account: None,
                    target: Target {
                        repository: repository.clone(),
                        directory: repository,
                        placement: None,
                    },
                    surface: Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: "Run owned by the agent".into(),
                idempotency_key: "cache-read-fixture".into(),
            },
            1,
        )
        .unwrap();
    let session = HostedSession::Chat(host.lock().unwrap().chats[&chat_id].session());
    let agent = registry
        .bind_agent(accepted.agent.id, None, session)
        .unwrap();
    assert_eq!(
        registry.agent_for_session(chat_id).unwrap(),
        Some(agent.clone())
    );
    let registry = Arc::new(std::sync::Mutex::new(registry));
    host.services()
        .set_execution_registry(Some(registry.clone()));
    let assert_owned = || {
        let registry = registry.lock().unwrap();
        assert!(!registry.agent_is_interactive(agent.id).unwrap());
        assert!(
            registry
                .agent_dispatch_is_authorized(agent.id, accepted.run.id)
                .unwrap()
        );
    };
    assert_owned();

    let visibility = |visible| {
        process_request(&host, 1, ClientRequest::ChatVisibility { chat_id, visible }).unwrap();
    };
    for (command, method, answer, expected) in retained_cache_reads(chat_id) {
        let command_request = ClientRequest::ChatCommand {
            chat_id,
            command: command.clone(),
        };
        let delivery_request = ClientRequest::ChatDeliver {
            chat_id,
            command,
            delivery: uuid::Uuid::new_v4(),
        };
        for request in [command_request, delivery_request] {
            // Client 2 stays visible. Cache admission belongs to the requesting client.
            visibility(false);
            let calls = helper.script.lock().unwrap().calls_of(method);
            let rejected = process_request(&host, 1, request.clone()).unwrap_err();
            assert_eq!(rejected, error(cache_read::HIDDEN));
            assert_eq!(helper.script.lock().unwrap().calls_of(method), calls);
            assert_owned();

            visibility(true);
            let pending = helper.hold_next_json(method);
            thread::scope(|scope| {
                let read = scope.spawn(|| process_request(&host, 1, request));
                pending
                    .recv_timeout(crate::test_timing::EVENTUALLY)
                    .expect("a visible reader should reach the helper")
                    .send(answer.clone())
                    .unwrap();
                assert_eq!(json!(read.join().unwrap().unwrap().0), json!(expected));
            });
            assert_owned();
        }
    }
}

#[test]
fn retained_cache_reads_discard_a_reply_from_a_replaced_attachment() {
    use crate::{chat::failure::cache_read, host::client::process_request};

    let (host, chat_id, helper) = retained_read_fixture();
    let [(command, method, answer, _), ..] = retained_cache_reads(chat_id);
    let pending = helper.hold_next_json(method);
    thread::scope(|scope| {
        let read = scope
            .spawn(|| process_request(&host, 1, ClientRequest::ChatCommand { chat_id, command }));
        let reply = pending
            .recv_timeout(crate::test_timing::EVENTUALLY)
            .expect("the old attachment should reach the helper");
        {
            let mut state = host.lock().unwrap();
            let record = state.chats.get_mut(&chat_id).unwrap();
            let replacement = record.handle().fixture_distinct_remote_attachment();
            assert!(record.handle().same_actor(&replacement));
            assert!(!record.handle().same_attachment(&replacement));
            assert!(record.stream().subscribers[&1]);
            record.set_handle_for_test(replacement);
        }
        reply.send(answer).unwrap();
        assert_eq!(
            read.join().unwrap().unwrap_err(),
            error(cache_read::ATTACHMENT_CHANGED)
        );
    });
}

#[test]
fn chat_read_reports_remote_endpoint_failure_without_retiring_owned_chat() {
    let (handle, _other_attachment) = Handle::fixture_remote_attachment_pair();
    let identity = handle.actor_identity().unwrap();
    let proof = HostSessionProof {
        host_session_id: "presentation-host".into(),
        boot_id: "presentation-boot".into(),
        host_incarnation: "presentation-incarnation".into(),
    };
    let source = Session {
        id: identity.record.terminal,
        launch: chat::Launch {
            provider: Provider::Claude,
            recipe: LaunchRecipe::shell("/".into()).unwrap(),
            session_id: Some(uuid::Uuid::new_v4().to_string()),
            draft_model: None,
        },
        proof: Some(proof.clone()),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
    };
    let mut state = HostState::new(proof);
    state.register_client(1);
    state.chats.insert(source.id, {
        let __exec_instance = identity.instance;
        let __session = source.clone();
        let __handle = handle.clone();
        let __stream = crate::host::chat::presentation::ChatStream::shared(
            __handle.clone(),
            __exec_instance,
            &__session,
            BTreeMap::from([(1, true)]),
            BTreeMap::new(),
        );
        Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: false,
            stream: __stream,
        }
    });
    let host = Arc::new(HostLock::new(state));
    for after_generation in [None, Some(1)] {
        let failure = process(
            &host,
            1,
            ClientRequest::ChatRead {
                chat_id: source.id,
                after_generation,
            },
        )
        .unwrap_err();
        assert_eq!(failure.code, ProtocolErrorCode::TerminalUnavailable);
        assert!(!failure.message.is_empty());
        let state = host.lock().unwrap();
        let retained = &state.chats[&source.id];
        assert_eq!(retained.session(), source);
        assert!(retained.handle().same_attachment(&handle));
        assert!(retained.handle().owns_work());
        assert!(!retained.handle().is_completed());
        assert!(state.native_closing.is_empty());
        assert!(state.chat_spawning.is_empty());
    }
}

#[test]
fn a_conversation_takes_the_graphical_session_current_as_it_starts() {
    let pairs = |entries: &[(&str, &str)]| {
        entries
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect::<Vec<_>>()
    };
    let recipe = LaunchRecipe {
        program: "/bin/agent".into(),
        arguments: Vec::new(),
        working_directory: "/".into(),
        environment: [("DISPLAY".to_owned(), ":5".to_owned())].into(),
        unset_environment: ["SSH_AUTH_SOCK".to_owned()].into(),
    };
    // A resumed conversation's recorded environment, from an earlier login.
    let mut process = recipe.clone();
    process.environment.extend(pairs(&[
        ("WAYLAND_DISPLAY", "wayland-old"),
        ("NIRI_SOCKET", "/run/old.sock"),
        ("XDG_SESSION_TYPE", "x11"),
        ("PATH", "/recorded/bin"),
    ]));
    let selected = pairs(&[
        ("WAYLAND_DISPLAY", "wayland-client"),
        ("PATH", "/client/bin"),
    ])
    .into_iter()
    .collect();
    take_current_session(
        &mut process,
        &recipe,
        &selected,
        pairs(&[
            ("WAYLAND_DISPLAY", "wayland-manager"),
            ("NIRI_SOCKET", "/run/now.sock"),
            ("DISPLAY", ":0"),
            ("SSH_AUTH_SOCK", "/run/agent"),
        ]),
        &pairs(&[
            ("XDG_CURRENT_DESKTOP", "niri"),
            ("NIRI_SOCKET", "/run/daemon.sock"),
        ])
        .into_iter()
        .collect(),
    );
    let get = |name: &str| process.environment.get(name).map(String::as_str);
    // The client's own first, then the user manager's.
    assert_eq!(get("WAYLAND_DISPLAY"), Some("wayland-client"));
    assert_eq!(get("NIRI_SOCKET"), Some("/run/now.sock"));
    // What the recipe sets or unsets is the recipe's.
    assert_eq!(get("DISPLAY"), Some(":5"));
    assert_eq!(get("SSH_AUTH_SOCK"), None);
    // Then the daemon's own; one none has is not handed on from the
    // recorded login. Other variables stay as recorded.
    assert_eq!(get("XDG_CURRENT_DESKTOP"), Some("niri"));
    assert_eq!(get("XDG_SESSION_TYPE"), None);
    assert_eq!(get("PATH"), Some("/recorded/bin"));
}

#[test]
fn native_constructor_environment_is_private_once_and_preserves_precedence_and_removals() {
    let root = tempfile::tempdir().unwrap();
    for provider in [Provider::Claude, Provider::Codex, Provider::Omp] {
        let mut launch = chat::Launch {
            provider,
            session_id: None,
            recipe: LaunchRecipe {
                program: "private-fixture".into(),
                arguments: vec![],
                working_directory: root.path().into(),
                environment: [
                    ("HOME".into(), root.path().to_str().unwrap().into()),
                    ("PATH".into(), "/recipe/bin".into()),
                ]
                .into(),
                unset_environment: ["HTTPS_PROXY".into()].into(),
            },
            draft_model: None,
        };
        let issued = launch.clone();
        let daemon = [
            ("PATH".into(), "/daemon/bin".into()),
            ("HTTPS_PROXY".into(), "daemon-proxy".into()),
        ]
        .into();
        let selected = [("PATH".into(), "/selected/bin".into())].into();
        let prepared =
            prepare_native_process_launch(&launch, Some(daemon), &selected, None).unwrap();
        assert_eq!(prepared.recipe.environment["PATH"], "/recipe/bin");
        assert!(!prepared.recipe.environment.contains_key("HTTPS_PROXY"));
        assert_eq!(launch, issued);
        let source = [
            ("HOME".into(), root.path().to_str().unwrap().into()),
            ("PATH".into(), "/source/bin".into()),
        ]
        .into();
        let prepared =
            prepare_native_process_launch(&launch, None, &BTreeMap::new(), Some(&source)).unwrap();
        assert_eq!(prepared.recipe.environment, source);
        let spec = chat::protocol::ProcessSpec::from(&prepared.recipe);
        assert_eq!(spec.environment, prepared.recipe.environment);
        assert_eq!(spec.unset_environment, prepared.recipe.unset_environment);
        assert_eq!(launch, issued);
        launch.recipe.environment.remove("PATH");
        assert!(
            prepare_native_process_launch(
                &launch,
                Some(BTreeMap::new()),
                &[(
                    "UNRELATED_PRIVATE_FIXTURE_KEY".into(),
                    "do-not-admit".into()
                )]
                .into(),
                None
            )
            .is_err()
        );
        // An older client started inside another agent's session still
        // sends it; the conversation starts without it.
        let prepared = prepare_native_process_launch(
            &launch,
            Some(BTreeMap::new()),
            &[
                ("PATH".into(), "/selected/bin".into()),
                ("CLAUDECODE".into(), "1".into()),
                (
                    "CLAUDE_CODE_MESSAGING_SOCKET".into(),
                    "/run/parent.sock".into(),
                ),
            ]
            .into(),
            None,
        )
        .unwrap();
        assert_eq!(prepared.recipe.environment["PATH"], "/selected/bin");
        assert!(!prepared.recipe.environment.contains_key("CLAUDECODE"));
        assert!(
            !prepared
                .recipe
                .environment
                .contains_key("CLAUDE_CODE_MESSAGING_SOCKET")
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn native_constructor_history_uses_effective_source_selected_and_unset_home_without_reading_issued_home()
 {
    use std::{
        io::Read,
        os::fd::{AsRawFd, FromRawFd},
    };
    const CONVERSATION: &str = "12345678-1234-4234-8234-123456789abc";
    for mode in ["source", "selected", "unset"] {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        let cwd = cwd.canonicalize().unwrap();
        let project: String = cwd
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let issued_home = root.path().join("issued-home");
        let actual_home = root.path().join("actual-home");
        let issued_config = issued_home.join(".claude");
        let actual_config = actual_home.join(".claude");
        let mut issued_file = None;
        for (config, body) in [
            (&issued_config, "issued-A-body"),
            (&actual_config, "effective-B-body"),
        ] {
            let path = config
                .join("projects")
                .join(&project)
                .join(format!("{CONVERSATION}.jsonl"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, format!("{}\n{}\n",
                json!({"type":"user","uuid":"private-prompt","parentUuid":null,"sessionId":CONVERSATION,"cwd":cwd,"message":{"role":"user","content":body}}),
                json!({"type":"custom-title","sessionId":CONVERSATION,"customTitle":format!("{body} title")}))).unwrap();
            if config == &issued_config {
                issued_file = Some(path);
            }
        }
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(fd >= 0);
        let mut watcher = unsafe { std::fs::File::from_raw_fd(fd) };
        let path =
            std::ffi::CString::new(issued_file.unwrap().as_os_str().as_encoded_bytes()).unwrap();
        assert!(
            unsafe {
                libc::inotify_add_watch(
                    watcher.as_raw_fd(),
                    path.as_ptr(),
                    libc::IN_OPEN | libc::IN_ACCESS,
                )
            } >= 0
        );
        let mut launch = chat::Launch {
            provider: Provider::Claude,
            session_id: Some(CONVERSATION.into()),
            recipe: LaunchRecipe {
                program: "private-claude-not-executed".into(),
                arguments: vec!["--resume".into(), CONVERSATION.into()],
                working_directory: cwd,
                environment: [
                    ("HOME".into(), issued_home.to_str().unwrap().into()),
                    (
                        "CLAUDE_CONFIG_DIR".into(),
                        issued_config.to_str().unwrap().into(),
                    ),
                ]
                .into(),
                unset_environment: Default::default(),
            },
            draft_model: None,
        };
        let source = [
            ("HOME".into(), actual_home.to_str().unwrap().into()),
            (
                "CLAUDE_CONFIG_DIR".into(),
                actual_config.to_str().unwrap().into(),
            ),
        ]
        .into();
        let selected = if mode == "selected" {
            launch.recipe.environment.remove("CLAUDE_CONFIG_DIR");
            [(
                "CLAUDE_CONFIG_DIR".into(),
                actual_config.to_str().unwrap().into(),
            )]
            .into()
        } else {
            BTreeMap::new()
        };
        if mode == "unset" {
            launch
                .recipe
                .environment
                .insert("HOME".into(), actual_home.to_str().unwrap().into());
            launch
                .recipe
                .unset_environment
                .insert("CLAUDE_CONFIG_DIR".into());
        }
        let issued = launch.clone();
        let prepared = prepare_native_process_launch(
            &launch,
            (mode != "source").then(BTreeMap::new),
            &selected,
            (mode == "source").then_some(&source),
        )
        .unwrap();
        assert_eq!(
            Provider::Claude.session_root(&prepared.recipe),
            Some(actual_config.clone())
        );
        let (spec, mut adapter) = chat::protocol::create(&prepared).unwrap();
        assert_eq!(spec.environment, prepared.recipe.environment);
        assert_eq!(spec.unset_environment, prepared.recipe.unset_environment);
        let initial = adapter.initialize().unwrap();
        let items: Vec<_> = initial
            .events
            .iter()
            .filter_map(|event| {
                if let chat::Event::History { items, .. } = event {
                    Some(items)
                } else {
                    None
                }
            })
            .flatten()
            .collect();
        assert!(items.iter().any(|item| matches!(&item.content, chat::ItemContent::Text {text, ..} if text == "effective-B-body")));
        assert!(!items.iter().any(|item| matches!(&item.content, chat::ItemContent::Text {text, ..} if text == "issued-A-body")));
        // The real adapter's confirmed result samples its title reader.
        // The same prepared origin must supply both history and metadata.
        let result = adapter
            .receive(json!({"type":"result","session_id":CONVERSATION}))
            .unwrap();
        assert!(result.events.iter().any(|event| matches!(event,
            chat::Event::Session {id, title:Some(title)}
                if id == CONVERSATION && title == "effective-B-body title")));
        assert!(!result.events.iter().any(|event| matches!(event,
            chat::Event::Session {title:Some(title), ..} if title == "issued-A-body title")));
        let mut bytes = [0_u8; 256];
        assert_eq!(
            watcher.read(&mut bytes).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "issued transcript must never be opened/indexed"
        );
        assert_eq!(launch, issued);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn upgrade_history_validation_keeps_recorded_home_after_live_working_directory_disappears() {
    use std::{
        io::{self, Read},
        os::fd::{AsRawFd, FromRawFd},
    };
    const ID: &str = "12345678-1234-4234-8234-123456789abc";
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("now-missing-project");
    let project: String = cwd
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let home_a = root.path().join("recorded-home");
    let home_b = root.path().join("daemon-home");
    // SAFETY: inotify_init1 accepts only flags.
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    assert!(fd >= 0, "opening inotify: {}", io::Error::last_os_error());
    // SAFETY: inotify_init1 returned an owned descriptor.
    let mut watcher = unsafe { std::fs::File::from_raw_fd(fd) };
    let watch_history = |home: &std::path::Path, body: &str| {
        let file = home
            .join(".claude/projects")
            .join(&project)
            .join(format!("{ID}.jsonl"));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let prompt = json!({
            "type": "user",
            "uuid": "private-prompt",
            "parentUuid": null,
            "sessionId": ID,
            "message": {"role": "user", "content": body},
        });
        std::fs::write(&file, format!("{prompt}\n")).unwrap();
        let path = std::ffi::CString::new(file.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: the descriptor is live and the path is a valid C string.
        let watch = unsafe {
            libc::inotify_add_watch(
                watcher.as_raw_fd(),
                path.as_ptr(),
                libc::IN_OPEN | libc::IN_ACCESS,
            )
        };
        assert!(
            watch >= 0,
            "watching {}: {}",
            file.display(),
            io::Error::last_os_error()
        );
        watch
    };
    let recorded_watch = watch_history(&home_a, "recorded-A");
    let daemon_watch = watch_history(&home_b, "unrelated-B");
    let launch = chat::Launch {
        provider: Provider::Claude,
        session_id: Some(ID.into()),
        recipe: LaunchRecipe {
            program: "private-provider-not-executed".into(),
            arguments: vec!["--resume".into(), ID.into()],
            working_directory: cwd,
            environment: [("HOME".into(), home_a.to_str().unwrap().into())].into(),
            unset_environment: Default::default(),
        },
        draft_model: None,
    };
    std::fs::create_dir(&launch.recipe.working_directory).unwrap();
    assert!(!launch.needs_read_only_history());
    std::fs::remove_dir(&launch.recipe.working_directory).unwrap();
    assert!(launch.needs_read_only_history());
    let issued = launch.clone();
    let restored = upgrade_environment(
        &launch,
        false,
        [
            ("HOME".into(), home_b.to_str().unwrap().into()),
            (
                "CLAUDE_CONFIG_DIR".into(),
                home_b.join(".claude").to_str().unwrap().into(),
            ),
        ]
        .into(),
    )
    .unwrap();
    assert_eq!(restored, launch.recipe.environment);
    let mut accessed_recorded_home = false;
    let mut bytes = [0_u8; 4096];
    loop {
        let len = match watcher.read(&mut bytes) {
            Ok(0) => break,
            Ok(len) => len,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => panic!("reading inotify: {error}"),
        };
        // Watches on individual files have no names in the event records.
        let (events, remainder) = bytes[..len].as_chunks::<{ size_of::<libc::inotify_event>() }>();
        assert!(remainder.is_empty());
        for header in events {
            // SAFETY: the header contains a complete event of integer fields.
            let event = unsafe {
                header
                    .as_ptr()
                    .cast::<libc::inotify_event>()
                    .read_unaligned()
            };
            assert_eq!(event.len, 0);
            assert_eq!(event.mask & libc::IN_Q_OVERFLOW, 0, "inotify lost events");
            assert_ne!(
                event.wd, daemon_watch,
                "upgrade validation must not read daemon B"
            );
            accessed_recorded_home |= event.wd == recorded_watch;
        }
    }
    assert!(
        accessed_recorded_home,
        "actual upgrade factory must read recorded A"
    );
    assert_eq!(launch, issued);
}

#[test]
fn claude_adapter_keeps_receipts_out_of_host_test_data() {
    const CHILD: &str = "CAGENTS_CLAUDE_RECEIPT_ISOLATION_TEST";
    let Some(root) = std::env::var_os(CHILD).map(std::path::PathBuf::from) else {
        let directory = fixture_test::root("claude-receipts-", &std::env::temp_dir());
        let root = directory.path();
        let command = fixture_test::exact(
            CommandSpec::new(std::env::current_exe().unwrap()),
            "host::chat::tests::claude_adapter_keeps_receipts_out_of_host_test_data",
        );
        fixture_test::run(
            &fixture_test::private_paths(command, root, root)
                .env(CHILD, root)
                .env("CLAUDE_CONFIG_DIR", root.join("home/.claude"))
                .timeout(Duration::from_secs(30)),
        );
        return;
    };
    let data = crate::instance::project_dirs().unwrap();
    assert!(data.data_local_dir().starts_with(&root));
    let launch = chat::Launch {
        provider: Provider::Claude,
        recipe: LaunchRecipe {
            program: "/bin/false".into(),
            arguments: Vec::new(),
            working_directory: root,
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: None,
    };
    let (_, mut adapter) = chat::protocol::create(&launch).unwrap();
    let step = adapter
        .receive(json!({"type":"system","subtype":"permission_denied",
            "tool_use_id":"tool-1","tool_name":"Bash","decision_reason":"Approval required"}))
        .unwrap();
    assert!(
        step.events
            .iter()
            .any(|event| matches!(event, Event::PermissionDenied(_)))
    );
    assert!(!data.data_local_dir().join("claude-blocked-calls").exists());
}

#[test]
fn unregistered_antigravity_home_offers_account_recovery() {
    let failure = launch_account_error(
        crate::account::registry::LaunchAccountError::UnregisteredAntigravityHome,
    );
    assert_eq!(failure.code, ProtocolErrorCode::AccountRemoved);
    assert!(!failure.retryable);
}

#[test]
fn removed_claude_account_is_reported_before_missing_resume_history() {
    const CHILD: &str = "CAGENTS_REMOVED_ACCOUNT_HISTORY_TEST";
    if std::env::var_os(CHILD).is_none() {
        let directory = tempfile::tempdir().unwrap();
        crate::secure_file::prepare_private_directory(&directory.path().join("runtime")).unwrap();
        assert!(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "host::chat::tests::removed_claude_account_is_reported_before_missing_resume_history", "--nocapture"])
            .env_clear().env(CHILD, "1").env("HOME", directory.path())
            .env("XDG_DATA_HOME", directory.path().join("data"))
            .env("XDG_CONFIG_HOME", directory.path().join("config"))
            .env("XDG_RUNTIME_DIR", directory.path().join("runtime"))
            .env("PATH", "/usr/bin:/bin")
            .status().unwrap().success());
        return;
    }
    let homes = crate::account::home::Homes::installation().unwrap();
    let store = crate::account::registry::Store::installation().unwrap();
    let (key, home) = store
        .create_pending(&homes, Provider::Claude, 1, || {
            homes.create(Provider::Claude, None)
        })
        .unwrap();
    let session = Session {
        id: TerminalId::new(),
        native_continuity: Default::default(),
        owned_codex_listener: None,
        proof: None,
        terminal: None,
        launch: chat::Launch {
            provider: Provider::Claude,
            recipe: LaunchRecipe {
                program: "/bin/false".into(),
                arguments: Vec::new(),
                working_directory: std::env::current_dir().unwrap(),
                environment: BTreeMap::from([(
                    "CLAUDE_CONFIG_DIR".into(),
                    home.to_str().unwrap().into(),
                )]),
                unset_environment: Default::default(),
            },
            session_id: Some("3a888c9d-7e33-47ad-9c0f-d538f63b9099".into()),
            draft_model: None,
        },
    };
    store
        .remove_home(&homes, Provider::Claude, key, false)
        .unwrap();
    assert!(!home.exists());
    // Without the account preflight this exact adapter preparation error
    // used to hide Recovery::Account and leave the UI without its chooser.
    assert!(
        chat::protocol::create(&session.launch)
            .err()
            .unwrap()
            .contains("history project directory is unavailable")
    );
    let host = Arc::new(crate::host::state::HostLock::new(HostState::new(
        HostSessionProof {
            host_session_id: HostSessionId::new("removed-history"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        },
    )));
    let failure = start(
        &host,
        1,
        session.clone(),
        None,
        false,
        None,
        Default::default(),
    )
    .unwrap_err();
    assert_eq!(
        failure.code,
        ProtocolErrorCode::ManagedAccountRemoved(crate::terminal_ipc::RemovedAccount {
            provider: Provider::Claude,
            key,
            restorable_home: false,
        })
    );
    assert!(
        !home.exists(),
        "preparation never recreates the removed home"
    );
    let (kept_key, kept_home) = homes.create(Provider::Claude, None).unwrap();
    let mut session = session;
    session.launch.recipe.environment.insert(
        "CLAUDE_CONFIG_DIR".into(),
        kept_home.to_str().unwrap().into(),
    );
    let failure = start(&host, 1, session, None, false, None, Default::default()).unwrap_err();
    assert_eq!(
        failure.code,
        ProtocolErrorCode::ManagedAccountRemoved(crate::terminal_ipc::RemovedAccount {
            provider: Provider::Claude,
            key: kept_key,
            restorable_home: true,
        })
    );
    assert!(host.lock().unwrap().chat_spawning.is_empty());
}

/// A conversation opened on a stopped agent terminal starts with the
/// daemon's own provider configuration, so an upgrade restores it the same
/// way rather than refusing it for a variable only the daemon supplies.
#[test]
fn an_upgrade_restores_the_environment_a_chat_actually_started_with() {
    let launch = chat::Launch {
        provider: Provider::Omp,
        recipe: LaunchRecipe {
            unset_environment: Default::default(),
            program: "omp".into(),
            arguments: vec!["--model".into(), "model".into()],
            working_directory: "/project".into(),
            environment: BTreeMap::from([
                ("HOME".into(), "/home/user".into()),
                ("PATH".into(), "/recipe/bin".into()),
            ]),
        },
        session_id: Some("01a0ab66-21d6-7065-9fe5-95f302b669e1".into()),
        draft_model: None,
    };
    let daemon = BTreeMap::from([
        ("BUN_INSTALL_GLOBAL_STORE".into(), "/store".into()),
        ("PATH".into(), "/daemon/bin".into()),
    ]);
    let started = sourceless_environment(
        daemon.clone(),
        BTreeMap::new(),
        chat::protocol::create(&launch).unwrap().0.environment,
    );
    assert_eq!(started["BUN_INSTALL_GLOBAL_STORE"], "/store");
    assert_eq!(started["PATH"], "/recipe/bin");
    assert_eq!(
        upgrade_environment(&launch, false, daemon.clone()).unwrap(),
        started
    );
    // A conversation whose terminal is still hosted restarts from that
    // terminal, not from the daemon.
    assert_eq!(
        upgrade_environment(&launch, true, daemon).unwrap(),
        launch.recipe.environment
    );
}

#[test]
fn selected_account_removals_survive_daemon_environment_and_upgrade() {
    let account = crate::account::Account::managed(
        Provider::Claude,
        uuid::Uuid::new_v4(),
        "/selected".into(),
    );
    let launch = chat::Launch {
        provider: Provider::Claude,
        recipe: LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: "/project".into(),
            environment: BTreeMap::from([
                ("CLAUDE_CONFIG_DIR".into(), "/selected".into()),
                ("ANTHROPIC_API_KEY".into(), "recipe-fixture".into()),
            ]),
            unset_environment: account
                .credential_overrides()
                .iter()
                .map(|name| (*name).into())
                .collect(),
        },
        session_id: None,
        draft_model: None,
    };
    let daemon = BTreeMap::from([
        ("ANTHROPIC_API_KEY".into(), "daemon-fixture".into()),
        ("HTTPS_PROXY".into(), "http://fixture".into()),
    ]);
    let selected = BTreeMap::from([("CLAUDE_CODE_OAUTH_TOKEN".into(), "gui-fixture".into())]);
    let (mut spec, _) = chat::protocol::create(&launch).unwrap();
    spec.environment = sourceless_environment(daemon.clone(), selected, spec.environment);
    spec.withhold_environment();
    assert_eq!(
        spec.environment
            .get("CLAUDE_CONFIG_DIR")
            .map(String::as_str),
        Some("/selected")
    );
    assert!(!spec.environment.contains_key("ANTHROPIC_API_KEY"));
    assert!(!spec.environment.contains_key("CLAUDE_CODE_OAUTH_TOKEN"));
    assert_eq!(
        spec.environment.get("HTTPS_PROXY").map(String::as_str),
        Some("http://fixture")
    );
    assert_eq!(
        upgrade_environment(&launch, false, daemon).unwrap(),
        spec.environment
    );
    assert!(
        !upgrade_environment(&launch, true, BTreeMap::new())
            .unwrap()
            .contains_key("ANTHROPIC_API_KEY")
    );
}

/// A conversation on the system Claude login resolves the CLI's default
/// home, as the window's probe does, even under a daemon started with
/// its own `CLAUDE_CONFIG_DIR`, and after an upgrade.
#[test]
fn a_system_claude_launch_does_not_take_the_daemon_home() {
    let mut recipe = LaunchRecipe {
        program: "claude".into(),
        arguments: Vec::new(),
        working_directory: "/project".into(),
        environment: BTreeMap::from([("HOME".into(), "/home/a".into())]),
        unset_environment: Default::default(),
    };
    crate::account::Account::system(Provider::Claude)
        .bind_home_in(&mut recipe, &|name| {
            (name == "HOME").then(|| "/home/a".to_owned())
        })
        .unwrap();
    let launch = chat::Launch {
        provider: Provider::Claude,
        recipe,
        session_id: None,
        draft_model: None,
    };
    let daemon = BTreeMap::from([
        ("CLAUDE_CONFIG_DIR".into(), "/daemon/claude".into()),
        ("HTTPS_PROXY".into(), "http://fixture".into()),
    ]);
    let prepared =
        prepare_native_process_launch(&launch, Some(daemon.clone()), &BTreeMap::new(), None)
            .unwrap();
    assert!(
        !prepared
            .recipe
            .environment
            .contains_key("CLAUDE_CONFIG_DIR")
    );
    assert!(
        prepared
            .recipe
            .unset_environment
            .contains("CLAUDE_CONFIG_DIR")
    );
    assert_eq!(
        prepared
            .recipe
            .environment
            .get("HTTPS_PROXY")
            .map(String::as_str),
        Some("http://fixture")
    );
    assert!(
        !upgrade_environment(&launch, false, daemon)
            .unwrap()
            .contains_key("CLAUDE_CONFIG_DIR")
    );
}

#[test]
fn paired_codex_upgrade_preserves_confirmed_fresh_or_switched_thread() {
    use crate::model::agent_recovery::{AgentProcess, bind_session};
    const SELECTED: &str = "12345678-1234-4234-8234-123456789abc";
    const ORIGINAL: &str = "98765432-1234-4234-8234-123456789abc";
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "codex".into(),
        arguments: vec!["--profile".into(), "work".into()],
        working_directory: "/project".into(),
        environment: BTreeMap::from([("CODEX_HOME".into(), "/account".into())]),
    };
    let expected = bind_session(&recipe, SELECTED).unwrap();
    let launch = chat::Launch {
        provider: Provider::Codex,
        recipe: expected.clone(),
        session_id: Some(SELECTED.into()),
        draft_model: None,
    };
    for source in [recipe.clone(), bind_session(&recipe, ORIGINAL).unwrap()] {
        let process = AgentProcess {
            pid: 42,
            start: 100,
            provider: Provider::Codex,
            launch: source.clone(),
            recovery: source,
        };
        assert_eq!(
            paired_upgrade_recipe(&process, &process, &launch, Some(SELECTED)).unwrap(),
            expected,
        );
        assert!(paired_upgrade_recipe(&process, &process, &launch, Some(ORIGINAL)).is_err());
        assert!(paired_upgrade_recipe(&process, &process, &launch, None).is_err());
        let mut replacement = process.clone();
        replacement.start += 1;
        assert!(paired_upgrade_recipe(&process, &replacement, &launch, Some(SELECTED)).is_err());
        let mut other_account = process.clone();
        other_account
            .recovery
            .environment
            .insert("CODEX_HOME".into(), "/other".into());
        assert!(paired_upgrade_recipe(&process, &other_account, &launch, Some(SELECTED)).is_err());
        // Matching process evidence alone cannot bless a stale native launch.
        assert!(
            paired_upgrade_recipe(&other_account, &other_account, &launch, Some(SELECTED)).is_err()
        );
        for mutation in 0..5 {
            let mut changed = process.clone();
            match mutation {
                0 => changed.recovery.program = "/other/codex".into(),
                1 => changed.recovery.working_directory = "/other".into(),
                2 => changed
                    .recovery
                    .arguments
                    .extend(["--model".into(), "other".into()]),
                3 => {
                    changed
                        .recovery
                        .unset_environment
                        .insert("CODEX_API_KEY".into());
                }
                _ => changed
                    .recovery
                    .arguments
                    .extend(["--remote".into(), "unix:///other".into()]),
            }
            assert!(paired_upgrade_recipe(&changed, &changed, &launch, Some(SELECTED)).is_err());
        }
    }
}

#[test]
fn paired_upgrade_preserves_issued_metadata_and_refuses_owner_changes() {
    let proof = |name| HostSessionProof {
        host_session_id: HostSessionId::new(name),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new(name),
    };
    let continuity = |proof: HostSessionProof| crate::model::TerminalContinuity::Live {
        host_session_id: proof.host_session_id,
        boot_id: proof.boot_id,
        host_incarnation: proof.host_incarnation,
    };
    let mut issued = crate::terminal_ipc::TerminalDescriptor::relaunchable(
        TerminalId::new(),
        LaunchRecipe::shell("/project".into()).unwrap(),
        None,
    )
    .session;
    issued.continuity = continuity(proof("old"));
    issued.resume_hint = Some("original issued observation".into());
    let mut current = issued.clone();
    current.continuity = continuity(proof("new"));
    current.resume_hint = Some("current worker observation".into());
    let mut restored = restored_terminal_source(&issued, &current).unwrap();
    assert_eq!(restored.continuity, current.continuity);
    restored.continuity = issued.continuity.clone();
    assert_eq!(restored, issued);
    for mutation in 0..9 {
        let mut changed = current.clone();
        match mutation {
            0 => changed.id = TerminalId::new(),
            1 => changed.launch.program = "/another".into(),
            2 => changed.launch.arguments.push("another".into()),
            3 => changed.launch.working_directory = "/another".into(),
            4 => {
                changed
                    .launch
                    .environment
                    .insert("CODEX_HOME".into(), "/another".into());
            }
            5 => {
                changed
                    .launch
                    .unset_environment
                    .insert("CODEX_API_KEY".into());
            }
            6 => changed.transcript_path = Some("/another".into()),
            7 => changed.recovery_origin = Some(TerminalId::new()),
            _ => changed.predecessor = Some(TerminalId::new()),
        }
        assert!(restored_terminal_source(&issued, &changed).is_err());
    }
    current.continuity = crate::model::TerminalContinuity::RelaunchAvailable {
        recipe: current.launch.clone(),
        last_exit: None,
    };
    assert!(restored_terminal_source(&issued, &current).is_err());
}

#[test]
fn confirmed_selection_is_bound_to_process_account_identity_and_expiration() {
    let now = Instant::now();
    let id = "12345678-1234-4234-8234-123456789abc";
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "codex".into(),
        arguments: Vec::new(),
        working_directory: "/same".into(),
        environment: BTreeMap::from([("HOME".into(), "/account".into())]),
    };
    let process = crate::model::agent_recovery::AgentProcess {
        pid: 42,
        start: 100,
        provider: Provider::Codex,
        launch: recipe.clone(),
        recovery: recipe,
    };
    let binding = PendingBinding {
        preview: chat::BindingPreview {
            token: "single-use".into(),
            session_id: id.into(),
            title: "Chosen".into(),
            working_directory: "/same".into(),
        },
        process: process.clone(),
        expires: now + Duration::from_secs(1),
    };
    assert!(binding.authorizes(&process, id, now));
    assert!(!binding.authorizes(&process, "98765432-1234-4234-8234-123456789abc", now));
    assert!(!binding.authorizes(&process, id, binding.expires));
    let mut replacement = process.clone();
    replacement.start += 1;
    assert!(!binding.authorizes(&replacement, id, now));
    let mut other_account = process;
    other_account
        .recovery
        .environment
        .insert("HOME".into(), "/other-account".into());
    assert!(!binding.authorizes(&other_account, id, now));
}

#[test]
fn a_candidate_listing_names_a_terminal_where_a_preview_names_a_conversation() {
    let (_directory, host, _saved) = upgrade_fixture();
    let source = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .clone();
    let session = Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id: TerminalId::new(),
        launch: chat::Launch {
            provider: Provider::Codex,
            recipe: LaunchRecipe {
                unset_environment: Default::default(),
                program: "codex".into(),
                arguments: Vec::new(),
                working_directory: "/project".into(),
                environment: BTreeMap::new(),
            },
            session_id: None,
            draft_model: None,
        },
        proof: Some(source.clone()),
        terminal: None,
    };
    // A listing names a terminal, never a conversation, so the missing ID
    // that a preview rejects outright still reaches the terminal lookup.
    let listed = process(
        &host,
        1,
        ClientRequest::ChatCandidates {
            session: session.clone(),
            source: source.clone(),
        },
    )
    .unwrap_err();
    assert_eq!(listed.code, ProtocolErrorCode::TerminalUnavailable);
    let previewed = process(
        &host,
        1,
        ClientRequest::ChatPreview {
            session: session.clone(),
            source: source.clone(),
        },
    )
    .unwrap_err();
    assert_eq!(previewed.code, ProtocolErrorCode::InvalidRequest);
    // An activation still has to consume a token issued by a real preview,
    // and no listing can produce one.
    let activated = process(
        &host,
        1,
        ClientRequest::ChatStartSelected {
            session,
            source,
            token: "forged".into(),
        },
    )
    .unwrap_err();
    assert_eq!(activated.code, ProtocolErrorCode::InvalidRequest);
}

fn upgrade_fixture() -> (tempfile::TempDir, SharedHost, crate::upgrade::handoff::Chat) {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let executable = directory.path().join("omp");
    std::fs::write(&executable, r#"#!/usr/bin/python3
import json, os, sys
identity = sys.argv[sys.argv.index("--resume") + 1]
print(json.dumps({"type": "ready"}), flush=True)
for line in sys.stdin:
    request = json.loads(line)
    command = request["type"]
    if command == "branch":
        assert request["entryId"] == "fixture-entry"
        identity = "87654321-1234-4234-8234-123456789abc"
        data = {"text": "Selected prompt"}
    elif command in ("negotiate_protocol", "get_state", "get_available_models", "get_available_commands", "get_session_stats", "get_messages_page", "get_subagents", "set_subagent_subscription"):
        data = {"sessionId": os.environ.get("REPORTED_SESSION", identity), "messages": []}
    else:
        sys.exit(7)
    print(json.dumps({"type": "response", "id": request["id"], "command": command, "success": True, "data": data}), flush=True)
"#).unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let old = HostSessionProof {
        host_session_id: HostSessionId::new("old-session"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("old-incarnation"),
    };
    let current = HostSessionProof {
        host_session_id: HostSessionId::new("new-session"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("new-incarnation"),
    };
    let launch = chat::Launch {
        provider: Provider::Omp,
        recipe: LaunchRecipe {
            unset_environment: Default::default(),
            program: executable.to_string_lossy().into_owned(),
            arguments: Vec::new(),
            working_directory: directory.path().to_owned(),
            environment: BTreeMap::new(),
        },
        session_id: Some("12345678-1234-4234-8234-123456789abc".into()),
        draft_model: None,
    };
    let source = Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id: TerminalId::new(),
        launch: launch.clone(),
        proof: Some(old),
        terminal: None,
    };
    (
        directory,
        Arc::new(crate::host::state::HostLock::new(HostState::new(current))),
        crate::upgrade::handoff::Chat {
            source,
            launch,
            previous_sources: Vec::new(),
        },
    )
}

#[test]
fn missing_claude_directory_restores_a_hosted_history_reader_without_authority() {
    let (root, host, mut saved) = upgrade_fixture();
    let cwd = root.path().join("deleted-project");
    let config = root.path().join("claude-config");
    let project: String = cwd
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let transcript = config
        .join("projects")
        .join(project)
        .join("12345678-1234-4234-8234-123456789abc.jsonl");
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    std::fs::write(&transcript, serde_json::json!({"type":"user","uuid":"saved-prompt","parentUuid":null,"sessionId":"12345678-1234-4234-8234-123456789abc","message":{"role":"user","content":"A prompt saved before the worktree was removed"}}).to_string() + "\n").unwrap();
    saved.launch.provider = Provider::Claude;
    saved.launch.recipe.program = "claude".into();
    saved.launch.recipe.working_directory = cwd;
    saved.launch.recipe.environment = BTreeMap::from([(
        "CLAUDE_CONFIG_DIR".into(),
        config.to_string_lossy().into_owned(),
    )]);
    saved.source.launch = saved.launch.clone();
    saved.source.proof = None;
    let response = start(
        &host,
        1,
        saved.source.clone(),
        None,
        false,
        None,
        Default::default(),
    )
    .unwrap();
    assert!(matches!(response, ServerResponse::ChatAttached { .. }));
    let handle = host.lock().unwrap_or_else(|p| p.into_inner()).chats[&saved.source.id]
        .handle()
        .clone();
    handle.set_visible(true);
    // The reader's exit ends the saved frame it applies after attach.
    let snapshot = crate::test_timing::wait_for("the saved reader to apply its frame", || {
        handle.snapshot(None).filter(|snapshot| snapshot.exited)
    });
    assert_eq!(snapshot.session_id, saved.launch.session_id);
    assert_eq!(snapshot.items.len(), 1);
    assert!(!handle.owns_work());
    assert!(
        handle.confirmed_session_id().is_none(),
        "disk identity is not provider confirmation"
    );
    assert!(
        !handle
            .execution_environment()
            .0
            .contains_key(crate::agent_execution::AUTHORITY_ENV)
    );
    assert!(
        handle
            .command(chat::Command::Prompt {
                text: "do not run".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send
            })
            .unwrap_err()
            .contains("read-only")
    );
    handle.command(chat::Command::Refresh).unwrap();
    let failure = restore_upgrade(&host, &saved).unwrap_err();
    assert!(failure.contains("only its conversation history can be opened"));
    assert!(
        host.lock()
            .unwrap_or_else(|p| p.into_inner())
            .upgrade_chats
            .is_empty()
    );
    handle.close().unwrap();
}

/// All to one question, so its plan stays the one in hand.
const LONG_ANSWERS: usize = 300;

/// A saved Claude conversation too long to read at once, which wrote its plan
/// before its first answer, and `last` after its newest answer.
fn long_saved_claude(last: Option<Value>) -> (tempfile::TempDir, SharedHost, Session) {
    use std::io::Write as _;

    let (root, host, saved) = upgrade_fixture();
    let registry =
        crate::host::model::Registry::at(&root.path().join("long-chat-model.sqlite")).unwrap();
    host.services()
        .set_execution_registry(Some(Arc::new(std::sync::Mutex::new(registry))));
    let cwd = root.path().join("deleted-project");
    let config = root.path().join("claude-config");
    let project: String = cwd
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let mut session = saved.source;
    let id = session.launch.session_id.clone().unwrap();
    let transcript = config
        .join("projects")
        .join(project)
        .join(format!("{id}.jsonl"));
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    let mut file = std::io::BufWriter::new(std::fs::File::create(&transcript).unwrap());
    let mut parent = None;
    let mut write = |uuid: String, mut record: Value| {
        record["uuid"] = json!(uuid);
        record["parentUuid"] = json!(parent.replace(uuid));
        record["sessionId"] = json!(id);
        writeln!(file, "{record}").unwrap();
    };
    // What a tool kept beside its result makes a transcript long, not its rows.
    let kept = "x".repeat(24 * 1024);
    write(
        "ask".into(),
        json!({"type":"user","message":{"role":"user","content":"Question"}}),
    );
    write(
        "plan".into(),
        json!({"type":"assistant","message":{"role":"assistant","content":[
            {"type":"tool_use","id":"todo","name":"TodoWrite","input":{"todos":[
                {"content":"Land the fix","status":"in_progress"}
            ]}},
            {"type":"tool_use","id":"build","name":"Bash","input":{"command":"make"}}
        ]}}),
    );
    write(
        "planned".into(),
        json!({"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"todo","content":"Todos have been modified successfully."}
        ]}}),
    );
    for turn in 0..LONG_ANSWERS {
        write(
            format!("answer-{turn}"),
            json!({"type":"assistant","kept":[&kept, &kept, &kept],
                "message":{"role":"assistant","content":[{"type":"text","text":format!("Answer {turn}")}]}}),
        );
    }
    if let Some(last) = last {
        write("last".into(), last);
    }
    drop(file);
    let length = std::fs::metadata(&transcript).unwrap().len();
    assert!(
        chat::protocol::claude_history_endings(length)
            .next()
            .is_some(),
        "{length} bytes are read at once"
    );
    session.launch.provider = Provider::Claude;
    session.launch.recipe.program = "claude".into();
    session.launch.recipe.working_directory = cwd;
    session.launch.recipe.environment = BTreeMap::from([(
        "CLAUDE_CONFIG_DIR".into(),
        config.to_string_lossy().into_owned(),
    )]);
    session.proof = None;
    (root, host, session)
}

/// Opens `session` as the Resume picker does.
fn open_long_saved(host: &SharedHost, session: Session) -> (Handle, chat::Snapshot) {
    let id = session.id;
    let response = super::capacity::open_saved_history(host, 1, session).unwrap();
    assert!(matches!(response, ServerResponse::ChatAttached { .. }));
    let handle = host.lock().unwrap_or_else(|p| p.into_inner()).chats[&id]
        .handle()
        .clone();
    handle.set_visible(true);
    let opened = crate::test_timing::wait_for("the saved reader to apply its frame", || {
        handle.snapshot(None).filter(|snapshot| snapshot.exited)
    });
    (handle, opened)
}

/// Reading it again would not bring it back, which the window goes by.
#[test]
fn a_saved_conversation_that_is_gone_says_so() {
    let (root, host, mut session) = long_saved_claude(None);
    std::fs::remove_dir_all(root.path().join("claude-config")).unwrap();
    for provider in [Provider::Claude, Provider::Antigravity] {
        session.launch.provider = provider;
        let home = root.path().to_str().unwrap().to_owned();
        let environment = &mut session.launch.recipe.environment;
        environment.insert("HOME".into(), home);
        let refused = super::capacity::open_saved_history(&host, 1, session.clone()).unwrap_err();
        assert_eq!(refused.message, chat::failure::HISTORY_NOT_SAVED);
    }
}

/// A saved Claude conversation too long to read at once opens on its newest
/// messages, and paging back reads all of it.
#[test]
fn a_long_saved_claude_conversation_opens_from_its_end_and_pages_to_its_start() {
    let (_root, host, session) = long_saved_claude(None);
    let (handle, opened) = open_long_saved(&host, session);
    let last = opened.items.last().unwrap();
    assert!(
        matches!(&last.content, chat::ItemContent::Text { text, .. } if text == &format!("Answer {}", LONG_ANSWERS - 1)),
        "{last:?}"
    );
    assert!(opened.has_earlier);
    assert!(
        opened.plan.is_empty(),
        "the plan is only in what was not read yet: {:?}",
        opened.plan
    );
    let first = |snapshot: &chat::Snapshot| {
        snapshot.items.first().is_some_and(|item| {
            matches!(&item.content, chat::ItemContent::Text { text, .. } if text == "Question")
        })
    };
    let error = opened.error.clone();
    let mut snapshot = opened;
    for _ in 0..LONG_ANSWERS {
        if first(&snapshot) {
            break;
        }
        handle.command(chat::Command::LoadEarlier).unwrap();
        snapshot = crate::test_timing::wait_for("the earlier page", || {
            handle
                .snapshot(None)
                .filter(|snapshot| !snapshot.history_loading)
        });
        assert_eq!(snapshot.error, error);
    }
    assert!(first(&snapshot), "{:?}", snapshot.items.first());
    assert!(!snapshot.has_earlier);
    assert_eq!(snapshot.plan.len(), 1);
    handle.close().unwrap();
}

/// Starts `host` again with just `rows` saved of which mode each conversation is
/// to have, as 0.2.26 and every version since writes them.
fn keep_modes(host: &SharedHost, rows: &[(&str, &str)]) {
    let rows = rows
        .iter()
        .map(|(name, mode)| ((*name).into(), (*mode).into()))
        .collect();
    let registry = super::super::agent_execution::registry(host).unwrap();
    let mut registry = registry.lock().unwrap();
    registry.save_owed_modes(&rows).unwrap();
    host.services().owed_modes().start_again(&registry);
}

/// Saves that a window shows `session`.
fn show_in_a_pane(host: &SharedHost, session: &Session) {
    use crate::workspace_model::{
        ModelEdit,
        views::{Pane, Scope},
    };
    // The folder that the chat's own was deleted from.
    let project = session.launch.recipe.working_directory.parent().unwrap();
    let channel = crate::model::ChannelId::new();
    let pane = Pane {
        id: crate::model::CardId::new(),
        title: "Saved".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 1.0,
        kind: crate::model::CardKind::Chat(session.clone()),
        scope: None,
    };
    let registry = super::super::agent_execution::registry(host).unwrap();
    let mut registry = registry.lock().unwrap();
    for edit in [
        ModelEdit::OpenProject {
            repository: project.to_owned(),
            name: "Saved".into(),
            kind: crate::model::ProjectKind::Folder,
        },
        ModelEdit::CreateChannel {
            id: channel,
            repository: project.to_owned(),
            title: "Saved".into(),
            title_source: Default::default(),
            checkout: None,
        },
        ModelEdit::SeedView {
            scope: Scope::Channel(channel),
            closed: Vec::new(),
            panes: vec![pane],
        },
    ] {
        registry.apply(&edit).unwrap();
    }
}

/// What a window that reads `session` is told of its settings: the permission
/// mode, the model and the effort.
fn saved_settings(
    host: &SharedHost,
    session: &Session,
) -> (Option<String>, Option<String>, Option<String>) {
    let mut session = session.clone();
    session.id = TerminalId::new();
    session.proof = None;
    let (handle, opened) = open_long_saved(host, session);
    handle.close().unwrap();
    (
        opened.permission_mode,
        opened.selected_model,
        opened.reasoning,
    )
}

/// Nothing runs that could be asked, and the next message goes on in these.
#[test]
fn a_saved_codex_conversation_opens_with_the_settings_it_goes_on_with() {
    let (root, host, mut session) = long_saved_claude(None);
    let id = session.launch.session_id.clone().unwrap();
    let home = root.path().join("codex-home");
    let day = home.join("sessions/2026/12/30");
    std::fs::create_dir_all(&day).unwrap();
    let rollout = day.join(format!("rollout-2026-12-30T09-34-43-{id}.jsonl"));
    session.launch.provider = Provider::Codex;
    session.launch.recipe.program = "codex".into();
    session.launch.recipe.environment = BTreeMap::from([
        ("CODEX_HOME".into(), home.to_str().unwrap().into()),
        ("HOME".into(), root.path().to_str().unwrap().into()),
    ]);
    let full = json!({"type": "disabled"});
    let reads = json!({"type": "managed", "network": "restricted", "file_system": {
        "type": "restricted", "entries": [
            {"path": {"type": "special", "value": {"kind": "root"}}, "access": "read"}
        ],
    }});
    let mut denies = reads.clone();
    denies["file_system"]["entries"]
        .as_array_mut()
        .unwrap()
        .push(json!({"path": {"type": "path", "path": "/secret"}, "access": "deny"}));
    // As Codex 0.177 writes them, what each is first.
    let records = |approval: &str, profile: &Value| {
        let at = "2026-12-30T09:34:45.181Z";
        let settings = format!(
            r#""approval_policy":"{approval}","permission_profile":{profile},"model":"gpt-6.3-astra""#
        );
        [
            format!(r#""session_meta","payload":{{"id":"{id}","timestamp":"{at}","cwd":"/project","cli_version":"0.177.1"}}"#),
            r#""event_msg","payload":{"type":"task_started","turn_id":"turn"}"#.into(),
            format!(r#""turn_context","payload":{{"turn_id":"turn",{settings},"effort":"high"}}"#),
            format!(r#""event_msg","payload":{{"type":"thread_settings_applied","thread_id":"{id}","thread_settings":{{{settings},"reasoning_effort":"high"}}}}"#),
            r#""response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Question"}]}"#.into(),
        ]
        .map(|record| format!("{{\"timestamp\":\"{at}\",\"type\":{record}}}\n"))
        .concat()
    };
    let (dated, most) = (format!("known:{id}"), format!("most:{id}"));
    let (before, after) = ("1767000000000", "4102444800000");
    let kept = |mode, known| vec![(id.as_str(), mode), (dated.as_str(), known)];
    for (case, approval, profile, rows, mode) in [
        ("nobody chose one", "never", &full, vec![], Some("yolo")),
        (
            "a narrower one was chosen",
            "never",
            &full,
            kept("readOnly", after),
            Some("readOnly"),
        ),
        (
            "a wider one was chosen last",
            "on-request",
            &reads,
            kept("yolo", after),
            Some("yolo"),
        ),
        (
            "it was narrowed in a terminal since",
            "on-request",
            &reads,
            kept("yolo", before),
            Some("readOnly"),
        ),
        (
            "it has less than the most it was given",
            "on-request",
            &reads,
            vec![(most.as_str(), "workspaceWrite")],
            Some("readOnly"),
        ),
        (
            "it has more than the most it is to have",
            "never",
            &full,
            vec![(most.as_str(), "workspaceWrite")],
            None,
        ),
        ("no mode says it", "on-request", &denies, vec![], None),
        (
            "no mode says what it was narrowed to",
            "on-request",
            &denies,
            kept("yolo", before),
            None,
        ),
    ] {
        std::fs::write(&rollout, records(approval, profile)).unwrap();
        // Codex last wrote it long before anything was `known` here.
        let file = std::fs::File::options().write(true).open(&rollout).unwrap();
        file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_798_623_285))
            .unwrap();
        keep_modes(&host, &rows);
        let (told, model, effort) = saved_settings(&host, &session);
        assert_eq!(told.as_deref(), mode, "{case}");
        assert_eq!(model.as_deref(), Some("gpt-6.3-astra"), "{case}");
        assert_eq!(effort.as_deref(), Some("high"), "{case}");
    }
}

/// Claude Code starts in the mode of its launch again, whatever it had last, so
/// a mode is only told where nothing says otherwise.
#[test]
fn a_saved_claude_conversation_opens_with_the_settings_it_goes_on_with() {
    let sent = json!({
        "type": "user", "timestamp": "2026-12-30T09:34:45.181Z", "permissionMode": "acceptEdits",
        "message": {"role": "user", "content": "Go on"},
    });
    let (root, host, mut session) = long_saved_claude(Some(sent));
    let home = root.path().to_str().unwrap().to_owned();
    let environment = &mut session.launch.recipe.environment;
    environment.insert("HOME".into(), home);
    let id = session.launch.session_id.clone().unwrap();
    show_in_a_pane(&host, &session);
    // One whose agent hadn't named the conversation yet is kept for its chat.
    let chat = session.id.to_string();
    for (launched, kept, mode) in [
        (Some("acceptEdits"), None, Some("acceptEdits")),
        (Some("plan"), None, None),
        (
            Some("plan"),
            Some((&id, "acceptEdits")),
            Some("acceptEdits"),
        ),
        (
            Some("plan"),
            Some((&chat, "acceptEdits")),
            Some("acceptEdits"),
        ),
        (
            None,
            Some((&id, "bypassPermissions")),
            Some("bypassPermissions"),
        ),
    ] {
        session.launch.recipe.arguments = launched
            .map(|mode| format!("--permission-mode={mode}"))
            .into_iter()
            .collect();
        let rows: Vec<_> = kept
            .map(|(name, mode)| (name.as_str(), mode))
            .into_iter()
            .collect();
        keep_modes(&host, &rows);
        let (told, model, effort) = saved_settings(&host, &session);
        assert_eq!(told.as_deref(), mode, "{launched:?} {kept:?}");
        assert_eq!(model.as_deref(), Some("default"), "nothing names one");
        assert_eq!(effort, None);
    }
    // It is started with these, whatever answered last.
    session.launch.recipe.arguments = vec!["--model=opus".into(), "--effort=low".into()];
    let (_, model, effort) = saved_settings(&host, &session);
    assert_eq!(model.as_deref(), Some("opus"));
    assert_eq!(effort.as_deref(), Some("low"));

    // An agent's own model and effort count before those, as does having none.
    let registry = root.path().join("long-chat-model.sqlite");
    let registry = rusqlite::Connection::open(registry).unwrap();
    for (own, told) in [
        (json!({}), ("default", None)),
        (json!({"model": "haiku"}), ("haiku", None)),
        (
            json!({"model": "haiku", "reasoning_effort": "high"}),
            ("haiku", Some("high")),
        ),
    ] {
        let mut spec = own.clone();
        spec["provider"] = json!(Provider::Claude);
        let record = json!({"spec": spec, "session": {"Chat": {"launch": {"session_id": id}}}});
        registry
            .execute(
                "INSERT OR REPLACE INTO agents(id, origin, record, session_id, closed)
                 VALUES ('agent', 'user', ?1, ?2, 0)",
                [record.to_string(), chat.clone()],
            )
            .unwrap();
        let (_, model, effort) = saved_settings(&host, &session);
        assert_eq!(
            (model.as_deref(), effort.as_deref()),
            (Some(told.0), told.1),
            "{own}"
        );
    }
}

/// Its newest message answers a call from its start, so no end of it is
/// enough to show that message.
#[test]
fn a_long_saved_claude_conversation_whose_end_needs_its_start_is_read_whole() {
    let (_root, host, session) = long_saved_claude(Some(
        json!({"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"build","content":"Built"}
        ]}}),
    ));
    let (handle, opened) = open_long_saved(&host, session);
    assert!(opened.has_earlier);
    assert_eq!(opened.plan.len(), 1);
    handle.close().unwrap();
}

#[test]
fn distinct_recovery_candidates_share_one_conversation_spawn_claim() {
    let (_directory, host, saved) = upgrade_fixture();
    let barrier = Arc::new(std::sync::Barrier::new(3));
    let mut candidates = Vec::new();
    for client in [1, 2] {
        let mut candidate = saved.source.clone();
        candidate.id = TerminalId::new();
        candidate.proof = None;
        let host = Arc::clone(&host);
        let barrier = Arc::clone(&barrier);
        candidates.push(thread::spawn(move || {
            barrier.wait();
            (
                client,
                start(
                    &host,
                    client,
                    candidate,
                    None,
                    false,
                    None,
                    Default::default(),
                ),
            )
        }));
    }
    barrier.wait();
    let outcomes = candidates
        .into_iter()
        .map(|task| task.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        outcomes.iter().filter(|(_, result)| result.is_ok()).count(),
        1
    );
    let (client, id) = outcomes
        .into_iter()
        .find_map(|(client, result)| match result {
            Ok(ServerResponse::ChatAttached { session, .. }) => Some((client, session.id)),
            _ => None,
        })
        .unwrap();
    let mut retry = saved.source;
    retry.id = TerminalId::new();
    retry.proof = None;
    assert!(start(&host, 3, retry, None, false, None, Default::default()).is_err());
    assert_eq!(host.lock().unwrap().chats.len(), 1);
    process(&host, client, ClientRequest::ChatClose { chat_id: id }).unwrap();
}

#[test]
fn durable_terminal_commit_retires_evidence_after_terminal_retirement() {
    let (_directory, host, saved) = upgrade_fixture();
    let source_id = saved.source.id;
    let recipe = saved.launch.terminal_recipe().unwrap();
    let terminal_id = TerminalId::new();
    let terminal = crate::model::TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: terminal_id,
        launch: recipe.clone(),
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
        resume_hint: None,
        transcript_path: None,
    };
    host.lock()
        .unwrap_or_else(|p| p.into_inner())
        .chat_handoffs
        .insert(
            source_id,
            TerminalHandoff::new(
                saved.source,
                terminal,
                1,
                BTreeMap::new(),
                Instant::now() + ACKNOWLEDGEMENT_GRACE,
            ),
        );
    // No terminal record remains, but the proof-bound terminal ID still
    // names the durable replacement. EOF/terminal close did not consume it.
    for _ in 0..2 {
        assert!(matches!(
            process(&host, 1, ClientRequest::ChatCommitTerminal { terminal_id }).unwrap(),
            ServerResponse::Accepted
        ));
    }
    assert!(
        !host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chat_handoffs
            .contains_key(&source_id)
    );
}

#[test]
fn muse_return_refuses_an_unrepresentable_live_mode_before_closing() {
    let (host, chat_id, handle) = muse_return_actor(false);
    let failure = process(&host, 1, ClientRequest::ChatReturnTerminal { chat_id }).unwrap_err();
    assert!(
        failure
            .message
            .contains("no equivalent for Deny unmatched actions"),
        "{failure:?}"
    );
    assert!(!handle.is_completed());
    {
        let state = host.lock().unwrap();
        assert!(!state.chats[&chat_id].returning_terminal());
        assert!(state.terminals.is_empty());
    }
    handle.close().unwrap();
}

#[test]
fn a_return_whose_close_fails_leaves_an_ordinary_stopped_chat() {
    let (host, chat_id, handle) = muse_return_actor(true);
    let instance = host.lock().unwrap().chats[&chat_id].execution_instance();
    // Without a registry this can't be saved, which fails the close once the
    // provider has stopped.
    crate::host::agent_execution::observed(
        &host,
        chat_id,
        instance,
        crate::model::RunId::new(),
        crate::agent_execution::Update::Waiting,
    );
    let failure = process(&host, 1, ClientRequest::ChatReturnTerminal { chat_id }).unwrap_err();
    assert!(
        failure.message.contains("pending run observations"),
        "{failure:?}"
    );
    assert!(handle.is_completed());
    let state = host.lock().unwrap();
    assert!(
        !state.chats[&chat_id].returning_terminal(),
        "the chat waits for a terminal that never comes, so nothing can start in it"
    );
    assert!(state.terminals.is_empty());
}

#[test]
fn muse_return_leaves_a_reopenable_chat_if_its_mode_changes_during_close() {
    muse_return_during_close(false);
}

#[test]
fn muse_return_reopens_a_chat_with_its_stopped_original_terminal() {
    muse_return_during_close(true);
}

fn muse_return_during_close(converted: bool) {
    use crate::chat::client::ClientHandle;
    use std::os::unix::{fs::PermissionsExt, net::UnixStream};

    if isolated_chat_case("CAGENTS_MUSE_HANDOFF_FIXTURE") {
        return;
    }
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    let root = home.parent().unwrap();
    let install = |path: &str, content: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        path
    };
    install(".cagents-fixture-root", "");
    install(
        "scripts/fixture_home.py",
        include_str!("../../../../../scripts/fixture_home.py"),
    );
    install(
        "fake-acp-agent.py",
        include_str!("../../../../../tests/fixtures/fake-acp-agent.py"),
    );
    install("acp/deny-unmatched-on-cancel", "");
    std::fs::create_dir_all(root.join("config/muse")).unwrap();
    let provider = install(
        "muse",
        r#"#!/bin/sh
set -eu
root=$(dirname "$0")
if [ "$1" = resume ]; then
    touch "$root/terminal-started"
    exit 1
fi
export FAKE_ACP_STATE="$root/acp"
export FAKE_ACP_LOG="$root/acp/frames.log"
export FAKE_ACP_SHAPE=muse
exec /usr/bin/python3 "$root/fake-acp-agent.py" "$@"
"#,
    );
    std::fs::set_permissions(&provider, std::fs::Permissions::from_mode(0o700)).unwrap();
    // Chat prefers this name, and would take an installed one from `PATH`.
    std::os::unix::fs::symlink(&provider, root.join("muse-upstream")).unwrap();
    let host = completion_wake_host();
    let connect = |session, intent, client| {
        let (stream, peer) = UnixStream::pair().unwrap();
        let host = host.clone();
        let serving =
            thread::spawn(move || super::super::client::serve_fixture_user(peer, client, host));
        (
            ClientHandle::fixture_connect(stream, session, intent, None),
            serving,
        )
    };
    let mut session = chat::fresh_session(
        Provider::Muse,
        TerminalId::new(),
        root.to_owned(),
        &crate::account::Account::system(Provider::Muse),
    )
    .unwrap();
    session.launch.recipe.program = provider.to_str().unwrap().into();
    let chat_id = session.id;
    let former_terminal = converted.then(|| {
        // Construct the old completed worker and descriptor a conversion
        // retains while its native chat runs.
        host.lock().unwrap().register_client(9);
        let launch = LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), "exit 0".into()],
            working_directory: root.to_owned(),
            environment: BTreeMap::new(),
            unset_environment: Default::default(),
        };
        let terminal = crate::model::TerminalSession {
            id: chat_id,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: launch.clone(),
            continuity: crate::model::TerminalContinuity::RelaunchAvailable {
                recipe: launch,
                last_exit: None,
            },
            resume_hint: None,
            transcript_path: None,
        };
        let descriptor =
            super::super::state::spawn_terminal(&host, 9, terminal, Default::default()).unwrap();
        let worker = host.lock().unwrap().terminals[&chat_id].handle.clone();
        completion_wait_until(|| worker.is_completed());
        let record = host.lock().unwrap().terminals.remove(&chat_id).unwrap();
        (descriptor.session, record)
    });
    let (client, serving) = connect(session, chat::Intent::Start, 1);
    let client = client.unwrap();
    let handle = host.lock().unwrap().chats[&chat_id].handle();
    completion_wait_until(|| handle.snapshot(None).is_some_and(|snapshot| snapshot.ready));
    let original_worker = former_terminal
        .as_ref()
        .map(|(_, terminal)| terminal.handle.clone());
    let (client, serving) = if let Some((terminal, worker)) = former_terminal {
        {
            let mut state = host.lock().unwrap();
            let record = state.chats.get_mut(&chat_id).unwrap();
            record.set_terminal(Some(Box::new(terminal)));
            record.paired_terminal = Some(worker.handle.clone());
            state.terminals.insert(chat_id, worker);
        }
        drop(client);
        serving.join().unwrap();
        let source = host.lock().unwrap().chats[&chat_id].current_session();
        let (client, serving) = connect(source, chat::Intent::RestoreExisting, 1);
        (client.unwrap(), serving)
    } else {
        (client, serving)
    };
    let source = host.lock().unwrap().chats[&chat_id].current_session();
    let session_id = source.launch.session_id.clone().unwrap();
    let (unadmitted, unadmitted_server) = connect(source.clone(), chat::Intent::Resume, 2);
    assert!(
        unadmitted.is_err(),
        "ordinary running Muse chats do not have a resume receipt"
    );
    unadmitted_server.join().unwrap();
    client
        .send(Command::Prompt {
            text: "hold".into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        })
        .unwrap();
    let frames = || {
        std::fs::read_to_string(root.join("acp/frames.log"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>()
    };
    completion_wait_until(|| {
        frames()
            .iter()
            .any(|frame| frame["method"] == "session/prompt")
    });
    let failure = client.return_terminal().unwrap_err();
    assert_eq!(
        failure.recovery,
        chat::Recovery::TerminalHandoffSourceClosed,
        "{failure:?}"
    );
    assert_eq!(client.return_terminal().unwrap_err(), failure);
    assert!(handle.is_completed());
    {
        let state = host.lock().unwrap();
        assert!(!state.chats[&chat_id].returning_terminal());
        assert_eq!(state.terminals.len(), usize::from(converted));
        assert!(state.handoff_terminals.is_empty());
    }
    assert!(
        frames()
            .iter()
            .all(|frame| frame["method"] != "session/load")
    );
    let mut wrong = source.clone();
    wrong.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    let (refused, refused_server) = connect(wrong, chat::Intent::Resume, 3);
    assert!(refused.is_err());
    refused_server.join().unwrap();
    let (reopened, reopened_server) = connect(source.clone(), chat::Intent::Resume, 4);
    let reopened = reopened.unwrap();
    assert_eq!(reopened.session(), source);
    if let Some(original) = original_worker {
        let state = host.lock().unwrap();
        assert!(state.terminals[&chat_id].handle.same_worker(&original));
        assert!(original.is_completed());
    }
    assert!(reopened.snapshot().ready);
    assert_eq!(
        reopened.snapshot().permission_mode.as_deref(),
        Some("dontAsk")
    );
    let (retry, retry_server) = connect(source, chat::Intent::Resume, 5);
    let retry = retry.unwrap();
    let frames = frames();
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame["method"] == "session/new")
            .count(),
        1
    );
    let loads: Vec<_> = frames
        .iter()
        .filter(|frame| frame["method"] == "session/load")
        .collect();
    assert_eq!(loads.len(), 1, "a repeated resume must attach");
    assert_eq!(loads[0]["params"]["sessionId"], session_id);
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame["method"] == "session/prompt")
            .count(),
        1
    );
    assert!(!root.join("terminal-started").exists());
    drop(retry);
    reopened.close().unwrap();
    drop(reopened);
    drop(client);
    for server in [serving, reopened_server, retry_server] {
        server.join().unwrap();
    }
}

fn muse_return_actor(changes_during_close: bool) -> (SharedHost, TerminalId, Handle) {
    const SESSION_ID: &str = "12345678-1234-4234-8234-123456789abc";

    struct ModeOnInterrupt {
        mode: &'static str,
        busy: bool,
    }
    impl Adapter for ModeOnInterrupt {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            assert_eq!(command, Command::Interrupt);
            Ok(Step {
                events: vec![
                    Event::PermissionMode(Some("dontAsk".into())),
                    Event::Status {
                        busy: false,
                        detail: "Interrupted".into(),
                    },
                ],
                ..Step::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::Session {
                        id: SESSION_ID.into(),
                        title: None,
                    },
                    Event::Ready(true),
                    Event::PermissionMode(Some(self.mode.into())),
                    Event::Status {
                        busy: self.busy,
                        detail: "Muse".into(),
                    },
                ],
                ..Step::default()
            })
        }
    }

    let host = completion_wake_host();
    let chat_id = TerminalId::new();
    let recipe = LaunchRecipe {
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    };
    let spec = ProcessSpec::from(&recipe);
    let mode = if changes_during_close {
        "auto"
    } else {
        "dontAsk"
    };
    // A provider frame confirms the ID. The initial projection alone carries
    // no authority to start an exact terminal handoff.
    let mut initial = Step {
        writes: vec![json!({"ready": true})],
        ..Step::default()
    };
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let handle = Handle::start(
        spec,
        Box::new(ModeOnInterrupt {
            mode,
            busy: changes_during_close,
        }),
        initial,
        store,
        None,
        |_| {},
    )
    .unwrap();
    completion_wait_until(|| {
        handle.confirmed_session_id().as_deref() == Some(SESSION_ID)
            && handle
                .snapshot(None)
                .is_some_and(|snapshot| snapshot.permission_mode.as_deref() == Some(mode))
    });
    completion_wake_record(
        &host,
        chat_id,
        uuid::Uuid::new_v4(),
        handle.clone(),
        chat::Launch {
            provider: Provider::Muse,
            recipe: LaunchRecipe {
                program: "muse".into(),
                arguments: vec!["--approval-mode".into(), "never".into()],
                ..recipe
            },
            session_id: Some(SESSION_ID.into()),
            draft_model: None,
        },
    );
    host.lock()
        .unwrap()
        .chats
        .get_mut(&chat_id)
        .unwrap()
        .stream()
        .subscribers
        .insert(1, true);
    (host, chat_id, handle)
}

#[test]
pub(in crate::host) fn standalone_credentials_survive_failed_and_retried_terminal_handoff_without_persistence()
 {
    if !super::super::state::tests::upgrade_fixture_in_fresh_process() {
        return;
    }
    let (directory, host, saved) = upgrade_fixture();
    std::fs::write(
        directory.path().join("omp"),
        r#"#!/usr/bin/python3
import json, os, pathlib, sys, time
assert os.environ["ANTHROPIC_API_KEY"] == "gui-only-key"
assert os.environ["HTTPS_PROXY"] == "http://user:password@proxy.invalid:8080"
assert os.environ["PI_CACHE_RETENTION"] == "long"
assert os.environ["GIT_CONFIG_KEY_0"] == "http.extraHeader"
assert os.environ["GIT_CONFIG_VALUE_0"] == "Authorization: Bearer git-private-token"
assert "PI_TOOL_BRIDGE_TOKEN" not in os.environ
identity = "12345678-1234-4234-8234-123456789abc"
if "--mode" not in sys.argv:
    assert sys.argv[sys.argv.index("--resume") + 1] == identity
    with pathlib.Path("terminal-starts").open("a") as starts:
        starts.write("ok\n")
    for line in sys.stdin:
        pass
    sys.exit(0)
pathlib.Path("environment-received").write_text("ok")
print(json.dumps({"type": "ready"}), flush=True)
for line in sys.stdin:
    while not pathlib.Path("publish-identity").exists():
        time.sleep(0.01)
    request = json.loads(line)
    data = {"sessionId": identity, "messages": []}
    print(json.dumps({"type": "response", "id": request["id"], "command": request["type"], "success": True, "data": data}), flush=True)
"#,
    )
    .unwrap();
    let mut session = saved.source;
    session.proof = None;
    session.launch.session_id = None;
    let execution_environment = crate::terminal_ipc::ChatExecutionEnvironment(BTreeMap::from([
        ("ANTHROPIC_API_KEY".into(), "gui-only-key".into()),
        (
            "HTTPS_PROXY".into(),
            "http://user:password@proxy.invalid:8080".into(),
        ),
        ("PI_CACHE_RETENTION".into(), "long".into()),
        ("GIT_CONFIG_COUNT".into(), "1".into()),
        ("GIT_CONFIG_KEY_0".into(), "http.extraHeader".into()),
        (
            "GIT_CONFIG_VALUE_0".into(),
            "Authorization: Bearer git-private-token".into(),
        ),
    ]));
    let request = ClientRequest::ChatStart {
        session: session.clone(),
        source: None,
        terminate_source: false,
        execution_environment,
    };
    assert!(!format!("{request:?}").contains("gui-only-key"));
    assert!(!format!("{request:?}").contains("user:password"));
    let response = process(&host, 1, request).unwrap();
    let ServerResponse::ChatAttached {
        session: attached, ..
    } = response
    else {
        panic!("standalone chat did not attach");
    };
    assert!(
        !attached
            .launch
            .recipe
            .environment
            .contains_key("ANTHROPIC_API_KEY")
    );
    assert!(
        !attached
            .launch
            .recipe
            .environment
            .contains_key("HTTPS_PROXY")
    );
    let handle = host.lock().unwrap_or_else(|p| p.into_inner()).chats[&session.id]
        .handle()
        .clone();
    let resources_alive = handle.resource_lifetime();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !directory.path().join("environment-received").exists() {
        assert!(
            Instant::now() < deadline,
            "provider did not receive GUI execution environment"
        );
        thread::sleep(Duration::from_millis(10));
    }
    // A successful process spawn is not a durable fresh conversion boundary.
    let mut launch = attached.launch.clone();
    assert!(confirm_fresh_session(&handle, &mut launch, Instant::now(), || false).is_err());
    assert_eq!(launch.session_id, None);
    std::fs::write(directory.path().join("publish-identity"), "").unwrap();
    confirm_fresh_session(
        &handle,
        &mut launch,
        Instant::now() + Duration::from_secs(60),
        || false,
    )
    .unwrap();
    assert_eq!(
        launch.session_id.as_deref(),
        Some("12345678-1234-4234-8234-123456789abc")
    );
    assert!(launch.terminal_recipe().is_some());
    let capability = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .shutdown_preflight(Instant::now())
        .unwrap()
        .capability;
    let failure = super::super::state::prepare_upgrade(&host, capability, false).unwrap_err();
    assert!(failure.message.contains("execution environment"));
    assert!(!handle.is_completed());
    assert!(
        !host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .shutting_down()
    );

    // Losing the executable after native startup must retain the selected
    // account for retry, even though the native actor has already closed.
    std::fs::rename(
        directory.path().join("omp"),
        directory.path().join("held-omp"),
    )
    .unwrap();
    assert!(
        process(
            &host,
            1,
            ClientRequest::ChatReturnTerminal {
                chat_id: session.id
            }
        )
        .is_err()
    );
    assert!(handle.is_completed());
    assert!(
        host.lock()
            .unwrap_or_else(|p| p.into_inner())
            .chats
            .contains_key(&session.id)
    );
    assert!(
        !host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chat_handoffs
            .contains_key(&session.id)
    );
    assert!(
        !host.lock().unwrap_or_else(|p| p.into_inner()).chats[&session.id].returning_terminal(),
        "a chat whose terminal never came waits for none, or no update could go on"
    );
    std::fs::rename(
        directory.path().join("held-omp"),
        directory.path().join("omp"),
    )
    .unwrap();
    // An earlier switch may leave a terminal that started and couldn't take
    // the chat's place. No pane shows it, so the next switch closes it.
    let recipe = LaunchRecipe {
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: directory.path().to_owned(),
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    };
    let leftover = crate::model::TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
        resume_hint: None,
        transcript_path: None,
    };
    crate::host::state::spawn_terminal(
        &host,
        1,
        leftover.clone(),
        crate::terminal_ipc::TerminalSpawnOptions::default(),
    )
    .unwrap();
    let leftover_worker = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        state.attach(1, leftover.id).unwrap();
        let record = state.chats.get_mut(&session.id).unwrap();
        record.set_returning_terminal(true);
        record.wait_for_terminal(leftover.id);
        state.settle_returning_chats();
        assert!(
            state.chats[&session.id].returning_terminal(),
            "the chat waits while that terminal runs"
        );
        state.terminals[&leftover.id].handle.clone()
    };
    let refused = process(
        &host,
        1,
        ClientRequest::ChatReturnTerminal {
            chat_id: session.id,
        },
    )
    .unwrap_err();
    assert!(
        refused.message.contains("open in another pane"),
        "{refused:?}"
    );
    assert!(!leftover_worker.is_completed());
    host.lock()
        .unwrap_or_else(|p| p.into_inner())
        .detach(1, leftover.id)
        .unwrap();
    let ServerResponse::ChatTerminal {
        session: terminal, ..
    } = process(
        &host,
        1,
        ClientRequest::ChatReturnTerminal {
            chat_id: session.id,
        },
    )
    .unwrap()
    else {
        panic!("native chat did not return its terminal");
    };
    assert!(terminal.continuity.live_proof().is_some());
    assert!(leftover_worker.is_completed());
    assert!(
        !host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .terminals
            .contains_key(&leftover.id)
    );
    drop(handle);
    assert!(
        !resources_alive(),
        "successful handoff retained closed actor resources"
    );
    {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        assert!(!state.chats.contains_key(&session.id));
        state.unregister_client(1);
        state.register_client(2);
    }
    assert!(
        process(
            &host,
            2,
            ClientRequest::ChatReturnTerminal {
                chat_id: session.id
            }
        )
        .is_err()
    );
    let ServerResponse::ChatAttached { snapshot, .. } = process(
        &host,
        2,
        ClientRequest::ChatAttach {
            session: attached.clone(),
        },
    )
    .unwrap() else {
        panic!("lost response did not permit exact reattachment");
    };
    assert!(snapshot.exited);
    assert_eq!(snapshot.session_id, launch.session_id);
    assert!(
        process(
            &host,
            2,
            ClientRequest::ChatClose {
                chat_id: session.id
            }
        )
        .is_err()
    );
    assert!(
        process(
            &host,
            2,
            ClientRequest::ChatStart {
                session: attached.clone(),
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            }
        )
        .is_err()
    );
    process(
        &host,
        2,
        ClientRequest::ChatVisibility {
            chat_id: session.id,
            visible: true,
        },
    )
    .unwrap();
    let ServerResponse::ChatSnapshot {
        snapshot: Some(polled),
        ..
    } = process(
        &host,
        2,
        ClientRequest::ChatRead {
            chat_id: session.id,
            after_generation: None,
        },
    )
    .unwrap()
    else {
        panic!("reattached receipt did not provide closed metadata");
    };
    assert!(polled.exited);
    let ServerResponse::ChatListed { sessions } =
        process(&host, 2, ClientRequest::ChatList).unwrap()
    else {
        panic!("inventory failed");
    };
    assert!(sessions.is_empty());
    let ServerResponse::ChatTerminal {
        session: repeated, ..
    } = process(
        &host,
        2,
        ClientRequest::ChatReturnTerminal {
            chat_id: session.id,
        },
    )
    .unwrap()
    else {
        panic!("lost handoff response was not replayed");
    };
    assert_eq!(repeated, terminal);
    let deadline = Instant::now() + Duration::from_secs(60);
    // The fixture creates this file before its buffered write reaches it.
    let terminal_starts = loop {
        let starts =
            std::fs::read_to_string(directory.path().join("terminal-starts")).unwrap_or_default();
        if !starts.is_empty() {
            break starts;
        }
        assert!(
            Instant::now() < deadline,
            "CLI did not receive the native execution environment"
        );
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(terminal_starts, "ok\n");
    for durable in [
        serde_json::to_string(&attached).unwrap(),
        serde_json::to_string(&terminal).unwrap(),
    ] {
        for secret in ["gui-only-key", "user:password", "git-private-token"] {
            assert!(!durable.contains(secret));
        }
    }
    let terminal_handle = host.lock().unwrap_or_else(|p| p.into_inner()).terminals[&terminal.id]
        .handle
        .clone();
    let capability = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .shutdown_preflight(Instant::now())
        .unwrap()
        .capability;
    let failure = super::super::state::prepare_upgrade(&host, capability, false).unwrap_err();
    assert!(failure.message.contains("not durably acknowledged"));
    process(
        &host,
        2,
        ClientRequest::ChatCommitTerminal {
            terminal_id: TerminalId::new(),
        },
    )
    .unwrap();
    assert!(
        host.lock()
            .unwrap_or_else(|p| p.into_inner())
            .chat_handoffs
            .contains_key(&session.id)
    );
    // Receipt remains replayable until the caller has durably saved this
    // exact replacement. Losing the commit response permits the same ACK.
    for _ in 0..2 {
        assert!(matches!(
            process(
                &host,
                2,
                ClientRequest::ChatCommitTerminal {
                    terminal_id: terminal.id,
                }
            )
            .unwrap(),
            ServerResponse::Accepted
        ));
    }
    assert!(
        !host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chat_handoffs
            .contains_key(&session.id)
    );
    assert!(
        process(
            &host,
            2,
            ClientRequest::ChatAttach {
                session: attached.clone()
            }
        )
        .is_err()
    );
    let capability = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .shutdown_preflight(Instant::now())
        .unwrap()
        .capability;
    let failure = super::super::state::prepare_upgrade(&host, capability, false).unwrap_err();
    assert!(failure.message.contains("execution environment"));
    assert!(!terminal_handle.is_completed());
    assert!(
        !host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .shutting_down()
    );
    terminal_handle.shutdown().unwrap();
}

#[test]
fn native_upgrade_restores_exact_provider_session_and_only_resolves_proven_source() {
    let (_directory, host, mut saved) = upgrade_fixture();
    saved.launch.recipe = saved.launch.terminal_recipe().unwrap();
    assert_ne!(saved.launch.recipe, saved.source.launch.recipe);
    restore_upgrade(&host, &saved).unwrap();
    let restored = resolve_upgrade(&host, &saved.source).unwrap();
    assert_eq!(restored.id, saved.source.id);
    assert_eq!(restored.launch.session_id, saved.launch.session_id);
    assert_eq!(restored.launch.recipe, saved.source.launch.recipe);
    assert_eq!(
        restored.proof.as_ref(),
        Some(host.lock().unwrap_or_else(|p| p.into_inner()).proof())
    );
    assert_ne!(restored.proof, saved.source.proof);
    let mut unissued = saved.source.clone();
    unissued.launch.session_id = Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into());
    assert!(
        resolve_upgrade(&host, &unissued).is_err(),
        "a matching old proof cannot substitute an unissued conversation"
    );
    assert!(saved.source.launch.session_id.is_some());
    unissued.launch.session_id = None;
    assert!(
        resolve_upgrade(&host, &unissued).is_err(),
        "known identity cannot be erased into manufactured pre-ID authority"
    );
    let mut wrong_source = saved.source.clone();
    wrong_source.proof = restored.proof;
    assert!(resolve_upgrade(&host, &wrong_source).is_err());
    let mut unrelated_thread = saved.source.clone();
    unrelated_thread.launch.session_id = Some("98765432-1234-4234-8234-123456789abc".into());
    assert!(resolve_upgrade(&host, &unrelated_thread).is_err());
    assert!(restore_upgrade(&host, &saved).is_err());
    let handle = host.lock().unwrap_or_else(|p| p.into_inner()).chats[&saved.source.id]
        .handle()
        .clone();
    handle.close().unwrap();
}

#[test]
fn a_restored_omp_actor_can_branch_and_upgrade_again() {
    use crate::upgrade::handoff::{Chat, Checkpoint, RecoveredChat, Store, restored_chat};

    let (directory, host, saved) = upgrade_fixture();
    let store = Store::open(directory.path()).unwrap();
    restore_upgrade(&host, &saved).unwrap();
    let first = resolve_upgrade(&host, &saved.source).unwrap();
    store
        .record_recovered(&[RecoveredChat {
            evidence: saved.clone(),
            replacement: first.clone(),
            aliases: Vec::new(),
        }])
        .unwrap();

    let handle = host.lock().unwrap().chats[&first.id].handle();
    // The restored actor confirms its conversation before OMP finishes
    // loading history over its structured connection, and refuses commands
    // until then. A loaded host stretches that gap.
    completion_wait_until(|| handle.is_ready());
    handle
        .command(chat::Command::Branch {
            id: Some("fixture-entry".into()),
        })
        .unwrap();
    let branch_id = "87654321-1234-4234-8234-123456789abc";
    let deadline = Instant::now() + Duration::from_secs(5);
    while handle.confirmed_session_id().as_deref() != Some(branch_id) {
        assert!(Instant::now() < deadline, "OMP did not confirm the branch");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(resolve_upgrade(&host, &saved.source).is_err());
    let mut branch = {
        let state = host.lock().unwrap();
        let record = &state.chats[&first.id];
        Chat {
            source: record.session(),
            launch: record.current_session().launch,
            previous_sources: state.upgrade_chats[&first.id].clone(),
        }
    };
    assert_eq!(branch.source, first);
    assert_eq!(branch.launch.session_id.as_deref(), Some(branch_id));
    store
        .preflight_recovered(std::slice::from_mut(&mut branch))
        .unwrap();
    assert_eq!(branch.source, first);
    let proof = first.proof.clone().unwrap();
    store
        .save(&Checkpoint::new(
            proof.clone(),
            vec![],
            vec![],
            vec![branch.clone()],
        ))
        .unwrap();
    handle.close().unwrap();

    let mut next_proof = proof;
    next_proof.host_incarnation = HostIncarnation::new("branch-successor");
    let next = Arc::new(crate::host::state::HostLock::new(HostState::new(
        next_proof.clone(),
    )));
    restore_upgrade(&next, &branch).unwrap();
    let confirmed = restored_chat(&branch.source, &branch.launch).unwrap();
    let replacement = resolve_upgrade(&next, &confirmed).unwrap();
    assert_eq!(replacement.launch.session_id.as_deref(), Some(branch_id));
    assert_eq!(replacement.proof.as_ref(), Some(&next_proof));
    assert!(resolve_upgrade(&next, &first).is_err());
    assert!(resolve_upgrade(&next, &saved.source).is_err());

    store
        .record_recovered(&[RecoveredChat {
            evidence: branch,
            replacement: replacement.clone(),
            aliases: Vec::new(),
        }])
        .unwrap();
    let recovered = store.recovered_chats().unwrap();
    assert!(recovered.proves(&confirmed, &replacement, &next_proof));
    assert!(!recovered.proves(&first, &replacement, &next_proof));
    let mut unrelated = confirmed;
    unrelated.launch.recipe.working_directory = "/another-project".into();
    assert!(!recovered.proves(&unrelated, &replacement, &next_proof));
    let handle = next.lock().unwrap().chats[&first.id].handle();
    handle.close().unwrap();
}

#[test]
fn native_upgrade_rejects_provider_substituting_another_conversation() {
    let (_directory, host, mut saved) = upgrade_fixture();
    saved.launch.recipe.environment.insert(
        "REPORTED_SESSION".into(),
        "98765432-1234-4234-8234-123456789abc".into(),
    );
    saved.source.launch.recipe.environment = saved.launch.recipe.environment.clone();
    assert!(restore_upgrade(&host, &saved).is_err());
    assert!(resolve_upgrade(&host, &saved.source).is_err());
    let handle = host.lock().unwrap_or_else(|p| p.into_inner()).chats[&saved.source.id]
        .handle()
        .clone();
    handle
        .close()
        .expect("failed provider teardown permits explicit retirement");
    assert!(
        handle.failure().is_some(),
        "the rejected session remains diagnosed"
    );
}

#[test]
fn terminal_close_retires_only_the_exact_closed_actors_recovered_pane_aliases() {
    let (directory, host, saved) = upgrade_fixture();
    restore_upgrade(&host, &saved).unwrap();
    let replacement = resolve_upgrade(&host, &saved.source).unwrap();
    let evidence = Arc::new(crate::upgrade::handoff::Store::open(directory.path()).unwrap());
    evidence
        .record_recovered(&[crate::upgrade::handoff::RecoveredChat {
            evidence: saved.clone(),
            replacement: replacement.clone(),
            aliases: Vec::new(),
        }])
        .unwrap();
    let handle = {
        let state = host.lock().unwrap();
        state.upgrade_evidence.replace(Some(evidence.clone()));
        state.chats[&saved.source.id].handle()
    };
    assert!(
        evidence
            .recovered_sources(&saved.source, &replacement)
            .unwrap()
            .is_some()
    );
    close_terminal_actor(&host, saved.source.id, &handle).unwrap();
    assert!(!host.lock().unwrap().chats.contains_key(&saved.source.id));
    assert!(
        evidence
            .recovered_sources(&saved.source, &replacement)
            .unwrap()
            .is_none()
    );
    // An old close receipt must not clear evidence for another live actor.
    restore_upgrade(&host, &saved).unwrap();
    let replacement = resolve_upgrade(&host, &saved.source).unwrap();
    evidence
        .record_recovered(&[crate::upgrade::handoff::RecoveredChat {
            evidence: saved.clone(),
            replacement: replacement.clone(),
            aliases: Vec::new(),
        }])
        .unwrap();
    close_terminal_actor(&host, saved.source.id, &handle).unwrap();
    assert!(
        evidence
            .recovered_sources(&saved.source, &replacement)
            .unwrap()
            .is_some()
    );
    let current = host.lock().unwrap().chats[&saved.source.id].handle();
    close_terminal_actor(&host, saved.source.id, &current).unwrap();
}

#[test]
fn upgrade_resolution_checks_durable_older_aliases_when_ram_has_only_newer_sources() {
    let (directory, host, mut saved) = upgrade_fixture();
    saved.launch.recipe = saved.launch.terminal_recipe().unwrap();
    restore_upgrade(&host, &saved).unwrap();
    let restored = resolve_upgrade(&host, &saved.source).unwrap();
    let evidence = Arc::new(crate::upgrade::handoff::Store::open(directory.path()).unwrap());
    let mut intermediate = restored.clone();
    intermediate.proof.as_mut().unwrap().host_incarnation =
        HostIncarnation::new("intermediate-daemon");
    evidence
        .record_recovered(&[crate::upgrade::handoff::RecoveredChat {
            evidence: saved.clone(),
            replacement: intermediate.clone(),
            aliases: Vec::new(),
        }])
        .unwrap();
    let newer = crate::upgrade::handoff::Chat {
        source: intermediate,
        launch: saved.launch.clone(),
        previous_sources: Vec::new(),
    };
    evidence
        .record_recovered(&[crate::upgrade::handoff::RecoveredChat {
            evidence: newer.clone(),
            replacement: restored.clone(),
            aliases: Vec::new(),
        }])
        .unwrap();
    {
        let mut state = host.lock().unwrap();
        state.upgrade_evidence.replace(Some(evidence));
        state.upgrade_chats.insert(
            saved.source.id,
            vec![crate::upgrade::handoff::ChatSource {
                source: newer.source,
                launch: newer.launch,
            }],
        );
    }
    assert_eq!(resolve_upgrade(&host, &saved.source).unwrap(), restored);
    for mutation in 0..4 {
        let mut changed = saved.source.clone();
        match mutation {
            0 => {
                changed.proof.as_mut().unwrap().host_incarnation =
                    HostIncarnation::new("unrelated-daemon")
            }
            1 => {
                changed
                    .launch
                    .recipe
                    .environment
                    .insert("HOME".into(), "/another-account".into());
            }
            2 => changed.launch.session_id = Some("98765432-1234-4234-8234-123456789abc".into()),
            _ => changed
                .launch
                .recipe
                .arguments
                .push("--changed-listener".into()),
        }
        assert!(resolve_upgrade(&host, &changed).is_err());
    }
    let handle = host.lock().unwrap().chats[&saved.source.id].handle();
    handle.close().unwrap();
}

#[test]
fn legacy_codex_upgrade_publishes_issued_arguments_and_hydrates_the_exact_thread() {
    const CHILD: &str = "CAGENTS_LEGACY_CODEX_UPGRADE_CONTRACT";
    let exact = thread::current()
        .name()
        .expect("named owning contract")
        .to_owned();
    if std::env::var(CHILD).as_deref() != Ok(exact.as_str()) {
        use crate::process::{CancellationToken, ProcessExecutor, SystemProcessExecutor};
        // Keep the namespace available if the child fails or times out.
        let root =
            fixture_test::root("cagents-legacy-upgrade-", std::path::Path::new("/var/tmp")).keep();
        eprintln!("legacy upgrade fixture evidence at {}", root.display());
        let command =
            fixture_test::exact(CommandSpec::new(std::env::current_exe().unwrap()), &exact);
        let command = fixture_test::private_paths(command, &root, &root.join("run"))
            .env(CHILD, &exact)
            .timeout(Duration::from_secs(35))
            .output_limits(128 * 1024, 128 * 1024);
        let result = SystemProcessExecutor.execute(&command, &CancellationToken::new());
        let (stdout, stderr) = match &result {
            Ok(output) => (&output.stdout, &output.stderr),
            Err(failure) => (&failure.stdout, &failure.stderr),
        };
        std::fs::write(root.join("stdout.log"), stdout).unwrap();
        std::fs::write(root.join("stderr.log"), stderr).unwrap();
        let output = result
            .and_then(|output| output.require_success(&command.program))
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.lines().any(|line| line == "running 1 test")
                && stdout
                    .lines()
                    .any(|line| line == format!("test {exact} ... ok"))
                && stdout
                    .lines()
                    .any(|line| line.starts_with("test result: ok. 1 passed; 0 failed;")),
            "exact owning contract did not execute; retained evidence {}",
            root.display()
        );
        // This case connects to its in-process Codex peer over a named socket.
        // The exact child only passes after joining both the chat actor and peer.
        std::fs::remove_dir_all(&root).unwrap_or_else(|error| {
            panic!(
                "could not remove legacy upgrade fixture {}: {error}",
                root.display()
            );
        });
        assert!(
            !root.try_exists().unwrap(),
            "passing legacy upgrade fixture left evidence at {}",
            root.display()
        );
        return;
    }
    let (directory, host, mut saved) = upgrade_fixture();
    let socket = directory.path().join("codex.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    let home = directory.path().join("codex-home");
    std::fs::create_dir(&home).unwrap();
    let identity = saved.launch.session_id.clone().unwrap();
    let expected = identity.clone();
    let reported_home = home.clone();
    let (finished, completion) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(12);
        let stream = loop {
            match crate::descriptor::accept(&listener) {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "exact Codex peer never connected"
                    );
                    thread::sleep(Duration::from_millis(2));
                }
                Err(error) => panic!("fixture accept: {error}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut socket = tungstenite::accept(stream).unwrap();
        loop {
            assert!(Instant::now() < deadline, "exact Codex peer did not close");
            let message = match socket.read() {
                Ok(message) => message,
                Err(tungstenite::Error::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => break,
            };
            let tungstenite::Message::Text(text) = message else {
                continue;
            };
            let frame: Value = serde_json::from_str(&text).unwrap();
            if frame.get("id").is_none() {
                continue;
            }
            let result = match frame["method"].as_str().unwrap() {
                "initialize" => {
                    serde_json::json!({"userAgent":"cagents/0.1.0", "codexHome":reported_home})
                }
                "thread/resume" => {
                    assert_eq!(frame["params"]["threadId"], expected);
                    serde_json::json!({"thread":{"id":expected,"canAcceptDirectInput":true,"status":{"type":"idle"}},
                        "model":"fixture-luna", "initialTurnsPage":{"data":[{"id":"saved-turn","status":"completed","items":[
                            {"type":"userMessage","id":"saved-prompt","content":[{"type":"text","text":"existing prompt"}]},
                            {"type":"agentMessage","id":"saved-answer","text":"existing exact-thread answer","phase":"final_answer"}
                        ]}],"nextCursor":null}})
                }
                // The adapter reads Codex's effective configuration for where it compacts.
                "config/read" => serde_json::json!({"config":{},"layers":[]}),
                "thread/goal/get" => serde_json::json!({"goal":null}),
                "model/list"
                | "skills/list"
                | "thread/list"
                | "thread/queue/list"
                | "thread/backgroundTerminals/list" => {
                    serde_json::json!({"data":[],"nextCursor":null})
                }
                method => panic!("unexpected fixture method {method}"),
            };
            if socket
                .send(tungstenite::Message::Text(
                    serde_json::json!({"id":frame["id"],"result":result})
                        .to_string()
                        .into(),
                ))
                .is_err()
            {
                break;
            }
        }
        let _ = finished.send(());
    });
    saved.source.launch.provider = Provider::Codex;
    saved.source.launch.recipe.program = "codex".into();
    saved.source.launch.recipe.arguments =
        vec!["--remote".into(), format!("unix://{}", socket.display())];
    saved
        .source
        .launch
        .recipe
        .environment
        .insert("CODEX_HOME".into(), home.display().to_string());
    saved.launch = saved.source.launch.clone();
    saved.launch.recipe = saved.launch.terminal_recipe().unwrap();
    assert_ne!(saved.launch.recipe, saved.source.launch.recipe);
    restore_upgrade(&host, &saved).unwrap();
    let (replacement, handle) = {
        let state = host.lock().unwrap();
        let record = &state.chats[&saved.source.id];
        (record.session(), record.handle())
    };
    assert_eq!(replacement.launch.recipe, saved.source.launch.recipe);
    assert_eq!(replacement.launch.session_id, Some(identity));
    assert!(chat::is_upgrade_recovery(&saved.source, &replacement));
    let deadline = Instant::now() + Duration::from_secs(5);
    let snapshot = loop {
        let snapshot = handle.snapshot(None).unwrap();
        if snapshot.ready && !snapshot.history_loading {
            break snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "exact-thread fixture did not become ready: {snapshot:?}"
        );
        thread::sleep(Duration::from_millis(10));
    };
    assert!(snapshot.ready);
    assert!(snapshot.items.iter().any(|item| matches!(&item.content,
        chat::ItemContent::Text { text, .. } if text == "existing exact-thread answer")));
    handle.close().unwrap();
    completion
        .recv_timeout(Duration::from_secs(3))
        .expect("bounded Codex fixture completion");
    server.join().unwrap();
}

#[test]
fn native_restart_cannot_change_the_issued_account_environment() {
    let (_directory, host, mut saved) = upgrade_fixture();
    saved
        .launch
        .recipe
        .environment
        .insert("HOME".into(), "/another/account".into());
    assert_eq!(
        restore_upgrade(&host, &saved).unwrap_err(),
        "Upgrade native source recipe is inconsistent"
    );
    assert!(
        host.lock()
            .unwrap_or_else(|p| p.into_inner())
            .chats
            .is_empty()
    );
}

/// Echoes each command, and ends the turn a prompt started once it is
/// interrupted, as a provider does.
#[derive(Default)]
struct Echo {
    waiting: bool,
    turn: bool,
}

#[test]
fn automatic_handoff_fences_idle_state_and_confirms_the_same_conversation() {
    automatic_handoff(false);
}

#[test]
fn automatic_handoff_keeps_the_original_history_after_a_late_publication_failure() {
    automatic_handoff(true);
}

fn automatic_handoff(fail_publication: bool) {
    use account_move_tests::{AccountMove, CONVERSATION as conversation};
    use std::os::unix::fs::PermissionsExt;
    let chat = AccountMove::new(fail_publication);
    let AccountMove {
        host,
        handle,
        source,
        replacement,
        original_home,
        alternate_home,
        transcript,
        moved: divergent,
        ..
    } = &chat;
    let switch = |generation| Some(AutomaticSwitch::in_place(generation));
    let generation = chat.generation;
    let resume = ClientRequest::ChatResumeDirect {
        source: source.clone(),
        execution_environment: Default::default(),
    };
    assert!(process(host, 1, resume.clone()).is_err());
    let mut pinned = source.clone();
    pinned
        .launch
        .recipe
        .environment
        .remove(crate::account::routing::AUTOMATIC_MARKER);
    let mut pinned_replacement = replacement.clone();
    pinned_replacement
        .launch
        .recipe
        .environment
        .remove(crate::account::routing::AUTOMATIC_MARKER);
    // Refusals before the close changed nothing, and say so, with the
    // daemon's own sentence.
    let pinned = recover_account(
        host,
        1,
        pinned,
        pinned_replacement,
        switch(generation),
        Default::default(),
    )
    .unwrap_err();
    assert_eq!(pinned.code, ProtocolErrorCode::NotAdmitted);
    assert_eq!(
        pinned.message,
        "This conversation stays on the account chosen for it or its project"
    );
    assert!(!handle.is_completed());
    assert!(host.lock().unwrap().chat_spawning.is_empty());
    // Another start of the same conversation is under way.
    host.lock()
        .unwrap()
        .chat_spawning
        .insert(source.id, source.clone());
    let owned = recover_account(
        host,
        1,
        source.clone(),
        replacement.clone(),
        switch(generation),
        Default::default(),
    )
    .unwrap_err();
    assert_eq!(owned.code, ProtocolErrorCode::NotAdmitted);
    assert!(owned.message.contains("another live owner"), "{owned:?}");
    assert!(!handle.is_completed());
    host.lock().unwrap().chat_spawning.remove(&source.id);
    // The other account already holds a different copy of this
    // conversation, so its history can't be prepared there.
    std::fs::create_dir_all(divergent.parent().unwrap()).unwrap();
    std::fs::write(divergent, "{\"other\":true}\n").unwrap();
    let diverged = recover_account(
        host,
        1,
        source.clone(),
        replacement.clone(),
        switch(generation),
        Default::default(),
    )
    .unwrap_err();
    assert_eq!(diverged.code, ProtocolErrorCode::NotAdmitted);
    assert!(
        diverged.message.contains("could not be prepared"),
        "{diverged:?}"
    );
    assert!(!handle.is_completed());
    assert!(host.lock().unwrap().chat_spawning.is_empty());
    std::fs::remove_file(divergent).unwrap();
    // A conversation that moved on since the switch was chosen is refused
    // before the close, so nothing has happened to it.
    let stale = recover_account(
        host,
        1,
        source.clone(),
        replacement.clone(),
        switch(generation + 1),
        Default::default(),
    )
    .unwrap_err();
    assert_eq!(stale.code, ProtocolErrorCode::NotAdmitted, "{stale:?}");
    assert!(!handle.is_completed());
    assert!(host.lock().unwrap().chat_spawning.is_empty());
    // An alternate account that cannot take the history refuses the switch
    // before the original conversation closes. The refusals above staged and
    // discarded copies, which left the project directory; this account cannot
    // create it again. Root writes through the missing permission, as no
    // daemon user can, so the step only runs unprivileged.
    if unsafe { libc::geteuid() } != 0 {
        let alternate_projects = alternate_home.join("projects");
        std::fs::remove_dir(divergent.parent().unwrap()).unwrap();
        std::fs::set_permissions(&alternate_projects, std::fs::Permissions::from_mode(0o500))
            .unwrap();
        let unwritable = recover_account(
            host,
            1,
            source.clone(),
            replacement.clone(),
            switch(generation),
            Default::default(),
        );
        std::fs::set_permissions(&alternate_projects, std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let unwritable = unwritable.unwrap_err();
        assert_eq!(unwritable.code, ProtocolErrorCode::NotAdmitted);
        assert!(
            unwritable.message.contains("could not be prepared"),
            "{unwritable:?}"
        );
        assert!(
            !handle.is_completed(),
            "the original conversation stays open when its history cannot move"
        );
        assert!(host.lock().unwrap().chat_spawning.is_empty());
        assert_eq!(std::fs::read_dir(&alternate_projects).unwrap().count(), 0);
    }
    let subagent = |transcript: &std::path::Path| {
        transcript
            .with_extension("")
            .join("subagents/agent-a1.jsonl")
    };
    std::fs::create_dir_all(subagent(transcript).parent().unwrap()).unwrap();
    std::fs::write(subagent(transcript), "{\"agentId\":\"a1\"}\n").unwrap();
    let response = recover_account(
        host,
        1,
        source.clone(),
        replacement.clone(),
        switch(generation),
        Default::default(),
    );
    if fail_publication {
        let failure = response.unwrap_err();
        assert_eq!(failure.code, ProtocolErrorCode::AccountSwitchSourceClosed);
        assert!(failure.retryable);
        assert!(handle.is_completed());
        {
            let state = host.lock().unwrap();
            assert!(state.chat_spawning.is_empty());
            assert!(state.chats[&source.id].handle().same_actor(handle));
            assert!(!state.chats.contains_key(&replacement.id));
        }
        assert_eq!(
            std::fs::read_to_string(divergent).unwrap(),
            "{\"conflict\":true}\n"
        );
        let files = |directory: &std::path::Path| {
            std::fs::read_dir(directory)
                .unwrap()
                .filter(|entry| entry.as_ref().unwrap().path().is_file())
                .count()
        };
        assert_eq!(files(divergent.parent().unwrap()), 1);
        assert_eq!(files(subagent(divergent).parent().unwrap()), 0);
        assert_eq!(
            std::fs::read_to_string(transcript).unwrap(),
            "{}\n{\"shutdown\":true}\n"
        );
        let parked = original_home.with_extension("parked");
        std::fs::rename(original_home, &parked).unwrap();
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::copy(
            parked.join(transcript.strip_prefix(original_home).unwrap()),
            transcript,
        )
        .unwrap();
        let refused = process(host, 1, resume.clone()).unwrap_err();
        assert!(
            refused.message.contains("original account home changed"),
            "{refused:?}"
        );
        assert!(
            host.lock().unwrap().chats[&source.id]
                .handle()
                .same_actor(handle)
        );
        std::fs::remove_dir_all(original_home).unwrap();
        std::fs::rename(&parked, original_home).unwrap();
        let response = process(host, 1, resume.clone()).unwrap();
        let ServerResponse::ChatAttached { session, snapshot } = response else {
            panic!("Expected the original conversation to reopen");
        };
        assert_eq!(session.id, source.id);
        assert_eq!(session.launch, source.launch);
        assert!(snapshot.ready);
        let state = host.lock().unwrap();
        let reopened = &state.chats[&source.id].handle();
        assert!(!reopened.same_actor(handle));
        assert_eq!(
            reopened.confirmed_session_id().as_deref(),
            Some(conversation)
        );
        assert!(!state.chats.contains_key(&replacement.id));
        let reopened = reopened.clone();
        drop(state);
        assert!(matches!(
            process(host, 1, resume.clone()).unwrap(),
            ServerResponse::ChatAttached { session: retry, .. } if retry == session
        ));
        assert!(
            host.lock().unwrap().chats[&source.id]
                .handle()
                .same_actor(&reopened)
        );
        // A normal start can replace the ended actor with the same saved
        // descriptor. That new execution is not a reply to this recovery.
        reopened.close_for_resume().unwrap();
        assert!(process(host, 1, resume.clone()).is_err());
        assert!(
            host.lock().unwrap().chats[&source.id]
                .handle()
                .same_actor(&reopened)
        );
        std::fs::rename(original_home, &parked).unwrap();
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::copy(
            parked.join(transcript.strip_prefix(original_home).unwrap()),
            transcript,
        )
        .unwrap();
        start(
            host,
            2,
            source.clone(),
            None,
            false,
            None,
            Default::default(),
        )
        .unwrap();
        let different = host.lock().unwrap().chats[&source.id].handle();
        confirm_saved_conversation(
            &different,
            conversation,
            true,
            Instant::now() + Duration::from_secs(5),
            || false,
        )
        .unwrap();
        let refused = process(host, 1, resume).unwrap_err();
        assert!(
            refused.message.contains("original conversation changed"),
            "{refused:?}"
        );
        assert!(
            host.lock().unwrap().chats[&source.id]
                .handle()
                .same_actor(&different)
        );
        process(host, 2, ClientRequest::ChatClose { chat_id: source.id }).unwrap();
        return;
    }
    let response = response.unwrap();
    let ServerResponse::ChatAttached { session, snapshot } = response else {
        panic!("Expected confirmed account attachment")
    };
    assert_eq!(session.launch.session_id.as_deref(), Some(conversation));
    assert_eq!(snapshot.session_id.as_deref(), Some(conversation));
    assert_eq!(std::fs::read(divergent).unwrap(), b"{}\n");
    assert_eq!(
        std::fs::read(subagent(divergent)).unwrap(),
        std::fs::read(subagent(transcript)).unwrap(),
        "the conversation can still message the subagents it started"
    );
    assert!(handle.is_completed());
    assert!(host.lock().unwrap().chat_spawning.is_empty());
    process(
        host,
        1,
        ClientRequest::ChatClose {
            chat_id: session.id,
        },
    )
    .unwrap();
}

#[test]
fn account_recovery_requires_provider_confirmation_not_the_resume_hint() {
    struct Confirm;
    impl Adapter for Confirm {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step {
                writes: vec![json!({"id":"saved-conversation"})],
                ..Step::default()
            })
        }
        fn receive(&mut self, value: Value) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Session {
                    id: value["id"].as_str().unwrap().to_owned(),
                    title: None,
                }],
                ..Step::default()
            })
        }
    }
    let recipe = LaunchRecipe {
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    };
    let spec = ProcessSpec::from(&recipe);
    let mut initial = Step::default();
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let handle = Handle::start(
        spec,
        Box::new(Confirm),
        initial,
        store,
        Some("saved-conversation".into()),
        |_| {},
    )
    .unwrap();
    assert_eq!(handle.session_id().as_deref(), Some("saved-conversation"));
    assert!(
        confirm_saved_conversation(&handle, "saved-conversation", false, Instant::now(), || {
            false
        })
        .is_err()
    );
    handle.command(Command::Interrupt).unwrap();
    confirm_saved_conversation(
        &handle,
        "saved-conversation",
        false,
        Instant::now() + Duration::from_secs(5),
        || false,
    )
    .unwrap();
    // A confirmed identity alone is not a provider that answered initialize.
    assert!(
        confirm_saved_conversation(
            &handle,
            "saved-conversation",
            true,
            Instant::now() + Duration::from_millis(100),
            || false
        )
        .is_err()
    );
    assert!(
        confirm_saved_conversation(
            &handle,
            "another-conversation",
            false,
            Instant::now(),
            || false
        )
        .is_err()
    );
    assert!(
        confirm_saved_conversation(&handle, "saved-conversation", false, Instant::now(), || {
            true
        })
        .is_err()
    );
    handle.close().unwrap();
}

struct ActiveFixture;
impl Adapter for ActiveFixture {
    fn initialize(&mut self) -> Result<Step, String> {
        Ok(Step::default())
    }
    fn command(&mut self, command: Command) -> Result<Step, String> {
        Ok(Step {
            events: if matches!(command, Command::Interrupt) {
                vec![Event::Status {
                    busy: false,
                    detail: String::new(),
                }]
            } else {
                Vec::new()
            },
            ..Step::default()
        })
    }
    fn receive(&mut self, _: Value) -> Result<Step, String> {
        Ok(Step::default())
    }
}
#[test]
fn client_listener_evidence_cannot_claim_an_unrelated_root() {
    let allocator = HostSessionProof {
        host_session_id: "allocator".into(),
        boot_id: "boot".into(),
        host_incarnation: "previous".into(),
    };
    let current = HostSessionProof {
        host_incarnation: "current".into(),
        ..allocator.clone()
    };
    let host = Arc::new(crate::host::state::HostLock::new(HostState::new(
        current.clone(),
    )));
    let mut session = Session {
        id: TerminalId::new(),
        native_continuity: Default::default(),
        owned_codex_listener: None,
        launch: chat::Launch {
            provider: Provider::Codex,
            recipe: LaunchRecipe {
                unset_environment: Default::default(),
                program: "codex".into(),
                arguments: vec!["--remote".into(), "unix://".into()],
                working_directory: "/".into(),
                environment: BTreeMap::new(),
            },
            session_id: None,
            draft_model: None,
        },
        proof: Some(current.clone()),
        terminal: None,
    };
    let root = std::path::Path::new("/daemon-root");
    assert!(session.claim_owned_codex_listener(root, &allocator));
    session.launch.session_id = Some("12345678-1234-4234-8234-123456789abc".into());
    // Inventory must retain allocation evidence while the actor starts.
    host.lock()
        .unwrap()
        .chat_spawning
        .insert(session.id, session.clone());
    let ServerResponse::ChatListed { sessions } =
        process(&host, 2, ClientRequest::ChatList).unwrap()
    else {
        panic!("chat inventory")
    };
    assert_eq!(sessions, vec![session.clone()]);
    host.set_codex_listeners(CodexListenerRoots::at(root.into()));
    let validated = client_session(&host, session.clone());
    assert_eq!(validated.owned_codex_listener, session.owned_codex_listener);
    assert_eq!(
        validated.owned_codex_listener.as_ref().unwrap().allocator,
        allocator
    );

    host.set_codex_listeners(CodexListenerRoots::at("/another-daemon-root".into()));
    let untrusted = client_session(&host, session.clone());
    assert!(untrusted.owned_codex_listener.is_none());
    assert_eq!(untrusted.launch.recipe, session.launch.recipe);
    assert!(!untrusted.owns_codex_listener());

    // A daemon-owned checkpoint carries the original allocation across
    // both proof rotation and a changed daemon temporary root.
    let mut checkpointed: Session =
        serde_json::from_str(&serde_json::to_string(&session).unwrap()).unwrap();
    assert!(
        checkpointed
            .claim_owned_codex_listener(std::path::Path::new("/replacement-root"), &current)
    );
    assert_eq!(
        checkpointed.owned_codex_listener,
        session.owned_codex_listener
    );
    assert_eq!(checkpointed.launch.recipe, session.launch.recipe);
}

#[test]
fn managed_cli_keeps_the_active_actor_and_close_retires_both_views() {
    let (_directory, host, _) = upgrade_fixture();
    let chat_id = TerminalId::new();
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let spec = ProcessSpec::from(&recipe);
    let mut initial = Step {
        events: vec![Event::Status {
            busy: true,
            detail: "working".into(),
        }],
        ..Step::default()
    };
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let identity = "12345678-1234-4234-8234-123456789abc";
    let handle = Handle::start(
        spec,
        Box::new(ActiveFixture),
        initial,
        store,
        Some(identity.into()),
        |_| {},
    )
    .unwrap();
    let mut session = Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id: chat_id,
        proof: None,
        terminal: None,
        launch: chat::Launch {
            provider: Provider::Codex,
            recipe: recipe.clone(),
            session_id: Some(identity.into()),
            draft_model: None,
        },
    };
    session.launch.recipe.arguments = vec![
        "--remote".into(),
        format!(
            "unix://{}",
            std::env::temp_dir()
                .join(format!("cagents-codex-{chat_id}"))
                .join("control.sock")
                .display()
        ),
    ];
    assert!(
        session.claim_owned_codex_listener(&std::env::temp_dir(), host.lock().unwrap().proof())
    );
    let delivery = {
        let mut state = host.lock().unwrap();
        let delivery = state.register_client(1);
        state.chats.insert(chat_id, {
            let __exec_instance = uuid::Uuid::nil();
            let __session = session.clone();
            let __handle = handle.clone();
            let __stream = crate::host::chat::presentation::ChatStream::shared(
                __handle.clone(),
                __exec_instance,
                &__session,
                BTreeMap::from([(1, false)]),
                BTreeMap::new(),
            );
            Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream: __stream,
            }
        });
        delivery
    };
    host.set_codex_listeners(CodexListenerRoots::at("/another-root".into()));
    assert_eq!(
        client_session(&host, session.clone()).owned_codex_listener,
        session.owned_codex_listener
    );
    let view = |client, session, recipe| {
        let (owners, closing) = {
            let mut state = host.lock().unwrap();
            let owners = paired_close::Owners::capture(&state, &state.chats[&chat_id])?;
            let closing = capacity::Reservation::closing(&host, &mut state, &owners.target.source)?;
            (owners, closing)
        };
        codex_terminal_view(&host, client, owners, &closing, session, recipe, true)
    };
    let first = view(1, session.clone(), recipe.clone()).unwrap();
    let ServerResponse::ChatTerminal {
        session: terminal,
        snapshot,
        ..
    } = first
    else {
        panic!("CLI view missing")
    };
    assert!(!snapshot.exited);
    assert!(!handle.is_completed());
    // The chat's connection stays open beside its CLI view, so it must never
    // become one of the view's subscribers.
    assert!(
        !host
            .lock()
            .unwrap()
            .descriptor(1, terminal.id)
            .unwrap()
            .attached
    );
    let worker = host.lock().unwrap().terminals[&terminal.id].handle.clone();
    let second = view(1, session.clone(), recipe.clone()).unwrap();
    assert!(matches!(second, ServerResponse::ChatTerminal { snapshot, .. } if !snapshot.exited));
    assert!(
        host.lock().unwrap().terminals[&terminal.id]
            .handle
            .same_worker(&worker)
    );
    worker.shutdown().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(
        host.lock()
            .unwrap()
            .descriptor(1, terminal.id)
            .unwrap()
            .session
            .continuity,
        crate::model::TerminalContinuity::RelaunchAvailable { .. }
    ) {
        assert!(Instant::now() < deadline, "terminal exit was not published");
        thread::sleep(Duration::from_millis(10));
    }
    // Nothing about the view, from its start, its replay or its exit, reached
    // the chat's connection, where it would have ended the chat.
    assert_eq!(terminal_frames(&delivery), Vec::new());
    let mut retained = {
        let mut state = host.lock().unwrap();
        state.register_client(2);
        let mut retained = state.chats[&chat_id].session();
        retained.proof = Some(state.proof().clone());
        retained
    };
    let valid_proof = retained.proof.take();
    assert!(
        start(
            &host,
            2,
            retained.clone(),
            None,
            false,
            None,
            Default::default()
        )
        .is_err()
    );
    retained.proof = valid_proof;
    assert!(matches!(
        start(&host, 2, retained, None, false, None, Default::default()).unwrap(),
        ServerResponse::ChatAttached { .. }
    ));
    assert!(
        host.lock().unwrap().chats[&chat_id]
            .handle()
            .same_actor(&handle)
    );
    view(2, session, recipe).unwrap();
    let replacement = host.lock().unwrap().terminals[&terminal.id].handle.clone();
    assert!(!replacement.same_worker(&worker));
    // A recreated terminal can have the same public ID, launch recipe and
    // daemon proof. A stale private pairing must not authorize its close.
    host.lock()
        .unwrap()
        .chats
        .get_mut(&chat_id)
        .unwrap()
        .paired_terminal = Some(worker.clone());
    assert!(process(&host, 2, ClientRequest::ChatClose { chat_id }).is_err());
    assert!(!replacement.is_completed());
    assert!(host.lock().unwrap().chats.contains_key(&chat_id));
    host.lock()
        .unwrap()
        .chats
        .get_mut(&chat_id)
        .unwrap()
        .paired_terminal = Some(replacement.clone());
    {
        let mut state = host.lock().unwrap();
        let terminal = state.terminals.get_mut(&terminal.id).unwrap();
        let mut observed = terminal.session.launch.clone();
        observed.program = "codex".into();
        observed.arguments = vec!["resume".into(), identity.into()];
        terminal.session.resume_hint = crate::model::agent_recovery::hint_from_launch(&observed);
        assert!(terminal.session.resume_hint.is_some());
    }
    process(&host, 2, ClientRequest::ChatClose { chat_id }).unwrap();
    assert!(handle.is_completed());
    assert!(worker.is_completed());
    assert!(replacement.is_completed());
    assert!(!host.lock().unwrap().terminals.contains_key(&terminal.id));
    assert!(!host.lock().unwrap().chats.contains_key(&chat_id));
}
impl Adapter for Echo {
    fn initialize(&mut self) -> Result<Step, String> {
        Ok(Step::default())
    }
    fn command(&mut self, command: Command) -> Result<Step, String> {
        let mut events = Vec::new();
        match command {
            Command::Prompt { .. } => self.turn = true,
            Command::Interrupt if std::mem::take(&mut self.turn) => events.push(Event::Status {
                busy: false,
                detail: "Interrupted".into(),
            }),
            _ => {}
        }
        Ok(Step {
            writes: vec![json!({"tick": true})],
            events,
            ..Step::default()
        })
    }
    fn receive(&mut self, _: Value) -> Result<Step, String> {
        self.waiting = !self.waiting;
        Ok(Step {
            events: vec![Event::Waiting(self.waiting)],
            ..Step::default()
        })
    }
}

/// Closing a live chat reports its teardown - the provider's exit is an
/// activity change - to every attached client, the closer included, before
/// the close is answered. The control client attaches only to close, and
/// must still see the close succeed and its connection stay usable.
#[test]
fn a_control_client_closes_a_live_chat_it_attached_to() {
    control_client_closes_chat(false, false);
}

#[test]
fn a_control_client_waits_for_slow_provider_interruption_before_closing() {
    control_client_closes_chat(true, false);
}

#[test]
fn returning_to_terminal_waits_for_provider_interruption() {
    control_client_closes_chat(true, true);
}

/// A Codex chat on a known conversation returns to a terminal running
/// Codex's CLI on it, under the chat's own claim, which refuses that CLI to
/// every other pane (see `reserve_spawn_for_view_reserved`).
#[test]
fn a_codex_chat_on_a_known_conversation_returns_to_its_terminal() {
    control_client_closes_chat_as(true, true, Provider::Codex);
}

/// The terminal frames queued on a native chat's connection, after closing it.
///
/// A chat client reads only its own chat's frames and ends its presentation
/// on anything else, so a terminal a chat request starts must never treat
/// that connection as one of its subscribers.
fn terminal_frames(delivery: &crate::host::delivery::DeliveryQueue) -> Vec<ServerMessage> {
    delivery.close_after_drain();
    std::iter::from_fn(|| delivery.pop())
        .map(|outbound| outbound.into_message())
        .filter(|message| {
            matches!(
                message,
                ServerMessage::Redraw { .. }
                    | ServerMessage::Snapshot { .. }
                    | ServerMessage::Event { .. }
                    | ServerMessage::Synchronized { .. }
                    | ServerMessage::TerminalObserved { .. }
                    | ServerMessage::TerminalWorker { .. }
            )
        })
        .collect()
}

fn control_client_closes_chat(slow: bool, return_terminal: bool) {
    control_client_closes_chat_as(slow, return_terminal, Provider::Claude);
}

fn control_client_closes_chat_as(slow: bool, return_terminal: bool, provider: Provider) {
    let directory = tempfile::tempdir().unwrap();
    let cli = directory.path().join(provider.executable());
    std::fs::write(&cli, "#!/bin/sh\nexec cat\n").unwrap();
    std::fs::set_permissions(&cli, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    struct Interruptible;
    impl Adapter for Interruptible {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            assert_eq!(command, Command::Interrupt);
            Ok(Step {
                writes: vec![json!({"interrupt": true})],
                ..Step::default()
            })
        }
        fn receive(&mut self, value: Value) -> Result<Step, String> {
            Ok(Step {
                events: vec![if value.get("ready").is_some() {
                    Event::Session {
                        id: "12345678-1234-4234-8234-123456789abc".into(),
                        title: None,
                    }
                } else {
                    Event::Status {
                        busy: false,
                        detail: "Interrupted".into(),
                    }
                }],
                ..Step::default()
            })
        }
    }
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("control-close"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    };
    let host = Arc::new(crate::host::state::HostLock::new(HostState::new(
        proof.clone(),
    )));
    let chat_id = TerminalId::new();
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: if slow { "/bin/sh" } else { "/bin/cat" }.into(),
        arguments: if slow {
            vec![
                "-c".into(),
                "printf '{\"ready\":true}\\n'; read -r interrupt; sleep 6; printf '{\"done\":true}\\n'; exec cat".into(),
            ]
        } else {
            Vec::new()
        },
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let spec = ProcessSpec::from(&recipe);
    let mut initial = Step::default();
    if slow {
        initial.events.push(Event::Status {
            busy: true,
            detail: "Working".into(),
        });
    }
    if return_terminal {
        initial.events.push(Event::Session {
            id: "12345678-1234-4234-8234-123456789abc".into(),
            title: None,
        });
        initial.events.push(Event::Request(chat::Request {
            kind: crate::chat::RequestKind::Approval,
            id: "pending-approval".into(),
            title: "Edit".into(),
            description: "Waiting for approval".into(),
            fields: Vec::new(),
            actions: Vec::new(),
            subject: None,
        }));
    }
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let weak = Arc::downgrade(&host);
    let handle = Handle::start(
        spec,
        if slow {
            Box::new(Interruptible) as Box<dyn Adapter>
        } else {
            Box::new(Echo::default())
        },
        initial,
        store,
        return_terminal.then(|| "12345678-1234-4234-8234-123456789abc".into()),
        move |update| changed(&weak, chat_id, update),
    )
    .unwrap();
    if return_terminal {
        let deadline = Instant::now() + Duration::from_secs(5);
        while handle.confirmed_session_id().is_none() {
            assert!(
                Instant::now() < deadline,
                "provider did not confirm identity"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
    let session = Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id: chat_id,
        launch: chat::Launch {
            provider: if return_terminal {
                provider
            } else {
                Provider::Codex
            },
            recipe: if return_terminal {
                LaunchRecipe {
                    program: cli.to_string_lossy().into_owned(),
                    arguments: Vec::new(),
                    ..recipe
                }
            } else {
                recipe
            },
            // A Codex chat's claim names its conversation once known.
            session_id: (return_terminal && provider == Provider::Codex)
                .then(|| "12345678-1234-4234-8234-123456789abc".into()),
            draft_model: None,
        },
        proof: Some(proof),
        terminal: None,
    };
    host.lock().unwrap().chats.insert(chat_id, {
        let __exec_instance = uuid::Uuid::nil();
        let __session = session.clone();
        let __handle = handle.clone();
        let __stream = crate::host::chat::presentation::ChatStream::shared(
            __handle.clone(),
            __exec_instance,
            &__session,
            if return_terminal {
                BTreeMap::from([(1, true)])
            } else {
                BTreeMap::new()
            },
            BTreeMap::new(),
        );
        Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: false,
            stream: __stream,
        }
    });
    let socket = directory.path().join("cagentsd.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    let server_host = Arc::clone(&host);
    let server = std::thread::spawn(move || {
        let (stream, _) = crate::descriptor::accept(&listener).unwrap();
        super::super::client::serve(stream, 1, server_host);
    });

    let mut client = crate::control::ControlClient::connect(&socket).unwrap();
    let started = Instant::now();
    if return_terminal {
        host.lock().unwrap().install_model(
            super::super::model::Registry::at(&directory.path().join("registry.sqlite3")).unwrap(),
        );
        let delivery = host.lock().unwrap().register_client(1);
        let ServerResponse::ChatTerminal {
            session: terminal, ..
        } = process(&host, 1, ClientRequest::ChatReturnTerminal { chat_id }).unwrap()
        else {
            panic!("chat did not return to terminal")
        };
        assert!(
            !host
                .lock()
                .unwrap()
                .descriptor(1, terminal.id)
                .unwrap()
                .attached
        );
        assert_eq!(terminal_frames(&delivery), Vec::new());
        // The terminal takes over the chat's lineage and its agents.
        assert_eq!(
            super::super::agent_execution::registry(&host)
                .unwrap()
                .lock()
                .unwrap()
                .session_lineage(terminal.id)
                .unwrap(),
            Some(crate::agent_execution::Lineage(chat_id))
        );
        assert!(
            terminal
                .launch
                .arguments
                .windows(2)
                .any(|args| args[1] == "12345678-1234-4234-8234-123456789abc"
                    && (args[0] == "--resume" || args[0] == "resume")),
            "{:?}",
            terminal.launch.arguments
        );
        assert!(host.lock().unwrap().handoff_terminals.is_empty());
        let replacement = host.lock().unwrap().terminals.remove(&terminal.id).unwrap();
        let _ = replacement.handle.shutdown();
    } else {
        client.close_chat(session).unwrap();
    }
    if slow {
        assert!(started.elapsed() >= Duration::from_secs(6));
    }
    assert!(handle.is_completed());
    assert!(client.list_chats().unwrap().is_empty());
    drop(client);
    server.join().unwrap();
}

/// Every surface showing a conversation hears how the provider addresses
/// its subagents as each is learned, and one attaching later is told
/// those already known.
#[test]
fn agent_addresses_reach_every_subscriber_and_each_new_one() {
    struct Addresser;
    impl Adapter for Addresser {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step {
                writes: vec![json!({"tick": true})],
                ..Step::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::AgentAddress(chat::AgentAddress {
                    address: "a1892b93e88999a7d".into(),
                    subagent: "toolu_relocate".into(),
                })],
                ..Step::default()
            })
        }
    }
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("agent-addresses"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    };
    let host = Arc::new(crate::host::state::HostLock::new(HostState::new(
        proof.clone(),
    )));
    let chat_id = TerminalId::new();
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let spec = ProcessSpec::from(&recipe);
    let mut initial = Step::default();
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let weak = Arc::downgrade(&host);
    let handle = Handle::start(
        spec,
        Box::new(Addresser),
        initial,
        store,
        None,
        move |update| changed(&weak, chat_id, update),
    )
    .unwrap();
    let queue = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let queue = state.register_client(1);
        let session = Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id: chat_id,
            launch: chat::Launch {
                provider: Provider::Claude,
                recipe,
                session_id: None,
                draft_model: None,
            },
            proof: Some(proof),
            terminal: None,
        };
        let execution_instance = uuid::Uuid::nil();
        // Hidden, as most surfaces showing it are.
        let stream = crate::host::chat::presentation::ChatStream::shared(
            handle.clone(),
            execution_instance,
            &session,
            BTreeMap::from([(1, false)]),
            BTreeMap::new(),
        );
        state.chats.insert(
            chat_id,
            Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                stream,
                completion_observed: false,
            },
        );
        queue
    };
    assert!(
        agent_addresses(&host, chat_id).is_none(),
        "a conversation that knows none tells a new subscriber nothing"
    );
    let (heard, hearing) = crossbeam_channel::unbounded();
    let reader = thread::spawn({
        let queue = queue.clone();
        move || {
            while let Some(outbound) = queue.pop() {
                if let ServerMessage::ChatAgentAddresses { chat_id, addresses } =
                    outbound.into_message()
                {
                    let _ = heard.send((chat_id, addresses));
                }
            }
        }
    });
    handle.command(Command::Interrupt).unwrap();
    let expected = vec![chat::AgentAddress {
        address: "a1892b93e88999a7d".into(),
        subagent: "toolu_relocate".into(),
    }];
    assert_eq!(
        hearing.recv_timeout(Duration::from_secs(5)).unwrap(),
        (chat_id, expected.clone())
    );
    let Some(ServerMessage::ChatAgentAddresses { addresses, .. }) = agent_addresses(&host, chat_id)
    else {
        panic!("a new subscriber is told the addresses known");
    };
    assert_eq!(addresses, expected);
    handle.close().unwrap();
    queue.close_after_drain();
    reader.join().unwrap();
}

/// A window holding a chat it does not show still hears what the provider
/// will run in it by itself, so the chat's row can say it is not finished;
/// it hears when and how often, not what each job asks.
#[test]
fn a_schedule_reaches_a_hidden_subscriber_as_its_outline() {
    fn scheduled() -> chat::Schedule {
        chat::Schedule {
            jobs: vec![chat::ScheduledJob {
                id: "4cdd16d5".into(),
                cron: "*/10 * * * *".into(),
                description: "Every 10 minutes".into(),
                prompt: "check CI".into(),
                recurring: true,
                next_at: Some(600_000),
                ..Default::default()
            }],
            wakeup: None,
            ..Default::default()
        }
    }
    struct Scheduler;
    impl Adapter for Scheduler {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Schedule(scheduled())],
                ..Step::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("schedules"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    };
    let host = Arc::new(crate::host::state::HostLock::new(HostState::new(
        proof.clone(),
    )));
    let chat_id = TerminalId::new();
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let spec = ProcessSpec::from(&recipe);
    let mut initial = Step::default();
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let weak = Arc::downgrade(&host);
    let handle = Handle::start(
        spec,
        Box::new(Scheduler),
        initial,
        store,
        None,
        move |update| changed(&weak, chat_id, update),
    )
    .unwrap();
    let queue = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let queue = state.register_client(1);
        state.chats.insert(chat_id, {
            let __exec_instance = uuid::Uuid::nil();
            let __session = Session {
                native_continuity: Default::default(),
                owned_codex_listener: None,
                id: chat_id,
                launch: chat::Launch {
                    provider: Provider::Claude,
                    recipe,
                    session_id: None,
                    draft_model: None,
                },
                proof: Some(proof),
                terminal: None,
            };
            let __handle = handle.clone();
            let __stream = crate::host::chat::presentation::ChatStream::shared(
                __handle.clone(),
                __exec_instance,
                &__session,
                BTreeMap::from([(1, false)]),
                BTreeMap::new(),
            );
            Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream: __stream,
            }
        });
        queue
    };
    let (heard, hearing) = crossbeam_channel::unbounded();
    let reader = thread::spawn({
        let queue = queue.clone();
        move || {
            while let Some(outbound) = queue.pop() {
                if let ServerMessage::ChatSchedule {
                    chat_id, schedule, ..
                } = outbound.into_message()
                {
                    let _ = heard.send((chat_id, schedule));
                }
            }
        }
    });
    handle.command(Command::Interrupt).unwrap();
    assert_eq!(
        hearing.recv_timeout(Duration::from_secs(5)).unwrap(),
        (chat_id, scheduled().outline())
    );
    handle.close().unwrap();
    queue.close_after_drain();
    reader.join().unwrap();
}

#[test]
fn delayed_producer_callback_after_rearm_is_fenced_without_reads() {
    acknowledgement_race(false);
}

#[test]
fn delayed_producer_callback_before_rearm_cannot_consume_new_acknowledgement() {
    acknowledgement_race(true);
}

fn acknowledgement_race(before_rearm: bool) {
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("chat-observation"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    };
    let host = Arc::new(crate::host::state::HostLock::new(HostState::new(
        proof.clone(),
    )));
    let chat_id = TerminalId::new();
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let spec = ProcessSpec::from(&recipe);
    let mut initial = Step::default();
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let (observed, pending) = crossbeam_channel::bounded(1);
    let (release, released) = crossbeam_channel::bounded(1);
    let (delivered, completed) = crossbeam_channel::bounded(1);
    let weak = Arc::downgrade(&host);
    let handle = Handle::start(
        spec,
        Box::new(Echo::default()),
        initial,
        store,
        None,
        move |update| {
            let generation = match update {
                Update::Activity { generation, .. } if before_rearm => Some(generation),
                Update::Observed { generation } if !before_rearm => Some(generation),
                _ => None,
            };
            if let Some(generation) = generation {
                // Pause on either side of consuming the producer rearm, always
                // after the semantic event and before its unread host callback.
                if observed.send(generation).is_ok() {
                    let _ = released.recv_timeout(Duration::from_secs(5));
                }
            }
            let observed = matches!(update, Update::Observed { .. });
            changed(&weak, chat_id, update);
            if observed {
                let _ = delivered.try_send(());
            }
        },
    )
    .unwrap();
    let (first, second) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let first = state.register_client(1);
        let second = state.register_client(2);
        state.chats.insert(chat_id, {
            let __exec_instance = uuid::Uuid::nil();
            let __session = Session {
                native_continuity: Default::default(),
                owned_codex_listener: None,
                id: chat_id,
                launch: chat::Launch {
                    provider: Provider::Claude,
                    recipe,
                    session_id: None,
                    draft_model: None,
                },
                proof: Some(proof),
                terminal: None,
            };
            let __handle = handle.clone();
            let __stream = crate::host::chat::presentation::ChatStream::shared(
                __handle.clone(),
                __exec_instance,
                &__session,
                BTreeMap::from([(1, false), (2, false)]),
                BTreeMap::from([(1, Observation::default()), (2, Observation::default())]),
            );
            Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream: __stream,
            }
        });
        (first, second)
    };
    handle.command(Command::Interrupt).unwrap();
    let old_generation = pending.recv_timeout(Duration::from_secs(2)).unwrap();
    // This must not deadlock on the producer's snapshot lock or hydrate any
    // transcript. Only subscriber 1 acknowledges the already-produced event.
    process(
        &host,
        1,
        ClientRequest::ChatAcknowledge { chat_id, epoch: 1 },
    )
    .unwrap();
    release.send(()).unwrap();
    completed.recv_timeout(Duration::from_secs(2)).unwrap();
    handle.command(Command::Interrupt).unwrap();
    let fresh_generation = pending.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(fresh_generation > old_generation);
    // Reordered and duplicate ACKs cannot advance the source cutoff to this
    // fresh event, nor clear a subscriber's already-delivered observation.
    for epoch in [1, 0] {
        process(&host, 1, ClientRequest::ChatAcknowledge { chat_id, epoch }).unwrap();
    }
    release.send(()).unwrap();
    completed.recv_timeout(Duration::from_secs(2)).unwrap();
    for epoch in [1, 0] {
        process(&host, 1, ClientRequest::ChatAcknowledge { chat_id, epoch }).unwrap();
    }
    changed(
        &Arc::downgrade(&host),
        chat_id,
        Update::Observed {
            generation: fresh_generation + 1,
        },
    );
    // Closing the queues makes missing or surplus observations deterministic.
    first.close_after_drain();
    second.close_after_drain();
    let drain = |queue: &super::super::delivery::DeliveryQueue| {
        let mut epochs = Vec::new();
        while let Some(envelope) = queue.pop() {
            match envelope.into_message() {
                ServerMessage::ChatObserved { epoch, .. } => epochs.push(epoch),
                ServerMessage::ChatActivity { .. } => {}
                other => panic!("hidden acknowledgement requested presentation: {other:?}"),
            }
        }
        epochs
    };
    assert_eq!(
        drain(&first),
        vec![1],
        "old callback or duplicate ACK resurrected unread"
    );
    assert_eq!(
        drain(&second),
        vec![0],
        "one subscriber's ACK must not rearm another"
    );
    assert!(
        process(
            &host,
            1,
            ClientRequest::ChatRead {
                chat_id,
                after_generation: None
            }
        )
        .is_err()
    );
    process(&host, 1, ClientRequest::ChatDetach { chat_id }).unwrap();
    {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        state.unregister_client(2);
        let record = state.chats.get(&chat_id).unwrap();
        assert!(record.stream().subscribers.is_empty());
        assert!(record.stream().observations.is_empty());
    }
    drop(pending);
    drop(release);
    handle.close().unwrap();
}

#[test]
fn fresh_launch_preserves_path_order_and_adds_missing_login_search_directories() {
    let mut recipe = crate::model::LaunchRecipe {
        program: "codex".into(),
        arguments: Vec::new(),
        working_directory: "/project".into(),
        environment: BTreeMap::from([("PATH".into(), "/selected:/shared".into())]),
        unset_environment: Default::default(),
    };
    assert_eq!(
        combined_login_search_path(&recipe, std::ffi::OsStr::new("/shared:./local:/login"))
            .as_deref(),
        Some("/selected:/shared:/login"),
    );

    recipe.environment.remove("PATH");
    recipe.unset_environment.insert("PATH".into());
    assert!(combined_login_search_path(&recipe, std::ffi::OsStr::new("/login")).is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn linux_native_chat_uses_the_local_windows_shell_profile() {
    use crate::repository::{
        CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor,
    };

    const FIXTURE: &str = "CAGENTS_CHAT_SHELL_PROFILE_FIXTURE";
    const BASE_PATH: &str = "/usr/bin:/bin";
    let current = thread::current();
    let name = current.name().unwrap();
    if std::env::var(FIXTURE).as_deref() != Ok(name) {
        // Fish uses XDG_CONFIG_HOME to select its interactive startup file.
        // The shared shell resolver tests also cover this with a portable
        // fixture when a developer uses another login shell.
        let shell = LaunchRecipe::shell("/".into()).unwrap().program;
        if std::path::Path::new(&shell).file_name() != Some(std::ffi::OsStr::new("fish")) {
            eprintln!("Native profile fixture requires fish as the login shell");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        for child in ["home", "daemon-config", "data", "state", "cache", "run"] {
            crate::secure_file::prepare_private_directory(&root.path().join(child)).unwrap();
        }
        let command = CommandSpec::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(FIXTURE, name)
            .env("HOME", root.path().join("home"))
            .env("XDG_CONFIG_HOME", root.path().join("daemon-config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_STATE_HOME", root.path().join("state"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env("XDG_RUNTIME_DIR", root.path().join("run"))
            .env("PATH", BASE_PATH)
            .timeout(Duration::from_secs(60));
        let result = SystemProcessExecutor
            .execute(&command, &CancellationToken::new())
            .unwrap();
        result.require_success(&command.program).unwrap();
        return;
    }

    let (directory, host, saved) = upgrade_fixture();
    let window_profile = directory.path().join("window-config");
    let tools = window_profile.join("tools");
    std::fs::create_dir_all(window_profile.join("fish")).unwrap();
    std::fs::create_dir(&tools).unwrap();
    std::fs::write(
        window_profile.join("fish/config.fish"),
        "if status is-interactive
    set -gx PATH $XDG_CONFIG_HOME/tools $PATH
end
",
    )
    .unwrap();
    std::fs::rename(directory.path().join("omp"), tools.join("omp")).unwrap();
    let daemon_path = daemon_shell_search_path(None, false).unwrap();
    assert!(!std::env::split_paths(&daemon_path).any(|path| path == tools));

    let mut session = saved.source;
    session.proof = None;
    session.launch.recipe.program = "omp".into();
    session.launch.recipe.environment.insert(
        "XDG_CONFIG_HOME".into(),
        directory
            .path()
            .join("recorded-profile")
            .to_str()
            .unwrap()
            .into(),
    );
    let response = process(
        &host,
        1,
        ClientRequest::ChatStart {
            session: session.clone(),
            source: None,
            terminate_source: false,
            execution_environment: crate::terminal_ipc::ChatExecutionEnvironment(BTreeMap::from([
                ("PATH".into(), BASE_PATH.into()),
                (
                    "XDG_CONFIG_HOME".into(),
                    window_profile.to_str().unwrap().into(),
                ),
            ])),
        },
    )
    .unwrap();
    assert!(matches!(response, ServerResponse::ChatAttached { .. }));
    let handle = host.lock().unwrap().chats[&session.id].handle();
    let environment = handle.execution_environment();
    let path = &environment.0["PATH"];
    assert_eq!(
        crate::account::probe::find_executable("omp", Some(std::ffi::OsStr::new(path))),
        Some(tools.join("omp")),
    );
    handle.close().unwrap();
    assert_eq!(daemon_shell_search_path(None, false), Some(daemon_path));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_provider_path_preserves_recorded_and_relative_order() {
    let mut recipe = crate::model::LaunchRecipe {
        program: "codex".into(),
        arguments: Vec::new(),
        working_directory: "/project".into(),
        environment: BTreeMap::from([("PATH".into(), "/startup-only:/usr/bin".into())]),
        unset_environment: Default::default(),
    };
    let shell_path = std::ffi::OsStr::new("/node:/usr/bin:./relative");
    assert_eq!(
        resolve_provider_path(
            &mut recipe,
            Some("./tools:/ui-only:/usr/bin:/node"),
            None,
            shell_path
        ),
        Some(Some("/startup-only:/usr/bin".into())),
    );
    assert_eq!(
        recipe.environment["PATH"],
        "./tools:/ui-only:/usr/bin:/node"
    );

    for launcher in ["/usr/bin:./tools", "/usr/bin:./tools:/node"] {
        resolve_provider_path(&mut recipe, Some(launcher), Some(launcher), shell_path);
        assert_eq!(recipe.environment["PATH"], "/node:/usr/bin:./tools");
    }

    let old = Some("./tools:/old-node:/usr/bin");
    resolve_provider_path(&mut recipe, old, old, shell_path).unwrap();
    assert_eq!(recipe.environment["PATH"], "./tools:/node:/usr/bin");

    recipe.environment.remove("PATH");
    recipe.unset_environment.insert("PATH".into());
    assert_eq!(
        resolve_provider_path(&mut recipe, None, None, shell_path),
        None
    );
    assert!(!recipe.environment.contains_key("PATH"));
}

/// The window returns a message to its composer only where nothing was
/// delivered, and keeps one whose outcome is unknown.
#[test]
fn a_failed_command_says_whether_its_message_was_delivered() {
    use chat::{failure::delivery::LOST_DELIVERY_OUTCOME, runtime::Rejection};
    let read = |rejection, undelivered, awaits_receipt| {
        let error = command_failure(rejection, undelivered, awaits_receipt);
        (error.code, error.message)
    };
    let refused = || Rejection::Refused("Codex RPC error: not now".into());
    let unanswered = || Rejection::Unacknowledged("no answer".into());
    for awaits_receipt in [false, true] {
        assert_eq!(
            read(refused(), true, awaits_receipt),
            (
                ProtocolErrorCode::NotAdmitted,
                "Codex RPC error: not now".into()
            )
        );
        assert_eq!(
            read(refused(), false, awaits_receipt),
            (
                ProtocolErrorCode::TerminalUnavailable,
                "Codex RPC error: not now".into()
            )
        );
    }
    for undelivered in [false, true] {
        assert_eq!(
            read(unanswered(), undelivered, true),
            (
                ProtocolErrorCode::TerminalUnavailable,
                LOST_DELIVERY_OUTCOME.into()
            )
        );
        assert_eq!(
            read(unanswered(), undelivered, false),
            (ProtocolErrorCode::TerminalUnavailable, "no answer".into())
        );
    }
}

#[test]
fn an_answer_given_outside_a_conversation_reads_as_what_became_of_it() {
    use chat::runtime::Rejection;
    let read = |rejection| {
        let error = pending_refusal(rejection);
        (error.code, error.retryable)
    };
    assert_eq!(
        read(Rejection::Refused(chat::REVIEW_SUPERSEDED.into())),
        (ProtocolErrorCode::TerminalNotFound, false)
    );
    assert_eq!(
        read(Rejection::Refused(chat::ANSWER_LASTING.into())),
        (ProtocolErrorCode::NotAdmitted, false)
    );
    assert_eq!(
        read(Rejection::Refused(chat::ANSWER_NOT_PLAIN.into())),
        (ProtocolErrorCode::NotAdmitted, false)
    );
    // Not given, so it can be given again.
    assert_eq!(
        read(Rejection::Refused(chat::ANSWER_LATE.into())),
        (ProtocolErrorCode::TerminalUnavailable, true)
    );
    // Perhaps given: never to be repeated blindly.
    let unconfirmed = pending_refusal(Rejection::Unacknowledged("timed out".into()));
    assert_eq!(
        (unconfirmed.code, unconfirmed.retryable),
        (ProtocolErrorCode::TerminalUnavailable, false)
    );
    assert_eq!(unconfirmed.message, chat::ANSWER_UNCONFIRMED);
}

#[test]
fn only_the_person_answers_outside_a_conversation_and_only_a_request_it_has() {
    let host = completion_wake_host();
    let answer = |authority: &crate::agent_execution::Authority| {
        answer_pending(
            &host,
            authority,
            TerminalId::new(),
            "token",
            "allow".into(),
            Vec::new(),
            u64::MAX,
        )
        .unwrap_err()
        .code
    };
    assert_eq!(
        answer(&crate::agent_execution::Authority::session("agent".into())),
        ProtocolErrorCode::PermissionDenied
    );
    let person: crate::agent_execution::Authority = serde_json::from_value(Value::Null).unwrap();
    assert_eq!(answer(&person), ProtocolErrorCode::TerminalNotFound);
}

#[test]
fn interactive_chat_streaming_reads_and_commands_do_not_block_on_host_mutex() {
    let dir = tempfile::tempdir().unwrap();
    let host = completion_wake_host();
    let chat_id = TerminalId::new();
    let instance = uuid::Uuid::new_v4();
    let (handle, launch) =
        direct_completion_actor("while IFS= read -r _; do :; done", dir.path(), |_| {});
    let _session = completion_wake_record(&host, chat_id, instance, handle.clone(), launch);
    let queue = {
        let mut state = host.lock().unwrap();
        let queue = state.register_client(1);
        state.chats[&chat_id].stream().subscribe(1);
        queue
    };

    // Hold HostMutex<HostState> on this thread while interactive chat RPCs and
    // streaming updates execute on a worker thread. Any attempt to acquire
    // HostMutex<HostState> on these paths would deadlock this join.
    let _hold_host = host.lock().unwrap();
    let worker_host = Arc::clone(&host);
    let worker = thread::spawn(move || {
        process(
            &worker_host,
            1,
            ClientRequest::ChatVisibility {
                chat_id,
                visible: true,
            },
        )
        .unwrap();
        let read = process(
            &worker_host,
            1,
            ClientRequest::ChatRead {
                chat_id,
                after_generation: None,
            },
        )
        .unwrap();
        assert!(matches!(read, ServerResponse::ChatSnapshot { .. }));
        process(
            &worker_host,
            1,
            ClientRequest::ChatAcknowledge { chat_id, epoch: 1 },
        )
        .unwrap();
        process(
            &worker_host,
            1,
            ClientRequest::ChatHoldsFollowups {
                chat_id,
                held: true,
            },
        )
        .unwrap();
        process(
            &worker_host,
            1,
            ClientRequest::ChatHoldsFollowups {
                chat_id,
                held: false,
            },
        )
        .unwrap();
        assert!(agent_addresses(&worker_host, chat_id).is_none());
        assert!(active_model(&worker_host, chat_id).is_some());
        changed_owned(
            &Arc::downgrade(&worker_host),
            chat_id,
            instance,
            Update::Presentation,
        );
        changed_owned(
            &Arc::downgrade(&worker_host),
            chat_id,
            instance,
            Update::Activity {
                state: crate::agent::ActivityState::Working,
                generation: 1,
                background: None,
            },
        );
        let read_copy = process(
            &worker_host,
            1,
            ClientRequest::ChatCommand {
                chat_id,
                command: Command::Interrupt,
            },
        );
        // Command reaches the actor without acquiring HostMutex<HostState>.
        assert!(
            read_copy.is_ok()
                || matches!(
                    &read_copy,
                    Err(err) if err.code != ProtocolErrorCode::PermissionDenied
                )
        );
    });
    worker.join().unwrap();
    drop(_hold_host);

    let mut saw_changed = false;
    let mut saw_activity = false;
    queue.close_after_drain();
    while let Some(outbound) = queue.pop() {
        match outbound.into_message() {
            ServerMessage::ChatChanged { chat_id: id } if id == chat_id => saw_changed = true,
            ServerMessage::ChatActivity { chat_id: id, .. } if id == chat_id => saw_activity = true,
            _ => {}
        }
    }
    assert!(
        saw_changed,
        "streaming Update::Presentation did not fan out"
    );
    assert!(saw_activity, "streaming Update::Activity did not fan out");
    let _ = handle.close();
}

/// A Stop for a turn that ended meanwhile leaves the next one running. Any
/// other Stop reaches the provider: one for the turn that runs, one that says
/// nothing of what was on screen, and one for a provider whose turns can't be
/// told apart.
#[test]
fn a_stop_for_a_turn_that_ended_leaves_the_next_one_running() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Turns(Arc<AtomicUsize>);
    impl Turns {
        fn start() -> [Event; 3] {
            [
                Event::Status {
                    busy: true,
                    detail: "Working".into(),
                },
                Event::TurnStarted,
                Event::TurnStartConfirmed,
            ]
        }
        fn end() -> [Event; 2] {
            [
                Event::TurnSettled,
                Event::Status {
                    busy: false,
                    detail: "Ready".into(),
                },
            ]
        }
    }
    impl Adapter for Turns {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            assert_eq!(command, Command::Interrupt);
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(Step {
                events: Self::end().into(),
                ..Step::default()
            })
        }
        fn receive(&mut self, frame: Value) -> Result<Step, String> {
            let mut events = Vec::new();
            if frame == json!("next") {
                events.extend(Self::end());
            }
            events.extend(Self::start());
            Ok(Step {
                events,
                ..Step::default()
            })
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Seen {
        First,
        Second,
        Unsaid,
    }
    const CLIENT: ClientId = 1;
    for (provider, seen, stopped) in [
        (Provider::Claude, Seen::First, 0),
        (Provider::Claude, Seen::Second, 1),
        (Provider::Claude, Seen::Unsaid, 1),
        (Provider::Omp, Seen::First, 1),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let host = completion_wake_host();
        let chat = TerminalId::new();
        let recipe = LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: vec![
                "-c".into(),
                "echo '\"first\"'; while [ ! -e next ]; do sleep 0.02; done; \
                 echo '\"next\"'; exec cat"
                    .into(),
            ],
            working_directory: dir.path().into(),
            environment: BTreeMap::new(),
            unset_environment: Default::default(),
        };
        let spec = ProcessSpec::from(&recipe);
        let mut initial = Step::default();
        let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
        let interrupts = Arc::new(AtomicUsize::new(0));
        let handle = Handle::start(
            spec,
            Box::new(Turns(interrupts.clone())),
            initial,
            store,
            None,
            |_| {},
        )
        .unwrap();
        let launch = chat::Launch {
            provider,
            recipe,
            session_id: None,
            draft_model: None,
        };
        completion_wake_record(&host, chat, uuid::Uuid::new_v4(), handle.clone(), launch);
        host.lock().unwrap().chats[&chat]
            .stream()
            .subscribers
            .insert(CLIENT, true);
        let turn = |turn| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while handle.turn_generation() != turn {
                assert!(Instant::now() < deadline, "turn {turn} did not start");
                thread::sleep(Duration::from_millis(5));
            }
            handle.snapshot(None).unwrap().generation
        };
        let first = turn(1);
        std::fs::write(dir.path().join("next"), "").unwrap();
        let second = turn(2);

        let late = match seen {
            Seen::First => stop_seen(&host, CLIENT, chat, first),
            Seen::Second => stop_seen(&host, CLIENT, chat, second),
            Seen::Unsaid => process(
                &host,
                CLIENT,
                ClientRequest::ChatCommand {
                    chat_id: chat,
                    command: Command::Interrupt,
                },
            )
            .map(|_| false),
        }
        .unwrap();
        let case = format!("{provider:?}, {seen:?}");
        assert_eq!(late, stopped == 0, "{case}");
        assert_eq!(interrupts.load(Ordering::SeqCst), stopped, "{case}");
        assert_eq!(handle.turn_generation(), 2, "{case}");
        handle.close().unwrap();
    }
}

#[test]
fn chat_metadata_and_working_directory_queries_do_not_block_on_host_mutex() {
    let dir = tempfile::tempdir().unwrap();
    let host = completion_wake_host();
    let chat_id = TerminalId::new();
    let instance = uuid::Uuid::new_v4();
    let (handle, launch) =
        direct_completion_actor("while IFS= read -r _; do :; done", dir.path(), |_| {});
    let expected_dir = launch.recipe.working_directory.clone();
    let expected_provider = launch.provider;
    let _session = completion_wake_record(&host, chat_id, instance, handle.clone(), launch);
    {
        let mut state = host.lock().unwrap();
        state
            .chats
            .get_mut(&chat_id)
            .unwrap()
            .set_launch_session_id(Some("session-abc".into()));
    }

    // Hold HostMutex<HostState> while every leaf-locked metadata, working
    // directory, and handle-listing query runs on another thread.
    let _hold_host = host.lock().unwrap();
    let worker_host = Arc::clone(&host);
    let worker = thread::spawn(move || {
        assert_eq!(
            worker_host.session_working_directory(chat_id),
            Some(expected_dir.clone())
        );
        assert_eq!(
            worker_host.chat_presentation().provider(chat_id),
            Some(expected_provider)
        );
        let (provider, recipe, session_id) = worker_host
            .chat_presentation()
            .locate_info(chat_id)
            .expect("chat locate_info present");
        assert_eq!(provider, expected_provider);
        assert_eq!(recipe.working_directory, expected_dir);
        assert_eq!(session_id.as_deref(), Some("session-abc"));
        assert!(
            worker_host
                .chat_presentation()
                .ids_matching_provider(|p| p == expected_provider)
                .contains(&chat_id)
        );
        assert!(
            worker_host
                .chat_presentation()
                .active_handles()
                .iter()
                .any(|(id, provider, _)| *id == chat_id && *provider == expected_provider)
        );
        let (provider_h, _) = worker_host
            .chat_presentation()
            .provider_and_handle(chat_id)
            .expect("provider_and_handle present");
        assert_eq!(provider_h, expected_provider);
        assert_eq!(
            worker_host.chat_presentation().availability(chat_id),
            Availability::Running
        );
        assert!(
            worker_host
                .chat_presentation()
                .live_availabilities()
                .iter()
                .any(|(id, _, availability)| *id == chat_id
                    && *availability == Availability::Running)
        );
        assert!(!worker_host.chat_presentation().is_retiring(chat_id));
        let _ = worker_host.chat_presentation().running_provider_handles();
        let _ = worker_host.chat_presentation().title(chat_id);
        let _ = worker_host.proof_arc();
    });
    worker.join().unwrap();
    drop(_hold_host);

    // Mirroring through HostState::retiring_providers flips availability to Retiring
    // off HostMutex and restores Running when removed.
    {
        let mut state = host.lock().unwrap();
        state.retiring_providers.insert(
            chat_id,
            Arc::new(capacity::provider_retirement::Completion::default()),
        );
    }
    let _hold_host = host.lock().unwrap();
    let worker_host = Arc::clone(&host);
    thread::spawn(move || {
        assert!(worker_host.chat_presentation().is_retiring(chat_id));
        assert_eq!(
            worker_host.chat_presentation().availability(chat_id),
            Availability::Retiring
        );
    })
    .join()
    .unwrap();
    drop(_hold_host);
    host.lock().unwrap().retiring_providers.remove(&chat_id);
    assert!(!host.chat_presentation().is_retiring(chat_id));
    let _ = handle.close();
}

#[test]
fn has_native_owner_ignores_prior_boot_and_abandoned_claude_records() {
    if isolated_chat_case("CAGENTS_TEST_CLAUDE_HAS_NATIVE_OWNER") {
        return;
    }
    use crate::daemon::holder_registry::{self as holders, Kind};

    let native = holders::directory(Kind::Native).unwrap();
    crate::secure_file::prepare_private_directory(&native).unwrap();
    let project = crate::fixture_tempdir().unwrap();
    let mut build = holders::BuildIdentity::current(Kind::Native);
    build
        .capabilities
        .push(holders::RETAINED_CLAUDE_CAPABILITY.into());
    let live = holders::Process::read(std::process::id() as i32).unwrap();
    let boot = crate::daemon::read_boot_id().unwrap();

    for provider in [Provider::Claude, Provider::Antigravity] {
        let session = Session {
            id: TerminalId::new(),
            launch: chat::Launch {
                provider,
                session_id: None,
                recipe: LaunchRecipe {
                    program: "provider".into(),
                    arguments: Vec::new(),
                    working_directory: project.path().to_path_buf(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: chat::runtime::retained_continuity(provider),
        };
        assert!(!has_native_owner(&session).unwrap());

        // A record left by an earlier kernel boot proves its processes are gone.
        let prior = holders::Record {
            version: 4,
            build: Some(build.clone()),
            kind: Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot: BootId::new("prior-boot"),
            terminal: session.id,
            holder: live.clone(),
            root: live.clone(),
        };
        prior.create(&native).unwrap();
        assert!(!has_native_owner(&session).unwrap());
        prior.remove_record(&native).unwrap();

        // A malformed or whitespace-padded boot string still fails closed.
        let padded = holders::Record {
            boot: BootId::new(" prior-boot "),
            ..prior.clone()
        };
        padded.create(&native).unwrap();
        assert!(has_native_owner(&session).is_err());
        padded.remove_record(&native).unwrap();

        // A live same-boot holder still owns the allocation.
        let running = holders::Record {
            boot: boot.clone(),
            ..prior
        };
        running.create(&native).unwrap();
        assert!(has_native_owner(&session).unwrap());
        running.remove_record(&native).unwrap();

        // A dead same-boot holder is ignored on Linux and keeps Darwin's refusal.
        let dead = holders::Record {
            version: 4,
            build: Some(build.clone()),
            kind: Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot: boot.clone(),
            terminal: session.id,
            holder: holders::Process {
                pid: i32::MAX - 1,
                start: 1,
            },
            root: holders::Process {
                pid: i32::MAX - 2,
                start: 1,
            },
        };
        dead.create(&native).unwrap();
        #[cfg(target_os = "linux")]
        assert!(!has_native_owner(&session).unwrap());
        #[cfg(target_os = "macos")]
        assert!(
            has_native_owner(&session)
                .unwrap_err()
                .message
                .contains("Cannot confirm detached provider cleanup")
        );
        dead.remove_record(&native).unwrap();

        // An unsupported same-boot record version still fails closed.
        let unsupported = holders::Record {
            version: 99,
            ..dead
        };
        unsupported.create(&native).unwrap();
        assert!(has_native_owner(&session).is_err());
        unsupported.remove_record(&native).unwrap();
    }
}

#[test]
fn reconcile_retired_actors_forgets_abandoned_pending_and_isolates_corrupt_receipts() {
    if isolated_chat_case("CAGENTS_TEST_RECONCILE_ABANDONED_PENDING") {
        return;
    }
    use crate::chat::runtime::retained_receipt_fixture::{self as fixture, Stage};
    use crate::daemon::holder_registry::{self as holders, Kind};
    use crate::host::model::ActorMutationError;
    use std::os::unix::fs::PermissionsExt;

    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("reconcile-pending-fixture"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new("reconcile-pending"),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let native = holders::directory(Kind::Native).unwrap();
    crate::secure_file::prepare_private_directory(&native).unwrap();
    let root = crate::fixture_tempdir().unwrap();
    let db_path = root.path().join("registry.sqlite3");
    let mut state = HostState::new(proof.clone());
    state.install_model(super::super::model::Registry::at(&db_path).unwrap());
    let host = Arc::new(HostLock::new(state));
    let registry = super::super::agent_execution::registry(&host).unwrap();

    let mut child = std::process::Command::new("/bin/cat")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let ended = holders::Process::read(child.id() as i32).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();

    let scope = "fixture has no account scope";
    // Ordered UUIDs ensure corrupt and mismatched receipts are inspected before
    // both the pending rows and the healthy verified retirement in one page.
    let corrupt_id = uuid::Uuid::from_u128(1);
    let mismatch_id = uuid::Uuid::from_u128(2);
    let pending_id = uuid::Uuid::from_u128(3);
    let bound_pending_id = uuid::Uuid::from_u128(4);
    let installed_unproved_id = uuid::Uuid::from_u128(5);
    let healthy_id = uuid::Uuid::from_u128(6);

    let corrupt = fixture::publish(corrupt_id, &proof, &ended, Stage::Verified);
    std::fs::write(&corrupt.retirement_receipt, b"{").unwrap();
    std::fs::set_permissions(
        &corrupt.retirement_receipt,
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    assert!(Handle::inspect_retained_retirement(&corrupt.record, &proof).is_err());

    let mismatch = fixture::publish(mismatch_id, &proof, &ended, Stage::Verified);

    let mut remote_build = holders::BuildIdentity::current(Kind::Native);
    remote_build
        .capabilities
        .push(holders::RETAINED_CLAUDE_CAPABILITY.into());
    let claude_source = |terminal| Session {
        id: terminal,
        launch: chat::Launch {
            provider: Provider::Claude,
            session_id: None,
            recipe: LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: root.path().to_path_buf(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            draft_model: None,
        },
        proof: Some(proof.clone()),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: chat::NativeContinuity::RetainedClaudeActor {
            protocol: chat::NativeContinuity::RETAINED_ACTOR_PROTOCOL,
        },
    };
    let ended_record = |terminal, build| holders::Record {
        version: 4,
        build: Some(build),
        kind: Kind::Native,
        application: crate::instance::APPLICATION_ID.into(),
        boot: proof.boot_id.clone(),
        terminal,
        holder: ended.clone(),
        root: ended.clone(),
    };

    let pending_terminal = TerminalId::new();
    let pending_record = ended_record(pending_terminal, remote_build.clone());
    let pending_source = claude_source(pending_terminal);
    pending_record.create(&native).unwrap();
    assert!(matches!(
        Handle::inspect_retained_retirement(&pending_record, &proof).unwrap(),
        chat::runtime::RetirementInspection::ExitedUnproved
    ));

    let bound_pending_terminal = TerminalId::new();
    let bound_pending_record = ended_record(bound_pending_terminal, remote_build.clone());
    let bound_pending_source = claude_source(bound_pending_terminal);
    bound_pending_record.create(&native).unwrap();

    let installed_unproved_terminal = TerminalId::new();
    let installed_unproved_record = ended_record(installed_unproved_terminal, remote_build);
    let installed_unproved_source = claude_source(installed_unproved_terminal);
    assert!(matches!(
        Handle::inspect_retained_retirement(&installed_unproved_record, &proof).unwrap(),
        chat::runtime::RetirementInspection::ExitedUnproved
    ));

    let healthy = fixture::publish(healthy_id, &proof, &ended, Stage::Verified);

    {
        use crate::agent_execution::{Destination, Origin, Spec, Submit, Surface, Target};
        let mut registry = registry.lock().unwrap();
        registry
            .apply(&crate::workspace_model::ModelEdit::OpenProject {
                repository: root.path().to_path_buf(),
                name: "Reconcile fixture".into(),
                kind: crate::model::ProjectKind::Folder,
            })
            .unwrap();
        let accepted = registry
            .submit_agent(
                &Origin::User,
                &Submit {
                    name: None,
                    destination: Destination::New(Spec {
                        provider: Provider::Claude,
                        account: None,
                        target: Target {
                            repository: root.path().to_path_buf(),
                            directory: root.path().to_path_buf(),
                            placement: None,
                        },
                        surface: Surface::Chat,
                        model: None,
                        permission_mode: None,
                        reasoning_effort: None,
                    }),
                    prompt: "bound pending".into(),
                    idempotency_key: "bound-pending".into(),
                },
                1,
            )
            .unwrap();
        registry
            .bind_agent(
                accepted.agent.id,
                None,
                crate::agent_execution::HostedSession::Chat(bound_pending_source.clone()),
            )
            .unwrap();
        registry
            .register_native_actor_ownership(
                corrupt_id,
                &corrupt.record,
                &corrupt.source,
                Err(scope),
            )
            .unwrap();
        registry
            .register_native_actor_ownership(
                mismatch_id,
                &mismatch.record,
                &mismatch.source,
                Err("different fixture account scope"),
            )
            .unwrap();
        registry
            .register_pending_native_actor_ownership(
                pending_id,
                &pending_record,
                &pending_source,
                Err(scope),
            )
            .unwrap();
        registry
            .register_pending_native_actor_ownership(
                bound_pending_id,
                &bound_pending_record,
                &bound_pending_source,
                Err(scope),
            )
            .unwrap();
        registry
            .register_native_actor_ownership(
                installed_unproved_id,
                &installed_unproved_record,
                &installed_unproved_source,
                Err(scope),
            )
            .unwrap();
        registry
            .register_native_actor_ownership(
                healthy_id,
                &healthy.record,
                &healthy.source,
                Err(scope),
            )
            .unwrap();

        // Actor-local guard/validation refusals stay distinct from storage errors.
        assert!(matches!(
            registry.forget_uninstalled_native_actor_checked(
                &chat::runtime::ActorIdentity {
                    instance: installed_unproved_id,
                    record: installed_unproved_record,
                },
                &installed_unproved_source,
            ),
            Err(ActorMutationError::ActorLocal(_))
        ));
        assert!(matches!(
            registry.commit_native_actor_retirement_checked(
                uuid::Uuid::new_v4(),
                &healthy.record,
                &healthy.source,
                Err(scope),
                healthy.source.launch.session_id.as_deref(),
            ),
            Err(ActorMutationError::ActorLocal(_))
        ));
    }

    let fault = rusqlite::Connection::open(&db_path).unwrap();
    // Write-only SQLite failures must propagate without deadlocking or being swallowed.
    fault
        .execute_batch(
            "CREATE TRIGGER reject_retirement_commit BEFORE INSERT ON native_actor_retirements
             BEGIN SELECT RAISE(ABORT, 'fixture commit storage failure'); END;",
        )
        .unwrap();
    let error = retained_actor::reconcile_retired_actors(&host).unwrap_err();
    assert!(error.contains("fixture commit storage failure"), "{error}");
    fault
        .execute_batch("DROP TRIGGER reject_retirement_commit;")
        .unwrap();
    #[cfg(target_os = "linux")]
    {
        fault
            .execute_batch(
                "CREATE TRIGGER reject_pending_forget BEFORE DELETE ON native_actor_ownerships
                 BEGIN SELECT RAISE(ABORT, 'fixture forget storage failure'); END;",
            )
            .unwrap();
        let error = retained_actor::reconcile_retired_actors(&host).unwrap_err();
        assert!(error.contains("fixture forget storage failure"), "{error}");
        fault
            .execute_batch("DROP TRIGGER reject_pending_forget;")
            .unwrap();
    }
    drop(fault);

    retained_actor::reconcile_retired_actors(&host).unwrap();

    {
        let registry = registry.lock().unwrap();
        assert!(
            registry
                .native_actor_ownership(corrupt_id)
                .unwrap()
                .is_some()
        );
        assert!(
            registry
                .native_actor_retirement(corrupt_id)
                .unwrap()
                .is_none()
        );
        assert!(
            registry
                .native_actor_ownership(mismatch_id)
                .unwrap()
                .is_some()
        );
        assert!(
            registry
                .native_actor_retirement(mismatch_id)
                .unwrap()
                .is_none()
        );
        #[cfg(target_os = "linux")]
        {
            assert!(
                registry
                    .native_actor_ownership(pending_id)
                    .unwrap()
                    .is_none()
            );
            assert!(
                !holders::socket(&native, pending_terminal)
                    .with_extension("json")
                    .exists()
            );
        }
        #[cfg(target_os = "macos")]
        {
            assert!(
                registry
                    .native_actor_ownership(pending_id)
                    .unwrap()
                    .is_some()
            );
            assert!(
                holders::socket(&native, pending_terminal)
                    .with_extension("json")
                    .exists()
            );
        }
        // A dead pending row still bound to an agent stays recorded so close
        // and resume keep exact owner evidence instead of seeing Unproved.
        assert!(
            registry
                .native_actor_ownership(bound_pending_id)
                .unwrap()
                .is_some()
        );
        assert!(
            holders::socket(&native, bound_pending_terminal)
                .with_extension("json")
                .exists()
        );
        assert!(
            registry
                .native_actor_ownership(installed_unproved_id)
                .unwrap()
                .is_some()
        );
        assert!(
            registry
                .native_actor_retirement(installed_unproved_id)
                .unwrap()
                .is_none()
        );
        assert!(
            registry
                .native_actor_retirement(healthy_id)
                .unwrap()
                .is_some()
        );
    }

    // Losing the daemon lease still stops reconciliation with an error.
    drop(lease);
    assert!(retained_actor::reconcile_retired_actors(&host).is_err());
}

/// #9751: a chat taking over a terminal's conversation keeps the terminal's
/// account environment instead of letting a window's different `OPENAI_API_KEY`
/// or `OPENAI_BASE_URL` override it, while brand-new standalone chats still
/// inherit the window's execution environment.
#[test]
fn terminal_origin_preserves_terminal_account_key_over_window_environment() {
    let (directory, host, saved) = upgrade_fixture();
    let home = directory.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        directory.path().join("omp"),
        r#"#!/usr/bin/python3
import json, os, sys
identity = (
    sys.argv[sys.argv.index("--resume") + 1]
    if "--resume" in sys.argv
    else "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"
)
print(json.dumps({"type": "ready"}), flush=True)
for line in sys.stdin:
    request = json.loads(line)
    data = {"sessionId": identity, "messages": []}
    print(json.dumps({"type": "response", "id": request["id"], "command": request["type"], "success": True, "data": data}), flush=True)
"#,
    )
    .unwrap();
    let home_text = home.to_string_lossy().into_owned();
    let base_recipe = LaunchRecipe {
        program: saved.source.launch.recipe.program.clone(),
        arguments: Vec::new(),
        working_directory: directory.path().to_owned(),
        environment: BTreeMap::from([("HOME".into(), home_text.clone())]),
        unset_environment: Default::default(),
    };

    // 1. Exact terminal origin (such as `end_codex` or a returned terminal)
    // keeps the terminal's verified key over the window's execution
    // environment, window-seeded `OPENAI_BASE_URL`, and window-seeded
    // `unset_environment` (such as a Linked account's credential removals).
    let exact_id = "12345678-1234-4234-8234-123456789abc";
    let exact_origin = crate::host::state::TerminalConversationOrigin::Exact(
        crate::terminal_ipc::ChatExecutionEnvironment(BTreeMap::from([
            ("HOME".into(), home_text.clone()),
            ("OPENAI_API_KEY".into(), "terminal-exact-key".into()),
        ])),
    );
    assert!(!format!("{exact_origin:?}").contains("terminal-exact-key"));
    host.lock().unwrap().record_terminal_conversation_origin(
        Provider::Omp,
        exact_id,
        &base_recipe,
        exact_origin,
    );
    let mut exact_recipe = base_recipe.clone();
    exact_recipe
        .environment
        .insert("OPENAI_BASE_URL".into(), "https://window.example".into());
    exact_recipe
        .unset_environment
        .insert("OPENAI_API_KEY".into());
    let exact_session = Session {
        id: TerminalId::new(),
        launch: chat::Launch {
            provider: Provider::Omp,
            recipe: exact_recipe,
            session_id: Some(exact_id.into()),
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    let window_env = crate::terminal_ipc::ChatExecutionEnvironment(BTreeMap::from([(
        "OPENAI_API_KEY".into(),
        "window-override-key".into(),
    )]));
    process(
        &host,
        1,
        ClientRequest::ChatStart {
            session: exact_session.clone(),
            source: None,
            terminate_source: false,
            execution_environment: window_env.clone(),
        },
    )
    .unwrap();
    let exact_handle = host.lock().unwrap().chats[&exact_session.id]
        .handle()
        .clone();
    let exact_started = exact_handle.execution_environment().0;
    assert_eq!(
        exact_started.get("OPENAI_API_KEY").map(String::as_str),
        Some("terminal-exact-key")
    );
    assert!(!exact_started.contains_key("OPENAI_BASE_URL"));
    exact_handle.close().unwrap();

    // 2. Daemon-spawned terminal origin (retired terminal reopened from Resume
    // chat) ignores the window's `OPENAI_API_KEY`, window-seeded
    // `OPENAI_BASE_URL`, and window-seeded `unset_environment`.
    let daemon_id = "22345678-1234-4234-8234-123456789abc";
    let mut daemon_terminal_env = base_recipe.environment.clone();
    daemon_terminal_env.insert("OPENAI_BASE_URL".into(), "https://terminal.example".into());
    let daemon_origin = crate::host::state::TerminalConversationOrigin::Daemon {
        environment: daemon_terminal_env,
        unset_environment: Default::default(),
    };
    assert!(!format!("{daemon_origin:?}").contains(&home_text));
    host.lock().unwrap().record_terminal_conversation_origin(
        Provider::Omp,
        daemon_id,
        &base_recipe,
        daemon_origin,
    );
    let mut daemon_resume_recipe = base_recipe.clone();
    daemon_resume_recipe
        .environment
        .insert("OPENAI_BASE_URL".into(), "https://window.example".into());
    daemon_resume_recipe
        .unset_environment
        .insert("OPENAI_BASE_URL".into());
    let daemon_session = Session {
        id: TerminalId::new(),
        launch: chat::Launch {
            provider: Provider::Omp,
            recipe: daemon_resume_recipe,
            session_id: Some(daemon_id.into()),
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    process(
        &host,
        1,
        ClientRequest::ChatStart {
            session: daemon_session.clone(),
            source: None,
            terminate_source: false,
            execution_environment: window_env.clone(),
        },
    )
    .unwrap();
    let daemon_handle = host.lock().unwrap().chats[&daemon_session.id]
        .handle()
        .clone();
    let daemon_started = daemon_handle.execution_environment().0;
    assert_ne!(
        daemon_started.get("OPENAI_API_KEY").map(String::as_str),
        Some("window-override-key")
    );
    assert_eq!(
        daemon_started.get("OPENAI_BASE_URL").map(String::as_str),
        Some("https://terminal.example")
    );
    daemon_handle.close().unwrap();

    // 3. Explicit account recovery (even with `state.account_moves` empty, as
    // when `automatic` is `None`) bypasses any stale terminal origin.
    let recovery_session = Session {
        id: TerminalId::new(),
        launch: chat::Launch {
            provider: Provider::Omp,
            recipe: base_recipe.clone(),
            session_id: Some(exact_id.into()),
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    assert!(host.lock().unwrap().account_moves.is_empty());
    start_for_account_recovery(&host, 1, recovery_session.clone(), window_env.clone()).unwrap();
    let recovery_handle = host.lock().unwrap().chats[&recovery_session.id]
        .handle()
        .clone();
    let recovery_started = recovery_handle.execution_environment().0;
    assert_eq!(
        recovery_started.get("OPENAI_API_KEY").map(String::as_str),
        Some("window-override-key")
    );
    recovery_handle.close().unwrap();

    // 4. Symlinked uncreated account roots canonicalize to the same origin key
    // before and after the directory is created.
    let link_home = directory.path().join("home-link");
    std::os::unix::fs::symlink(&home, &link_home).unwrap();
    let mut linked_recipe = base_recipe.clone();
    linked_recipe
        .environment
        .insert("HOME".into(), link_home.to_string_lossy().into_owned());
    assert!(
        host.lock()
            .unwrap()
            .terminal_conversation_origin(Provider::Omp, exact_id, &linked_recipe)
            .is_some(),
        "symlinked ancestor must resolve to the same terminal origin key even before .omp exists"
    );
    std::fs::create_dir_all(home.join(".omp/agent")).unwrap();
    assert!(
        host.lock()
            .unwrap()
            .terminal_conversation_origin(Provider::Omp, exact_id, &linked_recipe)
            .is_some(),
        "creating the account root directory must keep matching the recorded terminal origin key"
    );

    // 5. Ordinary brand-new standalone chat still inherits the window's key.
    let standalone_session = Session {
        id: TerminalId::new(),
        launch: chat::Launch {
            provider: Provider::Omp,
            recipe: base_recipe,
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    process(
        &host,
        1,
        ClientRequest::ChatStart {
            session: standalone_session.clone(),
            source: None,
            terminate_source: false,
            execution_environment: window_env,
        },
    )
    .unwrap();
    let standalone_handle = host.lock().unwrap().chats[&standalone_session.id]
        .handle()
        .clone();
    let standalone_started = standalone_handle.execution_environment().0;
    assert_eq!(
        standalone_started.get("OPENAI_API_KEY").map(String::as_str),
        Some("window-override-key")
    );
    standalone_handle.close().unwrap();
}

/// A fresh pane from Resume has neither an old card nor an attached terminal.
#[test]
fn terminal_origin_outlives_the_pane_and_daemon_but_never_saves_the_key() {
    use crate::host::{model::Registry, state::TerminalConversationOrigin};

    if isolated_chat_case_with(
        "CAGENTS_TERMINAL_ORIGIN_TEST",
        &[
            ("OPENAI_API_KEY", "new-daemon-key"),
            ("OPENAI_BASE_URL", "https://inherited.example"),
        ],
    ) {
        return;
    }
    let (directory, first, saved) = upgrade_fixture();
    let path = directory.path().join("workspace.sqlite3");
    let open = |host: &SharedHost| {
        assert!(
            host.lock()
                .unwrap()
                .install_model(Registry::at(&path).unwrap())
        );
    };
    open(&first);
    let mut session = saved.source;
    session.proof = None;
    let home = directory.path().join("home");
    let alias = directory.path().join("alias");
    std::fs::create_dir(&home).unwrap();
    std::os::unix::fs::symlink(&home, &alias).unwrap();
    session
        .launch
        .recipe
        .environment
        .insert("HOME".into(), home.to_string_lossy().into_owned());
    session.launch.recipe.environment.insert(
        "XDG_DATA_HOME".into(),
        home.join("data").to_string_lossy().into_owned(),
    );
    let environment =
        crate::terminal_ipc::ChatExecutionEnvironment(session.launch.recipe.environment.clone());
    first.lock().unwrap().record_terminal_conversation_origin(
        session.launch.provider,
        session.launch.session_id.as_deref().unwrap(),
        &session.launch.recipe,
        TerminalConversationOrigin::Exact(environment),
    );
    let resume = |host: &SharedHost, session: &Session| {
        process(
            host,
            1,
            ClientRequest::ChatStart {
                session: session.clone(),
                source: None,
                terminate_source: false,
                execution_environment: crate::terminal_ipc::ChatExecutionEnvironment(
                    BTreeMap::from([("OPENAI_API_KEY".into(), "another-windows-key".into())]),
                ),
            },
        )
        .unwrap();
        let handle = host.lock().unwrap().chats[&session.id].handle().clone();
        let environment = handle.execution_environment().0;
        handle.close().unwrap();
        environment
    };
    assert!(!resume(&first, &session).contains_key("OPENAI_API_KEY"));
    drop(first);
    let db = rusqlite::Connection::open(&path).unwrap();
    let (count, key): (usize, Vec<u8>) = db
        .query_row(
            "SELECT count(*), conversation FROM terminal_conversations",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(key.len(), 32);
    drop(db);

    // The terminal's exact environment has gone. A provider listing in a new
    // window may seed the recipe as well as the execution environment.
    let (_unused, second, _) = upgrade_fixture();
    open(&second);
    session.id = TerminalId::new();
    session.launch.recipe.environment.extend([
        ("HOME".into(), alias.to_string_lossy().into_owned()),
        (
            "XDG_DATA_HOME".into(),
            alias.join("data").to_string_lossy().into_owned(),
        ),
        (
            "OPENAI_BASE_URL".into(),
            "https://another-window.example".into(),
        ),
        ("PATH".into(), "/another-window".into()),
    ]);
    let resumed = resume(&second, &session);
    assert!(!resumed.contains_key("OPENAI_API_KEY"));
    assert!(!resumed.contains_key("OPENAI_BASE_URL"));
    assert!(
        !resumed
            .get("PATH")
            .is_some_and(|path| path.contains("/another-window"))
    );

    let empty = BTreeMap::new();
    let mut other = session.launch.clone();
    other.recipe.environment.remove("XDG_DATA_HOME");
    other.recipe.environment.insert(
        "HOME".into(),
        directory
            .path()
            .join("other")
            .to_string_lossy()
            .into_owned(),
    );
    assert!(
        terminal_origin::for_resume(&second, &other, &empty)
            .unwrap()
            .is_none()
    );
    other = session.launch.clone();
    other.session_id = Some("22345678-1234-4234-8234-123456789abc".into());
    assert!(
        terminal_origin::for_resume(&second, &other, &empty)
            .unwrap()
            .is_none()
    );
    other = session.launch.clone();
    other.provider = Provider::Claude;
    assert!(
        terminal_origin::for_resume(&second, &other, &empty)
            .unwrap()
            .is_none()
    );

    // One writer suffices. With neither available a resume can't guess at the
    // account, and a handoff must not stop its terminal.
    let workspace = second.services().workspace_registry();
    second.services().set_workspace_registry(None);
    assert!(
        terminal_origin::for_resume(&second, &session.launch, &empty)
            .unwrap()
            .is_some()
    );
    let execution = second.services().take_execution_registry();
    assert!(terminal_origin::for_resume(&second, &session.launch, &empty).is_err());
    assert!(terminal_origin::remember(&second, &session.launch, &empty).is_err());
    second.services().set_execution_registry(execution);
    second.services().set_workspace_registry(workspace);
    terminal_origin::switched(&second, &session.launch);
    assert!(
        terminal_origin::for_resume(&second, &session.launch, &empty)
            .unwrap()
            .is_none()
    );
}

#[test]
fn terminal_origin_requires_the_same_key_and_route_after_a_restart() {
    use crate::host::model::Registry;

    if isolated_chat_case_with(
        "CAGENTS_TERMINAL_ACCOUNT_TEST",
        &[
            ("OPENAI_API_KEY", "login-key"),
            ("OPENAI_BASE_URL", "https://login.example"),
        ],
    ) {
        return;
    }
    let (directory, host, saved) = upgrade_fixture();
    let path = directory.path().join("workspace.sqlite3");
    assert!(
        host.lock()
            .unwrap()
            .install_model(Registry::at(&path).unwrap())
    );
    let mut session = saved.source;
    session.proof = None;
    let mut original: BTreeMap<String, String> = BTreeMap::from([
        ("OPENAI_API_KEY".into(), "a-terminal-key".into()),
        ("OPENAI_BASE_URL".into(), "https://terminal.example".into()),
    ]);
    let request = |session: &Session| ClientRequest::ChatStart {
        session: session.clone(),
        source: None,
        terminate_source: false,
        execution_environment: crate::terminal_ipc::ChatExecutionEnvironment(BTreeMap::from([(
            "OPENAI_API_KEY".into(),
            "window-key".into(),
        )])),
    };
    for (name, restored) in [
        ("OPENAI_API_KEY", "login-key"),
        ("OPENAI_BASE_URL", "https://login.example"),
    ] {
        terminal_origin::remember(&host, &session.launch, &original).unwrap();
        terminal_origin::attached(&host, &session.launch, &BTreeMap::new()).unwrap();
        let refusal = process(&host, 1, request(&session)).unwrap_err();
        assert!(refusal.message.contains(name), "{}", refusal.message);
        assert!(!refusal.message.contains("switch accounts"));
        assert!(!refusal.message.contains("a-terminal-key"));
        assert!(!refusal.message.contains("https://terminal.example"));
        assert!(!host.lock().unwrap().chats.contains_key(&session.id));
        original.insert(name.to_owned(), restored.to_owned());
    }
    terminal_origin::remember(&host, &session.launch, &original).unwrap();
    let db = rusqlite::Connection::open(&path).unwrap();
    let settings: String = db
        .query_row("SELECT settings FROM terminal_conversations", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(settings.contains("OPENAI_API_KEY"));
    assert!(!settings.contains("login-key"));
    assert!(!settings.contains("https://login.example"));
    drop(db);
    drop(host);

    let (_unused, restarted, _) = upgrade_fixture();
    assert!(
        restarted
            .lock()
            .unwrap()
            .install_model(Registry::at(&path).unwrap())
    );
    session.id = TerminalId::new();
    process(&restarted, 1, request(&session)).unwrap();
    let handle = restarted.lock().unwrap().chats[&session.id]
        .handle()
        .clone();
    let received = handle.execution_environment().0;
    assert_eq!(received["OPENAI_API_KEY"], "login-key");
    assert_eq!(received["OPENAI_BASE_URL"], "https://login.example");
    handle.close().unwrap();
}

#[test]
fn terminal_origin_follows_a_home_supplied_by_the_window() {
    use crate::host::model::Registry;

    let (directory, host, saved) = upgrade_fixture();
    let path = directory.path().join("workspace.sqlite3");
    assert!(
        host.lock()
            .unwrap()
            .install_model(Registry::at(&path).unwrap())
    );
    let mut launch = saved.launch;
    launch.provider = Provider::Codex;
    let selected = BTreeMap::from([(
        "CODEX_HOME".to_owned(),
        directory
            .path()
            .join("account")
            .to_string_lossy()
            .into_owned(),
    )]);
    launch.recipe.environment = selected.clone();
    terminal_origin::remember(&host, &launch, &BTreeMap::new()).unwrap();
    launch.recipe.environment.clear();
    let found = terminal_origin::for_resume(&host, &launch, &selected)
        .unwrap()
        .unwrap();
    assert_eq!(found.launch.recipe.environment, selected);
    let mut daemon = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "unrelated".to_owned())]);
    found.filter(&mut daemon);
    assert!(daemon.is_empty());
}
