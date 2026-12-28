//! Actual HOST fresh preparation, private helper bootstrap, and provider wire ID.
use super::*;
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

#[test]
fn fresh_host_launch_keeps_prepared_identity_and_rejects_foreign_provider_frames() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = super::retained_resolution_tests::isolated() else {
        return;
    };
    fn wait(mut condition: impl FnMut() -> bool, reason: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !condition() {
            assert!(Instant::now() < deadline, "{reason}");
            thread::sleep(Duration::from_millis(10));
        }
    }
    install_provider(&root.join("bin/claude"));
    let proof = HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("prepared-identity-fixture"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: crate::model::HostIncarnation::new("first"),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut state = HostState::new(proof.clone());
    state.install_model(super::super::model::Registry::at(&root.join("registry.sqlite3")).unwrap());
    let host = Arc::new(HostLock::new(state));
    let source = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        root.join("project"),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    assert!(source.launch.session_id.is_none());
    let id = source.id;
    let context =
        Arc::new(chat::protocol::ExecutionContext::capture(&root.join("project")).unwrap());
    // This is the real HOST entry, including its first protocol::create call.
    start_execution(&host, 0, source, context).unwrap();
    let handle = host.lock().unwrap().chats[&id].handle();
    let identity = handle
        .actor_identity()
        .expect("actual retained helper required");
    struct Cleanup {
        handle: Handle,
        record: crate::daemon::holder_registry::Record,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if self.handle.close().is_ok() && self.handle.finish_retained_close().is_ok() {
                return;
            }
            // Failed fixtures kill only their own exact process incarnations;
            // this is teardown, not evidence of semantic retirement.
            for process in [&self.record.root, &self.record.holder] {
                super::retained_resolution_tests::stop_fixture_process(process);
            }
        }
    }
    let _cleanup = Cleanup {
        handle: handle.clone(),
        record: identity.record.clone(),
    };
    wait(
        || handle.attachment_snapshot().ready,
        "provider did not initialize",
    );
    handle
        .command(chat::Command::Prompt {
            text: "identity probe".into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        })
        .unwrap();
    wait(
        || root.join("received.json").exists(),
        "provider did not receive the first prompt",
    );
    let received: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("received.json")).unwrap()).unwrap();
    assert_eq!(
        received["argv_id"], received["prompt_id"],
        "first prompt must use the HOST-prepared provider UUID before any provider reply"
    );
    assert_eq!(
        received["resume"], false,
        "fresh launch must not become a disk resume"
    );
    let inspection = Handle::inspect_remote(&identity.record, proof).unwrap();
    assert!(
        inspection.source.launch.session_id.is_none(),
        "provisional UUID must not rewrite the issued pre-ID source"
    );
    assert!(
        inspection.state.confirmed_session.is_none(),
        "provider has not replied yet"
    );
    fs::write(root.join("release"), b"release").unwrap();
    wait(
        || handle.attachment_snapshot().session_id.as_deref() == received["argv_id"].as_str(),
        "exact provider reply was not accepted",
    );
    fs::write(root.join("foreign"), b"foreign").unwrap();
    wait(
        || {
            handle
                .attachment_snapshot()
                .error
                .as_deref()
                .is_some_and(|error| error.contains("different session ID"))
        },
        "foreign provider identity must fail closed",
    );
    let snapshot = handle.snapshot(None).unwrap();
    assert!(!snapshot.items.iter().any(|item| matches!(&item.content,
        chat::ItemContent::Text { text, .. } if text.contains("FOREIGN_CONTENT_MUST_NOT_ENTER"))));
}

