mod acp_queue_custody;
mod antigravity_bypass_restart;
mod claude_branch_before;
mod claude_bypass_restart;
mod claude_queue_lifecycle;
#[cfg(target_os = "linux")]
mod courier_receipts;
mod joins;
mod login_recovery;
mod native_exit;
mod streamed_prose;

#[test]
fn transcript_collection_can_defer_on_a_busy_actor_snapshot() {
    let snapshot = Mutex::new(Snapshot {
        session_id: Some("saved-session".into()),
        ..Snapshot::default()
    });
    let active_reader = snapshot.lock().unwrap();
    let busy = std::thread::scope(|scope| {
        let (observed, result) = std::sync::mpsc::channel();
        let snapshot = &snapshot;
        scope.spawn(move || {
            let _ = observed.send(session_id_if_available(snapshot, |state| &state.session_id));
        });
        let busy = result.recv_timeout(crate::test_timing::EVENTUALLY);
        drop(active_reader);
        busy
    });
    assert_eq!(busy.unwrap(), None);
    assert_eq!(
        session_id_if_available(&snapshot, |state| &state.session_id),
        Some(Some("saved-session".into()))
    );
}

/// What an adapter answers a Stop with. Closing a chat waits for its turn to
/// end, so one that never says so holds up the test for that whole wait.
fn turn_ended() -> Step {
    Step {
        events: vec![Event::Status {
            busy: false,
            detail: String::new(),
        }],
        ..Step::default()
    }
}

#[test]
fn notification_frame_fixture_preserves_busy_capture_and_acknowledges_teardown() {
    struct Waiting;
    impl Adapter for Waiting {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Err("fixture commands must not reach the decoder".into())
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step {
                // TurnStarted establishes identity, not busy state. This
                // fixture must report work as well as its input wait.
                events: vec![
                    Event::Status {
                        busy: true,
                        detail: "Fixture work waiting for input".into(),
                    },
                    Event::Waiting(true),
                ],
                ..Step::default()
            })
        }
    }
    let (receipts, snapshot) = notification_frames_with_snapshot_for_test(
        Box::new(Waiting),
        vec![serde_json::Value::Null],
        false,
    );
    assert!(
        snapshot.busy && snapshot.waiting && !snapshot.exited,
        "captured busy={}, waiting={}, exited={}, error_present={}",
        snapshot.busy,
        snapshot.waiting,
        snapshot.exited,
        snapshot.error.is_some(),
    );
    assert!(snapshot.error.is_none());
    assert_eq!(
        receipts.len(),
        1,
        "teardown must not publish a turn outcome"
    );
    assert_eq!(receipts[0].0.kind, crate::notifications::Kind::Waiting);
    assert_eq!(receipts[0].1.request, None);
}

#[test]
fn typed_provider_error_items_keep_full_provenance_and_ids_through_store_hydration() {
    let mut store = Store::new().unwrap();
    let raw = "You've hit your limit · resets 1:30pm (America/Los_Angeles)\noriginal diagnostics";
    for (prompt, failure) in [("prompt-one", "failure-one"), ("prompt-two", "failure-two")] {
        store
            .apply(Event::Item(Item {
                id: prompt.into(),
                role: Role::User,
                content: ItemContent::Text {
                    text: "Explain the limit notice".into(),
                    thinking: false,
                    phase: Phase::Final,
                },
                at: None,
                started_at: None,
            }))
            .unwrap();
        let mut item = Item {
            id: failure.into(),
            role: Role::Assistant,
            content: ItemContent::Text {
                text: raw.into(),
                thinking: false,
                phase: Phase::Final,
            },
            at: None,
            started_at: None,
        };
        assert!(super::super::failure::mark_provider_error(
            crate::agent::Provider::Claude,
            &mut item
        ));
        store.apply(Event::Item(item)).unwrap();
    }
    let window = store.window().unwrap();
    let failures: Vec<_> = window
        .items
        .iter()
        .filter_map(|item| {
            super::super::failure::provider_error_text(crate::agent::Provider::Claude, item)
                .map(|body| (item.id.as_str(), body))
        })
        .collect();
    assert_eq!(failures, [("failure-one", raw), ("failure-two", raw)]);
    assert_eq!(
        window
            .items
            .iter()
            .filter(|item| item.role == Role::User)
            .count(),
        2
    );
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    let quote = Item {
        id: "child-user-quotation".into(),
        role: Role::System,
        content: ItemContent::Text {
            text: raw.into(),
            thinking: false,
            phase: Phase::Final,
        },
        at: None,
        started_at: None,
    };
    for event in store
        .apply(Event::SubagentItem {
            id: "child".into(),
            item: quote,
        })
        .unwrap()
    {
        apply_event(&mut state, &mut indices, event);
    }
    let quoted = &state.subagents[0].items[0];
    assert_eq!(quoted.role, Role::System);
    assert!(
        super::super::failure::provider_error_text(crate::agent::Provider::Claude, quoted)
            .is_none()
    );
    assert!(matches!(&quoted.content, ItemContent::Text { text, .. } if text==raw));
}

#[test]
fn mixed_child_failure_and_background_notice_preserve_real_activity_through_store() {
    let mut store = Store::new().unwrap();
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    let mut apply = |state: &mut Snapshot, event| {
        for event in store.apply(event).unwrap() {
            apply_event(state, &mut indices, event);
        }
    };
    let child = |id: &str, status, waiting, detail: &str| Event::Subagent {
        id: id.into(),
        kind: "Review".into(),
        description: id.into(),
        status: Some(status),
        background: Some(true),
        model: None,
        waiting: Some(waiting),
        detail: Some(detail.into()),
    };
    apply(&mut state, Event::Ready(true));
    apply(
        &mut state,
        Event::Status {
            busy: false,
            detail: "Parent turn ended".into(),
        },
    );
    apply(
        &mut state,
        Event::Error {
            message: "You've hit your limit · resets 1:30pm".into(),
            fatal: false,
        },
    );
    apply(
        &mut state,
        child(
            "failed",
            ToolStatus::Failed,
            false,
            "connection reset by peer",
        ),
    );
    apply(&mut state, child("live", ToolStatus::Running, false, ""));
    apply(
        &mut state,
        child("blocked", ToolStatus::Running, true, "quota exceeded"),
    );
    assert_eq!(state.activity(), ActivityState::Waiting);
    assert!(state.is_working());
    assert!(
        !state.turn_accepted(),
        "children at work leave a refused parent's own turn unaccepted"
    );
    let error = state.error.clone();
    apply(
        &mut state,
        Event::Item(Item {
            id: "actual-background-completion".into(),
            role: Role::User,
            content: ItemContent::Delivery {
                kind: super::super::DeliveryKind::Notice,
                from: String::new(),
                sender: "bash-task".into(),
                summary: "Background command completed (exit code 0)".into(),
                body: String::new(),
            },
            at: None,
            started_at: None,
        }),
    );
    assert!(!state.busy);
    assert_eq!(state.error, error);
    assert_eq!(state.activity(), ActivityState::Waiting);
    assert_eq!(
        state
            .subagents
            .iter()
            .filter(|child| child.status == ToolStatus::Running)
            .count(),
        2
    );
    apply(
        &mut state,
        child("blocked", ToolStatus::Failed, false, "quota exceeded"),
    );
    assert_eq!(
        state.activity(),
        ActivityState::Working,
        "A distinct live child still owns work"
    );
    // A replayed failed child's diagnostic is not a new launch or a parent
    // status update. Its terminal status and the live sibling survive.
    apply(
        &mut state,
        Event::Subagent {
            id: "failed".into(),
            kind: String::new(),
            description: String::new(),
            status: None,
            background: None,
            model: None,
            waiting: Some(true),
            detail: Some("connection reset by peer".into()),
        },
    );
    assert_eq!(state.activity(), ActivityState::Working);
    assert_eq!(
        state
            .subagents
            .iter()
            .find(|child| child.id == "failed")
            .unwrap()
            .status,
        ToolStatus::Failed
    );
    apply(&mut state, child("live", ToolStatus::Succeeded, false, ""));
    assert_eq!(state.activity(), ActivityState::Idle);
    assert_eq!(
        state.error, error,
        "An unrelated completion cannot clear the parent's limit"
    );
}

/// Every subscriber is told what the provider will run by itself whenever
/// it changes, without the prompts, and a frame that leaves it alone tells
/// nobody.
#[test]
fn a_changed_schedule_is_published_as_its_outline() {
    struct Frames(VecDeque<Vec<Event>>);
    impl Adapter for Frames {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true)],
                ..Default::default()
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step {
                events: self.0.pop_front().ok_or("frames exhausted")?,
                ..Default::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let scheduled = crate::chat::Schedule {
        jobs: vec![crate::chat::ScheduledJob {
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
    };
    let status = |busy| Event::Status {
        busy,
        detail: String::new(),
    };
    let adapter = Frames(VecDeque::from([
        vec![Event::Schedule(scheduled.clone())],
        vec![status(true)],
        vec![status(false)],
        vec![Event::Schedule(Default::default())],
    ]));
    let directory = tempfile::tempdir().unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: vec![],
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let mut adapter: Box<dyn Adapter> = Box::new(adapter);
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let updates = Arc::new(Mutex::new(Vec::new()));
    let observed = updates.clone();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, move |update| {
        if let Update::Schedule {
            generation,
            schedule,
        } = update
        {
            observed.lock().unwrap().push((generation, schedule));
        }
    })
    .unwrap();
    handle.check_update_readiness().unwrap(); // Actor initialization barrier.
    for _ in 0..4 {
        handle.command(Command::Compact).unwrap();
    }
    let updates = updates.lock().unwrap().clone();
    assert_eq!(
        updates
            .iter()
            .map(|(_, schedule)| schedule)
            .collect::<Vec<_>>(),
        [&scheduled.outline(), &Default::default()],
        "one edge each time it changes, and none for unrelated frames"
    );
    assert_eq!(updates[0].1.jobs[0].prompt, "");
    assert!(updates[0].0 < updates[1].0);
    assert!(handle.snapshot(None).unwrap().generation >= updates[1].0);
    handle.close().unwrap();
}

#[test]
fn parent_prompt_availability_tracks_whole_steps_independently_of_children() {
    struct Frames(VecDeque<Vec<Event>>);
    impl Adapter for Frames {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::Ready(true),
                    Event::Status {
                        busy: true,
                        detail: String::new(),
                    },
                    Event::Subagent {
                        id: "child".into(),
                        kind: String::new(),
                        description: String::new(),
                        status: Some(ToolStatus::Running),
                        background: Some(true),
                        model: None,
                        waiting: None,
                        detail: None,
                    },
                ],
                ..Default::default()
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step {
                events: self.0.pop_front().ok_or("frames exhausted")?,
                ..Default::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let status = |busy| Event::Status {
        busy,
        detail: String::new(),
    };
    let request = || {
        Event::Request(super::super::Request {
            kind: super::super::RequestKind::Approval,
            id: "approval".into(),
            title: String::new(),
            description: String::new(),
            fields: vec![],
            actions: vec![],
            subject: None,
        })
    };
    let child = || Event::Subagent {
        id: "child".into(),
        kind: String::new(),
        description: "Still working".into(),
        status: Some(ToolStatus::Running),
        background: Some(true),
        model: None,
        waiting: None,
        detail: None,
    };
    let mut adapter = Frames(VecDeque::from([
        vec![child()],
        vec![status(false), request()], // End-of-step request defeats transient eligibility.
        vec![child()],
        vec![Event::RequestResolved {
            id: "approval".into(),
        }],
        vec![child()],
        vec![status(true)],
        vec![status(false)],
        vec![Event::Waiting(true)],
        vec![Event::Waiting(false)],
        vec![Event::Ready(false)],
        vec![Event::Ready(true)],
    ]));
    let directory = tempfile::tempdir().unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: vec![],
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let updates = Arc::new(Mutex::new(Vec::new()));
    let observed = updates.clone();
    let handle = LocalHandle::start(
        spec,
        Box::new(adapter),
        initial,
        store,
        None,
        move |update| {
            observed.lock().unwrap().push(update);
        },
    )
    .unwrap();
    handle.check_update_readiness().unwrap(); // Actor initialization barrier.
    let available = || {
        updates
            .lock()
            .unwrap()
            .iter()
            .filter(|update| matches!(update, Update::PromptAvailable))
            .count()
    };
    assert_eq!(available(), 0);
    for (count, expected_idle) in [
        (0, false),
        (0, false),
        (0, false),
        (1, true),
        (1, true),
        (1, false),
        (2, true),
        (2, false),
        (3, true),
        (3, false),
        (4, true),
    ] {
        handle.command(Command::Compact).unwrap();
        assert_eq!(available(), count);
        assert_eq!(handle.is_idle(), expected_idle);
    }
    assert_eq!(
        handle.activity(),
        ActivityState::Working,
        "child activity remains authoritative"
    );
    assert_eq!(
        updates
            .lock()
            .unwrap()
            .iter()
            .filter(|update| matches!(
                update,
                Update::Activity {
                    state: ActivityState::Idle,
                    ..
                }
            ))
            .count(),
        0
    );
    handle.close().unwrap();
}

#[test]
fn notification_title_matches_resident_session_identity_across_metadata_only_frames() {
    struct Names;
    impl Adapter for Names {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Err("fixture uses actual decoded metadata frames".into())
        }
        fn receive(&mut self, frame: Value) -> Result<Step, String> {
            let index = frame.as_u64().ok_or("expected fixture frame index")?;
            let session = |id: &str, title: Option<&str>| Event::Session {
                id: id.into(),
                title: title.map(str::to_owned),
            };
            let mut events = vec![Event::TurnStarted];
            events.extend(match index {
                0 => vec![session("native-a", Some("Provider A"))],
                1 => vec![session("native-a", None)],
                2 => vec![session("native-b", None)],
                3 => vec![
                    session("native-b", Some("Provider B")),
                    session("native-b", None),
                ],
                4 => vec![Event::ProviderTitleCleared {
                    id: "native-b".into(),
                }],
                5 => vec![
                    session("native-b", Some("Provider B again")),
                    Event::Reset {
                        reason: "Explicit new conversation".into(),
                    },
                    session("native-b", None),
                ],
                _ => return Err("unexpected fixture frame".into()),
            });
            events.extend([
                Event::TurnSettled,
                Event::TurnFinished {
                    key: Some(format!("completed-{index}")),
                    outcome: crate::notifications::Kind::Succeeded,
                },
            ]);
            Ok(Step {
                events,
                ..Default::default()
            })
        }
    }
    // The real Actor/Store callback captures each immutable completion
    // frame before the next command, then retires its actual cat child.
    let (receipts, snapshot) = notification_frames_with_snapshot_for_test(
        Box::new(Names),
        (0..6).map(|index| serde_json::json!(index)).collect(),
        false,
    );
    assert_eq!(receipts.len(), 6);
    assert_eq!(
        receipts
            .iter()
            .map(|(_, content)| content.conversation.as_str())
            .collect::<Vec<_>>(),
        ["Provider A", "Provider A", "", "Provider B", "", ""]
    );
    assert_eq!(snapshot.session_id.as_deref(), Some("native-b"));
    assert_eq!(snapshot.title, None);
}

#[test]
fn notification_local_worker_loss_is_unconfirmed_without_reclassifying_known_provider_failure() {
    struct LostTransport {
        emit_terminal: bool,
    }
    impl Adapter for LostTransport {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                writes: vec![serde_json::json!({"fixture":"receive"})],
                events: vec![Event::Ready(true), Event::TurnStarted],
                ..Default::default()
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Err("fixture uses its actual pipe".into())
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            if std::mem::take(&mut self.emit_terminal) {
                return Ok(Step {
                    writes: vec![serde_json::json!({"fixture":"disconnect-after-proof"})],
                    events: vec![
                        Event::TurnSettled,
                        Event::Error {
                            message: "Provider reported migration failure".into(),
                            fatal: false,
                        },
                        Event::TurnFinished {
                            key: Some("confirmed-failed-turn".into()),
                            outcome: crate::notifications::Kind::Failed,
                        },
                    ],
                    ..Default::default()
                });
            }
            Err("Fixture local transport failed before further terminal proof".into())
        }
    }
    for known_failure in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: None,
            messages: None,
            unset_environment: Default::default(),
            transport: TransportSpec::JsonLines,
            program: "/bin/cat".into(),
            arguments: vec![],
            working_directory: directory.path().into(),
            environment: BTreeMap::new(),
        };
        let mut adapter: Box<dyn Adapter> = Box::new(LostTransport {
            emit_terminal: known_failure,
        });
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let (send, receive) = crossbeam_channel::bounded(8);
        let handle = LocalHandle::start(spec, adapter, initial, store, None, move |update| {
            if let Update::AttentionContext { evidence, content } = update {
                let _ = send.try_send((evidence, content));
            }
        })
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !handle.is_completed() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let finished_before_close = handle.is_completed();
        let failure = handle.failure();
        let closed = handle.close();
        // Original process/worker retirement precedes every assertion.
        closed.unwrap();
        assert!(handle.is_completed());
        assert!(
            finished_before_close,
            "fixture must actually reach its failing receive before close"
        );
        assert!(
            failure
                .as_deref()
                .is_some_and(|error| error.contains("Fixture local transport failed"))
        );
        let notices = receive.try_iter().collect::<Vec<_>>();
        assert_eq!(notices.len(), 1);
        let (evidence, content) = &notices[0];
        if known_failure {
            assert_eq!(evidence.kind, crate::notifications::Kind::Failed);
            assert_eq!(
                content.as_ref().unwrap().preview,
                "Provider reported migration failure"
            );
        } else {
            assert_eq!(evidence.kind, crate::notifications::Kind::Interrupted);
            assert!(
                content
                    .as_ref()
                    .unwrap()
                    .preview
                    .contains("Fixture local transport failed")
            );
        }
    }
}

#[test]
fn verified_provider_exit_keeps_complete_queue_outside_the_snapshot() {
    struct QueueFixture(crate::chat::QueuedMessage);
    impl Adapter for QueueFixture {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::Ready(true),
                    Event::QueueChanged(vec![crate::chat::QueuedMessage::new(
                        self.0.id.clone(),
                        self.0.text.clone(),
                    )]),
                ],
                ..Default::default()
            })
        }

        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step {
                writes: vec![serde_json::json!({"exit": true})],
                ..Default::default()
            })
        }

        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }

        fn recovery_queue(&self) -> Option<Vec<crate::chat::QueuedMessage>> {
            Some(vec![self.0.clone()])
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let exact = crate::chat::QueuedMessage {
        id: "held-input".into(),
        text: "Keep this longer λ follow-up verbatim.\n".repeat(700),
        editable: true,
        delivery: crate::chat::QueueDelivery::NextStep,
        attachments: Vec::new(),
    };
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "IFS= read -r input".into()],
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let mut adapter = QueueFixture(exact.clone());
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(adapter), initial, store, None, |_| {}).unwrap();
    assert!(handle.exited_recovery_queue().is_none());
    handle.command(Command::Interrupt).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !handle.is_completed() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }

    assert!(
        handle.is_completed(),
        "the fixture provider must exit on its own"
    );
    assert_eq!(
        handle.exited_recovery_queue().as_deref(),
        Some(&[exact][..])
    );
    let final_snapshot = handle.snapshot(None).unwrap();
    assert!(final_snapshot.exited);
    assert_eq!(final_snapshot.queued_messages.len(), 1);
    assert!(!final_snapshot.queued_messages[0].editable);
}

/// A settings change the provider closed on is noted in the conversation,
/// without standing in for the error the conversation ended with.
#[test]
fn a_provider_that_closes_on_a_settings_change_leaves_a_note() {
    struct Unkept;
    impl Adapter for Unkept {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::Ready(true),
                    Event::Error {
                        message: "An earlier failure".into(),
                        fatal: false,
                    },
                ],
                ..Default::default()
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step {
                writes: vec![serde_json::json!({"change": true})],
                ..Default::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn unkept_change_at_exit(&self) -> Option<Item> {
            Some(Item {
                id: "unkept".into(),
                role: Role::System,
                content: ItemContent::Delivery {
                    kind: super::super::DeliveryKind::Notice,
                    from: String::new(),
                    sender: String::new(),
                    summary: "The change wasn't kept".into(),
                    body: String::new(),
                },
                at: None,
                started_at: None,
            })
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "IFS= read -r input".into()],
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let mut adapter = Unkept;
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(adapter), initial, store, None, |_| {}).unwrap();
    handle.command(Command::RefreshPermissions).unwrap();
    let deadline = Instant::now() + crate::test_timing::EVENTUALLY;
    while !handle.is_completed() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        handle.is_completed(),
        "the fixture provider must exit on its own"
    );
    let snapshot = handle.snapshot(None).unwrap();
    assert!(snapshot.exited);
    assert_eq!(snapshot.error.as_deref(), Some("An earlier failure"));
    assert_eq!(
        snapshot
            .items
            .iter()
            .filter(|item| item.id == "unkept")
            .count(),
        1
    );
}

#[test]
fn notification_final_provider_proof_survives_a_pending_transcript_flush_failure() {
    struct FinalFrame {
        run: Option<crate::model::RunId>,
    }
    impl Adapter for FinalFrame {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true)],
                ..Default::default()
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Err("use a correlated run".into())
        }
        fn command_for_run(
            &mut self,
            run: crate::model::RunId,
            _: Command,
        ) -> Result<Step, String> {
            self.run = Some(run);
            Ok(Step {
                suppress_current_notification: false,
                thinking_progress: false,
                detached_turn_content: None,
                execution_without_usage: None,
                execution_capture: None,
                prompt_acknowledgement: None,
                prompt_queued: false,
                follow_ups: Vec::new(),
                held_prompt: None,
                branched: None,
                notification_preview: None,
                released_reservation: None,
                compaction: None,
                history_append: None,
                writes: vec![serde_json::json!({"final":true})],
                events: vec![
                    Event::Execution {
                        run,
                        event: crate::agent_execution::ProviderEvent::Started {
                            key: "confirmed-provider-turn".into(),
                        },
                    },
                    Event::TurnStarted,
                ],
            })
        }
        fn receive(&mut self, frame: Value) -> Result<Step, String> {
            assert_eq!(frame, serde_json::json!({"final":true}));
            let run = self.run.take().unwrap();
            Ok(Step {
                suppress_current_notification: false,
                thinking_progress: false,
                detached_turn_content: None,
                execution_without_usage: None,
                execution_capture: None,
                prompt_acknowledgement: None,
                prompt_queued: false,
                follow_ups: Vec::new(),
                held_prompt: None,
                branched: None,
                notification_preview: None,
                released_reservation: None,
                compaction: None,
                history_append: None,
                writes: Vec::new(),
                events: vec![
                    Event::Execution {
                        run,
                        event: crate::agent_execution::ProviderEvent::Scope,
                    },
                    Event::TextDelta {
                        id: "answer".into(),
                        role: Role::Assistant,
                        thinking: false,
                        delta: "Partial response".into(),
                    },
                    // Store flushes the pending delta here and fails. The
                    // remaining typed provider proof must still be processed.
                    Event::TurnSettled,
                    Event::Item(crate::chat::Item {
                        id: "answer".into(),
                        role: Role::Assistant,
                        started_at: None,
                        at: None,
                        content: ItemContent::Text {
                            text: "Exact final response".into(),
                            thinking: false,
                            phase: Phase::Final,
                        },
                    }),
                    Event::Usage(Default::default()),
                    Event::TurnFinished {
                        key: Some("confirmed-provider-turn".into()),
                        outcome: crate::notifications::Kind::Succeeded,
                    },
                    Event::Execution {
                        run,
                        event: crate::agent_execution::ProviderEvent::Settled,
                    },
                    Event::Execution {
                        run,
                        event: crate::agent_execution::ProviderEvent::Finished {
                            outcome: crate::notifications::Kind::Succeeded,
                        },
                    },
                ],
            })
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let mut adapter: Box<dyn Adapter> = Box::new(FinalFrame { run: None });
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let (updates, receiver) = crossbeam_channel::unbounded();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, move |update| {
        let _ = updates.send(update);
    })
    .unwrap();
    let ready_deadline = Instant::now() + Duration::from_secs(2);
    while !handle.0.state.lock().unwrap().ready && Instant::now() < ready_deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let ready = handle.0.state.lock().unwrap().ready;
    if !ready {
        let closed = handle.close();
        assert!(
            ready,
            "actual actor initialization must complete; close: {closed:?}"
        );
    }
    handle.0.store.lock().unwrap().read_only_for_test().unwrap();
    let run = crate::model::RunId::new();
    handle
        .command_for_run(
            run,
            Command::Prompt {
                text: "One accepted prompt".into(),
                attachments: Vec::new(),
                mode: crate::chat::PromptMode::Send,
            },
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !handle.is_completed() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let completed = handle.is_completed();
    let closed = handle.close();
    assert!(
        completed,
        "the real actor must settle after reporting its cache failure"
    );
    closed.unwrap();
    let updates = receiver.try_iter().collect::<Vec<_>>();
    let finished = updates
        .iter()
        .filter_map(|update| match update {
            Update::Execution {
                run: actual,
                update: crate::agent_execution::Update::Finished { state, result },
            } if *actual == run => Some((state, result)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        finished.len(),
        1,
        "the cache failure cannot synthesize a second terminal outcome: {updates:?}"
    );
    assert_eq!(*finished[0].0, crate::agent_execution::State::Succeeded);
    assert_eq!(finished[0].1.text, "Exact final response");
    let evidence = updates
        .iter()
        .filter_map(|update| match update {
            Update::AttentionContext { evidence, content } => Some((evidence, content)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        evidence.len(),
        1,
        "known success must not be replaced by a cache-error failure alert"
    );
    assert_eq!(evidence[0].0.kind, crate::notifications::Kind::Succeeded);
    assert_eq!(
        evidence[0].1.as_ref().unwrap().preview,
        "Exact final response"
    );
    assert!(
        handle.failure().is_some(),
        "the transcript I/O failure remains visible independently of provider success"
    );
}

#[test]
fn resident_title_admission_refuses_without_waiting_for_the_state_owner() {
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
    let directory = tempfile::tempdir().unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        transport: TransportSpec::History,
        program: "unused-history-reader".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let mut initial = Step::default();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(Idle), initial, store, None, |_| {}).unwrap();
    let state = handle.0.state.lock().unwrap();
    let probe = handle.clone();
    let (sender, receiver) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || sender.send(probe.conversation_title()).unwrap());
    let outcome = receiver.recv_timeout(Duration::from_millis(250));
    // Release before joining/asserting: the old blocking implementation
    // fails the test without stranding its thread or the runtime worker.
    drop(state);
    worker.join().unwrap();
    handle.close().unwrap();
    assert_eq!(outcome.unwrap(), Err(TitleUnavailable::Busy));
}

/// The conversation's usage carries where the provider compacts, which the
/// context meter measures against, as each reading states it. A reset keeps
/// it, since it is the session's setting rather than the conversation's.
#[test]
fn usage_keeps_the_compaction_point_each_reading_states() {
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    let reading = |context_tokens, compact_limit| {
        Event::Usage(crate::chat::Usage {
            context_tokens,
            context_limit: 1_000_000,
            compact_limit,
            ..Default::default()
        })
    };
    apply_event(&mut state, &mut indices, reading(230_000, Some(267_000)));
    assert_eq!(state.usage.compact_limit, Some(267_000));
    assert_eq!(state.usage.context_budget(), 267_000);
    // A reading without input or output counts keeps the earlier counts but
    // states the compaction point afresh.
    apply_event(&mut state, &mut indices, reading(0, Some(300_000)));
    assert_eq!(state.usage.context_tokens, 230_000);
    assert_eq!(state.usage.compact_limit, Some(300_000));
    apply_event(
        &mut state,
        &mut indices,
        Event::Reset {
            reason: "cleared".into(),
        },
    );
    assert_eq!(state.usage.context_tokens, 0);
    assert_eq!(state.usage.compact_limit, Some(300_000));
    // Auto-compaction turned off: the whole window is the budget again.
    apply_event(&mut state, &mut indices, reading(20_000, None));
    assert_eq!(state.usage.compact_limit, None);
    assert_eq!(state.usage.context_budget(), 1_000_000);

    apply_event(&mut state, &mut indices, reading(20_000, Some(267_000)));
    apply_event(&mut state, &mut indices, Event::ContextBudgetInvalidated);
    assert_eq!(state.usage.context_tokens, 20_000);
    assert_eq!(state.usage.context_budget(), 0);
    assert_eq!(state.usage.compact_limit, None);
}

/// A request to send what is queued now is the provider's to report, and
/// lasts no longer than the provider or the conversation it was made in.
#[test]
fn send_now_follows_the_provider_and_ends_with_it() {
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    apply_event(
        &mut state,
        &mut indices,
        Event::SendNow(Some(crate::chat::SendNow::Delivering)),
    );
    assert_eq!(state.send_now, Some(crate::chat::SendNow::Delivering));
    apply_event(&mut state, &mut indices, Event::SendNow(None));
    assert_eq!(state.send_now, None);
    apply_event(
        &mut state,
        &mut indices,
        Event::SendNow(Some(crate::chat::SendNow::Requested)),
    );
    apply_event(
        &mut state,
        &mut indices,
        Event::Reset {
            reason: "reset".into(),
        },
    );
    assert_eq!(state.send_now, None);
    apply_event(
        &mut state,
        &mut indices,
        Event::SendNow(Some(crate::chat::SendNow::Requested)),
    );
    apply_event(&mut state, &mut indices, Event::Exited { code: None });
    assert_eq!(state.send_now, None);
}

#[test]
fn identity_only_frames_preserve_a_name_until_actual_session_change_or_reset() {
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    apply_event(
        &mut state,
        &mut indices,
        Event::Session {
            id: "a".into(),
            title: Some("Bundle review".into()),
        },
    );
    apply_event(
        &mut state,
        &mut indices,
        Event::Session {
            id: "a".into(),
            title: None,
        },
    );
    assert_eq!(state.title.as_deref(), Some("Bundle review"));
    apply_event(
        &mut state,
        &mut indices,
        Event::Session {
            id: "b".into(),
            title: None,
        },
    );
    assert!(state.title.is_none());
    apply_event(
        &mut state,
        &mut indices,
        Event::Session {
            id: "b".into(),
            title: Some("New task".into()),
        },
    );
    apply_event(
        &mut state,
        &mut indices,
        Event::Reset {
            reason: "Reset".into(),
        },
    );
    assert!(state.title.is_none());
}

#[test]
fn prompt_suggestion_metadata_cannot_survive_a_turn_session_or_process_boundary() {
    let mut state = Snapshot {
        session_id: Some("session".into()),
        ready: true,
        ..Default::default()
    };
    let mut indices = BTreeMap::new();
    let suggestion = || Event::PromptSuggestion {
        session_id: "session".into(),
        source: "turn-one".into(),
        text: "Run tests".into(),
    };
    apply_event(&mut state, &mut indices, suggestion());
    assert_eq!(state.prompt_suggestion.as_ref().unwrap().turn_generation, 0);
    assert!(state.items.is_empty());
    apply_event(&mut state, &mut indices, Event::TurnStarted);
    assert!(state.prompt_suggestion.is_none());
    apply_event(
        &mut state,
        &mut indices,
        Event::Status {
            busy: true,
            detail: "working".into(),
        },
    );
    apply_event(&mut state, &mut indices, suggestion());
    assert!(state.prompt_suggestion.is_none());
    apply_event(
        &mut state,
        &mut indices,
        Event::Status {
            busy: false,
            detail: "idle".into(),
        },
    );
    apply_event(&mut state, &mut indices, suggestion());
    apply_event(
        &mut state,
        &mut indices,
        Event::Session {
            id: "different".into(),
            title: None,
        },
    );
    assert!(state.prompt_suggestion.is_none());
    apply_event(&mut state, &mut indices, suggestion());
    assert!(state.prompt_suggestion.is_none());
    state.session_id = Some("session".into());
    apply_event(&mut state, &mut indices, suggestion());
    apply_event(&mut state, &mut indices, Event::Exited { code: None });
    assert!(state.prompt_suggestion.is_none());
    apply_event(&mut state, &mut indices, suggestion());
    assert!(state.prompt_suggestion.is_none());
}

#[test]
fn each_check_that_finds_stopped_commands_gives_a_new_notice() {
    use crate::daemon::process_scope::{CommandStop, Killer};
    let oomd = |processes| CommandStop {
        killer: Killer::Oomd,
        processes,
    };
    let first = command_stop_report(&[oomd(Some(3))], 0);
    assert_eq!(
        first,
        format!(
            "{} systemd-oomd ended it (3 processes); the agent carried on.",
            super::super::failure::COMMAND_OUT_OF_MEMORY
        )
    );
    // The agent retries the command and it is stopped the same way.
    let again = command_stop_report(&[oomd(Some(3))], 1);
    assert_ne!(again, first, "the card for a repeat must be a new one");
    assert!(again.ends_with("since the agent started: 2."), "{again}");

    let both = command_stop_report(
        &[
            oomd(Some(1)),
            CommandStop {
                killer: Killer::Kernel,
                processes: None,
            },
        ],
        0,
    );
    assert!(
        both.contains(
            "systemd-oomd and the kernel's out-of-memory killer ended 2 commands; the agent"
        ),
        "{both}"
    );
    for report in [first, again, both] {
        assert!(super::super::failure::is_notice(&report), "{report}");
    }
}

/// A stopped command is a moment of the conversation: its notice stays
/// after the work under way when it happened, whatever comes later or is
/// read again from the provider's history, and the conversation's state
/// reports no error.
#[test]
fn a_stopped_command_is_a_notice_at_its_place_not_the_conversations_error() {
    use crate::daemon::process_scope::{CommandStop, Killer};
    let text = |id: &str, role, body: &str| Item {
        id: id.into(),
        role,
        content: ItemContent::Text {
            text: body.into(),
            thinking: false,
            phase: Phase::Final,
        },
        at: None,
        started_at: None,
    };
    let command = |status| Item {
        id: "build".into(),
        role: Role::Assistant,
        content: ItemContent::Tool {
            name: "Bash".into(),
            input: "cargo build".into(),
            output: String::new(),
            status,
        },
        at: None,
        started_at: None,
    };
    let prompt = text("prompt", Role::User, "Build it");
    let mut store = Store::new().unwrap();
    store.apply(Event::Item(prompt.clone())).unwrap();
    store
        .apply(Event::Item(command(ToolStatus::Running)))
        .unwrap();

    let stop = CommandStop {
        killer: Killer::Oomd,
        processes: Some(3),
    };
    let report = command_stop_report(std::slice::from_ref(&stop), 0);
    let notice = command_stop_notice(report.clone());
    let again = command_stop_notice(command_stop_report(&[stop], 1));
    assert_ne!(notice.id, again.id, "a repeat is a notice of its own");
    assert!(notice.at.is_some());
    let published = store.apply(Event::Item(notice.clone())).unwrap();

    // The agent carries on: its command fails, it answers, and the
    // provider's history is read again without the runtime's notice.
    store
        .apply(Event::Item(command(ToolStatus::Failed)))
        .unwrap();
    let answer = text("answer", Role::Assistant, "Built it on the second try.");
    store.apply(Event::Item(answer.clone())).unwrap();
    store
        .apply(Event::LatestHistory {
            items: vec![prompt, command(ToolStatus::Failed), answer],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    let window = store.window().unwrap();
    let ids: Vec<_> = window.items.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["prompt", "build", notice.id.as_str(), "answer"]);
    assert_eq!(
        super::super::failure::command_stop_text(&window.items[2]),
        Some(report.as_str())
    );

    // What the actor forwards from recording it is the item alone, which
    // leaves the conversation's state without an error.
    assert!(
        published
            .iter()
            .all(|event| matches!(event, Event::Item(item) if item.id == notice.id)),
        "{published:?}"
    );
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    for event in published {
        apply_event(&mut state, &mut indices, event);
    }
    assert_eq!(state.error, None, "the conversation did not fail");
}

#[test]
fn steps_left_running_by_an_ended_provider_read_as_stopped() {
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    let tool = |id: &str, status| Item {
        started_at: None,
        id: id.into(),
        role: crate::chat::Role::Assistant,
        content: ItemContent::Tool {
            name: "Bash".into(),
            input: "sleep 6001".into(),
            output: String::new(),
            status,
        },
        at: None,
    };
    apply_event(
        &mut state,
        &mut indices,
        Event::Item(tool("running", ToolStatus::Running)),
    );
    apply_event(
        &mut state,
        &mut indices,
        Event::Item(tool("done", ToolStatus::Succeeded)),
    );
    apply_event(
        &mut state,
        &mut indices,
        Event::Item(tool("waiting", ToolStatus::Waiting)),
    );
    let finished = Arc::clone(&state.items[1]);
    let agent = subagent(&mut state, "scout");
    agent.waiting = true;
    agent
        .items
        .push(Arc::new(tool("child", ToolStatus::Running)));
    subagent(&mut state, "builder").status = ToolStatus::Failed;
    stop_snapshot_subagents(&mut state);
    stop_snapshot_steps(&mut state);
    apply_event(&mut state, &mut indices, Event::Exited { code: None });
    let statuses: Vec<_> = state
        .items
        .iter()
        .map(|item| item.content.status())
        .collect();
    assert_eq!(
        statuses,
        [
            Some(ToolStatus::Stopped),
            Some(ToolStatus::Succeeded),
            Some(ToolStatus::Stopped)
        ]
    );
    assert!(
        Arc::ptr_eq(&finished, &state.items[1]),
        "settled items are not copied"
    );
    let scout = &state.subagents[0];
    assert_eq!(scout.status, ToolStatus::Stopped);
    assert!(!scout.waiting);
    assert_eq!(scout.items[0].content.status(), Some(ToolStatus::Stopped));
    assert_eq!(state.subagents[1].status, ToolStatus::Failed);
}

#[test]
fn read_only_history_reason_survives_exit_and_snapshot_serialization() {
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    let missing = crate::chat::ReadOnlyReason::FolderMissing("/work/shed".into());
    let reason = String::from(missing.clone());
    apply_event(
        &mut state,
        &mut indices,
        Event::ReadOnlyHistory {
            reason: missing.clone(),
        },
    );
    apply_event(&mut state, &mut indices, Event::Exited { code: None });
    assert_eq!(state.read_only_reason, Some(reason));
    let mut wire = serde_json::to_value(&state).unwrap();
    let restored: Snapshot = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(
        restored
            .read_only_reason
            .map(crate::chat::ReadOnlyReason::from),
        Some(missing)
    );
    wire.as_object_mut().unwrap().remove("read_only_reason");
    let legacy: Snapshot = serde_json::from_value(wire).unwrap();
    assert!(legacy.read_only_reason.is_none());
    apply_event(
        &mut state,
        &mut indices,
        Event::Reset {
            reason: "New conversation".into(),
        },
    );
    assert!(state.read_only_reason.is_none());
}

#[test]
fn incomplete_stdio_frames_only_scan_the_new_suffix() {
    let mut bytes = Vec::new();
    let mut scanned = 0;
    for _ in 0..1024 {
        let before = bytes.len();
        bytes.extend_from_slice(&[b'x'; 8192]);
        assert_eq!(scanned, before);
        assert_eq!(super::next_newline(&bytes, &mut scanned), None);
        assert_eq!(scanned, bytes.len());
    }
    bytes.extend_from_slice(b"\n{}\n");
    assert_eq!(
        super::next_newline(&bytes, &mut scanned),
        Some(8 * 1024 * 1024)
    );
    bytes.drain(..=scanned);
    scanned = 0;
    assert_eq!(super::next_newline(&bytes, &mut scanned), Some(2));
}

#[test]
fn update_readiness_fences_a_prompt_whose_caller_stopped_waiting() {
    struct GatedPrompt {
        entered: crossbeam_channel::Sender<()>,
        release: crossbeam_channel::Receiver<()>,
    }
    impl Adapter for GatedPrompt {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            match command {
                Command::Compact => Ok(Step {
                    events: vec![Event::Ready(true)],
                    ..Step::default()
                }),
                Command::Prompt { .. } => {
                    self.entered.send(()).map_err(|error| error.to_string())?;
                    self.release
                        .recv_timeout(Duration::from_secs(5))
                        .map_err(|error| error.to_string())?;
                    Ok(Step::default())
                }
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
    let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded(1);
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step::default();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(
        spec,
        Box::new(GatedPrompt {
            entered: entered_tx,
            release: release_rx,
        }),
        initial,
        store,
        None,
        |_| {},
    )
    .unwrap();
    assert_eq!(
        handle.check_update_readiness().unwrap(),
        UpdateReadiness::Unready,
        "initialization is not idle"
    );
    handle.command(Command::Compact).unwrap();
    assert_eq!(
        handle.check_update_readiness().unwrap(),
        UpdateReadiness::Idle
    );
    assert!(
        !handle.0.stop.load(Ordering::Acquire),
        "readiness must not close the actor"
    );

    // The request was accepted into the actor queue, but its caller has
    // stopped waiting for acknowledgment. Its snapshot is still idle.
    let (reply, timed_out) = crossbeam_channel::bounded(1);
    drop(timed_out);
    handle
        .0
        .commands
        .send(CommandRequest::Actor(
            ActorCommand::Provider {
                run: None,
                decline_only: false,
                by_agent: false,
                command: Command::Prompt {
                    text: "accepted work".into(),
                    attachments: Vec::new(),
                    mode: super::super::PromptMode::Send,
                },
            },
            CommandReply::plain(reply),
        ))
        .unwrap();
    handle.wake();
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(!handle.snapshot(None).unwrap().busy);
    let (reply, acknowledgment) = crossbeam_channel::bounded(1);
    let (result, readiness) = crossbeam_channel::bounded(1);
    handle
        .0
        .commands
        .send(CommandRequest::Actor(
            ActorCommand::CheckUpdateReadiness(result),
            CommandReply::plain(reply),
        ))
        .unwrap();
    handle.wake();
    assert!(matches!(
        readiness.try_recv(),
        Err(crossbeam_channel::TryRecvError::Empty)
    ));
    release_tx.send(()).unwrap();
    assert_eq!(
        readiness.recv_timeout(Duration::from_secs(5)).unwrap(),
        UpdateReadiness::Busy
    );
    acknowledgment
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    assert!(handle.snapshot(None).unwrap().busy);
    handle.close().unwrap();
}

#[test]
fn startup_cleanup_joins_the_exact_actor_before_releasing_ownership() {
    use super::super::protocol::{ExecutionContext, LaunchOutcome};
    let directory = tempfile::tempdir().unwrap();
    let context = Arc::new(ExecutionContext::default());
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: Some(context.clone()),
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step::default();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(Echo), initial, store, None, |_| {}).unwrap();
    assert_eq!(context.outcome(), LaunchOutcome::Uncertain);
    assert_eq!(
        context.reconcile_cleanup().unwrap(),
        LaunchOutcome::TeardownProved
    );
    assert!(handle.is_completed());
    assert_eq!(
        context.reconcile_cleanup().unwrap(),
        LaunchOutcome::TeardownProved
    );
    assert!(
        handle.command(Command::Refresh).is_ok(),
        "retired transcript remains readable"
    );
}

#[test]
fn completion_time_waits_for_provider_settlement_and_background_work() {
    let mut attention = TurnAttention::default();
    let mut state = Snapshot::default();
    attention.apply(&Event::TurnFinished {
        key: None,
        outcome: crate::notifications::Kind::Succeeded,
    });
    assert!(
        !attention.finish(&mut state, Some(10)),
        "imported history has no observed start"
    );
    attention.apply(&Event::TurnStarted);
    state.busy = true;
    attention.apply(&Event::TurnSettled);
    assert!(!attention.finish(&mut state, Some(20)));
    state.busy = false;
    state.subagents.push(crate::chat::Subagent {
        model: None,
        waiting: false,
        detail: String::new(),
        id: "child".into(),
        kind: "test".into(),
        description: "Background work".into(),
        status: crate::chat::ToolStatus::Running,
        background: true,
        items: Vec::new(),
    });
    assert!(!attention.finish(&mut state, Some(30)));
    state.subagents[0].status = crate::chat::ToolStatus::Waiting;
    assert!(
        !attention.finish(&mut state, Some(35)),
        "a subagent waiting on its own background work has not finished"
    );
    state.subagents[0].status = crate::chat::ToolStatus::Succeeded;
    state.waiting = true;
    assert!(
        !attention.finish(&mut state, Some(40)),
        "attention still required"
    );
    state.waiting = false;
    assert!(attention.finish(&mut state, Some(50)));
    assert_eq!(state.finished_at, Some(50));
    assert!(
        !attention.finish(&mut state, Some(60)),
        "heartbeat cannot move completion"
    );
    attention.apply(&Event::TurnFinished {
        key: Some("delayed-outcome".into()),
        outcome: crate::notifications::Kind::Cancelled,
    });
    assert!(!attention.finish(&mut state, Some(70)));
    assert_eq!(state.finished_at, Some(50));
    state.subagents[0].status = crate::chat::ToolStatus::Running;
    assert!(attention.finish(&mut state, Some(75)));
    assert_eq!(state.finished_at, None);
    state.subagents[0].status = crate::chat::ToolStatus::Succeeded;
    assert!(attention.finish(&mut state, Some(76)));
    assert_eq!(state.finished_at, Some(76));
    attention.apply(&Event::TurnStarted);
    apply_event(&mut state, &mut BTreeMap::new(), Event::TurnStarted);
    assert_eq!(state.finished_at, None);
    assert!(!attention.finish(&mut state, Some(80)));
    attention.apply(&Event::Reset {
        reason: "reset".into(),
    });
    apply_event(
        &mut state,
        &mut BTreeMap::new(),
        Event::Reset {
            reason: "reset".into(),
        },
    );
    assert!(!attention.finish(&mut state, Some(90)));
}

#[test]
fn late_outcome_does_not_settle_a_new_turn_with_continuous_activity() {
    use super::*;
    let mut attention = TurnAttention::default();
    let old = attention.key.clone();
    attention.apply(&Event::TurnSettled);
    assert!(
        attention.settled,
        "idle transport loss must not duplicate an outcome"
    );
    // Aggregate activity may remain Working because background tasks run
    // across the result and the next accepted user prompt.
    attention.apply(&Event::TurnStarted);
    let current = attention.key.clone();
    assert_ne!(current, old);
    assert!(!attention.settled);
    let delayed = attention
        .apply(&Event::TurnFinished {
            key: Some(old.clone()),
            outcome: crate::notifications::Kind::Cancelled,
        })
        .unwrap();
    assert_eq!(delayed.key, old);
    assert_eq!(attention.key, current);
    assert!(
        !attention.settled,
        "current transport failure still needs an outcome"
    );
    assert!(!attention.finish(&mut Snapshot::default(), Some(100)));
}

use super::super::Role;
use super::*;

#[test]
fn a_child_output_delta_without_an_item_does_not_create_work() {
    let mut state = Snapshot::default();
    project_events_for_test(
        &mut state,
        vec![Event::SubagentOutputDelta {
            id: "missing-child".into(),
            item_id: "command".into(),
            offset: 0,
            delta: "late output".into(),
        }],
    );
    assert!(state.subagents.is_empty());
    assert!(!state.holds_work());
}

/// A step of the subagent "child" that is still running.
fn child_step(id: &str, output: &str) -> Event {
    Event::SubagentItem {
        id: "child".into(),
        item: Item {
            content: ItemContent::Tool {
                name: "exec".into(),
                input: "build".into(),
                output: output.into(),
                status: ToolStatus::Running,
            },
            ..text(id, "")
        },
    }
}

/// Steps a subagent runs at once each settle in their own row, in any order.
#[test]
fn a_long_step_that_ends_among_others_keeps_every_row_of_the_subagent() {
    let mut state = Snapshot::default();
    project_events_for_test(
        &mut state,
        vec![
            child_step("first", ""),
            child_step("second", ""),
            child_step("third", ""),
            Event::ToolSettlement {
                parent: Some("child".into()),
                id: "second".into(),
                status: ToolStatus::Succeeded,
                exit_code: None,
                detail: Some(super::super::ToolSettlementDetail::Output(
                    "a line of the build\n".repeat(5 * 1024),
                )),
            },
        ],
    );
    let items = &state.subagents[0].items;
    let ids = items.iter().map(|item| item.id.as_str());
    assert_eq!(ids.collect::<Vec<_>>(), ["first", "second", "third"]);
    assert!(matches!(
        &items[1].content,
        ItemContent::Tool { output, status: ToolStatus::Succeeded, .. }
            if super::super::is_excerpt(output)
    ));
}

/// Prints `lines` of about a kilobyte in the running step "long".
fn long_step_prints(state: &mut Snapshot, lines: std::ops::Range<usize>) {
    let line = |line: usize| format!("{line:03} {}\n", "of the build ".repeat(80));
    let length = line(0).len();
    let deltas = lines.map(|at| Event::SubagentOutputDelta {
        id: "child".into(),
        item_id: "long".into(),
        offset: at * length,
        delta: line(at),
    });
    project_events_for_test(state, deltas.collect());
}

fn child_rows(state: &Snapshot) -> Vec<&str> {
    let items = &state.subagents[0].items;
    items.iter().map(|item| item.id.as_str()).collect()
}

fn child_settles(id: &str, output: String) -> Event {
    Event::ToolSettlement {
        parent: Some("child".into()),
        id: id.into(),
        status: ToolStatus::Succeeded,
        exit_code: None,
        detail: Some(super::super::ToolSettlementDetail::Output(output)),
    }
}

#[test]
fn a_running_step_that_grows_too_long_pushes_out_no_row_beside_it() {
    let mut state = Snapshot::default();
    project_events_for_test(
        &mut state,
        vec![
            child_step("before", ""),
            child_settles("before", "done\n".repeat(200)),
            child_step("long", ""),
            child_step("after", &"starting\n".repeat(200)),
        ],
    );
    long_step_prints(&mut state, 0..200);
    assert_eq!(child_rows(&state), ["before", "long", "after"]);
    assert!(matches!(
        &state.subagents[0].items[1].content,
        ItemContent::Tool { output, .. }
            if super::super::is_excerpt(output)
                && output.rfind("\n199 of the build").is_some_and(|at| at + 2048 > output.len())
    ));
}

/// Two long rows are too much even cut.
#[test]
fn a_finished_step_makes_way_for_one_that_still_runs() {
    let mut state = Snapshot::default();
    project_events_for_test(
        &mut state,
        vec![
            child_step("long", ""),
            child_step("finished", ""),
            child_step("after", ""),
        ],
    );
    long_step_prints(&mut state, 0..100);
    let output = "a line of the build\n".repeat(5 * 1024);
    project_events_for_test(&mut state, vec![child_settles("finished", output)]);
    assert_eq!(child_rows(&state), ["long", "after"]);
    // Nothing that ran before it is left to make way.
    long_step_prints(&mut state, 100..200);
    assert_eq!(child_rows(&state), ["long", "after"]);
}

/// Alone they are too much, so each shows less of its middle.
#[test]
fn long_rows_a_subagent_still_needs_make_room_for_each_other() {
    let output = "a line of the build\n".repeat(5 * 1024);
    for second in [
        // The newest, though it has ended.
        vec![
            child_step("second", ""),
            child_settles("second", output.clone()),
        ],
        // It still runs.
        vec![child_step("second", &output)],
        // An answer, which has no status.
        vec![Event::SubagentItem {
            id: "child".into(),
            item: text("second", &output),
        }],
    ] {
        let mut state = Snapshot::default();
        project_events_for_test(&mut state, vec![child_step("long", "")]);
        long_step_prints(&mut state, 0..100);
        project_events_for_test(&mut state, second);
        assert_eq!(child_rows(&state), ["long", "second"]);
        long_step_prints(&mut state, 100..200);
        assert_eq!(child_rows(&state), ["long", "second"]);
        let items = &state.subagents[0].items;
        assert!(
            items
                .iter()
                .map(|item| item.content.byte_len())
                .sum::<usize>()
                <= MAX_SUBAGENT_HISTORY_BYTES
        );
        assert!(matches!(
            &items[0].content,
            ItemContent::Tool { output, status: ToolStatus::Running, .. }
                if super::super::is_excerpt(output) && output.contains("\n199 of the build")
        ));
        let (ItemContent::Tool { output, .. } | ItemContent::Text { text: output, .. }) =
            &items[1].content
        else {
            panic!("{:?}", items[1]);
        };
        assert!(super::super::is_excerpt(output) && output.ends_with("a line of the build\n"));
    }
}

/// The provider counts all of a step's output, of which its row keeps the two
/// ends.
#[test]
fn a_subagents_running_step_goes_on_showing_output_past_what_its_row_keeps() {
    let mut state = Snapshot::default();
    let mut events = vec![child_step("long", "")];
    let mut offset = 0;
    let mut print = |id: &str, offset, delta: String| {
        events.push(Event::SubagentOutputDelta {
            id: "child".into(),
            item_id: id.into(),
            offset,
            delta,
        });
    };
    for line in 0..200 {
        let delta = format!("{line} {}\n", "of the build ".repeat(80));
        let length = delta.len();
        print("long", offset, delta);
        offset += length;
    }
    print("long", offset, "the last line\n".into());
    // What isn't an excerpt has to be followed exactly.
    events.push(child_step("short", "early"));
    events.push(Event::SubagentOutputDelta {
        id: "child".into(),
        item_id: "short".into(),
        offset: 100,
        delta: "later".into(),
    });
    project_events_for_test(&mut state, events);
    let outputs = state.subagents[0]
        .items
        .iter()
        .map(|item| match &item.content {
            ItemContent::Tool { output, .. } => output.as_str(),
            other => panic!("the step's row was replaced: {other:?}"),
        })
        .collect::<Vec<_>>();
    let [long, short] = outputs[..] else {
        panic!("{} rows", outputs.len());
    };
    assert!(long.starts_with("0 of the build"));
    assert!(super::super::is_excerpt(long) && long.len() < offset);
    let end = long.rfind("\n199 of the build").unwrap();
    assert!(end > long.len() - 2 * 1024 && long.ends_with("\nthe last line\n"));
    assert_eq!(short, "early");
}

#[test]
fn unloaded_catalog_rows_do_not_take_followed_history_slots() {
    let mut state = Snapshot::default();
    let mut indices = Default::default();
    for index in 0..32 {
        apply_event(
            &mut state,
            &mut indices,
            Event::Subagent {
                id: format!("child-{index}"),
                kind: String::new(),
                description: String::new(),
                model: None,
                status: Some(ToolStatus::Running),
                waiting: None,
                detail: None,
                background: None,
            },
        );
    }
    apply_event(
        &mut state,
        &mut indices,
        Event::SubagentItem {
            id: "child-0".into(),
            item: text("first", "Followed transcript"),
        },
    );
    apply_event(
        &mut state,
        &mut indices,
        Event::Subagent {
            id: "unloaded".into(),
            kind: String::new(),
            description: String::new(),
            model: None,
            status: Some(ToolStatus::Running),
            waiting: None,
            detail: Some(crate::chat::UNLOADED_CHILD_RUNNING.into()),
            background: None,
        },
    );
    state.subagents[0].status = ToolStatus::Succeeded;
    trim_subagents(&mut state, &mut Retired::default());
    assert_eq!(state.subagents.len(), 33);
    assert_eq!(state.subagents[0].id, "child-0");
    assert_eq!(state.subagents[0].items.len(), 1);
    assert!(state.subagents.last().unwrap().last_seen_running());
}

/// An older subagent of a fleet keeps only the start of its task. A code
/// span that start ends within stays one, rather than opening with a
/// backtick nothing closes (#8816).
#[test]
fn the_start_of_a_trimmed_task_leaves_no_marker_open() {
    let events = (0..40)
        .flat_map(|index| {
            let id = format!("child-{index}");
            [
                Event::Subagent {
                    id: id.clone(),
                    kind: String::new(),
                    description: format!("Run `cargo test {}` now", "--quiet ".repeat(100)),
                    model: None,
                    status: Some(ToolStatus::Succeeded),
                    waiting: None,
                    detail: None,
                    background: None,
                },
                Event::SubagentItem {
                    id,
                    item: text(&format!("step-{index}"), "Checked the diff"),
                },
            ]
        })
        .collect();
    let mut state = Snapshot::default();
    project_events_for_test(&mut state, events);
    let (oldest, newest) = (&state.subagents[0], &state.subagents[39]);
    assert!(oldest.items.is_empty());
    // The 512 bytes kept of it, and the backtick that closes them.
    assert_eq!(oldest.description.len(), 513);
    assert!(oldest.description.starts_with("Run `cargo test --quiet"));
    assert!(oldest.description.ends_with('`'), "{}", oldest.description);
    assert!(newest.description.starts_with("Run `cargo test"));
}

/// A subagent's own conversation says where a step the stream told first
/// belongs.
#[test]
fn a_subagents_history_goes_around_what_was_already_shown() {
    let mut state = Snapshot::default();
    let told = |ids: &[&str]| Event::SubagentHistory {
        id: "child".into(),
        items: ids.iter().map(|id| text(id, id)).collect(),
    };
    project_events_for_test(
        &mut state,
        vec![
            child_step("asked", ""),
            told(&["first", "second", "asked", "last"]),
            told(&["later"]),
        ],
    );
    assert_eq!(
        child_rows(&state),
        ["first", "second", "asked", "last", "later"]
    );
}

/// A fleet's finished subagents stay listed, and counted, though only the
/// newest keep their transcripts. Past that, a provider can still say more
/// of one it trimmed: a late step, its final status, a late merge. Each
/// lists it again as it was, named and finished, rather than as a nameless
/// row that looks at work; only being given work again lists it working.
#[test]
fn a_trimmed_finished_subagent_is_not_listed_working_again_by_a_late_frame() {
    fn listed(id: &str, status: Option<ToolStatus>) -> Event {
        Event::Subagent {
            id: id.into(),
            kind: String::new(),
            description: String::new(),
            model: None,
            status,
            waiting: None,
            detail: None,
            background: None,
        }
    }
    fn started(id: &str) -> Event {
        Event::Subagent {
            id: id.into(),
            kind: "Track Checker".into(),
            description: format!("Check {id}"),
            model: None,
            status: Some(ToolStatus::Running),
            waiting: None,
            detail: None,
            background: None,
        }
    }
    let fleet = |count: usize| {
        let mut events = Vec::new();
        for index in 0..count {
            let id = format!("child-{index}");
            events.push(started(&id));
            events.push(Event::SubagentItem {
                id: id.clone(),
                item: text(&format!("step-{index}"), "Checked the diff"),
            });
            events.push(listed(&id, Some(ToolStatus::Succeeded)));
        }
        events
    };

    // Forty finished: all listed, the newest 32 with their transcripts.
    let mut state = Snapshot::default();
    project_events_for_test(&mut state, fleet(40));
    assert_eq!(state.subagents.len(), 40);
    assert!(state.subagents.iter().all(|agent| !agent.is_live()));
    let transcripts = state
        .subagents
        .iter()
        .filter(|agent| !agent.items.is_empty());
    assert_eq!(transcripts.count(), 32);

    // Past what is kept, the oldest are trimmed.
    let mut state = Snapshot::default();
    let mut events = fleet(300);
    events.extend([
        Event::SubagentItem {
            id: "child-0".into(),
            item: text("late", "A step the stream sent late"),
        },
        Event::SubagentTextDelta {
            id: "child-1".into(),
            item_id: "late".into(),
            role: Role::Assistant,
            thinking: false,
            delta: "late".into(),
        },
        listed("child-2", None),
        listed("child-3", Some(ToolStatus::Ended)),
        listed("provisional", Some(ToolStatus::Running)),
        Event::SubagentMerged {
            from: "provisional".into(),
            into: "child-4".into(),
        },
        // A subagent given more work is listed working again.
        listed("child-5", Some(ToolStatus::Running)),
    ]);
    project_events_for_test(&mut state, events);
    let live = state
        .subagents
        .iter()
        .filter(|agent| agent.is_live())
        .map(|agent| agent.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(live, ["child-5"]);
    assert!(state.subagents.len() <= 257);
    for agent in &state.subagents {
        assert_eq!(agent.kind, "Track Checker", "{} keeps its name", agent.id);
    }
    let child = |id: &str| state.subagents.iter().find(|agent| agent.id == id);
    assert_eq!(
        child("child-0").map(|agent| agent.items.len()),
        Some(1),
        "the late step joins it"
    );
    assert_eq!(
        child("child-3").map(|agent| agent.status),
        Some(ToolStatus::Ended)
    );
    assert_eq!(
        child("child-4").map(|agent| agent.status),
        Some(ToolStatus::Succeeded)
    );
    assert_eq!(
        child("child-5").map(|agent| agent.description.as_str()),
        Some("Check child-5")
    );
}
use serde_json::{Value, json};
use std::os::fd::FromRawFd;

#[test]
fn a_settled_actor_releases_large_json_frame_slack() {
    let mut frame = vec![0_u8; 2 * 1024 * 1024];
    frame.clear();
    assert!(release_idle_frame_buffer(&mut frame));
    assert!(
        frame.capacity() <= IDLE_FRAME_BUFFER_CAPACITY,
        "idle frame buffer retained {} bytes",
        frame.capacity()
    );

    let partial = vec![b'x'; IDLE_FRAME_BUFFER_CAPACITY + 1];
    frame.extend_from_slice(&partial);
    let capacity = frame.capacity();
    assert!(!release_idle_frame_buffer(&mut frame));
    assert_eq!(frame, partial);
    assert_eq!(frame.capacity(), capacity);
}

#[test]
fn actor_reclaims_a_large_frame_when_an_already_ready_turn_blocks() {
    struct LargeFrame {
        received: Arc<Mutex<Vec<Value>>>,
    }
    impl Adapter for LargeFrame {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                // Prompt availability becomes true before the provider echoes
                // the large frame, so only the later indefinite-poll boundary
                // can release its framing allocation.
                events: vec![Event::Ready(true)],
                writes: vec![json!({"result": "x".repeat(2 * 1024 * 1024)})],
                ..Default::default()
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Err("fixture accepts no commands".into())
        }
        fn receive(&mut self, frame: Value) -> Result<Step, String> {
            self.received.lock().unwrap().push(frame);
            Ok(Step {
                // A permission wait cannot become prompt-ready, so it used
                // to miss the prompt-availability reclamation path entirely.
                events: vec![Event::Waiting(true)],
                ..Default::default()
            })
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let received = Arc::new(Mutex::new(Vec::new()));
    let mut adapter = Box::new(LargeFrame {
        received: received.clone(),
    });
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while handle.idle_frame_buffer_capacity() == usize::MAX && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    let capacity = handle.idle_frame_buffer_capacity();
    let frames = received.lock().unwrap().len();
    let closed = handle.close();
    closed.unwrap();
    assert_eq!(frames, 1, "the actor must decode the echoed large frame");
    assert_ne!(
        capacity,
        usize::MAX,
        "the actor must record its release at the indefinite idle poll"
    );
    assert!(
        capacity <= IDLE_FRAME_BUFFER_CAPACITY,
        "the indefinite idle poll retained {capacity} bytes"
    );
}

#[test]
fn actor_preserves_a_partial_frame_following_a_ready_result_in_one_pipe_write() {
    const READY_BYTES: usize = IDLE_FRAME_BUFFER_CAPACITY + 1;
    const PARTIAL_BYTES: usize = IDLE_FRAME_BUFFER_CAPACITY + 1;
    struct SplitFrames {
        received: Arc<Mutex<Vec<Value>>>,
    }
    impl Adapter for SplitFrames {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Err("fixture accepts no commands".into())
        }
        fn receive(&mut self, frame: Value) -> Result<Step, String> {
            let events = if frame.get("result").is_some() {
                vec![Event::Ready(true)]
            } else {
                Vec::new()
            };
            self.received.lock().unwrap().push(frame);
            Ok(Step {
                events,
                ..Default::default()
            })
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        // The first write holds a >64 KiB complete result and an incomplete
        // next frame. The read which completes the result therefore also
        // carries the partial suffix. Handling the result makes the actor
        // prompt-ready, but that suffix must stop reclamation until this
        // second write completes it.
        program: "/bin/sh".into(),
        arguments: vec![
            "-c".into(),
            format!(
                "/usr/bin/python3 -c 'import os, time; os.write(1, b\"{{\\\"result\\\":\\\"\" + b\"x\" * {READY_BYTES} + b\"\\\"}}\\n{{\\\"partial\\\":\\\"\"); time.sleep(1); os.write(1, b\"x\" * {PARTIAL_BYTES} + b\"\\\"}}\\n\")'; exec cat"
            ),
        ],
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let received = Arc::new(Mutex::new(Vec::new()));
    let mut adapter = Box::new(SplitFrames {
        received: received.clone(),
    });
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while received.lock().unwrap().len() != 1 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    let first = received.lock().unwrap().first().cloned();
    assert_eq!(
        first,
        Some(json!({"result": "x".repeat(READY_BYTES)})),
        "the complete first frame must make the actor prompt-ready"
    );
    assert_eq!(
        handle.idle_frame_buffer_capacity(),
        usize::MAX,
        "the partial suffix must prevent reclamation before its second write"
    );
    while received.lock().unwrap().len() != 2 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    let frames = received.lock().unwrap().clone();
    let closed = handle.close();
    closed.unwrap();
    assert_eq!(
        frames,
        vec![
            json!({"result": "x".repeat(READY_BYTES)}),
            json!({"partial": "x".repeat(PARTIAL_BYTES)}),
        ]
    );
}

#[test]
fn refusals_name_a_waiting_subagent_and_how_to_let_it_go() {
    let mut state = Snapshot::default();
    let subagent = |id: &str, description: &str, status| super::super::Subagent {
        id: id.into(),
        kind: description.into(),
        description: description.into(),
        status,
        model: None,
        waiting: false,
        detail: String::new(),
        background: true,
        items: Vec::new(),
    };
    state.subagents = vec![subagent(
        "toolu_dev",
        "Run the dev server",
        ToolStatus::Waiting,
    )];
    assert_eq!(
        idle_close_refusal(UpdateReadiness::Busy, &state),
        "Background subagent \u{201c}Run the dev server\u{201d} is waiting on its own background work, which may not finish on its own. Stop it from the inspector's Agents section to let it close."
    );
    state.subagents.push(subagent(
        "toolu_audit",
        "Audit the parser",
        ToolStatus::Running,
    ));
    let hold = state.work_hold();
    let refused = interrupt_refusal(&hold.subagents());
    assert_eq!(
        refused,
        "Interrupting would also stop 1 running and 1 waiting background subagent. Background subagent \u{201c}Audit the parser\u{201d} is still running, and \u{201c}Run the dev server\u{201d} is waiting on its own background work, which may not finish on its own. Use --including-subagents to permit this, or stop them from the inspector's Agents section in the app first."
    );
    assert!(!refused.contains("toolu_"));
    // A turn still under way is what holds it; its subagents are not
    // offered as the reason.
    state.busy = true;
    assert_eq!(
        idle_close_refusal(UpdateReadiness::Busy, &state),
        "The conversation is busy or waiting for an answer, so it was left open."
    );
    assert!(idle_close_refusal(UpdateReadiness::Unready, &state).contains("in flight"));
}

/// Whoever asked for the close learns from the refusal that nothing closed.
#[test]
fn a_refusal_for_work_under_way_says_the_conversation_was_left_open() {
    let mut state = Snapshot {
        subagents: vec![super::super::Subagent {
            id: "toolu_dev".into(),
            kind: "Run the dev server".into(),
            description: "Run the dev server".into(),
            status: ToolStatus::Waiting,
            model: None,
            waiting: false,
            detail: String::new(),
            background: true,
            items: Vec::new(),
        }],
        ..Default::default()
    };
    let held = idle_close_refusal(UpdateReadiness::Busy, &state);
    state.busy = true;
    let busy = idle_close_refusal(UpdateReadiness::Busy, &state);
    assert_ne!(held, busy);
    assert!(idle_close_left_open(&held), "{held}");
    assert!(idle_close_left_open(&busy), "{busy}");
    assert!(!idle_close_left_open("Chat is closing"));
    assert!(!idle_close_left_open(
        "Provider idle close was not acknowledged: timed out"
    ));
}

#[test]
fn queued_interrupt_rechecks_background_tasks_at_provider_dispatch() {
    struct GatedBackground {
        entered: crossbeam_channel::Sender<()>,
        release: crossbeam_channel::Receiver<()>,
        interrupts: Arc<std::sync::atomic::AtomicUsize>,
        included: crossbeam_channel::Sender<bool>,
        started: bool,
    }
    impl Adapter for GatedBackground {
        fn interrupt_by_owner(
            &mut self,
            _: Option<crate::model::RunId>,
            subagents: bool,
        ) -> Result<Step, String> {
            self.included.send(subagents).unwrap();
            self.command(Command::Interrupt)
        }
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::Ready(true),
                    Event::Capabilities(super::super::Capabilities {
                        interrupt_stops_background: true,
                        ..Default::default()
                    }),
                ],
                ..Default::default()
            })
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            match command {
                Command::Compact if self.started => Ok(Step {
                    events: (8..40)
                        .map(|index| Event::Subagent {
                            model: None,
                            waiting: None,
                            detail: None,
                            id: format!("late-background-{index}"),
                            kind: String::new(),
                            description: String::new(),
                            status: Some(ToolStatus::Succeeded),
                            background: None,
                        })
                        .collect(),
                    ..Default::default()
                }),
                Command::Compact => {
                    self.entered.send(()).unwrap();
                    self.release.recv_timeout(Duration::from_secs(5)).unwrap();
                    self.started = true;
                    Ok(Step {
                        events: (0..40)
                            .map(|index| Event::Subagent {
                                model: None,
                                waiting: None,
                                detail: None,
                                id: format!("late-background-{index}"),
                                kind: "Started after the caller observed idle".into(),
                                description: "Started after the caller observed idle".into(),
                                status: Some(ToolStatus::Running),
                                background: Some(true),
                            })
                            .collect(),
                        ..Default::default()
                    })
                }
                Command::Interrupt => {
                    self.interrupts.fetch_add(1, Ordering::Relaxed);
                    Ok(Step {
                        events: (0..40)
                            .map(|index| Event::Subagent {
                                model: None,
                                waiting: None,
                                detail: None,
                                id: format!("late-background-{index}"),
                                kind: "Explore".into(),
                                description: String::new(),
                                status: Some(ToolStatus::Stopped),
                                background: Some(true),
                            })
                            .collect(),
                        ..Default::default()
                    })
                }
                _ => Ok(Step::default()),
            }
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded(1);
    let interrupts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (included, asked) = crossbeam_channel::unbounded();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut adapter = GatedBackground {
        included,
        entered: entered_tx,
        release: release_rx,
        interrupts: interrupts.clone(),
        started: false,
    };
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(adapter), initial, store, None, |_| {}).unwrap();
    assert_eq!(
        handle.check_update_readiness().unwrap(),
        UpdateReadiness::Idle
    );
    let (reply, compact) = crossbeam_channel::bounded(1);
    handle
        .0
        .commands
        .send(CommandRequest::Actor(
            ActorCommand::Provider {
                run: None,
                decline_only: false,
                by_agent: false,
                command: Command::Compact,
            },
            CommandReply::plain(reply),
        ))
        .unwrap();
    handle.wake();
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        handle.interrupt_subagents().is_empty(),
        "caller snapshot precedes task arrival"
    );
    let (reply, interrupt) = crossbeam_channel::bounded(1);
    handle
        .0
        .commands
        .send(CommandRequest::Actor(
            ActorCommand::Interrupt {
                run: None,
                including_subagents: false,
                by_owner: true,
                by: None,
            },
            CommandReply::plain(reply),
        ))
        .unwrap();
    handle.wake();
    release_tx.send(()).unwrap();
    compact
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    let refused = String::from(
        interrupt
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap_err(),
    );
    assert!(
        refused.starts_with("Interrupting would also stop 40 running background subagents.")
            && refused.contains("\u{201c}Started after the caller observed idle\u{201d}")
            && refused.contains("and 37 more are still running")
            && refused.contains("--including-subagents"),
        "{refused}"
    );
    assert!(
        !refused.contains("late-background"),
        "transport IDs are not names: {refused}"
    );
    assert_eq!(interrupts.load(Ordering::Relaxed), 0);
    assert_eq!(handle.background_subagents().len(), 40);
    assert_eq!(
        handle.check_update_readiness().unwrap(),
        UpdateReadiness::Busy,
        "idle parent with background work must hold a When idle update"
    );
    handle.command(Command::Compact).unwrap();
    assert_eq!(
        handle.background_subagents().len(),
        8,
        "finishing the newest32 must leave the older8 authoritative"
    );
    assert_eq!(
        handle.check_update_readiness().unwrap(),
        UpdateReadiness::Busy
    );
    let Rejection::Refused(refused) = handle.interrupt_owned(None, false, true, None).unwrap_err()
    else {
        panic!("nothing was stopped");
    };
    assert!(
        refused.contains("8 running background subagents")
            && refused.contains("\u{201c}Started after the caller observed idle\u{201d}"),
        "{refused}"
    );
    assert_eq!(interrupts.load(Ordering::Relaxed), 0);
    handle.interrupt_owned(None, true, true, None).unwrap();
    assert_eq!(interrupts.load(Ordering::Relaxed), 1);
    assert!(handle.background_subagents().is_empty());
    handle.interrupt_owned(None, false, true, None).unwrap();
    assert_eq!(
        interrupts.load(Ordering::Relaxed),
        2,
        "completed tasks no longer require consent"
    );
    assert_eq!(
        asked.try_iter().collect::<Vec<_>>(),
        [true, false],
        "the adapter is told whether subagents were asked for"
    );
    handle.close().unwrap();
}

fn text(id: &str, value: &str) -> Item {
    Item {
        id: id.into(),
        role: Role::Assistant,
        content: ItemContent::Text {
            text: value.into(),
            thinking: false,
            phase: Phase::Final,
        },
        started_at: None,
        at: None,
    }
}
/// Stamps are wall-clock readings, so structural comparisons drop them and
/// leave the timing contract to the test that is actually about timing.
fn unstamped(items: &[Arc<Item>]) -> Vec<Item> {
    items
        .iter()
        .map(|item| {
            let mut item = (**item).clone();
            item.at = None;
            item.started_at = None;
            item
        })
        .collect()
}
#[test]
fn child_transcript_is_separate_and_bounded() {
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    apply_event(
        &mut state,
        &mut indices,
        Event::Subagent {
            model: None,
            waiting: None,
            detail: None,
            id: "agent-tool".into(),
            kind: "Explore".into(),
            description: "Inspect".into(),
            status: None,
            background: Some(true),
        },
    );
    apply_event(
        &mut state,
        &mut indices,
        Event::SubagentItem {
            id: "agent-tool".into(),
            item: text("child-one", "Found a path"),
        },
    );
    apply_event(
        &mut state,
        &mut indices,
        Event::SubagentTextDelta {
            id: "agent-tool".into(),
            item_id: "child-one".into(),
            role: Role::Assistant,
            thinking: false,
            delta: " and a test".into(),
        },
    );
    assert!(state.items.is_empty());
    assert_eq!(
        state.subagents[0].items[0].content,
        text("child-one", "Found a path and a test").content
    );
    for index in 0..80 {
        apply_event(
            &mut state,
            &mut indices,
            Event::SubagentItem {
                id: "agent-tool".into(),
                item: text(&format!("child-{index}"), "x"),
            },
        );
    }
    assert_eq!(state.subagents[0].items.len(), 64);
    apply_event(
        &mut state,
        &mut indices,
        Event::Subagent {
            model: None,
            waiting: None,
            detail: None,
            id: "agent-tool".into(),
            kind: String::new(),
            description: String::new(),
            status: Some(ToolStatus::Succeeded),
            background: None,
        },
    );
    assert_eq!(state.subagents[0].status, ToolStatus::Succeeded);
    // An update that does not say leaves what is known in place.
    assert!(state.subagents[0].background);
}
#[test]
fn running_subagent_ownership_outlives_bounded_rich_history() {
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    for index in 0..40 {
        let id = format!("child-{index}");
        apply_event(
            &mut state,
            &mut indices,
            Event::Subagent {
                model: None,
                waiting: None,
                detail: None,
                id: id.clone(),
                kind: "Explore".into(),
                description: "Background".into(),
                status: Some(ToolStatus::Running),
                background: Some(true),
            },
        );
        apply_event(
            &mut state,
            &mut indices,
            Event::SubagentItem {
                id,
                item: text("answer", "Retained child history"),
            },
        );
    }
    assert_eq!(state.subagents.len(), 40);
    assert_eq!(
        state
            .subagents
            .iter()
            .filter(|agent| !agent.items.is_empty())
            .count(),
        32
    );
    assert_eq!(state.subagents[0].id, "child-0");
    assert!(state.subagents[0].items.is_empty());
    // Additional output from an old active child must not grow its rich
    // history again merely because its identity remains live.
    apply_event(
        &mut state,
        &mut indices,
        Event::SubagentItem {
            id: "child-0".into(),
            item: text("new-answer", "More background output"),
        },
    );
    assert!(state.subagents[0].items.is_empty());
    for index in 8..40 {
        apply_event(
            &mut state,
            &mut indices,
            Event::Subagent {
                model: None,
                waiting: None,
                detail: None,
                id: format!("child-{index}"),
                kind: String::new(),
                description: String::new(),
                status: Some(ToolStatus::Succeeded),
                background: None,
            },
        );
    }
    assert!(state.is_working(), "the eight older tasks still own work");
    let running: Vec<_> = state
        .subagents
        .iter()
        .filter(|agent| agent.status == ToolStatus::Running)
        .map(|agent| agent.id.as_str())
        .collect();
    assert_eq!(
        running,
        (0..8)
            .map(|index| format!("child-{index}"))
            .collect::<Vec<_>>()
    );
    let capabilities = super::super::Capabilities {
        interrupt_stops_background: true,
        ..Default::default()
    };
    assert_eq!(
        state
            .subagents
            .iter()
            .filter(|agent| agent.stopped_by_interrupt(&capabilities))
            .count(),
        8
    );
    for index in 0..8 {
        apply_event(
            &mut state,
            &mut indices,
            Event::Subagent {
                model: None,
                waiting: None,
                detail: None,
                id: format!("child-{index}"),
                kind: String::new(),
                description: String::new(),
                status: Some(ToolStatus::Stopped),
                background: None,
            },
        );
    }
    assert!(!state.is_working());
    // Finished rows stay listed, and counted, up to a bound; only the
    // newest keep their transcripts.
    assert!(state.subagents.len() <= 256);
    assert!(
        state
            .subagents
            .iter()
            .filter(|agent| !agent.items.is_empty())
            .count()
            <= 32
    );
}

#[test]
fn turn_generation_retains_boundaries_across_coalesced_publications() {
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    for _ in 0..2 {
        apply_event(&mut state, &mut indices, Event::TurnStarted);
        apply_event(&mut state, &mut indices, Event::TurnSettled);
    }
    apply_event(&mut state, &mut indices, Event::TurnStarted);
    assert_eq!(state.turn_generation, 3);
    assert_eq!(state.generation, 0, "publication generation is independent");
}

#[test]
fn a_stop_is_late_only_once_a_confirmed_turn_ended_and_another_started() {
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    let mut apply = |state: &mut Snapshot, event| {
        apply_event(state, &mut indices, event);
        state.generation += 1;
    };
    let late_before = |state: &Snapshot, seen, next_waiting| {
        state
            .ended_turn
            .is_some_and(|ended| ended.stop_came_late(seen, state.turn_generation, next_waiting))
    };
    let late = |state: &Snapshot, seen| late_before(state, seen, false);
    apply(&mut state, Event::TurnStarted);
    apply(&mut state, Event::TurnStartConfirmed);
    let first = state.generation;
    assert!(!late(&state, first), "the turn still runs");
    assert!(
        !late_before(&state, first, true),
        "whatever waits behind it"
    );
    // An outcome can be an earlier turn's, told late.
    apply(
        &mut state,
        Event::TurnFinished {
            key: None,
            outcome: crate::notifications::Kind::Succeeded,
        },
    );
    assert_eq!(state.ended_turn, None);
    apply(&mut state, Event::TurnSettled);
    assert!(!late(&state, first), "nothing runs that it could stop");
    assert!(
        late_before(&state, first, true),
        "it would withdraw the next"
    );
    let between = state.generation;
    assert!(
        !late_before(&state, between, true),
        "given for the next one"
    );
    apply(&mut state, Event::TurnStarted);
    assert!(late(&state, first));
    assert!(!late(&state, between), "given once the turn had ended");
    assert!(!late(&state, state.generation), "given for this turn");

    // A turn the provider never confirmed may not have been one.
    let second = state.generation;
    apply(&mut state, Event::TurnSettled);
    apply(&mut state, Event::TurnStarted);
    assert!(!late(&state, second));
}

#[test]
fn snapshot_plan_turn_records_the_turn_that_changed_the_plan() {
    use crate::chat::{PlanState, PlanStep};
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    let step = |text: &str, status| PlanStep {
        text: text.into(),
        status,
    };

    assert_eq!(state.plan_turn, None);
    apply_event(&mut state, &mut indices, Event::TurnStarted);
    apply_event(
        &mut state,
        &mut indices,
        Event::Plan {
            steps: vec![step("First", PlanState::Active)],
        },
    );
    assert_eq!(state.turn_generation, 1);
    assert_eq!(state.plan_turn, Some(1));

    // A later turn that re-emits the unchanged plan does not move plan_turn.
    apply_event(&mut state, &mut indices, Event::TurnSettled);
    apply_event(&mut state, &mut indices, Event::TurnStarted);
    apply_event(
        &mut state,
        &mut indices,
        Event::Plan {
            steps: vec![step("First", PlanState::Active)],
        },
    );
    assert_eq!(state.turn_generation, 2);
    assert_eq!(state.plan_turn, Some(1));

    // Changing the plan moves plan_turn to the current turn.
    apply_event(
        &mut state,
        &mut indices,
        Event::Plan {
            steps: vec![step("First", PlanState::Done)],
        },
    );
    assert_eq!(state.plan_turn, Some(2));

    // Clearing the plan or resetting the conversation clears plan_turn.
    apply_event(&mut state, &mut indices, Event::Plan { steps: Vec::new() });
    assert_eq!(state.plan_turn, None);
    apply_event(
        &mut state,
        &mut indices,
        Event::Plan {
            steps: vec![step("Second", PlanState::Pending)],
        },
    );
    assert_eq!(state.plan_turn, Some(2));
    apply_event(
        &mut state,
        &mut indices,
        Event::Reset {
            reason: "reset".into(),
        },
    );
    assert!(state.plan.is_empty());
    assert_eq!(state.plan_turn, None);
}

/// A reader's message that reaches a turn the agent is already working on is
/// a steer; one that begins a turn, whichever side of the turn's start the
/// provider reports it on, is not. Driven as the actor drives it: placed in
/// the turn, then kept by the store, whose rows are what surfaces read.
#[test]
fn a_reader_message_reaching_work_under_way_is_a_steer() {
    struct Transcript {
        turn: TurnWork,
        store: Store,
    }
    impl Transcript {
        fn apply(&mut self, mut event: Event) {
            let store = std::cell::RefCell::new(&mut self.store);
            self.turn.place(
                &mut event,
                |_| false,
                |id| store.borrow().holds(id),
                || store.borrow_mut().worked_since_reader(),
            );
            self.store.apply(event).unwrap();
        }
        fn placed(&mut self) -> Vec<(String, bool)> {
            self.store
                .items_for_test()
                .iter()
                .filter(|item| item.role == Role::User)
                .map(|item| (item.id.clone(), item.steered()))
                .collect()
        }
    }
    let mut transcript = Transcript {
        turn: TurnWork::default(),
        store: Store::new().unwrap(),
    };
    let text = |id: &str, role| {
        Event::Item(Item {
            id: id.into(),
            role,
            content: ItemContent::Text {
                text: id.into(),
                thinking: false,
                phase: Phase::Final,
            },
            started_at: None,
            at: None,
        })
    };
    let streamed = |id: &str| Event::TextDelta {
        id: id.into(),
        role: Role::Assistant,
        thinking: false,
        delta: id.into(),
    };
    // Claude and ACP report the message that begins a turn before the turn.
    transcript.apply(text("prompt", Role::User));
    transcript.apply(Event::TurnStarted);
    // A message sent before the agent says anything has nothing to steer.
    transcript.apply(text("early", Role::User));
    transcript.apply(streamed("narration"));
    transcript.apply(text("steer", Role::User));
    // The provider repeating a message keeps the place it first had, even
    // once the turn it steered has ended.
    transcript.apply(Event::TurnSettled);
    transcript.apply(text("steer", Role::User));
    // What the harness does ahead of a turn's own message, such as adding a
    // hook's context, is not work that message steers.
    transcript.apply(Event::TurnStarted);
    transcript.apply(Event::Item(Item {
        role: Role::Assistant,
        content: ItemContent::Tool {
            name: crate::chat::protocol::HOOK_CONTEXT.into(),
            input: String::new(),
            output: "Mind the style guide.".into(),
            status: ToolStatus::Succeeded,
        },
        ..crate::chat::stopped_notice("hook".into())
    }));
    transcript.apply(text("next", Role::User));
    // A delivery is not the reader's message.
    transcript.apply(Event::Item(Item {
        role: Role::User,
        content: ItemContent::Delivery {
            kind: crate::chat::DeliveryKind::Message,
            from: "agent".into(),
            sender: String::new(),
            summary: String::new(),
            body: "Report".into(),
        },
        ..crate::chat::stopped_notice("delivery".into())
    }));
    transcript.apply(Event::TurnFinished {
        key: None,
        outcome: crate::notifications::Kind::Succeeded,
    });
    // Codex reports the message that begins a turn after the turn.
    transcript.apply(Event::TurnStarted);
    transcript.apply(text("follow-up", Role::User));
    transcript.apply(text("reply", Role::Assistant));
    // The provider at rest has no turn under way, even unsettled.
    transcript.apply(Event::Status {
        busy: false,
        detail: "Ready".into(),
    });
    transcript.apply(text("after", Role::User));

    // A turn found already running has been at work if the agent said or
    // did something after the message that began it.
    transcript.apply(Event::TurnAdopted);
    transcript.apply(text("adopted early", Role::User));
    transcript.apply(text("adopted work", Role::Assistant));
    transcript.apply(Event::TurnSettled);
    transcript.apply(Event::TurnAdopted);
    transcript.apply(text("adopted steer", Role::User));
    // So has one whose only work is prose the store hasn't written yet.
    transcript.apply(Event::TurnSettled);
    transcript.apply(text("began it", Role::User));
    transcript.apply(streamed("adopted prose"));
    transcript.apply(Event::TurnAdopted);
    transcript.apply(text("adopted prose steer", Role::User));
    let expect = |placements: &[(&str, bool)]| -> Vec<(String, bool)> {
        placements
            .iter()
            .map(|&(id, steered)| (id.to_owned(), steered))
            .collect()
    };
    assert_eq!(
        transcript.placed(),
        expect(&[
            ("prompt", false),
            ("early", false),
            ("steer", true),
            ("next", false),
            ("delivery", false),
            ("follow-up", false),
            ("after", false),
            ("adopted early", false),
            ("adopted steer", true),
            ("began it", false),
            ("adopted prose steer", true),
        ])
    );
    // A cleared conversation has no turn at work.
    transcript.apply(Event::Reset {
        reason: "reset".into(),
    });
    transcript.apply(text("fresh", Role::User));
    assert_eq!(transcript.placed(), expect(&[("fresh", false)]));
}

#[test]
fn the_provider_exiting_closes_an_agent_waiting_on_its_background_work() {
    let mut state = Snapshot::default();
    let mut indices = Default::default();
    for (id, status) in [
        ("waiting", ToolStatus::Waiting),
        ("done", ToolStatus::Succeeded),
    ] {
        apply_event(
            &mut state,
            &mut indices,
            Event::Subagent {
                id: id.into(),
                kind: String::new(),
                description: String::new(),
                status: Some(status),
                background: Some(true),
                model: None,
                waiting: None,
                detail: Some("may be interim".into()),
            },
        );
    }
    apply_event(&mut state, &mut indices, Event::Exited { code: None });
    assert_eq!(state.subagents[0].status, ToolStatus::Stopped);
    assert!(state.subagents[0].detail.contains("provider exited"));
    assert_eq!(state.subagents[1].status, ToolStatus::Succeeded);
}

#[test]
fn a_waiting_agent_keeps_its_conversation_open_and_is_counted_as_background_work() {
    let mut state = Snapshot::default();
    let mut indices = Default::default();
    apply_event(
        &mut state,
        &mut indices,
        Event::Subagent {
            id: "tool".into(),
            kind: String::new(),
            description: String::new(),
            status: Some(ToolStatus::Waiting),
            background: Some(true),
            model: None,
            waiting: None,
            detail: None,
        },
    );
    assert_eq!(state.activity(), ActivityState::Background);
    assert!(state.is_working() && !state.has_finished());
    assert_eq!(state.background().unwrap().subagents, 1);
    assert!(state.subagents[0].status.is_live());
}

/// What an agent left running belongs to its provider: once that exits,
/// nothing is said to run, whatever was last reported.
#[test]
fn the_provider_exiting_ends_what_it_left_running() {
    use crate::agent::background::{Task, Tasks};
    let mut state = Snapshot::default();
    let mut indices = Default::default();
    let running = Tasks::new([Task::new(None, "cargo build", true)]);
    apply_event(&mut state, &mut indices, Event::LeftRunning(running));
    assert_eq!(state.activity(), ActivityState::LeftRunning);
    apply_event(&mut state, &mut indices, Event::Exited { code: None });
    assert!(state.left_running.is_empty());
    assert_eq!(state.background(), None);
}

/// A connection can end while what it was to still runs, in the mode before.
/// The adapter says so where the process itself is gone.
#[test]
fn a_connection_that_ends_keeps_the_mode_for_the_next_turn() {
    let mut state = Snapshot::default();
    let mut indices = Default::default();
    let now = Some("yolo".to_owned());
    let next = Some("readOnly".to_owned());
    apply_event(&mut state, &mut indices, Event::PermissionMode(now.clone()));
    let told = Event::NextPermissionMode(next.clone());
    apply_event(&mut state, &mut indices, told);
    assert_eq!(state.permission_mode, now);
    assert_eq!(state.permission_mode_ahead(), next.as_deref());
    apply_event(&mut state, &mut indices, Event::Exited { code: None });
    assert_eq!(state.permission_mode, now);
    assert_eq!(state.permission_mode_ahead(), next.as_deref());
}

/// What a chat reports of the mode it stays in says nothing of the refusal.
#[test]
fn a_refused_mode_is_known_until_another_shows() {
    let mut state = Snapshot::default();
    let mut indices = Default::default();
    let mut tell = |event| {
        apply_event(&mut state, &mut indices, event);
        state.refused_permission_mode.clone()
    };
    let mode = |mode: &str| Some(mode.to_owned());
    tell(Event::PermissionMode(mode("yolo")));
    let refused = || Event::PermissionModeRefused("readOnly".into());
    assert_eq!(tell(refused()), mode("readOnly"));
    assert_eq!(tell(Event::PermissionMode(mode("yolo"))), mode("readOnly"));
    assert_eq!(tell(Event::NextPermissionMode(None)), mode("readOnly"));
    assert_eq!(tell(Event::NextPermissionMode(mode("plan"))), None);
    tell(refused());
    assert_eq!(tell(Event::PermissionMode(mode("plan"))), None);
}

/// Only an agent at work or asking for something is anything else.
#[test]
fn a_running_command_never_hides_work_or_a_request() {
    use crate::agent::background::{Task, Tasks};
    let mut state = Snapshot::default();
    let mut indices = Default::default();
    let running = Tasks::new([Task::new(None, "cargo build", true)]);
    apply_event(&mut state, &mut indices, Event::LeftRunning(running));
    apply_event(&mut state, &mut indices, Event::TurnStarted);
    apply_event(
        &mut state,
        &mut indices,
        Event::Status {
            busy: true,
            detail: "Working".into(),
        },
    );
    assert_eq!(state.activity(), ActivityState::Working);
    assert_eq!(state.background(), None);
    apply_event(&mut state, &mut indices, Event::Waiting(true));
    assert!(state.activity().waits_on_user());
}

/// A conversation at rest says how its last turn ended in the words every
/// client reads, whatever the provider calls its idle state, until the next
/// turn starts. A turn without an outcome must not read as finished.
#[test]
fn a_settled_turn_without_an_outcome_says_so_until_the_next_turn() {
    use crate::notifications::Kind;
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    let status = |busy, detail: &str| Event::Status {
        busy,
        detail: detail.into(),
    };
    apply_event(&mut state, &mut indices, Event::TurnStarted);
    apply_event(&mut state, &mut indices, status(true, "Working"));
    apply_event(
        &mut state,
        &mut indices,
        Event::TurnFinished {
            key: None,
            outcome: Kind::Interrupted,
        },
    );
    // Still busy: the provider's own words stand until it is at rest.
    assert_eq!(state.detail, "Working");
    apply_event(&mut state, &mut indices, status(false, "Ready"));
    assert_eq!(state.detail, crate::chat::TURN_OUTCOME_UNKNOWN);
    // Stop during idle compaction cannot relabel the preceding turn.
    apply_event(&mut state, &mut indices, status(true, "Compacting"));
    assert_eq!(state.detail, "Compacting");
    apply_event(&mut state, &mut indices, Event::ReaderStopAccepted);
    apply_event(&mut state, &mut indices, status(false, "Ready"));
    assert_eq!(state.detail, crate::chat::TURN_OUTCOME_UNKNOWN);
    assert!(!state.reader_stop_accepted);
    assert!(!state.unknown_turn_stopped_by_reader);

    // The next turn starts afresh, back in the provider's own words.
    apply_event(&mut state, &mut indices, Event::TurnStarted);
    assert_eq!(state.detail, "Ready");
    apply_event(&mut state, &mut indices, status(false, "Ready"));
    assert_eq!(state.detail, "Ready");

    // An outcome that arrives once the conversation is at rest is said at
    // once, and a stop reads as stopped whatever the provider calls idle.
    apply_event(
        &mut state,
        &mut indices,
        Event::TurnFinished {
            key: None,
            outcome: Kind::Cancelled,
        },
    );
    assert_eq!(state.detail, crate::chat::TURN_INTERRUPTED);
    apply_event(&mut state, &mut indices, Event::TurnStarted);
    apply_event(
        &mut state,
        &mut indices,
        Event::TurnFinished {
            key: None,
            outcome: Kind::Succeeded,
        },
    );
    apply_event(
        &mut state,
        &mut indices,
        status(false, "Claude turn complete"),
    );
    assert_eq!(state.detail, "Claude turn complete");

    // A failure reads as one whatever the provider calls its idle state.
    apply_event(&mut state, &mut indices, Event::TurnStarted);
    apply_event(
        &mut state,
        &mut indices,
        Event::TurnFinished {
            key: None,
            outcome: Kind::Failed,
        },
    );
    assert_eq!(state.detail, crate::chat::TURN_FAILED);
    apply_event(&mut state, &mut indices, Event::TurnStarted);
    apply_event(
        &mut state,
        &mut indices,
        Event::TurnFinished {
            key: None,
            outcome: Kind::Succeeded,
        },
    );
    apply_event(
        &mut state,
        &mut indices,
        status(false, "Claude turn complete"),
    );
    assert_eq!(state.detail, "Claude turn complete");

    // A message withdrawn before it started, with no turn of its own, says
    // nothing about the turn already settled.
    apply_event(
        &mut state,
        &mut indices,
        Event::TurnFinished {
            key: None,
            outcome: Kind::Cancelled,
        },
    );
    assert_eq!(state.detail, "Claude turn complete");

    apply_event(&mut state, &mut indices, Event::TurnStarted);
    apply_event(
        &mut state,
        &mut indices,
        Event::TurnFinished {
            key: None,
            outcome: Kind::Interrupted,
        },
    );
    apply_event(
        &mut state,
        &mut indices,
        Event::Reset {
            reason: "New conversation".into(),
        },
    );
    apply_event(&mut state, &mut indices, status(false, "Ready"));
    assert_eq!(state.detail, "Ready");
}

#[test]
fn a_delayed_reader_stop_is_attributed_to_the_turn_it_ends() {
    use crate::notifications::Kind;

    struct NextTurn;
    impl Adapter for NextTurn {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::Ready(true),
                    Event::TurnStarted,
                    Event::Status {
                        busy: true,
                        detail: "Working".into(),
                    },
                ],
                ..Step::default()
            })
        }

        fn command(&mut self, command: Command) -> Result<Step, String> {
            assert_eq!(command, Command::Refresh);
            Ok(Step {
                events: vec![
                    Event::TurnFinished {
                        key: None,
                        outcome: Kind::Succeeded,
                    },
                    Event::TurnStarted,
                ],
                ..Step::default()
            })
        }

        fn interrupt_by_reader(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::ReaderStopAccepted,
                    Event::TurnFinished {
                        key: None,
                        outcome: Kind::Interrupted,
                    },
                    Event::Status {
                        busy: false,
                        detail: "Ready".into(),
                    },
                ],
                ..Step::default()
            })
        }

        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let mut adapter = Box::new(NextTurn);
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    let first = until(&handle, |snapshot| snapshot.busy);
    handle.command(Command::Refresh).unwrap();
    until(&handle, |snapshot| {
        snapshot.turn_generation == first.turn_generation + 1
    });

    handle.command(Command::Interrupt).unwrap();
    let stopped = until(&handle, |snapshot| {
        snapshot.detail == crate::chat::TURN_OUTCOME_UNKNOWN
    });
    assert_eq!(stopped.turn_generation, first.turn_generation + 1);
    assert!(stopped.unknown_turn_stopped_by_reader);
}

/// A provider's stop marker knows only that the turn stopped. The actor says
/// who asked for the stop, has the adapter keep it, and says it again where
/// the provider draws that marker anew; a stop no one here asked for stays
/// no one's.
#[test]
fn a_stop_marker_says_who_asked_for_the_stop() {
    use crate::chat::{StopCause, stopped_notice};
    type Kept = Arc<Mutex<Vec<(String, StopCause)>>>;
    struct Stops {
        kept: Kept,
        stops: usize,
        /// The provider ends a stopped turn without saying so.
        quiet: bool,
        /// The provider holds the stop until it says its turn started.
        held: bool,
        refreshes: usize,
    }
    fn working() -> Vec<Event> {
        vec![
            Event::TurnStarted,
            Event::Status {
                busy: true,
                detail: "Working".into(),
            },
        ]
    }
    impl Adapter for Stops {
        fn initialize(&mut self) -> Result<Step, String> {
            let mut events = vec![Event::Ready(true)];
            events.extend(working());
            Ok(Step {
                events,
                ..Step::default()
            })
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            let events = match command {
                Command::Interrupt if self.held => {
                    self.stops += 1;
                    Vec::new()
                }
                Command::Interrupt if self.quiet => {
                    self.stops += 1;
                    vec![Event::Status {
                        busy: false,
                        detail: "Ready".into(),
                    }]
                }
                Command::Interrupt => {
                    self.stops += 1;
                    vec![
                        Event::Item(stopped_notice(format!("stop-{}", self.stops))),
                        Event::Status {
                            busy: false,
                            detail: "Ready".into(),
                        },
                    ]
                }
                // The first marker drawn again, as a reread does, and a stop
                // made in the provider's own window.
                Command::Refresh if self.held => {
                    vec![
                        Event::TurnStarted,
                        Event::Item(stopped_notice("held".into())),
                        Event::Status {
                            busy: false,
                            detail: "Ready".into(),
                        },
                    ]
                }
                // A stop made in the provider's own window, of the turn
                // after the one stopped quietly.
                Command::Refresh if self.quiet && self.refreshes == 1 => {
                    self.refreshes += 1;
                    vec![Event::Item(stopped_notice("theirs".into()))]
                }
                Command::Refresh if self.stops == 2 => vec![
                    Event::Item(stopped_notice("stop-1".into())),
                    Event::Item(stopped_notice("theirs".into())),
                ],
                Command::Refresh => {
                    self.refreshes += 1;
                    working()
                }
                other => panic!("{other:?}"),
            };
            Ok(Step {
                events,
                ..Step::default()
            })
        }
        fn remember_stop(&mut self, marker: &str, by: &StopCause) {
            self.kept
                .lock()
                .unwrap()
                .push((marker.to_owned(), by.clone()));
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }

    let spec_in = |directory: &tempfile::TempDir| ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let directory = tempfile::tempdir().unwrap();
    let spec_here = spec_in(&directory);
    let kept = Kept::default();
    let mut adapter = Box::new(Stops {
        kept: kept.clone(),
        stops: 0,
        quiet: false,
        held: false,
        refreshes: 0,
    });
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec_here, &mut initial).unwrap();
    let handle = LocalHandle::start(spec_here, adapter, initial, store, None, |_| {}).unwrap();
    let says = |snapshot: &Snapshot, id: &str| {
        snapshot
            .items
            .iter()
            .find(|item| item.id == id)
            .map(|item| crate::chat::stop_cause(&item.content))
    };
    let lead = StopCause::agent("lead");

    until(&handle, |snapshot| snapshot.busy);
    handle
        .interrupt_owned(None, false, true, Some(lead.clone()))
        .unwrap();
    until(&handle, |snapshot| says(snapshot, "stop-1").is_some());

    handle.command(Command::Refresh).unwrap();
    until(&handle, |snapshot| snapshot.busy);
    handle.command(Command::Interrupt).unwrap();
    until(&handle, |snapshot| says(snapshot, "stop-2").is_some());

    handle.command(Command::Refresh).unwrap();
    let snapshot = until(&handle, |snapshot| says(snapshot, "theirs").is_some());
    assert_eq!(says(&snapshot, "stop-1"), Some(Some(lead.clone())));
    assert_eq!(says(&snapshot, "stop-2"), Some(Some(StopCause::Person)));
    assert_eq!(says(&snapshot, "theirs"), Some(None));
    assert_eq!(
        *kept.lock().unwrap(),
        [
            ("stop-1".into(), lead.clone()),
            ("stop-2".into(), StopCause::Person)
        ]
    );
    handle.close().unwrap();

    // A close stops the turn under way as whoever closed the chat.
    let directory = tempfile::tempdir().unwrap();
    let spec = spec_in(&directory);
    let kept = Kept::default();
    let mut adapter = Box::new(Stops {
        kept: kept.clone(),
        stops: 0,
        quiet: false,
        held: false,
        refreshes: 0,
    });
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| snapshot.busy);
    handle.decide_close_cause(lead.clone());
    handle.close().unwrap();
    assert_eq!(*kept.lock().unwrap(), [("stop-1".into(), lead.clone())]);

    // A stop whose turn ended without a marker names no one in a later
    // turn's.
    let directory = tempfile::tempdir().unwrap();
    let spec = spec_in(&directory);
    let kept = Kept::default();
    let mut adapter = Box::new(Stops {
        kept: kept.clone(),
        stops: 0,
        quiet: true,
        held: false,
        refreshes: 0,
    });
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| snapshot.busy);
    handle
        .interrupt_owned(None, false, true, Some(lead.clone()))
        .unwrap();
    until(&handle, |snapshot| !snapshot.busy);
    handle.command(Command::Refresh).unwrap();
    until(&handle, |snapshot| snapshot.busy);
    handle.command(Command::Refresh).unwrap();
    let snapshot = until(&handle, |snapshot| says(snapshot, "theirs").is_some());
    assert_eq!(says(&snapshot, "theirs"), Some(None));
    assert!(kept.lock().unwrap().is_empty());
    handle.close().unwrap();

    // A stop the provider holds until it says the turn started is still
    // that turn's.
    let directory = tempfile::tempdir().unwrap();
    let spec = spec_in(&directory);
    let kept = Kept::default();
    let mut adapter = Box::new(Stops {
        kept: kept.clone(),
        stops: 0,
        quiet: false,
        held: true,
        refreshes: 0,
    });
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| snapshot.busy);
    handle
        .interrupt_owned(None, false, true, Some(lead.clone()))
        .unwrap();
    handle.command(Command::Refresh).unwrap();
    let snapshot = until(&handle, |snapshot| says(snapshot, "held").is_some());
    assert_eq!(says(&snapshot, "held"), Some(Some(lead.clone())));
    assert_eq!(*kept.lock().unwrap(), [("held".into(), lead.clone())]);
    handle.close().unwrap();

    // #11513: a late stop accepted after the turn already settled must not
    // stay armed and leak onto a later provider-started turn's external stop.
    struct LateStop {
        kept: Kept,
        refreshes: usize,
    }
    impl Adapter for LateStop {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::Ready(true),
                    Event::Status {
                        busy: false,
                        detail: "Ready".into(),
                    },
                ],
                ..Step::default()
            })
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            let events = match command {
                Command::Interrupt => Vec::new(),
                Command::Refresh if self.refreshes == 0 => {
                    self.refreshes += 1;
                    working()
                }
                Command::Refresh => {
                    self.refreshes += 1;
                    vec![
                        Event::Item(stopped_notice("external-later".into())),
                        Event::Status {
                            busy: false,
                            detail: "Ready".into(),
                        },
                    ]
                }
                other => panic!("{other:?}"),
            };
            Ok(Step {
                events,
                ..Step::default()
            })
        }
        fn remember_stop(&mut self, marker: &str, by: &StopCause) {
            self.kept
                .lock()
                .unwrap()
                .push((marker.to_owned(), by.clone()));
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let spec = spec_in(&directory);
    let kept = Kept::default();
    let mut adapter = Box::new(LateStop {
        kept: kept.clone(),
        refreshes: 0,
    });
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| snapshot.ready && !snapshot.busy);
    // Accepted after turn already settled (not busy).
    handle
        .interrupt_owned(None, false, true, Some(lead))
        .unwrap();
    // Provider later starts a new turn on its own and stops it externally.
    handle.command(Command::Refresh).unwrap();
    until(&handle, |snapshot| snapshot.busy);
    handle.command(Command::Refresh).unwrap();
    let snapshot = until(&handle, |snapshot| {
        says(snapshot, "external-later").is_some()
    });
    assert_eq!(says(&snapshot, "external-later"), Some(None));
    assert!(kept.lock().unwrap().is_empty());
    handle.close().unwrap();
}

/// A stop can be taken just after its turn ended, with nothing left to say so.
/// A turn the provider begins by itself later is another, unless the provider
/// can have begun it before the stop reached it.
#[test]
fn a_stop_taken_at_rest_names_only_a_turn_it_can_still_reach() {
    use crate::chat::protocol::StopReach;
    use crate::chat::{StopCause, stopped_notice};
    struct AtRest {
        reaches_next: bool,
        stopped: bool,
    }
    impl Adapter for AtRest {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true)],
                ..Step::default()
            })
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            let events = match command {
                Command::Interrupt => {
                    self.stopped = true;
                    Vec::new()
                }
                // The provider begins a turn by itself, and it is stopped.
                Command::Refresh => vec![
                    Event::TurnStarted,
                    Event::Item(stopped_notice("next".into())),
                    Event::Status {
                        busy: false,
                        detail: "Ready".into(),
                    },
                ],
                other => panic!("{other:?}"),
            };
            Ok(Step {
                events,
                ..Step::default()
            })
        }
        fn stop_reach(&self) -> StopReach {
            if self.reaches_next && self.stopped {
                StopReach::Reached
            } else {
                StopReach::Missed
            }
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }

    let lead = StopCause::agent("lead");
    for reaches_next in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: None,
            messages: None,
            unset_environment: Default::default(),
            transport: TransportSpec::JsonLines,
            program: "/bin/cat".into(),
            arguments: Vec::new(),
            working_directory: directory.path().into(),
            environment: BTreeMap::new(),
        };
        let mut adapter = Box::new(AtRest {
            reaches_next,
            stopped: false,
        });
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
        assert!(!until(&handle, |snapshot| snapshot.ready).busy);
        handle
            .interrupt_owned(None, false, true, Some(lead.clone()))
            .unwrap();
        handle.command(Command::Refresh).unwrap();
        let said = |snapshot: &Snapshot| {
            snapshot
                .items
                .iter()
                .find(|item| item.id == "next")
                .map(|item| crate::chat::stop_cause(&item.content))
        };
        let snapshot = until(&handle, |snapshot| said(snapshot).is_some());
        assert_eq!(said(&snapshot), Some(reaches_next.then(|| lead.clone())));
        handle.close().unwrap();
    }
}

/// A provider can say how a turn ended after the conversation came to rest.
/// That account alone must still reach clients.
#[test]
fn an_outcome_after_the_turn_settles_is_published() {
    assert_late_turn_outcome_is_published(Event::TurnStarted);
}

#[test]
fn an_outcome_after_an_adopted_turn_settles_is_published() {
    assert_late_turn_outcome_is_published(Event::TurnAdopted);
}

fn assert_late_turn_outcome_is_published(start: Event) {
    let adopted = matches!(start, Event::TurnAdopted);
    struct LateOutcome {
        start: Option<Event>,
        commands: usize,
    }
    impl Adapter for LateOutcome {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true)],
                ..Step::default()
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            use crate::notifications::Kind;
            self.commands += 1;
            let finished = |outcome| Event::TurnFinished { key: None, outcome };
            let events = match self.commands {
                1 => vec![
                    self.start.take().unwrap(),
                    Event::Status {
                        busy: false,
                        detail: "Ready".into(),
                    },
                    Event::TurnSettled,
                ],
                2 => vec![finished(Kind::Interrupted)],
                // A withdrawn message, with no turn of its own.
                3 => vec![finished(Kind::Cancelled)],
                _ => unreachable!(),
            };
            Ok(Step {
                events,
                ..Step::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let mut adapter: Box<dyn Adapter> = Box::new(LateOutcome {
        start: Some(start),
        commands: 0,
    });
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| snapshot.ready);
    handle.command(Command::Refresh).unwrap();
    let settled = handle.snapshot(None).unwrap();
    assert_eq!(settled.detail, "Ready");
    assert_eq!(settled.finished_at.is_none(), adopted);
    handle.command(Command::Refresh).unwrap();
    let unknown = handle.snapshot(None).unwrap();
    assert_eq!(unknown.detail, crate::chat::TURN_OUTCOME_UNKNOWN);
    assert!(unknown.finished_at.is_some());
    if !adopted {
        assert_eq!(unknown.finished_at, settled.finished_at);
    }
    assert!(unknown.generation > settled.generation);
    handle.command(Command::Refresh).unwrap();
    assert_eq!(
        handle.snapshot(None).unwrap().detail,
        crate::chat::TURN_OUTCOME_UNKNOWN
    );
}

/// Readiness is what a sender waits on, so it ends with the provider.
#[test]
fn a_snapshot_is_ready_from_its_providers_word_until_it_exits() {
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    assert!(!state.ready);
    apply_event(&mut state, &mut indices, Event::Ready(true));
    assert!(state.ready);
    apply_event(&mut state, &mut indices, Event::Exited { code: Some(0) });
    assert!(!state.ready);
}
#[test]
fn permission_denials_are_bounded_deduplicated_and_dismissible() {
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    let denial = |id: &str| super::super::PermissionDenial {
        tool_use_id: id.into(),
        tool_name: "Bash".into(),
        tool_input: Some("{\"command\":\"git push\"}".into()),
        reason: "Classifier denied push".into(),
        reason_type: Some("classifier".into()),
        agent_id: Some("child".into()),
    };
    apply_event(
        &mut state,
        &mut indices,
        Event::PermissionDenied(denial("one")),
    );
    let mut duplicate = denial("one");
    duplicate.reason.clear();
    duplicate.reason_type = None;
    duplicate.agent_id = None;
    apply_event(&mut state, &mut indices, Event::PermissionDenied(duplicate));
    assert_eq!(state.permission_denials.len(), 1);
    assert_eq!(state.permission_denials[0].reason, "Classifier denied push");
    assert_eq!(
        state.permission_denials[0].agent_id.as_deref(),
        Some("child")
    );
    apply_event(&mut state, &mut indices, Event::TurnStarted);
    assert_eq!(state.permission_denials.len(), 1);
    let encoded = postcard::to_stdvec(&state).unwrap();
    assert!(state.parent_turn_active);
    assert_eq!(
        postcard::from_bytes::<Snapshot>(&encoded).unwrap(),
        Snapshot {
            parent_turn_active: false,
            turn_awaits_outcome: false,
            ..state.clone()
        }
    );
    apply_event(
        &mut state,
        &mut indices,
        Event::PermissionDenialDismissed {
            tool_use_id: "one".into(),
        },
    );
    assert!(state.permission_denials.is_empty());
    for id in 0..70 {
        apply_event(
            &mut state,
            &mut indices,
            Event::PermissionDenied(denial(&id.to_string())),
        );
    }
    assert_eq!(
        state.permission_denials.len(),
        super::super::PermissionDenial::LIMIT
    );
    apply_event(
        &mut state,
        &mut indices,
        Event::Reset {
            reason: "Reset".into(),
        },
    );
    assert!(state.permission_denials.is_empty());
}
#[test]
fn asynchronous_history_loading_ends_on_response_reset_or_provider_exit() {
    for completion in [
        Event::HistoryLoading(false),
        Event::History {
            items: Vec::new(),
            has_earlier: false,
            unfetched: None,
        },
        Event::Reset {
            reason: "new conversation".into(),
        },
        Event::Error {
            message: "provider failed".into(),
            fatal: true,
        },
        Event::Exited { code: None },
    ] {
        let mut state = Snapshot::default();
        let mut indices = BTreeMap::new();
        apply_event(&mut state, &mut indices, Event::HistoryLoading(true));
        assert!(state.history_loading);
        apply_event(&mut state, &mut indices, completion);
        assert!(!state.history_loading);
    }
}

#[test]
fn a_new_provider_turn_recovers_from_a_prior_nonfatal_error() {
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    let mut history_error = None;
    let mut apply = |state: &mut Snapshot, event: Event| {
        recover_history_error(&mut state.error, &mut history_error, &event);
        apply_event(state, &mut indices, event);
    };
    apply(
        &mut state,
        Event::Error {
            message: "Prior turn failed".into(),
            fatal: false,
        },
    );
    assert_eq!(state.error.as_deref(), Some("Prior turn failed"));
    apply(
        &mut state,
        Event::Status {
            busy: false,
            detail: String::new(),
        },
    );
    assert!(state.error.is_some());
    apply(&mut state, Event::TurnStarted);
    apply(
        &mut state,
        Event::Status {
            busy: true,
            detail: String::new(),
        },
    );
    assert_eq!(state.error, None);
    assert_eq!(state.activity(), ActivityState::Working);
    apply(&mut state, Event::TurnSettled);
    apply(
        &mut state,
        Event::Status {
            busy: false,
            detail: String::new(),
        },
    );
    assert_eq!(state.error, None);
    assert_eq!(state.activity(), ActivityState::Idle);
    apply(
        &mut state,
        Event::HistoryError("History page failed".into()),
    );
    apply(&mut state, Event::TurnStarted);
    assert_eq!(state.error.as_deref(), Some("History page failed"));
    apply(&mut state, Event::HistoryRecovered);
    assert_eq!(state.error, None);
}

fn codex_child_name_adapter(directory: &std::path::Path) -> Box<dyn Adapter> {
    let launch = super::super::Launch {
        provider: crate::agent::Provider::Codex,
        session_id: Some("parent-exact".into()),
        recipe: crate::model::LaunchRecipe {
            program: "codex".into(),
            arguments: Vec::new(),
            working_directory: directory.into(),
            environment: BTreeMap::from([(
                "CODEX_HOME".into(),
                directory.to_str().unwrap().into(),
            )]),
            unset_environment: Default::default(),
        },
        draft_model: None,
    };
    // Build an owned-listener spec without creating a process or socket.
    super::super::protocol::codex::create_with_listener(&launch, directory.join("unused.sock"))
        .unwrap()
        .1
}

#[test]
fn codex_child_name_survives_sparse_metadata_and_takes_a_genuine_rename() {
    let directory = tempfile::tempdir().unwrap();
    let mut adapter = codex_child_name_adapter(directory.path());
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    let hello = adapter.initialize().unwrap();
    let initialized = adapter
        .receive(json!({"id":hello.writes[0]["id"],"result":{
            "codexHome":directory.path().to_str().unwrap(),"userAgent":"codex-child-name-fixture"
        }}))
        .unwrap();
    let initialized = super::super::protocol::codex::answer_until_resume(
        adapter.as_mut(),
        initialized,
        &json!({"result":{"config":{},"layers":[]}}),
    )
    .unwrap();
    let attach = initialized
        .writes
        .iter()
        .find(|frame| frame["method"] == "thread/resume")
        .unwrap();
    let attached = adapter
        .receive(json!({"id":attach["id"],"result":{
            "thread":{"id":"parent-exact","status":{"type":"idle"}},
            "initialTurnsPage":{"data":[],"nextCursor":null}
        }}))
        .unwrap();
    let skills = initialized
        .writes
        .iter()
        .find(|frame| frame["method"] == "skills/list")
        .unwrap();
    let ready = adapter
        .receive(json!({"id":skills["id"],"result":{"data":[]}}))
        .unwrap();
    assert!(ready.events.contains(&Event::Ready(true)));
    for event in attached.events.into_iter().chain(ready.events) {
        apply_event(&mut state, &mut indices, event);
    }
    let mut publish = |thread: Value| {
        let mut thread = thread;
        thread["parentThreadId"] = json!("parent-exact");
        let step = adapter
            .receive(json!({"method":"thread/started","params":{"thread":thread}}))
            .unwrap();
        for event in step.events {
            apply_event(&mut state, &mut indices, event);
        }
        state
            .subagents
            .iter()
            .map(|agent| (agent.id.clone(), agent.kind.clone()))
            .collect::<Vec<_>>()
    };
    let names = |pairs: &[(&str, &str)]| {
        pairs
            .iter()
            .map(|(id, name)| (id.to_string(), name.to_string()))
            .collect::<Vec<_>>()
    };
    // A role is not a name: the unnamed child stays unnamed for the tabs
    // to label, rather than showing "worker" or a provider default.
    assert_eq!(
        publish(json!({"id":"unnamed","agentRole":"worker"})),
        names(&[("unnamed", "")])
    );
    assert_eq!(
        publish(json!({"id":"child","agentNickname":" Scout ","agentRole":"worker"})),
        names(&[("unnamed", ""), ("child", "Scout")])
    );
    for sparse in [
        json!({"id":"child","agentRole":"explorer"}),
        json!({"id":"child","agentNickname":null}),
        json!({"id":"child","agentNickname":" \t\n"}),
    ] {
        assert_eq!(
            publish(sparse),
            names(&[("unnamed", ""), ("child", "Scout")]),
            "sparse metadata keeps the known name"
        );
    }
    assert_eq!(
        publish(json!({"id":"child","agentNickname":"Pilot"})),
        names(&[("unnamed", ""), ("child", "Pilot")]),
        "a genuine new nickname replaces the old one"
    );
}

/// A Codex parser attached to `parent-exact` with `latest` as its latest
/// history page, older history and its child listing still outstanding,
/// and the snapshot it has built. The value is the listing request's ID.
fn codex_child_name_session(
    directory: &std::path::Path,
    latest: Vec<Value>,
) -> (Box<dyn Adapter>, Snapshot, BTreeMap<String, usize>, Value) {
    let mut adapter = codex_child_name_adapter(directory);
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    let hello = adapter.initialize().unwrap();
    let initialized = adapter
        .receive(json!({"id":hello.writes[0]["id"],"result":{
            "codexHome":directory.to_str().unwrap(),"userAgent":"codex-child-name-fixture"
        }}))
        .unwrap();
    let initialized = super::super::protocol::codex::answer_until_resume(
        adapter.as_mut(),
        initialized,
        &json!({"result":{"config":{},"layers":[]}}),
    )
    .unwrap();
    let attach = initialized
        .writes
        .iter()
        .find(|frame| frame["method"] == "thread/resume")
        .unwrap();
    let attached = adapter
        .receive(json!({"id":attach["id"],"result":{
            "thread":{"id":"parent-exact","status":{"type":"idle"}},
            "initialTurnsPage":{"data":latest,"nextCursor":"older"}
        }}))
        .unwrap();
    let list = attached
        .writes
        .iter()
        .find(|frame| frame["method"] == "thread/list")
        .unwrap()["id"]
        .clone();
    let skills = initialized
        .writes
        .iter()
        .find(|frame| frame["method"] == "skills/list")
        .unwrap();
    let ready = adapter
        .receive(json!({"id":skills["id"],"result":{"data":[]}}))
        .unwrap();
    assert!(ready.events.contains(&Event::Ready(true)));
    for event in attached.events.into_iter().chain(ready.events) {
        apply_event(&mut state, &mut indices, event);
    }
    (adapter, state, indices, list)
}

/// A completed parent turn that spawned children, as Codex records it in
/// history, with each child's nickname at the time.
fn codex_spawn_turn(turn: &str, children: &[(&str, &str)]) -> Value {
    let ids = children.iter().map(|(id, _)| *id).collect::<Vec<_>>();
    let states = children
        .iter()
        .map(|(id, name)| ((*id).to_owned(), json!({"agentNickname":name})))
        .collect::<serde_json::Map<_, _>>();
    json!({"id":turn,"status":"completed","itemsView":"full","items":[{
        "id":format!("spawn-{turn}"),"type":"collabAgentToolCall","tool":"spawnAgent",
        "status":"completed","senderThreadId":"parent-exact","receiverThreadIds":ids,
        "agentsStates":states
    }]})
}

fn codex_child_names(state: &Snapshot) -> Vec<(String, String)> {
    state
        .subagents
        .iter()
        .map(|agent| (agent.id.clone(), agent.kind.clone()))
        .collect()
}

fn codex_child_read(step: &Step, child: &str) -> Value {
    step.writes
        .iter()
        .find(|frame| frame["method"] == "thread/resume" && frame["params"]["threadId"] == child)
        .unwrap()["id"]
        .clone()
}

#[test]
fn codex_history_and_listing_replies_cannot_rewind_a_live_child_name() {
    let directory = tempfile::tempdir().unwrap();
    let (mut adapter, mut state, mut indices, list) = codex_child_name_session(
        directory.path(),
        vec![codex_spawn_turn("latest", &[("other", "Mapper")])],
    );
    let mut apply = |step: Step, state: &mut Snapshot| {
        for event in step.events {
            apply_event(state, &mut indices, event);
        }
    };
    let names = |pairs: &[(&str, &str)]| {
        pairs
            .iter()
            .map(|(id, name)| (id.to_string(), name.to_string()))
            .collect::<Vec<_>>()
    };
    assert_eq!(codex_child_names(&state), names(&[("other", "Mapper")]));
    // Older history and the child listing are requested before Codex
    // reports the child live under its current name.
    let earlier = adapter.command(Command::LoadEarlier).unwrap().writes[0]["id"].clone();
    let started = adapter
        .receive(json!({"method":"thread/started","params":{"thread":{
            "id":"child","parentThreadId":"parent-exact","agentNickname":"Navigator",
            "status":{"type":"active"}
        }}}))
        .unwrap();
    let read = codex_child_read(&started, "child");
    apply(started, &mut state);
    // The listing is newer than any recorded call, older than live news.
    let listed = adapter
        .receive(json!({"id":list,"result":{"data":[
            {"id":"child","parentThreadId":"parent-exact","agentNickname":"Scout"},
            {"id":"other","parentThreadId":"parent-exact","agentNickname":"Cartographer"}
        ]}}))
        .unwrap();
    apply(listed, &mut state);
    assert_eq!(
        codex_child_names(&state),
        names(&[("other", "Cartographer"), ("child", "Navigator")]),
    );
    let page = adapter
        .receive(json!({"id":earlier,"result":{
            "data":[
                codex_spawn_turn("newer", &[("child", "Scout"), ("other", "Old mapper"), ("third", "Second")]),
                codex_spawn_turn("older", &[("third", "First")]),
            ],
            "nextCursor":null
        }}))
        .unwrap();
    apply(page, &mut state);
    assert_eq!(
        codex_child_names(&state),
        names(&[
            ("other", "Cartographer"),
            ("child", "Navigator"),
            ("third", "Second")
        ]),
        "a page names an unknown child by its latest call, and no other"
    );
    // The thread read requested with the live name cannot replace it.
    let resumed = adapter
        .receive(json!({"id":read,"result":{
            "thread":{"id":"child","agentNickname":"Scout","status":{"type":"active"}},
            "initialTurnsPage":{"data":[],"nextCursor":null}
        }}))
        .unwrap();
    apply(resumed, &mut state);
    assert_eq!(state.subagents[1].kind, "Navigator");
    let renamed = adapter
        .receive(json!({"method":"thread/started","params":{"thread":{
            "id":"child","parentThreadId":"parent-exact","agentNickname":"Pilot"
        }}}))
        .unwrap();
    apply(renamed, &mut state);
    assert_eq!(
        state.subagents[1].kind, "Pilot",
        "a live rename still applies"
    );
}

#[test]
fn codex_child_thread_read_names_a_child_discovered_without_one() {
    let directory = tempfile::tempdir().unwrap();
    let (mut adapter, mut state, mut indices, _) =
        codex_child_name_session(directory.path(), Vec::new());
    let mut apply = |step: Step, state: &mut Snapshot| {
        for event in step.events {
            apply_event(state, &mut indices, event);
        }
    };
    let started = adapter
        .receive(json!({"method":"thread/started","params":{"thread":{
            "id":"unnamed","parentThreadId":"parent-exact","agentRole":"worker",
            "status":{"type":"active"}
        }}}))
        .unwrap();
    let unnamed = codex_child_read(&started, "unnamed");
    apply(started, &mut state);
    let earlier = adapter.command(Command::LoadEarlier).unwrap().writes[0]["id"].clone();
    let page = adapter
        .receive(json!({"id":earlier,"result":{
            "data":[codex_spawn_turn("spawn", &[("recorded", "Scout")])],
            "nextCursor":"oldest"
        }}))
        .unwrap();
    let recorded = codex_child_read(&page, "recorded");
    apply(page, &mut state);
    assert_eq!(
        codex_child_names(&state),
        [("unnamed", ""), ("recorded", "Scout")].map(|(id, name)| (id.into(), name.into())),
    );
    for (read, id, name) in [
        (unnamed, "unnamed", " Quinn "),
        (recorded, "recorded", "Navigator"),
    ] {
        let resumed = adapter
            .receive(json!({"id":read,"result":{
                "thread":{"id":id,"agentNickname":name,"status":{"type":"idle"}},
                "initialTurnsPage":{"data":[],"nextCursor":null}
            }}))
            .unwrap();
        apply(resumed, &mut state);
    }
    assert_eq!(
        codex_child_names(&state),
        [("unnamed", "Quinn"), ("recorded", "Navigator")]
            .map(|(id, name)| (id.into(), name.into())),
        "the child's own thread read reports its current name"
    );
    let earlier = adapter.command(Command::LoadEarlier).unwrap().writes[0]["id"].clone();
    let page = adapter
        .receive(json!({"id":earlier,"result":{
            "data":[codex_spawn_turn("first", &[("recorded", "Even older")])],
            "nextCursor":null
        }}))
        .unwrap();
    apply(page, &mut state);
    assert_eq!(state.subagents[1].kind, "Navigator");
}

#[test]
fn child_metadata_survives_sparse_updates_and_completion_clears_waiting() {
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    apply_event(
        &mut state,
        &mut indices,
        Event::Subagent {
            id: "child".into(),
            kind: "Codex agent".into(),
            description: "Inspect repository".into(),
            status: Some(ToolStatus::Running),
            background: Some(true),
            model: Some("gpt-child".into()),
            waiting: Some(true),
            detail: Some("Waiting for your permission".into()),
        },
    );
    assert_eq!(state.activity(), ActivityState::Waiting);
    apply_event(
        &mut state,
        &mut indices,
        Event::Subagent {
            id: "child".into(),
            kind: String::new(),
            description: String::new(),
            status: None,
            background: None,
            model: None,
            waiting: None,
            detail: None,
        },
    );
    assert_eq!(state.subagents[0].model.as_deref(), Some("gpt-child"));
    assert!(state.subagents[0].waiting);
    apply_event(
        &mut state,
        &mut indices,
        Event::Subagent {
            id: "child".into(),
            kind: String::new(),
            description: String::new(),
            status: Some(ToolStatus::Succeeded),
            background: None,
            model: None,
            waiting: None,
            detail: None,
        },
    );
    assert_eq!(state.activity(), ActivityState::Idle);
    assert_eq!(state.subagents[0].model.as_deref(), Some("gpt-child"));
    assert!(!state.subagents[0].waiting);
    assert!(state.subagents[0].detail.is_empty());
}

#[test]
fn outstanding_decisions_remain_waiting_after_streaming_stops() {
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    apply_event(
        &mut state,
        &mut indices,
        Event::Status {
            busy: true,
            detail: String::new(),
        },
    );
    assert_eq!(state.activity(), ActivityState::Working);
    apply_event(
        &mut state,
        &mut indices,
        Event::Request(super::super::Request {
            kind: crate::chat::RequestKind::Approval,
            id: "approval".into(),
            title: String::new(),
            description: String::new(),
            fields: Vec::new(),
            actions: Vec::new(),
            subject: None,
        }),
    );
    assert_eq!(state.activity(), ActivityState::Approval);
    apply_event(
        &mut state,
        &mut indices,
        Event::Status {
            busy: false,
            detail: String::new(),
        },
    );
    assert_eq!(state.activity(), ActivityState::Approval);
    apply_event(
        &mut state,
        &mut indices,
        Event::RequestResolved {
            id: "approval".into(),
        },
    );
    assert_eq!(state.activity(), ActivityState::Idle);
    apply_event(&mut state, &mut indices, Event::Waiting(true));
    assert_eq!(state.activity(), ActivityState::Waiting);
    apply_event(&mut state, &mut indices, Event::Exited { code: None });
    assert_eq!(state.activity(), ActivityState::Unknown);
}
#[test]
fn older_history_cannot_replace_a_live_stream_and_reset_invalidates_identity() {
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    apply_event(
        &mut state,
        &mut indices,
        Event::Session {
            id: "exact-old".into(),
            title: None,
        },
    );
    apply_event(
        &mut state,
        &mut indices,
        Event::TextDelta {
            id: "live".into(),
            role: Role::Assistant,
            thinking: false,
            delta: "live".into(),
        },
    );
    apply_event(
        &mut state,
        &mut indices,
        Event::History {
            items: vec![
                text("older", "history"),
                text("live", "stale"),
                text("older", "duplicate"),
            ],
            has_earlier: true,
            unfetched: None,
        },
    );
    apply_event(
        &mut state,
        &mut indices,
        Event::TextDelta {
            id: "live".into(),
            role: Role::Assistant,
            thinking: false,
            delta: " update".into(),
        },
    );
    assert_eq!(
        unstamped(&state.items),
        vec![text("older", "history"), text("live", "live update")]
    );
    apply_event(
        &mut state,
        &mut indices,
        Event::Reset {
            reason: "upstream clear".into(),
        },
    );
    assert!(state.session_id.is_none());
    assert!(state.items.is_empty());
    apply_event(
        &mut state,
        &mut indices,
        Event::Item(text("live", "new conversation")),
    );
    assert_eq!(
        unstamped(&state.items),
        vec![text("live", "new conversation")]
    );
}
#[test]
fn replayed_parent_and_child_items_keep_the_first_live_delta_start() {
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    let tool = Item {
        id: "tool".into(),
        role: Role::Assistant,
        content: ItemContent::Tool {
            name: "exec".into(),
            input: "run".into(),
            output: String::new(),
            status: super::super::ToolStatus::Running,
        },
        started_at: None,
        at: None,
    };
    let replayed = vec![text("text", ""), tool];
    apply_event(
        &mut state,
        &mut indices,
        Event::History {
            items: replayed.clone(),
            has_earlier: false,
            unfetched: None,
        },
    );
    subagent(&mut state, "child").items = replayed.into_iter().map(Arc::new).collect();
    let mut initial_starts = Vec::new();
    for offset in 0..2 {
        for event in [
            Event::TextDelta {
                id: "text".into(),
                role: Role::Assistant,
                thinking: false,
                delta: "x".into(),
            },
            Event::OutputDelta {
                id: "tool".into(),
                offset,
                delta: "x".into(),
            },
            Event::SubagentTextDelta {
                id: "child".into(),
                item_id: "text".into(),
                role: Role::Assistant,
                thinking: false,
                delta: "x".into(),
            },
            Event::SubagentOutputDelta {
                id: "child".into(),
                item_id: "tool".into(),
                offset,
                delta: "x".into(),
            },
        ] {
            apply_event(&mut state, &mut indices, event);
        }
        let starts: Vec<_> = state
            .items
            .iter()
            .chain(&state.subagents[0].items)
            .map(|item| {
                item.started_at
                    .expect("the first live delta stamps replayed items")
            })
            .collect();
        if offset == 0 {
            initial_starts = starts;
            for item in state.items.iter_mut().chain(&mut state.subagents[0].items) {
                let item = Arc::make_mut(item);
                item.at = Some(item.started_at.unwrap() + 1_000);
            }
        } else {
            assert_eq!(
                starts, initial_starts,
                "later output must not move the start"
            );
        }
    }
}

#[test]
fn observed_items_are_stamped_and_replayed_history_is_not() {
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    apply_event(&mut state, &mut indices, Event::Item(text("live", "first")));
    let created = state.items[0].at.expect("an observed item carries a stamp");
    assert_eq!(state.items[0].started_at, Some(created));
    apply_event(
        &mut state,
        &mut indices,
        Event::TextDelta {
            id: "live".into(),
            role: Role::Assistant,
            thinking: false,
            delta: " more".into(),
        },
    );
    let streamed = state.items[0]
        .at
        .expect("accumulating a delta keeps the item stamped");
    assert!(streamed >= created);
    assert_eq!(state.items[0].started_at, Some(created));
    apply_event(
        &mut state,
        &mut indices,
        Event::History {
            items: vec![text("older", "replay")],
            has_earlier: false,
            unfetched: None,
        },
    );
    assert_eq!(state.items[0].at, None);
    assert_eq!(state.items[1].at, Some(streamed));
}

#[test]
fn confirmed_default_reasoning_clears_override_but_catalog_refresh_does_not() {
    let mut state = Snapshot::default();
    let mut indices = BTreeMap::new();
    apply_event(
        &mut state,
        &mut indices,
        Event::Models {
            acp_reasoning_observed: None,
            models: Vec::new(),
            selected: Some("model".into()),
            reasoning: Some("high".into()),
        },
    );
    apply_event(
        &mut state,
        &mut indices,
        Event::Models {
            acp_reasoning_observed: None,
            models: Vec::new(),
            selected: None,
            reasoning: None,
        },
    );
    assert_eq!(state.reasoning.as_deref(), Some("high"));
    apply_event(
        &mut state,
        &mut indices,
        Event::Models {
            acp_reasoning_observed: None,
            models: Vec::new(),
            selected: Some("model".into()),
            reasoning: None,
        },
    );
    assert_eq!(state.selected_model.as_deref(), Some("model"));
    assert!(state.reasoning.is_none());
}

#[test]
fn original_launch_directory_survives_rename_and_replacement_without_recapture() {
    use std::os::unix::fs::PermissionsExt;
    for (admitted, relative_path, symlinked, cleanup_only, traverse_only) in [
        (true, false, false, false, false),
        (false, false, false, false, false),
        (false, true, false, false, false),
        (false, true, true, false, false),
        (false, true, true, true, false),
        (false, true, false, false, true),
        (false, true, true, true, true),
    ] {
        let root = crate::test_fixture::tempdir().unwrap();
        let original = root.path().join("original");
        let moved = root.path().join("moved");
        std::fs::create_dir(&original).unwrap();
        std::fs::write(original.join("marker"), b"{\"text\":\"original cwd\"}\n").unwrap();
        std::fs::write(
            original.join("provider"),
            "#!/bin/sh\n/bin/cat marker\nexec /bin/cat\n",
        )
        .unwrap();
        std::fs::set_permissions(
            original.join("provider"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        struct RestorePermissions([std::path::PathBuf; 2]);
        impl Drop for RestorePermissions {
            fn drop(&mut self) {
                for path in &self.0 {
                    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
                }
            }
        }
        let _permissions = RestorePermissions([original.clone(), moved.clone()]);
        if traverse_only {
            std::fs::set_permissions(&original, std::fs::Permissions::from_mode(0o111)).unwrap();
        }
        let selected = if symlinked {
            let link = root.path().join("selected");
            std::os::unix::fs::symlink(&original, &link).unwrap();
            link
        } else {
            original.clone()
        };
        let expected = crate::agent_execution::DirectoryIdentity::from_metadata(
            &std::fs::metadata(&original).unwrap(),
        );
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: if cleanup_only {
                Some(Arc::new(super::super::protocol::ExecutionContext::default()))
            } else {
                admitted.then(|| {
                    Arc::new(super::super::protocol::ExecutionContext::capture(&selected).unwrap())
                })
            },
            messages: None,
            transport: TransportSpec::JsonLines,
            program: if relative_path {
                "provider"
            } else {
                "./provider"
            }
            .into(),
            arguments: Vec::new(),
            working_directory: selected,
            environment: BTreeMap::from([("PATH".into(), ".".into())]),
            unset_environment: Default::default(),
        };
        let mut adapter: Box<dyn Adapter> = Box::new(Echo);
        let initial = adapter.initialize().unwrap();
        let handle =
            LocalHandle::start(spec, adapter, initial, Store::new().unwrap(), None, |_| {})
                .unwrap();
        until(&handle, |snapshot| {
            snapshot.items.iter().any(|item|
            matches!(&item.content, ItemContent::Text { text, .. } if text.contains("original cwd")))
        });
        #[cfg(target_os = "macos")]
        if traverse_only {
            std::fs::set_permissions(&original, std::fs::Permissions::from_mode(0o311)).unwrap();
        }
        std::fs::rename(&original, &moved).unwrap();
        #[cfg(target_os = "macos")]
        if traverse_only {
            std::fs::set_permissions(&moved, std::fs::Permissions::from_mode(0o111)).unwrap();
        }
        std::fs::create_dir(&original).unwrap();
        std::fs::write(original.join("marker"), "replacement").unwrap();
        let (identity, pin) = handle.pinned_launch_directory().unwrap();
        assert_eq!(identity, expected);
        // Only Linux reports a path-only handle among a descriptor's flags.
        #[cfg(target_os = "linux")]
        if !admitted {
            assert_ne!(
                unsafe { libc::fcntl(pin.as_raw_fd(), libc::F_GETFL) } & libc::O_PATH,
                0,
                "ordinary launch pins require traversal, not directory-list permission"
            );
        }

        let fd = unsafe {
            libc::openat(
                pin.as_raw_fd(),
                c"marker".as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC,
            )
        };
        assert!(fd >= 0);
        let mut contents = String::new();
        unsafe { std::fs::File::from_raw_fd(fd) }
            .read_to_string(&mut contents)
            .unwrap();
        assert_eq!(contents, "{\"text\":\"original cwd\"}\n");
        assert_eq!(
            std::fs::read_to_string(original.join("marker")).unwrap(),
            "replacement"
        );
        handle.command(Command::Refresh).unwrap();
        until(&handle, |snapshot| {
            snapshot.items.iter().any(|item|
            matches!(&item.content, ItemContent::Text { text, .. } if text.contains(" world")))
        });
        handle.close().unwrap();
        assert!(handle.pinned_launch_directory().is_err());
    }
}

#[test]
fn identity_only_context_never_recaptures_a_replacement_directory() {
    let root = tempfile::tempdir().unwrap();
    let expected = crate::agent_execution::DirectoryIdentity::from_metadata(
        &std::fs::metadata(root.path()).unwrap(),
    );
    let context = Arc::new(super::super::protocol::ExecutionContext::restored(expected));
    assert!(context.pinned_launch_directory().is_err());
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: Some(context),
        messages: None,
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: root.path().into(),
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    };
    assert!(spawn_provider(&spec, &AtomicBool::new(false), None, false).is_err());
}

struct Echo;
#[test]
fn successful_history_retry_clears_its_error_but_preserves_unrelated_errors() {
    struct HistoryFixture {
        attempts: usize,
        refuses_command: bool,
    }
    impl Adapter for HistoryFixture {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::Ready(true),
                    // A full window, so only the reader asks for the earlier
                    // page.
                    Event::History {
                        items: (0..super::store::WINDOW_ITEMS)
                            .map(|index| text(&format!("current-{index}"), "current"))
                            .collect(),
                        has_earlier: true,
                        unfetched: None,
                    },
                ],
                ..Step::default()
            })
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            let events = match command {
                Command::LoadEarlier => {
                    self.attempts += 1;
                    if self.attempts <= 2 && self.refuses_command {
                        return Err("page failed".into());
                    } else if self.attempts <= 2 {
                        vec![
                            Event::HistoryLoading(false),
                            Event::HistoryError("page failed".into()),
                        ]
                    } else {
                        vec![Event::History {
                            items: vec![text("older", "older")],
                            has_earlier: false,
                            unfetched: None,
                        }]
                    }
                }
                Command::SetModel { model, .. } => vec![Event::Error {
                    message: model,
                    fatal: false,
                }],
                Command::Compact => vec![Event::TurnStarted],
                _ => return Err("unexpected fixture command".into()),
            };
            Ok(Step {
                events,
                ..Step::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    for (refuses_command, unrelated) in [
        (true, None),
        (false, None),
        (false, Some("different failure")),
        (false, Some("page failed")),
    ] {
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: None,
            messages: None,
            unset_environment: Default::default(),
            transport: TransportSpec::JsonLines,
            program: "/bin/cat".into(),
            arguments: Vec::new(),
            working_directory: std::env::temp_dir(),
            environment: BTreeMap::new(),
        };
        let mut adapter: Box<dyn Adapter> = Box::new(HistoryFixture {
            attempts: 0,
            refuses_command,
        });
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
        until(&handle, |snapshot| snapshot.ready);
        for _ in 0..2 {
            assert_eq!(
                handle.command(Command::LoadEarlier).is_err(),
                refuses_command
            );
            assert_eq!(
                handle.snapshot(None).unwrap().error.as_deref(),
                Some("page failed")
            );
        }
        // Starting work cannot repair a failed history page.
        handle.command(Command::Compact).unwrap();
        assert_eq!(
            handle.snapshot(None).unwrap().error.as_deref(),
            Some("page failed")
        );
        if let Some(message) = unrelated {
            handle
                .command(Command::SetModel {
                    model: message.into(),
                    reasoning: None,
                })
                .unwrap();
        }
        handle.command(Command::LoadEarlier).unwrap();
        let snapshot = handle.snapshot(None).unwrap();
        assert_eq!(snapshot.error.as_deref(), unrelated);
        assert_eq!(snapshot.items[0].id, "older");
        handle.command(Command::Compact).unwrap();
        assert!(handle.snapshot(None).unwrap().error.is_none());
        handle.close().unwrap();
    }
}
/// A provider hands saved history over in pages of its own records, which
/// can amount to a few rows: a Claude page is 100 records, and in a working
/// session most are tool calls and bookkeeping the transcript does not show.
/// The window fills itself from those pages until its budget is met, once it
/// has been read and without the reader asking, then asks for nothing more.
#[test]
fn a_window_fills_itself_from_short_provider_pages_once_it_is_read() {
    const PAGE: usize = 10;
    const TOTAL: usize = 300;
    struct Pages {
        next: usize,
        asked: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl Pages {
        fn page(&mut self) -> Event {
            let end = self.next;
            self.next -= PAGE;
            Event::History {
                items: (self.next..end)
                    .map(|index| text(&format!("row-{index:03}"), "row"))
                    .collect(),
                has_earlier: self.next > 0,
                unfetched: None,
            }
        }
    }
    impl Adapter for Pages {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true), self.page()],
                ..Step::default()
            })
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            if command != Command::LoadEarlier {
                return Err("unexpected fixture command".into());
            }
            self.asked.fetch_add(1, Ordering::SeqCst);
            Ok(Step {
                events: vec![self.page()],
                ..Step::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
        followed: false,
    };
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut adapter: Box<dyn Adapter> = Box::new(Pages {
        next: TOTAL,
        asked: Arc::clone(&asked),
    });
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    // The host reads windows of conversations nobody shows, as release and
    // retirement do to hold their generation. Those fetch nothing: each
    // acknowledged command below follows a whole pass of the actor.
    until(&handle, |snapshot| snapshot.items.len() == PAGE);
    handle.check_update_readiness().unwrap();
    let hidden = handle.snapshot(None).unwrap();
    handle.check_update_readiness().unwrap();
    handle.check_update_readiness().unwrap();
    assert_eq!(asked.load(Ordering::SeqCst), 0);
    assert_eq!(handle.snapshot(None).unwrap().generation, hidden.generation);
    handle.set_visible(true);
    let window = until(&handle, |snapshot| {
        snapshot.items.len() == super::store::WINDOW_ITEMS
    });
    let ids: Vec<&str> = window.items.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids.first(), Some(&"row-172"));
    assert_eq!(ids.last(), Some(&"row-299"));
    assert!(window.has_earlier);
    assert!(!window.has_later);
    // Until the cache holds more than the window can show, and no more.
    let pages = (super::store::WINDOW_ITEMS + 1).div_ceil(PAGE) - 1;
    assert_eq!(asked.load(Ordering::SeqCst), pages);
    // Paging back slides the window by half to end at row-236, past the
    // start of what is cached, so it fills itself again: until rows 100 to
    // 236 are cached, and it shows the newest 128 of them.
    handle.command(Command::LoadEarlier).unwrap();
    let window = until(&handle, |snapshot| {
        snapshot.items.len() == super::store::WINDOW_ITEMS
            && snapshot.items.last().unwrap().id == "row-236"
    });
    assert_eq!(window.items[0].id, "row-109");
    assert!(window.has_later);
    assert_eq!(asked.load(Ordering::SeqCst), pages + 7);
    handle.close().unwrap();
}
/// Home and Find go through a whole long conversation, a page of which is a
/// hundred records. Its pages follow one another without the window being read
/// between them, and other commands are answered meanwhile.
#[test]
fn pages_follow_one_another_for_find_and_for_a_reader_going_back() {
    const PAGE: usize = 10;
    const TOTAL: usize = 2000;
    struct Pages {
        next: usize,
        asked: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl Pages {
        fn page(&mut self) -> Event {
            let end = self.next;
            self.next -= PAGE;
            Event::History {
                items: (self.next..end)
                    .map(|index| text(&format!("row-{index:04}"), "row"))
                    .collect(),
                has_earlier: self.next > 0,
                unfetched: None,
            }
        }
    }
    impl Adapter for Pages {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true), self.page()],
                ..Step::default()
            })
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            if command != Command::LoadEarlier {
                return Err("unexpected fixture command".into());
            }
            self.asked.fetch_add(1, Ordering::SeqCst);
            Ok(Step {
                events: vec![self.page()],
                ..Step::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    for finds in [false, true] {
        let spec = ProcessSpec {
            stdout_noise: None,
            execution: None,
            messages: None,
            unset_environment: Default::default(),
            transport: TransportSpec::JsonLines,
            program: "/bin/cat".into(),
            arguments: Vec::new(),
            working_directory: std::env::temp_dir(),
            environment: BTreeMap::new(),
            followed: false,
        };
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut adapter: Box<dyn Adapter> = Box::new(Pages {
            next: TOTAL,
            asked: Arc::clone(&asked),
        });
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
        handle.set_visible(true);
        until(&handle, |snapshot| {
            snapshot.items.len() == super::store::WINDOW_ITEMS
        });
        let deadline = Instant::now() + crate::test_timing::EVENTUALLY;
        // From here on nothing reads the window except to go back.
        if finds {
            let mut request = crate::chat::find::Request {
                chat: crate::model::TerminalId::new(),
                query: "nowhere".into(),
                from: crate::chat::find::Start::Newest,
                directory: String::new(),
                home: None,
                retry: false,
                known: None,
                words: false,
                message: None,
            };
            loop {
                let found = handle.find(&request).unwrap();
                if !found.done {
                    // It ran out of time, and says nothing of earlier pages.
                    request.from = crate::chat::find::Start::Before(found.next);
                } else if found.earlier == crate::chat::find::Earlier::None {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "the search never reached the start"
                );
                handle.check_update_readiness().unwrap();
                thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(asked.load(Ordering::SeqCst), TOTAL / PAGE - 1);
        } else {
            let filled = asked.load(Ordering::SeqCst);
            for _ in 0..3 {
                handle.command(Command::Seek { index: 0 }).unwrap();
                // The pages being read on do not get in before the window
                // that answers it, or the reader is never shown the start.
                handle.check_update_readiness().unwrap();
                assert_eq!(handle.snapshot(None).unwrap().history.before, 0);
                handle.command(Command::LoadEarlier).unwrap();
            }
            while asked.load(Ordering::SeqCst) < filled + 10 {
                assert!(
                    Instant::now() < deadline,
                    "each page waited to be asked for"
                );
                handle.check_update_readiness().unwrap();
                thread::sleep(Duration::from_millis(10));
            }
        }
        handle.close().unwrap();
    }
}
/// A provider that answers history later, as Codex does, refuses a second
/// request while one is loading. A reader who pages back while a page asked
/// for to fill the window is on its way is answered by that page, rather than
/// shown the provider's refusal.
#[test]
fn a_reader_paging_back_during_a_fill_waits_for_the_page_on_its_way() {
    struct Later {
        loading: bool,
        asked: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl Adapter for Later {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::Ready(true),
                    Event::History {
                        items: vec![text("newest", "newest")],
                        has_earlier: true,
                        unfetched: None,
                    },
                ],
                ..Step::default()
            })
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            match command {
                Command::LoadEarlier if self.loading => Err("history is already loading".into()),
                Command::LoadEarlier => {
                    self.loading = true;
                    self.asked.fetch_add(1, Ordering::SeqCst);
                    Ok(Step {
                        events: vec![Event::HistoryLoading(true)],
                        ..Step::default()
                    })
                }
                // Answers the outstanding request.
                Command::Compact => Ok(Step {
                    writes: vec![json!({"page": true})],
                    ..Step::default()
                }),
                _ => Err("unexpected fixture command".into()),
            }
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            self.loading = false;
            Ok(Step {
                events: vec![
                    Event::HistoryLoading(false),
                    Event::History {
                        items: vec![text("older", "older")],
                        has_earlier: false,
                        unfetched: None,
                    },
                ],
                ..Step::default()
            })
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
        followed: false,
    };
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut adapter: Box<dyn Adapter> = Box::new(Later {
        loading: false,
        asked: Arc::clone(&asked),
    });
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    handle.set_visible(true);
    // Reading the one-row window starts a fill.
    until(&handle, |snapshot| snapshot.history_loading);
    handle.command(Command::LoadEarlier).unwrap();
    assert!(handle.snapshot(None).unwrap().error.is_none());
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    handle.command(Command::Compact).unwrap();
    let window = until(&handle, |snapshot| snapshot.items.len() == 2);
    assert_eq!(window.items[0].id, "older");
    assert!(!window.history_loading);
    assert!(window.error.is_none());
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    handle.close().unwrap();
}
/// A provider that answers history later, as Codex does, ends a failed
/// request and then reports its error. A failed page that nobody asked for is
/// not shown and not asked for again; the reader who then asks sees why.
#[test]
fn a_failed_fill_is_not_shown_or_retried_but_the_readers_request_is() {
    struct Failing {
        asked: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl Adapter for Failing {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::Ready(true),
                    Event::History {
                        items: vec![text("newest", "newest")],
                        has_earlier: true,
                        unfetched: None,
                    },
                ],
                ..Step::default()
            })
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            match command {
                Command::LoadEarlier => {
                    self.asked.fetch_add(1, Ordering::SeqCst);
                    Ok(Step {
                        events: vec![Event::HistoryLoading(true)],
                        ..Step::default()
                    })
                }
                // Answers the outstanding request.
                Command::Compact => Ok(Step {
                    writes: vec![json!({"error": true})],
                    ..Step::default()
                }),
                _ => Err("unexpected fixture command".into()),
            }
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::HistoryLoading(false),
                    Event::HistoryError("history refused".into()),
                ],
                ..Step::default()
            })
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
        followed: false,
    };
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut adapter: Box<dyn Adapter> = Box::new(Failing {
        asked: Arc::clone(&asked),
    });
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    handle.set_visible(true);
    // Reading the one-row window starts a fill, which fails.
    until(&handle, |snapshot| snapshot.history_loading);
    handle.command(Command::Compact).unwrap();
    until(&handle, |snapshot| !snapshot.history_loading);
    // Each acknowledged command follows a whole pass of the actor, and
    // reading the window between them would start any retry.
    handle.check_update_readiness().unwrap();
    handle.snapshot(None).unwrap();
    handle.check_update_readiness().unwrap();
    let window = handle.snapshot(None).unwrap();
    assert!(window.error.is_none(), "{:?}", window.error);
    assert!(!window.history_loading);
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    // The reader's own request fails visibly.
    handle.command(Command::LoadEarlier).unwrap();
    assert_eq!(asked.load(Ordering::SeqCst), 2);
    handle.command(Command::Compact).unwrap();
    let window = until(&handle, |snapshot| snapshot.error.is_some());
    assert_eq!(window.error.as_deref(), Some("history refused"));
    handle.close().unwrap();
}

/// A page that takes far more reading than it holds is only read for someone
/// who pages back to it.
#[test]
fn a_window_never_fills_itself_with_a_page_its_adapter_puts_off() {
    ask_for_a_page_put_off(|handle| {
        handle.command(Command::LoadEarlier).unwrap();
        until(handle, |snapshot| snapshot.items.len() == 2);
    });
}

/// Someone waits for what a search asks for, however long it takes to read.
#[test]
fn a_search_has_a_page_read_that_its_adapter_puts_off() {
    ask_for_a_page_put_off(|handle| {
        // As a search does that came to the oldest row: a page put off is no
        // failed one, so it needs no retry.
        let store = || handle.0.store.lock().unwrap();
        let earlier = store().earlier_for_find(true, false);
        assert_eq!(earlier, crate::chat::find::Earlier::Loading);
        handle.check_update_readiness().unwrap();
        until(handle, |_| !store().has_provider_earlier());
    });
}

/// Opens a conversation whose earlier page its adapter puts off, sees that
/// the window doesn't ask for it, and has `ask` do so.
fn ask_for_a_page_put_off(ask: impl FnOnce(&LocalHandle)) {
    struct Long(Arc<std::sync::atomic::AtomicUsize>);
    impl Adapter for Long {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::Ready(true),
                    Event::History {
                        items: vec![text("newest", "newest")],
                        has_earlier: true,
                        unfetched: None,
                    },
                ],
                ..Step::default()
            })
        }
        fn fill_earlier(&mut self) -> Result<Option<Step>, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            if !matches!(command, Command::LoadEarlier) {
                return Err("unexpected fixture command".into());
            }
            Ok(Step {
                events: vec![Event::History {
                    items: vec![text("oldest", "oldest")],
                    has_earlier: false,
                    unfetched: None,
                }],
                ..Step::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Err("unexpected fixture frame".into())
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::History,
        program: "unused-history-reader".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
        followed: false,
    };
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut adapter: Box<dyn Adapter> = Box::new(Long(Arc::clone(&asked)));
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    handle.set_visible(true);
    until(&handle, |_| asked.load(Ordering::SeqCst) == 1);
    // Each acknowledged command follows a whole pass of the actor, and
    // reading the window between them would start another fill.
    for _ in 0..2 {
        handle.check_update_readiness().unwrap();
        let window = handle.snapshot(None).unwrap();
        assert!(window.has_earlier && window.error.is_none());
        assert_eq!(window.items.len(), 1);
    }
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    ask(&handle);
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    handle.close().unwrap();
}

#[test]
fn at_edge_pagination_is_idempotent_without_asking_the_provider_or_failing() {
    struct EdgeFixture {
        has_earlier: bool,
        asked: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl Adapter for EdgeFixture {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::Ready(true),
                    Event::History {
                        items: vec![text("older", "older"), text("newer", "newer")],
                        has_earlier: self.has_earlier,
                        unfetched: None,
                    },
                ],
                ..Step::default()
            })
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            match command {
                Command::LoadEarlier if self.has_earlier => {
                    self.has_earlier = false;
                    Ok(Step {
                        events: vec![Event::History {
                            items: vec![text("oldest", "oldest")],
                            has_earlier: false,
                            unfetched: None,
                        }],
                        ..Step::default()
                    })
                }
                Command::LoadLater => Err("Newer history is served by the transcript cache".into()),
                _ => Err(format!("unexpected provider command: {command:?}")),
            }
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }

    for exited in [false, true] {
        // Already at both edges (has_earlier = false, has_later = false):
        // LoadLater and LoadEarlier both succeed idempotently without replacing
        // the window, setting an error, or asking the provider adapter.
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: None,
            messages: None,
            unset_environment: Default::default(),
            transport: TransportSpec::JsonLines,
            program: if exited {
                if cfg!(target_os = "macos") {
                    "/usr/bin/true"
                } else {
                    "/bin/true"
                }
            } else {
                "/bin/cat"
            }
            .into(),
            arguments: Vec::new(),
            working_directory: std::env::temp_dir(),
            environment: BTreeMap::new(),
        };
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let notifications = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut adapter: Box<dyn Adapter> = Box::new(EdgeFixture {
            has_earlier: false,
            asked: Arc::clone(&asked),
        });
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let notified = Arc::clone(&notifications);
        let handle = LocalHandle::start(spec, adapter, initial, store, None, move |update| {
            if matches!(update, Update::Presentation) {
                notified.fetch_add(1, Ordering::SeqCst);
            }
        })
        .unwrap();
        handle.set_visible(true);
        if exited {
            until(&handle, |snapshot| snapshot.exited && handle.is_completed());
        } else {
            until(&handle, |snapshot| snapshot.ready);
        }
        let before = handle.snapshot(None).unwrap();
        assert!(!before.has_earlier);
        assert!(!before.has_later);
        assert!(before.error.is_none());

        for command in [Command::LoadLater, Command::LoadEarlier] {
            let prev = handle.snapshot(None).unwrap();
            let before_notifications = notifications.load(Ordering::SeqCst);
            handle
                .command(command.clone())
                .unwrap_or_else(|error| panic!("exited={exited} {command:?} failed: {error}"));
            let after = handle.snapshot(None).unwrap();
            assert!(
                after.generation > prev.generation,
                "exited={exited} {command:?} must bump generation so stale UI snapshots refresh"
            );
            assert_eq!(after.items, prev.items);
            assert!(after.error.is_none());
            assert_eq!(
                asked.load(Ordering::SeqCst),
                0,
                "exited={exited} {command:?} at edge must never ask the provider adapter"
            );
            if exited {
                assert!(
                    notifications.load(Ordering::SeqCst) > before_notifications,
                    "exited {command:?} at edge must notify presentation"
                );
            }
        }
        handle.close().unwrap();

        // With provider_earlier = true: live actor still asks the provider
        // adapter once, then becomes an idempotent no-op once exhausted;
        // exited actor still refuses LoadEarlier so the user is asked to resume.
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: None,
            messages: None,
            unset_environment: Default::default(),
            transport: TransportSpec::JsonLines,
            program: if exited {
                if cfg!(target_os = "macos") {
                    "/usr/bin/true"
                } else {
                    "/bin/true"
                }
            } else {
                "/bin/cat"
            }
            .into(),
            arguments: Vec::new(),
            working_directory: std::env::temp_dir(),
            environment: BTreeMap::new(),
        };
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut adapter: Box<dyn Adapter> = Box::new(EdgeFixture {
            has_earlier: true,
            asked: Arc::clone(&asked),
        });
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
        if exited {
            until(&handle, |snapshot| snapshot.exited && handle.is_completed());
            // LoadLater at the live end is still a no-op even when earlier
            // history exists on the provider.
            handle.command(Command::LoadLater).unwrap();
            assert_eq!(asked.load(Ordering::SeqCst), 0);
            // LoadEarlier with uncached provider history still asks to resume.
            assert!(handle.command(Command::LoadEarlier).is_err());
        } else {
            until(&handle, |snapshot| snapshot.ready);
            // Prime the window so store.cached_earlier is computed.
            let initial_snapshot = handle.snapshot(None).unwrap();
            assert!(initial_snapshot.has_earlier);
            // LoadLater at the live end never falls through to the adapter.
            handle.command(Command::LoadLater).unwrap();
            assert_eq!(asked.load(Ordering::SeqCst), 0);
            // LoadEarlier asks the provider when provider_earlier is true.
            handle.command(Command::LoadEarlier).unwrap();
            assert_eq!(asked.load(Ordering::SeqCst), 1);
            let loaded = handle.snapshot(None).unwrap();
            assert!(!loaded.has_earlier);
            assert_eq!(loaded.items[0].id, "oldest");
            // Now at the very start: a racing LoadEarlier is a clean no-op.
            handle.command(Command::LoadEarlier).unwrap();
            assert_eq!(asked.load(Ordering::SeqCst), 1);
            assert!(handle.snapshot(None).unwrap().error.is_none());
        }
        handle.close().unwrap();
    }
}
impl Adapter for Echo {
    fn initialize(&mut self) -> Result<Step, String> {
        Ok(Step {
            suppress_current_notification: false,
            thinking_progress: false,
            detached_turn_content: None,
            execution_without_usage: None,
            execution_capture: None,
            prompt_acknowledgement: None,
            prompt_queued: false,
            follow_ups: Vec::new(),
            held_prompt: None,
            branched: None,
            notification_preview: None,
            released_reservation: None,
            compaction: None,
            history_append: None,
            writes: vec![json!({"text": "hello"})],
            events: Vec::new(),
        })
    }
    fn command(&mut self, command: Command) -> Result<Step, String> {
        if command != Command::Refresh {
            return Err("fixture only supports refresh".into());
        }
        Ok(Step {
            suppress_current_notification: false,
            thinking_progress: false,
            detached_turn_content: None,
            execution_without_usage: None,
            execution_capture: None,
            prompt_acknowledgement: None,
            prompt_queued: false,
            follow_ups: Vec::new(),
            held_prompt: None,
            branched: None,
            notification_preview: None,
            released_reservation: None,
            compaction: None,
            history_append: None,
            writes: vec![json!({"text": " world"})],
            events: Vec::new(),
        })
    }
    fn receive(&mut self, frame: Value) -> Result<Step, String> {
        Ok(Step {
            suppress_current_notification: false,
            thinking_progress: false,
            detached_turn_content: None,
            execution_without_usage: None,
            execution_capture: None,
            prompt_acknowledgement: None,
            prompt_queued: false,
            follow_ups: Vec::new(),
            held_prompt: None,
            branched: None,
            notification_preview: None,
            released_reservation: None,
            compaction: None,
            history_append: None,
            writes: Vec::new(),
            events: vec![Event::TextDelta {
                id: "echo".into(),
                role: Role::Assistant,
                thinking: false,
                delta: frame["text"].as_str().ok_or("missing echo text")?.into(),
            }],
        })
    }
}
fn until(handle: &LocalHandle, predicate: impl Fn(&Snapshot) -> bool) -> Snapshot {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = handle.snapshot(None).unwrap();
        if predicate(&snapshot) {
            return snapshot;
        }
        assert!(Instant::now() < deadline, "fixture timed out: {snapshot:?}");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn actor_publishes_completion_only_after_the_entire_frame_and_late_children() {
    struct CompletionFixture(usize);
    impl Adapter for CompletionFixture {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true)],
                ..Step::default()
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            self.0 += 1;
            let child = |status| Event::Subagent {
                model: None,
                waiting: None,
                detail: None,
                id: "late-child".into(),
                kind: "test".into(),
                description: "Work".into(),
                status: Some(status),
                background: Some(true),
            };
            let events = match self.0 {
                1 => vec![
                    Event::TurnStarted,
                    Event::TurnSettled,
                    Event::Status {
                        busy: false,
                        detail: "Idle".into(),
                    },
                    child(crate::chat::ToolStatus::Running),
                ],
                2 | 5 => vec![child(crate::chat::ToolStatus::Succeeded)],
                3 => vec![Event::Ready(true)],
                4 => vec![child(crate::chat::ToolStatus::Running)],
                _ => unreachable!(),
            };
            Ok(Step {
                events,
                ..Step::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let mut adapter: Box<dyn Adapter> = Box::new(CompletionFixture(0));
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| snapshot.ready);
    handle.command(Command::Refresh).unwrap();
    let working = handle.snapshot(None).unwrap();
    assert!(working.is_working());
    assert_eq!(working.finished_at, None);
    handle.command(Command::Refresh).unwrap();
    let first = handle.snapshot(None).unwrap().finished_at.unwrap();
    handle.command(Command::Refresh).unwrap();
    assert_eq!(handle.snapshot(None).unwrap().finished_at, Some(first));
    handle.command(Command::Refresh).unwrap();
    assert_eq!(handle.snapshot(None).unwrap().finished_at, None);
    handle.command(Command::Refresh).unwrap();
    assert!(handle.snapshot(None).unwrap().finished_at.unwrap() >= first);
    handle.close().unwrap();
}

fn numbered_message(n: usize) -> crate::chat::Item {
    crate::chat::Item {
        id: format!("message-{n}"),
        role: crate::chat::Role::Assistant,
        content: crate::chat::ItemContent::Text {
            text: format!("Message {n}"),
            thinking: false,
            phase: Default::default(),
        },
        started_at: None,
        at: None,
    }
}

/// A chat of 300 messages whose provider does nothing.
fn idle_chat_of_300_messages() -> LocalHandle {
    struct Idle;
    impl Adapter for Idle {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step {
        events: vec![
            Event::History {
                items: (0..300).map(numbered_message).collect(),
                has_earlier: false,
                unfetched: None,
            },
            Event::Ready(true),
        ],
        ..Step::default()
    };
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(Idle), initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| {
        snapshot.ready && snapshot.items.len() == store::WINDOW_ITEMS
    });
    handle
}

#[test]
fn reading_the_newest_messages_leaves_readers_their_window_and_its_updates() {
    use crate::terminal_ipc::ServerResponse;
    let handle = idle_chat_of_300_messages();
    let chat = crate::model::TerminalId::new();
    handle.command(Command::Seek { index: 50 }).unwrap();
    let Some(ServerResponse::ChatSnapshot {
        snapshot: Some(held),
        ..
    }) = handle.presentation(chat, None)
    else {
        panic!("the reader is shown their window");
    };
    assert!(held.has_later);

    let newest = handle.newest().unwrap();
    assert_eq!(newest.items.last().unwrap().id, "message-299");
    assert!(!newest.has_later);
    assert_eq!(newest.generation, held.generation);
    assert!(
        handle.presentation(chat, Some(held.generation)).is_none(),
        "nothing changed for the reader"
    );

    // A message arrives, and is read at the conversation's end first.
    handle
        .0
        .store
        .lock()
        .unwrap()
        .apply(Event::Item(numbered_message(300)))
        .unwrap();
    handle.0.state.lock().unwrap().generation += 1;
    let newest = handle.newest().unwrap();
    assert_eq!(newest.items.last().unwrap().id, "message-300");
    let Some(ServerResponse::ChatUpdate { update, .. }) =
        handle.presentation(chat, Some(held.generation))
    else {
        panic!("the reader is still sent only what changed");
    };
    assert_eq!(update.base_generation, held.generation);
    assert!(update.metadata.has_later);
    assert_eq!(
        update.order,
        held.items
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>()
    );
    handle.close().unwrap();
}

/// A phone reads the shared window while that follows the newest messages,
/// and one of its own while a desktop has it elsewhere. What it is sent as a
/// change is always based on what it was last sent of the shared window.
#[test]
fn a_reader_between_the_shared_window_and_its_own_is_never_sent_a_change_to_the_other() {
    use crate::chat::{
        find::Earlier,
        own_window::{Ask, Scope},
    };
    use crate::terminal_ipc::ServerResponse;
    let handle = idle_chat_of_300_messages();
    let chat = crate::model::TerminalId::new();
    let ask = |after, rows| Ask {
        chat,
        rows,
        from: None,
        before: None,
        after,
        more: false,
        held: None,
    };
    let arrives = |n| {
        handle
            .0
            .store
            .lock()
            .unwrap()
            .apply(Event::Item(numbered_message(n)))
            .unwrap();
        handle.0.state.lock().unwrap().generation += 1;
    };
    let whole = |response| match response {
        ServerResponse::ChatSnapshot {
            snapshot: Some(snapshot),
            ..
        } => snapshot,
        _ => panic!("a whole window"),
    };
    let last = |snapshot: &crate::chat::Snapshot| snapshot.items.last().unwrap().id.clone();
    let own = |scope| {
        matches!(
            scope,
            Scope::Own {
                full: false,
                earlier: Earlier::None,
                ..
            }
        )
    };

    let (scope, response) = handle.own_window(&ask(None, 128)).unwrap();
    assert_eq!(scope, Scope::Shared);
    let held = whole(response);
    assert_eq!(last(&held), "message-299");
    arrives(300);
    let (scope, response) = handle.own_window(&ask(Some(held.generation), 128)).unwrap();
    assert_eq!(scope, Scope::Shared);
    let ServerResponse::ChatUpdate { update, .. } = response else {
        panic!("only what changed");
    };
    let held = update.apply(&held).unwrap();
    assert_eq!(last(&held), "message-300");
    let (scope, response) = handle.own_window(&ask(Some(held.generation), 128)).unwrap();
    assert_eq!(scope, Scope::Shared);
    assert!(matches!(
        response,
        ServerResponse::ChatSnapshot { snapshot: None, .. }
    ));

    // More rows than the shared window holds come from one of its own.
    let (scope, response) = handle.own_window(&ask(Some(held.generation), 256)).unwrap();
    assert!(own(scope));
    assert_eq!(whole(response).items.len(), 256);

    // A desktop goes elsewhere, and is sent changes to what it shows.
    handle.command(Command::Seek { index: 50 }).unwrap();
    let desktop = whole(handle.presentation(chat, None).unwrap());
    assert!(desktop.has_later);
    arrives(301);
    let (scope, response) = handle
        .own_window(&ask(Some(desktop.generation), 128))
        .unwrap();
    assert!(own(scope));
    let mine = whole(response);
    assert_eq!(last(&mine), "message-301");
    assert_eq!(mine.items.len(), store::WINDOW_ITEMS);
    let Some(ServerResponse::ChatUpdate { update, .. }) =
        handle.presentation(chat, Some(desktop.generation))
    else {
        panic!("the desktop is still sent only what changed");
    };
    assert!(update.metadata.has_later);

    // Back at the newest messages, the shared window is read whole first by
    // a reader who holds one of its own.
    handle.0.store.lock().unwrap().latest();
    handle.0.state.lock().unwrap().generation += 1;
    arrives(302);
    let (scope, response) = handle.own_window(&ask(None, 128)).unwrap();
    assert_eq!(scope, Scope::Shared);
    assert_eq!(last(&whole(response)), "message-302");
    handle.close().unwrap();
}

/// A desktop notification never names its conversation with the words of
/// a prompt cagents or another agent sent: a sealed message is named by its
/// sender, as the transcript shows it, and cagents carrying on after an
/// update keeps the name the turn before it had.
#[test]
fn notification_names_a_turn_another_agent_or_cagents_began_as_the_transcript_does() {
    use crate::agent_execution::mailbox::{Message, Party, Seal, State};
    struct Turns(Vec<String>);
    impl Adapter for Turns {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true)],
                ..Default::default()
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            let prompt = self.0.remove(0);
            Ok(Step {
                events: vec![
                    Event::Item(Item {
                        id: format!("prompt-{}", self.0.len()),
                        role: Role::User,
                        at: None,
                        started_at: None,
                        content: ItemContent::Text {
                            text: prompt,
                            thinking: false,
                            phase: Default::default(),
                        },
                    }),
                    Event::TurnStarted,
                    Event::TurnFinished {
                        key: Some(format!("turn-{}", self.0.len())),
                        outcome: crate::notifications::Kind::Succeeded,
                    },
                ],
                ..Default::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let seal = Seal::new([7; 32]);
    let framed = seal.seal(
        &Message {
            id: crate::model::MessageId::new(),
            from: Party {
                lineage: None,
                session: Some(crate::model::TerminalId::new()),
                title: Some("tester".into()),
                device: None,
            },
            to: Party::user(),
            reply_to: None,
            body: "All 40 tests pass on the branch.".into(),
            wait_until_ms: None,
            state: State::Pending,
            created_ms: 0,
        },
        0,
    );
    let directory = tempfile::tempdir().unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: Some(Arc::new(seal.recognizer())),
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: vec![],
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let mut adapter: Box<dyn Adapter> = Box::new(Turns(vec![
        framed,
        crate::chat::CONTINUE_AFTER_UPDATE.into(),
    ]));
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let (updates, receiver) = crossbeam_channel::unbounded();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, move |update| {
        let _ = updates.send(update);
    })
    .unwrap();
    until(&handle, |snapshot| snapshot.ready);
    // What each finished turn sent: the desktop, phone and attention journal
    // all take this content.
    let sent = |receiver: &crossbeam_channel::Receiver<Update>| {
        receiver
            .try_iter()
            .filter_map(|update| match update {
                Update::AttentionContext { content, .. } => content,
                _ => None,
            })
            .map(|content| content.conversation)
            .collect::<Vec<_>>()
    };

    handle.command(Command::Refresh).unwrap();
    let message = sent(&receiver);
    assert_eq!(message.len(), 1, "{message:?}");
    assert!(message[0].starts_with("Message from tester"), "{message:?}");
    assert!(!message[0].contains("[cagents"), "{message:?}");

    // Cagents carrying on keeps that name rather than quoting its prompt.
    handle.command(Command::Refresh).unwrap();
    assert_eq!(sent(&receiver), message);
    handle.close().unwrap();
}

#[test]
fn a_turn_a_usage_limit_ended_is_told_as_out_of_usage() {
    struct Fails(Vec<&'static str>);
    impl Adapter for Fails {
        fn provider(&self) -> Option<crate::agent::Provider> {
            Some(crate::agent::Provider::Claude)
        }
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true)],
                ..Default::default()
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            let code = self.0.remove(0);
            Ok(Step {
                events: vec![
                    Event::TurnStarted,
                    Event::Error {
                        message: crate::chat::failure::claude_error_report(code, "Slow down"),
                        fatal: false,
                    },
                    Event::TurnFinished {
                        key: Some(code.into()),
                        outcome: crate::notifications::Kind::Failed,
                    },
                ],
                ..Default::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: vec![],
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let mut adapter: Box<dyn Adapter> = Box::new(Fails(vec!["rate_limit", "server_error"]));
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let (updates, receiver) = crossbeam_channel::unbounded();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, move |update| {
        let _ = updates.send(update);
    })
    .unwrap();
    until(&handle, |snapshot| snapshot.ready);
    for out_of_usage in [true, false] {
        handle.command(Command::Refresh).unwrap();
        let told = receiver
            .try_iter()
            .filter_map(|update| match update {
                Update::AttentionContext {
                    evidence,
                    content: Some(content),
                } => Some((evidence.out_of_usage(), content.preview)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(told, [(out_of_usage, "Slow down".to_owned())]);
    }
    handle.close().unwrap();
}

#[test]
fn notification_preview_uses_live_store_events_without_paging_or_tool_output() {
    struct NotificationFixture(usize);
    impl Adapter for NotificationFixture {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true)],
                ..Default::default()
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            self.0 += 1;
            let events = match self.0 {
                1 => vec![
                    Event::Session {
                        id: "notification-fixture".into(),
                        title: Some("Repair authentication".into()),
                    },
                    Event::TurnStarted,
                    Event::Item(Item {
                        id: "tool".into(),
                        role: Role::Assistant,
                        at: None,
                        started_at: None,
                        content: ItemContent::Tool {
                            name: "test".into(),
                            input: "private arguments".into(),
                            output: "raw-tool-garbage".repeat(10000),
                            status: ToolStatus::Succeeded,
                        },
                    }),
                    Event::TextDelta {
                        id: "answer".into(),
                        role: Role::Assistant,
                        thinking: false,
                        delta: format!(
                            "## Done\nRepaired authentication.\n```sh\nraw-code-garbage\n```\nAll tests passed. {}",
                            "More result. ".repeat(10000)
                        ),
                    },
                    Event::TurnFinished {
                        key: Some("one".into()),
                        outcome: crate::notifications::Kind::Succeeded,
                    },
                ],
                2 => vec![Event::History {
                    items: vec![text("old", "Historical answer must not notify")],
                    has_earlier: false,
                    unfetched: None,
                }],
                3 => vec![Event::Request(super::super::Request {
                    kind: super::super::RequestKind::Question,
                    id: "question".into(),
                    title: "Migration strategy".into(),
                    description: "Choose the migration strategy?".into(),
                    fields: vec![super::super::Field {
                        id: "secret".into(),
                        label: "Secret".into(),
                        description: String::new(),
                        choices: vec![],
                        multiple: false,
                        secret: true,
                        initial: "fixture-secret".into(),
                        choices_only: false,
                    }],
                    actions: vec![],
                    subject: None,
                })],
                4 => vec![
                    Event::RequestResolved {
                        id: "question".into(),
                    },
                    Event::TurnStarted,
                    Event::Item(Item {
                        id: "long-command".into(),
                        role: Role::Assistant,
                        at: None,
                        started_at: None,
                        content: ItemContent::Command {
                            label: "Long command label ".repeat(1000),
                            command: "private arguments".into(),
                            working_directory: String::new(),
                            action: super::super::CommandAction::Run,
                            status: ToolStatus::Succeeded,
                            exit_code: Some(0),
                            duration_ms: None,
                            output: "raw output".into(),
                        },
                    }),
                    Event::TurnFinished {
                        key: Some("two".into()),
                        outcome: crate::notifications::Kind::Succeeded,
                    },
                ],
                _ => return Err("fixture exhausted".into()),
            };
            Ok(Step {
                events,
                ..Default::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: vec![],
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let mut adapter: Box<dyn Adapter> = Box::new(NotificationFixture(0));
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| snapshot.ready);
    handle.command(Command::Refresh).unwrap();
    let response = handle.notification_content(crate::notifications::Kind::Succeeded);
    assert_eq!(response.conversation, "Repair authentication");
    assert!(
        response
            .preview
            .starts_with("Done Repaired authentication. All tests passed.")
    );
    assert!(!response.preview.contains("garbage"));
    assert!(response.preview.chars().count() <= crate::notifications::presentation::PREVIEW_LIMIT);
    handle.command(Command::Refresh).unwrap();
    assert_eq!(
        handle.notification_content(crate::notifications::Kind::Succeeded),
        response
    );
    handle.command(Command::Refresh).unwrap();
    let waiting = handle.notification_content(crate::notifications::Kind::Waiting);
    assert_eq!(
        waiting.request,
        Some(crate::notifications::RequestType::Question)
    );
    assert_eq!(waiting.preview, "Choose the migration strategy?");
    assert!(!waiting.preview.contains("fixture-secret"));
    handle.command(Command::Refresh).unwrap();
    let content = handle.notification_content(crate::notifications::Kind::Succeeded);
    assert!(
        content
            .preview
            .starts_with("Command completed: Long command label")
    );
    assert!(content.preview.chars().count() <= crate::notifications::presentation::PREVIEW_LIMIT);
    let mut event = crate::notifications::Event::session(
        crate::model::TerminalId::new(),
        crate::agent::Provider::Codex,
        directory.path().into(),
        crate::notifications::Evidence {
            key: "long-command".into(),
            kind: crate::notifications::Kind::Succeeded,
        },
    );
    event.content = Some(content);
    event.validate().unwrap();
    assert!(
        !crate::notifications::presentation::message(&event, false)
            .body
            .contains("Long command")
    );
    handle.close().unwrap();
}

#[test]
fn notification_waiting_context_revises_without_an_activity_transition() {
    struct Requests(usize);
    impl Adapter for Requests {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true)],
                ..Default::default()
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            self.0 += 1;
            let request = |id: &str, description: &str| {
                Event::Request(super::super::Request {
                    kind: super::super::RequestKind::Question,
                    id: id.into(),
                    title: "Question".into(),
                    description: description.into(),
                    fields: vec![],
                    actions: vec![],
                    subject: None,
                })
            };
            let events = match self.0 {
                1 => vec![
                    Event::TurnStarted,
                    request("a", "First question?"),
                    request("b", "Second question?"),
                ],
                2 => vec![Event::RequestResolved { id: "a".into() }],
                3 => vec![request("b", "Updated second question?")],
                4 => vec![Event::Status {
                    busy: false,
                    detail: "Unrelated metadata".into(),
                }],
                _ => return Err("fixture exhausted".into()),
            };
            Ok(Step {
                events,
                ..Default::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: vec![],
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let mut adapter: Box<dyn Adapter> = Box::new(Requests(0));
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let (send, receive) = crossbeam_channel::bounded(8);
    let handle = LocalHandle::start(spec, adapter, initial, store, None, move |update| {
        if let Update::AttentionContext { evidence, .. } = update {
            let _ = send.try_send(evidence);
        }
    })
    .unwrap();
    until(&handle, |snapshot| snapshot.ready);
    let mut keys = Vec::new();
    for expected in [
        "First question?",
        "Second question?",
        "Updated second question?",
    ] {
        handle.command(Command::Refresh).unwrap();
        let evidence = receive.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(evidence.kind, crate::notifications::Kind::Waiting);
        assert_eq!(handle.notification_content(evidence.kind).preview, expected);
        assert_eq!(
            handle.snapshot(None).unwrap().activity(),
            ActivityState::Question
        );
        keys.push(evidence.key);
    }
    assert!(keys[0] != keys[1] && keys[1] != keys[2]);
    handle.command(Command::Refresh).unwrap();
    assert!(
        receive.try_recv().is_err(),
        "unrelated metadata must not repeat an actionable alert"
    );
    handle.close().unwrap();
}

/// The conversation knows what its provider has yet to record, and no reader
/// is sent anything for it.
#[test]
fn what_the_provider_has_yet_to_record_is_known_and_shown_to_nobody() {
    #[derive(Default)]
    struct Steered(Vec<crate::chat::QueuedMessage>);
    impl Adapter for Steered {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true)],
                ..Step::default()
            })
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            Ok(match command {
                Command::Prompt { text, .. } => {
                    self.0
                        .push(crate::chat::QueuedMessage::new("steer".into(), text));
                    Step::default()
                }
                Command::Interrupt => turn_ended(),
                _ => Step::default(),
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn unread_prompts(&self) -> crate::chat::UnreadPrompts {
            crate::chat::UnreadPrompts::Known(self.0.clone())
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut adapter: Box<dyn Adapter> = Box::new(Steered::default());
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| snapshot.ready);
    let before = serde_json::to_value(handle.snapshot(None).unwrap()).unwrap();
    handle
        .command(Command::Prompt {
            text: "don't push".into(),
            attachments: Vec::new(),
            mode: crate::chat::PromptMode::Steer,
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let (steered, words) = loop {
        let newest = handle.newest().unwrap();
        if let crate::chat::UnreadPrompts::Known(unread) = &newest.unread_prompts
            && let Some(first) = unread.first()
        {
            let words = first.text.clone();
            break (newest, words);
        }
        assert!(Instant::now() < deadline, "the message is not known");
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(words, "don't push");
    let shown = serde_json::to_value(&steered).unwrap();
    assert_eq!(shown["queued_messages"], before["queued_messages"]);
    assert!(shown.get("unread_prompts").is_none());
    handle.close().unwrap();
}

/// The snapshot says the provider is compacting for as long as its adapter
/// does, read after each step however the compaction ends, and a reader
/// patched incrementally or attached afresh sees the same.
#[test]
fn snapshot_compaction_follows_the_adapter() {
    struct Compacting(bool);
    impl Adapter for Compacting {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true)],
                ..Step::default()
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            // Each command starts or ends a compaction, which no event
            // reports: the actor asks the adapter.
            self.0 = !self.0;
            Ok(Step::default())
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn compacting(&self) -> bool {
            self.0
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut adapter: Box<dyn Adapter> = Box::new(Compacting(false));
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    let baseline = until(&handle, |snapshot| snapshot.ready);
    assert!(!baseline.compacting);
    handle.command(Command::Refresh).unwrap();
    let compacting = until(&handle, |snapshot| snapshot.compacting);
    assert!(compacting.generation > baseline.generation);
    // A reader that had the baseline is patched or sent the whole
    // snapshot, as the actor chooses; either way it reads the compaction.
    let caught_up =
        match handle.presentation(crate::model::TerminalId::new(), Some(baseline.generation)) {
            Some(crate::terminal_ipc::ServerResponse::ChatUpdate { update, .. }) => {
                update.apply(&baseline).unwrap()
            }
            Some(crate::terminal_ipc::ServerResponse::ChatSnapshot {
                snapshot: Some(snapshot),
                ..
            }) => snapshot,
            other => panic!("expected a presentation, got {other:?}"),
        };
    assert!(caught_up.compacting);
    let Some(crate::terminal_ipc::ServerResponse::ChatSnapshot {
        snapshot: Some(attached),
        ..
    }) = handle.presentation(crate::model::TerminalId::new(), None)
    else {
        panic!("expected a snapshot for a pane attaching afresh");
    };
    assert!(attached.compacting);
    handle.command(Command::Refresh).unwrap();
    until(&handle, |snapshot| !snapshot.compacting);
}

/// A provider that exits is compacting nothing, whatever it last said.
#[test]
fn an_exit_ends_a_compaction() {
    let mut state = Snapshot {
        compacting: true,
        ..Snapshot::default()
    };
    let mut indices = BTreeMap::new();
    apply_event(&mut state, &mut indices, Event::Exited { code: None });
    assert!(!state.compacting);
}

#[test]
fn presentation_serves_multiple_readers_and_resyncs_missed_revisions() {
    struct Updates;
    impl Adapter for Updates {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::Item(text("fixed", &"x".repeat(128 * 1024))),
                    Event::Item(text("live", "hello")),
                    Event::Ready(true),
                ],
                ..Step::default()
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::TextDelta {
                    id: "live".into(),
                    role: Role::Assistant,
                    thinking: false,
                    delta: " world".into(),
                }],
                ..Step::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut adapter: Box<dyn Adapter> = Box::new(Updates);
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    let baseline = until(&handle, |snapshot| snapshot.ready);
    let fixed = baseline.items[0].clone();
    let id = crate::model::TerminalId::new();
    handle.command(Command::Refresh).unwrap();
    let Some(crate::terminal_ipc::ServerResponse::ChatUpdate { update, .. }) =
        handle.presentation(id, Some(baseline.generation))
    else {
        panic!("expected incremental update");
    };
    assert!(postcard::to_stdvec(&update).unwrap().len() < 4096);
    let first = update.clone().apply(&baseline).unwrap();
    assert!(
        Arc::ptr_eq(&fixed, &first.items[0]),
        "unchanged payload is shared across snapshots"
    );
    // A console/full-snapshot reader at the same revision must not
    // erase the incremental patch another subscriber is about to read.
    assert_eq!(handle.snapshot(None).unwrap().generation, first.generation);
    let Some(crate::terminal_ipc::ServerResponse::ChatUpdate {
        update: mut second, ..
    }) = handle.presentation(id, Some(baseline.generation))
    else {
        panic!("second reader lost its update");
    };
    // The transcript patch is retained; its source clock is freshly
    // sampled for each reader, including readers of cached revisions.
    assert!(update.metadata.sampled_at.is_some());
    assert!(second.metadata.sampled_at.is_some());
    second.metadata.sampled_at = update.metadata.sampled_at;
    assert_eq!(update, second);
    handle.command(Command::Refresh).unwrap();
    assert!(matches!(
        handle.presentation(id, Some(baseline.generation)),
        Some(crate::terminal_ipc::ServerResponse::ChatSnapshot {
            snapshot: Some(_),
            ..
        })
    ));
    assert!(matches!(
        handle.presentation(id, None),
        Some(crate::terminal_ipc::ServerResponse::ChatSnapshot {
            snapshot: Some(_),
            ..
        })
    ));
    handle.close().unwrap();
}

#[test]
fn native_child_receives_only_the_preserved_source_environment() {
    let environment = BTreeMap::from([
        ("HOME".into(), "/source-account".into()),
        ("ANTHROPIC_API_KEY".into(), "explicit-fixture-key".into()),
        ("LC_ALL".into(), "C.UTF-8".into()),
    ]);
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/usr/bin/python3".into(),
        arguments: vec!["-c".into(), "import json,os,sys; sys.stdin.readline(); print(json.dumps({'text':json.dumps(dict(os.environ))}),flush=True); sys.stdin.read()".into()],
        working_directory: std::env::temp_dir(),
        environment: environment.clone(),
    };
    // The Command Line Tools Python launcher may set SDK variables before
    // invoking Python. Measure its output from the same exact clean input.
    #[cfg(target_os = "macos")]
    let environment = {
        let output = std::process::Command::new(&spec.program)
            .args(["-c", "import json,os; print(json.dumps(dict(os.environ)))"])
            .current_dir(&spec.working_directory)
            .env_clear()
            .envs(&environment)
            .output()
            .unwrap();
        assert!(output.status.success());
        serde_json::from_slice::<BTreeMap<String, String>>(&output.stdout).unwrap()
    };
    let mut adapter: Box<dyn Adapter> = Box::new(Echo);
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    let snapshot = until(&handle, |snapshot| !snapshot.items.is_empty());
    let ItemContent::Text { text, .. } = &snapshot.items[0].content else {
        panic!("environment fixture did not return text");
    };
    assert_eq!(
        serde_json::from_str::<BTreeMap<String, String>>(text).unwrap(),
        environment
    );
    handle.close().unwrap();
}
#[test]
fn selected_account_removals_win_at_the_native_child_boundary() {
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        transport: TransportSpec::JsonLines,
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "read line; [ -z \"${ANTHROPIC_API_KEY+x}\" ] && [ \"$CLAUDE_CONFIG_DIR\" = /selected ] && printf '%s\\n' '{\"text\":\"isolated\"}'; cat >/dev/null".into()],
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::from([
            ("ANTHROPIC_API_KEY".into(), "fixture-merged-credential".into()),
            ("CLAUDE_CONFIG_DIR".into(), "/selected".into()),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ]),
        unset_environment: ["ANTHROPIC_API_KEY".into()].into(),
    };
    let mut adapter: Box<dyn Adapter> = Box::new(Echo);
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    let snapshot = until(&handle, |snapshot| !snapshot.items.is_empty());
    assert!(
        matches!(&snapshot.items[0].content, ItemContent::Text { text, .. } if text == "isolated")
    );
    assert!(
        !handle
            .execution_environment()
            .0
            .contains_key("ANTHROPIC_API_KEY")
    );
    handle.close().unwrap();
}

#[test]
fn legacy_managed_recipe_removes_daemon_credentials_when_restarted() {
    const CHILD: &str = "CAGENTS_LEGACY_ACCOUNT_ENV_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let directory = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "chat::runtime::tests::legacy_managed_recipe_removes_daemon_credentials_when_restarted", "--nocapture"])
            .env_clear().env(CHILD, "1").env("HOME", directory.path())
            .env("XDG_DATA_HOME", directory.path().join("data"))
            .env("PATH", "/usr/bin:/bin").env("ANTHROPIC_API_KEY", "daemon-fixture")
            .status().unwrap().success());
        return;
    }
    let home = crate::instance::project_dirs()
        .unwrap()
        .data_dir()
        .join("accounts/claude/12345678-1234-4234-8234-123456789abc");
    crate::account::registry::Store::installation()
        .unwrap()
        .update(|registry| {
            registry.begin(
                crate::agent::Provider::Claude,
                uuid::Uuid::parse_str("12345678-1234-4234-8234-123456789abc").unwrap(),
                1,
            );
        })
        .unwrap();
    let legacy = serde_json::json!({
        "program": "/bin/sh",
        "arguments": ["-c", "read line; [ -z \"${ANTHROPIC_API_KEY+x}\" ] && printf '%s\\n' '{\"text\":\"isolated\"}'; cat >/dev/null"],
        "working_directory": std::env::temp_dir(),
        "environment": {"CLAUDE_CONFIG_DIR": home}
    });
    let recipe: crate::model::LaunchRecipe = serde_json::from_value(legacy).unwrap();
    assert!(
        recipe.unset_environment.is_empty(),
        "fixture must predate explicit policy"
    );
    let mut spec = ProcessSpec::from(&recipe);
    spec.environment = crate::model::agent_recovery::fresh_native_environment(
        crate::agent::Provider::Claude,
        false,
    );
    spec.environment.extend(recipe.environment.clone());
    let mut adapter: Box<dyn Adapter> = Box::new(Echo);
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    let snapshot = until(&handle, |snapshot| !snapshot.items.is_empty());
    assert!(
        matches!(&snapshot.items[0].content, ItemContent::Text { text, .. } if text == "isolated")
    );
    assert_eq!(
        handle.execution_environment().0["CLAUDE_CONFIG_DIR"],
        home.to_str().unwrap()
    );
    assert!(
        !handle
            .execution_environment()
            .0
            .contains_key("ANTHROPIC_API_KEY")
    );
    assert!(
        recipe.unset_environment.is_empty(),
        "spawn must not rewrite live descriptor evidence"
    );
    handle.close().unwrap();
}
#[test]
fn owned_listener_startup_failure_is_reported_and_releases_its_private_directory() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("server").join("control.sock");
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::OwnedUnixWebSocket {
            socket: socket.clone(),
        },
        program: "/usr/bin/false".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step::default();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(Echo), initial, store, None, |_| {}).unwrap();
    let snapshot = until(&handle, |snapshot| snapshot.exited);
    assert!(
        snapshot
            .error
            .as_deref()
            .unwrap()
            .contains("before opening its local socket")
    );
    let _ = handle.close();
    drop(handle);
    assert!(!socket.parent().unwrap().exists());
}
#[test]
fn an_account_report_reaches_the_surfaces_without_touching_the_conversation() {
    struct Reporter;
    impl Adapter for Reporter {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                suppress_current_notification: false,
                thinking_progress: false,
                detached_turn_content: None,
                execution_without_usage: None,
                execution_capture: None,
                prompt_acknowledgement: None,
                prompt_queued: false,
                follow_ups: Vec::new(),
                held_prompt: None,
                branched: None,
                notification_preview: None,
                released_reservation: None,
                compaction: None,
                history_append: None,
                writes: vec![json!({})],
                events: Vec::new(),
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Err("fixture takes no commands".into())
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step {
                suppress_current_notification: false,
                thinking_progress: false,
                detached_turn_content: None,
                execution_without_usage: None,
                execution_capture: None,
                prompt_acknowledgement: None,
                prompt_queued: false,
                follow_ups: Vec::new(),
                held_prompt: None,
                branched: None,
                notification_preview: None,
                released_reservation: None,
                compaction: None,
                history_append: None,
                writes: Vec::new(),
                events: vec![Event::AccountUsage(report())],
            })
        }
    }
    fn report() -> LiveReport {
        LiveReport::Claude(crate::account::claude::LiveUpdate {
            windows: Vec::new(),
            status: None,
        })
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut adapter: Box<dyn Adapter> = Box::new(Reporter);
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let generation = |handle: &LocalHandle| {
        handle
            .0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .generation
    };
    let (notify, notified) = crossbeam_channel::bounded(8);
    let handle = LocalHandle::start(spec, adapter, initial, store, None, move |update| {
        let _ = notify.try_send(update);
    })
    .unwrap();
    let before = generation(&handle);
    let Update::AccountUsage {
        report: reported,
        observed_at,
    } = notified.recv_timeout(Duration::from_secs(2)).unwrap()
    else {
        panic!("the report was not forwarded");
    };
    assert_eq!(reported, report());
    assert!(observed_at > 0);
    // Neither the pane nor its snapshot learns of it: a report is not
    // output an offscreen conversation would have to be read for.
    assert!(notified.recv_timeout(Duration::from_millis(200)).is_err());
    assert_eq!(generation(&handle), before);
    assert!(handle.snapshot(None).unwrap().items.is_empty());
    handle.close().unwrap();
}
/// A side question's answer, or its refusal, is its asker's alone: the
/// surfaces get the answer, and the conversation's snapshot, error and
/// transcript never learn of either.
#[test]
fn a_side_answer_reaches_the_surfaces_without_touching_the_conversation() {
    struct Answerer;
    impl Adapter for Answerer {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            let Command::SideQuestion(question) = command else {
                return Err("fixture takes only side questions".into());
            };
            if question.id == "refused" {
                return Err("Side questions are unavailable".into());
            }
            Ok(Step {
                events: vec![Event::SideAnswer(crate::chat::SideAnswer::answered(
                    question.id,
                    "the answer",
                ))],
                ..Step::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut adapter: Box<dyn Adapter> = Box::new(Answerer);
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let (notify, notified) = crossbeam_channel::unbounded();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, move |update| {
        let _ = notify.send(update);
    })
    .unwrap();
    let ask = |id: &str| {
        Command::SideQuestion(crate::chat::SideQuestion {
            id: id.into(),
            question: "why?".into(),
            history: Vec::new(),
        })
    };
    let before = handle.snapshot(None).unwrap();
    while notified.recv_timeout(Duration::from_millis(200)).is_ok() {}
    handle.command(ask("answered")).unwrap();
    let mut answered = None;
    while let Ok(update) = notified.recv_timeout(Duration::from_secs(2)) {
        match update {
            Update::SideAnswer(answer) => {
                answered = Some(answer);
                break;
            }
            Update::Presentation | Update::Observed { .. } => {
                panic!("a side answer must not present the conversation")
            }
            _ => {}
        }
    }
    assert_eq!(
        answered,
        Some(crate::chat::SideAnswer::answered("answered", "the answer"))
    );
    assert!(handle.command(ask("refused")).is_err());
    let after = handle.snapshot(None).unwrap();
    assert_eq!(after.generation, before.generation);
    assert!(after.items.is_empty());
    assert!(after.error.is_none());
    handle.close().unwrap();
}
/// Each step that learns addresses publishes the full first-observed map,
/// independently of the snapshot layout older peers share.
#[test]
fn agent_addresses_publish_once_per_step_and_keep_the_first_observation() {
    fn address(address: &str, subagent: &str) -> Event {
        Event::AgentAddress(AgentAddress {
            address: address.into(),
            subagent: subagent.into(),
        })
    }
    struct Addresser;
    impl Adapter for Addresser {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                suppress_current_notification: false,
                thinking_progress: false,
                detached_turn_content: None,
                execution_without_usage: None,
                execution_capture: None,
                prompt_acknowledgement: None,
                prompt_queued: false,
                follow_ups: Vec::new(),
                held_prompt: None,
                branched: None,
                notification_preview: None,
                released_reservation: None,
                compaction: None,
                history_append: None,
                writes: vec![json!({}), json!({})],
                // As a reopened history says of the agents it started.
                events: vec![
                    address("a1892b93e88999a7d", "toolu_relocate"),
                    address("a1892b93e88999a7d", "toolu_relocated_again"),
                    address("a2a2a2a2a2a2a2a2a", "toolu_inspect"),
                ],
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Err("fixture takes no commands".into())
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step {
                suppress_current_notification: false,
                thinking_progress: false,
                detached_turn_content: None,
                execution_without_usage: None,
                execution_capture: None,
                prompt_acknowledgement: None,
                prompt_queued: false,
                follow_ups: Vec::new(),
                held_prompt: None,
                branched: None,
                notification_preview: None,
                released_reservation: None,
                compaction: None,
                history_append: None,
                writes: Vec::new(),
                events: vec![
                    // A conflicting repeat and a later agent's first word.
                    address("a1892b93e88999a7d", "toolu_relocated_again"),
                    address("a77f00d1e2b3c4d5a", "toolu_review"),
                ],
            })
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut adapter: Box<dyn Adapter> = Box::new(Addresser);
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let (notify, notified) = crossbeam_channel::unbounded();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, move |update| {
        if let Update::AgentAddresses(addresses) = update {
            let _ = notify.send(addresses);
        }
    })
    .unwrap();
    let listed = |pairs: &[(&str, &str)]| {
        pairs
            .iter()
            .map(|(address, subagent)| AgentAddress {
                address: (*address).into(),
                subagent: (*subagent).into(),
            })
            .collect::<Vec<_>>()
    };
    let initial = listed(&[
        ("a1892b93e88999a7d", "toolu_relocate"),
        ("a2a2a2a2a2a2a2a2a", "toolu_inspect"),
    ]);
    let all = listed(&[
        ("a1892b93e88999a7d", "toolu_relocate"),
        ("a2a2a2a2a2a2a2a2a", "toolu_inspect"),
        ("a77f00d1e2b3c4d5a", "toolu_review"),
    ]);
    let timeout = Duration::from_secs(2);
    assert_eq!(notified.recv_timeout(timeout).unwrap(), initial);
    assert_eq!(notified.recv_timeout(timeout).unwrap(), all);
    assert!(
        notified.recv_timeout(Duration::from_millis(200)).is_err(),
        "an address already known is not news"
    );
    assert_eq!(handle.agent_addresses(), all);
    assert!(handle.snapshot(None).unwrap().subagents.is_empty());
    handle.close().unwrap();
}

/// A saved conversation is read a page at a time, and a search reads on to its
/// start.
#[test]
fn a_search_reads_the_whole_of_a_saved_conversation() {
    use crate::chat::find::{Earlier, Request, Start};
    struct Saved {
        pages: Vec<Vec<Item>>,
        put_off: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl Saved {
        fn page(&mut self) -> Event {
            Event::History {
                items: self.pages.pop().unwrap(),
                has_earlier: !self.pages.is_empty(),
                unfetched: None,
            }
        }
    }
    impl Adapter for Saved {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![self.page()],
                ..Step::default()
            })
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            assert_eq!(command, Command::LoadEarlier);
            self.initialize()
        }
        // It reads on only for someone who asks.
        fn fill_earlier(&mut self) -> Result<Option<Step>, String> {
            self.put_off.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Err("A saved conversation has no provider".into())
        }
    }

    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::History,
        program: "unused-history-reader".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: Default::default(),
    };
    let page = |name: &str| {
        (0..super::store::WINDOW_ITEMS * 2)
            .map(|index| text(&format!("{name}-{index}"), "something else"))
            .collect::<Vec<_>>()
    };
    let mut first = page("first");
    first[0] = text("said", "the shed is tidy");
    let put_off = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut adapter: Box<dyn Adapter> = Box::new(Saved {
        pages: vec![
            first,
            page("second"),
            vec![text("newest", "something else")],
        ],
        put_off: Arc::clone(&put_off),
    });
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    handle.set_visible(true);
    // The window has room, and that alone doesn't have the rest read.
    until(&handle, |_| put_off.load(Ordering::SeqCst) == 1);

    let mut from = Start::Newest;
    let deadline = Instant::now() + Duration::from_secs(60);
    let found = loop {
        let found = handle
            .find(&Request {
                chat: crate::model::TerminalId::new(),
                query: "shed".into(),
                from,
                directory: String::new(),
                home: None,
                retry: false,
                known: None,
                words: false,
                message: None,
            })
            .unwrap();
        if !found.matches.is_empty() {
            break found;
        }
        assert!(
            !found.done || found.earlier == Earlier::Loading,
            "the rest is still to come: {:?}",
            found.earlier
        );
        assert!(Instant::now() < deadline, "the start was never read");
        from = Start::Before(found.next);
        // A search is a visible window's, which reads what arrives.
        handle.snapshot(None);
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(found.matches[0].item, "said");
    assert_eq!(found.matches[0].index, 0);
    handle.close().unwrap();
}

#[test]
fn agent_addresses_have_a_separate_budget_from_initial_presentation() {
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::History,
        program: "unused-history-reader".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: Default::default(),
    };
    let large = "a".repeat(4 * STATE_LIMIT);
    let mut initial = Step {
        events: vec![Event::AgentAddress(AgentAddress {
            address: large.clone(),
            subagent: "toolu_oldest".into(),
        })],
        ..Step::default()
    };
    preflight(&spec, &mut initial).unwrap();
    assert!(matches!(
        initial.events.as_slice(),
        [Event::AgentAddress(address)] if address.address == large
    ));

    initial.events.push(Event::Status {
        busy: false,
        detail: large,
    });
    assert_eq!(
        preflight(&spec, &mut initial).err().unwrap(),
        "Provider initial presentation exceeds IPC capacity"
    );
}
/// The host records a run's outcome the moment it is announced and then
/// asks the handle which conversation produced it.
#[test]
fn a_frame_confirms_its_conversation_before_announcing_its_outcome() {
    use crate::agent_execution::ProviderEvent;
    struct WholeTurn(crate::model::RunId);
    impl Adapter for WholeTurn {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                suppress_current_notification: false,
                thinking_progress: false,
                detached_turn_content: None,
                execution_without_usage: None,
                execution_capture: None,
                prompt_acknowledgement: None,
                prompt_queued: false,
                follow_ups: Vec::new(),
                held_prompt: None,
                branched: None,
                notification_preview: None,
                released_reservation: None,
                compaction: None,
                history_append: None,
                writes: vec![json!({})],
                events: Vec::new(),
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Err("fixture takes no commands".into())
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            let execution = |event| Event::Execution { run: self.0, event };
            Ok(Step {
                suppress_current_notification: false,
                thinking_progress: false,
                detached_turn_content: None,
                execution_without_usage: None,
                execution_capture: None,
                prompt_acknowledgement: None,
                prompt_queued: false,
                follow_ups: Vec::new(),
                held_prompt: None,
                branched: None,
                notification_preview: None,
                released_reservation: None,
                compaction: None,
                history_append: None,
                writes: Vec::new(),
                events: vec![
                    Event::Session {
                        id: "confirmed".into(),
                        title: None,
                    },
                    execution(ProviderEvent::Started {
                        key: "request".into(),
                    }),
                    execution(ProviderEvent::Settled),
                    execution(ProviderEvent::Finished {
                        outcome: crate::notifications::Kind::Succeeded,
                    }),
                ],
            })
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut adapter: Box<dyn Adapter> = Box::new(WholeTurn(crate::model::RunId::new()));
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let (started, actor) = crossbeam_channel::bounded::<LocalHandle>(1);
    let (observe, observed) = crossbeam_channel::bounded(1);
    let handle = LocalHandle::start(spec, adapter, initial, store, None, move |update| {
        if let Update::Execution {
            update: crate::agent_execution::Update::Finished { .. },
            ..
        } = update
        {
            let handle = actor.recv_timeout(Duration::from_secs(5)).unwrap();
            let _ = observe.try_send(handle.confirmed_session_id());
        }
    })
    .unwrap();
    started.send(handle.clone()).unwrap();
    assert_eq!(
        observed
            .recv_timeout(Duration::from_secs(5))
            .expect("the outcome was never announced")
            .as_deref(),
        Some("confirmed")
    );
    handle.close().unwrap();
}
#[test]
fn real_json_lines_pipe_keeps_hidden_state_without_presentation() {
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut adapter: Box<dyn Adapter> = Box::new(Echo);
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let (notify, notified) = crossbeam_channel::bounded(8);
    let handle = LocalHandle::start(spec, adapter, initial, store, None, move |update| {
        let _ = notify.try_send(update);
    })
    .unwrap();
    assert!(matches!(
        notified.recv_timeout(Duration::from_secs(2)).unwrap(),
        Update::Observed { .. }
    ));
    let generation = handle
        .0
        .state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .generation;
    handle.command(Command::Refresh).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while handle
        .0
        .state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .generation
        < generation + 2
    {
        assert!(Instant::now() < deadline, "hidden echo did not arrive");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(notified.try_recv().is_err(), "hidden deltas must coalesce");
    // Acknowledging an offscreen pane rearms activity, not presentation.
    handle.observe_next_update();
    handle.command(Command::Refresh).unwrap();
    assert!(matches!(
        notified.recv_timeout(Duration::from_secs(2)).unwrap(),
        Update::Observed { .. }
    ));
    while handle
        .0
        .state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .generation
        < generation + 4
    {
        assert!(
            Instant::now() < deadline,
            "acknowledged echo did not arrive"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        handle
            .0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .items
            .is_empty()
    );
    assert!(
        handle
            .0
            .store
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .dirty
    );
    handle.set_visible(true);
    assert_eq!(
        notified.recv_timeout(Duration::from_secs(2)).unwrap(),
        Update::Presentation
    );
    assert_eq!(
        unstamped(&handle.snapshot(None).unwrap().items),
        vec![text("echo", "hello world world")]
    );
    handle.close().unwrap();
    assert!(handle.is_completed());
    assert_eq!(
        unstamped(&handle.snapshot(None).unwrap().items),
        vec![text("echo", "hello world world")]
    );
}
struct WebSocketFixture;
impl Adapter for WebSocketFixture {
    fn initialize(&mut self) -> Result<Step, String> {
        Echo.initialize()
    }
    fn command(&mut self, command: Command) -> Result<Step, String> {
        if command == Command::Interrupt {
            Ok(Step {
                suppress_current_notification: false,
                thinking_progress: false,
                detached_turn_content: None,
                execution_without_usage: None,
                execution_capture: None,
                prompt_acknowledgement: None,
                prompt_queued: false,
                follow_ups: Vec::new(),
                held_prompt: None,
                branched: None,
                notification_preview: None,
                released_reservation: None,
                compaction: None,
                history_append: None,
                writes: vec![json!({"interrupt": true})],
                events: Vec::new(),
            })
        } else {
            Echo.command(command)
        }
    }
    fn receive(&mut self, frame: Value) -> Result<Step, String> {
        let mut step = Echo.receive(frame.clone())?;
        step.events.push(Event::Status {
            busy: frame["busy"].as_bool().unwrap_or(false),
            detail: String::new(),
        });
        Ok(step)
    }
}

#[test]
fn shared_websocket_disconnect_preserves_unfinished_steps_and_edits() {
    use super::super::FileChangeReply;
    use std::os::unix::fs::MetadataExt;
    use tungstenite::Message;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("codex.sock");
    let listener = crate::descriptor::bind(&path).unwrap();
    let metadata = std::fs::metadata(&path).unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::UnixWebSocket {
            socket: path,
            device: metadata.dev(),
            inode: metadata.ino(),
        },
        program: "/nonexistent/shared-codex".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let (disconnect, disconnect_requested) = crossbeam_channel::bounded(1);
    let (finish, finish_requested) = crossbeam_channel::bounded(1);
    let server = thread::spawn(move || {
        let (stream, _) = crate::descriptor::accept(&listener).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut socket = tungstenite::accept(stream).unwrap();
        assert!(matches!(socket.read().unwrap(), Message::Text(_)));
        socket
            .send(Message::Text(
                json!({"text": "Editing", "busy": true}).to_string().into(),
            ))
            .unwrap();
        disconnect_requested
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        drop(socket);
        // A shared server and its work can survive the loss of one client.
        finish_requested
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        drop(listener);
    });

    let mut adapter = Box::new(WebSocketFixture);
    let mut initial = adapter.initialize().unwrap();
    initial.events.extend([
        Event::Item(Item {
            id: "edit".into(),
            role: Role::Assistant,
            started_at: None,
            at: None,
            content: ItemContent::Changes {
                changes: vec![crate::chat::FileChange {
                    lines: crate::chat::LineOrigin::File,
                    path: "a.rs".into(),
                    kind: crate::chat::ChangeKind::Updated,
                    diff: "@@ -1 +1 @@\n-old\n+new\n".into(),
                    patch_too_large: false,
                }],
                status: ToolStatus::Running,
            },
        }),
        Event::Subagent {
            id: "child".into(),
            kind: "agent".into(),
            description: "Review the edit".into(),
            status: Some(ToolStatus::Running),
            background: Some(true),
            model: None,
            waiting: None,
            detail: None,
        },
        Event::SubagentItem {
            id: "child".into(),
            item: Item {
                id: "child-review".into(),
                role: Role::Assistant,
                started_at: None,
                at: None,
                content: ItemContent::Tool {
                    name: "Review".into(),
                    input: String::new(),
                    output: String::new(),
                    status: ToolStatus::Running,
                },
            },
        },
    ]);
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    let before = until(&handle, |snapshot| snapshot.busy);
    let file = &before.file_changes.files[0];
    assert_eq!((file.pending, file.failed), (1, 0));
    assert!(!handle.background_subagents().is_empty());
    assert_eq!(
        before.subagents[0].items[0].content.status(),
        Some(ToolStatus::Running)
    );

    disconnect.send(()).unwrap();
    let after = until(&handle, |snapshot| snapshot.exited && handle.is_completed());
    assert!(
        !handle.provider_confirmed_stopped(),
        "a shared websocket disconnect does not prove the shared server stopped"
    );
    handle.close().unwrap();
    assert!(
        !handle.provider_confirmed_stopped(),
        "closing a disconnected shared websocket client still does not prove the shared server stopped"
    );
    finish.send(()).unwrap();
    server.join().unwrap();

    assert!(
        after.error.is_some(),
        "a lost transport still reports an error"
    );
    assert!(!after.busy);
    assert_eq!(after.items, before.items);
    assert_eq!(after.subagents[0].items, before.subagents[0].items);
    assert!(handle.background_subagents().is_empty());
    assert_eq!(after.file_changes, before.file_changes);
    let Some(FileChangeReply::Patches(patches)) = handle
        .file_query(&Command::LoadFileChangePatches {
            request_id: 1,
            key: file.key.clone(),
            cursor: None,
            revision: file.revision,
        })
        .unwrap()
    else {
        panic!("expected retained patch");
    };
    assert!(patches.error.is_none());
    assert_eq!(patches.patches[0].status, ToolStatus::Running);
}

#[test]
fn real_unix_websocket_preserves_hidden_history_pongs_and_interrupts_before_close() {
    use std::os::unix::fs::MetadataExt;
    use tungstenite::Message;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("codex.sock");
    let listener = crate::descriptor::bind(&path).unwrap();
    let metadata = std::fs::metadata(&path).unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::UnixWebSocket {
            socket: path,
            device: metadata.dev(),
            inode: metadata.ino(),
        },
        // This executable does not exist: a socket connection must never spawn it.
        program: "/nonexistent/codex-websocket-fixture".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let (pong, pong_received) = crossbeam_channel::bounded(1);
    let server = thread::spawn(move || {
        let (stream, _) = crate::descriptor::accept(&listener).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut socket = tungstenite::accept_hdr(
            stream,
            |request: &tungstenite::handshake::server::Request, response| {
                assert_eq!(request.uri().path(), "/");
                assert_eq!(request.headers()["host"], "localhost");
                Ok(response)
            },
        )
        .unwrap();
        let request = socket.read().unwrap();
        assert!(matches!(&request, Message::Text(_)));
        assert_eq!(
            serde_json::from_str::<Value>(request.to_text().unwrap()).unwrap(),
            json!({"text": "hello"})
        );
        socket
            .send(Message::Text(
                json!({"text": "hello", "busy": true}).to_string().into(),
            ))
            .unwrap();
        socket
            .send(Message::Ping(b"exact-ping".to_vec().into()))
            .unwrap();
        assert_eq!(
            socket.read().unwrap(),
            Message::Pong(b"exact-ping".to_vec().into())
        );
        pong.send(()).unwrap();
        let request = socket.read().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(request.to_text().unwrap()).unwrap(),
            json!({"interrupt": true})
        );
        socket
            .send(Message::Text(
                json!({"text": " stopped", "busy": false})
                    .to_string()
                    .into(),
            ))
            .unwrap();
        assert!(matches!(socket.read().unwrap(), Message::Close(_)));
        // Match the real Codex server: it closes the connection without
        // echoing our close frame after confirming the turn is idle.
    });
    let mut adapter: Box<dyn Adapter> = Box::new(WebSocketFixture);
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let (notify, notified) = crossbeam_channel::bounded(8);
    let handle = LocalHandle::start(spec, adapter, initial, store, None, move |update| {
        let _ = notify.try_send(update);
    })
    .unwrap();
    until(&handle, |snapshot| {
        snapshot.busy && unstamped(&snapshot.items) == vec![text("echo", "hello")]
    });
    pong_received.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(
        notified.recv_timeout(Duration::from_secs(2)).unwrap(),
        Update::Activity {
            state: ActivityState::Working,
            ..
        }
    ));
    assert!(matches!(
        notified.recv_timeout(Duration::from_secs(2)).unwrap(),
        Update::Latest(_)
    ));
    assert!(matches!(
        notified.recv_timeout(Duration::from_secs(2)).unwrap(),
        Update::Observed { .. }
    ));
    assert!(notified.try_recv().is_err());
    let attached = handle.clone();
    attached.set_visible(false);
    drop(attached);
    assert!(!handle.is_completed());
    handle.close().unwrap();
    server.join().unwrap();
    let transitions: Vec<_> = notified
        .try_iter()
        .filter_map(|update| match update {
            Update::Activity { state, .. } => Some(state),
            Update::Presentation => panic!("hidden close must not request presentation"),
            Update::Observed { .. }
            | Update::AccountUsage { .. }
            | Update::AgentAddresses(_)
            | Update::ActiveModel { .. }
            | Update::Attention(_)
            | Update::AttentionContext { .. }
            | Update::Ready
            | Update::PromptAvailable
            | Update::RetainedOutcomes
            | Update::ConversationNameChanged
            | Update::RecordChanged
            | Update::FailureChanged
            | Update::QueueEnded
            | Update::TurnStarted { .. }
            | Update::SideAnswer(_)
            | Update::Schedule { .. }
            | Update::BackgroundCommands(_)
            | Update::Latest(_)
            | Update::LeftToDo
            | Update::ForkMade(_)
            | Update::LoginVerificationFinished { .. }
            | Update::Execution { .. } => None,
        })
        .collect();
    assert_eq!(
        transitions,
        vec![ActivityState::Idle, ActivityState::Unknown]
    );
    let snapshot = handle.snapshot(None).unwrap();
    assert!(snapshot.exited);
    assert!(!snapshot.busy);
    assert_eq!(
        unstamped(&snapshot.items),
        vec![text("echo", "hello stopped")]
    );
}

#[test]
fn unix_websocket_rejects_oversized_frame_before_receiving_its_payload() {
    use std::os::unix::fs::MetadataExt;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("codex.sock");
    let listener = crate::descriptor::bind(&path).unwrap();
    let metadata = std::fs::metadata(&path).unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::UnixWebSocket {
            socket: path,
            device: metadata.dev(),
            inode: metadata.ino(),
        },
        program: "unused".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let (release, released) = crossbeam_channel::bounded(1);
    let server = thread::spawn(move || {
        let (stream, _) = crate::descriptor::accept(&listener).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut socket = tungstenite::accept(stream).unwrap();
        socket.read().unwrap();
        // An unmasked final text frame with only its oversized length.
        socket.get_mut().write_all(&[0x81, 127]).unwrap();
        socket
            .get_mut()
            .write_all(&((READ_LIMIT + 1) as u64).to_be_bytes())
            .unwrap();
        // Keep the connection open: rejection cannot rely on EOF or timeout.
        released.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let mut adapter: Box<dyn Adapter> = Box::new(Echo);
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    let snapshot = until(&handle, |snapshot| snapshot.exited);
    assert!(snapshot.error.is_some());
    assert!(snapshot.items.is_empty());
    handle
        .close()
        .expect("failed protocol actor can be retired after teardown");
    assert!(
        handle.failure().is_some(),
        "closing retains the failure diagnosis"
    );
    release.send(()).unwrap();
    server.join().unwrap();
}

/// A provider that starts its next turn by itself, as Codex does for a goal,
/// and with `asks` is asked for something whenever a turn ends.
#[derive(Default)]
struct TurnAfterTurn {
    asks: bool,
    running: Option<u64>,
    interrupted: Option<u64>,
}

impl Adapter for TurnAfterTurn {
    fn initialize(&mut self) -> Result<Step, String> {
        Ok(Step {
            writes: vec![json!("hello")],
            ..Step::default()
        })
    }

    fn command(&mut self, command: Command) -> Result<Step, String> {
        if command != Command::Interrupt {
            return Err("fixture only stops turns".into());
        }
        self.interrupted = self.running;
        Ok(Step {
            writes: vec![json!({"interrupt": self.running})],
            ..Step::default()
        })
    }

    fn unstopped_turn_runs(&self) -> bool {
        self.running.is_some() && self.running != self.interrupted
    }

    fn receive(&mut self, frame: Value) -> Result<Step, String> {
        self.running = frame["turn"].as_u64();
        let writes = match self.running {
            None if self.asks => vec![json!("suggest")],
            _ => Vec::new(),
        };
        Ok(Step {
            writes,
            events: vec![Event::Status {
                busy: self.running.is_some(),
                detail: String::new(),
            }],
            ..Step::default()
        })
    }
}

/// Closes the chat during its first turn. Returns how closing failed, as it
/// does when its time is up with a turn that nothing interrupted.
fn close_in_the_first_turn(spec: ProcessSpec, asks: bool) -> Option<String> {
    let mut adapter: Box<dyn Adapter> = Box::new(TurnAfterTurn {
        asks,
        ..TurnAfterTurn::default()
    });
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| snapshot.busy);
    handle.close().unwrap();
    handle.failure()
}

#[test]
fn closing_interrupts_a_turn_that_starts_in_the_read_that_ends_another() {
    let peer = r#"
import json, sys
def expect(wanted):
    asked = json.loads(sys.stdin.readline())
    if asked != wanted:
        sys.exit(f"{asked} instead of {wanted}")
def send(*turns):
    sys.stdout.write("".join(json.dumps({"turn": turn}) + "\n" for turn in turns))
    sys.stdout.flush()
expect("hello")
send(1)
expect({"interrupt": 1})
send(None, 2)
expect("suggest")
expect({"interrupt": 2})
send(None)
sys.stdin.read()
"#;
    let spec = json_lines_spec(
        vec!["-I".into(), "-c".into(), peer.into()],
        "/usr/bin/python3",
    );
    assert_eq!(close_in_the_first_turn(spec, true), None);
}

/// As [`close_in_the_first_turn`], over a WebSocket. The server answers each
/// expected request with the turns that then run, and `ends` the connection.
fn close_a_websocket_in_the_first_turn(
    asks: bool,
    exchanges: Vec<(Value, Vec<Option<u64>>)>,
    ends: impl FnOnce(tungstenite::WebSocket<UnixStream>) + Send + 'static,
) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    use tungstenite::Message;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("turns.sock");
    let listener = crate::descriptor::bind(&path).unwrap();
    let metadata = std::fs::metadata(&path).unwrap();
    let server = thread::spawn(move || {
        let (stream, _) = crate::descriptor::accept(&listener).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut socket = tungstenite::accept(stream).unwrap();
        for (wanted, turns) in exchanges {
            let asked = socket.read().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(asked.to_text().unwrap()).unwrap(),
                wanted
            );
            // Flushed together, so one read can bring them all.
            for turn in turns {
                let frame = json!({"turn": turn}).to_string();
                socket.write(Message::Text(frame.into())).unwrap();
            }
            socket.flush().unwrap();
        }
        ends(socket);
    });
    let spec = ProcessSpec {
        transport: TransportSpec::UnixWebSocket {
            socket: path,
            device: metadata.dev(),
            inode: metadata.ino(),
        },
        ..json_lines_spec(Vec::new(), "/nonexistent/codex-websocket-fixture")
    };
    let failure = close_in_the_first_turn(spec, asks);
    server.join().unwrap();
    failure
}

#[test]
fn closing_a_websocket_interrupts_a_turn_that_starts_as_another_ends() {
    let asked = (json!("suggest"), Vec::new());
    for asks in [true, false] {
        let mut exchanges = vec![
            (json!("hello"), vec![Some(1)]),
            (json!({"interrupt": 1}), vec![None, Some(2)]),
        ];
        exchanges.extend(asks.then(|| asked.clone()));
        exchanges.push((json!({"interrupt": 2}), vec![None]));
        exchanges.extend(asks.then(|| asked.clone()));
        let failure = close_a_websocket_in_the_first_turn(asks, exchanges, |mut socket| {
            assert!(matches!(
                socket.read().unwrap(),
                tungstenite::Message::Close(_)
            ));
        });
        assert_eq!(failure, None, "asks: {asks}");
    }
}

#[test]
fn a_turn_that_starts_after_the_websockets_close_frame_fails_nothing() {
    let exchanges = vec![
        (json!("hello"), vec![Some(1)]),
        (json!({"interrupt": 1}), vec![None]),
    ];
    let failure = close_a_websocket_in_the_first_turn(false, exchanges, |mut socket| {
        assert!(matches!(
            socket.read().unwrap(),
            tungstenite::Message::Close(_)
        ));
        // Already on its way. Tungstenite sends no text after a close.
        let start = br#"{"turn":2}"#;
        let mut frame = vec![0x81, start.len() as u8];
        frame.extend_from_slice(start);
        socket.get_mut().write_all(&frame).unwrap();
    });
    assert_eq!(failure, None);
}

#[test]
fn a_websocket_lost_before_the_interrupted_turn_ends_fails_the_close() {
    let exchanges = vec![
        (json!("hello"), vec![Some(1)]),
        (json!({"interrupt": 1}), Vec::new()),
    ];
    assert!(close_a_websocket_in_the_first_turn(false, exchanges, drop).is_some());
}

// Use the real Claude adapter with a private synthetic executable. The
// production launcher supplies its explicit child environment; this test
// never changes caller authority or performs discovery or authentication.
fn claude_initialization_pipe(body: &str) -> (tempfile::TempDir, LocalHandle) {
    claude_pipe_with_updates(body, |_| {})
}

fn claude_pipe_with_updates(
    body: &str,
    notify: impl Fn(Update) + Send + Sync + 'static,
) -> (tempfile::TempDir, LocalHandle) {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let provider = directory.path().join("claude");
    std::fs::write(&provider, format!(
        "#!/usr/bin/python3\nimport json, sys\nrequest = json.loads(sys.stdin.readline())\nassert request['type'] == 'control_request'\nassert request['request']['subtype'] == 'initialize'\n{body}"
    )).unwrap();
    std::fs::set_permissions(&provider, std::fs::Permissions::from_mode(0o700)).unwrap();
    let launch = super::super::Launch {
        provider: crate::agent::Provider::Claude,
        recipe: crate::model::LaunchRecipe {
            program: provider.to_string_lossy().into_owned(),
            arguments: Vec::new(),
            working_directory: directory.path().into(),
            environment: BTreeMap::new(),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: None,
    };
    let (spec, mut adapter) = super::super::protocol::claude::create(&launch).unwrap();
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, notify).unwrap();
    (directory, handle)
}

/// The real-pipe deadline tests' initialization deadlines. Only the quiet
/// time after the fixture's first frame is short, because a busy host can
/// take seconds to start the fixture's interpreter. The first frame's
/// deadline outlasts [`finish_initialization_pipe`], so a fixture whose
/// frames stopped renewing the short one fails there instead of timing out
/// later with the same error. The arithmetic of the production budget is
/// pinned by `startup_frames_extend_the_deadline_only_within_the_overall_limit`.
const QUICK_STARTUP: StartupBudget = StartupBudget {
    first_frame: STARTUP_LIMIT,
    renewal: Duration::from_secs(4),
    limit: STARTUP_LIMIT,
};

/// Wait for the fixture's initialization to end, however it ends. The
/// error says which deadline or failure ended it.
fn finish_initialization_pipe(handle: &LocalHandle) -> Snapshot {
    let deadline = Instant::now() + IO_TIMEOUT + crate::test_timing::EVENTUALLY;
    while !handle.is_completed() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let completed = handle.is_completed();
    let snapshot = handle.snapshot(None).unwrap();
    // Retire/reap the exact fixture before an assertion can fail.
    handle.close().unwrap();
    assert!(completed, "initialization fixture timed out: {snapshot:?}");
    snapshot
}

#[test]
fn claude_advisories_do_not_disable_the_real_pipe_initialization_deadline() {
    let _budget = QUICK_STARTUP.scope();
    let (_directory, handle) = claude_initialization_pipe(
        "print(json.dumps({'type': 'keep_alive'}), flush=True)\n\
             print(json.dumps({'type': 'future_advisory'}), flush=True)\n\
             sys.stdin.read()\n",
    );
    let snapshot = finish_initialization_pipe(&handle);
    assert!(!snapshot.ready);
    assert!(
        snapshot.error.as_deref().is_some_and(|error| error
            .contains("initialization timed out before the provider reported it was ready")),
        "{snapshot:?}"
    );
    assert!(handle.failure().is_some());
}

#[test]
fn claude_clean_pipe_eof_requires_initialization_but_requested_close_does_not() {
    for advisory in [false, true] {
        for noise in [0, 1, 7] {
            let body = format!(
                "if {advisory}:\n    print(json.dumps({{'type': 'future_advisory'}}), flush=True)\n\
                     for _ in range({noise}):\n    print('wrapper diagnostic', flush=True)\n",
                advisory = if advisory { "True" } else { "False" },
            );
            let (_directory, handle) = claude_initialization_pipe(&body);
            let snapshot = finish_initialization_pipe(&handle);
            assert!(!snapshot.ready);
            assert!(
                snapshot
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("exited before completing initialization")),
                "{snapshot:?}"
            );
        }
    }

    let (_directory, handle) = claude_initialization_pipe(
        "print(json.dumps({'type': 'future_advisory'}), flush=True)\n\
             for _ in range(7):\n    print('wrapper diagnostic', flush=True)\n\
             print(json.dumps({'type': 'control_response', 'response': {'subtype': 'success', 'request_id': request['request_id'], 'response': {}}}), flush=True)\n",
    );
    let snapshot = finish_initialization_pipe(&handle);
    assert!(snapshot.error.is_none(), "{snapshot:?}");
    assert!(handle.failure().is_none());

    let (_directory, handle) = claude_initialization_pipe("sys.stdin.read()\n");
    handle.close().unwrap();
    let snapshot = handle.snapshot(None).unwrap();
    assert!(!snapshot.ready);
    assert!(snapshot.error.is_none(), "{snapshot:?}");
    assert!(handle.failure().is_none());
}

fn omp_pipe(
    body: &str,
    session: Option<&str>,
    notify: impl Fn(Update) + Send + Sync + 'static,
) -> (tempfile::TempDir, LocalHandle) {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let provider = directory.path().join("omp");
    std::fs::write(&provider, format!("#!/usr/bin/python3 -I\n{body}")).unwrap();
    std::fs::set_permissions(&provider, std::fs::Permissions::from_mode(0o700)).unwrap();
    let launch = super::super::Launch {
        provider: crate::agent::Provider::Omp,
        recipe: crate::model::LaunchRecipe {
            program: provider.to_string_lossy().into_owned(),
            arguments: Vec::new(),
            working_directory: directory.path().into(),
            environment: BTreeMap::from([(
                "HOME".into(),
                directory.path().to_string_lossy().into_owned(),
            )]),
            unset_environment: Default::default(),
        },
        session_id: session.map(str::to_owned),
        draft_model: None,
    };
    let (spec, mut adapter) = super::super::protocol::create(&launch).unwrap();
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(
        spec,
        adapter,
        initial,
        store,
        session.map(str::to_owned),
        notify,
    )
    .unwrap();

    (directory, handle)
}

#[test]
fn omp_resume_times_out_before_the_initial_history_arrives() {
    let _budget = QUICK_STARTUP.scope();
    let session = uuid::Uuid::new_v4().to_string();
    let (_directory, handle) = omp_pipe(
        r#"import json
import sys

print('{"type":"ready"}', flush=True)
for line in sys.stdin:
    request = json.loads(line)
    command = request["type"]
    if command == "negotiate_protocol":
        data = {}
    elif command == "get_state":
        data = {"sessionId": sys.argv[-1]}
    elif command == "get_messages_page":
        sys.stdin.read()
        break
    else:
        continue
    print(json.dumps({"type": "response", "command": command, "id": request["id"],
                      "success": True, "data": data}), flush=True)
"#,
        Some(&session),
        |_| {},
    );

    let snapshot = finish_initialization_pipe(&handle);
    assert_eq!(
        handle.confirmed_session_id().as_deref(),
        Some(session.as_str())
    );
    assert!(!snapshot.ready);
    assert!(
        snapshot.error.as_deref().is_some_and(|error| error
            .contains("initialization timed out before the provider reported it was ready")),
        "{snapshot:?}"
    );
}

#[test]
fn omp_exit_uses_session_usage_only_after_the_managed_prompt_owns_a_turn() {
    use crate::agent_execution::{State, Update as ExecutionUpdate};
    use crate::model::RunId;

    for (prompt, expected_usage) in [
        ("before start", 0),
        ("during turn", 19),
        ("after settlement", 7),
    ] {
        let (send, receive) = crossbeam_channel::bounded(1);
        let run = RunId::new();
        let (_directory, handle) = omp_pipe(
            r#"import json
import sys

def send(frame):
    print(json.dumps(frame), flush=True)

send({"type": "ready"})
submitted = False
for line in sys.stdin:
    request = json.loads(line)
    command = request["type"]
    data = {}
    if command == "get_state":
        data = {"sessionId": "f13a9c71-2175-43dc-ab54-6cc7246ab6bd"}
    elif command == "get_messages_page":
        data = {"messages": [], "nextCursor": None}
    elif command == "get_session_stats":
        data = {"tokens": {"output": 19 if submitted else 7}}
    send({"type": "response", "command": command, "id": request["id"],
          "success": True, "data": data})
    if command == "prompt":
        submitted = True
        phase = request["message"]
        if phase != "before start":
            send({"type": "agent_start"})
        if phase == "after settlement":
            send({"type": "agent_end", "isTerminal": True, "messages": []})
        else:
            send({"type": "auto_compaction_end"})
    elif command == "get_session_stats" and submitted:
        sys.exit(3)
"#,
            None,
            move |update| {
                if let Update::Execution {
                    run: finished,
                    update: ExecutionUpdate::Finished { state, result },
                } = update
                    && finished == run
                {
                    let _ = send.try_send((state, result));
                }
            },
        );
        until(&handle, |snapshot| {
            snapshot.ready && snapshot.usage.output_tokens == 7
        });
        handle
            .command_for_run(
                run,
                Command::Prompt {
                    text: prompt.into(),
                    attachments: Vec::new(),
                    mode: crate::chat::PromptMode::Send,
                },
            )
            .unwrap();
        let receipt = receive.recv_timeout(crate::test_timing::EVENTUALLY);
        handle.close().unwrap();
        let (state, result) = receipt.expect("the provider exit should produce a receipt");
        assert_eq!(state, State::Failed, "{prompt}");
        assert_eq!(handle.snapshot(None).unwrap().usage.output_tokens, 19);
        assert_eq!(result.usage.output_tokens, expected_usage, "{prompt}");
    }
}

/// End chat stops the prompt itself. One that hasn't started can't once its
/// provider has ended, so closing doesn't wait to see whether it does.
#[test]
fn ending_an_omp_chat_does_not_wait_for_a_stopped_prompt_to_start() {
    use crate::agent_execution::{State, Update as ExecutionUpdate};
    use crate::model::RunId;

    for (image, stopped_first) in [(false, false), (true, false), (true, true)] {
        let (send, receive) = crossbeam_channel::unbounded();
        let run = RunId::new();
        let (directory, handle) = omp_pipe(
            r#"import json
import sys

def send(frame):
    print(json.dumps(frame), flush=True)

send({"type": "ready"})
for line in sys.stdin:
    request = json.loads(line)
    command = request["type"]
    data = {}
    if command == "get_state":
        data = {"sessionId": "f13a9c71-2175-43dc-ab54-6cc7246ab6bd"}
    elif command == "get_messages_page":
        data = {"messages": [], "nextCursor": None}
    send({"type": "response", "command": command, "id": request["id"],
          "success": True, "data": data})
"#,
            None,
            move |update| {
                if let Update::Execution {
                    run: finished,
                    update: ExecutionUpdate::Finished { state, result },
                } = update
                    && finished == run
                {
                    let _ = send.send((state, result.diagnostic));
                }
            },
        );
        until(&handle, |snapshot| snapshot.ready);
        let attachments = if image {
            let path = directory.path().join("screenshot.png");
            std::fs::write(
                &path,
                crate::chat::attachment_assets::fixture_bytes("screenshot"),
            )
            .unwrap();
            vec![super::super::Attachment::file(path)]
        } else {
            Vec::new()
        };
        handle
            .command_for_run(
                run,
                Command::Prompt {
                    text: "Look at this".into(),
                    attachments,
                    mode: crate::chat::PromptMode::Send,
                },
            )
            .unwrap();
        until(&handle, |snapshot| snapshot.busy);
        if stopped_first {
            handle.command(Command::Interrupt).unwrap();
            until(&handle, |snapshot| {
                snapshot.detail == crate::chat::TURN_STOPPING
            });
        }
        let closing = Instant::now();
        handle.close().unwrap();
        let took = closing.elapsed();
        assert_eq!(handle.failure(), None);
        // The shortest wait for a stopped prompt to start is five seconds.
        assert!(took < Duration::from_secs(5), "closing took {took:?}");
        assert_eq!(
            receive
                .recv_timeout(crate::test_timing::EVENTUALLY)
                .unwrap(),
            (State::Cancelled, None)
        );
    }
}

#[test]
fn claude_automatically_refreshes_context_only_when_shown() {
    let (_directory, handle) = claude_initialization_pipe(
        r#"def reply(request, body):
    print(json.dumps({'type': 'control_response', 'response': {'subtype': 'success', 'request_id': request['request_id'], 'response': body}}), flush=True)
reply(request, {})
explicit = json.loads(sys.stdin.readline())
assert explicit['request'] == {'subtype': 'get_context_usage'}
reply(explicit, {'totalTokens': 10, 'maxTokens': 100})
automatic = json.loads(sys.stdin.readline())
assert automatic['request'] == {'subtype': 'get_context_usage', 'detail': 'summary'}
reply(automatic, {'totalTokens': 20, 'maxTokens': 100, 'autoCompactThreshold': 80, 'isAutoCompactEnabled': True})
sys.stdin.read()
"#,
    );
    until(&handle, |snapshot| snapshot.ready);
    handle.command(Command::Refresh).unwrap();
    until(&handle, |snapshot| snapshot.usage.context_tokens == 10);
    handle.set_visible(true);
    let shown = until(&handle, |snapshot| snapshot.usage.context_tokens == 20);
    assert_eq!(shown.usage.context_budget(), 80);
    handle.close().unwrap();
}

#[test]
fn claude_missing_stop_reply_finishes_the_managed_run_while_the_pipe_is_idle() {
    use crate::agent_execution::{State, Update as RunUpdate};

    let (send, receive) = crossbeam_channel::unbounded();
    let (_directory, handle) = claude_pipe_with_updates(
        r#"def send(frame): print(json.dumps(frame), flush=True)
send({'type': 'control_response', 'response': {'subtype': 'success',
      'request_id': request['request_id'], 'response': {}}})
assert json.loads(sys.stdin.readline())['type'] == 'user'
send({'type': 'assistant', 'uuid': 'answer', 'message': {'id': 'answer',
      'role': 'assistant', 'content': [{'type': 'text', 'text': 'Partial answer'}]}})
assert json.loads(sys.stdin.readline())['request']['subtype'] == 'interrupt'
send({'type': 'result', 'uuid': 'first-result', 'subtype': 'error_during_execution',
      'terminal_reason': 'aborted_streaming', 'is_error': True,
      'errors': ['[ede_diagnostic] Turn cut short'],
      'usage': {'input_tokens': 12, 'output_tokens': 5}})
send({'type': 'keep_alive'})
assert json.loads(sys.stdin.readline())['type'] == 'user'
send({'type': 'result', 'uuid': 'second-result', 'subtype': 'success', 'is_error': False})
sys.stdin.read()
"#,
        move |update| {
            if let Update::Execution {
                run,
                update: RunUpdate::Finished { state, result },
            } = update
            {
                let _ = send.send((run, state, result));
            }
        },
    );
    until(&handle, |snapshot| snapshot.ready);
    let prompt = |text: &str| Command::Prompt {
        text: text.into(),
        attachments: Vec::new(),
        mode: crate::chat::PromptMode::Send,
    };
    let first = crate::model::RunId::new();
    handle.command_for_run(first, prompt("First")).unwrap();
    handle.command(Command::Interrupt).unwrap();

    let (run, state, result) = receive.recv_timeout(Duration::from_secs(15)).unwrap();
    assert_eq!((run, state), (first, State::Interrupted));
    assert_eq!(result.text, "Partial answer");
    assert_eq!(
        (result.usage.input_tokens, result.usage.output_tokens),
        (12, 5)
    );
    assert_eq!(
        result.diagnostic.as_deref(),
        Some("Claude ended the turn before confirming Stop. [ede_diagnostic] Turn cut short")
    );

    let second = crate::model::RunId::new();
    handle.command_for_run(second, prompt("Second")).unwrap();
    let (run, state, _) = receive
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .unwrap();
    assert_eq!((run, state), (second, State::Succeeded));
    handle.close().unwrap();
    assert!(handle.failure().is_none());
}

#[test]
fn a_claude_crash_after_many_tool_calls_fails_its_run() {
    use crate::agent_execution::{ProviderExit, State, Update as RunUpdate};

    for (ending, exit) in [
        ("sys.exit(3)", ProviderExit::Status(3)),
        (
            "import os, signal\nos.kill(os.getpid(), signal.SIGKILL)",
            ProviderExit::Signal(libc::SIGKILL),
        ),
    ] {
        let (send, receive) = crossbeam_channel::unbounded();
        let (_directory, handle) = claude_pipe_with_updates(
            &format!(
                r#"def send(frame): print(json.dumps(frame), flush=True)
send({{'type': 'control_response', 'response': {{'subtype': 'success',
      'request_id': request['request_id'], 'response': {{}}}}}})
assert json.loads(sys.stdin.readline())['type'] == 'user'
print('fixture: going down', file=sys.stderr, flush=True)
for call in range(300):
    send({{'type': 'assistant', 'uuid': f'call-{{call}}', 'message': {{'id': f'message-{{call}}',
          'role': 'assistant', 'content': [{{'type': 'tool_use', 'id': f'tool-{{call}}',
          'name': 'Bash', 'input': {{'command': 'true'}}}}]}}}})
    send({{'type': 'user', 'uuid': f'result-{{call}}', 'message': {{'role': 'user',
          'content': [{{'type': 'tool_result', 'tool_use_id': f'tool-{{call}}', 'content': 'ok'}}]}}}})
send({{'type': 'assistant', 'uuid': 'answer', 'message': {{'id': 'answer',
      'role': 'assistant', 'content': [{{'type': 'text', 'text': 'All done.'}}]}}}})
{ending}
"#
            ),
            move |update| {
                if let Update::Execution {
                    run,
                    update: RunUpdate::Finished { state, result },
                } = update
                {
                    let _ = send.send((run, state, result));
                }
            },
        );
        until(&handle, |snapshot| snapshot.ready);
        let run = crate::model::RunId::new();
        handle
            .command_for_run(
                run,
                Command::Prompt {
                    text: "Work through the calls".into(),
                    attachments: Vec::new(),
                    mode: crate::chat::PromptMode::Send,
                },
            )
            .unwrap();
        let (finished, state, result) = receive
            .recv_timeout(crate::test_timing::EVENTUALLY)
            .unwrap();
        handle.close().unwrap();
        assert_eq!((finished, state), (run, State::Failed));
        assert_eq!(
            result.diagnostic,
            Some(format!(
                "{}. Its last error output: fixture: going down",
                exit.diagnostic()
            ))
        );
        assert!(receive.try_recv().is_err(), "a run has one outcome");
    }
}

// A visible conversation's automatic context request is expendable. A
// provider that exits leaving a prompt unread has lost input (#3888).
#[test]
fn claude_clean_exit_reports_only_lost_reader_input() {
    // Closing its stdin before answering fails that request's write with
    // EPIPE every time, rather than only when the exit wins a race.
    let (_directory, handle) = claude_initialization_pipe(
        "import os\nos.close(0)\n\
             print(json.dumps({'type': 'control_response', 'response': {'subtype': 'success', 'request_id': request['request_id'], 'response': {}}}), flush=True)\n",
    );
    handle.set_visible(true);
    let snapshot = finish_initialization_pipe(&handle);
    assert!(snapshot.error.is_none(), "{snapshot:?}");
    assert!(handle.failure().is_none());

    // This one reads the context request, then stops reading and exits
    // cleanly once the test has sent a prompt it can no longer read.
    let (directory, handle) = claude_initialization_pipe(
        "import os, time\n\
             print(json.dumps({'type': 'control_response', 'response': {'subtype': 'success', 'request_id': request['request_id'], 'response': {}}}), flush=True)\n\
             assert json.loads(sys.stdin.readline())['request']['subtype'] == 'get_context_usage'\n\
             os.close(0)\n\
             open('stopped-reading', 'w').close()\n\
             while not os.path.exists('prompt-sent'):\n    time.sleep(0.01)\n",
    );
    handle.set_visible(true);
    crate::test_timing::eventually("the provider to stop reading", || {
        directory.path().join("stopped-reading").exists()
    });
    assert!(matches!(
        handle.try_command(Command::Prompt {
            text: "Never read".into(),
            attachments: Vec::new(),
            mode: crate::chat::PromptMode::Send,
        }),
        Err(Rejection::Unacknowledged(_))
    ));
    std::fs::write(directory.path().join("prompt-sent"), b"").unwrap();
    let snapshot = finish_initialization_pipe(&handle);
    assert!(
        snapshot
            .error
            .as_deref()
            .is_some_and(|error| error.contains("Provider stdin")),
        "{snapshot:?}"
    );
}

// Claude can report an aborted result before acknowledging the interrupt.
// Close must wait for that acknowledgement to publish the cancelled outcome.
#[test]
fn claude_close_keeps_a_settled_turn_outcome_until_its_interrupt_is_acknowledged() {
    use std::os::unix::fs::PermissionsExt;

    // The adapter persists confirmed stops in the app's data directory.
    const CHILD: &str = "CAGENTS_CLAUDE_CLOSE_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let isolated = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "chat::runtime::tests::claude_close_keeps_a_settled_turn_outcome_until_its_interrupt_is_acknowledged",
            ])
            .env_clear()
            .env(CHILD, "1")
            .env("HOME", isolated.path())
            .env("XDG_DATA_HOME", isolated.path().join("data"))
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let provider = directory.path().join("claude");
    std::fs::write(
        &provider,
        r#"#!/usr/bin/python3
import json, sys, time
def send(value): print(json.dumps(value), flush=True)
session = next(argument.split('=', 1)[1] for argument in sys.argv[1:]
               if argument.startswith('--session-id='))
for line in sys.stdin:
    frame = json.loads(line)
    if frame.get('type') == 'user':
        send({'type': 'system', 'subtype': 'init', 'session_id': session})
        send(dict(frame, session_id=session))
        send({'type': 'assistant', 'uuid': 'answer', 'session_id': session,
              'message': {'id': 'answer', 'role': 'assistant',
                          'content': [{'type': 'text', 'text': 'working'}]}})
    elif frame.get('type') == 'control_request':
        if frame['request'].get('subtype') == 'interrupt':
            send({'type': 'result', 'uuid': 'final', 'subtype': 'success', 'is_error': False,
                  'terminal_reason': 'aborted_streaming', 'session_id': session,
                  'usage': {'input_tokens': 1, 'output_tokens': 1}})
            time.sleep(0.5)
        send({'type': 'control_response', 'response': {'subtype': 'success',
              'request_id': frame['request_id'], 'response': {}}})
"#,
    )
    .unwrap();
    std::fs::set_permissions(&provider, std::fs::Permissions::from_mode(0o700)).unwrap();
    let launch = super::super::Launch {
        provider: crate::agent::Provider::Claude,
        recipe: crate::model::LaunchRecipe {
            program: provider.to_string_lossy().into_owned(),
            arguments: Vec::new(),
            working_directory: directory.path().into(),
            environment: BTreeMap::from([(
                "CLAUDE_CONFIG_DIR".into(),
                directory.path().join("claude-config").display().to_string(),
            )]),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: None,
    };
    let (spec, mut adapter) = super::super::protocol::claude::create(&launch).unwrap();
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let (send, receive) = crossbeam_channel::unbounded();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, move |update| {
        if let Update::AttentionContext { evidence, .. } = update {
            let _ = send.send(evidence);
        }
    })
    .unwrap();
    until(&handle, |snapshot| snapshot.ready);
    handle
        .command(Command::Prompt {
            text: "A turn that settles as it is closed".into(),
            attachments: Vec::new(),
            mode: super::super::PromptMode::Send,
        })
        .unwrap();
    until(&handle, |snapshot| {
        snapshot.busy
            && snapshot.items.iter().any(
                |item| matches!(&item.content, ItemContent::Text { text, .. } if text == "working"),
            )
    });
    handle.close().unwrap();
    assert!(handle.failure().is_none());
    let outcomes: Vec<_> = receive.try_iter().map(|evidence| evidence.kind).collect();
    assert_eq!(outcomes, vec![crate::notifications::Kind::Cancelled]);
}

pub(super) fn prepare_python_provider_fixture(root: &std::path::Path) {
    std::fs::write(root.join(".cagents-fixture-root"), "").unwrap();
    std::fs::create_dir(root.join("scripts")).unwrap();
    std::fs::write(
        root.join("scripts/fixture_home.py"),
        include_str!("../../../../../scripts/fixture_home.py"),
    )
    .unwrap();
}

#[test]
fn json_line_noise_and_unknown_claude_frames_finish_through_the_real_pipe() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    prepare_python_provider_fixture(directory.path());
    let provider = directory.path().join("claude");
    std::fs::write(
        &provider,
        include_str!("../../../../../tests/fixtures/claude-unknown-frames.py"),
    )
    .unwrap();
    std::fs::set_permissions(&provider, std::fs::Permissions::from_mode(0o700)).unwrap();
    let launch = super::super::Launch {
        provider: crate::agent::Provider::Claude,
        recipe: crate::model::LaunchRecipe {
            program: provider.to_string_lossy().into_owned(),
            arguments: Vec::new(),
            working_directory: directory.path().into(),
            environment: BTreeMap::from([(
                "CLAUDE_CONFIG_DIR".into(),
                directory
                    .path()
                    .join("claude-config")
                    .to_string_lossy()
                    .into_owned(),
            )]),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: None,
    };
    let (spec, mut adapter) = super::super::protocol::claude::create(&launch).unwrap();
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| snapshot.ready);
    handle
        .command(Command::Prompt {
            text: "Exercise unknown frames".into(),
            attachments: Vec::new(),
            mode: super::super::PromptMode::Send,
        })
        .unwrap();
    let snapshot = until(&handle, |snapshot| {
        !snapshot.busy
            && snapshot.items.iter().any(|item| {
                matches!(&item.content, ItemContent::Text { text, .. }
                    if text == "Fixture answer arrived after unknown frames and wrapper output.")
            })
    });
    assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
    assert!(!snapshot.exited);
    assert!(
        snapshot
            .items
            .iter()
            .all(|item| { !format!("{:?}", item.content).contains("fixture-private-payload") })
    );
    // Claude Code 2.1.296 sends `post_turn_summary` before each result.
    handle
        .command(Command::Prompt {
            text: "post-turn-summary check".into(),
            attachments: Vec::new(),
            mode: super::super::PromptMode::Send,
        })
        .unwrap();
    let snapshot = until(&handle, |snapshot| {
        !snapshot.busy
            && snapshot.items.iter().any(
                |item| matches!(&item.content, ItemContent::Text { text, .. } if text == "ready"),
            )
    });
    assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
    assert!(!snapshot.exited);
    handle.close().unwrap();
    assert!(handle.failure().is_none());
}

#[test]
fn an_antigravity_resumed_from_an_old_recipe_signs_in_without_the_locked_keyring() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    prepare_python_provider_fixture(directory.path());
    let agent = directory.path().join("agy");
    std::fs::write(
        &agent,
        include_str!("../../../../../tests/fixtures/fake-acp-agent.py"),
    )
    .unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o700)).unwrap();
    let state = directory.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    // A boot with no graphical login left the desktop keyring locked.
    std::fs::write(state.join("keyring-locked"), b"").unwrap();
    let launch = super::super::Launch {
        provider: crate::agent::Provider::Antigravity,
        recipe: crate::model::LaunchRecipe {
            program: agent.to_string_lossy().into_owned(),
            arguments: Vec::new(),
            working_directory: directory.path().into(),
            environment: BTreeMap::from([
                (
                    "HOME".into(),
                    directory.path().to_string_lossy().into_owned(),
                ),
                (
                    "FAKE_ACP_STATE".into(),
                    state.to_string_lossy().into_owned(),
                ),
            ]),
            // As a recipe may have it, saved by an older daemon or a reader
            // who set the variable aside.
            unset_environment: [crate::agent::antigravity::FILE_TOKEN_STORAGE.to_owned()].into(),
        },
        session_id: None,
        draft_model: None,
    };
    let start = |(spec, mut adapter): (
        super::super::protocol::ProcessSpec,
        Box<dyn super::super::protocol::Adapter>,
    )| {
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap()
    };
    // The process cagents starts for it keeps its sign-in in a file.
    let handle = start(super::super::protocol::create(&launch).unwrap());
    let snapshot = until(&handle, |snapshot| snapshot.ready);
    assert!(snapshot.session_id.is_some());
    handle.close().unwrap();
    assert!(handle.failure().is_none());
    // Without it, the same agent finds its sign-in out of reach.
    let handle = start(
        super::super::protocol::acp::create(
            &super::super::protocol::acp::antigravity::PROFILE,
            &launch,
        )
        .unwrap(),
    );
    let signed_out = |snapshot: &Snapshot| {
        handle
            .failure()
            .is_some_and(|failure| failure.contains(crate::chat::ACP_SIGN_IN_PREFIX))
            || format!("{:?}", snapshot.items).contains(crate::chat::ACP_SIGN_IN_PREFIX)
    };
    let snapshot = until(&handle, |snapshot| signed_out(snapshot));
    assert!(!snapshot.ready);
    let _ = handle.close();
    // A sign-in held only in the keyring, as every one was before cagents
    // kept it in a file, is one the agents it starts don't have: it asks
    // for a sign-in from cagents, and says why `agy` elsewhere has one.
    std::fs::remove_file(state.join("keyring-locked")).unwrap();
    std::fs::write(state.join("keyring-only"), b"").unwrap();
    let handle = start(super::super::protocol::create(&launch).unwrap());
    let advised = |snapshot: &Snapshot| {
        let failure = handle.failure().unwrap_or_default();
        let items = format!("{:?}", snapshot.items);
        [failure.as_str(), items.as_str()].into_iter().any(|text| {
            text.contains(crate::chat::ACP_SIGN_IN_PREFIX)
                && text.contains("sign in to Antigravity from cagents")
                && text.contains("not the desktop keyring")
        })
    };
    let snapshot = until(&handle, |snapshot| advised(snapshot));
    assert!(!snapshot.ready);
    let _ = handle.close();
}

#[test]
fn an_acp_first_model_switch_requires_the_native_peers_confirmation() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    prepare_python_provider_fixture(root);
    let agent = root.join("muse-upstream");
    std::fs::write(
        &agent,
        include_str!("../../../../../tests/fixtures/fake-acp-agent.py"),
    )
    .unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o700)).unwrap();

    type Case = (
        &'static str,
        bool,
        Option<(&'static str, &'static str)>,
        Option<&'static str>,
        bool,
        Option<&'static str>,
    );
    const SPARK: &str = "muse-spark-1.2";
    const WONDER: &str = "muse-wonder-1.0";
    let cases = [
        (SPARK, false, None, Some("xhigh"), true, None),
        (SPARK, false, None, Some("high"), false, None),
        (
            SPARK,
            false,
            Some(("model-reply", "reject")),
            None,
            false,
            Some("Model change refused"),
        ),
        (
            SPARK,
            false,
            Some(("model-reply", "ignore")),
            Some("xhigh"),
            false,
            Some("did not confirm model"),
        ),
        (
            SPARK,
            false,
            Some(("model-reply", "empty")),
            None,
            false,
            Some("did not confirm model"),
        ),
        (
            SPARK,
            false,
            Some(("reasoning-reply", "reject")),
            Some("xhigh"),
            true,
            Some("Reasoning change refused"),
        ),
        (
            SPARK,
            false,
            Some(("reasoning-reply", "ignore")),
            Some("xhigh"),
            true,
            Some("did not confirm reasoning level"),
        ),
        (
            SPARK,
            false,
            Some(("reasoning-reply", "empty")),
            Some("xhigh"),
            true,
            Some("did not confirm reasoning level"),
        ),
        (
            SPARK,
            true,
            Some(("model-reply", "empty")),
            None,
            false,
            None,
        ),
        (
            SPARK,
            true,
            Some(("model-reply", "ignore")),
            None,
            false,
            Some("did not confirm model"),
        ),
        (SPARK, true, None, Some("xhigh"), true, None),
        (SPARK, true, None, Some("high"), false, None),
        (
            WONDER,
            true,
            Some(("model-reply", "empty")),
            Some("xhigh"),
            false,
            None,
        ),
    ];
    let check = &|(target, legacy, marker, reasoning, effort_sent, expected_error): Case| {
        let state = tempfile::tempdir_in(root).unwrap();
        let state = state.path();
        let source = if target == SPARK { WONDER } else { SPARK };
        std::fs::write(state.join("initial-model"), source).unwrap();
        std::fs::write(state.join("spark-low-reasoning"), "").unwrap();
        if legacy {
            std::fs::write(state.join("legacy-models"), "").unwrap();
        }
        if let Some((file, value)) = marker {
            std::fs::write(state.join(file), value).unwrap();
        }
        let log = state.join("frames.log");
        let launch = super::super::Launch {
            provider: crate::agent::Provider::Muse,
            recipe: crate::model::LaunchRecipe {
                program: agent.to_string_lossy().into_owned(),
                arguments: Vec::new(),
                working_directory: state.into(),
                environment: BTreeMap::from([
                    ("HOME".into(), state.to_string_lossy().into_owned()),
                    (
                        "FAKE_ACP_STATE".into(),
                        state.to_string_lossy().into_owned(),
                    ),
                    ("FAKE_ACP_LOG".into(), log.to_string_lossy().into_owned()),
                ]),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        };
        let (spec, mut adapter) = super::super::protocol::create(&launch).unwrap();
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
        let snapshot = until(&handle, |snapshot| snapshot.ready);
        assert_eq!(snapshot.selected_model.as_deref(), Some(source));
        let destination = snapshot
            .models
            .iter()
            .find(|model| model.id == target)
            .unwrap();
        assert!(destination.reasoning.is_empty());

        let selection = handle.command(Command::SetModel {
            model: target.into(),
            reasoning: reasoning.map(str::to_owned),
        });
        let send = || {
            handle.command(Command::Prompt {
                text: "Check the first prompt".into(),
                attachments: Vec::new(),
                mode: super::super::PromptMode::Send,
            })
        };
        if let Some(expected) = expected_error {
            let error = selection.unwrap_err();
            assert!(
                error.contains(expected),
                "{target}, legacy={legacy}, {marker:?}: {error}"
            );
            assert!(send().is_err());
            let snapshot = until(&handle, |snapshot| snapshot.exited);
            assert!(!snapshot.ready);
            assert!(!snapshot.items.iter().any(|item| item.role == Role::User));
        } else {
            selection.unwrap();
            let snapshot = handle.snapshot(None).unwrap();
            assert_eq!(snapshot.selected_model.as_deref(), Some(target));
            if effort_sent {
                assert_eq!(snapshot.reasoning.as_deref(), reasoning);
            }
            send().unwrap();
            until(&handle, |snapshot| {
                !snapshot.busy
                    && snapshot
                        .items
                        .iter()
                        .any(|item| item.role == Role::Assistant)
            });
        }
        handle.close().unwrap();

        let frames = std::fs::read_to_string(log).unwrap();
        let traffic = frames
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter_map(|frame| match frame["method"].as_str() {
                Some("session/set_model") => Some((
                    "legacy model".to_owned(),
                    frame["params"]["modelId"].clone(),
                )),
                Some("session/set_config_option") => Some((
                    frame["params"]["configId"].as_str().unwrap().to_owned(),
                    frame["params"]["value"].clone(),
                )),
                Some("session/prompt") => Some(("prompt".to_owned(), serde_json::Value::Null)),
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut expected = vec![(
            if legacy { "legacy model" } else { "model" }.to_owned(),
            serde_json::json!(target),
        )];
        if effort_sent {
            expected.push(("thought_level".into(), serde_json::json!(reasoning)));
        }
        if expected_error.is_none() {
            expected.push(("prompt".into(), serde_json::Value::Null));
        }
        assert_eq!(traffic, expected, "{target}, legacy={legacy}, {marker:?}");
    };
    std::thread::scope(|scope| {
        for case in cases {
            // A peer that never answers is given up on only after a while, so
            // the others don't wait for it.
            if let (_, _, Some((_, "ignore")), ..) = case {
                scope.spawn(move || check(case));
            } else {
                check(case);
            }
        }
    });
}

/// Antigravity reads a message sent into a running turn only when its next
/// model response begins, after the command it is waiting on returns. Until
/// then the message waits in the queue; then it joins the transcript after
/// the command, ahead of the answer to it.
#[test]
fn an_antigravity_steer_waits_in_the_queue_until_the_agent_reads_it() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    prepare_python_provider_fixture(directory.path());
    let agent = directory.path().join("fake-acp-agent");
    std::fs::write(
        &agent,
        include_str!("../../../../../tests/fixtures/fake-acp-agent.py"),
    )
    .unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o700)).unwrap();
    let state = directory.path().join("state");
    let launch = super::super::Launch {
        provider: crate::agent::Provider::Omp,
        recipe: crate::model::LaunchRecipe {
            program: agent.to_string_lossy().into_owned(),
            arguments: Vec::new(),
            working_directory: directory.path().into(),
            environment: BTreeMap::from([
                (
                    "HOME".into(),
                    directory.path().to_string_lossy().into_owned(),
                ),
                (
                    "FAKE_ACP_STATE".into(),
                    state.to_string_lossy().into_owned(),
                ),
                // Released by the test, not by time.
                ("FAKE_ACP_FOREGROUND_SECONDS".into(), "60".into()),
            ]),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: None,
    };
    let (spec, mut adapter) =
        super::super::protocol::acp::create(&super::super::protocol::acp::TEST_PROFILE, &launch)
            .unwrap();
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| snapshot.ready);
    let send = |text: &str, mode| {
        handle
            .command(Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode,
            })
            .unwrap()
    };
    const STEER: &str = "Run only the unit tests.";
    let running = |item: &Item| matches!(&item.content, ItemContent::Command { command, .. } if command == "cargo test --quiet");
    let user_says = |item: &Item, wanted: &str| {
        item.role == super::super::Role::User
            && matches!(&item.content, ItemContent::Text { text, .. } if text == wanted)
    };
    send(
        "Run the tests in the foreground.",
        super::super::PromptMode::Send,
    );
    until(&handle, |snapshot| {
        snapshot.items.iter().any(|item| running(item))
    });
    send(STEER, super::super::PromptMode::Steer);
    let waiting = until(&handle, |snapshot| {
        snapshot
            .queued_messages
            .iter()
            .any(|queued| queued.text == STEER)
    });
    assert_eq!(
        waiting.queued_messages[0].delivery,
        crate::chat::QueueDelivery::WithAgent
    );
    assert!(waiting.busy);
    // Give the agent's echo, if any, time to arrive: the message is still
    // only queued while the command runs.
    thread::sleep(Duration::from_millis(300));
    let still = handle.snapshot(None).unwrap();
    assert!(!still.items.iter().any(|item| user_says(item, STEER)));
    assert_eq!(still.queued_messages.len(), 1);

    std::fs::write(state.join("release-foreground"), b"").unwrap();
    let done = until(&handle, |snapshot| {
        !snapshot.busy && snapshot.queued_messages.is_empty()
    });
    let position = |wanted: &dyn Fn(&Item) -> bool| {
        done.items
            .iter()
            .position(|item| wanted(item))
            .unwrap_or_else(|| panic!("missing item: {:?}", done.items))
    };
    let command = position(&|item| running(item));
    let steer = position(&|item| user_says(item, STEER));
    let answer = position(&|item| {
        matches!(&item.content, ItemContent::Text { text, thinking: false, .. }
            if text == &format!("Fake answer to: {STEER}"))
    });
    assert!(command < steer && steer < answer, "{:?}", done.items);
    assert_eq!(
        done.items
            .iter()
            .filter(|item| user_says(item, STEER))
            .count(),
        1
    );
    assert_eq!(
        reader_placements(&done),
        [
            ("Run the tests in the foreground.".to_owned(), false),
            (STEER.to_owned(), true)
        ]
    );
    handle.close().unwrap();
    assert!(handle.failure().is_none());
}

/// The reader's messages in `snapshot`, each with whether it steered.
fn reader_placements(snapshot: &Snapshot) -> Vec<(String, bool)> {
    snapshot
        .items
        .iter()
        .filter(|item| item.reader_message())
        .filter_map(|item| match &item.content {
            ItemContent::Text { text, .. } => Some((text.clone(), item.steered())),
            _ => None,
        })
        .collect()
}

/// A message queued behind an Antigravity turn begins the turn the actor
/// starts with it once that turn ends; one sent into that queued turn, once
/// the agent is at work on it, steers it.
#[test]
fn a_steer_into_an_acp_queued_turn_is_placed_in_the_turn_the_queue_began() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    prepare_python_provider_fixture(directory.path());
    let agent = directory.path().join("fake-acp-agent");
    std::fs::write(
        &agent,
        include_str!("../../../../../tests/fixtures/fake-acp-agent.py"),
    )
    .unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o700)).unwrap();
    let state = directory.path().join("state");
    let launch = super::super::Launch {
        provider: crate::agent::Provider::Omp,
        recipe: crate::model::LaunchRecipe {
            program: agent.to_string_lossy().into_owned(),
            arguments: Vec::new(),
            working_directory: directory.path().into(),
            environment: BTreeMap::from([
                (
                    "HOME".into(),
                    directory.path().to_string_lossy().into_owned(),
                ),
                (
                    "FAKE_ACP_STATE".into(),
                    state.to_string_lossy().into_owned(),
                ),
                // Released by the test, not by time.
                ("FAKE_ACP_FOREGROUND_SECONDS".into(), "60".into()),
            ]),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: None,
    };
    let (spec, mut adapter) =
        super::super::protocol::acp::create(&super::super::protocol::acp::TEST_PROFILE, &launch)
            .unwrap();
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| snapshot.ready);
    let send = |text: &str, mode| {
        handle
            .command(Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode,
            })
            .unwrap()
    };
    const PROMPT: &str = "Run the tests in the foreground.";
    const QUEUED: &str = "Run the tests in the foreground once more.";
    const STEER: &str = "Run only the unit tests.";
    let running = |snapshot: &Snapshot| {
        snapshot
            .items
            .iter()
            .filter(|item| {
                matches!(&item.content, ItemContent::Command {
                    command,
                    status: crate::chat::ToolStatus::Running,
                    ..
                } if command == "cargo test --quiet")
            })
            .count()
    };
    let release = || std::fs::write(state.join("release-foreground"), b"").unwrap();

    send(PROMPT, super::super::PromptMode::Send);
    until(&handle, |snapshot| running(snapshot) == 1);
    send(QUEUED, super::super::PromptMode::Queue);
    until(&handle, |snapshot| {
        snapshot.queued_messages.iter().any(|queued| {
            queued.text == QUEUED && queued.delivery == crate::chat::QueueDelivery::NextTurn
        })
    });
    // The first turn ends, and the actor starts the queued one.
    release();
    until(&handle, |snapshot| {
        snapshot.queued_messages.is_empty()
            && running(snapshot) == 1
            && snapshot
                .items
                .iter()
                .filter(|item| matches!(&item.content, ItemContent::Command { .. }))
                .count()
                == 2
    });
    send(STEER, super::super::PromptMode::Steer);
    until(&handle, |snapshot| {
        snapshot
            .queued_messages
            .iter()
            .any(|queued| queued.text == STEER)
    });
    release();
    let done = until(&handle, |snapshot| {
        !snapshot.busy
            && snapshot.queued_messages.is_empty()
            && snapshot.items.iter().any(|item| {
                matches!(&item.content, ItemContent::Text { text, thinking: false, .. }
                    if text == &format!("Fake answer to: {STEER}"))
            })
    });
    assert_eq!(
        reader_placements(&done),
        [
            (PROMPT.to_owned(), false),
            (QUEUED.to_owned(), false),
            (STEER.to_owned(), true)
        ],
        "{:?}",
        done.items
    );
    handle.close().unwrap();
    assert!(handle.failure().is_none());
}

/// A message sent while Antigravity writes a reply, after a working
/// subagent's usage arrived mid-reply, joins the transcript only after the
/// whole reply: the reply stays one message, its code spans intact.
#[test]
fn an_antigravity_steer_never_splits_the_reply_it_was_sent_during() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    prepare_python_provider_fixture(directory.path());
    let agent = directory.path().join("fake-acp-agent");
    std::fs::write(
        &agent,
        include_str!("../../../../../tests/fixtures/fake-acp-agent.py"),
    )
    .unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o700)).unwrap();
    let launch = super::super::Launch {
        provider: crate::agent::Provider::Omp,
        recipe: crate::model::LaunchRecipe {
            program: agent.to_string_lossy().into_owned(),
            arguments: Vec::new(),
            working_directory: directory.path().into(),
            environment: BTreeMap::from([
                (
                    "HOME".into(),
                    directory.path().to_string_lossy().into_owned(),
                ),
                (
                    "FAKE_ACP_STATE".into(),
                    directory
                        .path()
                        .join("state")
                        .to_string_lossy()
                        .into_owned(),
                ),
                ("FAKE_ACP_STATUS_CHUNK_SECONDS".into(), "0".into()),
                // The reply waits mid-code-span for the message.
                ("FAKE_ACP_STATUS_HOLD_SECONDS".into(), "60".into()),
            ]),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: None,
    };
    let (spec, mut adapter) =
        super::super::protocol::acp::create(&super::super::protocol::acp::TEST_PROFILE, &launch)
            .unwrap();
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| snapshot.ready);
    let send = |text: &str, mode| {
        handle
            .command(Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode,
            })
            .unwrap()
    };
    const STEER: &str = "How long until the tag?";
    let replying = |item: &Item| {
        item.role == super::super::Role::Assistant
            && matches!(&item.content, ItemContent::Text { text, thinking: false, .. }
                if text.starts_with("Status update:"))
    };
    let user_says = |item: &Item| {
        item.role == super::super::Role::User
            && matches!(&item.content, ItemContent::Text { text, .. } if text == STEER)
    };
    send("Give me a status report.", super::super::PromptMode::Send);
    until(&handle, |snapshot| {
        snapshot.items.iter().any(|item| {
            replying(item)
                && matches!(&item.content, ItemContent::Text { text, .. }
                    if text.ends_with("folding `uint8"))
        })
    });
    send(STEER, super::super::PromptMode::Steer);
    let done = until(&handle, |snapshot| {
        !snapshot.busy && snapshot.queued_messages.is_empty()
    });
    let replies = done
        .items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.role == super::super::Role::Assistant)
        .filter_map(|(index, item)| match &item.content {
            ItemContent::Text {
                text,
                thinking: false,
                ..
            } => Some((index, text.as_str())),
            _ => None,
        })
        .collect::<Vec<_>>();
    let [(reply, text), (answer, answered)] = replies.as_slice() else {
        panic!("one reply, then one answer: {:?}", done.items);
    };
    assert!(
        text.contains("folding `uint8` `unpack_bits`")
            && text.ends_with("once the checks report back."),
        "{text:?}"
    );
    assert_eq!(*answered, format!("Fake answer to: {STEER}"));
    let steer = done
        .items
        .iter()
        .position(|item| user_says(item))
        .unwrap_or_else(|| panic!("missing steer: {:?}", done.items));
    assert!(reply < &steer && &steer < answer, "{:?}", done.items);
    assert!(done.items.iter().filter(|item| replying(item)).count() == 1);
    handle.close().unwrap();
    assert!(handle.failure().is_none());
}

#[test]
fn an_acp_agent_works_answers_stops_and_resumes_through_the_real_pipe() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    prepare_python_provider_fixture(directory.path());
    let agent = directory.path().join("fake-acp-agent");
    std::fs::write(
        &agent,
        include_str!("../../../../../tests/fixtures/fake-acp-agent.py"),
    )
    .unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o700)).unwrap();
    let launch = |session_id: Option<String>| super::super::Launch {
        // No provider runs ACP yet; the profile, not the provider, chooses it.
        provider: crate::agent::Provider::Omp,
        recipe: crate::model::LaunchRecipe {
            program: agent.to_string_lossy().into_owned(),
            arguments: vec!["--model".into(), "gemini-3.8-flash".into()],
            working_directory: directory.path().into(),
            environment: BTreeMap::from([
                (
                    "HOME".into(),
                    directory.path().to_string_lossy().into_owned(),
                ),
                (
                    "FAKE_ACP_STATE".into(),
                    directory
                        .path()
                        .join("state")
                        .to_string_lossy()
                        .into_owned(),
                ),
                // A wrapper's banner before the first reply.
                ("FAKE_ACP_NOISE".into(), "1".into()),
            ]),
            unset_environment: Default::default(),
        },
        session_id,
        draft_model: None,
    };
    let start = |session_id| {
        let (spec, mut adapter) = super::super::protocol::acp::create(
            &super::super::protocol::acp::TEST_PROFILE,
            &launch(session_id),
        )
        .unwrap();
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap()
    };
    let prompt = |handle: &LocalHandle, text: &str| {
        handle
            .command(Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode: super::super::PromptMode::Send,
            })
            .unwrap()
    };
    let says = |snapshot: &Snapshot, wanted: &str| {
        snapshot.items.iter().any(|item| {
            item.role == super::super::Role::Assistant
                && matches!(&item.content, ItemContent::Text { text, thinking: false, .. } if text == wanted)
        })
    };
    let handle = start(None);
    let snapshot = until(&handle, |snapshot| snapshot.ready);
    assert_eq!(snapshot.selected_model.as_deref(), Some("gemini-3.8-flash"));
    assert!(snapshot.capabilities.compact);
    let session = snapshot.session_id.clone().unwrap();

    prompt(&handle, "Use some tools");
    let snapshot = until(&handle, |snapshot| {
        !snapshot.busy && says(snapshot, "Listed the files and updated notes.md.")
    });
    assert!(snapshot.items.iter().any(|item| matches!(&item.content,
        ItemContent::Command { command, output, exit_code: Some(0), .. }
            if command == "ls -1" && output == "README\nnotes.md")));
    assert!(snapshot.items.iter().any(|item| matches!(&item.content,
        ItemContent::Changes { changes, .. } if changes[0].diff.contains("+new line"))));
    assert!(snapshot.usage.context_tokens > 0);

    prompt(&handle, "Ask permission");
    // The request and waiting state are published as separate events.
    let snapshot = until(&handle, |snapshot| {
        snapshot.waiting && !snapshot.requests.is_empty()
    });
    let request = snapshot.requests[0].clone();
    assert_eq!(request.title, "Edit config.toml");
    handle
        .command(Command::Answer {
            request_id: request.id,
            action: "proceed_once".into(),
            answers: Vec::new(),
        })
        .unwrap();
    until(&handle, |snapshot| {
        !snapshot.busy
            && snapshot.requests.is_empty()
            && says(snapshot, "Turned on debugging in config.toml.")
    });

    // Antigravity's questions are a form to fill in, offered in
    // `initialize`, rather than numbered prose that ends the turn.
    prompt(&handle, "Any questions?");
    let snapshot = until(&handle, |snapshot| !snapshot.requests.is_empty());
    let request = snapshot.requests[0].clone();
    assert_eq!(request.kind, super::super::RequestKind::Question);
    assert_eq!(
        request
            .fields
            .iter()
            .map(|field| (field.multiple, field.choices.len()))
            .collect::<Vec<_>>(),
        [(false, 4), (true, 3)]
    );
    assert!(
        request.fields.iter().all(|field| !field.choices_only),
        "Antigravity's questions take a typed answer too"
    );
    handle
        .command(Command::Answer {
            request_id: request.id,
            action: "accept".into(),
            answers: vec![
                super::super::Answer {
                    field: "q1".into(),
                    values: vec!["Copy them from the build host over SSH".into()],
                },
                super::super::Answer {
                    field: "q2".into(),
                    values: vec!["SPY".into(), "IWM".into(), "DIA".into()],
                },
            ],
        })
        .unwrap();
    until(&handle, |snapshot| {
        !snapshot.busy
            && snapshot.requests.is_empty()
            && says(
                snapshot,
                "You chose: Copy them from the build host over SSH; SPY, IWM, DIA.",
            )
    });

    prompt(&handle, "Fill in the deploy form");
    let snapshot = until(&handle, |snapshot| !snapshot.requests.is_empty());
    let request = snapshot.requests[0].clone();
    let mut fields: Vec<_> = request
        .fields
        .iter()
        .map(|field| {
            (
                field.id.as_str(),
                field.choices_only,
                field.initial.as_str(),
            )
        })
        .collect();
    fields.sort();
    assert_eq!(
        fields,
        [("migrate", true, "true"), ("target", true, "")],
        "a plain form's choices take nothing else"
    );
    handle
        .command(Command::Answer {
            request_id: request.id,
            action: "accept".into(),
            answers: vec![
                super::super::Answer {
                    field: "target".into(),
                    values: vec!["Staging".into()],
                },
                super::super::Answer {
                    field: "migrate".into(),
                    values: vec!["true".into()],
                },
            ],
        })
        .unwrap();
    until(&handle, |snapshot| {
        !snapshot.busy
            && snapshot.requests.is_empty()
            && says(snapshot, "Deploying to staging, after the migrations.")
    });

    prompt(&handle, "Ask permission again");
    until(&handle, |snapshot| !snapshot.requests.is_empty());
    handle.command(Command::Interrupt).unwrap();
    let snapshot = until(&handle, |snapshot| {
        !snapshot.busy && snapshot.requests.is_empty()
    });
    assert!(!snapshot.waiting);

    prompt(&handle, "hold on");
    until(&handle, |snapshot| {
        snapshot.items.iter().any(|item| {
            matches!(&item.content,
            ItemContent::Command { command, .. } if command == "sleep 60")
        })
    });
    handle.command(Command::Interrupt).unwrap();
    let snapshot = until(&handle, |snapshot| !snapshot.busy);
    assert!(snapshot.items.iter().any(|item| matches!(&item.content,
        ItemContent::Command { command, status: super::super::ToolStatus::Stopped, .. }
            if command == "sleep 60")));

    prompt(&handle, "garbage please");
    let snapshot = until(&handle, |snapshot| {
        !snapshot.busy
            && says(snapshot, "Before the stray line. ")
            && says(snapshot, "After the stray line.")
    });
    prompt(&handle, "Read some files");
    let snapshot_files = until(&handle, |snapshot| {
        !snapshot.busy
            && says(
                snapshot,
                "The client answered fs/read_text_file with error -32601.",
            )
    });
    assert!(
        snapshot.error.is_none() && snapshot_files.error.is_none(),
        "{:?}",
        snapshot_files.error
    );
    assert!(!snapshot_files.exited);
    handle.close().unwrap();
    assert!(handle.failure().is_none());

    let handle = start(Some(session.clone()));
    let snapshot = until(&handle, |snapshot| snapshot.ready);
    assert_eq!(snapshot.session_id.as_deref(), Some(session.as_str()));
    assert!(says(&snapshot, "Turned on debugging in config.toml."));
    // The saved conversation left the stopped step running; it shows as
    // stopped, not as still working.
    assert!(snapshot.items.iter().any(|item| matches!(&item.content,
        ItemContent::Command { command, status: super::super::ToolStatus::Stopped, .. }
            if command == "sleep 60")));
    assert!(!snapshot.busy);
    assert!(snapshot.items.iter().any(|item| item.role == super::super::Role::User
        && matches!(&item.content, ItemContent::Text { text, .. } if text == "Use some tools")));
    assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
    handle.close().unwrap();
    assert!(handle.failure().is_none());
}

#[test]
fn a_reviewed_answer_goes_only_to_the_request_it_read_and_notes_who_gave_it() {
    use crate::automations::prompts::{Decision, NOTE_ID_PREFIX, Outcome, note};
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    prepare_python_provider_fixture(directory.path());
    let agent = directory.path().join("fake-acp-agent");
    std::fs::write(
        &agent,
        include_str!("../../../../../tests/fixtures/fake-acp-agent.py"),
    )
    .unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o700)).unwrap();
    let launch = super::super::Launch {
        provider: crate::agent::Provider::Omp,
        recipe: crate::model::LaunchRecipe {
            program: agent.to_string_lossy().into_owned(),
            arguments: vec!["--model".into(), "gemini-3.8-flash".into()],
            working_directory: directory.path().into(),
            environment: BTreeMap::from([
                (
                    "HOME".into(),
                    directory.path().to_string_lossy().into_owned(),
                ),
                (
                    "FAKE_ACP_STATE".into(),
                    directory
                        .path()
                        .join("state")
                        .to_string_lossy()
                        .into_owned(),
                ),
            ]),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: None,
    };
    let (spec, mut adapter) =
        super::super::protocol::acp::create(&super::super::protocol::acp::TEST_PROFILE, &launch)
            .unwrap();
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| snapshot.ready);
    handle
        .command(Command::Prompt {
            text: "Ask permission".into(),
            attachments: Vec::new(),
            mode: super::super::PromptMode::Send,
        })
        .unwrap();
    let snapshot = until(&handle, |snapshot| {
        snapshot.waiting && !snapshot.requests.is_empty()
    });
    let request = snapshot.requests[0].clone();
    let decision = |reason: &str| Decision {
        id: uuid::Uuid::new_v4(),
        device: None,
        session: crate::model::TerminalId::new(),
        request_id: request.id.clone(),
        prompt: request.title.clone(),
        outcome: Outcome::Approved,
        action: Some("Proceed once".into()),
        reason: reason.into(),
        at_ms: 1,
        reviewer: None,
        summary: String::new(),
        automation: None,
        firing: None,
    };
    let review = |expected: super::super::Request, reason: &str| crate::chat::ReviewedAnswer {
        answer: Some(Command::Answer {
            request_id: expected.id.clone(),
            action: "proceed_once".into(),
            answers: Vec::new(),
        }),
        expected,
        declines: false,
        note: note(&decision(reason), "Permission reviewer"),
        expires_at_ms: crate::chat::now_ms().unwrap() + 60_000,
    };
    let notes = |snapshot: &Snapshot| {
        snapshot
            .items
            .iter()
            .filter(|item| item.id.starts_with(NOTE_ID_PREFIX))
            .count()
    };

    // The reviewer read a request that has since changed: refused, and the
    // prompt still waits for the person.
    let mut changed = request.clone();
    changed.title = "Edit another file".into();
    assert!(matches!(
        handle.answer_reviewed(review(changed, "stale")),
        Err(Rejection::Refused(reason)) if reason == crate::chat::REVIEW_SUPERSEDED
    ));
    // An answer to anything but its own request is refused outright.
    let mut mismatched = review(request.clone(), "mismatched");
    mismatched.answer = Some(Command::Answer {
        request_id: "another".into(),
        action: "proceed_once".into(),
        answers: Vec::new(),
    });
    assert!(handle.answer_reviewed(mismatched).is_err());
    // A lasting permission is the person's to give, whatever the reviewer
    // chose.
    let mut lasting = review(request.clone(), "lasting");
    lasting.answer = Some(Command::Answer {
        request_id: request.id.clone(),
        action: "proceed_always".into(),
        answers: Vec::new(),
    });
    assert!(matches!(
        handle.answer_reviewed(lasting),
        Err(Rejection::Refused(reason)) if reason == crate::chat::REVIEW_LASTING
    ));
    // A note that would call a refusal an approval is refused too.
    let mut mislabeled = review(request.clone(), "mislabeled");
    mislabeled.answer = Some(Command::Answer {
        request_id: request.id.clone(),
        action: "cancel".into(),
        answers: Vec::new(),
    });
    assert!(matches!(
        handle.answer_reviewed(mislabeled),
        Err(Rejection::Refused(reason)) if reason == crate::chat::REVIEW_DECLINES_OTHERWISE
    ));
    // One its sender stopped waiting for is refused, whoever is asked.
    let mut late = review(request.clone(), "late");
    late.expires_at_ms = 1;
    assert!(matches!(
        handle.answer_reviewed(late),
        Err(Rejection::Refused(reason)) if reason == crate::chat::REVIEW_LATE
    ));
    let snapshot = handle.snapshot(None).unwrap();
    assert_eq!(snapshot.requests, std::slice::from_ref(&request));
    assert_eq!(notes(&snapshot), 0);

    // One the reviewer leaves to the person says why at once, though the
    // agent, still waiting, says nothing that would publish it.
    let mut deferred = review(request.clone(), "this one is yours");
    deferred.answer = None;
    handle.answer_reviewed(deferred).unwrap();
    let noted = handle.snapshot(None).unwrap();
    assert_eq!(noted.requests, std::slice::from_ref(&request));
    assert_eq!(notes(&noted), 1);
    assert!(noted.generation > snapshot.generation);

    // A row of cagents' own is there at once too, and starts nothing.
    let unused = crate::automations::prompts::unused_note(&decision("You answered first"), false);
    handle.note(unused.clone()).unwrap();
    let after = handle.snapshot(None).unwrap();
    assert_eq!(after.requests, noted.requests);
    assert!(after.items.iter().any(|item| item.id == unused.id));
    assert!(after.generation > noted.generation);

    // The request as read answers it, and the note joins the transcript.
    handle
        .answer_reviewed(review(request.clone(), "the task edits config"))
        .unwrap();
    let snapshot = until(&handle, |snapshot| {
        !snapshot.busy && snapshot.requests.is_empty() && notes(snapshot) == 2
    });
    assert!(snapshot.items.iter().any(|item| matches!(
        &item.content,
        ItemContent::Delivery { summary, .. }
            if summary == "Allowed by Permission reviewer: the task edits config"
    )));

    // A second answer to the same request, as when the person answered
    // first, is refused and adds nothing.
    assert!(matches!(
        handle.answer_reviewed(review(request.clone(), "again")),
        Err(Rejection::Refused(reason)) if reason == crate::chat::REVIEW_SUPERSEDED
    ));
    assert_eq!(notes(&handle.snapshot(None).unwrap()), 2);
}

#[test]
fn a_pending_answer_goes_only_to_the_request_as_read_and_only_once() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    prepare_python_provider_fixture(directory.path());
    let agent = directory.path().join("fake-acp-agent");
    std::fs::write(
        &agent,
        include_str!("../../../../../tests/fixtures/fake-acp-agent.py"),
    )
    .unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o700)).unwrap();
    let launch = super::super::Launch {
        provider: crate::agent::Provider::Omp,
        recipe: crate::model::LaunchRecipe {
            program: agent.to_string_lossy().into_owned(),
            arguments: vec!["--model".into(), "gemini-3.8-flash".into()],
            working_directory: directory.path().into(),
            environment: BTreeMap::from([
                (
                    "HOME".into(),
                    directory.path().to_string_lossy().into_owned(),
                ),
                (
                    "FAKE_ACP_STATE".into(),
                    directory
                        .path()
                        .join("state")
                        .to_string_lossy()
                        .into_owned(),
                ),
            ]),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: None,
    };
    let (spec, mut adapter) =
        super::super::protocol::acp::create(&super::super::protocol::acp::TEST_PROFILE, &launch)
            .unwrap();
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| snapshot.ready);
    handle
        .command(Command::Prompt {
            text: "Ask permission".into(),
            attachments: Vec::new(),
            mode: super::super::PromptMode::Send,
        })
        .unwrap();
    let snapshot = until(&handle, |snapshot| {
        snapshot.waiting && !snapshot.requests.is_empty()
    });
    let request = snapshot.requests[0].clone();
    // The agent's refusal is named `cancel`; its kind, not its ID, makes it
    // the plain refusal, and the lasting option reads neither way. An
    // agent's request states no line, so it offers nothing in one tap.
    assert_eq!(
        snapshot.request_readings.get(&request.id),
        Some(&crate::chat::RequestReading {
            line: None,
            answers: BTreeMap::from([
                ("cancel".to_string(), crate::chat::PlainAnswer::Refuse),
                ("proceed_once".to_string(), crate::chat::PlainAnswer::Allow),
            ]),
        })
    );
    let asked_at = snapshot
        .request_asked_at
        .get(&request.id)
        .copied()
        .expect("pending request should record first-observed timestamp");
    assert_eq!(handle.request_asked_at(&request.id), Some(asked_at));
    assert_eq!(
        handle.request_asked_at_map(),
        BTreeMap::from([(request.id.clone(), asked_at)])
    );
    let summary = handle.request_summary(None).unwrap();
    assert!(summary.quick.is_empty());
    assert_eq!(summary.asked_at_ms, Some(asked_at));
    let answer = |expected: super::super::Request, action: &str| crate::chat::PendingAnswer {
        answer: Command::Answer {
            request_id: expected.id.clone(),
            action: action.into(),
            answers: Vec::new(),
        },
        expected,
        expires_at_ms: crate::chat::now_ms().unwrap() + 60_000,
    };

    // The person read a request that has since changed, as when a provider
    // asks again under the same ID: refused, and the prompt still waits.
    let mut changed = request.clone();
    changed.description = "Delete the repository".into();
    assert!(matches!(
        handle.answer_pending(answer(changed, "proceed_once")),
        Err(Rejection::Refused(reason)) if reason == crate::chat::REVIEW_SUPERSEDED
    ));
    // An answer to anything but its own request is refused outright.
    let mut mismatched = answer(request.clone(), "proceed_once");
    mismatched.answer = Command::Answer {
        request_id: "another".into(),
        action: "proceed_once".into(),
        answers: Vec::new(),
    };
    assert!(handle.answer_pending(mismatched).is_err());
    // A lasting permission is given in the conversation.
    assert!(matches!(
        handle.answer_pending(answer(request.clone(), "proceed_always")),
        Err(Rejection::Refused(reason)) if reason == crate::chat::ANSWER_LASTING
    ));
    // One its sender stopped waiting for is refused.
    let mut late = answer(request.clone(), "proceed_once");
    late.expires_at_ms = 1;
    assert!(matches!(
        handle.answer_pending(late),
        Err(Rejection::Refused(reason)) if reason == crate::chat::ANSWER_LATE
    ));
    let snapshot = handle.snapshot(None).unwrap();
    assert_eq!(snapshot.requests, std::slice::from_ref(&request));

    // The request as read takes it.
    handle
        .answer_pending(answer(request.clone(), "proceed_once"))
        .unwrap();
    let answered = until(&handle, |snapshot| {
        !snapshot.busy && snapshot.requests.is_empty()
    });
    assert!(answered.request_readings.is_empty());
    assert!(answered.request_asked_at.is_empty());
    assert_eq!(handle.request_asked_at(&request.id), None);
    assert!(handle.request_asked_at_map().is_empty());
    // Sent again, as by a retry, it finds nothing to answer.
    assert!(matches!(
        handle.answer_pending(answer(request.clone(), "proceed_once")),
        Err(Rejection::Refused(reason)) if reason == crate::chat::REVIEW_SUPERSEDED
    ));
}

#[test]
fn a_plan_answered_outside_its_conversation_is_approved_only_to_ask_first() {
    struct Planning;
    impl Adapter for Planning {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::Ready(true),
                    Event::Request(plan()),
                    Event::Waiting(true),
                ],
                ..Default::default()
            })
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            let Command::Answer { request_id, .. } = command else {
                return Ok(Step::default());
            };
            Ok(Step {
                events: vec![
                    Event::RequestResolved { id: request_id },
                    Event::Waiting(false),
                ],
                ..Default::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    fn plan() -> super::super::Request {
        let choice = |id: &str| super::super::Choice {
            id: id.into(),
            label: id.into(),
            description: String::new(),
        };
        super::super::Request {
            kind: super::super::RequestKind::Plan,
            id: "plan".into(),
            title: "Plan".into(),
            description: "Add the table".into(),
            fields: Vec::new(),
            actions: vec![
                choice("approve:manual"),
                choice("approve:bypassPermissions"),
                choice("deny"),
                choice("cancel"),
            ],
            subject: None,
        }
    }
    let spec = json_lines_spec(Vec::new(), "/bin/cat");
    let mut initial = Planning.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle =
        LocalHandle::start(spec, Box::new(Planning), initial, store, None, |_| {}).unwrap();
    let asked = until(&handle, |snapshot| {
        snapshot.waiting && !snapshot.requests.is_empty()
    })
    .requests
    .remove(0);
    let answer = |action: &str| pending_answer(&asked, action);
    // A mode that edits without asking is chosen in the conversation.
    assert!(matches!(
        handle.answer_pending(answer("approve:bypassPermissions")),
        Err(Rejection::Refused(reason)) if reason == crate::chat::ANSWER_LASTING
    ));
    // Nor is one that ends the turn rather than refusing the plan.
    assert!(matches!(
        handle.answer_pending(answer("cancel")),
        Err(Rejection::Refused(reason)) if reason == crate::chat::ANSWER_NOT_PLAIN
    ));
    assert_eq!(
        handle.snapshot(None).unwrap().requests,
        std::slice::from_ref(&asked)
    );
    handle.answer_pending(answer("approve:manual")).unwrap();
    until(&handle, |snapshot| snapshot.requests.is_empty());
}

/// A provider that asks everything under one id of its own, and keeps what
/// it is answered. A file `sandboxed` where it starts puts it in a sandbox.
struct Reusing {
    answered: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    /// It moves to a new process next.
    restarts: bool,
}

impl Reusing {
    fn new(answered: &std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> Self {
        Self {
            answered: answered.clone(),
            restarts: false,
        }
    }
    fn asks(what: &str) -> Event {
        let choice = |id: &str| super::super::Choice {
            id: id.into(),
            label: id.into(),
            description: String::new(),
        };
        let change = what.strip_prefix("change ");
        Event::Request(super::super::Request {
            kind: super::super::RequestKind::Approval,
            id: "0".into(),
            title: "Approval".into(),
            subject: change.map(|end| {
                Box::new(crate::chat::Subject {
                    changes: vec![Self::change(end)],
                    ..Default::default()
                })
            }),
            description: change.map_or(what, |_| "Change a.rs").into(),
            fields: Vec::new(),
            actions: vec![choice("allow"), choice("deny")],
        })
    }
    /// The largest change a prompt carries, then `end` past it.
    fn change(end: &str) -> crate::chat::FileChange {
        crate::chat::FileChange {
            path: "/work/a.rs".into(),
            kind: crate::chat::ChangeKind::Updated,
            diff: format!(
                "@@ -1 +1 @@\n-a\n+{}{end}\n",
                "x".repeat(crate::chat::subject::MAX_CARRIED_PATCH)
            ),
            lines: crate::chat::LineOrigin::File,
            patch_too_large: false,
        }
    }
}

impl Adapter for Reusing {
    fn initialize(&mut self) -> Result<Step, String> {
        Ok(Step {
            events: vec![Event::Ready(true)],
            ..Default::default()
        })
    }
    fn command(&mut self, command: Command) -> Result<Step, String> {
        let reset = || Event::Reset {
            reason: "Loading the conversation again.".into(),
        };
        let event = match command {
            Command::Slash { command } if command == "restart" => {
                self.restarts = true;
                return Ok(Step::default());
            }
            Command::Slash { command } => {
                let events = if let Some(open) = command.strip_prefix("reload ") {
                    vec![reset(), Self::asks(open), Event::Ready(true)]
                } else if let Some(next) = command.strip_prefix("switch ") {
                    vec![reset(), Event::Ready(true), Self::asks(next)]
                } else {
                    vec![Self::asks(&command)]
                };
                return Ok(Step {
                    events,
                    ..Default::default()
                });
            }
            Command::Answer {
                request_id, action, ..
            } => {
                self.answered
                    .lock()
                    .unwrap()
                    .push(format!("{request_id} {action}"));
                Event::RequestResolved { id: request_id }
            }
            Command::RevisePlan {
                request_id, text, ..
            } => {
                self.answered
                    .lock()
                    .unwrap()
                    .push(format!("{request_id} {text}"));
                Event::RequestResolved { id: request_id }
            }
            _ => return Ok(Step::default()),
        };
        Ok(Step {
            events: vec![event],
            ..Default::default()
        })
    }
    fn receive(&mut self, frame: Value) -> Result<Step, String> {
        Ok(Step {
            events: frame["ask"].as_str().map(Self::asks).into_iter().collect(),
            ..Default::default()
        })
    }
    fn answer_declines(&self, request_id: &str, action: &str) -> bool {
        request_id == "0" && action == "deny"
    }
    fn answer_lasts(&self, request_id: &str, _: &str) -> Option<bool> {
        (request_id == "0").then_some(false)
    }
    fn delegation_restrictions(
        &self,
        process: &ProcessSpec,
    ) -> Vec<crate::agent_execution::permission::Restriction> {
        let sandboxed = process.working_directory.join("sandboxed").exists();
        sandboxed
            .then_some(crate::agent_execution::permission::Restriction::Sandbox)
            .into_iter()
            .collect()
    }
    fn take_restart(&mut self) -> Option<Result<super::super::protocol::ProviderRestart, String>> {
        std::mem::take(&mut self.restarts).then(|| {
            let mut adapter = Self::new(&self.answered);
            let initial = adapter.initialize()?;
            Ok(super::super::protocol::ProviderRestart {
                remove: Vec::new(),
                add: Vec::new(),
                adapter: Box::new(adapter),
                initial,
            })
        })
    }
}

#[test]
fn an_answer_goes_only_to_the_prompt_it_was_read_from() {
    let answered = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut adapter = Reusing::new(&answered);
    let spec = json_lines_spec(Vec::new(), "/bin/cat");
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(adapter), initial, store, None, |_| {}).unwrap();
    // The one prompt that waits, once it isn't `earlier`.
    let ask = |what: &str, earlier: Option<&super::super::Request>| {
        handle
            .command(Command::Slash {
                command: what.into(),
            })
            .unwrap();
        let snapshot = until(&handle, |snapshot| {
            !snapshot.requests.is_empty() && snapshot.requests.first() != earlier
        });
        assert_eq!(snapshot.requests.len(), 1, "{:?}", snapshot.requests);
        snapshot.requests[0].clone()
    };
    let settled = || until(&handle, |snapshot| snapshot.requests.is_empty());
    let answer = |request_id: &str, action: &str| Command::Answer {
        request_id: request_id.into(),
        action: action.into(),
        answers: Vec::new(),
    };
    let revise = |request_id: &str| Command::RevisePlan {
        request_id: request_id.into(),
        text: "smaller".into(),
        attachments: Vec::new(),
    };
    let gone = || Err(crate::chat::PROMPT_GONE.to_owned());

    // Asked something else under the same id while the first was being read.
    let listing = ask("ls", None);
    let removal = ask("rm -r build", Some(&listing));
    assert_eq!(removal.description, "rm -r build");
    for unread in [listing.id.as_str(), "0"] {
        assert_eq!(handle.command(answer(unread, "allow")), gone());
        assert_eq!(handle.command(revise(unread)), gone());
        assert_eq!(handle.decline_answer(answer(unread, "deny")), gone());
    }
    assert_eq!(handle.requests(), std::slice::from_ref(&removal));
    assert!(answered.lock().unwrap().is_empty());
    handle.command(answer(&removal.id, "allow")).unwrap();
    settled();
    assert_eq!(handle.command(answer(&removal.id, "allow")), gone());

    // The same again, once it was answered, is another prompt.
    let again = ask("rm -r build", None);
    assert_ne!(again.id, removal.id);
    assert_eq!(handle.command(answer(&removal.id, "allow")), gone());
    assert_eq!(
        handle.decline_answer(answer(&again.id, "allow")),
        Err(NOT_A_DECLINE.to_owned())
    );
    handle.decline_answer(answer(&again.id, "deny")).unwrap();
    settled();
    let plan = ask("plan", None);
    handle.command(revise(&plan.id)).unwrap();
    settled();
    assert_eq!(
        *answered.lock().unwrap(),
        ["0 allow", "0 deny", "0 smaller"]
    );

    // Two changes that differ only past what a prompt carries.
    let one = ask("change one", None);
    let two = ask("change two", Some(&one));
    assert_ne!(one.id, two.id);
    assert_eq!(handle.command(answer(&one.id, "allow")), gone());
    assert_eq!(answered.lock().unwrap().len(), 3);
}

#[test]
fn a_prompt_keeps_its_id_through_a_reload_and_no_longer() {
    let answered = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut adapter = Reusing::new(&answered);
    let spec = json_lines_spec(Vec::new(), "/bin/cat");
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(adapter), initial, store, None, |_| {}).unwrap();
    let slash = |command: &str| {
        handle
            .command(Command::Slash {
                command: command.into(),
            })
            .unwrap();
    };
    let allow = |request_id: &str| Command::Answer {
        request_id: request_id.into(),
        action: "allow".into(),
        answers: Vec::new(),
    };
    let gone = || Err(crate::chat::PROMPT_GONE.to_owned());
    // The id of the prompt that waits, once it isn't `earlier`.
    let asked = |earlier: &str| {
        until(&handle, |snapshot| {
            snapshot
                .requests
                .first()
                .is_some_and(|request| request.id != earlier)
        })
        .requests
        .remove(0)
        .id
    };

    slash("ls");
    let open = asked("");
    slash("reload ls");
    // Taken after the reload, this finds the prompt still waiting.
    assert_eq!(
        handle.decline_answer(allow(&open)),
        Err(NOT_A_DECLINE.to_owned())
    );
    // Asked in what follows a reset, the same is another prompt.
    slash("switch ls");
    let next = asked(&open);
    assert_eq!(handle.command(allow(&open)), gone());

    // So is what a new process asks under the id the old one used.
    slash("restart");
    until(&handle, |snapshot| snapshot.requests.is_empty());
    assert_eq!(handle.command(allow(&next)), gone());
    slash("ls");
    let restarted = asked("");
    assert!(restarted != open && restarted != next);
    for earlier in [&open, &next] {
        assert_eq!(handle.command(allow(earlier)), gone());
    }
    assert!(answered.lock().unwrap().is_empty());
    handle.command(allow(&restarted)).unwrap();
    until(&handle, |snapshot| snapshot.requests.is_empty());
    assert_eq!(*answered.lock().unwrap(), ["0 allow"]);
}

/// The settings that restrict a process are read as it starts. Its agent can
/// edit them from then on, which counts for the next process alone.
#[test]
fn what_restricts_a_process_is_read_as_it_starts() {
    use crate::agent_execution::permission::Restriction;
    let directory = tempfile::tempdir().unwrap();
    let sandboxed = directory.path().join("sandboxed");
    std::fs::write(&sandboxed, "").unwrap();
    let mut spec = json_lines_spec(Vec::new(), "/bin/cat");
    spec.working_directory = directory.path().into();
    let mut adapter = Reusing::new(&Default::default());
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(adapter), initial, store, None, |_| {}).unwrap();
    let restart = || {
        let command = "restart".into();
        handle.command(Command::Slash { command }).unwrap();
    };
    until(&handle, |snapshot| snapshot.ready);
    std::fs::remove_file(&sandboxed).unwrap();
    assert_eq!(handle.delegation_restrictions(), [Restriction::Sandbox]);

    restart();
    until(&handle, |_| handle.delegation_restrictions().is_empty());
    std::fs::write(&sandboxed, "").unwrap();
    assert_eq!(handle.delegation_restrictions(), []);

    restart();
    until(&handle, |_| !handle.delegation_restrictions().is_empty());
}

/// A shared server outlasts the attachment that showed its prompt, and asks
/// it again of the next one.
#[test]
fn a_prompt_keeps_its_id_for_the_next_attachment_to_its_server() {
    use std::os::unix::fs::MetadataExt;
    use tungstenite::Message;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("codex.sock");
    let listener = crate::descriptor::bind(&path).unwrap();
    let metadata = std::fs::metadata(&path).unwrap();
    let server = thread::spawn(move || {
        for _ in 0..2 {
            let (stream, _) = crate::descriptor::accept(&listener).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            socket
                .send(Message::Text(json!({"ask": "ls"}).to_string().into()))
                .unwrap();
            // Reading on also answers the attachment's close.
            while socket.read().is_ok() {}
        }
    });
    let answered = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let attach = || {
        let mut spec = json_lines_spec(Vec::new(), "/nonexistent/shared-codex");
        spec.transport = TransportSpec::UnixWebSocket {
            socket: path.clone(),
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        let mut adapter = Reusing::new(&answered);
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let handle =
            LocalHandle::start(spec, Box::new(adapter), initial, store, None, |_| {}).unwrap();
        let asked = until(&handle, |snapshot| !snapshot.requests.is_empty())
            .requests
            .remove(0);
        (handle, asked)
    };
    let (first, read) = attach();
    assert_ne!(read.id, "0");
    first.close().unwrap();
    let (second, asked) = attach();
    assert_eq!(asked, read);
    second
        .command(Command::Answer {
            request_id: read.id,
            action: "allow".into(),
            answers: Vec::new(),
        })
        .unwrap();
    until(&second, |snapshot| snapshot.requests.is_empty());
    assert_eq!(*answered.lock().unwrap(), ["0 allow"]);
    second.close().unwrap();
    server.join().unwrap();
}

/// An adapter that asks what `inner` asked and reads it as `inner` does,
/// answering any request itself, for an actor test that needs a provider's
/// own reading without its process.
struct Asking {
    inner: Box<dyn Adapter>,
    asked: Vec<super::super::Request>,
    /// Requests `inner` is made to let go of before it is asked again.
    forget: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Adapter for Asking {
    fn initialize(&mut self) -> Result<Step, String> {
        let mut events = vec![Event::Ready(true)];
        events.extend(self.asked.iter().cloned().map(Event::Request));
        events.push(Event::Waiting(true));
        Ok(Step {
            events,
            ..Default::default()
        })
    }
    fn command(&mut self, command: Command) -> Result<Step, String> {
        let Command::Answer { request_id, .. } = command else {
            return Ok(Step::default());
        };
        Ok(Step {
            events: vec![
                Event::RequestResolved { id: request_id },
                Event::Waiting(false),
            ],
            ..Default::default()
        })
    }
    fn receive(&mut self, _: Value) -> Result<Step, String> {
        Ok(Step::default())
    }
    fn answer_declines(&self, request_id: &str, action: &str) -> bool {
        self.inner.answer_declines(request_id, action)
    }
    fn answer_lasts(&self, request_id: &str, action: &str) -> Option<bool> {
        self.inner.answer_lasts(request_id, action)
    }
    fn only_a_person_answers(&self, request: &super::super::Request) -> Option<bool> {
        self.inner.only_a_person_answers(request)
    }
    fn plain_answer(
        &self,
        request: &super::super::Request,
        action: &str,
    ) -> Option<crate::chat::PlainAnswer> {
        if self.forget.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        self.inner.plain_answer(request, action)
    }
    fn approval_line(&self, request: &super::super::Request) -> Option<crate::chat::ApprovalLine> {
        self.inner.approval_line(request)
    }
}

/// A Codex adapter attached to `parent-exact`, without its process, and the
/// request it shows for `params` asked with `method`.
fn codex_asked(
    directory: &std::path::Path,
    method: &str,
    params: Value,
) -> (Box<dyn Adapter>, super::super::Request) {
    let mut adapter = codex_child_name_adapter(directory);
    let hello = adapter.initialize().unwrap();
    let initialized = adapter
        .receive(json!({"id":hello.writes[0]["id"],"result":{
            "codexHome":directory.to_str().unwrap(),"userAgent":"codex-answer-fixture"
        }}))
        .unwrap();
    let initialized = super::super::protocol::codex::answer_until_resume(
        adapter.as_mut(),
        initialized,
        &json!({"result":{"config":{},"layers":[]}}),
    )
    .unwrap();
    let attach = initialized
        .writes
        .iter()
        .find(|frame| frame["method"] == "thread/resume")
        .unwrap();
    adapter
        .receive(json!({"id":attach["id"],"result":{
            "thread":{"id":"parent-exact","status":{"type":"idle"}},
            "initialTurnsPage":{"data":[],"nextCursor":null}
        }}))
        .unwrap();
    let mut params = params;
    params["threadId"] = json!("parent-exact");
    params["turnId"] = json!("turn");
    params["itemId"] = json!("item");
    let step = adapter
        .receive(json!({"id": 41, "method": method, "params": params}))
        .unwrap();
    (adapter, asked_in(step))
}

/// The request `step` shows.
fn asked_in(step: Step) -> super::super::Request {
    step.events
        .into_iter()
        .find_map(|event| match event {
            Event::Request(request) => Some(request),
            _ => None,
        })
        .unwrap()
}

fn pending_answer(expected: &super::super::Request, action: &str) -> crate::chat::PendingAnswer {
    crate::chat::PendingAnswer {
        answer: Command::Answer {
            request_id: expected.id.clone(),
            action: action.into(),
            answers: Vec::new(),
        },
        expected: expected.clone(),
        expires_at_ms: crate::chat::now_ms().unwrap() + 60_000,
    }
}

fn asking(
    inner: Box<dyn Adapter>,
    asked: &super::super::Request,
) -> (LocalHandle, std::sync::Arc<std::sync::atomic::AtomicBool>) {
    let forget = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut adapter = Asking {
        inner,
        asked: vec![asked.clone()],
        forget: forget.clone(),
    };
    let spec = json_lines_spec(Vec::new(), "/bin/cat");
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(adapter), initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| {
        snapshot.waiting && !snapshot.requests.is_empty()
    });
    (handle, forget)
}

/// Codex grants a permission for the rest of the turn, past this one
/// request, so one tap outside the conversation only refuses it.
#[test]
fn a_codex_grant_for_the_turn_is_not_answered_outside_its_conversation() {
    let directory = tempfile::tempdir().unwrap();
    let (codex, request) = codex_asked(
        directory.path(),
        "item/permissions/requestApproval",
        json!({"permissions": {"network": true}}),
    );
    let (handle, _) = asking(codex, &request);
    let request = handle.requests()[0].clone();
    assert!(handle.request_summary(None).unwrap().quick.is_empty());
    assert!(matches!(
        handle.answer_pending(pending_answer(&request, "grant-session")),
        Err(Rejection::Refused(reason)) if reason == crate::chat::ANSWER_LASTING
    ));
    assert!(matches!(
        handle.answer_pending(pending_answer(&request, "grant-turn")),
        Err(Rejection::Refused(reason)) if reason == crate::chat::ANSWER_NOT_PLAIN
    ));
    handle
        .answer_pending(pending_answer(&request, "deny"))
        .unwrap();
    until(&handle, |snapshot| snapshot.requests.is_empty());
}

fn reviewed_answer(
    expected: &super::super::Request,
    action: Option<&str>,
    declines: bool,
) -> crate::chat::ReviewedAnswer {
    let crate::chat::PendingAnswer {
        expected,
        answer,
        expires_at_ms,
    } = pending_answer(expected, action.unwrap_or_default());
    crate::chat::ReviewedAnswer {
        expected,
        answer: action.map(|_| answer),
        declines,
        note: crate::chat::Item {
            id: format!("{}test", crate::automations::prompts::NOTE_ID_PREFIX),
            role: super::super::Role::System,
            content: ItemContent::Text {
                text: "Reviewed".into(),
                thinking: false,
                phase: Default::default(),
            },
            started_at: None,
            at: None,
        },
        expires_at_ms,
    }
}

/// What Codex marks for a person, or asks for in a way this version doesn't
/// know, no reviewer answers, and an agent sent as one may only refuse. The
/// conversation itself checks, however the answer got there.
#[test]
fn only_the_person_answers_what_codex_leaves_to_a_person() {
    let command = "item/commandExecution/requestApproval";
    let refused = |answered: Result<(), Rejection>| {
        assert!(
            matches!(
                &answered,
                Err(Rejection::Refused(reason)) if reason == crate::chat::PERSON_ONLY
            ),
            "{answered:?}"
        );
    };
    for (method, params, allow, decline) in [
        (
            command,
            json!({"command": "make release", "kind": "humanCommand"}),
            "accept",
            "decline",
        ),
        // A kind of request this version doesn't know, whatever it says.
        (
            command,
            json!({"command": "make", "kind": "somethingNew"}),
            "accept",
            "decline",
        ),
        (
            command,
            json!({"kind": "somethingNew", "networkApprovalContext": {"host": "a.example"}}),
            "accept",
            "decline",
        ),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let (codex, request) = codex_asked(directory.path(), method, params.clone());
        // What the daemon reads of the request says the same.
        assert!(request.only_a_person_answers(), "{request:?}");
        let (handle, _) = asking(codex, &request);
        let request = handle.requests()[0].clone();
        // A phone's list and a notification offer no tap that would allow it.
        assert!(
            handle
                .request_summary(None)
                .is_none_or(|summary| summary.quick.iter().all(|quick| quick.action != allow))
        );
        let answer = |action: &str| pending_answer(&request, action).answer;
        for (action, declines) in [(allow, false), (decline, true)] {
            refused(handle.answer_reviewed(reviewed_answer(&request, Some(action), declines)));
            refused(handle.answer_by_agent(answer(action)));
        }
        assert_eq!(
            handle.decline_answer(answer(allow)).unwrap_err(),
            NOT_A_DECLINE
        );
        // Leaving it for the person only adds the reviewer's note.
        handle
            .answer_reviewed(reviewed_answer(&request, None, false))
            .unwrap();
        assert_eq!(
            handle.snapshot(None).unwrap().requests,
            std::slice::from_ref(&request)
        );
        handle.command(answer(allow)).unwrap();
        until(&handle, |snapshot| snapshot.requests.is_empty());

        // Turning it down is open to any agent.
        let (codex, request) = codex_asked(directory.path(), method, params);
        let (handle, _) = asking(codex, &request);
        let request = handle.requests()[0].clone();
        handle
            .decline_answer(pending_answer(&request, decline).answer)
            .unwrap();
        until(&handle, |snapshot| snapshot.requests.is_empty());
    }
}

/// What Codex offers no way to allow for the one request alone, a reviewer and
/// an agent may still refuse; more access they give for the turn at most.
#[test]
fn what_codex_cant_allow_once_can_be_refused_by_anyone_who_answers() {
    let files = "item/fileChange/requestApproval";
    for (method, params, allow, decline, for_the_turn) in [
        (
            "item/commandExecution/requestApproval",
            json!({"command": "make", "availableDecisions": ["acceptForSession", "decline"]}),
            "decision-0",
            "decision-1",
            None,
        ),
        (
            files,
            json!({"grantRoot": "/work"}),
            "accept",
            "decline",
            None,
        ),
        // A folder in a form this version can't read is asked for all the same.
        (
            files,
            json!({"grantRoot": {"paths": ["/"]}}),
            "accept",
            "decline",
            None,
        ),
        (
            "item/permissions/requestApproval",
            json!({"permissions": {"network": true}}),
            "grant-session",
            "deny",
            Some("grant-turn"),
        ),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let ask = || {
            let (codex, request) = codex_asked(directory.path(), method, params.clone());
            assert!(!request.only_a_person_answers(), "{request:?}");
            let (handle, _) = asking(codex, &request);
            let request = handle.requests()[0].clone();
            (handle, request)
        };
        let answer =
            |request: &super::super::Request, action: &str| pending_answer(request, action).answer;
        let (handle, request) = ask();
        for refused in [
            handle.answer_reviewed(reviewed_answer(&request, Some(allow), false)),
            handle.answer_by_agent(answer(&request, allow)),
        ] {
            assert!(
                matches!(
                    &refused,
                    Err(Rejection::Refused(reason)) if reason == crate::chat::REVIEW_LASTING
                ),
                "{refused:?}"
            );
        }
        handle
            .answer_reviewed(reviewed_answer(&request, Some(decline), true))
            .unwrap();
        until(&handle, |snapshot| snapshot.requests.is_empty());
        let (handle, request) = ask();
        handle.answer_by_agent(answer(&request, decline)).unwrap();
        until(&handle, |snapshot| snapshot.requests.is_empty());
        if let Some(turn) = for_the_turn {
            let (handle, request) = ask();
            handle
                .answer_reviewed(reviewed_answer(&request, Some(turn), false))
                .unwrap();
            until(&handle, |snapshot| snapshot.requests.is_empty());
        }
    }
}

/// What an automation's reply makes of the decisions Codex lists itself is what
/// the conversation takes it for, so a refusal settles the request as an
/// approval does.
#[test]
fn a_reviewer_answers_with_a_decision_codex_lists() {
    use crate::automations::prompts::{Said, resolve};
    for (reply, action) in [("Allowed.", "decision-0"), ("Denied.", "decision-1")] {
        let directory = tempfile::tempdir().unwrap();
        let (codex, request) = codex_asked(
            directory.path(),
            "item/commandExecution/requestApproval",
            json!({"command": "make", "availableDecisions": ["accept", "decline", "cancel"]}),
        );
        let (handle, _) = asking(codex, &request);
        let request = handle.requests()[0].clone();
        let resolution = resolve(&request, &Said::read(reply).unwrap()).unwrap();
        assert_eq!(
            resolution.answer,
            Some(Command::Answer {
                request_id: request.id.clone(),
                action: action.into(),
                answers: Vec::new(),
            })
        );
        let declines = action == "decision-1";
        // One that says otherwise is still refused.
        assert!(matches!(
            handle.answer_reviewed(reviewed_answer(&request, Some(action), !declines)),
            Err(Rejection::Refused(reason)) if reason == crate::chat::REVIEW_DECLINES_OTHERWISE
        ));
        handle
            .answer_reviewed(reviewed_answer(&request, Some(action), declines))
            .unwrap();
        until(&handle, |snapshot| snapshot.requests.is_empty());
    }
}

/// `Request::declined_by` and `Request::answered_by` agree with the Codex and
/// ACP adapters on opaque decisions, including Codex `cancel` (stopping the turn) and ACP options
/// whose IDs or labels mislead by themselves.
#[test]
fn request_declined_by_matches_codex_and_acp_adapters() {
    let directory = tempfile::tempdir().unwrap();
    let (codex, request) = codex_asked(
        directory.path(),
        "item/commandExecution/requestApproval",
        json!({"command": "make", "availableDecisions": ["accept", "decline", "cancel"]}),
    );
    let (handle, _) = asking(codex, &request);
    let shown = handle.requests()[0].clone();
    fn action<'a>(req: &'a crate::chat::Request, id: &str) -> &'a crate::chat::Choice {
        req.actions
            .iter()
            .find(|choice| choice.id == id)
            .unwrap_or_else(|| panic!("missing action {id} in {:?}", req.actions))
    }
    assert_eq!(shown.declined_by(action(&shown, "decision-0")), Some(false));
    assert_eq!(shown.declined_by(action(&shown, "decision-1")), Some(true));
    assert_eq!(shown.declined_by(action(&shown, "decision-2")), Some(true));
    assert_eq!(handle.plain_answer(&shown.id, "decision-2"), None);

    let launch = super::super::Launch {
        provider: crate::agent::Provider::Omp,
        recipe: crate::model::LaunchRecipe {
            program: "/opt/fake-acp-agent".into(),
            arguments: Vec::new(),
            working_directory: directory.path().into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: None,
    };
    let (_spec, mut adapter) =
        super::super::protocol::acp::create(&super::super::protocol::acp::TEST_PROFILE, &launch)
            .unwrap();
    let init = adapter.initialize().unwrap();
    let opened = adapter
        .receive(json!({
            "jsonrpc": "2.0",
            "id": init.writes[0]["id"],
            "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": true}}
        }))
        .unwrap();
    adapter
        .receive(json!({
            "jsonrpc": "2.0",
            "id": opened.writes[0]["id"],
            "result": {"sessionId": "acp-session-1"}
        }))
        .unwrap();
    adapter
        .command(Command::Prompt {
            text: "go".into(),
            attachments: Vec::new(),
            mode: super::super::PromptMode::Send,
        })
        .unwrap();
    let step = adapter
        .receive(json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/request_permission",
            "params": {
                "sessionId": "acp-session-1",
                "toolCall": {"toolCallId": "t1"},
                "options": [
                    {"optionId": "cancel", "name": "Always allow", "kind": "allow_always"},
                    {"optionId": "deny", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "always_refuse", "name": "Always refuse", "kind": "reject_once"},
                    {"optionId": "reject_forever", "name": "Reject always", "kind": "reject_always"}
                ]
            }
        }))
        .unwrap();
    let Some(Event::Request(request)) = step
        .events
        .into_iter()
        .find(|event| matches!(event, Event::Request(_)))
    else {
        panic!("expected ACP permission request");
    };
    let (handle, _) = asking(adapter, &request);
    let shown = handle.requests()[0].clone();
    let cancel = action(&shown, "cancel");
    let deny = action(&shown, "deny");
    let always_refuse = action(&shown, "always_refuse");
    let reject_forever = action(&shown, "reject_forever");
    assert_eq!(shown.declined_by(cancel), None);
    assert_eq!(shown.declined_by(deny), Some(false));
    assert_eq!(shown.declined_by(always_refuse), Some(true));
    assert_eq!(shown.declined_by(reject_forever), None);
    use crate::chat::subject::Answered;
    assert_eq!(shown.answered_by(cancel), Some(Answered::Allowed));
    assert_eq!(shown.answered_by(reject_forever), Some(Answered::Refused));
    assert!(crate::automations::prompts::outlasts_chat(cancel));
    assert!(!crate::automations::prompts::outlasts_chat(always_refuse));
    assert!(crate::automations::prompts::outlasts_chat(reject_forever));
}

/// An agent gives the answers that hold for one request, never one that lasts.
#[test]
fn an_agent_answers_a_request_only_for_that_request_alone() {
    let directory = tempfile::tempdir().unwrap();
    let asked = || {
        codex_asked(
            directory.path(),
            "item/fileChange/requestApproval",
            json!({"reason": "Fix it"}),
        )
    };
    let (codex, request) = asked();
    assert!(!request.only_a_person_answers());
    let (handle, _) = asking(codex, &request);
    let request = handle.requests()[0].clone();
    let answer = |action: &str| pending_answer(&request, action).answer;
    assert!(matches!(
        handle.answer_by_agent(answer("acceptForSession")),
        Err(Rejection::Refused(reason)) if reason == crate::chat::REVIEW_LASTING
    ));
    handle.answer_by_agent(answer("accept")).unwrap();
    until(&handle, |snapshot| snapshot.requests.is_empty());
    // Sent again, it finds nothing to answer.
    assert!(matches!(
        handle.answer_by_agent(answer("accept")),
        Err(Rejection::Refused(reason)) if reason == crate::chat::PROMPT_GONE
    ));
    let (codex, request) = asked();
    let (handle, _) = asking(codex, &request);
    let request = handle.requests()[0].clone();
    handle
        .decline_answer(pending_answer(&request, "decline").answer)
        .unwrap();
    until(&handle, |snapshot| snapshot.requests.is_empty());
}

/// What the provider doesn't know, a request or an action, is never read as
/// one anybody may answer: only the person's answer goes to it.
#[test]
fn only_the_person_answers_what_the_provider_does_not_know() {
    let directory = tempfile::tempdir().unwrap();
    let asked = || {
        codex_asked(
            directory.path(),
            "item/fileChange/requestApproval",
            json!({"reason": "Fix it"}),
        )
    };
    let refused_to_others = |handle: &LocalHandle, shown: &super::super::Request, action: &str| {
        for answered in [
            handle.answer_reviewed(reviewed_answer(shown, Some(action), false)),
            handle.answer_by_agent(pending_answer(shown, action).answer),
        ] {
            assert!(
                matches!(
                    &answered,
                    Err(Rejection::Refused(reason)) if reason == crate::chat::PERSON_ONLY
                ),
                "{answered:?}"
            );
        }
        assert_eq!(
            handle
                .decline_answer(pending_answer(shown, action).answer)
                .unwrap_err(),
            NOT_A_DECLINE
        );
        assert_eq!(
            handle.snapshot(None).unwrap().requests,
            std::slice::from_ref(shown)
        );
    };

    // Shown under an ID that isn't the provider's.
    let (codex, mut shown) = asked();
    shown.id = "another-request".into();
    let (handle, _) = asking(codex, &shown);
    let shown = handle.requests()[0].clone();
    for action in ["accept", "decline"] {
        refused_to_others(&handle, &shown, action);
    }
    handle
        .command(pending_answer(&shown, "accept").answer)
        .unwrap();
    until(&handle, |snapshot| snapshot.requests.is_empty());

    // Shown with an action the provider didn't offer: none of it is read.
    let (codex, mut shown) = asked();
    shown.actions.push(super::super::Choice {
        id: "another-action".into(),
        label: "Another action".into(),
        description: String::new(),
    });
    let (handle, _) = asking(codex, &shown);
    let shown = handle.requests()[0].clone();
    for action in ["another-action", "accept"] {
        refused_to_others(&handle, &shown, action);
    }

    // An action the request wasn't shown with.
    let (codex, shown) = asked();
    let (handle, _) = asking(codex, &shown);
    let shown = handle.requests()[0].clone();
    assert!(matches!(
        handle.answer_by_agent(pending_answer(&shown, "another-action").answer),
        Err(Rejection::Refused(reason)) if reason == crate::chat::PERSON_ONLY
    ));
    handle
        .answer_by_agent(pending_answer(&shown, "accept").answer)
        .unwrap();
    until(&handle, |snapshot| snapshot.requests.is_empty());
}

/// `provider`'s adapter without its process, and a request it shows that can
/// be allowed once, for longer where the provider offers that, or refused.
fn provider_asked(
    provider: crate::agent::Provider,
    directory: &std::path::Path,
) -> (Box<dyn Adapter>, super::super::Request) {
    use crate::agent::Provider;
    if provider == Provider::Codex {
        return codex_asked(
            directory,
            "item/fileChange/requestApproval",
            json!({"reason": "Fix it"}),
        );
    }
    let launch = super::super::Launch {
        // The Agent Client Protocol's test profile reads no provider's records.
        provider: match provider {
            Provider::Claude => provider,
            _ => Provider::Omp,
        },
        session_id: None,
        recipe: crate::model::LaunchRecipe {
            program: "/nonexistent/provider".into(),
            arguments: Vec::new(),
            working_directory: directory.into(),
            environment: BTreeMap::from([("HOME".into(), directory.to_str().unwrap().into())]),
            unset_environment: Default::default(),
        },
        draft_model: None,
    };
    let (mut adapter, frame) = match provider {
        Provider::Claude => (
            super::super::protocol::create_for_environment(&launch)
                .unwrap()
                .1,
            json!({"type": "control_request", "request_id": "0", "request": {
                "subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": "tool",
                "input": {"command": "git push"},
                "permission_suggestions": [{"type": "addRules", "behavior": "allow",
                    "destination": "session",
                    "rules": [{"toolName": "Bash", "ruleContent": "git push"}]}],
            }}),
        ),
        Provider::Omp => (
            super::super::protocol::create_for_environment(&launch)
                .unwrap()
                .1,
            json!({"type": "extension_ui_request", "id": "0", "method": "confirm",
                "title": "Allow write?", "message": "src/main.rs"}),
        ),
        // Any agent that speaks the Agent Client Protocol asks alike.
        _ => {
            let mut adapter = super::super::protocol::acp::create(
                &super::super::protocol::acp::TEST_PROFILE,
                &launch,
            )
            .unwrap()
            .1;
            let hello = adapter.initialize().unwrap();
            let open = adapter
                .receive(
                    json!({"jsonrpc": "2.0", "id": hello.writes[0]["id"], "result": {
                    "protocolVersion": 1, "agentCapabilities": {}}}),
                )
                .unwrap();
            adapter
                .receive(
                    json!({"jsonrpc": "2.0", "id": open.writes[0]["id"], "result": {
                    "sessionId": "session"}}),
                )
                .unwrap();
            (
                adapter,
                json!({"jsonrpc": "2.0", "id": 0, "method": "session/request_permission",
                    "params": {"sessionId": "session",
                        "toolCall": {"toolCallId": "run", "title": "Build", "kind": "execute",
                            "status": "pending"},
                        "options": [
                            {"optionId": "once", "name": "Allow", "kind": "allow_once"},
                            {"optionId": "keep", "name": "Always allow", "kind": "allow_always"},
                            {"optionId": "no", "name": "Reject", "kind": "reject_once"}]}}),
            )
        }
    };
    let request = asked_in(adapter.receive(frame).unwrap());
    (adapter, request)
}

/// The conversation shows a request under an id of its own, and each provider
/// still reads the answer to it: a reviewer and an agent give one that holds
/// for that request, and neither gives one that lasts.
#[test]
fn a_reviewer_and_an_agent_answer_each_provider_by_the_id_shown() {
    use crate::agent::Provider;
    for (provider, once, lasting, refusal) in [
        (Provider::Claude, "allow", Some("allow_session"), "deny"),
        (
            Provider::Codex,
            "accept",
            Some("acceptForSession"),
            "decline",
        ),
        (Provider::Antigravity, "once", Some("keep"), "no"),
        (Provider::Omp, "submit", None, "cancel"),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let ask = || {
            let (adapter, asked) = provider_asked(provider, directory.path());
            let (handle, _) = asking(adapter, &asked);
            let shown = handle.requests()[0].clone();
            assert_ne!(shown.id, asked.id, "{provider:?}");
            (handle, shown)
        };
        let answered = |handle: &LocalHandle, result: Result<(), Rejection>| {
            assert!(result.is_ok(), "{provider:?}: {result:?}");
            until(handle, |snapshot| snapshot.requests.is_empty());
        };
        let (handle, shown) = ask();
        if let Some(lasting) = lasting {
            // A card files it under the yes it widens.
            let choice = shown.actions.iter().find(|choice| choice.id == lasting);
            assert_eq!(
                choice.and_then(|choice| shown.answered_by(choice)),
                Some(crate::chat::subject::Answered::Allowed),
                "{provider:?}"
            );
            for refused in [
                handle.answer_reviewed(reviewed_answer(&shown, Some(lasting), false)),
                handle.answer_by_agent(pending_answer(&shown, lasting).answer),
            ] {
                assert!(
                    matches!(
                        &refused,
                        Err(Rejection::Refused(reason)) if reason == crate::chat::REVIEW_LASTING
                    ),
                    "{provider:?}: {refused:?}"
                );
            }
        }
        assert_eq!(handle.requests(), std::slice::from_ref(&shown));
        let reviewed = handle.answer_reviewed(reviewed_answer(&shown, Some(once), false));
        answered(&handle, reviewed);
        let (handle, shown) = ask();
        let by_agent = handle.answer_by_agent(pending_answer(&shown, once).answer);
        answered(&handle, by_agent);
        let (handle, shown) = ask();
        let reviewed = handle.answer_reviewed(reviewed_answer(&shown, Some(refusal), true));
        answered(&handle, reviewed);
        let (handle, shown) = ask();
        let declined = handle.decline_answer(pending_answer(&shown, refusal).answer);
        answered(&handle, declined.map_err(Rejection::Refused));

        // One that can't be allowed for itself alone can still be refused.
        if lasting.is_none() {
            continue;
        }
        let only_lasting = || {
            let (adapter, mut asked) = provider_asked(provider, directory.path());
            asked.actions.retain(|choice| choice.id != once);
            let (handle, _) = asking(adapter, &asked);
            let shown = handle.requests()[0].clone();
            (handle, shown)
        };
        let (handle, shown) = only_lasting();
        let reviewed = handle.answer_reviewed(reviewed_answer(&shown, Some(refusal), true));
        answered(&handle, reviewed);
        let (handle, shown) = only_lasting();
        let by_agent = handle.answer_by_agent(pending_answer(&shown, refusal).answer);
        answered(&handle, by_agent);
    }
}

/// An answer that lasts by the provider's reading alone, whatever its words
/// say, is refused from outside the conversation, to the person as well.
#[test]
fn an_answer_the_provider_keeps_is_refused_by_the_id_shown() {
    let directory = tempfile::tempdir().unwrap();
    let (acp, mut asked) = provider_asked(crate::agent::Provider::Antigravity, directory.path());
    for action in &mut asked.actions {
        action.label.clone_from(&action.id);
        action.description.clear();
    }
    assert!(asked.answers_alone("keep"));
    let (handle, _) = asking(acp, &asked);
    let shown = handle.requests()[0].clone();
    for (refused, why) in [
        (
            handle.answer_pending(pending_answer(&shown, "keep")),
            crate::chat::ANSWER_LASTING,
        ),
        (
            handle.answer_reviewed(reviewed_answer(&shown, Some("keep"), false)),
            crate::chat::REVIEW_LASTING,
        ),
        (
            handle.answer_by_agent(pending_answer(&shown, "keep").answer),
            crate::chat::REVIEW_LASTING,
        ),
    ] {
        assert!(
            matches!(&refused, Err(Rejection::Refused(reason)) if reason == why),
            "{refused:?}"
        );
    }
    handle
        .answer_pending(pending_answer(&shown, "once"))
        .unwrap();
    until(&handle, |snapshot| snapshot.requests.is_empty());
}

/// A Codex command run as asked in the session's directory is offered in
/// one tap; once Codex lets go of the request, an answer to it finds it
/// gone rather than not allowed.
#[test]
fn a_codex_command_is_answered_by_its_reading_until_codex_lets_it_go() {
    let directory = tempfile::tempdir().unwrap();
    let (codex, request) = codex_asked(
        directory.path(),
        "item/commandExecution/requestApproval",
        json!({"command": "cargo fetch", "cwd": directory.path()}),
    );
    let (handle, forget) = asking(codex, &request);
    let request = handle.requests()[0].clone();
    let summary = handle.request_summary(Some(directory.path())).unwrap();
    assert_eq!(summary.summary, "Run: cargo fetch");
    assert_eq!(
        summary
            .quick
            .iter()
            .map(|quick| quick.action.as_str())
            .collect::<Vec<_>>(),
        ["accept", "decline"]
    );
    assert!(matches!(
        handle.answer_pending(pending_answer(&request, "cancel")),
        Err(Rejection::Refused(reason)) if reason == crate::chat::ANSWER_NOT_PLAIN
    ));
    forget.store(true, std::sync::atomic::Ordering::Release);
    assert!(matches!(
        handle.answer_pending(pending_answer(&request, "accept")),
        Err(Rejection::Refused(reason)) if reason == crate::chat::REVIEW_SUPERSEDED
    ));
}

fn json_lines_spec(arguments: Vec<String>, program: &str) -> ProcessSpec {
    ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: program.into(),
        arguments,
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    }
}

// Providers that did not opt in keep the immediate failure on non-JSON
// output, both when the process exits cleanly and while it stays alive.
#[test]
fn non_json_stdout_fails_visibly_instead_of_scraping_ansi() {
    for spec in [
        json_lines_spec(vec!["not-json\\n".into()], "/usr/bin/printf"),
        json_lines_spec(
            vec!["-c".into(), "echo not-json; exec sleep 60".into()],
            "/bin/sh",
        ),
    ] {
        let mut initial = Step::default();
        let store = preflight(&spec, &mut initial).unwrap();
        let handle =
            LocalHandle::start(spec, Box::new(Echo), initial, store, None, |_| {}).unwrap();
        let snapshot = until(&handle, |snapshot| snapshot.error.is_some());
        assert!(
            snapshot
                .error
                .as_deref()
                .unwrap()
                .contains("Unsupported provider stdout"),
            "{snapshot:?}"
        );
        handle
            .close()
            .expect("failed provider can be explicitly retired");
    }
}

#[test]
fn only_providers_that_opt_in_tolerate_stdout_noise() {
    let recipe = crate::model::LaunchRecipe {
        program: "/bin/false".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    };
    assert!(ProcessSpec::from(&recipe).stdout_noise.is_none());
    let launch = super::super::Launch {
        provider: crate::agent::Provider::Claude,
        recipe,
        session_id: None,
        draft_model: None,
    };
    let (spec, _) = super::super::protocol::claude::create(&launch).unwrap();
    assert!(spec.stdout_noise.is_some());
}

fn provider_with_noisy_stdout(
    directory: &std::path::Path,
    provider: crate::agent::Provider,
    glue_prefix: &str,
) -> LocalHandle {
    use std::os::unix::fs::PermissionsExt;

    prepare_python_provider_fixture(directory);
    let program = directory.join(match provider {
        crate::agent::Provider::Codex => "codex",
        crate::agent::Provider::Omp => "omp",
        _ => unreachable!(),
    });
    std::fs::write(
        &program,
        include_str!("../../../../../tests/fixtures/provider-stdout-noise.py"),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let launch = super::super::Launch {
        provider,
        recipe: crate::model::LaunchRecipe {
            program: program.to_string_lossy().into_owned(),
            arguments: Vec::new(),
            working_directory: directory.into(),
            environment: BTreeMap::from([
                ("HOME".into(), directory.to_string_lossy().into_owned()),
                (
                    "CODEX_HOME".into(),
                    directory.to_string_lossy().into_owned(),
                ),
                ("FIXTURE_GLUE_PREFIX".into(), glue_prefix.into()),
            ]),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: None,
    };
    let (spec, mut adapter) = super::super::protocol::create(&launch).unwrap();
    assert!(matches!(spec.transport, TransportSpec::JsonLines));
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    let snapshot = until(&handle, |snapshot| {
        snapshot.ready || snapshot.error.is_some()
    });
    assert!(
        snapshot.ready && snapshot.error.is_none(),
        "{provider:?}: {snapshot:?}"
    );
    handle
        .command(Command::Prompt {
            text: "Exercise wrapper output".into(),
            attachments: Vec::new(),
            mode: super::super::PromptMode::Send,
        })
        .unwrap();
    handle
}

#[test]
fn codex_and_omp_finish_turns_with_stdout_noise() {
    for provider in [crate::agent::Provider::Codex, crate::agent::Provider::Omp] {
        let directory = tempfile::tempdir().unwrap();
        let handle = provider_with_noisy_stdout(directory.path(), provider, "");
        let snapshot = until(&handle, |snapshot| {
            snapshot.error.is_some()
                || (!snapshot.busy
                    && snapshot.items.iter().any(|item| {
                        matches!(&item.content, ItemContent::Text { text, .. }
                            if text == "The provider answered despite wrapper output.")
                    }))
        });
        handle.close().unwrap();
        assert!(
            snapshot.error.is_none() && !snapshot.exited,
            "{provider:?}: {snapshot:?}"
        );
        assert!(handle.failure().is_none());
    }
}

#[test]
fn codex_and_omp_fail_when_noise_shares_a_line_with_turn_completion() {
    let brace_prefix = "{}".repeat(64);
    for (prefix, expected) in [
        (
            "wrapper omitted a newline: ",
            "inside one of its conversation messages",
        ),
        (brace_prefix.as_str(), "Unsupported provider stdout"),
    ] {
        for provider in [crate::agent::Provider::Codex, crate::agent::Provider::Omp] {
            let directory = tempfile::tempdir().unwrap();
            let handle = provider_with_noisy_stdout(directory.path(), provider, prefix);
            let snapshot = until(&handle, |snapshot| snapshot.error.is_some());
            handle.close().unwrap();
            let error = snapshot.error.as_deref().unwrap();
            assert!(
                error.contains(expected) && error.contains(prefix),
                "{provider:?}: {error}"
            );
        }
    }
}

#[test]
fn a_backlog_beyond_the_frame_budget_drains_after_eof() {
    // Larger than one bounded parse pass and one read, so EOF is observed
    // while complete frames are still queued.
    let frames = 3_000;
    let spec = json_lines_spec(
        vec![
            "%s".into(),
            format!("{}\n", json!({"text":"x"})).repeat(frames),
        ],
        "/usr/bin/printf",
    );
    let mut initial = Step::default();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(Echo), initial, store, None, |_| {}).unwrap();
    let snapshot = until(&handle, |snapshot| snapshot.exited);
    assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
    assert_eq!(
        unstamped(&snapshot.items),
        vec![text("echo", &"x".repeat(frames))]
    );
    handle.close().unwrap();
}

#[test]
fn startup_frames_extend_the_deadline_only_within_the_overall_limit() {
    let started = Instant::now();
    let at = |seconds| started + Duration::from_secs(seconds);
    let expired = |last_frame, now| StartupBudget::PRODUCTION.expired(started, last_frame, now);
    // No frame: the original 30 seconds.
    assert!(!expired(None, at(30)));
    assert!(expired(None, at(31)));
    // A frame earns another 30 seconds from when it arrived.
    assert!(!expired(Some(at(29)), at(59)));
    assert!(expired(Some(at(29)), at(60)));
    // Frames forever cannot outlast the overall limit.
    assert!(!expired(Some(at(299)), at(300)));
    assert!(expired(Some(at(300)), at(301)));
    // The first frame has its own deadline, which a shorter renewal leaves
    // alone and which no longer applies once a frame arrives.
    let budget = StartupBudget {
        renewal: Duration::from_secs(4),
        ..StartupBudget::PRODUCTION
    };
    let quick = |last_frame, now| budget.expired(started, last_frame, now);
    assert!(!quick(None, at(30)));
    assert!(quick(None, at(31)));
    assert!(!quick(Some(at(20)), at(24)));
    assert!(quick(Some(at(20)), at(25)));
}

#[test]
fn claude_frames_keep_a_slow_startup_alive_through_the_real_pipe() {
    let _budget = QUICK_STARTUP.scope();
    // Each gap between frames fits within one renewal; both together do
    // not. The first frame arrives before either gap and has its own, longer
    // deadline, so the time the fixture takes to start is not part of them.
    let gap = QUICK_STARTUP.renewal * 5 / 8;
    assert!(gap < QUICK_STARTUP.renewal && gap * 2 > QUICK_STARTUP.renewal);
    let (_directory, handle) = claude_initialization_pipe(&format!(
        "import time\n\
             print(json.dumps({{'type': 'keep_alive'}}), flush=True)\n\
             time.sleep({gap})\n\
             print(json.dumps({{'type': 'future_advisory'}}), flush=True)\n\
             time.sleep({gap})\n\
             print(json.dumps({{'type': 'control_response', 'response': {{'subtype': 'success', 'request_id': request['request_id'], 'response': {{}}}}}}), flush=True)\n\
             sys.stdin.read()\n",
        gap = gap.as_secs_f64(),
    ));
    // A deadline the fixture failed to renew ends the loop early with an
    // error.
    let deadline = Instant::now() + gap * 2 + crate::test_timing::EVENTUALLY;
    let snapshot = loop {
        let snapshot = handle.snapshot(None).unwrap();
        if snapshot.ready || snapshot.error.is_some() || Instant::now() > deadline {
            break snapshot;
        }
        thread::sleep(Duration::from_millis(50));
    };
    handle.close().unwrap();
    assert!(snapshot.ready && snapshot.error.is_none(), "{snapshot:?}");
}

#[test]
fn claude_garbage_only_startup_still_fails_at_the_first_deadline_with_its_preview() {
    // Without a frame the deadline runs from the launch, so starting the
    // fixture is part of it here: leave a busy host most of it.
    let _budget = StartupBudget {
        first_frame: Duration::from_secs(10),
        ..QUICK_STARTUP
    }
    .scope();
    // Wrapper output never stops and arrives several times per deadline, so
    // one that it renewed would never expire. At most six lines fit within
    // it, under the eight consecutive ignored lines that end startup on
    // their own.
    let (_directory, handle) = claude_initialization_pipe(
        "import time\n\
             while True:\n    print('wrapper diagnostic', flush=True)\n    time.sleep(2)\n",
    );
    let snapshot = finish_initialization_pipe(&handle);
    let error = snapshot.error.as_deref().unwrap();
    assert!(
        error.contains("timed out without a JSON protocol frame"),
        "{error}"
    );
    assert!(
        error.contains("Last ignored output: wrapper diagnostic"),
        "{error}"
    );
}

#[test]
fn claude_exit_errors_include_the_last_ignored_output() {
    for (body, expected) in [
        (
            "print('wrapper diagnostic', flush=True)\n",
            "exited before completing initialization",
        ),
        (
            "print('wrapper diagnostic', flush=True)\nsys.exit(3)\n",
            "Provider exited with",
        ),
        (
            "print('wrapper diagnostic', flush=True)\nsys.stdout.write('unterminated')\n",
            "incomplete JSON line",
        ),
    ] {
        let (_directory, handle) = claude_initialization_pipe(body);
        let snapshot = finish_initialization_pipe(&handle);
        let error = snapshot.error.as_deref().unwrap();
        assert!(error.contains(expected), "{error}");
        assert!(
            error.contains("Last ignored output: wrapper diagnostic"),
            "{error}"
        );
    }
}

#[test]
fn claude_frame_glued_to_wrapper_text_fails_immediately_with_a_preview() {
    for line in [
        "'wrapper diag' + json.dumps({'type': 'result', 'subtype': 'success', 'is_error': False})",
        "json.dumps({'type': 'control_request', 'request_id': 'r', 'request': {}}) + ' wrapper tail'",
    ] {
        let (_directory, handle) =
            claude_initialization_pipe(&format!("print({line}, flush=True)\nsys.stdin.read()\n"));
        let snapshot = finish_initialization_pipe(&handle);
        let error = snapshot.error.as_deref().unwrap();
        assert!(
            error.contains("inside one of its conversation messages"),
            "{error}"
        );
        // Waiting out the deadline instead would report a timeout.
        assert!(error.contains("type"), "{error}");
    }
}

#[test]
fn claude_fixture_noise_limit_fails_a_turn_visibly_through_the_real_pipe() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    prepare_python_provider_fixture(directory.path());
    let provider = directory.path().join("claude");
    std::fs::write(
        &provider,
        include_str!("../../../../../tests/fixtures/claude-unknown-frames.py"),
    )
    .unwrap();
    std::fs::set_permissions(&provider, std::fs::Permissions::from_mode(0o700)).unwrap();
    let launch = super::super::Launch {
        provider: crate::agent::Provider::Claude,
        recipe: crate::model::LaunchRecipe {
            program: provider.to_string_lossy().into_owned(),
            arguments: Vec::new(),
            working_directory: directory.path().into(),
            environment: BTreeMap::from([(
                "CLAUDE_CONFIG_DIR".into(),
                directory
                    .path()
                    .join("claude-config")
                    .to_string_lossy()
                    .into_owned(),
            )]),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: None,
    };
    let (spec, mut adapter) = super::super::protocol::claude::create(&launch).unwrap();
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| snapshot.ready);
    handle
        .command(Command::Prompt {
            text: "noise-limit".into(),
            attachments: Vec::new(),
            mode: super::super::PromptMode::Send,
        })
        .unwrap();
    let snapshot = until(&handle, |snapshot| snapshot.error.is_some());
    handle.close().unwrap();
    let error = snapshot.error.as_deref().unwrap();
    assert!(
        error.contains("8 lines in a row that are not part of the conversation"),
        "{error}"
    );
    assert!(error.contains("offline wrapper diagnostic 7"), "{error}");
}

#[test]
fn json_line_batches_preserve_order_across_blank_lines_and_the_poll_budget() {
    let mut output = String::from("\n");
    let mut expected = String::new();
    for index in 0..=FRAMES_PER_POLL {
        if index == FRAMES_PER_POLL {
            output.push('\n');
        }
        let digit = format!("{:x}", index % 16);
        output.push_str(&format!("{}\n", json!({"text": digit})));
        expected.push_str(&digit);
    }
    output.push('\n');
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/usr/bin/printf".into(),
        arguments: vec!["%s".into(), output],
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step::default();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(Echo), initial, store, None, |_| {}).unwrap();
    let snapshot = until(&handle, |snapshot| snapshot.exited);
    assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
    assert_eq!(unstamped(&snapshot.items), vec![text("echo", &expected)]);
    handle.close().unwrap();
}

#[test]
fn json_line_outcome_expires_only_after_buffered_frames_are_drained() {
    use crate::notifications::Kind;

    struct StopFixture(Option<Instant>);
    impl StopFixture {
        fn finish(&mut self, outcome: Kind) -> Option<Step> {
            self.0.take()?;
            Some(Step {
                events: vec![Event::TurnFinished { key: None, outcome }],
                ..Step::default()
            })
        }
    }
    impl Adapter for StopFixture {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true), Event::TurnStarted],
                ..Step::default()
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Err("fixture accepts only provider frames".into())
        }
        fn receive(&mut self, frame: Value) -> Result<Step, String> {
            match frame.as_str() {
                // The deadline is already due when the actor reaches the
                // end of the first parse pass. No wall-clock wait is needed.
                Some("settled") => self.0 = Some(Instant::now()),
                Some("ack") => return Ok(self.finish(Kind::Cancelled).unwrap_or_default()),
                _ => {}
            }
            Ok(Step::default())
        }
        fn outcome_deadline(&self) -> Option<Instant> {
            self.0
        }
        fn expire_outcome(&mut self, now: Instant) -> Option<Step> {
            self.0.filter(|deadline| *deadline <= now)?;
            self.finish(Kind::Failed)
        }
    }

    let directory = tempfile::tempdir().unwrap();
    for (last_frame, expected) in [("\"ack\"", Kind::Cancelled), ("{}", Kind::Failed)] {
        let output = format!(
            "\"settled\"\n{}{last_frame}\n",
            "{}\n".repeat(FRAMES_PER_POLL - 1)
        );
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: None,
            messages: None,
            unset_environment: Default::default(),
            transport: TransportSpec::JsonLines,
            // Put the entire batch in the pipe in a single small write.
            program: "/usr/bin/python3".into(),
            arguments: vec![
                "-c".into(),
                "import os, sys; os.write(1, sys.argv[1].encode())".into(),
                output,
            ],
            working_directory: directory.path().into(),
            environment: BTreeMap::new(),
        };
        let mut adapter = StopFixture(None);
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let (send, receive) = crossbeam_channel::unbounded();
        let handle = LocalHandle::start(
            spec,
            Box::new(adapter),
            initial,
            store,
            None,
            move |update| {
                if let Update::AttentionContext { evidence, .. } = update {
                    let _ = send.send(evidence.kind);
                }
            },
        )
        .unwrap();
        let snapshot = until(&handle, |snapshot| snapshot.exited);
        handle.close().unwrap();
        assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
        assert_eq!(receive.try_iter().collect::<Vec<_>>(), vec![expected]);
    }
}

#[test]
fn json_line_noise_resets_its_failure_streak_after_each_valid_frame() {
    let mut output = String::new();
    for text in ["hello", " world"] {
        output.push_str(&"wrapper diagnostic\n".repeat(7));
        output.push_str(&format!("{}\n", json!({"text":text})));
    }
    let spec = ProcessSpec {
        stdout_noise: Some(super::super::protocol::claude::embedded_protocol_frame),
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/usr/bin/printf".into(),
        arguments: vec!["%s".into(), output],
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step::default();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(Echo), initial, store, None, |_| {}).unwrap();
    let snapshot = until(&handle, |snapshot| snapshot.exited);
    assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
    assert_eq!(
        unstamped(&snapshot.items),
        vec![text("echo", "hello world")]
    );
    handle.close().unwrap();
    assert!(handle.failure().is_none());
}

#[test]
fn json_line_noise_fails_after_eight_lines_with_a_bounded_escaped_preview() {
    let output = format!(
        "{}\u{1b}[31m🦀{}\n",
        "not-json\n".repeat(7),
        "x".repeat(10_000)
    );
    let spec = ProcessSpec {
        stdout_noise: Some(super::super::protocol::claude::embedded_protocol_frame),
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/usr/bin/printf".into(),
        arguments: vec!["%s".into(), output],
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step::default();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(Echo), initial, store, None, |_| {}).unwrap();
    let snapshot = until(&handle, |snapshot| snapshot.exited);
    let error = snapshot.error.as_deref().unwrap();
    assert!(error.contains("8 lines in a row that are not part of the conversation"));
    assert!(error.contains("\\u{1b}[31m🦀"));
    assert!(error.len() < 512);
    assert!(!error.chars().any(char::is_control));
    assert!(snapshot.items.is_empty());
    handle
        .close()
        .expect("failed provider can be explicitly retired");
    handle.close().expect("completed close is idempotent");
    assert!(
        handle.failure().is_some(),
        "closing retains the failure diagnosis"
    );
}

#[test]
fn json_line_noise_does_not_swallow_a_valid_frames_adapter_error() {
    let spec = ProcessSpec {
        stdout_noise: Some(super::super::protocol::claude::embedded_protocol_frame),
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/usr/bin/printf".into(),
        arguments: vec!["%s".into(), "wrapper noise\n{}\n".into()],
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step::default();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(Echo), initial, store, None, |_| {}).unwrap();
    let snapshot = until(&handle, |snapshot| snapshot.exited);
    assert_eq!(snapshot.error.as_deref(), Some("missing echo text"));
    handle.close().unwrap();
    assert!(handle.failure().is_some());
}

#[test]
fn a_panicked_join_cannot_be_retired_even_after_a_completion_publication() {
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/usr/bin/printf".into(),
        arguments: vec!["not-json\\n".into()],
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step::default();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(Echo), initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| snapshot.exited);
    handle.close().unwrap();
    // Model a panic after the worker published completion, such as a
    // teardown notification failing. Join outcome must take precedence.
    handle.0.worker.lock().unwrap().thread = Some(thread::spawn(|| panic!("fixture join failure")));
    assert!(handle.close().unwrap_err().contains("unconfirmed"));
    assert!(!handle.is_completed());
    assert!(
        handle.close().is_err(),
        "a retry cannot erase uncertain teardown"
    );
}
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires permitted user/PID namespaces and writable namespace ns_last_pid; run explicitly on Linux"]
fn direct_provider_teardown_never_signals_a_reused_process_group() {
    use std::os::fd::{FromRawFd, OwnedFd};
    const MARKER: &str = "CAGENTS_AUDIT_PGID_REUSE_CHILD";
    if std::env::var_os(MARKER).is_none() {
        for scenario in ["already-reaped", "retained-leader"] {
            let output = Process::new("/usr/bin/unshare")
                .args(["--user", "--map-root-user", "--pid", "--fork", "--mount-proc"])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", "chat::runtime::tests::direct_provider_teardown_never_signals_a_reused_process_group", "--nocapture", "--ignored"])
                .env(MARKER, scenario).output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.contains("owned PID-reuse fixture started"),
                "the exact child test must run: {stdout}; {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                output.status.success(),
                "owned PID namespace {scenario} regression failed: {stdout}; {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    }
    let scenario = std::env::var(MARKER).unwrap();
    let already_reaped = scenario == "already-reaped";
    println!("owned PID-reuse fixture started");
    assert_eq!(
        std::process::id(),
        1,
        "only the isolated namespace init may reset PID allocation"
    );
    std::fs::write("/proc/sys/kernel/ns_last_pid", b"199").unwrap();
    let mut original = Process::new("true");
    // SAFETY: only the async-signal-safe setsid syscall runs after fork.
    unsafe {
        original.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut provider = ChildGuard::spawn(&mut original);
    let pid = provider.child.id();
    assert_eq!(pid, 200);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // The retained case uses the same non-reaping observer as both
        // actual actor paths. The reaped case deliberately models old
        // callers and must refuse group signals after losing ownership.
        let status = if already_reaped {
            provider.child.try_wait().unwrap()
        } else {
            provider.observed_exit_status().unwrap()
        };
        if let Some(status) = status {
            assert_eq!(status.code(), Some(0));
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    std::fs::write("/proc/sys/kernel/ns_last_pid", (pid - 1).to_string()).unwrap();
    let mut command = Process::new("/bin/sleep");
    command.arg("30");
    // SAFETY: only the async-signal-safe setsid syscall runs after fork.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let replacement = command.spawn().unwrap();
    if already_reaped {
        assert_eq!(
            replacement.id(),
            pid,
            "the kernel must actually reuse the exited PID"
        );
    } else {
        assert_ne!(
            replacement.id(),
            pid,
            "the observer must keep the exited leader's PID reserved"
        );
    }
    assert_eq!(
        unsafe { libc::getpgid(replacement.id() as i32) },
        replacement.id() as i32
    );
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, replacement.id(), 0) } as i32;
    assert!(raw >= 0);
    struct Replacement {
        child: Child,
        pidfd: OwnedFd,
    }
    impl Drop for Replacement {
        fn drop(&mut self) {
            // SAFETY: the pidfd pins only our namespace replacement child.
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    self.pidfd.as_raw_fd(),
                    libc::SIGKILL,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                );
            }
            let _ = self.child.wait();
        }
    }
    let mut replacement = Replacement {
        child: replacement,
        // SAFETY: pidfd_open returned a new owned descriptor.
        pidfd: unsafe { OwnedFd::from_raw_fd(raw) },
    };
    if already_reaped {
        let cleanup = provider.terminate().unwrap_err();
        assert_eq!(cleanup.raw_os_error(), Some(libc::ECHILD));
    } else {
        provider.terminate().unwrap();
        assert_eq!(provider.child.try_wait().unwrap().unwrap().code(), Some(0));
    }
    let mut poll = libc::pollfd {
        fd: replacement.pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let exited = unsafe { libc::poll(&mut poll, 1, 100) };
    let status = replacement.child.try_wait().unwrap();
    println!("verified reused PID/PGID={pid}; replacement readiness={exited}; status={status:?}");
    assert_eq!(
        exited, 0,
        "closing the original provider signalled its unrelated replacement process group"
    );
    assert!(status.is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn direct_provider_group_cleanup_retains_descendants_and_refuses_lost_ownership() {
    use std::os::fd::{FromRawFd, OwnedFd};
    const MARKER: &str = "CAGENTS_PROVIDER_GROUP_FIXTURE_CHILD";
    if std::env::var_os(MARKER).is_none() {
        let output = Process::new(std::env::current_exe().unwrap())
            .args(["--exact", "chat::runtime::tests::direct_provider_group_cleanup_retains_descendants_and_refuses_lost_ownership", "--nocapture"])
            .env(MARKER, "1").output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("owned provider subreaper fixture started"),
            "exact fixture must run: {stdout}"
        );
        assert!(
            output.status.success(),
            "owned provider cleanup fixture failed: {stdout}; {}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    // SAFETY: this isolated one-test process becomes the sole reaper of
    // its own fixture descendants, without changing the parent test runner.
    assert_eq!(
        unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
        0
    );
    println!("owned provider subreaper fixture started");
    for already_reaped in [false, true] {
        use std::io::{BufRead, BufReader};
        let script = "import os,signal,sys,time\npid=os.fork()\nif pid==0:\n signal.signal(signal.SIGTERM,signal.SIG_DFL if sys.argv[1]=='default' else signal.SIG_IGN)\n print(os.getpid(),flush=True)\n time.sleep(30)\n os._exit(0)\nsys.stdin.readline()\nos._exit(7)\n";
        let mut provider = ChildGuard::spawn(
            Process::new("/usr/bin/python3")
                .args([
                    "-c",
                    script,
                    if already_reaped { "default" } else { "ignore" },
                ])
                .process_group(0)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped()),
        );
        let mut line = String::new();
        BufReader::new(provider.child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let descendant: i32 = line.trim().parse().unwrap();
        assert_eq!(
            unsafe { libc::getpgid(descendant) },
            provider.child.id() as i32
        );
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, descendant, 0) } as i32;
        assert!(raw >= 0);
        struct Descendant {
            pid: i32,
            pidfd: OwnedFd,
            reaped: bool,
        }
        impl Drop for Descendant {
            fn drop(&mut self) {
                if self.reaped {
                    return;
                }
                // SAFETY: only the fixture child's pidfd is signalled; this
                // isolated subreaper can reap that exact adopted child afterward.
                unsafe {
                    libc::syscall(
                        libc::SYS_pidfd_send_signal,
                        self.pidfd.as_raw_fd(),
                        libc::SIGKILL,
                        std::ptr::null::<libc::siginfo_t>(),
                        0,
                    );
                    libc::waitpid(self.pid, std::ptr::null_mut(), 0);
                }
            }
        }
        let mut descendant = Descendant {
            pid: descendant,
            reaped: false,
            // SAFETY: pidfd_open returned a new owned descriptor.
            pidfd: unsafe { OwnedFd::from_raw_fd(raw) },
        };
        provider
            .child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"exit\n")
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = if already_reaped {
                provider.child.try_wait().unwrap()
            } else {
                provider.observed_exit_status().unwrap()
            } {
                assert_eq!(status.code(), Some(7));
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        if already_reaped {
            assert_eq!(
                provider.terminate().unwrap_err().raw_os_error(),
                Some(libc::ECHILD)
            );
            let mut poll = libc::pollfd {
                fd: descendant.pidfd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            assert_eq!(
                unsafe { libc::poll(&mut poll, 1, 100) },
                0,
                "lost leader ownership must refuse every group signal"
            );
            continue;
        }
        provider.terminate().unwrap();
        assert_eq!(provider.child.try_wait().unwrap().unwrap().code(), Some(7));
        let mut poll = libc::pollfd {
            fd: descendant.pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(
            unsafe { libc::poll(&mut poll, 1, 1000) },
            1,
            "cleanup must retain its existing SIGKILL escalation for original group descendants"
        );
        let mut status = 0;
        assert_eq!(
            unsafe { libc::waitpid(descendant.pid, &mut status, 0) },
            descendant.pid
        );
        descendant.reaped = true;
        assert_eq!(libc::WTERMSIG(status), libc::SIGKILL);
    }
}

#[test]
fn pipe_eof_waits_for_exact_exit_but_preserves_unobservable_writers() {
    // Close stdout and sleep in-process rather than forking `/bin/sleep` after
    // EOF, so loaded macOS runners do not spend `PROTOCOL_EXIT_GRACE` on exec.
    for (tail, expected) in [
        ("time.sleep(0.01); sys.exit(0)", None),
        (
            "time.sleep(0.01); sys.exit(7)",
            Some("Provider exited with"),
        ),
        ("time.sleep(5)", Some("unobservable writer")),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: None,
            messages: None,
            unset_environment: Default::default(),
            transport: TransportSpec::JsonLines,
            program: "/usr/bin/python3".into(),
            arguments: vec![
                "-u".into(),
                "-c".into(),
                format!("import os, sys, time; sys.stdin.readline(); os.close(1); {tail}"),
            ],
            working_directory: directory.path().into(),
            environment: BTreeMap::new(),
        };
        let mut adapter: Box<dyn Adapter> = Box::new(Echo);
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let handle = Handle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !handle.is_completed() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let completed = handle.is_completed();
        let failure = handle.failure();
        // Join and reap the owned actor before checking any failure path.
        handle.close().unwrap();
        assert!(completed, "EOF classification exceeded its bound: {tail}");
        match expected {
            None => {
                assert_eq!(failure, None);
                assert!(!handle.owns_work());
            }
            Some(message) => {
                assert!(
                    failure
                        .as_deref()
                        .is_some_and(|error| error.contains(message)),
                    "{tail}: {failure:?}"
                );
                assert!(
                    handle.owns_work(),
                    "uncertain/failed writer must remain protected"
                );
            }
        }
    }
}

#[test]
fn provider_exit_during_a_write_reports_its_exit_status_not_the_broken_pipe() {
    let directory = tempfile::tempdir().unwrap();
    let release = directory.path().join("release");
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/sh".into(),
        // Close stdin before announcing it, so the next host write
        // always meets EPIPE; exit only after that write is queued.
        arguments: vec![
            "-c".into(),
            format!(
                "read -r init; exec 0<&-; printf '%s\\n' '{{\"text\":\"closed\"}}'; \
                     until [ -e '{}' ]; do sleep 0.01; done; exit 75",
                release.display()
            ),
        ],
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let mut adapter: Box<dyn Adapter> = Box::new(Echo);
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| !snapshot.items.is_empty());
    assert!(matches!(
        handle.try_command(Command::Refresh),
        Err(Rejection::Unacknowledged(_))
    ));
    std::fs::write(&release, b"").unwrap();
    let snapshot = until(&handle, |snapshot| snapshot.exited);
    let failure = handle.failure();
    handle.close().unwrap();
    assert!(
        failure
            .as_deref()
            .is_some_and(|error| error.contains("Provider exited with exit status: 75")),
        "{failure:?} {:?}",
        snapshot.error
    );
}

#[test]
fn direct_provider_non_reaping_observation_preserves_exit_status() {
    for script in ["exit 7", "kill -TERM $$"] {
        let mut provider = ChildGuard::spawn(
            Process::new("/bin/sh")
                .args(["-c", script])
                .process_group(0),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let observed = loop {
            if let Some(status) = provider.observed_exit_status().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        };
        provider.terminate().unwrap();
        assert_eq!(
            provider.child.try_wait().unwrap().unwrap(),
            observed,
            "non-reaping observation must match the real Child exit status for {script}"
        );
    }
}

#[test]
fn an_active_runs_stop_keeps_its_identity_at_adapter_dispatch() {
    use crate::agent_execution::ProviderEvent;
    use crate::model::RunId;

    struct ManagedStop(crossbeam_channel::Sender<RunId>);

    impl Adapter for ManagedStop {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true)],
                ..Step::default()
            })
        }

        fn command(&mut self, _: Command) -> Result<Step, String> {
            Err("This fixture requires the run's identity".into())
        }

        fn command_for_run(&mut self, run: RunId, _: Command) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Execution {
                    run,
                    event: ProviderEvent::Started {
                        key: "managed-stop-fixture".into(),
                    },
                }],
                ..Step::default()
            })
        }

        fn interrupt_run(&mut self, run: RunId) -> Result<Step, String> {
            self.0.send(run).map_err(|error| error.to_string())?;
            Ok(Step {
                events: vec![
                    Event::Status {
                        busy: false,
                        detail: "Stopped".into(),
                    },
                    Event::Execution {
                        run,
                        event: ProviderEvent::Settled,
                    },
                    Event::Execution {
                        run,
                        event: ProviderEvent::Finished {
                            outcome: crate::notifications::Kind::Cancelled,
                        },
                    },
                ],
                ..Step::default()
            })
        }

        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Err("This fixture sends no provider frames".into())
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let spec = ProcessSpec::from(&crate::model::LaunchRecipe {
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    });
    let (stopped, received) = crossbeam_channel::bounded(1);
    let mut adapter = ManagedStop(stopped);
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(adapter), initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| snapshot.ready);
    let run = RunId::new();
    handle
        .command_for_run(
            run,
            Command::Prompt {
                text: "Managed stop".into(),
                attachments: Vec::new(),
                mode: crate::chat::PromptMode::Send,
            },
        )
        .unwrap();
    assert_eq!(
        handle
            .interrupt_owned(Some(RunId::new()), false, true, None)
            .unwrap_err(),
        Rejection::Refused(RUN_NO_LONGER_ACTIVE.into())
    );
    handle
        .interrupt_owned(Some(run), false, true, None)
        .unwrap();
    assert_eq!(received.try_recv().unwrap(), run);
    handle.close().unwrap();
}

#[test]
fn a_conversation_reset_preserves_the_interrupted_runs_usage() {
    interrupted_run_on_reset(false, 7);
}

#[test]
fn an_interrupted_run_that_never_owned_the_turn_has_no_usage() {
    interrupted_run_on_reset(true, 0);
}

fn interrupted_run_on_reset(without_usage: bool, expected_output_tokens: u64) {
    use crate::agent_execution::{State, Update as ExecutionUpdate};
    use crate::chat::Usage;
    use crate::chat::activity::RunActivity;
    use crate::model::RunId;

    struct Switching {
        run: Option<RunId>,
        without_usage: bool,
    }

    impl Adapter for Switching {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true)],
                ..Step::default()
            })
        }

        fn command_for_run(&mut self, run: RunId, _: Command) -> Result<Step, String> {
            self.run = Some(run);
            Ok(Step {
                events: vec![
                    RunActivity::Started { key: "old".into() }.event(run),
                    Event::Usage(Usage {
                        output_tokens: 7,
                        ..Default::default()
                    }),
                ],
                ..Step::default()
            })
        }

        fn command(&mut self, command: Command) -> Result<Step, String> {
            if !matches!(command, Command::Refresh) {
                return Err("This fixture expects a refresh".into());
            }
            let run = self.run.take().ok_or("The fixture has no active run")?;
            Ok(Step {
                execution_without_usage: self.without_usage.then_some(run),
                events: vec![
                    RunActivity::Settled.event(run),
                    RunActivity::Interrupted.event(run),
                    Event::Reset {
                        reason: "Conversation changed".into(),
                    },
                    Event::Session {
                        id: "new".into(),
                        title: None,
                    },
                    Event::Ready(true),
                    Event::Usage(Usage {
                        output_tokens: 13,
                        ..Default::default()
                    }),
                ],
                ..Step::default()
            })
        }

        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Err("This fixture sends no provider frames".into())
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let spec = ProcessSpec::from(&crate::model::LaunchRecipe {
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    });
    let (send, receive) = crossbeam_channel::bounded(1);
    let mut adapter = Switching {
        run: None,
        without_usage,
    };
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(
        spec,
        Box::new(adapter),
        initial,
        store,
        None,
        move |update| {
            if let Update::Execution {
                run,
                update: ExecutionUpdate::Finished { state, result },
            } = update
            {
                send.try_send((run, state, result.usage.output_tokens))
                    .unwrap();
            }
        },
    )
    .unwrap();
    until(&handle, |snapshot| snapshot.ready);
    let run = RunId::new();
    handle
        .command_for_run(
            run,
            Command::Prompt {
                text: "Old prompt".into(),
                attachments: Vec::new(),
                mode: crate::chat::PromptMode::Send,
            },
        )
        .unwrap();
    handle.command(Command::Refresh).unwrap();
    assert_eq!(
        receive.recv_timeout(Duration::from_secs(2)).unwrap(),
        (run, State::Interrupted, expected_output_tokens)
    );
    let snapshot = handle.snapshot(None).unwrap();
    assert!(snapshot.ready);
    assert_eq!(snapshot.session_id.as_deref(), Some("new"));
    assert_eq!(snapshot.usage.output_tokens, 13);
    handle.close().unwrap();
}

#[test]
fn direct_provider_exit_drain_stops_at_the_pipe_snapshot() {
    let (reader, mut writer) = std::io::pipe().unwrap();
    nonblocking(&reader).unwrap();
    let mut output = reader.take(u64::MAX);
    writer.write_all(b"last frame\n").unwrap();
    limit_to_buffered_pipe_bytes(&mut output).unwrap();
    let late = b"later output\n";
    writer.write_all(late).unwrap();
    let mut buffer = [0; 64];
    let read = output.read(&mut buffer).unwrap();
    assert_eq!(&buffer[..read], b"last frame\n");
    assert_eq!(output.limit(), 0);
    assert_eq!(output.read(&mut buffer).unwrap(), 0);
    output
        .get_mut()
        .read_exact(&mut buffer[..late.len()])
        .unwrap();
    assert_eq!(&buffer[..late.len()], late);
}

#[test]
fn direct_provider_exit_settles_with_inherited_output_pipes_open() {
    use crate::agent_execution::{ProviderEvent, State, Update as ExecutionUpdate};
    use crate::model::RunId;
    use std::os::unix::net::UnixListener;

    struct ExitsDuringTurn;
    impl Adapter for ExitsDuringTurn {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }

        fn command(&mut self, _: Command) -> Result<Step, String> {
            Err("a correlated run is required".into())
        }

        fn command_for_run(&mut self, run: RunId, _: Command) -> Result<Step, String> {
            Ok(Step {
                writes: vec![json!({"prompt": "start"})],
                events: vec![Event::Execution {
                    run,
                    event: ProviderEvent::Started {
                        key: "provider-turn".into(),
                    },
                }],
                ..Step::default()
            })
        }

        fn receive(&mut self, frame: Value) -> Result<Step, String> {
            if frame == json!({"ready": true}) {
                Ok(Step {
                    events: vec![Event::Ready(true)],
                    ..Step::default()
                })
            } else {
                Echo.receive(frame)
            }
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let listener = UnixListener::bind(directory.path().join("release.sock")).unwrap();
    let spec = ProcessSpec::from(&crate::model::LaunchRecipe {
        program: "/usr/bin/python3".into(),
        arguments: vec![
            "-c".into(),
            r#"
import json, os, socket, sys

print('{"ready":true}', flush=True)
assert json.loads(sys.stdin.readline()) == {"prompt": "start"}
with socket.socket(socket.AF_UNIX) as release:
    release.connect("release.sock")
    ready_read, ready_write = os.pipe()
    if os.fork() == 0:
        os.setsid()
        release.sendall(b"1")
        os.write(ready_write, b"1")
        release.recv(1)
        os._exit(0)
    os.close(ready_write)
    assert os.read(ready_read, 1) == b"1"
    # The detached child has inherited both output pipes. It stays quiet
    # until the test closes its socket, including if an assertion fails.
    print(json.dumps({"text": "x" * 16384}), flush=True)
    print("last provider diagnostic", file=sys.stderr, flush=True)
    os._exit(7)
"#
            .into(),
        ],
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    });
    let mut adapter = ExitsDuringTurn;
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let (finished, result) = crossbeam_channel::bounded(1);
    let handle = LocalHandle::start(
        spec,
        Box::new(adapter),
        initial,
        store,
        None,
        move |update| {
            if let Update::Execution {
                run,
                update: ExecutionUpdate::Finished { state, result },
            } = update
            {
                let _ = finished.try_send((run, state, result));
            }
        },
    )
    .unwrap();
    until(&handle, |snapshot| snapshot.ready);
    let run = RunId::new();
    handle
        .command_for_run(
            run,
            Command::Prompt {
                text: "Start the provider turn".into(),
                attachments: Vec::new(),
                mode: crate::chat::PromptMode::Send,
            },
        )
        .unwrap();
    let eventually = crate::test_timing::EVENTUALLY;
    let deadline = Instant::now() + eventually;
    assert!(
        crate::descriptor::wait_for_activity(
            std::os::fd::AsFd::as_fd(&listener),
            libc::POLLIN,
            Some(deadline),
        )
        .unwrap()
    );
    let (mut release, _) = listener.accept().unwrap();
    release.set_read_timeout(Some(eventually)).unwrap();
    let mut ready = [0];
    release.read_exact(&mut ready).unwrap();
    assert_eq!(&ready, b"1");

    let outcome = result.recv_timeout(eventually);
    release.set_nonblocking(true).unwrap();
    let descendant_still_waiting = release
        .read(&mut ready)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock);
    drop(release);
    let (settled, state, result) =
        outcome.expect("provider outcome while the pipes were still open");
    assert!(descendant_still_waiting);
    assert_eq!(settled, run);
    assert_eq!(state, State::Failed);
    assert_eq!(
        result.diagnostic.as_deref(),
        Some(
            "The provider exited with status 7 before reporting this prompt's final result. Its last error output: last provider diagnostic"
        )
    );
    let snapshot = until(&handle, |snapshot| snapshot.exited);
    assert_eq!(
        unstamped(&snapshot.items),
        vec![text("echo", &"x".repeat(16384))]
    );
    assert!(snapshot.error.unwrap().contains("last provider diagnostic"));
    handle.close().unwrap();
}

#[test]
fn a_signalled_direct_provider_fails_its_unsettled_run() {
    use crate::agent_execution::{ProviderEvent, State, Update as ExecutionUpdate};
    use crate::model::RunId;

    struct StartsRun;
    impl Adapter for StartsRun {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true)],
                ..Step::default()
            })
        }

        fn command(&mut self, _: Command) -> Result<Step, String> {
            Err("a correlated run is required".into())
        }

        fn command_for_run(&mut self, run: RunId, _: Command) -> Result<Step, String> {
            Ok(Step {
                writes: vec![serde_json::json!({"prompt": "start"})],
                events: vec![Event::Execution {
                    run,
                    event: ProviderEvent::Started {
                        key: "provider-turn".into(),
                    },
                }],
                ..Step::default()
            })
        }

        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Err("the provider ended without sending a response".into())
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let spec = ProcessSpec::from(&crate::model::LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), r#"read -r line && kill -TERM "$$""#.into()],
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    });
    let mut adapter = StartsRun;
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let (finished, result) = crossbeam_channel::bounded(1);
    let closing = Arc::new(std::sync::OnceLock::<std::sync::Weak<Inner>>::new());
    let during_notification = closing.clone();
    let handle = LocalHandle::start(
        spec,
        Box::new(adapter),
        initial,
        store,
        None,
        move |update| {
            // Close normally waits for teardown. Request its stop at this
            // notification while the run still awaits a durable outcome.
            if matches!(&update, Update::FailureChanged)
                && let Some(inner) = during_notification.get().and_then(std::sync::Weak::upgrade)
                && inner.draining.load(Ordering::Acquire)
            {
                inner.stop.store(true, Ordering::Release);
            }
            if let Update::Execution {
                run,
                update: ExecutionUpdate::Finished { state, result },
            } = update
            {
                let _ = finished.try_send((run, state, result));
            }
        },
    )
    .unwrap();
    assert!(closing.set(Arc::downgrade(&handle.0)).is_ok());
    until(&handle, |snapshot| snapshot.ready);
    let run = RunId::new();
    handle
        .command_for_run(
            run,
            Command::Prompt {
                text: "Start the provider turn".into(),
                attachments: Vec::new(),
                mode: crate::chat::PromptMode::Send,
            },
        )
        .unwrap();
    let (settled, state, result) = result.recv_timeout(crate::test_timing::EVENTUALLY).unwrap();
    assert!(handle.0.stop.load(Ordering::Acquire));
    handle.close().unwrap();
    assert_eq!(settled, run);
    assert_eq!(state, State::Failed);
    assert_eq!(
        result.diagnostic.as_deref(),
        Some(
            "The provider was terminated by signal 15 before reporting this prompt's final result"
        )
    );
}

#[test]
fn codex_stdio_overrides_temporary_variables_in_the_launch_directory() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::{ffi::OsStringExt, fs::PermissionsExt},
    };

    #[cfg(target_os = "linux")]
    if crate::daemon::codex_temp::cleanup_fixture::run() {
        return;
    }

    let working = tempfile::tempdir().unwrap();
    let recipe = crate::model::LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec![
            "-c".into(),
            r#"printf '%s\n' "$TMPDIR" "$TMP" "$TEMP"; read -r line"#.into(),
        ],
        working_directory: working.path().to_path_buf(),
        environment: BTreeMap::from([
            ("TMPDIR".into(), ".".into()),
            ("TMP".into(), "/original-tmp".into()),
            ("TEMP".into(), "/original-temp".into()),
        ]),
        unset_environment: Default::default(),
    };
    let spec = ProcessSpec::from(&recipe);
    let mut child = spawn_provider(&spec, &AtomicBool::new(false), None, true)
        .unwrap()
        .unwrap();
    #[cfg(target_os = "linux")]
    crate::daemon::codex_temp::cleanup_fixture::include_provider(
        child.child.id().try_into().unwrap(),
    );
    let mut paths = BufReader::new(child.child.stdout.take().unwrap()).split(b'\n');
    let [first, second, third] =
        std::array::from_fn(|_| paths.next().expect("expected an environment path").unwrap());
    assert_eq!(first, second);
    assert_eq!(first, third);
    let temp = std::path::PathBuf::from(std::ffi::OsString::from_vec(first));
    assert_eq!(
        temp.parent(),
        Some(working.path().canonicalize().unwrap().as_path())
    );
    assert_eq!(
        std::fs::metadata(&temp).unwrap().permissions().mode() & 0o777,
        0o700
    );
    std::fs::create_dir(temp.join(".git")).unwrap();
    drop(child);
    #[cfg(target_os = "linux")]
    assert!(!temp.exists());
    #[cfg(target_os = "macos")]
    assert!(
        temp.is_dir(),
        "Darwin retains potentially occupied directories"
    );
}

#[test]
fn a_provider_is_never_handed_a_parent_session() {
    use std::io::Read;
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        transport: TransportSpec::JsonLines,
        program: "/usr/bin/env".into(),
        arguments: Vec::new(),
        working_directory: std::env::current_dir().unwrap(),
        environment: [
            ("CLAUDECODE".into(), "1".into()),
            (
                "CLAUDE_CODE_MESSAGING_SOCKET".into(),
                "/run/parent.sock".into(),
            ),
            ("CLAUDE_CONFIG_DIR".into(), "/home/a/.claude".into()),
        ]
        .into(),
        unset_environment: Default::default(),
    };
    let mut provider = spawn_provider(&spec, &AtomicBool::new(false), None, false)
        .unwrap()
        .unwrap();
    let mut output = String::new();
    provider
        .child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut output)
        .unwrap();
    provider.terminate().unwrap();
    let received = output.lines().collect::<Vec<_>>();
    assert!(received.contains(&"CLAUDE_CONFIG_DIR=/home/a/.claude"));
    for name in ["CLAUDECODE=", "CLAUDE_CODE_MESSAGING_SOCKET="] {
        assert!(
            !received.iter().any(|line| line.starts_with(name)),
            "{name} reached the provider"
        );
    }
}

#[test]
fn direct_provider_scope_preserves_pipes_and_process_group() {
    use std::io::{BufRead, Write};
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::current_dir().unwrap(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let mut provider = spawn_provider(&spec, &AtomicBool::new(false), None, false)
        .unwrap()
        .unwrap();
    let pid = provider.child.id();
    crate::daemon::process_scope::test_support::assert_separate(pid, pid);
    // SAFETY: querying our unreaped child, never changing its process group.
    assert_eq!(unsafe { libc::getpgid(pid as i32) }, pid as i32);
    provider
        .child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"scope transport preserved\n")
        .unwrap();
    let mut reply = String::new();
    std::io::BufReader::new(provider.child.stdout.take().unwrap())
        .read_line(&mut reply)
        .unwrap();
    assert_eq!(reply, "scope transport preserved\n");
    provider.terminate().unwrap();
}

fn start_local(spec: ProcessSpec, mut adapter: Box<dyn Adapter>) -> LocalHandle {
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    LocalHandle::start_with_scope(
        Some(&Default::default()),
        spec,
        adapter,
        initial,
        store,
        None,
        None,
        None,
        None,
        Default::default(),
        |_, _| {},
    )
    .unwrap()
}

/// The daemon saves a run's outcome some time after it, when the provider can
/// have begun the next turn.
#[test]
fn a_runs_outcome_names_the_turn_it_ended() {
    use crate::{agent_execution::ProviderEvent, model::RunId};
    struct Turns(RunId, bool);
    impl Adapter for Turns {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true)],
                ..Step::default()
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            let first = !std::mem::replace(&mut self.1, true);
            let execution = |event| Event::Execution { run: self.0, event };
            Ok(Step {
                events: if first {
                    vec![
                        Event::TurnStarted,
                        execution(ProviderEvent::Started {
                            key: "first".into(),
                        }),
                        Event::TurnSettled,
                        execution(ProviderEvent::Settled),
                        execution(ProviderEvent::Finished {
                            outcome: crate::notifications::Kind::Failed,
                        }),
                    ]
                } else {
                    vec![Event::TurnStarted]
                },
                ..Step::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let spec = ProcessSpec::from(&crate::model::LaunchRecipe {
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    });
    let mut adapter: Box<dyn Adapter> = Box::new(Turns(RunId::new(), false));
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let (publish, published) = crossbeam_channel::unbounded();
    let handle = LocalHandle::start_with_scope(
        Some(&Default::default()),
        spec,
        adapter,
        initial,
        store,
        None,
        None,
        None,
        None,
        Default::default(),
        move |update, turn| {
            if let Update::Execution {
                update: crate::agent_execution::Update::Finished { .. },
                ..
            } = update
            {
                let _ = publish.send(turn);
            }
        },
    )
    .unwrap();
    until(&handle, |snapshot| snapshot.ready);
    handle.command(Command::Refresh).unwrap();
    handle.command(Command::Refresh).unwrap();
    assert_eq!(handle.turn_generation(), 2);
    assert_eq!(
        published.recv_timeout(Duration::from_secs(5)).unwrap(),
        Some(1)
    );
    handle.close().unwrap();
}

#[test]
fn a_chat_reads_its_metadata_again_as_it_comes_on_screen() {
    struct Renamed {
        told: std::sync::mpsc::Sender<bool>,
        due: Option<Instant>,
    }
    impl Adapter for Renamed {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn set_visible(&mut self, visible: bool) {
            self.told.send(visible).unwrap();
            self.due = visible.then(Instant::now);
        }
        fn metadata_wake(&self) -> Option<super::super::protocol::MetadataWake> {
            self.due.map(super::super::protocol::MetadataWake::retry)
        }
        fn refresh_metadata(&mut self) -> Option<Step> {
            self.due = None;
            Some(Step {
                events: vec![Event::Session {
                    id: "saved".into(),
                    title: Some("Renamed elsewhere".into()),
                }],
                ..Default::default()
            })
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let (told, heard) = std::sync::mpsc::channel();
    let handle = start_local(
        ProcessSpec::from(&crate::model::LaunchRecipe {
            program: "/bin/cat".into(),
            arguments: vec![],
            working_directory: directory.path().into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        }),
        Box::new(Renamed { told, due: None }),
    );
    handle.set_visible(true);
    assert!(heard.recv_timeout(crate::test_timing::EVENTUALLY).unwrap());
    let deadline = Instant::now() + crate::test_timing::EVENTUALLY;
    while handle.title().as_deref() != Some("Renamed elsewhere") {
        assert!(Instant::now() < deadline, "title: {:?}", handle.title());
        std::thread::sleep(Duration::from_millis(5));
    }
    handle.set_visible(true);
    handle.set_visible(false);
    assert!(!heard.recv_timeout(crate::test_timing::EVENTUALLY).unwrap());
    handle.close().unwrap();
}

/// Text is most of what a working agent writes, so whether it hurries the
/// command sweep decides what every streaming chat costs.
#[cfg(target_os = "linux")] // Sweeps belong to Linux cgroups.
#[test]
fn streamed_text_leaves_command_sweeps_slow_and_other_output_hurries_them() {
    struct Echo;
    impl Adapter for Echo {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn receive(&mut self, frame: serde_json::Value) -> Result<Step, String> {
            let text = frame["text"] == true;
            Ok(Step {
                events: text
                    .then(|| Event::TextDelta {
                        id: "reply".into(),
                        role: crate::chat::Role::Assistant,
                        thinking: false,
                        delta: "word ".into(),
                    })
                    .into_iter()
                    .collect(),
                ..Default::default()
            })
        }
    }
    /// How often this process's sweeper slept, once per sweep.
    fn sweeps() -> Option<u64> {
        std::fs::read_dir("/proc/self/task")
            .unwrap()
            .find_map(|task| {
                let status = std::fs::read_to_string(task.ok()?.path().join("status")).ok()?;
                status.starts_with("Name:\tcagents-command").then_some(())?;
                let count = status
                    .lines()
                    .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))?;
                count.trim().parse().ok()
            })
    }
    /// Sweeps in a second.
    fn rate() -> u64 {
        let before = sweeps().unwrap();
        std::thread::sleep(Duration::from_secs(1));
        sweeps().unwrap() - before
    }
    fn settles(expected: impl Fn(u64) -> bool) -> Result<u64, Vec<u64>> {
        let mut seen = Vec::new();
        for _ in 0..20 {
            seen.push(rate());
            if expected(*seen.last().unwrap()) {
                return Ok(seen.pop().unwrap());
            }
        }
        Err(seen)
    }

    if crate::daemon::process_scope::HostedScope::for_launch()
        .unwrap()
        .is_none()
    {
        eprintln!("command sweeps unqualified: no provable Linux user scope");
        return;
    }
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let tools = directory.path().join("tools");
    let spec = ProcessSpec::from(&crate::model::LaunchRecipe {
        program: "/usr/bin/python3".into(),
        arguments: vec![
            "-I".into(),
            "-c".into(),
            r#"
import os, sys, time
while True:
    print('{"text":false}' if os.path.exists(sys.argv[1]) else '{"text":true}', flush=True)
    time.sleep(0.03)
"#
            .into(),
            tools.to_str().unwrap().into(),
        ],
        working_directory: directory.path().into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    });
    let handle = start_local(spec, Box::new(Echo));
    let deadline = Instant::now() + Duration::from_secs(20);
    while sweeps().is_none() {
        assert!(Instant::now() < deadline, "no command sweeper started");
        std::thread::sleep(Duration::from_millis(10));
    }
    // One a second. A sweep hurried by each frame comes twenty times.
    settles(|rate| rate <= 3).expect("streamed text must leave sweeps slow");
    std::fs::write(&tools, "").unwrap();
    settles(|rate| rate >= 8).expect("a frame that may announce a command must hurry them");
    handle.close().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn direct_provider_bootstrap_and_detached_peer_inherit_the_confirmed_scope() {
    use crate::daemon::{peer_credentials, peer_requires_session_authority, process_scope};
    use std::io::{BufRead, BufReader, Write};
    use std::os::{fd::AsFd, unix::net::UnixListener};

    if process_scope::HostedScope::for_launch().unwrap().is_none() {
        eprintln!("scope inheritance unqualified: no provable Linux user scope");
        return;
    }
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("observer.sock");
    let original = UnixListener::bind(&socket).unwrap();
    let script = r#"
import os, socket, sys

with open('/proc/self/cgroup') as groups:
    membership = next(row[3:].strip() for row in groups if row.startswith('0::'))
if os.fork():
    print(membership, flush=True)
    sys.stdin.readline()
    sys.exit(0)
os.setsid()
for _ in range(2):
    with socket.socket(socket.AF_UNIX) as peer:
        peer.settimeout(10)
        peer.connect(sys.argv[1])
        peer.sendall(f'{os.getppid()}\n'.encode())
        if peer.recv(1) != b'+':
            sys.exit(1)
"#;
    let spec = ProcessSpec::from(&crate::model::LaunchRecipe {
        program: "/usr/bin/python3".into(),
        arguments: vec![
            "-I".into(),
            "-c".into(),
            script.into(),
            socket.to_str().unwrap().into(),
        ],
        working_directory: directory.path().into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    });
    let mut provider = spawn_provider(&spec, &AtomicBool::new(false), None, false)
        .unwrap()
        .unwrap();
    let pid = provider.child.id();
    let stdout = provider.child.stdout.take().unwrap();
    let deadline = || Some(Instant::now() + Duration::from_secs(10));
    assert!(
        crate::descriptor::wait_for_activity(stdout.as_fd(), libc::POLLIN, deadline()).unwrap()
    );
    let mut membership = String::new();
    BufReader::new(stdout).read_line(&mut membership).unwrap();
    let membership = membership.trim_end();
    let scope = membership.strip_suffix("/provider").unwrap_or(membership);
    process_scope::confirm_session_scope(pid, scope).unwrap();
    let original_scope = std::fs::read_to_string("/proc/self/cgroup").unwrap();
    assert!(!original_scope.lines().any(|line| line.contains(scope)));
    let accept = |listener: &UnixListener| {
        assert!(
            crate::descriptor::wait_for_activity(listener.as_fd(), libc::POLLIN, deadline())
                .unwrap()
        );
        let (peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let credentials = peer_credentials(&peer).unwrap();
        process_scope::confirm_session_scope(credentials.pid, scope).unwrap();
        assert!(peer_requires_session_authority(&peer, credentials));
        let mut parent = String::new();
        BufReader::new(&peer).read_line(&mut parent).unwrap();
        let process = crate::daemon::PinnedProcess::socket_peer(&peer, credentials.pid).unwrap();
        (
            peer,
            process,
            credentials.pid,
            parent.trim_end().parse::<u32>().unwrap(),
        )
    };
    let (mut first, _, child, parent) = accept(&original);
    assert_eq!(parent, pid);
    provider.terminate().unwrap();

    // Rebind the same address and require a fresh peer identity after the
    // provider has exited. The detached peer cannot rely on its old ancestry.
    drop(original);
    std::fs::remove_file(&socket).unwrap();
    let replacement = UnixListener::bind(&socket).unwrap();
    first.write_all(b"+").unwrap();
    let (mut second, process, reparented, parent) = accept(&replacement);
    assert_eq!(child, reparented);
    assert_ne!(parent, pid);
    assert_ne!(parent, std::process::id());
    second.write_all(b"+").unwrap();
    assert!(
        crate::descriptor::wait_for_activity(process.exit_readiness(), libc::POLLIN, deadline())
            .unwrap()
    );
}

/// The commands a direct provider starts leave its cgroup, so a memory
/// kill of one ends that command alone and the conversation says so; a
/// memory kill of the provider itself is named as one when it exits.
/// The kills are made the way systemd-oomd makes them: it marks the
/// cgroup, then kills every process in it.
#[cfg(target_os = "linux")] // cgroups and systemd-oomd are Linux's.
#[test]
fn a_memory_kill_of_a_command_spares_its_provider_and_is_reported() {
    use std::io::{BufRead, Read, Write};
    use std::os::unix::process::ExitStatusExt;
    fn cgroup(pid: u32) -> String {
        std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .unwrap()
            .to_owned()
    }
    fn parent(pid: u32) -> u32 {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let after = stat.rsplit_once(") ").unwrap().1;
        after.split_whitespace().nth(1).unwrap().parse().unwrap()
    }
    fn mark_and_kill(leaf: &str) {
        let path = std::path::Path::new("/sys/fs/cgroup").join(leaf.trim_start_matches('/'));
        for (name, value) in [("user.oomd_ooms", "1"), ("user.oomd_kill", "1")] {
            let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
            let name = std::ffi::CString::new(name).unwrap();
            // SAFETY: NUL-terminated path and name and a live value buffer.
            let set = unsafe {
                libc::setxattr(
                    path.as_ptr(),
                    name.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                )
            };
            assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
        }
        std::fs::write(path.join("cgroup.kill"), "1").unwrap();
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        transport: TransportSpec::JsonLines,
        program: "/bin/sh".into(),
        // A one-process command, and a shell running a command of its
        // own, as an agent's Bash tool does. That one leaves the
        // provider's process group, as a tool may start its commands.
        arguments: vec![
            "-c".into(),
            "read go; sleep 300 & echo $!; sh -c 'setsid sleep 300 & echo $!; wait' & echo $!; read done"
                .into(),
        ],
        working_directory: std::env::current_dir().unwrap(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let (wake, mut woken) = UnixStream::pair().unwrap();
    let mut provider = spawn_provider(&spec, &AtomicBool::new(false), Some(wake), false)
        .unwrap()
        .unwrap();
    let root = provider.child.id();
    let Some(scope) = provider
        .scope
        .as_ref()
        .filter(|scope| scope.keeps_commands_apart())
    else {
        eprintln!("command cgroups unqualified: no delegated provider scope here");
        provider.terminate().unwrap();
        return;
    };
    let provider_leaf = cgroup(root);
    assert!(provider_leaf.ends_with("/provider"), "{provider_leaf}");
    let scope_path = provider_leaf.trim_end_matches("/provider").to_owned();
    let unit = scope_path.rsplit('/').next().unwrap();
    let policy = std::process::Command::new("systemctl")
        .args(["--user", "show", "-P", "OOMPolicy", unit])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&policy.stdout).trim(),
        "continue",
        "a memory kill in one leaf must not stop the provider's scope"
    );
    // Commands start only after the split, as a provider's do.
    writeln!(provider.child.stdin.as_mut().unwrap(), "go").unwrap();
    let mut stdout = std::io::BufReader::new(provider.child.stdout.take().unwrap());
    let mut pids = Vec::new();
    for _ in 0..3 {
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        pids.push(line.trim().parse::<u32>().unwrap());
    }
    // A shell prints a command's PID when it forks it, and a fork runs as
    // `sh` until it execs, so wait for both sleeps to have started.
    let command = |pid: u32| std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap();
    let (alone, shell, inner) = crate::test_timing::wait_for("the command tree", || {
        let find = |wanted: &dyn Fn(u32) -> bool| pids.iter().copied().find(|pid| wanted(*pid));
        let alone = find(&|pid| parent(pid) == root && command(pid) == "sleep\n")?;
        let shell = find(&|pid| pid != alone && parent(pid) == root)?;
        let inner = find(&|pid| parent(pid) == shell && command(pid) == "sleep\n")?;
        Some((alone, shell, inner))
    });
    assert_eq!(command(shell), "sh\n");
    crate::test_timing::eventually("commands leaving the provider's cgroup", || {
        [alone, shell, inner]
            .iter()
            .all(|pid| cgroup(*pid) != provider_leaf)
    });
    let alone_leaf = cgroup(alone);
    let shell_leaf = cgroup(shell);
    for leaf in [&alone_leaf, &shell_leaf] {
        let name = leaf.strip_prefix(&format!("{scope_path}/")).unwrap();
        assert!(name.starts_with("command-"), "{leaf}");
    }
    assert_ne!(alone_leaf, shell_leaf, "each command has its own cgroup");
    assert_eq!(
        cgroup(inner),
        shell_leaf,
        "a command's own commands stay with it"
    );
    assert_eq!(cgroup(root), provider_leaf, "the provider stays alone");

    mark_and_kill(&alone_leaf);
    let stops = crate::test_timing::wait_for("the stopped command's report", || {
        Some(scope.take_command_stops()).filter(|stops| !stops.is_empty())
    });
    assert_eq!(
        stops,
        vec![crate::daemon::process_scope::CommandStop {
            killer: crate::daemon::process_scope::Killer::Oomd,
            processes: Some(1),
        }]
    );
    let mut byte = [0];
    woken
        .set_read_timeout(Some(crate::test_timing::EVENTUALLY))
        .unwrap();
    woken.read_exact(&mut byte).unwrap();
    let report = command_stop_report(&stops, 0);
    assert!(
        report.starts_with(super::super::failure::COMMAND_OUT_OF_MEMORY),
        "{report}"
    );
    assert!(
        provider.child.try_wait().unwrap().is_none(),
        "the provider kept running"
    );
    assert_eq!(cgroup(inner), shell_leaf, "the other command kept running");

    // The kernel's OOM killer ends one process of a command, not all of
    // it: here a process over a small limit on the shell's leaf, which
    // it joins before it allocates.
    let leaf_path = std::path::Path::new("/sys/fs/cgroup").join(shell_leaf.trim_start_matches('/'));
    std::fs::write(leaf_path.join("memory.swap.max"), "0").unwrap();
    std::fs::write(leaf_path.join("memory.max"), "32M").unwrap();
    let mut hog = std::process::Command::new("/usr/bin/python3")
        .args([
            "-I",
            "-c",
            "import sys; sys.stdin.read(1); b = bytearray(256 << 20)",
        ])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::fs::write(leaf_path.join("cgroup.procs"), hog.id().to_string()).unwrap();
    hog.stdin.take().unwrap().write_all(b"x").unwrap();
    assert_eq!(hog.wait().unwrap().signal(), Some(libc::SIGKILL));
    let stops = crate::test_timing::wait_for("the kernel's kill being reported", || {
        Some(scope.take_command_stops()).filter(|stops| !stops.is_empty())
    });
    assert_eq!(
        stops,
        vec![crate::daemon::process_scope::CommandStop {
            killer: crate::daemon::process_scope::Killer::Kernel,
            processes: Some(1),
        }],
        "reported while the rest of the command runs on"
    );
    assert_eq!(cgroup(inner), shell_leaf);

    // The provider's own leaf, and with it the provider.
    mark_and_kill(&provider_leaf);
    let status = crate::test_timing::wait_for("the provider exiting from its kill", || {
        provider.observed_exit_status().unwrap()
    });
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    let report = exit_report(&provider, status);
    assert!(
        report.starts_with(super::super::failure::PROVIDER_OUT_OF_MEMORY),
        "{report}"
    );
    assert!(
        report.ends_with("Provider exited with signal: 9 (SIGKILL)"),
        "{report}"
    );
    // The command in a session of its own outlived the provider's kill.
    assert_eq!(cgroup(inner), shell_leaf);
    let ended = |pid: u32| {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |stat| {
            stat.rsplit_once(") ").unwrap().1.starts_with('Z')
        })
    };
    assert!(!ended(inner));
    // The force-stopped provider's teardown ends what it left, as
    // nothing else would.
    provider.terminate().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ended(inner) {
        assert!(
            Instant::now() < deadline,
            "a command outlived the provider that started it"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A process the agent detached, such as a dev server, outlives a chat
/// the user closes and a provider that finishes, as it asked to: only a
/// force-stopped provider's leftovers are ended, or those of a provider
/// whose owner decided to stop them, such as an unattended agent's.
#[test]
fn a_detached_command_outlives_a_closed_or_finished_provider() {
    use std::io::{BufRead, Write};
    fn ended(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |stat| {
            stat.rsplit_once(") ").unwrap().1.starts_with('Z')
        })
    }
    for (case, before, after, stop) in [
        ("closed", "", "", false),
        // cagents' own escalation to SIGKILL is not a forced stop.
        ("closed while ignoring SIGTERM", "trap '' TERM; ", "", false),
        ("finished", "", "; exit 0", false),
        ("closed by an owner stopping it", "", "", true),
    ] {
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: None,
            messages: None,
            transport: TransportSpec::JsonLines,
            program: "/bin/sh".into(),
            arguments: vec![
                "-c".into(),
                // The command reports its PID once it has left the
                // provider's process group, which teardown signals.
                format!(
                    "read go; {before}setsid sh -c 'echo $$; exec sleep 300' & read done{after}"
                ),
            ],
            working_directory: std::env::current_dir().unwrap(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let mut provider = spawn_provider(&spec, &AtomicBool::new(false), None, false)
            .unwrap()
            .unwrap();
        if !provider
            .scope
            .as_ref()
            .is_some_and(|scope| scope.keeps_commands_apart())
        {
            eprintln!("command cgroups unqualified: no delegated provider scope here");
            provider.terminate().unwrap();
            return;
        }
        let mut stdin = provider.child.stdin.take().unwrap();
        writeln!(stdin, "go").unwrap();
        let mut line = String::new();
        let mut stdout = std::io::BufReader::new(provider.child.stdout.take().unwrap());
        stdout.read_line(&mut line).unwrap();
        let detached: u32 = line.trim().parse().unwrap();
        if case == "finished" {
            writeln!(stdin, "done").unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while provider.observed_exit_status().unwrap().is_none() {
                assert!(Instant::now() < deadline, "the provider never finished");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        provider.stop_detached = stop;
        provider.terminate().unwrap();
        let survived = if stop {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !ended(detached) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            !ended(detached)
        } else {
            // Give a scope kill, were there one, time to land.
            std::thread::sleep(Duration::from_millis(200));
            !ended(detached)
        };
        // SAFETY: a plain signal to the test's own detached command.
        unsafe { libc::kill(detached as i32, libc::SIGKILL) };
        assert_eq!(
            survived,
            !stop,
            "a detached command {} with a {case} provider",
            if stop { "survived" } else { "ended" }
        );
    }
}

#[test]
fn logical_copy_serves_parent_and_complete_child_but_refuses_trimmed_child_after_exit() {
    struct CopyFixture;
    let body = format!("{}{}", "a".repeat(128 * 1024 - 1), "🦀界".repeat(30_000));
    fn message(text: &str) -> Item {
        Item {
            id: "same".into(),
            role: super::super::Role::Assistant,
            at: None,
            started_at: None,
            content: ItemContent::Text {
                text: text.into(),
                thinking: false,
                phase: Phase::Final,
            },
        }
    }
    impl Adapter for CopyFixture {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            panic!("copy reached provider")
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/usr/bin/true".into(),
        arguments: vec![],
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step {
        events: vec![
            Event::Item(message("parent")),
            Event::SubagentItem {
                id: "child".into(),
                item: message("complete child 🦀"),
            },
            Event::SubagentItem {
                id: "trimmed".into(),
                item: message(&body),
            },
        ],
        ..Default::default()
    };
    let store = preflight(&spec, &mut initial).unwrap();
    let handle =
        LocalHandle::start(spec, Box::new(CopyFixture), initial, store, None, |_| {}).unwrap();
    let snapshot = until(&handle, |snapshot| snapshot.exited);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !handle.is_completed() {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    let child = snapshot
        .subagents
        .iter()
        .find(|child| child.id == "child")
        .unwrap();
    assert_eq!(child.items[0].content, message("complete child 🦀").content);
    let trimmed = snapshot
        .subagents
        .iter()
        .find(|child| child.id == "trimmed")
        .unwrap();
    assert!(trimmed.items[0].content.byte_len() < 64 * 1024);
    assert_ne!(trimmed.items[0].content, message(&body).content);
    assert!(
        snapshot.text_copy_sources.children["trimmed"][0].is_none(),
        "a presentation placeholder is not complete text"
    );
    let parent_source = snapshot.text_copy_sources.conversation[0].as_ref().unwrap();
    let child_source = snapshot.text_copy_sources.children["child"][0]
        .as_ref()
        .unwrap();
    assert_eq!(
        parent_source.scope,
        super::super::TextCopyScope::Conversation
    );
    assert_eq!(
        child_source.scope,
        super::super::TextCopyScope::Subagent { id: "child".into() }
    );
    for (source, expected) in [
        (parent_source, "parent"),
        (child_source, "complete child 🦀"),
    ] {
        let mut copied = String::new();
        loop {
            let page = handle.text_copy(source, copied.len() as u64).unwrap();
            copied.push_str(&page.text);
            if page.done {
                break;
            }
        }
        assert_eq!(copied.as_bytes(), expected.as_bytes());
    }
    let mut unavailable = child_source.clone();
    unavailable.scope = super::super::TextCopyScope::Subagent {
        id: "trimmed".into(),
    };
    assert!(handle.text_copy(&unavailable, 0).is_err());
    assert!(
        handle
            .command(Command::ReadTextCopy {
                source: child_source.clone(),
                offset: 0
            })
            .unwrap_err()
            .contains("requester-specific")
    );
}

#[test]
fn provider_exit_stops_pending_claude_file_edits_in_cached_and_fresh_queries() {
    use super::super::FileChangeReply;
    for (name, input) in [
        (
            "Edit",
            serde_json::json!({"file_path":"a.rs","old_string":"old","new_string":"new"}),
        ),
        (
            "Write",
            serde_json::json!({"file_path":"a.rs","content":"new\n"}),
        ),
    ] {
        let call = serde_json::json!({
            "type":"assistant", "uuid":"call", "message":{
                "id":"message", "role":"assistant", "content":[{
                    "type":"tool_use", "id":"edit", "name":name, "input":input
                }]
            }
        });
        // The test's explicit refresh ends this hidden provider.
        let (_directory, handle) = claude_initialization_pipe(&format!(
            "print(json.dumps({{'type': 'control_response', 'response': {{'subtype': 'success', 'request_id': request['request_id'], 'response': {{}}}}}}), flush=True)\n\
             print({call:?}, flush=True)\n\
             assert json.loads(sys.stdin.readline())['request']['subtype'] == 'get_context_usage'\n\
             sys.exit(7)\n",
            call = call.to_string(),
        ));
        // Keep the provider blocked until its running edit has been published.
        let running = until(&handle, |snapshot| {
            snapshot.file_changes.files.len() == 1 && snapshot.file_changes.files[0].pending == 1
        });
        let file = &running.file_changes.files[0];
        let Some(FileChangeReply::Patches(before)) = handle
            .file_query(&Command::LoadFileChangePatches {
                request_id: 1,
                key: file.key.clone(),
                cursor: None,
                revision: file.revision,
            })
            .unwrap()
        else {
            panic!("expected running patch");
        };
        assert!(before.error.is_none());
        assert_eq!(before.patches[0].status, ToolStatus::Running);
        handle.command(Command::Refresh).unwrap();
        let stopped = until(&handle, |snapshot| snapshot.exited && handle.is_completed());
        handle.close().unwrap();
        assert!(
            stopped.items.iter().any(|item| matches!(
                item.content,
                ItemContent::Changes {
                    status: ToolStatus::Stopped,
                    ..
                }
            )),
            "the transcript must stop the {name} call"
        );
        let Some(FileChangeReply::Files(fresh)) = handle
            .file_query(&Command::LoadFileChanges {
                request_id: 2,
                after: None,
            })
            .unwrap()
        else {
            panic!("expected retained file list");
        };
        let Some(FileChangeReply::Patches(after)) = handle
            .file_query(&Command::LoadFileChangePatches {
                request_id: 3,
                key: file.key.clone(),
                cursor: None,
                revision: file.revision,
            })
            .unwrap()
        else {
            panic!("expected retained patch");
        };
        assert!(after.error.is_none());
        assert_eq!(after.patches[0].diff, before.patches[0].diff);
        let published = &stopped.file_changes.files[0];
        let queried = &fresh.files[0];
        assert_eq!(
            (
                (published.pending, published.failed, published.succeeded),
                (queried.pending, queried.failed, queried.succeeded),
                after.patches[0].status,
            ),
            ((0, 1, 0), (0, 1, 0), ToolStatus::Stopped),
            "provider exit must stop {name} in the published summary, fresh list and patch"
        );
        assert_eq!(stopped.file_changes.files, fresh.files);
        assert_eq!(stopped.file_changes.revision, fresh.revision);
        assert!(fresh.revision > running.file_changes.revision);
        assert!(queried.revision > file.revision);
        assert_eq!(after.revision, queried.revision);
        assert_eq!(fresh.total_files, 1);
        assert_eq!(fresh.applied_files, 0);
    }
}

#[test]
fn file_changes_cache_queries_remain_available_after_provider_exit() {
    struct CacheFixture;
    impl Adapter for CacheFixture {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Item(Item {
                    id: "edit".into(),
                    role: super::super::Role::Assistant,
                    started_at: None,
                    at: None,
                    content: ItemContent::Changes {
                        changes: vec![super::super::FileChange {
                            lines: crate::chat::LineOrigin::File,
                            path: "a.rs".into(),
                            kind: super::super::ChangeKind::Updated,
                            diff: "@@ -1 +1 @@\n-old\n+new\n".into(),
                            patch_too_large: false,
                        }],
                        status: ToolStatus::Succeeded,
                    },
                })],
                ..Default::default()
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            panic!("cache query reached provider")
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/usr/bin/true".into(),
        arguments: vec![],
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut adapter: Box<dyn Adapter> = Box::new(CacheFixture);
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| snapshot.exited);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !handle.is_completed() {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    let Some(super::super::FileChangeReply::Files(summary)) = handle
        .file_query(&Command::LoadFileChanges {
            request_id: 1,
            after: None,
        })
        .unwrap()
    else {
        panic!("expected cached list")
    };
    assert_eq!(summary.applied_files, 1);
    let Some(super::super::FileChangeReply::Patches(page)) = handle
        .file_query(&Command::LoadFileChangePatches {
            request_id: 2,
            key: summary.files[0].key.clone(),
            cursor: None,
            revision: summary.files[0].revision,
        })
        .unwrap()
    else {
        panic!("expected cached patch")
    };
    assert!(page.error.is_none());
    assert!(page.patches[0].diff.contains("+new"));
}
#[test]
fn login_recovery_clears_only_captured_failure_without_new_error_or_turn() {
    let failure = "Authentication required. Please sign in again.".to_owned();
    let proof = Event::LoginRecovered {
        failure: failure.clone(),
    };
    let mut error = Some(failure.clone());
    let mut pending = Some(failure.clone());
    recover_login_error(&mut error, &mut pending, &proof);
    assert_eq!(error, None);
    assert_eq!(pending, None);
    let mut error = Some(failure.clone());
    let mut pending = Some(failure.clone());
    recover_login_error(
        &mut error,
        &mut pending,
        &Event::LoginVerificationFailed {
            failure: failure.clone(),
            detail: "finish signing in".into(),
        },
    );
    assert_eq!(
        error,
        Some(format!(
            "{failure}\nSign-in verification: finish signing in"
        ))
    );
    assert_eq!(pending, None);
    for invalidation in [
        Event::Error {
            message: failure.clone(),
            fatal: false,
        },
        Event::HistoryError("disk read failed".into()),
        Event::TurnStarted,
        Event::Waiting(true),
        Event::Status {
            busy: true,
            detail: "new turn".into(),
        },
        Event::Reset {
            reason: "new thread".into(),
        },
        Event::Exited { code: None },
    ] {
        let mut error = Some(failure.clone());
        let mut pending = Some(failure.clone());
        recover_login_error(&mut error, &mut pending, &invalidation);
        recover_login_error(&mut error, &mut pending, &proof);
        recover_login_error(
            &mut error,
            &mut pending,
            &Event::LoginVerificationFailed {
                failure: failure.clone(),
                detail: "late failed refresh".into(),
            },
        );
        assert_eq!(
            error,
            Some(failure.clone()),
            "late proof cannot clear a later lifecycle or identical error"
        );
    }
    let mut error = Some("unrelated provider error".into());
    let mut pending = Some(failure.clone());
    recover_login_error(&mut error, &mut pending, &proof);
    assert_eq!(error, Some("unrelated provider error".into()));
    let mut error = Some(failure);
    let mut pending = None;
    recover_login_error(&mut error, &mut pending, &proof);
    assert!(error.is_some(), "unsolicited proof grants no recovery");
}
#[test]
fn repeated_failed_verifications_keep_only_bounded_latest_detail_and_history() {
    let failure = "Authentication required. Please sign in again.";
    let mut state = Snapshot {
        error: Some(failure.into()),
        session_id: Some("retained-thread".into()),
        ..Default::default()
    };
    state
        .items
        .push(Arc::new(text("retained", "original history")));
    let retained = state.items.clone();
    let mut indices = BTreeMap::new();
    for attempt in 0..100 {
        let captured = state.error.clone().unwrap();
        let mut pending = Some(captured.clone());
        let event = Event::LoginVerificationFailed {
            failure: captured,
            detail: format!("Attempt {attempt}: {}", "é".repeat(2000)),
        };
        recover_login_error(&mut state.error, &mut pending, &event);
        apply_event(&mut state, &mut indices, event);
        let message = state.error.as_deref().unwrap();
        let detail = super::super::sign_in_verification_detail(message).unwrap();
        assert!(detail.starts_with(&format!("Attempt {attempt}:")));
        assert_eq!(detail.chars().count(), 512);
        assert_eq!(message.matches("Sign-in verification: ").count(), 1);
        assert!(message.starts_with(failure));
        assert_eq!(state.items, retained);
        assert_eq!(state.session_id.as_deref(), Some("retained-thread"));
        assert_eq!(pending, None);
    }
    let captured = state.error.clone().unwrap();
    let mut pending = Some(captured.clone());
    recover_login_error(
        &mut state.error,
        &mut pending,
        &Event::LoginRecovered { failure: captured },
    );
    assert_eq!(state.error, None);
    assert_eq!(state.items, retained);
}

/// A provider can take a message off cagents' hands and refuse it afterwards,
/// as Codex can a steer. Each sender waits for the answer to its own message,
/// also behind another, while the conversation goes on taking commands.
#[test]
fn each_message_the_provider_answers_later_is_answered_by_itself() {
    use crate::chat::failure::delivery::LOST_DELIVERY_OUTCOME;
    struct Answers(crossbeam_channel::Sender<()>);
    impl Adapter for Answers {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            Ok(match command {
                Command::Compact => Step {
                    events: vec![
                        Event::Ready(true),
                        Event::Status {
                            busy: true,
                            detail: String::new(),
                        },
                    ],
                    ..Step::default()
                },
                Command::Prompt { text, .. } => {
                    self.0.send(()).unwrap();
                    Step {
                        prompt_acknowledgement: Some(PromptAcknowledgement::Pending(text)),
                        ..Step::default()
                    }
                }
                // The provider's answer to each message `model` names.
                Command::SetModel { model, .. } => {
                    let mut step = Step::default();
                    for message in model.split('+') {
                        let result = match message {
                            "refused" => Err(format!("fixture refuses {message}")),
                            "unconfirmed" => Err(LOST_DELIVERY_OUTCOME.into()),
                            _ => Ok(()),
                        };
                        step.settle_prompt(message.into(), result);
                    }
                    step
                }
                Command::Interrupt => turn_ended(),
                _ => return Err("unsupported fixture command".into()),
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step::default();
    let store = preflight(&spec, &mut initial).unwrap();
    let (taken, submitted) = crossbeam_channel::unbounded();
    let handle =
        LocalHandle::start(spec, Box::new(Answers(taken)), initial, store, None, |_| {}).unwrap();
    handle.command(Command::Compact).unwrap();
    for mode in [
        super::super::PromptMode::Steer,
        super::super::PromptMode::Queue,
    ] {
        let send = |text: &str| {
            let (handle, text) = (handle.clone(), text.to_owned());
            let sender = thread::spawn(move || {
                handle.try_command(Command::Prompt {
                    text,
                    attachments: Vec::new(),
                    mode,
                })
            });
            submitted.recv_timeout(Duration::from_secs(5)).unwrap();
            sender
        };
        let answer = |message: &str| {
            handle
                .command(Command::SetModel {
                    model: message.into(),
                    reasoning: None,
                })
                .unwrap();
        };
        let refused = send("refused");
        let kept = send("kept");
        answer("kept");
        assert_eq!(kept.join().unwrap(), Ok(()));
        assert!(!refused.is_finished(), "its own answer is still to come");
        answer("refused");
        assert_eq!(
            refused.join().unwrap(),
            Err(Rejection::Refused("fixture refuses refused".into()))
        );
        // One frame can answer for several, and not know what became of one.
        let unconfirmed = send("unconfirmed");
        let kept = send("kept");
        answer("unconfirmed+kept");
        assert_eq!(kept.join().unwrap(), Ok(()));
        assert_eq!(
            unconfirmed.join().unwrap(),
            Err(Rejection::Unacknowledged(LOST_DELIVERY_OUTCOME.into()))
        );
    }
    // One the provider never answers may have been taken.
    let unanswered = thread::spawn({
        let handle = handle.clone();
        move || {
            handle.try_command(Command::Prompt {
                text: "unanswered".into(),
                attachments: Vec::new(),
                mode: super::super::PromptMode::Steer,
            })
        }
    });
    submitted.recv_timeout(Duration::from_secs(5)).unwrap();
    handle.close().unwrap();
    assert!(matches!(
        unanswered.join().unwrap(),
        Err(Rejection::Unacknowledged(_))
    ));
}

/// Whoever stops one command hears how that went, or that nobody said, and
/// the turn under way goes on.
#[test]
fn stopping_one_command_is_answered_by_itself() {
    struct Commands(crossbeam_channel::Sender<()>);
    impl Adapter for Commands {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            Ok(match command {
                Command::Compact => Step {
                    events: vec![
                        Event::Ready(true),
                        Event::Status {
                            busy: true,
                            detail: String::new(),
                        },
                    ],
                    ..Step::default()
                },
                // The provider's answer about the command `model` names.
                Command::SetModel { model, .. } => Step {
                    prompt_acknowledgement: Some(PromptAcknowledgement::Settled {
                        request: model,
                        result: Ok(()),
                    }),
                    ..Step::default()
                },
                Command::Interrupt => turn_ended(),
                _ => return Err("unsupported fixture command".into()),
            })
        }
        fn stop_task(&mut self, item: &str) -> Result<Step, String> {
            if item == "gone" {
                return Err("fixture runs no such command".into());
            }
            self.0.send(()).unwrap();
            Ok(Step {
                prompt_acknowledgement: Some(PromptAcknowledgement::Pending(item.into())),
                ..Step::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step::default();
    let store = preflight(&spec, &mut initial).unwrap();
    let (taken, stops) = crossbeam_channel::unbounded();
    let handle = LocalHandle::start(
        spec,
        Box::new(Commands(taken)),
        initial,
        store,
        None,
        |_| {},
    )
    .unwrap();
    handle.command(Command::Compact).unwrap();
    assert_eq!(
        handle.stop_task("gone".into()),
        Err(Rejection::Refused("fixture runs no such command".into()))
    );
    let stop = |item: &str| {
        let (handle, item) = (handle.clone(), item.to_owned());
        let asked = thread::spawn(move || handle.stop_task(item));
        stops.recv_timeout(Duration::from_secs(5)).unwrap();
        asked
    };
    let (server, log) = (stop("server"), stop("log"));
    handle
        .command(Command::SetModel {
            model: "log".into(),
            reasoning: None,
        })
        .unwrap();
    assert_eq!(log.join().unwrap(), Ok(()));
    let snapshot = handle.snapshot(None).unwrap();
    assert!(snapshot.busy, "the turn goes on");
    assert_eq!(snapshot.error, None);
    // The provider never says how the other went.
    assert!(matches!(
        server.join().unwrap(),
        Err(Rejection::Unacknowledged(_))
    ));
    handle.close().unwrap();
}

/// Codex answers a `/goal` later, and none need start a turn, though one sent
/// as a message between turns first shows as waiting for one.
#[test]
fn a_goal_command_between_turns_leaves_the_chat_idle() {
    struct Goals;
    impl Adapter for Goals {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            let text = match command {
                Command::Compact => {
                    return Ok(Step {
                        events: vec![Event::Ready(true)],
                        ..Step::default()
                    });
                }
                Command::Prompt { text, .. } => text,
                Command::Slash { command } => command,
                _ => return Err("unsupported fixture command".into()),
            };
            // `cat` sends it back, as the provider's answer.
            Ok(Step {
                writes: vec![serde_json::json!({"answers": text})],
                prompt_acknowledgement: Some(PromptAcknowledgement::Pending(text)),
                ..Step::default()
            })
        }
        fn receive(&mut self, frame: Value) -> Result<Step, String> {
            let request = frame["answers"].as_str().unwrap().to_owned();
            let result = if request == "/goal pause" {
                Ok(())
            } else {
                Err("No goal is set".to_owned())
            };
            Ok(Step {
                events: vec![Event::Status {
                    busy: false,
                    detail: String::new(),
                }],
                prompt_acknowledgement: Some(PromptAcknowledgement::Settled { request, result }),
                ..Step::default()
            })
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step::default();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(Goals), initial, store, None, |_| {}).unwrap();
    handle.command(Command::Compact).unwrap();
    let steer = |text: &str| Command::Prompt {
        text: text.into(),
        attachments: Vec::new(),
        mode: super::super::PromptMode::Steer,
    };
    let slash = |text: &str| Command::Slash {
        command: text.into(),
    };
    let refused = || Err(Rejection::Refused("No goal is set".into()));
    for (command, answer) in [
        (steer("/goal pause"), Ok(())),
        (steer("/goal resume"), refused()),
        (slash("/goal pause"), Ok(())),
        (slash("/goal resume"), refused()),
    ] {
        assert_eq!(handle.try_command(command), answer);
        assert!(!handle.snapshot(None).unwrap().busy);
    }
    handle.close().unwrap();
}

#[test]
fn a_message_given_to_a_running_turn_keeps_what_the_provider_said_it_is_doing() {
    struct Turns;
    impl Adapter for Turns {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            Ok(match command {
                Command::Compact => Step {
                    events: vec![Event::Ready(true)],
                    ..Step::default()
                },
                Command::Refresh => Step {
                    events: vec![Event::Status {
                        busy: true,
                        detail: crate::chat::WAITING_ON_BACKGROUND_WORK.into(),
                    }],
                    ..Step::default()
                },
                Command::Interrupt => turn_ended(),
                _ => Step::default(),
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step::default();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(Turns), initial, store, None, |_| {}).unwrap();
    let prompt = |mode| Command::Prompt {
        text: "more".into(),
        attachments: Vec::new(),
        mode,
    };
    handle.command(Command::Compact).unwrap();
    handle
        .command(prompt(super::super::PromptMode::Send))
        .unwrap();
    let started = handle.snapshot(None).unwrap();
    assert!(started.busy);
    assert_eq!(started.detail, "Waiting for provider turn");

    handle.command(Command::Refresh).unwrap();
    for mode in [
        super::super::PromptMode::Queue,
        super::super::PromptMode::Steer,
    ] {
        handle.command(prompt(mode)).unwrap();
        let running = handle.snapshot(None).unwrap();
        assert!(running.busy);
        assert_eq!(running.detail, crate::chat::WAITING_ON_BACKGROUND_WORK);
    }
    handle.close().unwrap();
}

/// A message written while the conversation looked idle can arrive after a
/// turn began by itself. It waits for the next turn rather than being refused.
#[test]
fn a_message_that_meets_a_turn_just_begun_waits_for_the_next_one() {
    use super::super::PromptMode;
    let command = |text: &str, mode| Command::Prompt {
        text: text.into(),
        attachments: Vec::new(),
        mode,
    };
    let mut state = Snapshot::default();
    state.capabilities.queue = true;
    let goes =
        |state: &Snapshot, text: &str, mode| match meets_turn(state, false, command(text, mode)) {
            Command::Prompt { mode, .. } => mode,
            other => panic!("{other:?}"),
        };
    assert_eq!(goes(&state, "next", PromptMode::Send), PromptMode::Send);
    state.busy = true;
    assert_eq!(goes(&state, "next", PromptMode::Send), PromptMode::Queue);
    assert_eq!(goes(&state, "next", PromptMode::Steer), PromptMode::Steer);
    // Only between turns does a command mean what it was sent for.
    state.commands = vec![crate::chat::SlashCommand {
        name: "clear".into(),
        description: String::new(),
    }];
    assert_eq!(goes(&state, " /clear", PromptMode::Send), PromptMode::Send);
    // A path only looks like one.
    for path in ["/srv/logs is full", "/clearance is missing", "// a comment"] {
        assert_eq!(goes(&state, path, PromptMode::Send), PromptMode::Queue);
    }
    // Nothing would hold it, so the provider says why it can't go.
    state.capabilities.queue = false;
    assert_eq!(goes(&state, "next", PromptMode::Send), PromptMode::Send);
}

/// Where the provider keeps no queue, whoever sent such a message is told. The
/// turn it met hasn't failed, so the conversation shows no error.
#[test]
fn a_message_refused_for_a_turn_just_begun_is_no_error_of_the_conversation() {
    use crate::chat::failure::delivery::TURN_BEGAN;
    struct Refusing;
    impl Adapter for Refusing {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Err(TURN_BEGAN.into())
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step::default();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle =
        LocalHandle::start(spec, Box::new(Refusing), initial, store, None, |_| {}).unwrap();
    let refused = handle.command(Command::Prompt {
        text: "more".into(),
        attachments: Vec::new(),
        mode: super::super::PromptMode::Send,
    });
    assert_eq!(refused, Err(TURN_BEGAN.into()));
    assert_eq!(handle.snapshot(None).unwrap().error, None);
    handle.close().unwrap();
}

/// A move to another account learns the goal from the chat it stopped, and has
/// the one it opened say that the goal stayed behind.
#[test]
fn a_stopped_chat_keeps_the_goal_that_the_next_one_is_told_of() {
    struct WithGoal;
    impl Adapter for WithGoal {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn stopped_continuity(&self) -> super::super::protocol::StoppedContinuity {
            super::super::protocol::StoppedContinuity::Codex {
                policy: None,
                unfinished_goal: Some("Fix the build".into()),
            }
        }
        fn goal_stayed_behind(&mut self, goal: String) -> Step {
            Step {
                events: vec![Event::Error {
                    message: goal,
                    fatal: false,
                }],
                ..Step::default()
            }
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step::default();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = Handle::start(spec, Box::new(WithGoal), initial, store, None, |_| {}).unwrap();
    assert_eq!(handle.unfinished_goal(), None, "it still runs");
    handle.goal_stayed_behind("Check the logs".into()).unwrap();
    crate::test_timing::eventually("the chat being told", || {
        handle.snapshot(None).unwrap().error.as_deref() == Some("Check the logs")
    });
    handle.close().unwrap();
    crate::test_timing::eventually("the chat stopping", || handle.is_completed());
    assert_eq!(handle.unfinished_goal().as_deref(), Some("Fix the build"));
}

/// What an agent or the daemon asks for never arrives as the person's choice.
#[test]
fn only_a_mode_the_person_chose_arrives_as_theirs() {
    struct Modes;
    impl Modes {
        fn step(says: &str) -> Step {
            Step {
                events: vec![Event::PermissionMode(Some(says.into()))],
                ..Step::default()
            }
        }
    }
    impl Adapter for Modes {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            match command {
                Command::SetPermissionMode { mode } => Ok(Self::step(&mode)),
                _ => Err("unsupported fixture command".into()),
            }
        }
        fn mode_chosen_by_person(&mut self, mode: String) -> Result<Step, String> {
            Ok(Self::step(&format!("the person's {mode}")))
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step::default();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = Handle::start(spec, Box::new(Modes), initial, store, None, |_| {}).unwrap();
    let mode = || "yolo".to_owned();
    handle.choose_mode(mode()).map_err(String::from).unwrap();
    let shown = || handle.snapshot(None).unwrap().permission_mode;
    assert_eq!(shown().as_deref(), Some("the person's yolo"));
    handle
        .command(Command::SetPermissionMode { mode: mode() })
        .unwrap();
    assert_eq!(shown().as_deref(), Some("yolo"));
    handle.close().unwrap();
}

/// A provider that has yet to answer a stop can have begun another turn, which
/// ends with the stop and takes what joined it along.
#[test]
fn a_message_sent_while_a_stop_is_unconfirmed_waits_in_the_queue() {
    use super::super::PromptMode;
    let mut state = Snapshot {
        commands: vec![crate::chat::SlashCommand {
            name: "clear".into(),
            description: String::new(),
        }],
        ..Snapshot::default()
    };
    for (queue, text, mode, goes) in [
        (true, "next", PromptMode::Send, PromptMode::Queue),
        (true, "next", PromptMode::Steer, PromptMode::Queue),
        (true, "/clear", PromptMode::Send, PromptMode::Send),
        // The provider says why it can't go.
        (false, "next", PromptMode::Send, PromptMode::Send),
        (false, "next", PromptMode::Steer, PromptMode::Steer),
    ] {
        state.capabilities.queue = queue;
        for busy in [false, true] {
            state.busy = busy;
            let command = Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode,
            };
            let Command::Prompt { mode: went, .. } = meets_turn(&state, true, command) else {
                panic!("still a message");
            };
            assert_eq!(went, goes, "{text} {mode:?} {busy} {queue}");
        }
    }
}

/// A message the provider only takes into its queue may run now, later or
/// not until asked, so the chat waits for the provider to say that it works.
#[test]
fn a_message_an_idle_provider_queues_does_not_make_the_chat_look_at_work() {
    use super::super::PromptMode;
    struct Queues(crossbeam_channel::Sender<PromptMode>);
    impl Adapter for Queues {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            Ok(match command {
                Command::Compact => Step {
                    events: vec![
                        Event::Ready(true),
                        Event::Capabilities(super::super::Capabilities {
                            queue: true,
                            ..Default::default()
                        }),
                    ],
                    ..Step::default()
                },
                Command::Prompt { text, mode, .. } => {
                    self.0.send(mode).unwrap();
                    Step {
                        // With nothing ahead of it, a message to queue starts
                        // the turn itself.
                        prompt_queued: mode == PromptMode::Queue && text != "alone",
                        prompt_acknowledgement: Some(PromptAcknowledgement::Pending(text)),
                        ..Step::default()
                    }
                }
                // The provider's answer to the message `model` names.
                Command::SetModel { model, .. } => Step {
                    prompt_acknowledgement: Some(PromptAcknowledgement::Settled {
                        request: model,
                        result: Ok(()),
                    }),
                    ..Step::default()
                },
                Command::Interrupt => turn_ended(),
                _ => return Err("unsupported fixture command".into()),
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step::default();
    let store = preflight(&spec, &mut initial).unwrap();
    let (taken, submitted) = crossbeam_channel::unbounded();
    let handle =
        LocalHandle::start(spec, Box::new(Queues(taken)), initial, store, None, |_| {}).unwrap();
    handle.command(Command::Compact).unwrap();
    let send = |text: &'static str, mode| {
        let handle = handle.clone();
        let sender = thread::spawn(move || {
            handle.try_command(Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode,
            })
        });
        let went = submitted.recv_timeout(Duration::from_secs(5)).unwrap();
        (sender, went)
    };
    let answer = |message: &str| {
        handle
            .command(Command::SetModel {
                model: message.into(),
                reasoning: None,
            })
            .unwrap();
    };
    let (behind, _) = send("behind", PromptMode::Queue);
    answer("behind");
    assert_eq!(behind.join().unwrap(), Ok(()));
    assert!(!handle.snapshot(None).unwrap().busy);
    // One that starts the turn is at work before the provider says so, and
    // what is sent meanwhile waits for the next.
    let (alone, _) = send("alone", PromptMode::Queue);
    let (next, went) = send("next", PromptMode::Send);
    assert_eq!(went, PromptMode::Queue);
    assert!(!alone.is_finished(), "its answer is still to come");
    assert!(handle.snapshot(None).unwrap().busy);
    answer("alone");
    answer("next");
    assert_eq!(alone.join().unwrap(), Ok(()));
    assert_eq!(next.join().unwrap(), Ok(()));
    handle.close().unwrap();
}

#[test]
fn idle_close_expired_request_leaves_the_actor_available() {
    let (handle, release) = pause_idle_stdio_actor();
    drop(queue_idle_close(
        &handle,
        IdleClose::Capacity(DetachedWork::Stop),
        Instant::now() + OWNERSHIP_ACKNOWLEDGEMENT,
    ));
    // The deadline also applies if the caller has not dropped its receiver yet.
    let expired = queue_idle_close(
        &handle,
        IdleClose::AccountSwitch(DetachedWork::Spare),
        Instant::now(),
    );

    release.send(()).unwrap();
    assert_eq!(handle.check_update_readiness(), Ok(UpdateReadiness::Idle));
    assert_eq!(
        expired.try_recv(),
        Err(crossbeam_channel::TryRecvError::Disconnected)
    );
    assert!(!handle.0.stop.load(Ordering::Acquire));
    assert!(handle.0.detached_work.get().is_none());
    assert!(!handle.0.retain_cleanup_receipt.load(Ordering::Acquire));
    handle.close().unwrap();
}

#[test]
fn idle_close_accepted_request_tears_down_without_another_wake() {
    let (handle, release) = pause_idle_stdio_actor();
    let response = queue_idle_close(
        &handle,
        IdleClose::Capacity(DetachedWork::Spare),
        Instant::now() + OWNERSHIP_ACKNOWLEDGEMENT,
    );
    release.send(()).unwrap();
    assert_eq!(
        response
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap(),
        IdleCloseOutcome::Granted
    );
    // Keep the provider quiet and leave the handle open until teardown finishes.
    let stopped = until(&handle, |snapshot| snapshot.exited && handle.is_completed());
    assert!(stopped.error.is_none());
    assert_eq!(handle.0.detached_work.get(), Some(DetachedWork::Spare));
    handle.close().unwrap();
}

#[test]
fn commands_still_queued_when_the_chat_ends_are_refused() {
    let (handle, release) = pause_idle_stdio_actor();
    let answer = handle
        .begin_courier_prompt("hello".into(), CourierEntry::Prompt, Duration::ZERO)
        .unwrap();
    let close = queue_idle_close(
        &handle,
        IdleClose::Capacity(DetachedWork::Spare),
        Instant::now() + OWNERSHIP_ACKNOWLEDGEMENT,
    );
    // Its turn is settled, so the actor ends without reading its queue again.
    handle.request_stop();
    release.send(()).unwrap();
    assert_eq!(
        answer.wait(),
        Err(Rejection::Refused("Chat is closing".into()))
    );
    assert_eq!(
        close.recv().unwrap(),
        Err(Rejection::Refused("Chat is closing".into()))
    );
    handle.close().unwrap();
}

/// The mode the provider had isn't the one the person chose last, though the
/// provider never heard of that one.
#[test]
fn a_mode_refused_as_the_chat_ends_is_not_settled() {
    for chosen in [
        Command::Interrupt,
        Command::SetPermissionMode {
            mode: "plan".into(),
        },
    ] {
        let settles = matches!(chosen, Command::Interrupt);
        let (handle, release) = pause_idle_stdio_actor();
        let answer = handle
            .enqueue_actor_command(ActorCommand::Provider {
                run: None,
                command: chosen,
                decline_only: false,
                by_agent: false,
            })
            .unwrap();
        handle.request_stop();
        release.send(()).unwrap();
        assert_eq!(
            answer.recv_timeout(Duration::from_secs(5)).unwrap(),
            Err(Rejection::Refused("Chat is closing".into()))
        );
        handle.close().unwrap();
        assert!(handle.is_completed());
        assert_eq!(handle.stopped_mode_settled(), settles);
    }
}

/// Commands are refused as they are sent once the actor stopped taking them,
/// which is before the chat counts as stopped, and from then on.
#[test]
fn a_mode_refused_as_it_is_sent_is_not_settled() {
    let mode = || Command::SetPermissionMode {
        mode: "plan".into(),
    };
    for chosen in [Command::Interrupt, mode()] {
        let settles = matches!(chosen, Command::Interrupt);
        let (entered, parked) = crossbeam_channel::bounded(1);
        let (release, wait) = crossbeam_channel::bounded(1);
        let spec = ProcessSpec::from(&crate::model::LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), "exit 7".into()],
            working_directory: std::env::temp_dir(),
            environment: BTreeMap::new(),
            unset_environment: Default::default(),
        });
        let mut initial = Step::default();
        let store = preflight(&spec, &mut initial).unwrap();
        // The worker reports the failed exit while it tears the chat down.
        let handle =
            LocalHandle::start(spec, Box::new(Echo), initial, store, None, move |update| {
                if matches!(update, Update::FailureChanged) {
                    entered.send(()).unwrap();
                    wait.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            })
            .unwrap();
        let send = |command| {
            handle.enqueue_actor_command(ActorCommand::Provider {
                run: None,
                command,
                decline_only: false,
                by_agent: false,
            })
        };
        parked.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(handle.0.draining.load(Ordering::Acquire));
        assert!(!handle.is_completed());
        assert!(send(chosen).is_err());
        release.send(()).unwrap();
        handle.close().unwrap();
        assert!(handle.is_completed());
        assert_eq!(handle.stopped_mode_settled(), settles);

        assert!(send(mode()).is_err());
        assert!(!handle.stopped_mode_settled());
    }
}

/// A provider that ended can still have output to read, and commands that
/// arrive meanwhile are refused before the worker empties its queue.
#[cfg(target_os = "linux")]
#[test]
fn a_mode_refused_while_the_last_output_is_read_is_not_settled() {
    struct Parks {
        entered: crossbeam_channel::Sender<()>,
        release: crossbeam_channel::Receiver<()>,
    }
    impl Adapter for Parks {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }

        fn command(&mut self, _: Command) -> Result<Step, String> {
            panic!("no provider input expected")
        }

        fn receive(&mut self, frame: Value) -> Result<Step, String> {
            if frame.is_number() {
                self.entered.send(()).unwrap();
                self.release.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            Ok(Step::default())
        }
    }

    for chosen in [
        Command::Interrupt,
        Command::SetPermissionMode {
            mode: "plan".into(),
        },
    ] {
        let settles = matches!(chosen, Command::Interrupt);
        let (entered, parked) = crossbeam_channel::bounded(1);
        let (release, wait) = crossbeam_channel::bounded(1);
        // The actor reads 8 KiB a pass. The second number is past what it read
        // before the exit, and what follows takes it more passes.
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: None,
            messages: None,
            unset_environment: Default::default(),
            transport: TransportSpec::JsonLines,
            program: "/bin/sh".into(),
            arguments: vec![
                "-c".into(),
                r#"printf '1\n"%09000d"\n2\n"%020000d"\n' 0 0; exit 7"#.into(),
            ],
            working_directory: std::env::temp_dir(),
            environment: BTreeMap::new(),
        };
        let mut adapter = Parks {
            entered,
            release: wait,
        };
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let handle =
            LocalHandle::start(spec, Box::new(adapter), initial, store, None, |_| {}).unwrap();
        parked.recv_timeout(Duration::from_secs(5)).unwrap();
        // Ended, and left for the actor to reap.
        let provider = handle.provider_process().unwrap();
        let mut status = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
        assert_eq!(
            unsafe {
                libc::waitid(
                    libc::P_PID,
                    provider.pid as libc::id_t,
                    status.as_mut_ptr(),
                    libc::WEXITED | libc::WNOWAIT,
                )
            },
            0
        );
        release.send(()).unwrap();
        parked.recv_timeout(Duration::from_secs(5)).unwrap();
        let answer = handle
            .enqueue_actor_command(ActorCommand::Provider {
                run: None,
                command: chosen,
                decline_only: false,
                by_agent: false,
            })
            .unwrap();
        release.send(()).unwrap();
        // The worker's own refusal, once all is read, says that the provider
        // exited.
        assert_eq!(
            answer.recv_timeout(Duration::from_secs(5)).unwrap(),
            Err(Rejection::Refused("Chat is closing".into()))
        );
        handle.close().unwrap();
        assert!(handle.is_completed());
        assert_eq!(handle.stopped_mode_settled(), settles);
    }
}

#[test]
fn idle_close_keeps_a_provider_that_has_work_scheduled() {
    let (handle, release) = pause_idle_stdio_actor();
    let at = crate::chat::now_ms().unwrap() + 60_000;
    handle.0.state.lock().unwrap().schedule = crate::chat::Schedule {
        jobs: Vec::new(),
        wakeup: Some(crate::chat::Wakeup {
            at,
            ..Default::default()
        }),
        ..Default::default()
    };
    let response = queue_idle_close(
        &handle,
        IdleClose::Capacity(DetachedWork::Spare),
        Instant::now() + OWNERSHIP_ACKNOWLEDGEMENT,
    );
    release.send(()).unwrap();
    // Closing would cancel the wakeup, which runs only in the provider's
    // process.
    assert!(matches!(
        response.recv_timeout(Duration::from_secs(5)).unwrap(),
        Err(Rejection::Refused(reason)) if reason.contains("scheduled")
    ));
    assert_eq!(
        handle.schedule_pending_until(),
        Some(at + crate::chat::schedule::LAPSE_MS)
    );
    assert!(!handle.0.stop.load(Ordering::Acquire));
    handle.close().unwrap();
}

fn queue_idle_close(
    handle: &LocalHandle,
    mode: IdleClose,
    deadline: Instant,
) -> crossbeam_channel::Receiver<Result<IdleCloseOutcome, Rejection>> {
    let (reply, response) = crossbeam_channel::bounded(1);
    handle
        .0
        .commands
        .send(CommandRequest::CloseIfIdle(IdleCloseRequest {
            generation: handle.snapshot(None).unwrap().generation,
            mode,
            carry_limit_queue: false,
            reply,
            deadline,
            acknowledgement: Arc::new(Mutex::new(())),
        }))
        .unwrap();
    response
}

fn pause_idle_stdio_actor() -> (LocalHandle, crossbeam_channel::Sender<()>) {
    struct Idle;
    impl Adapter for Idle {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                writes: vec![Value::Null],
                ..Step::default()
            })
        }

        fn command(&mut self, _: Command) -> Result<Step, String> {
            panic!("no provider input expected")
        }

        fn receive(&mut self, frame: Value) -> Result<Step, String> {
            assert_eq!(frame, Value::Null);
            Ok(Step {
                events: vec![Event::Ready(true)],
                ..Step::default()
            })
        }
    }

    let (entered, parked) = crossbeam_channel::bounded(1);
    let (release, wait) = crossbeam_channel::bounded(1);
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: BTreeMap::new(),
    };
    let mut initial = Idle.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    // Pause on the first ready frame so the test can queue a request that
    // the actor will discover without any notification on the wake socket.
    let handle = LocalHandle::start(spec, Box::new(Idle), initial, store, None, move |update| {
        if matches!(update, Update::Ready) {
            entered.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    })
    .unwrap();
    parked.recv_timeout(Duration::from_secs(5)).unwrap();
    handle.0.state.lock().unwrap().native_continuity = super::super::NativeContinuity::Durable {
        provider_version: "fixture".into(),
    };
    (handle, release)
}

#[test]
fn idle_resume_retains_cleanup_only_after_the_actor_grants_close() {
    struct Idle;
    impl Adapter for Idle {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true)],
                ..Step::default()
            })
        }

        fn command(&mut self, _: Command) -> Result<Step, String> {
            panic!("no provider input expected")
        }

        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            panic!("no provider output expected")
        }
    }

    let directory = crate::test_fixture::tempdir().unwrap();
    for grant in [false, true] {
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: None,
            messages: None,
            unset_environment: Default::default(),
            transport: TransportSpec::JsonLines,
            program: "/bin/cat".into(),
            arguments: Vec::new(),
            working_directory: directory.path().into(),
            environment: BTreeMap::new(),
        };
        let mut initial = Idle.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let handle =
            LocalHandle::start(spec, Box::new(Idle), initial, store, None, |_| {}).unwrap();
        assert_eq!(
            handle.check_update_readiness().unwrap(),
            UpdateReadiness::Idle
        );
        let generation = {
            let mut snapshot = handle.0.state.lock().unwrap();
            snapshot.native_continuity = super::super::NativeContinuity::Durable {
                provider_version: "fixture".into(),
            };
            snapshot.generation
        };
        if grant {
            assert_eq!(
                handle
                    .try_close_if_idle_for_resume(generation, DetachedWork::Spare)
                    .unwrap(),
                IdleCloseOutcome::Granted
            );
        } else {
            let stale = generation.wrapping_add(1);
            assert_eq!(
                handle
                    .close_if_idle_for_resume(stale, DetachedWork::Spare)
                    .unwrap_err(),
                IDLE_CLOSE_CHANGED
            );
            // A generation change is the retryable refusal, not an error.
            assert_eq!(
                handle
                    .try_close_if_idle_for_resume(stale, DetachedWork::Spare)
                    .unwrap(),
                IdleCloseOutcome::Changed
            );
            assert!(!handle.is_completed());
            handle.close().unwrap();
        }
        assert_eq!(
            handle.0.retain_cleanup_receipt.load(Ordering::Acquire),
            grant
        );
    }
}

/// The other account's process gets the mode this one shows, which isn't yet
/// the one the person chose last.
#[test]
fn an_account_switch_waits_for_the_permission_mode_just_chosen() {
    struct Choosing(Option<&'static str>);
    impl Adapter for Choosing {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true)],
                ..Step::default()
            })
        }

        fn command(&mut self, _: Command) -> Result<Step, String> {
            panic!("no provider input expected")
        }

        fn receive(&mut self, _: Value) -> Result<Step, String> {
            panic!("no provider output expected")
        }

        fn mode_pending(&self) -> bool {
            true
        }

        fn mode_wait(&self) -> Option<String> {
            self.0.map(str::to_owned)
        }
    }

    let directory = crate::test_fixture::tempdir().unwrap();
    for wait in [None, Some("Claude waits. Choose another mode")] {
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: None,
            messages: None,
            unset_environment: Default::default(),
            transport: TransportSpec::JsonLines,
            program: "/bin/cat".into(),
            arguments: Vec::new(),
            working_directory: directory.path().into(),
            environment: BTreeMap::new(),
        };
        let mut initial = Choosing(wait).initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let handle =
            LocalHandle::start(spec, Box::new(Choosing(wait)), initial, store, None, |_| {})
                .unwrap();
        assert_eq!(
            handle.check_update_readiness().unwrap(),
            UpdateReadiness::Idle
        );
        let generation = handle.0.state.lock().unwrap().generation;
        for answer in [
            handle.try_close_if_idle_for_resume(generation, DetachedWork::Spare),
            // What a retained chat's helper runs when the switch spares nothing.
            handle.try_close_if_idle(generation),
        ] {
            // Busy, to an automation that lets go of its chat, rather than a
            // failure, however long the wait is.
            assert_eq!(answer.unwrap(), IdleCloseOutcome::Changed);
        }
        assert_eq!(handle.mode_wait().unwrap().as_deref(), wait);
        assert!(!handle.is_completed());
        handle.close().unwrap();
    }
}

#[test]
fn idle_close_reports_unready_when_transient_work_is_in_flight() {
    struct Compacting;
    impl Adapter for Compacting {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true)],
                ..Step::default()
            })
        }

        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step::default())
        }

        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }

        fn compaction_pending(&self) -> bool {
            true
        }
    }

    let directory = crate::test_fixture::tempdir().unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let mut initial = Compacting.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle =
        LocalHandle::start(spec, Box::new(Compacting), initial, store, None, |_| {}).unwrap();
    assert_eq!(
        handle.check_update_readiness().unwrap(),
        UpdateReadiness::Unready
    );
    let generation = handle.snapshot(None).unwrap().generation;
    assert_eq!(
        handle.try_close_if_idle(generation).unwrap(),
        IdleCloseOutcome::Unready
    );
    assert_eq!(
        handle
            .try_close_if_idle_for_resume(generation, DetachedWork::Spare)
            .unwrap(),
        IdleCloseOutcome::Unready
    );
    assert_eq!(
        handle
            .close_if_idle_for_resume(generation, DetachedWork::Spare)
            .unwrap_err(),
        IDLE_CLOSE_UNREADY
    );
    assert!(!handle.is_completed());
    handle.close().unwrap();
}

/// Says back each frame it is sent, until it is asked to close.
const ECHOING_SERVER: &str = r#"
import base64, hashlib, re, socket, sys
listener = socket.socket(socket.AF_UNIX)
listener.bind(sys.argv[1])
listener.listen(1)
connection, _ = listener.accept()
stream = connection.makefile("rwb")
request = b""
while not request.endswith(b"\r\n\r\n"):
    request += stream.read(1)
key = re.search(rb"(?i)sec-websocket-key: *(\S+)", request).group(1)
accept = base64.b64encode(hashlib.sha1(key + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest())
stream.write(
    b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
    b"Sec-WebSocket-Accept: " + accept + b"\r\n\r\n"
)
stream.flush()
while head := stream.read(2):
    mask = stream.read(4)
    said = bytes(byte ^ mask[at % 4] for at, byte in enumerate(stream.read(head[1] & 127)))
    stream.write(bytes([head[0], len(said)]) + said)
    stream.flush()
    if head[0] & 15 == 8:
        break
"#;

/// As a goal has Codex do, the provider is in its next turn by the time the
/// end of the one the close interrupted is read.
#[test]
fn a_close_ends_with_the_turn_it_interrupted_though_another_began() {
    struct GoesOn {
        interrupts: Arc<std::sync::atomic::AtomicUsize>,
        ended: bool,
    }
    impl Adapter for GoesOn {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                writes: vec![json!({"asked":"start"})],
                events: vec![Event::Ready(true)],
                ..Step::default()
            })
        }

        fn command(&mut self, command: Command) -> Result<Step, String> {
            assert!(matches!(command, Command::Interrupt));
            self.interrupts.fetch_add(1, Ordering::SeqCst);
            self.ended = false;
            Ok(Step {
                writes: vec![json!({"asked":"stop"})],
                ..Step::default()
            })
        }

        fn receive(&mut self, frame: Value) -> Result<Step, String> {
            let status = |busy| Event::Status {
                busy,
                detail: "Working".into(),
            };
            self.ended = frame["asked"] == "stop";
            Ok(Step {
                events: if self.ended {
                    vec![status(false), status(true)]
                } else {
                    vec![status(true)]
                },
                ..Step::default()
            })
        }

        fn interrupted_turn_ended(&self) -> bool {
            self.ended
        }

        // As Codex says of the turn that began since. It ends with the
        // process, so the close interrupts nothing more.
        fn unstopped_turn_runs(&self) -> bool {
            self.ended
        }
    }

    let directory = crate::test_fixture::tempdir().unwrap();
    let socket = directory.path().join("server").join("control.sock");
    let lines = (TransportSpec::JsonLines, "/bin/cat", Vec::new());
    let listener = (
        TransportSpec::OwnedUnixWebSocket {
            socket: socket.clone(),
        },
        "/usr/bin/python3",
        vec![
            "-c".to_owned(),
            ECHOING_SERVER.to_owned(),
            socket.to_str().unwrap().to_owned(),
        ],
    );
    for (transport, program, arguments) in [lines, listener] {
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: None,
            messages: None,
            unset_environment: Default::default(),
            transport,
            program: program.into(),
            arguments,
            working_directory: directory.path().into(),
            environment: BTreeMap::new(),
        };
        let interrupts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut adapter = Box::new(GoesOn {
            interrupts: interrupts.clone(),
            ended: false,
        });
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
        until(&handle, |snapshot| snapshot.busy);
        handle.close().unwrap();
        assert_eq!(handle.failure(), None, "{program}");
        assert_eq!(interrupts.load(Ordering::SeqCst), 1, "{program}");
        assert!(handle.is_completed(), "{program}");
    }
}

#[test]
fn idle_close_waits_while_the_provider_is_about_to_go_on() {
    struct GoesOn(Arc<AtomicBool>);
    impl Adapter for GoesOn {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true)],
                ..Step::default()
            })
        }

        fn command(&mut self, _: Command) -> Result<Step, String> {
            panic!("no provider input expected")
        }

        fn receive(&mut self, _: Value) -> Result<Step, String> {
            panic!("no provider output expected")
        }

        fn next_turn_due(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }

    let directory = crate::test_fixture::tempdir().unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let due = Arc::new(AtomicBool::new(true));
    let mut adapter = Box::new(GoesOn(due.clone()));
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    assert_eq!(
        handle.check_update_readiness().unwrap(),
        UpdateReadiness::Idle
    );
    let generation = {
        let mut snapshot = handle.0.state.lock().unwrap();
        snapshot.native_continuity = super::super::NativeContinuity::Durable {
            provider_version: "fixture".into(),
        };
        snapshot.generation
    };
    let close = || {
        handle
            .try_close_if_idle_for_resume(generation, DetachedWork::Spare)
            .unwrap()
    };
    assert_eq!(close(), IdleCloseOutcome::Unready);
    assert!(!handle.is_completed());
    due.store(false, Ordering::SeqCst);
    assert_eq!(close(), IdleCloseOutcome::Granted);
}

#[test]
fn update_readiness_waits_for_codex_queue_list_reply() {
    use tungstenite::Message;

    let directory = crate::test_fixture::tempdir().unwrap();
    let socket_path = directory.path().join("codex.sock");
    let listener = crate::descriptor::bind(&socket_path).unwrap();
    let launch = super::super::Launch {
        provider: crate::agent::Provider::Codex,
        session_id: None,
        recipe: crate::model::LaunchRecipe {
            program: "/nonexistent/codex".into(),
            arguments: vec!["--sock".into(), socket_path.to_string_lossy().into_owned()],
            working_directory: directory.path().into(),
            environment: BTreeMap::from([(
                "CODEX_HOME".into(),
                directory.path().to_str().unwrap().into(),
            )]),
            unset_environment: Default::default(),
        },
        draft_model: None,
    };
    let (spec, mut adapter) = super::super::protocol::codex::create(&launch).unwrap();
    let codex_home = directory.path().to_str().unwrap().to_owned();
    let (asked_tx, asked_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded(1);
    let server = thread::spawn(move || {
        let (stream, _) = crate::descriptor::accept(&listener).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut socket = tungstenite::accept(stream).unwrap();
        while let Ok(message) = socket.read() {
            if message.is_close() {
                break;
            }
            let Message::Text(text) = message else {
                continue;
            };
            let frame: Value = serde_json::from_str(&text).unwrap();
            let Some(id) = frame.get("id") else {
                continue;
            };
            let result = match frame["method"].as_str().unwrap() {
                "initialize" => json!({
                    "userAgent": "codex-readiness-fixture/0.159.3",
                    "codexHome": codex_home,
                }),
                "thread/start" => json!({
                    "thread": {
                        "id": "thread-readiness",
                        "canAcceptDirectInput": true,
                        "status": { "type": "idle" },
                    },
                    "model": "fixture-model",
                    "initialTurnsPage": { "data": [], "nextCursor": null },
                }),
                "thread/queue/list" => {
                    asked_tx.send(()).unwrap();
                    if release_rx.recv_timeout(Duration::from_secs(10)).is_err() {
                        break;
                    }
                    json!({ "data": [], "nextCursor": null })
                }
                "config/read" => json!({ "config": {} }),
                "model/list"
                | "skills/list"
                | "thread/list"
                | "thread/turns/list"
                | "thread/backgroundTerminals/list" => {
                    json!({ "data": [], "nextCursor": null })
                }
                method => panic!("unexpected Codex request {method}"),
            };
            if socket
                .send(Message::Text(
                    json!({ "id": id, "result": result }).to_string().into(),
                ))
                .is_err()
            {
                break;
            }
        }
    });

    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    asked_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(handle.snapshot(None).unwrap().ready);
    assert_eq!(
        handle.check_update_readiness().unwrap(),
        UpdateReadiness::Unready
    );
    let generation = handle.snapshot(None).unwrap().generation;
    assert_eq!(
        handle.try_close_if_idle(generation).unwrap(),
        IdleCloseOutcome::Unready
    );

    release_tx.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while handle.check_update_readiness().unwrap() != UpdateReadiness::Idle {
        assert!(
            Instant::now() < deadline,
            "chat never became idle after thread/queue/list reply"
        );
        thread::sleep(Duration::from_millis(10));
    }
    handle.close().unwrap();
    assert!(!handle.0.may_begin.load(Ordering::Acquire));
    server.join().unwrap();
}

/// Answering a WebSocket prompt must wait for the serialized frame to flush to
/// the socket before recording a review note or acknowledging the caller: a
/// peer that stalls and disconnects before flush yields `Unacknowledged` with
/// no note, while one that resumes reading acknowledges and records the note.
#[test]
fn websocket_reviewed_answer_waits_for_flush_and_omits_note_on_disconnect() {
    use std::os::unix::fs::MetadataExt;
    use tungstenite::Message;

    struct StagedAnswer {
        inner: Box<dyn Adapter>,
        asked: super::super::Request,
        padding: usize,
        command_staged: crossbeam_channel::Sender<()>,
    }
    impl Adapter for StagedAnswer {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            let Command::Answer {
                request_id, action, ..
            } = command
            else {
                return Err("fixture only answers pending requests".into());
            };
            let _ = self.command_staged.send(());
            Ok(Step {
                writes: vec![json!({
                    "id": request_id,
                    "result": {
                        "decision": action,
                        "padding": "x".repeat(self.padding),
                    },
                })],
                events: vec![
                    Event::RequestResolved { id: request_id },
                    Event::Waiting(false),
                ],
                ..Step::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::Ready(true),
                    Event::Request(self.asked.clone()),
                    Event::Waiting(true),
                ],
                ..Step::default()
            })
        }
        fn answer_declines(&self, request_id: &str, action: &str) -> bool {
            self.inner.answer_declines(request_id, action)
        }
        fn answer_lasts(&self, request_id: &str, action: &str) -> Option<bool> {
            self.inner.answer_lasts(request_id, action)
        }
        fn only_a_person_answers(&self, request: &super::super::Request) -> Option<bool> {
            self.inner.only_a_person_answers(request)
        }
        fn plain_answer(
            &self,
            request: &super::super::Request,
            action: &str,
        ) -> Option<crate::chat::PlainAnswer> {
            self.inner.plain_answer(request, action)
        }
        fn approval_line(
            &self,
            request: &super::super::Request,
        ) -> Option<crate::chat::ApprovalLine> {
            self.inner.approval_line(request)
        }
    }

    let (probe, _) = UnixStream::pair().unwrap();
    let mut sndbuf: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    assert_eq!(
        unsafe {
            libc::getsockopt(
                probe.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&raw mut sndbuf).cast(),
                &raw mut len,
            )
        },
        0
    );
    drop(probe);
    let padding = usize::try_from(sndbuf)
        .unwrap_or(0)
        .saturating_mul(4)
        .clamp(1024 * 1024, 8 * 1024 * 1024);

    let notes = |snapshot: &Snapshot| {
        snapshot
            .items
            .iter()
            .filter(|item| {
                item.id
                    .starts_with(crate::automations::prompts::NOTE_ID_PREFIX)
            })
            .count()
    };

    for flush_peer in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("codex.sock");
        let listener = crate::descriptor::bind(&path).unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let (release_server, server_released) = crossbeam_channel::bounded(1);
        let (received_answer, answer_received) = crossbeam_channel::bounded(1);
        let server = thread::spawn(move || {
            let (stream, _) = crate::descriptor::accept(&listener).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            socket.send(Message::Text("{}".into())).unwrap();
            // Stall reading until the test has confirmed the answer is pending flush.
            server_released
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            if !flush_peer {
                drop(socket);
                return;
            }
            let Message::Text(text) = socket.read().unwrap() else {
                panic!("expected text frame carrying the answer");
            };
            let frame: Value = serde_json::from_str(&text).unwrap();
            received_answer
                .send(frame["result"]["decision"].as_str().unwrap().to_owned())
                .unwrap();
            while socket.read().is_ok() {}
        });

        let (codex, asked) = codex_asked(
            directory.path(),
            "item/commandExecution/requestApproval",
            json!({"command": "make", "availableDecisions": ["accept", "decline"]}),
        );
        let (staged_tx, staged_rx) = crossbeam_channel::bounded(1);
        let mut adapter = StagedAnswer {
            inner: codex,
            asked,
            padding,
            command_staged: staged_tx,
        };
        let mut spec = json_lines_spec(Vec::new(), "/nonexistent/codex-websocket-fixture");
        spec.transport = TransportSpec::UnixWebSocket {
            socket: path,
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let handle =
            LocalHandle::start(spec, Box::new(adapter), initial, store, None, |_| {}).unwrap();
        let snapshot = until(&handle, |snapshot| {
            snapshot.ready && snapshot.waiting && !snapshot.requests.is_empty()
        });
        let request = snapshot.requests[0].clone();
        assert_eq!(notes(&snapshot), 0);

        let review = reviewed_answer(&request, Some("decision-1"), true);
        let caller = thread::spawn({
            let handle = handle.clone();
            move || handle.answer_reviewed(review)
        });
        staged_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        until(&handle, |snapshot| snapshot.requests.is_empty());
        // Give the actor loop time to hit `WouldBlock` in `socket.write`/`flush`.
        thread::sleep(Duration::from_millis(50));
        assert!(
            !caller.is_finished(),
            "flush_peer={flush_peer}: answer must not acknowledge before WebSocket flush"
        );
        assert_eq!(
            notes(&handle.snapshot(None).unwrap()),
            0,
            "flush_peer={flush_peer}: review note must not be recorded before flush"
        );

        let released_at = Instant::now();
        release_server.send(()).unwrap();
        let outcome = caller.join().unwrap();
        if flush_peer {
            assert_eq!(outcome, Ok(()));
            assert_eq!(
                answer_received
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap(),
                "decision-1"
            );
            assert_eq!(
                notes(&handle.snapshot(None).unwrap()),
                1,
                "review note must be recorded before acknowledging a flushed answer"
            );
            handle.close().unwrap();
        } else {
            assert!(
                matches!(outcome, Err(Rejection::Unacknowledged(_))),
                "disconnect before flush must return Unacknowledged, got {outcome:?}"
            );
            assert!(
                released_at.elapsed() < Duration::from_secs(5),
                "disconnect before flush must fail fast instead of timing out"
            );
            let exited = until(&handle, |snapshot| snapshot.exited);
            assert_eq!(
                notes(&exited),
                0,
                "failed flush must leave no review note in the transcript"
            );
            handle.close().unwrap();
        }
        server.join().unwrap();
    }
}

/// When a stdio provider has closed stdin while keeping stdout open, commands
/// that stage stdin writes must fail fast with `Unacknowledged` instead of
/// acknowledging before write or blocking while stdout drains, and reviewed
/// answers must leave no review note in the transcript.
#[test]
fn stdio_answer_and_interrupt_fail_fast_without_false_ack_on_broken_pipe() {
    struct PipeAnswer {
        inner: Box<dyn Adapter>,
        asked: super::super::Request,
    }
    impl Adapter for PipeAnswer {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            match command {
                Command::Answer {
                    request_id, action, ..
                } => Ok(Step {
                    writes: vec![json!({"id": request_id, "decision": action})],
                    events: vec![
                        Event::RequestResolved { id: request_id },
                        Event::Waiting(false),
                    ],
                    ..Step::default()
                }),
                Command::Interrupt => Ok(Step {
                    writes: vec![json!({"interrupt": true})],
                    ..Step::default()
                }),
                _ => Err("fixture only accepts Answer and Interrupt".into()),
            }
        }
        fn receive(&mut self, frame: Value) -> Result<Step, String> {
            if frame["ready"] == true {
                return Ok(Step {
                    events: vec![
                        Event::Ready(true),
                        Event::Request(self.asked.clone()),
                        Event::Waiting(true),
                    ],
                    ..Step::default()
                });
            }
            Ok(Step::default())
        }
        fn answer_declines(&self, request_id: &str, action: &str) -> bool {
            self.inner.answer_declines(request_id, action)
        }
        fn answer_lasts(&self, request_id: &str, action: &str) -> Option<bool> {
            self.inner.answer_lasts(request_id, action)
        }
        fn only_a_person_answers(&self, request: &super::super::Request) -> Option<bool> {
            self.inner.only_a_person_answers(request)
        }
        fn plain_answer(
            &self,
            request: &super::super::Request,
            action: &str,
        ) -> Option<crate::chat::PlainAnswer> {
            self.inner.plain_answer(request, action)
        }
        fn approval_line(
            &self,
            request: &super::super::Request,
        ) -> Option<crate::chat::ApprovalLine> {
            self.inner.approval_line(request)
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let release = directory.path().join("release");
    let (codex, asked) = codex_asked(
        directory.path(),
        "item/commandExecution/requestApproval",
        json!({"command": "make", "availableDecisions": ["accept", "decline"]}),
    );
    let mut adapter = PipeAnswer {
        inner: codex,
        asked,
    };
    let spec = ProcessSpec {
        working_directory: directory.path().into(),
        ..json_lines_spec(
            vec![
                "-c".into(),
                format!(
                    "exec 0<&-; printf '%s\\n' '{{\"ready\":true}}'; \
                     until [ -e '{}' ]; do sleep 0.01; done",
                    release.display()
                ),
            ],
            "/bin/sh",
        )
    };
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(adapter), initial, store, None, |_| {}).unwrap();
    let snapshot = until(&handle, |snapshot| {
        snapshot.ready && snapshot.waiting && !snapshot.requests.is_empty()
    });
    let request = snapshot.requests[0].clone();
    let notes = |snapshot: &Snapshot| {
        snapshot
            .items
            .iter()
            .filter(|item| {
                item.id
                    .starts_with(crate::automations::prompts::NOTE_ID_PREFIX)
            })
            .count()
    };

    let started = Instant::now();
    let answered = handle.answer_reviewed(reviewed_answer(&request, Some("decision-1"), true));
    assert!(
        matches!(answered, Err(Rejection::Unacknowledged(_))),
        "broken pipe must not acknowledge Answer, got {answered:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "broken pipe must fail Answer fast while stdout stays open"
    );
    assert_eq!(
        notes(&handle.snapshot(None).unwrap()),
        0,
        "broken pipe must leave no review note in the transcript"
    );

    let started = Instant::now();
    let interrupted = handle.try_command(Command::Interrupt);
    assert!(
        matches!(interrupted, Err(Rejection::Unacknowledged(_))),
        "already-broken pipe must not acknowledge Interrupt, got {interrupted:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "already-broken pipe must fail Interrupt fast while stdout stays open"
    );

    std::fs::write(&release, b"").unwrap();
    let exited = until(&handle, |snapshot| snapshot.exited);
    assert_eq!(notes(&exited), 0);
    assert!(
        exited
            .error
            .as_deref()
            .is_some_and(|error| error.contains("Provider stdin")),
        "{exited:?}"
    );
    handle.close().unwrap();
}

/// When a deferred courier steer fails before flushing on a broken pipe while
/// the provider will drop an unstarted steer at clean exit, `begin_courier_prompt`
/// must not mark it admitted or prematurely turn it into `Unacknowledged`: it
/// stays pending for the actor's clean-exit `Refused` settlement.
#[test]
fn deferred_courier_steer_broken_pipe_keeps_clean_exit_refusal_without_admitting() {
    struct DeferredSteer {
        steer_pending: bool,
    }
    impl Adapter for DeferredSteer {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Err("fixture only accepts deferred courier steers".into())
        }
        fn courier_steers(&self) -> bool {
            !self.steer_pending
        }
        fn courier_steer(&mut self, command: Command) -> Result<Step, String> {
            let Command::Prompt { text, .. } = command else {
                return Err("fixture only accepts courier steer prompts".into());
            };
            self.steer_pending = true;
            Ok(Step {
                writes: vec![json!({"steer": text})],
                ..Step::default()
            })
        }
        fn courier_steer_pending(&self) -> bool {
            self.steer_pending
        }
        fn courier_steer_unrun_at_close(&self) -> bool {
            self.steer_pending
        }
        fn receive(&mut self, frame: Value) -> Result<Step, String> {
            if frame["ready"] == true {
                return Ok(Step {
                    events: vec![
                        Event::Ready(true),
                        Event::Capabilities(super::super::Capabilities {
                            steer: true,
                            ..Default::default()
                        }),
                        Event::Status {
                            busy: true,
                            detail: "Fixture turn running".into(),
                        },
                    ],
                    ..Step::default()
                });
            }
            Ok(Step::default())
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let release = directory.path().join("release");
    let mut adapter = DeferredSteer {
        steer_pending: false,
    };
    let spec = ProcessSpec {
        working_directory: directory.path().into(),
        ..json_lines_spec(
            vec![
                "-c".into(),
                format!(
                    "exec 0<&-; printf '%s\\n' '{{\"ready\":true}}'; \
                     until [ -e '{}' ]; do sleep 0.01; done",
                    release.display()
                ),
            ],
            "/bin/sh",
        )
    };
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, Box::new(adapter), initial, store, None, |_| {}).unwrap();
    until(&handle, |snapshot| {
        snapshot.ready && snapshot.busy && snapshot.capabilities.steer
    });

    let started = Instant::now();
    let answer = handle
        .begin_courier_prompt(
            "into the turn".into(),
            CourierEntry::Steer,
            Duration::from_secs(5),
        )
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "broken pipe must wake begin_courier_prompt before its wait expires"
    );
    assert!(
        !answer.admitted(),
        "unflushed deferred steer must not be admitted"
    );
    assert_eq!(
        answer.within(Duration::ZERO),
        None,
        "broken pipe must not prematurely settle a deferred steer as Unacknowledged"
    );

    std::fs::write(&release, b"").unwrap();
    let outcome = answer
        .within(Duration::from_secs(5))
        .expect("clean provider exit must settle the deferred courier steer");
    assert!(
        matches!(&outcome, Err(Rejection::Refused(error)) if error.contains("before it started")),
        "clean exit with unrun deferred steer must refuse, got {outcome:?}"
    );
    until(&handle, |snapshot| snapshot.exited);
    handle.close().unwrap();
}

#[test]
fn staged_flush_target_prefers_last_non_expendable_write() {
    let write = |tag: &[u8], expendable| QueuedWrite {
        bytes: tag.to_vec(),
        expendable,
        queued_turn: None,
        on_flush: Vec::new(),
    };
    let mut pending = VecDeque::from([write(b"prior", false)]);
    assert!(Actor::staged_flush_target(&mut pending, 1).is_none());

    pending.push_back(write(b"only-expendable", true));
    let target = Actor::staged_flush_target(&mut pending, 1).unwrap();
    assert_eq!(target.bytes, b"only-expendable");

    let pending_before = pending.len();
    pending.push_back(write(b"first", false));
    pending.push_back(write(b"second", false));
    pending.push_back(write(b"metadata", true));
    let target = Actor::staged_flush_target(&mut pending, pending_before).unwrap();
    assert_eq!(target.bytes, b"second");
}

#[test]
fn provider_confirmed_stopped_tracks_confirmed_exit_and_excludes_history() {
    let directory = tempfile::tempdir().unwrap();

    let history_spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::History,
        program: "unused-history-reader".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step::default();
    let store = preflight(&history_spec, &mut initial).unwrap();
    let history =
        Handle::start(history_spec, Box::new(Echo), initial, store, None, |_| {}).unwrap();
    assert!(!history.provider_confirmed_stopped());
    history.close().unwrap();
    assert!(
        !history.provider_confirmed_stopped(),
        "read-only history attachments must never report a confirmed provider stop"
    );

    let direct_spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step::default();
    let store = preflight(&direct_spec, &mut initial).unwrap();
    let direct = Handle::start(direct_spec, Box::new(Echo), initial, store, None, |_| {}).unwrap();
    assert!(!direct.provider_confirmed_stopped());
    direct.close().unwrap();
    assert!(direct.is_completed());
    assert!(direct.provider_confirmed_stopped());
}

#[test]
fn oversized_items_do_not_mark_the_chat_failed_or_needing_attention() {
    use crate::{
        agent::Provider,
        agent_execution::{
            Lineage,
            directory::{Entry, Member, Relation, Surface},
            topology::{SessionFilter, member_needs_attention},
        },
        chat::{CommandAction, DeliveryKind},
        model::TerminalId,
        notifications::Kind,
    };

    struct OversizedToolScript;
    impl Adapter for OversizedToolScript {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Err("fixture commands must not reach the decoder".into())
        }
        fn receive(&mut self, frame: serde_json::Value) -> Result<Step, String> {
            let uncacheable_id = "u".repeat(70 * 1024);
            let events = match frame.as_u64() {
                Some(1) => vec![
                    Event::Status {
                        busy: true,
                        detail: "Running command".into(),
                    },
                    Event::Item(Item {
                        id: "toolu_01very_long".into(),
                        role: Role::Assistant,
                        content: ItemContent::Command {
                            label: "Run script".into(),
                            command: format!("echo {}", "a".repeat(80 * 1024)),
                            working_directory: "/repo".into(),
                            action: CommandAction::Run,
                            status: ToolStatus::Succeeded,
                            exit_code: Some(0),
                            duration_ms: Some(12),
                            output: "done\n".into(),
                        },
                        started_at: None,
                        at: None,
                    }),
                    Event::Item(Item {
                        id: uncacheable_id.clone(),
                        role: Role::Assistant,
                        content: ItemContent::Tool {
                            name: "Bash".into(),
                            input: "{}".into(),
                            output: "start".into(),
                            status: ToolStatus::Running,
                        },
                        started_at: None,
                        at: None,
                    }),
                    Event::OutputDelta {
                        id: uncacheable_id.clone(),
                        offset: 5,
                        delta: " more".into(),
                    },
                    Event::ToolInputDelta {
                        id: uncacheable_id,
                        offset: 0,
                        delta: "{}".into(),
                    },
                ],
                Some(2) => vec![
                    Event::Item(Item {
                        id: "reply".into(),
                        role: Role::Assistant,
                        content: ItemContent::Text {
                            text: "All checks passed.".into(),
                            thinking: false,
                            phase: Phase::Final,
                        },
                        started_at: None,
                        at: None,
                    }),
                    Event::Status {
                        busy: false,
                        detail: "Done".into(),
                    },
                    Event::TurnFinished {
                        key: Some("turn-1".into()),
                        outcome: Kind::Succeeded,
                    },
                ],
                other => return Err(format!("unexpected fixture frame {other:?}")),
            };
            Ok(Step {
                events,
                ..Step::default()
            })
        }
    }

    let (receipts, snapshot) = notification_frames_with_snapshot_for_test(
        Box::new(OversizedToolScript),
        vec![serde_json::json!(1), serde_json::json!(2)],
        false,
    );
    assert_eq!(snapshot.error, None, "oversized items must not fail a chat");
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].1.preview, "All checks passed.");
    assert_eq!(snapshot.items.len(), 3);
    assert_eq!(snapshot.items[0].id, "toolu_01very_long");
    assert!(matches!(
        &snapshot.items[0].content,
        ItemContent::Command { command, output, .. }
            if command.ends_with("… (shortened)") && output == "done\n"
    ));
    assert_eq!(snapshot.items[1].role, Role::System);
    assert!(matches!(
        &snapshot.items[1].content,
        ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            from,
            sender,
            summary,
            body,
        } if from.is_empty()
            && sender.is_empty()
            && summary == "A tool call here was too large to show"
            && body.is_empty()
    ));
    assert_eq!(snapshot.items[2].id, "reply");

    let id = TerminalId::new();
    let mut member = Member {
        session: Entry {
            id,
            surface: Surface::Chat,
            provider: Some(Provider::Claude),
            title: Some("Oversized tool call".into()),
            channel: None,
            view_scope: None,
            channel_repository: None,
            lineage_channel: None,
            state: ActivityState::Working,
            directory: None,
            worktree: None,
            project: None,
            project_name: None,
            delegation: None,
            relation: Relation::Peer,
            lineage: Lineage(id),
        },
        exited: snapshot.exited,
        failure: snapshot.error.clone(),
        active_at: None,
        limit: None,
        account: None,
        cache: None,
        context: None,
        request: None,
        background: None,
        standing: None,
    };
    let attention = SessionFilter {
        provider: None,
        attention: true,
    };
    assert!(!member_needs_attention(&member));
    assert!(!attention.matches(&member));

    // Contrast: an actual chat error still places the session under --attention.
    member.failure = Some("Provider request failed".into());
    assert!(member_needs_attention(&member));
    assert!(attention.matches(&member));
}
