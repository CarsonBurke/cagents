//! A Stop for a turn that ended leaves the agent's next one, whoever directs
//! the agent, and what waits for its provider alone.
use super::*;
use crate::{
    chat::runtime::Handle,
    terminal_ipc::{
        ClientEnvelope, FrameCodec, MAX_FRAME_BYTES, PROTOCOL_VERSION, ProtocolErrorCode,
        ServerEnvelope, ServerMessage,
        capabilities::{Capabilities, read_hello},
        named::{
            BranchAsk, BranchPlace, ChatBranchBefore, ChatBranchBeforeReply, ChatStop,
            ChatTaskStop, ChatTaskStopReply, Frame, NamedEnvelope, Operation,
        },
        write_frame,
    },
};
use std::os::unix::net::UnixStream;

const WINDOW: u64 = 17;
/// A publication of the first turn, or from before it.
const EARLY: u64 = 1;

#[test]
fn a_late_stop_takes_no_agent_over() {
    if isolated("host::agent_execution::tests::late_stop::a_late_stop_takes_no_agent_over")
        .is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let handle = exercise(&host, request, path.parent().unwrap());
    assert!(!handle.is_remote());
}

/// The same where a helper keeps the conversation, and this daemon has only
/// what it reports.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_late_stop_takes_no_retained_agent_over() {
    if isolated_retained() {
        return;
    }
    let (host, request, path) = fixture();
    let proof = host.lock().unwrap().proof().clone();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let notifications = crate::host::notifications::Broker::start(
        &host,
        crate::notifications::Application::Cagents,
    )
    .unwrap();
    host.services()
        .set_notifications(Some(notifications.handle()));
    let handle = exercise(&host, request, path.parent().unwrap());
    assert!(handle.is_remote(), "a helper must keep the conversation");
}

/// Closes the conversation however the test ends, so its provider goes too.
struct Close<'a>(&'a SharedHost, TerminalId);

impl Drop for Close<'_> {
    fn drop(&mut self) {
        let closed = crate::host::chat::process(
            self.0,
            EXECUTION_CLIENT,
            ClientRequest::ChatClose { chat_id: self.1 },
        );
        if let Err(error) = closed {
            eprintln!("the late Stop fixture did not close: {}", error.message);
        }
    }
}

