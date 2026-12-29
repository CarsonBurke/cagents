use super::*;

/// The daemon recognizes the prompts cagents sends only in what a
/// helper built before that recognition shows, so it doesn't decode
/// every later read of a conversation that has one only to find it
/// already recognized.
#[test]
fn the_daemon_recognizes_its_prompts_only_for_a_helper_built_before_that() {
    let mut actor = RemoteActor::fixture();
    assert!(actor.shows_internal_prompts_as_users());
    Arc::get_mut(&mut actor.0)
        .unwrap()
        .identity
        .record
        .build
        .get_or_insert_with(|| registry::BuildIdentity::current(Kind::Native))
        .capabilities
        .push(crate::agent_execution::mailbox::INTERNAL_PROMPTS_CAPABILITY.into());
    assert!(!actor.shows_internal_prompts_as_users());
}

/// A helper that outlived an update opens only the frames it knows. One sent
/// another would show it as the person's own prompt.
#[test]
fn an_earlier_helper_is_sent_its_owners_prompt_as_it_can_open_it() {
    use crate::agent_execution::mailbox::{
        EVIDENCE_CAPABILITY, OWNER_FRAMES_CAPABILITY, TASK_FRAMES_CAPABILITY,
    };
    let mut actor = RemoteActor::fixture();
    for (capability, accepts) in [
        (EVIDENCE_CAPABILITY, (false, false)),
        (OWNER_FRAMES_CAPABILITY, (true, false)),
        (TASK_FRAMES_CAPABILITY, (true, true)),
    ] {
        Arc::get_mut(&mut actor.0)
            .unwrap()
            .identity
            .record
            .build
            .get_or_insert_with(|| registry::BuildIdentity::current(Kind::Native))
            .capabilities
            .push(capability.into());
        assert_eq!(
            (actor.accepts_owner_frames(), actor.accepts_task_frames()),
            accepts,
            "{capability}"
        );
    }
}

/// One that outlived an update is given a permission request as an ordinary
/// prompt, which it can show, rather than a frame it can't open.
#[test]
fn a_helper_shows_permission_requests_only_once_it_says_so() {
    use crate::agent_execution::mailbox::{EVIDENCE_CAPABILITY, PERMISSION_FRAMES_CAPABILITY};
    let mut actor = RemoteActor::fixture();
    for (capability, accepts) in [
        (EVIDENCE_CAPABILITY, false),
        (PERMISSION_FRAMES_CAPABILITY, true),
    ] {
        Arc::get_mut(&mut actor.0)
            .unwrap()
            .identity
            .record
            .build
            .get_or_insert_with(|| registry::BuildIdentity::current(Kind::Native))
            .capabilities
            .push(capability.into());
        assert_eq!(actor.accepts_permission_frames(), accepts, "{capability}");
    }
}

#[test]
fn the_daemon_opens_frames_for_helpers_without_receipt_lookup() {
    use crate::agent_execution::mailbox::{
        DeliveredFrames, EVIDENCE_CAPABILITY, FRAMES_CAPABILITY, FramedPrompt, Message, Party,
        State,
    };
    use crate::model::{MessageId, TerminalId};

    let mut older = RemoteActor::completed_failure_fixture();
    let mut record = older.identity().record;
    record.build = None;
    assert!(
        !has_frame_capability(&record, EVIDENCE_CAPABILITY),
        "a record without a build"
    );
    record.build = Some(registry::BuildIdentity::current(Kind::Native));
    assert!(
        !has_frame_capability(&record, EVIDENCE_CAPABILITY),
        "a build before the frames"
    );
    // The key-only helper used to advertise frames despite having no receipts.
    record
        .build
        .as_mut()
        .unwrap()
        .capabilities
        .push(FRAMES_CAPABILITY.into());
    Arc::get_mut(&mut older.0).unwrap().identity.record = record.clone();
    let seal = Seal::new([2; 32]);
    let recipient = record.terminal;
    let directory = tempfile::tempdir().unwrap();
    let db = directory.path().join("frames.sqlite3");
    File::create(&db).unwrap();
    let frames = Arc::new(DeliveredFrames::open(&db, TIMEOUT).unwrap());
    let recognize = Arc::new(frames.recognizer(&seal, vec![recipient]));
    older.open_mailbox_frames(recognize.clone());
    assert!(older.opens_frames_for_helper());
    let sent = Message {
        id: MessageId::new(),
        from: Party {
            lineage: None,
            session: Some(TerminalId::new()),
            title: Some("Spectra analysis".into()),
            device: None,
        },
        to: Party::user(),
        reply_to: None,
        body: "Which of these fit your plan?".into(),
        wait_until_ms: None,
        state: State::Pending,
        created_ms: 0,
    };
    let framed = FramedPrompt::batch([&sent], 0);
    frames
        .record(recipient, &framed.evidence(&seal, recipient))
        .unwrap();
    let shown = Snapshot {
        generation: 3,
        items: vec![Arc::new(crate::chat::Item {
            id: "prompt".into(),
            role: crate::chat::Role::User,
            content: crate::chat::ItemContent::Text {
                text: framed.text,
                thinking: false,
                phase: Default::default(),
            },
            started_at: None,
            at: None,
        })],
        ..Default::default()
    };
    *older.0.final_snapshot.lock().unwrap() = Some(Arc::new(shown));
    let read = older.snapshot(None).unwrap();
    assert!(matches!(
        read.items[0].content,
        crate::chat::ItemContent::Delivery { .. }
    ));

    let mut current = RemoteActor::completed_failure_fixture();
    let capabilities = &mut record.build.as_mut().unwrap().capabilities;
    capabilities.retain(|capability| capability != FRAMES_CAPABILITY);
    capabilities.push(EVIDENCE_CAPABILITY.into());
    Arc::get_mut(&mut current.0).unwrap().identity.record = record;
    current.open_mailbox_frames(recognize);
    assert!(!current.opens_frames_for_helper());
}