fn install_provider(path: &Path) {
    fs::write(path, r#"#!/usr/bin/python3
import json, pathlib, sys, time, uuid
root=pathlib.Path(__file__).resolve().parent.parent
session=next(arg.split('=',1)[1] for arg in sys.argv[1:] if arg.startswith('--session-id='))
def send(frame): print(json.dumps(frame),flush=True)
def wait(name):
    deadline=time.monotonic()+15
    while not (root/name).exists():
        if time.monotonic()>=deadline: raise RuntimeError('fixture release timed out')
        time.sleep(0.01)
for line in sys.stdin:
    frame=json.loads(line)
    if frame.get('type')=='control_request':
        send({'type':'control_response','response':{'subtype':'success','request_id':frame['request_id'],'response':{}}})
    elif frame.get('type')=='user':
        receipt={'argv_id':session,'prompt_id':frame.get('session_id'),'resume':any(arg=='--resume' or arg.startswith('--resume=') or arg=='-r' for arg in sys.argv[1:])}
        temporary=root/'received.tmp'
        temporary.write_text(json.dumps(receipt));temporary.replace(root/'received.json')
        wait('release')
        send({'type':'user','uuid':frame['uuid'],'session_id':session,'message':{'role':'user','content':'identity probe'}})
        send({'type':'result','uuid':'own-result','subtype':'success','session_id':session,'result':''})
        wait('foreign')
        send({'type':'assistant','uuid':'foreign-frame','session_id':str(uuid.uuid4()),'message':{'id':'foreign-message','role':'assistant','content':[{'type':'text','text':'FOREIGN_CONTENT_MUST_NOT_ENTER'}]}})
"#).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn exact_closed_claude_queue_is_readable_from_its_retirement() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = super::retained_resolution_tests::isolated() else {
        return;
    };
    let provider = root.join("bin/claude");
    fs::write(
        &provider,
        r#"#!/usr/bin/python3
import json, pathlib, sys, uuid
session=next(arg.split('=',1)[1] for arg in sys.argv[1:] if arg.startswith('--session-id='))
def send(frame): print(json.dumps(frame), flush=True)
first_seen = False
for line in sys.stdin:
    frame=json.loads(line)
    if frame.get('type') == 'control_request':
        send({'type':'control_response', 'response':{'subtype':'success','request_id':frame['request_id'],'response':{'claude_code_version':'2.1.286'}}})
        if frame.get('request',{}).get('subtype') == 'interrupt':
            send({'type':'result','uuid':'interrupted-turn','subtype':'success','is_error':False,'session_id':session,'terminal_reason':'aborted_streaming'})
    elif frame.get('type') == 'user':
        if first_seen:
            if pathlib.Path('acknowledge').exists():
                send({'type':'command_lifecycle','command_uuid':frame['uuid'],'state':'queued','session_id':session})
                send({'type':'assistant','uuid':str(uuid.uuid4()),'session_id':session,'message':{'id':'acknowledged','role':'assistant','content':[{'type':'text','text':'The queue was acknowledged'}]}})
            pathlib.Path('queue-received').touch()
        else:
            first_seen = True
            send({'type':'user','uuid':frame['uuid'],'session_id':session,'message':frame['message']})
"#,
    )
    .unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    let proof = HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("retired-queue-fixture"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: crate::model::HostIncarnation::new("first"),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut state = HostState::new(proof);
    state.install_model(super::super::model::Registry::at(&root.join("registry.sqlite3")).unwrap());
    let host = Arc::new(HostLock::new(state));
    let notifications = super::super::notifications::Broker::start(
        &host,
        crate::notifications::Application::Cagents,
    )
    .unwrap();
    host.services()
        .set_notifications(Some(notifications.handle()));
    let working = root.join("project");
    fn wait(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !condition() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
    }
    struct Cleanup(crate::daemon::holder_registry::Record);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for process in [&self.0.root, &self.0.holder] {
                super::retained_resolution_tests::stop_fixture_process(process);
            }
        }
    }
    let prompt = |text: &str, mode| chat::Command::Prompt {
        text: text.into(),
        attachments: Vec::new(),
        mode,
    };
    let queued = "this message remained held";
    let received = working.join("queue-received");
    for acknowledge in [false, true] {
        if acknowledge {
            fs::write(working.join("acknowledge"), "").unwrap();
        }
        let id = TerminalId::new();
        let source = chat::fresh_session(
            Provider::Claude,
            id,
            working.clone(),
            &crate::account::Account::system(Provider::Claude),
        )
        .unwrap();
        let context = Arc::new(chat::protocol::ExecutionContext::capture(&working).unwrap());
        start_execution(&host, 0, source, context).unwrap();
        let handle = host.lock().unwrap().chats[&id].handle();
        let _cleanup = Cleanup(handle.actor_identity().unwrap().record);
        wait(|| handle.attachment_snapshot().ready);
        handle
            .command(prompt("first message", chat::PromptMode::Send))
            .unwrap();
        wait(|| handle.confirmed_session_id().is_some());
        // Wire-queued steers require provider acknowledgement before recovery;
        // locally buffered Queue prompts are always proved without a wire write.
        handle
            .command(prompt(queued, chat::PromptMode::Steer))
            .unwrap();
        wait(|| received.exists());
        fs::remove_file(&received).unwrap();
        wait(|| {
            handle.snapshot(None).is_some_and(|snapshot| {
                (!acknowledge
                    || snapshot.items.iter().any(|item| {
                        matches!(&item.content, chat::ItemContent::Text { text, .. }
                            if text.contains("The queue was acknowledged"))
                    }))
                    && snapshot
                        .queued_messages
                        .iter()
                        .any(|message| message.text == queued)
            })
        });

        let source = host.lock().unwrap().chats[&id].current_session();
        assert!(matches!(
            process(&host, 0, ClientRequest::ChatClose { chat_id: id }).unwrap(),
            ServerResponse::ChatClosed { .. }
        ));
        assert!(!host.lock().unwrap().chats.contains_key(&id));
        let read = |source| {
            process(
                &host,
                0,
                ClientRequest::ChatReadExitedQueue {
                    source,
                    execution: None,
                },
            )
        };
        let attest = |source| {
            process(
                &host,
                0,
                ClientRequest::ChatReadRetiredQueueAttestation { source },
            )
        };
        assert!(matches!(
            read(source.clone()).unwrap(),
            ServerResponse::ChatExitedQueue { queued: None, .. }
        ));
        let ServerResponse::ChatExitedQueue {
            source: recovered,
            queued: page,
        } = attest(source.clone()).unwrap()
        else {
            panic!("missing exact queue response");
        };
        assert_eq!(recovered, id);
        if !acknowledge {
            assert!(page.is_none(), "the optimistic queue was never confirmed");
            continue;
        }
        let page = page.expect("the exact retired queue is missing");
        let queue: chat::ExitedQueue = postcard::from_bytes(&page.bytes).unwrap();
        assert_eq!(queue.confirmed_session, source.launch.session_id);
        assert!(queue.account_scope.is_some());
        assert_eq!(queue.messages.len(), 1);
        assert_eq!(queue.messages[0].text, queued);

        assert!(matches!(
            process(
                &host,
                0,
                ClientRequest::ChatCommitExitedQueue {
                    source: source.clone(),
                    queue_ids: vec![queue.messages[0].id.clone()],
                },
            )
            .unwrap(),
            ServerResponse::Accepted
        ));
        assert!(matches!(
            read(source.clone()).unwrap(),
            ServerResponse::ChatExitedQueue { queued: None, .. }
        ));
        let ServerResponse::ChatExitedQueue {
            queued: Some(after),
            ..
        } = attest(source.clone()).unwrap()
        else {
            panic!("the retained attestation must survive a consumable queue commit");
        };
        assert_eq!(after.bytes, page.bytes);
        let mut foreign = source;
        foreign.launch.session_id = Some("unissued-session".into());
        assert!(!matches!(
            attest(foreign),
            Ok(ServerResponse::ChatExitedQueue {
                queued: Some(_),
                ..
            })
        ));
    }
}