fn exercise(host: &SharedHost, request: Submit, root: &Path) -> Handle {
    let (first, handle) = settled_agent_before_resume(host, request);
    let agent = first.agent;
    let (status, _) = status(host, &Authority::default(), agent).unwrap();
    let Some(HostedSession::Chat(session)) = status.session else {
        panic!("expected the agent's chat");
    };
    let chat = session.id;
    let _close = Close(host, chat);
    let owner_keeps_it = || {
        !registry(host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_is_interactive(agent)
            .unwrap()
    };
    crate::host::chat::process(
        host,
        WINDOW,
        ClientRequest::ChatAttach {
            session: session.clone(),
        },
    )
    .unwrap();

    // The next run's prompt waits for the provider: a Stop would withdraw it.
    eventually(
        || handle.stop_came_late(EARLY, true),
        "the first turn was not known to have ended",
    );
    assert!(!handle.stop_came_late(EARLY, false), "no later turn runs");
    let control = host.lock().unwrap().control_gate.clone();
    let gate = agent_gate(host, agent);
    *gate.lock().unwrap() = Some(Undelivered {
        run: first.id,
        admission: Some(control.shared().retain(Arc::clone(&control))),
    });
    let late = crate::host::chat::stop_seen(host, WINDOW, chat, EARLY).unwrap();
    let waiting = gate.lock().unwrap().take().unwrap();
    assert!(late);
    assert!(waiting.admission.is_some(), "the prompt was withdrawn");
    assert!(
        owner_keeps_it(),
        "a Stop that came late took the agent over"
    );
    drop(waiting);

    // The provider goes on by itself.
    resume_provider_turn(root, &handle);
    eventually(
        || handle.stop_came_late(EARLY, false),
        "the resumed turn was not told from the first",
    );
    // Lateness can show only once the agent's gate is held.
    let stop = || ClientRequest::ChatCommand {
        chat_id: chat,
        command: Command::Interrupt,
    };
    let done: ServerResponse = interactive_unless(
        host,
        WINDOW,
        stop(),
        |next_waiting| {
            assert!(!next_waiting);
            Ok(true)
        },
        |_| panic!("a Stop that came late went on"),
    )
    .unwrap();
    assert!(matches!(done, ServerResponse::Accepted));
    assert!(owner_keeps_it());

    let late = ChatStop {
        chat: session.id,
        seen: EARLY,
    };
    assert!(ask_by_name(host, &session, late).late);
    assert!(owner_keeps_it());

    // Stopping one command it left running is neither a Stop of the turn nor
    // a takeover, also where that command has gone.
    let stop_task = |item: Option<&str>| {
        let stop = ChatTaskStop {
            chat: session.id,
            item: item.map(str::to_owned),
        };
        ask_by_name(host, &session, stop)
    };
    assert_eq!(stop_task(None), ChatTaskStopReply::Able(true));
    assert_eq!(
        stop_task(Some("gone")),
        ChatTaskStopReply::Stop(chat::TaskStop::Refused(chat::TASK_NOT_RUNNING.into()))
    );
    assert!(owner_keeps_it());

    // Nor is a conversation started from before one of its messages, which
    // waits for the turn. Another agent can't start one: it would be the
    // person's.
    let branch = |ask| {
        let chat = session.id;
        ask_by_name(host, &session, ChatBranchBefore { chat, ask })
    };
    assert_eq!(branch(BranchAsk::Able), ChatBranchBeforeReply::Able(true));
    let place = BranchPlace {
        item: "aaaaaaaa-0000-4000-8000-000000000001:0".into(),
        name: "Edited".into(),
    };
    for ask in [BranchAsk::Before(place), BranchAsk::First] {
        assert!(matches!(
            branch(ask),
            ChatBranchBeforeReply::Branched(chat::BranchedBefore::Refused(reason))
                if reason.starts_with("Wait for Claude Code to finish")
        ));
    }
    assert!(owner_keeps_it());
    let asking = WINDOW + 2;
    terminals::authenticate(host, asking, &agent_authority(host, agent)).unwrap();
    let refused = crate::host::chat::branches_before(host, asking, chat)
        .err()
        .expect("only the person starts one");
    assert_eq!(refused.code, ProtocolErrorCode::PermissionDenied);

    assert_eq!(handle.parent_activity(), Some(State::Running));
    assert!(!root.join("interrupts").exists());

    // One for the turn that runs takes the agent over, as any Stop does.
    let _: ServerResponse = interactive_unless(
        host,
        WINDOW,
        stop(),
        |_| Ok(false),
        |_| Ok(ServerResponse::Accepted),
    )
    .unwrap();
    assert!(!owner_keeps_it());
    std::fs::write(root.join("resume-result"), "").unwrap();
    handle
}

/// Has a window's own connection, attached to `session`, ask `operation` by
/// name, and returns the daemon's reply.
pub(in crate::host::agent_execution) fn ask_by_name<O: Operation>(
    host: &SharedHost,
    session: &chat::Session,
    operation: O,
) -> O::Reply {
    let proof = host.lock().unwrap().proof().clone();
    let (mut client, daemon) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let shared = Arc::clone(host);
    let server = std::thread::spawn(move || {
        crate::host::client::serve_fixture_user(daemon, WINDOW + 1, shared)
    });
    let envelope = |request_id, proof, request| ClientEnvelope {
        version: PROTOCOL_VERSION,
        request_id,
        proof,
        request,
    };
    let connect = envelope(
        1,
        None,
        ClientRequest::Connect {
            expected_host: Some(proof.clone()),
            resume: Vec::new(),
        },
    );
    write_frame(
        &mut client,
        &Capabilities::only(O::CAPABILITY).with_frame(connect),
    )
    .unwrap();
    let hello = read_hello::<ServerEnvelope>(&mut client, MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    assert!(
        hello
            .capabilities
            .unwrap()
            .is_some_and(|names| names.contains(O::CAPABILITY))
    );
    let attach = ClientRequest::ChatAttach {
        session: session.clone(),
    };
    write_frame(&mut client, &envelope(2, Some(proof.clone()), attach)).unwrap();
    let asked = NamedEnvelope::new(PROTOCOL_VERSION, 3, proof, O::CAPABILITY, operation).unwrap();
    write_frame(&mut client, &asked.wire()).unwrap();
    // What the conversation publishes to the window comes in between.
    let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
    let reply = loop {
        match codec
            .read_decoding(&mut client, Frame::<ServerEnvelope>::decode)
            .unwrap()
            .expect("the daemon answers by name")
        {
            Frame::Named(reply) => break reply,
            Frame::Baseline(envelope) => assert!(
                !matches!(envelope.message, ServerMessage::Error(_)),
                "{:?}",
                envelope.message
            ),
        }
    };
    assert_eq!(reply.request_id, 3);
    let reply = reply.decode_payload().unwrap();
    drop(client);
    server.join().unwrap();
    reply
}
