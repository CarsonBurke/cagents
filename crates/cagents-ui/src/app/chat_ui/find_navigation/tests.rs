use super::*;

/// Find matches a call's input as its detail reads, not as the JSON the
/// provider sent: the command's quotes match, their escapes don't.
#[test]
fn a_tool_input_is_found_as_its_detail_reads() {
    let tool = chat::Item {
        id: "tool".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Tool {
            name: "cagents".into(),
            input: r#"{"command":"reply 67218a1b \"lead: noted\""}"#.into(),
            output: String::new(),
            status: chat::ToolStatus::Failed,
        },
        at: None,
        started_at: None,
    };
    let found = |query: &str| {
        let query = find::Query::phrase(query, &|| true).unwrap();
        let seen =
            chat::find::look_in_item(&tool, std::path::Path::new("/"), None, &query, &|| true);
        seen.unwrap() == query.everything()
    };
    assert!(found(r#"67218a1b "lead"#));
    assert!(!found(r#"\"lead"#));
    assert!(!found(r#"{"command""#));
    assert!(found("cagents"));
}
fn runtime(body: &str) -> (Cagents, Target, Arc<ClientHandle>) {
    let account = Account::system(Provider::Claude);
    let session = fresh_chat_session(
        Provider::Claude,
        TerminalId::new(),
        "/project".into(),
        &account,
        false,
    )
    .unwrap();
    let item = Arc::new(chat::Item {
        id: "source".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: body.into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        at: None,
        started_at: None,
    });
    let handle = Arc::new(ClientHandle::fixture(
        session.clone(),
        Snapshot {
            ready: true,
            items: vec![item],
            ..Snapshot::default()
        },
    ));
    let target = Target {
        card: CardId::new(),
        generation: 1,
    };
    let mut runtime = Runtime::new(
        target,
        session,
        Connection::Live(handle.clone()),
        true,
        crate::settings::SyntaxTheme::default(),
    );
    preparation::drain_fixture(&mut runtime);
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    (app, target, handle)
}
/// A chat opened at something said in it goes there, with the matches put
/// away as after Enter.
#[test]
fn finding_the_first_match_goes_to_it_and_lists_nothing() {
    let (mut app, target, _handle) = runtime("before the needle and after");
    let task = app.find_first(target, "needle".into());
    drop(finish_raw_find_for_test(&mut app, target, task));
    let runtime = app.chat_runtime(target).unwrap();
    assert_eq!(runtime.find.as_deref(), Some("needle"));
    assert!(lands_on_for_test(runtime, "source"));
    assert!(runtime.find_navigation.list == List::Taken);
}
fn finish_highlight(app: &mut Cagents, target: Target, id: u64) {
    use iced::futures::StreamExt;
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // The real process-wide slot can belong to another mounted reader.
    // Subscribe before attempting admission so release-before-wait is not
    // lost; only an actual availability edge permits a deferred retry.
    let mut capacity = available().subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let effects = loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the real Find executor did not become available within five seconds"
        );
        capacity.borrow_and_update();
        let task = app.find_highlight(target, id);
        if let Some(stream) = iced::runtime::task::into_stream(task) {
            break executor.block_on(stream.collect::<Vec<_>>());
        }
        executor.block_on(async {
            tokio::time::timeout_at(deadline, capacity.changed())
                .await
                .expect("actual Find availability must arrive within five seconds")
                .expect("the process-owned availability sender remains live");
        });
    };
    let mut accepted = false;
    for effect in effects {
        if let iced::runtime::Action::Output(cosmic::Action::App(Message::ChatUi(
            Action::FindHighlighted(found, key, attempt, result),
        ))) = effect
        {
            assert_eq!((found, key), (target, id));
            drop(app.find_highlighted(found, key, attempt, result));
            accepted = true;
        }
    }
    assert!(
        accepted,
        "actual admitted Find worker returned its typed result"
    );
}
#[test]
fn typed_failure_find_uses_its_real_anchor_and_keeps_child_context_guard() {
    let (mut app, target, handle) = runtime("unrelated original text");
    let mut error = chat::Item {
        id: "diagnostic-same-id".into(),
        role: chat::Role::System,
        started_at: None,
        at: None,
        content: ItemContent::Text {
            text: "You've hit your limit · resets 1:30pm\nPARENT_TYPED_NEEDLE".into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
    };
    assert!(chat::failure::mark_provider_error(
        Provider::Claude,
        &mut error
    ));
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.items = vec![Arc::new(error.clone())];
    handle.publish_snapshot_for_test(snapshot);
    app.chat_runtime_mut(target).unwrap().refresh();
    drop(find_for_test(
        &mut app,
        target,
        "PARENT_TYPED_NEEDLE".into(),
    ));
    let live = app.chat_runtime_mut(target).unwrap();
    let group = live.find_matches[0].clone();
    let incident = live.failure_ui.incidents[0].key.clone();
    assert_eq!(
        live.find_plan_anchor(&group, "diagnostic-same-id")[0],
        live.find_anchor(&format!("failure:{incident}"))
    );
    assert!(live.failure_ui.expanded.contains(&incident));
    assert!(
        live.failure_preview(&incident)
            .unwrap()
            .0
            .contains("PARENT_TYPED_NEEDLE")
    );
    let (parent_catalog, _) = live.selection_document();
    assert!(
        parent_catalog
            .text(failure::diagnostic_preview_identity(&incident))
            .unwrap()
            .contains("PARENT_TYPED_NEEDLE")
    );
    let old_intent = live.find_navigation.guard();
    let mut child_error = error;
    let ItemContent::Delivery { body, .. } = &mut child_error.content else {
        panic!("actual provider marker retains its typed delivery carrier");
    };
    *body = "You've hit your limit · resets 2:30pm\nCHILD_TYPED_NEEDLE".into();
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.subagents = vec![chat::Subagent {
        id: "typed-child".into(),
        kind: "reviewer".into(),
        description: "Scoped child".into(),
        status: chat::ToolStatus::Failed,
        model: None,
        waiting: false,
        detail: String::new(),
        background: true,
        items: vec![Arc::new(child_error)],
    }];
    handle.publish_snapshot_for_test(snapshot);
    app.chat_runtime_mut(target).unwrap().refresh();
    drop(app.handle_chat_ui(Action::SelectSubagent(target, Some("typed-child".into()))));
    assert!(
        !old_intent.current(),
        "old parent navigation cannot apply inside the child"
    );
    drop(find_for_test(&mut app, target, "CHILD_TYPED_NEEDLE".into()));
    let live = app.chat_runtime_mut(target).unwrap();
    let group = live.find_matches[0].clone();
    assert_eq!(
        live.find_plan_anchor(&group, "diagnostic-same-id")[0],
        live.find_anchor("diagnostic-same-id")
    );
    let (incident, _) = live
        .failure_ui
        .child_item("typed-child", "diagnostic-same-id")
        .unwrap();
    assert!(live.failure_ui.expanded.contains(&incident.key));
    assert!(
        live.failure_preview(&incident.key)
            .unwrap()
            .0
            .contains("CHILD_TYPED_NEEDLE")
    );
    let (child_catalog, _) = live.selection_document();
    let child_preview = child_catalog
        .text(failure::diagnostic_preview_identity(&incident.key))
        .unwrap();
    assert!(child_preview.contains("CHILD_TYPED_NEEDLE"));
    assert!(!child_preview.contains("PARENT_TYPED_NEEDLE"));
    assert!(!Arc::ptr_eq(&parent_catalog, &child_catalog));
}

#[test]
fn catalog_attempt_survives_queued_ready_and_rejects_old_none_and_duplicate_some_after_rewrite() {
    preparation::retirement_barrier();
    let (mut app, target, handle) = runtime("original needle body");
    drop(find_for_test(&mut app, target, "needle".into()));
    let intent = app
        .chat_runtime_mut(target)
        .unwrap()
        .find_navigation
        .guard();
    let task = app.resume_find_navigation(target, intent.clone(), false);
    let reply = finish_indexing_for_test(&mut app, task);
    let duplicate = reply.clone();
    let Action::FindIndexed(_, _, old_document, old_attempt, _) = &reply else {
        panic!("actual Catalog reply")
    };
    let (old_document, old_attempt) = (*old_document, old_attempt.clone());
    assert_eq!(
        old_document,
        app.chat_runtime_mut(target)
            .unwrap()
            .find_navigation
            .document_epoch(),
        "cold Catalog captures its epoch after lazy document binding"
    );
    assert!(!old_attempt.load(Ordering::Acquire));
    assert!(
        admit().is_none(),
        "queued Catalog Ready retains the SAME slot before UI consumption"
    );
    drop(app.resume_find_navigation(target, intent.clone(), false));
    assert!(
        Arc::ptr_eq(
            app.chat_runtime_mut(target)
                .unwrap()
                .find_navigation
                .pending
                .as_ref()
                .unwrap()
                .worker_alive
                .as_ref()
                .unwrap(),
            &old_attempt
        ),
        "a queued Ready keeps its exact token after worker_alive becomes false"
    );
    drop(app.handle_chat_ui(reply));
    assert!(
        app.chat_runtime_mut(target)
            .unwrap()
            .find_navigation
            .pending
            .as_ref()
            .unwrap()
            .hit
            .is_some()
    );
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    let old = snapshot.items[0].clone();
    snapshot.items[0] = Arc::new(chat::Item {
        content: ItemContent::Text {
            text: "rewritten current needle body".into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        ..(*old).clone()
    });
    handle.publish_snapshot_for_test(snapshot);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.refresh();
    preparation::drain_fixture(runtime);
    let task = app.resume_find_navigation(target, intent.clone(), false);
    let newer = finish_indexing_for_test(&mut app, task);
    let pending = app
        .chat_runtime_mut(target)
        .unwrap()
        .find_navigation
        .pending
        .as_ref()
        .unwrap();
    assert_eq!(
        pending.intent.epoch, intent.epoch,
        "real source rewrite preserves the same navigation intent"
    );
    let current = pending.worker_alive.as_ref().unwrap().clone();
    let passes = pending.passes;
    assert!(!Arc::ptr_eq(&current, &old_attempt));
    assert!(
        !current.load(Ordering::Acquire),
        "the ready result is queued for delivery"
    );
    // Body-free exceptional completion injection is a consumer control;
    // the runtime is not claimed to have generated a JoinError here.
    drop(app.handle_chat_ui(Action::FindIndexed(
        target,
        intent.clone(),
        old_document,
        old_attempt,
        None,
    )));
    drop(app.handle_chat_ui(duplicate));
    let pending = app
        .chat_runtime_mut(target)
        .unwrap()
        .find_navigation
        .pending
        .as_ref()
        .unwrap();
    assert!(
        pending.in_flight && Arc::ptr_eq(pending.worker_alive.as_ref().unwrap(), &current),
        "old Catalog None and duplicate consumed Some cannot clear a newer same-intent attempt"
    );
    assert_eq!(pending.passes, passes);
    drop(app.handle_chat_ui(newer));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(
        runtime
            .find_navigation
            .pending
            .as_ref()
            .unwrap()
            .hit
            .as_ref()
            .unwrap()
            .byte,
        "rewritten current ".len()
    );
    assert!(runtime.find_error().is_none());
    drop(app);
    preparation::retirement_barrier();
}
#[test]
fn highlight_attempt_rejects_old_none_and_duplicate_some_before_clearing_current_request() {
    preparation::retirement_barrier();
    let (mut app, target, _) = runtime("needle");
    drop(app.handle_chat_ui(Action::Find(target, "needle".into())));
    let cache = flow_layout::Cache::default();
    let entry = cache.entry(
        991,
        vec![iced::widget::text::Span::new("needle ".repeat(80))].into(),
    );
    entry.borrow_mut().bind_target(target);
    entry
        .borrow_mut()
        .configure(600.0, iced::Pixels(14.0), iced::Font::default());
    entry.borrow_mut().set_find_visible(true);
    assert!(cache.complete_fixture());
    let id = entry.borrow_mut().find_request_id(target).unwrap();
    let task = app.find_highlight(target, id);
    let reply = finish_indexing_for_test(&mut app, task);
    let duplicate = reply.clone();
    let Action::FindHighlighted(_, _, old_attempt, _) = &reply else {
        panic!("actual Highlight reply")
    };
    let old_attempt = old_attempt.clone();
    assert!(
        admit().is_none(),
        "queued Highlight Ready retains the SAME slot"
    );
    drop(app.handle_chat_ui(reply));
    assert_eq!(entry.borrow_mut().find_highlights(target).len(), 80);
    drop(app.handle_chat_ui(Action::Find(target, "NEEDLE".into())));
    let newer = app.find_highlight(target, id);
    let current = entry.borrow().find_attempt_for_test().unwrap();
    assert!(!Arc::ptr_eq(&current, &old_attempt));
    assert!(current.load(Ordering::Acquire));
    drop(app.handle_chat_ui(Action::FindHighlighted(target, id, old_attempt, None)));
    drop(app.handle_chat_ui(duplicate));
    assert!(
        entry.borrow().matches_find_request(&current),
        "old Highlight None and duplicate consumed Some cannot clear a newer request"
    );
    assert!(!entry.borrow_mut().needs_find_highlights(target));
    assert!(app.chat_runtime_mut(target).unwrap().find_error().is_none());
    let reply = finish_indexing_for_test(&mut app, newer);
    drop(app.handle_chat_ui(reply));
    assert_eq!(entry.borrow_mut().find_highlights(target).len(), 80);
    assert!(entry.borrow_mut().find_request_id(target).is_none());
    drop(app);
    drop(entry);
    drop(cache);
    preparation::retirement_barrier();
}
#[test]
fn current_highlight_failure_suppresses_redraw_demand_until_explicit_retry() {
    preparation::retirement_barrier();
    let (mut app, target, _) = runtime("needle");
    drop(app.handle_chat_ui(Action::Find(target, "needle".into())));
    let cache = flow_layout::Cache::default();
    let entry = cache.entry(
        992,
        vec![iced::widget::text::Span::new("needle ".repeat(80))].into(),
    );
    entry.borrow_mut().bind_target(target);
    entry
        .borrow_mut()
        .configure(600.0, iced::Pixels(14.0), iced::Font::default());
    entry.borrow_mut().set_find_visible(true);
    assert!(cache.complete_fixture());
    let id = entry.borrow_mut().find_request_id(target).unwrap();
    let task = app.find_highlight(target, id);
    let attempt = entry.borrow().find_attempt_for_test().unwrap();
    drop(task); // actual unpolled cancellation releases input through FIFO
    preparation::retirement_barrier();
    // Inject the body-free outer JoinError representation at the consumer;
    // no worker panic is claimed from this normal cancellation.
    drop(app.handle_chat_ui(Action::FindHighlighted(target, id, attempt, None)));
    assert!(app.chat_runtime_mut(target).unwrap().find_error().is_some());
    assert!(!has_highlight_context(target));
    for _ in 0..4 {
        assert!(
            entry.borrow_mut().find_request_id(target).is_none(),
            "a failed current search cannot enqueue highlight work on each Redraw"
        );
        assert!(iced::runtime::task::into_stream(app.find_highlight(target, id)).is_none());
    }
    drop(app.handle_chat_ui(Action::FindRetry(target)));
    assert!(app.chat_runtime_mut(target).unwrap().find_error().is_none());
    assert!(entry.borrow_mut().find_request_id(target).is_some());
    finish_highlight(&mut app, target, id);
    assert_eq!(entry.borrow_mut().find_highlights(target).len(), 80);
    drop(app);
    drop(entry);
    drop(cache);
    preparation::retirement_barrier();
}
#[test]
fn unpolled_find_input_retires_before_the_same_sole_permit() {
    preparation::retirement_barrier();
    let held = preparation::hold_retirement();
    let semaphore = Arc::new(tokio::sync::Semaphore::new(1));
    let source: Arc<str> = "huge raw input λ ".repeat(30_000).into();
    let weak = Arc::downgrade(&source);
    let work = Work::new(
        Input::Highlight(source),
        Slot(Some(semaphore.clone().try_acquire_owned().unwrap())),
    );
    let alive = work.alive();
    let future = async move { drop(work) };
    drop(future);
    assert!(!alive.load(Ordering::Acquire));
    assert!(
        weak.upgrade().is_some(),
        "the stalled FIFO owns actual raw input"
    );
    assert!(
        semaphore.clone().try_acquire_owned().is_err(),
        "canceling an unpolled task cannot amplify raw generations"
    );
    held.send(()).unwrap();
    preparation::retirement_barrier();
    assert!(weak.upgrade().is_none());
    assert_eq!(semaphore.available_permits(), 1);
}
#[test]
fn completed_find_keeps_slot_through_stale_reply_retirement() {
    struct Output {
        bytes: Option<Vec<u8>>,
        sent: std::sync::mpsc::Sender<(std::thread::ThreadId, usize)>,
        semaphore: Arc<tokio::sync::Semaphore>,
    }
    impl Drop for Output {
        fn drop(&mut self) {
            drop(self.bytes.take());
            self.sent
                .send((
                    std::thread::current().id(),
                    self.semaphore.available_permits(),
                ))
                .unwrap();
        }
    }
    preparation::retirement_barrier();
    let semaphore = Arc::new(tokio::sync::Semaphore::new(1));
    let source: Arc<str> = "old raw source ".repeat(20_000).into();
    let weak = Arc::downgrade(&source);
    let work = Work::new(
        Input::Highlight(source),
        Slot(Some(semaphore.clone().try_acquire_owned().unwrap())),
    );
    let (sent, observed) = std::sync::mpsc::channel();
    let output = Output {
        bytes: Some(vec![17; 128 * 1024]),
        sent,
        semaphore: semaphore.clone(),
    };
    let ready = std::thread::spawn(move || work.finish(output))
        .join()
        .unwrap();
    assert!(
        weak.upgrade().is_none(),
        "worker releases raw source before returning the same admission"
    );
    assert_eq!(
        semaphore.available_permits(),
        0,
        "queued completion retains admission"
    );
    let held = preparation::hold_retirement();
    drop(ready);
    assert!(observed.try_recv().is_err());
    assert_eq!(
        semaphore.available_permits(),
        0,
        "stale message drop keeps admission behind actual output destruction"
    );
    held.send(()).unwrap();
    let worker = preparation::retirement_barrier();
    assert_eq!(observed.recv().unwrap(), (worker, 0));
    assert_eq!(semaphore.available_permits(), 1);
}
#[test]
fn find_opens_the_compact_cli_spawn_before_revealing_its_prompt() {
    let item = Arc::new(chat::Item {
        id: "spawn".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: "cagents agent spawn --name reviewer 'Review NEEDLE carefully'".into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: None,
            output: "Accepted agent 1a2b3c4d run 5e6f7a8b".into(),
        },
        at: None,
        started_at: None,
    });
    let input = RawInput {
        query: "NEEDLE".into(),
        provider: Provider::Claude,
        labels: Arc::default(),
        directory: std::path::PathBuf::new(),
        home: None,
        metadata: metadata_capacity(),
        groups: vec![(
            "group".into(),
            vec![RawItem {
                item,
                raw_disclosure: true,
                tools: Vec::new(),
                report: None,
            }],
        )],
    };
    let (groups, _, _, _) = raw_scan(&input, "NEEDLE", &|| true).unwrap();
    assert!(groups[0].1[0].expand);
    assert_eq!(groups[0].1[0].parts, vec!["spawn#prompt-0"]);
}

/// The reason a refused launch gives is drawn in its call, not as a result:
/// a match there opens the call. An agent's own answer opens as the result.
#[test]
fn find_opens_the_call_for_a_refused_launchs_reason() {
    for (status, part) in [
        (chat::ToolStatus::Failed, "launch#call"),
        (chat::ToolStatus::Succeeded, "launch#result"),
    ] {
        let item = Arc::new(chat::Item {
            id: "launch".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Tool {
                name: "Agent".into(),
                input: r#"{"description":"Audit","prompt":"Audit it."}"#.into(),
                output: "Agent type 'reviewer' not found".into(),
                status,
            },
            at: None,
            started_at: None,
        });
        let input = RawInput {
            query: "reviewer".into(),
            provider: Provider::Claude,
            labels: Arc::default(),
            directory: std::path::PathBuf::new(),
            home: None,
            metadata: metadata_capacity(),
            groups: vec![(
                "group".into(),
                vec![RawItem {
                    item,
                    raw_disclosure: true,
                    tools: Vec::new(),
                    report: None,
                }],
            )],
        };
        let (groups, _, _, _) = raw_scan(&input, "reviewer", &|| true).unwrap();
        assert_eq!(groups[0].1[0].parts, [part], "{status:?}");
    }
}

/// #8210: a match in one of several messages opens that message alone,
/// under its own row; one only in the command they share opens its
/// fold, at the first step's detail.
#[test]
fn a_match_in_a_multi_step_card_opens_its_own_step_or_the_call() {
    let item = Arc::new(chat::Item {
        id: "multi".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: "cagents send docs-review 'Rebase when ready.'\n\
                          cagents send perf-audit 'The NEEDLE fix is in.'"
                .into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: None,
            output: "Sent 24aaf6b8 to session 5b1e0c2a \"docs-review\"; it arrives as \
                         soon as that conversation is idle\nSent 9c0ffee1 to session \
                         7c3d9e41 \"perf-audit\"; it arrives as soon as that \
                         conversation is idle"
                .into(),
        },
        at: None,
        started_at: None,
    });
    let parts = |query: &str| {
        let input = RawInput {
            query: query.into(),
            provider: Provider::Claude,
            labels: Arc::default(),
            directory: std::path::PathBuf::new(),
            home: None,
            metadata: metadata_capacity(),
            groups: vec![(
                "group".into(),
                vec![RawItem {
                    item: item.clone(),
                    raw_disclosure: true,
                    tools: Vec::new(),
                    report: None,
                }],
            )],
        };
        let (groups, _, _, _) = raw_scan(&input, query, &|| true).unwrap();
        groups[0].1[0].parts.clone()
    };
    assert_eq!(parts("NEEDLE"), ["multi#1/body", "multi#1/open"]);
    assert_eq!(parts("9c0ffee1"), ["multi#0/open", "multi#call"]);
}

#[test]
fn find_reveal_on_multistep_card_avoids_item_drift_and_prepares_colliding_rows() {
    let make_multi = |id: &str| {
        Arc::new(chat::Item {
            id: id.into(),
            role: chat::Role::Assistant,
            content: ItemContent::Command {
                label: String::new(),
                command: "cagents send docs-review 'Rebase when ready.'\n\
                          cagents send perf-audit 'The NEEDLE fix is in.'"
                    .into(),
                working_directory: "/project".into(),
                action: chat::CommandAction::Run,
                status: chat::ToolStatus::Succeeded,
                exit_code: Some(0),
                duration_ms: None,
                output: "Sent 24aaf6b8 to session 5b1e0c2a \"docs-review\"; it arrives as \
                         soon as that conversation is idle\nSent 9c0ffee1 to session \
                         7c3d9e41 \"perf-audit\"; it arrives as soon as that conversation is idle"
                    .into(),
            },
            at: None,
            started_at: None,
        })
    };

    let build = |items: Vec<Arc<chat::Item>>| {
        let account = Account::system(Provider::Claude);
        let session = fresh_chat_session(
            Provider::Claude,
            TerminalId::new(),
            "/project".into(),
            &account,
            false,
        )
        .unwrap();
        let handle = Arc::new(ClientHandle::fixture(
            session.clone(),
            Snapshot {
                ready: true,
                items,
                ..Snapshot::default()
            },
        ));
        let target = Target {
            card: CardId::new(),
            generation: 1,
        };
        let mut runtime = Runtime::new(
            target,
            session,
            Connection::Live(handle),
            true,
            crate::settings::SyntaxTheme::default(),
        );
        preparation::drain_fixture(&mut runtime);
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.cards
            .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
        (app, target)
    };

    // 1. Non-colliding multi-step card: Find opens step 1 via `1/open` without
    //    adding a second item-level disclosure in `expanded`, so closing step 1
    //    manually while Find stays active cleanly closes the card.
    let item = make_multi("multi");
    let (mut app, target) = build(vec![item.clone()]);
    drop(find_for_test(&mut app, target, "NEEDLE".into()));
    let runtime = app.chat_runtime_mut(target).unwrap();
    preparation::drain_fixture(runtime);
    assert!(runtime.step_open(&item, Some(1)));
    assert!(runtime.row_expanded(&item));
    assert!(
        !runtime.expanded.contains(&item.id),
        "step open part is the single source of truth; item ID must not also enter `expanded`"
    );
    let row_target = runtime.row_target(&item);
    drop(app.handle_chat_ui(Action::Unfold(target, row_target.clone(), "1/open".into())));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert!(!runtime.step_open(&item, Some(1)));
    assert!(!runtime.row_expanded(&item));

    // Clearing Find collapses Find-opened step/call parts while preserving a
    // manually-opened sibling step (`0/open`).
    drop(app.handle_chat_ui(Action::Find(target, String::new())));
    drop(app.handle_chat_ui(Action::Unfold(target, row_target, "0/open".into())));
    drop(find_for_test(&mut app, target, "9c0ffee1".into()));
    let runtime = app.chat_runtime_mut(target).unwrap();
    preparation::drain_fixture(runtime);
    assert!(runtime.step_open(&item, Some(0)));
    assert!(runtime.row_part_unfolded(&item, coordination::CALL_PART));
    assert!(!runtime.expanded.contains(&item.id));
    drop(app.handle_chat_ui(Action::Find(target, String::new())));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert!(
        runtime.step_open(&item, Some(0)),
        "manually opened step 0 stays open after Find clears"
    );
    assert!(
        !runtime.row_part_unfolded(&item, coordination::CALL_PART),
        "Find-opened call fold closes when Find clears"
    );

    // 2. Colliding-row-ID multi-step card: Find inserts `1/open` into
    //    `find_unfolded_rows` and must still detect `!was_expanded` so raw
    //    detail gets prepared, and clearing Find collapses it cleanly.
    let prompt = Arc::new(chat::Item {
        id: "prompt".into(),
        role: chat::Role::User,
        content: ItemContent::Text {
            text: "check status".into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        at: None,
        started_at: None,
    });
    let earlier = Arc::new(chat::Item {
        id: "dup".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: "echo ok".into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: None,
            output: "ok".into(),
        },
        at: None,
        started_at: None,
    });
    let colliding = make_multi("dup");
    let (mut app, target) = build(vec![prompt, earlier, colliding.clone()]);
    drop(find_for_test(&mut app, target, "NEEDLE".into()));
    let runtime = app.chat_runtime_mut(target).unwrap();
    preparation::drain_fixture(runtime);
    assert!(runtime.colliding_row_ids.contains("dup"));
    assert!(runtime.step_open(&colliding, Some(1)));
    assert!(runtime.row_expanded(&colliding));
    let cache_key = runtime.cache_key(&colliding).to_owned();
    let cached = &runtime.cache[&cache_key];
    assert!(
        cached.tool_input.is_some() && cached.tool_output.is_some(),
        "colliding-row-ID multi-step card revealed by Find must prepare raw detail"
    );
    drop(app.handle_chat_ui(Action::Find(target, String::new())));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert!(!runtime.step_open(&colliding, Some(1)));
    assert!(!runtime.row_expanded(&colliding));

    // 3. Raw-call match on a multi-step card whose step 0 is a shown artifact
    //    page opens the first disclosure row (`1/open`) rather than `0/open`.
    let shown = cagents::artifact::Shown {
        id: uuid::Uuid::from_u128(5),
        title: "Notes".into(),
        path: "/d/artifacts/notes.html".into(),
        bytes: 1024,
    };
    let artifact_then_send = Arc::new(chat::Item {
        id: "art-send".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: "cagents artifact show notes.html\ncagents send docs-review 'ready'".into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: None,
            output: format!(
                "{}\nSent 9c0ffee1 to session 5b1e0c2a \"docs-review\"; it arrives as soon as \
                 that conversation is idle",
                cagents::artifact::shown_lines(&shown).trim_end()
            ),
        },
        at: None,
        started_at: None,
    });
    let input = RawInput {
        query: "9c0ffee1".into(),
        provider: Provider::Claude,
        labels: Arc::default(),
        directory: std::path::PathBuf::new(),
        home: None,
        metadata: metadata_capacity(),
        groups: vec![(
            "group".into(),
            vec![RawItem {
                item: artifact_then_send,
                raw_disclosure: true,
                tools: Vec::new(),
                report: None,
            }],
        )],
    };
    let (groups, _, _, _) = raw_scan(&input, "9c0ffee1", &|| true).unwrap();
    assert_eq!(groups[0].1[0].parts, ["art-send#1/open", "art-send#call"]);
}

#[test]
fn a_one_row_step_opens_on_a_match_in_what_it_said_or_its_tool_call() {
    let prompt = "say \"NEEDLE λ\"";
    let item = Arc::new(chat::Item {
        id: "agent".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Tool {
            name: "Agent".into(),
            input: serde_json::json!({"prompt":prompt,"run_in_background":true}).to_string(),
            output: "Background task launched".into(),
            status: chat::ToolStatus::Succeeded,
        },
        at: None,
        started_at: None,
    });
    let scan = |query: &str| {
        let input = RawInput {
            query: query.into(),
            provider: Provider::Claude,
            labels: Arc::default(),
            directory: std::path::PathBuf::new(),
            home: None,
            metadata: metadata_capacity(),
            groups: vec![(
                "group".into(),
                vec![RawItem {
                    item: item.clone(),
                    raw_disclosure: true,
                    tools: vec![(1, Arc::from("absent")), (2, Arc::from(prompt))],
                    report: None,
                }],
            )],
        };
        let (groups, tools, _, _) = raw_scan(&input, query, &|| true).unwrap();
        let tools = tools.iter().map(|(id, _, _, _)| *id).collect::<Vec<_>>();
        (groups, tools)
    };
    // The call draws the prompt as JSON, escaped, so a match only in the
    // prompt as written is in the formatted prompt the open detail
    // draws: it opens the detail and unfolds that prompt.
    let (groups, tools) = scan(prompt);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].1[0].parts, vec!["agent#prompt-0"]);
    assert!(groups[0].1[0].expand);
    assert_eq!(tools, vec![2]);
    // A match in both opens the detail and unfolds the prompt too.
    let (groups, tools) = scan("NEEDLE λ");
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].1[0].parts, vec!["agent#prompt-0"]);
    assert!(groups[0].1[0].expand);
    assert_eq!(groups[0].1[0].source.as_ptr(), Arc::as_ptr(&item));
    assert_eq!(tools, vec![2]);
}
#[test]
fn find_reaches_a_message_through_the_labels_of_its_pull_request_links() {
    let item = Arc::new(chat::Item {
        id: "answer".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: "Opened https://github.com/acme/tools/pull/4 today.".into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        at: None,
        started_at: None,
    });
    let scan = |labels: Arc<pull_request_links::Labels>, query: &str| {
        let input = RawInput {
            query: query.into(),
            provider: Provider::Claude,
            labels,
            directory: std::path::PathBuf::new(),
            home: None,
            metadata: metadata_capacity(),
            groups: vec![(
                "group".into(),
                vec![RawItem {
                    item: item.clone(),
                    raw_disclosure: false,
                    tools: Vec::new(),
                    report: None,
                }],
            )],
        };
        raw_scan(&input, query, &|| true).unwrap().0.len()
    };
    let labels = Arc::new(pull_request_links::fixture::fixture());
    assert_eq!(scan(labels.clone(), "acme/tools#4 old sidebar"), 1);
    // The address itself is still what the message says.
    assert_eq!(scan(labels.clone(), "github.com/acme/tools/pull/4"), 1);
    // Without a title the label is the reference alone.
    assert_eq!(scan(Arc::default(), "old sidebar"), 0);
    assert_eq!(scan(Arc::default(), "acme/tools#4 today"), 1);

    // Pull request link renditions still strip Markdown marks from match rows.
    let markdown_item = Arc::new(chat::Item {
        id: "markdown-link".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: "Opened https://github.com/acme/tools/pull/4 for the **linker**.".into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        at: None,
        started_at: None,
    });
    let input = RawInput {
        query: "old sidebar linker".into(),
        provider: Provider::Claude,
        labels,
        directory: std::path::PathBuf::new(),
        home: None,
        metadata: metadata_capacity(),
        groups: vec![(
            "group".into(),
            vec![RawItem {
                item: markdown_item,
                raw_disclosure: false,
                tools: Vec::new(),
                report: None,
            }],
        )],
    };
    let (groups, ..) = raw_scan(&input, "old sidebar linker", &|| true).unwrap();
    let passage = groups[0].1[0]
        .row
        .passage
        .as_ref()
        .expect("row carries a passage");
    assert!(
        !passage.text.contains("**"),
        "labelled pull request row must strip Markdown marks: {}",
        passage.text
    );
    assert!(passage.text.contains("linker"), "{}", passage.text);
}
#[test]
fn find_opens_multiline_notice_detail_without_duplicating_faded_headings() {
    let notice = |summary: String| {
        Arc::new(chat::Item {
            id: "notice".into(),
            role: chat::Role::User,
            content: ItemContent::Delivery {
                kind: chat::DeliveryKind::Notice,
                from: String::new(),
                sender: "b1".into(),
                summary,
                body: String::new(),
            },
            at: None,
            started_at: None,
        })
    };
    let heredoc = format!(
        "cat > sampler.py <<'EOF'\n{}NEEDLE = 1\nEOF",
        "x = 0\n".repeat(40)
    );
    for (summary, expand) in [
        (heredoc, true),
        (format!("{}NEEDLE", "word ".repeat(40)), false),
        ("Background command \"NEEDLE\" completed".into(), false),
    ] {
        let item = notice(summary);
        let input = RawInput {
            query: "NEEDLE".into(),
            provider: Provider::Claude,
            labels: Arc::default(),
            directory: std::path::PathBuf::new(),
            home: None,
            metadata: metadata_capacity(),
            groups: vec![(
                "group".into(),
                vec![RawItem {
                    item,
                    raw_disclosure: false,
                    tools: Vec::new(),
                    report: None,
                }],
            )],
        };
        let (groups, _, _, _) = raw_scan(&input, "NEEDLE", &|| true).unwrap();
        assert_eq!(
            groups[0].1[0].expand, expand,
            "a match shown only in the folded body opens it"
        );
    }
}
#[test]
fn retained_flow_draw_paints_late_async_find_marks_without_element_rebuild() {
    use iced::advanced::{Layout, Shell, clipboard, layout, renderer::Renderer as _, widget::Tree};
    let (mut app, target, _) = runtime("needle");
    drop(app.handle_chat_ui(Action::Find(target, "needle".into())));
    let cache = flow_layout::Cache::default();
    let text = "needle ".repeat(find::HIGHLIGHT_LIMIT + 1);
    let entries: Vec<_> = (0..2)
        .map(|index| {
            let entry = cache.entry(
                90 + index,
                vec![iced::widget::text::Span::new(text.clone())].into(),
            );
            entry.borrow_mut().bind_target(target);
            entry
                .borrow_mut()
                .configure(600.0, iced::Pixels(14.0), iced::Font::default());
            entry.borrow_mut().set_find_visible(true);
            entry
        })
        .collect();
    assert!(cache.complete_fixture());
    let ready = entries[0].borrow().prepared().unwrap();
    let other = entries[1].borrow().prepared().unwrap();
    assert_eq!(ready.plain, other.plain);
    assert!(!Arc::ptr_eq(&ready.plain, &other.plain));
    let mut element = selectable_prose::flow_source_optional(
        iced::Pixels(14.0),
        iced::Font::default(),
        target,
        Some("needle"),
        None,
        entries[0].clone(),
    );
    let mut tree = Tree::new(&element);
    let mut renderer = crate::app::tests::headless_renderer();
    let viewport = iced::Rectangle::with_size(iced::Size::new(600.0, 200.0));
    let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, f32::INFINITY));
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert_eq!(node.children()[1].size().height, 0.0);
    let notice = "Find highlights limited to the first 4096 matches in this block.";
    let accessible = element.as_widget().a11y_nodes(
        Layout::with_offset(iced::Vector::new(12.0, 50.0), &node)
            .with_virtual_offset(iced::Vector::new(0.0, 37.0)),
        &tree,
        iced::mouse::Cursor::Unavailable,
    );
    let body = accessible
        .root()
        .iter()
        .chain(accessible.children())
        .find(|node| node.node().value() == Some(text.as_str()))
        .expect("retained Flow wrapper forwards the complete native body accessibility value");
    let body_id = body.id().clone();
    let body_bounds = body.node().bounds().unwrap();
    assert_eq!(
        (body_bounds.x0, body_bounds.y0),
        (12.0, 13.0),
        "wrapper preserves parent virtual offset for native accessibility geometry"
    );
    assert!(
        !accessible
            .root()
            .iter()
            .chain(accessible.children())
            .any(|node| node.node().value() == Some(notice) || node.node().label() == Some(notice))
    );
    let theme = cosmic::theme::active();
    let wash = iced::Background::Color(design::find_match_wash(&theme));
    let quads = |renderer: &mut cosmic::Renderer| {
        let cosmic::Renderer::Secondary(renderer) = renderer else {
            panic!("headless renderer must use tiny-skia")
        };
        renderer
            .layers()
            .iter()
            .flat_map(|layer| layer.quads.iter())
            .filter(|(_, background)| *background == wash)
            .map(|(quad, _)| quad.bounds)
            .collect::<Vec<_>>()
    };
    renderer.reset(viewport);
    element.as_widget().draw(
        &tree,
        &mut renderer,
        &theme,
        &iced::advanced::renderer::Style::default(),
        Layout::new(&node),
        iced::mouse::Cursor::Unavailable,
        &viewport,
    );
    assert!(
        quads(&mut renderer).is_empty(),
        "retained native element was constructed before async Find marks"
    );
    let id = entries[0].borrow_mut().find_request_id(target).unwrap();
    finish_highlight(&mut app, target, id);
    assert!(entries[0].borrow_mut().find_highlights(target).truncated());
    renderer.reset(viewport);
    element.as_widget().draw(
        &tree,
        &mut renderer,
        &theme,
        &iced::advanced::renderer::Style::default(),
        Layout::new(&node),
        iced::mouse::Cursor::Unavailable,
        &viewport,
    );
    let painted = quads(&mut renderer);
    let glyph = ready.byte_bounds(0, ready.plain.len()).unwrap();
    let point = iced::Point::new(glyph.center_x(), glyph.center_y());
    assert!(
        painted.iter().any(|bounds| bounds.contains(point)),
        "the same native element/tree paints late worker marks at actual visible glyph geometry"
    );
    assert!(
        entries[0]
            .borrow_mut()
            .find_highlights_for(target, &other.plain)
            .is_empty(),
        "equal bytes from another actual Ready cannot certify the painted source"
    );
    assert_eq!(
        entries[0].borrow_mut().find_highlights(target).len(),
        find::HIGHLIGHT_LIMIT,
        "a stale retained painted source cannot evict current cached marks"
    );
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    element.as_widget_mut().update(
        &mut tree,
        &iced::Event::Window(iced::window::Event::RedrawRequested(Instant::now())),
        Layout::new(&node),
        iced::mouse::Cursor::Unavailable,
        &renderer,
        &mut clipboard::Null,
        &mut shell,
        &viewport,
    );
    assert!(
        shell.is_layout_invalid(),
        "late truncation changes the retained notice layout"
    );
    let refreshed = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert_eq!(
        refreshed.children()[0].bounds().y,
        0.0,
        "notice preserves the native reader origin"
    );
    assert!(
        refreshed.children()[1].size().height > 0.0,
        "late >4096 result shows its truthful notice without rebuilding Element"
    );
    let accessible = element.as_widget().a11y_nodes(
        Layout::with_offset(iced::Vector::new(12.0, 50.0), &refreshed)
            .with_virtual_offset(iced::Vector::new(0.0, 37.0)),
        &tree,
        iced::mouse::Cursor::Unavailable,
    );
    let body = accessible
        .root()
        .iter()
        .chain(accessible.children())
        .find(|node| node.node().value() == Some(text.as_str()))
        .expect("late notice retains the complete native body accessibility value");
    assert_eq!(
        body.id(),
        &body_id,
        "the same retained native body keeps its accessibility identity"
    );
    assert_eq!(
        body.node().bounds(),
        Some(body_bounds),
        "late notice preserves exact body bounds and inherited virtual offset"
    );
    assert!(
        accessible
            .root()
            .iter()
            .chain(accessible.children())
            .any(|node| node.node().value() == Some(notice) || node.node().label() == Some(notice)),
        "actual late truncation exposes its notice to accessibility"
    );
    let constrained = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 40.0)),
    );
    assert!(
        constrained.size().height <= 40.0,
        "late notice respects finite native layout height"
    );
    let body = &constrained.children()[0];
    let caption = &constrained.children()[1];
    assert_eq!(
        body.bounds().y,
        0.0,
        "constrained notice preserves native reader origin"
    );
    assert!(
        caption.size().height <= (40.0 - body.size().height).max(0.0),
        "caption uses only actual remaining height"
    );
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    element.as_widget_mut().update(
        &mut tree,
        &iced::Event::Window(iced::window::Event::RedrawRequested(Instant::now())),
        Layout::new(&constrained),
        iced::mouse::Cursor::Unavailable,
        &renderer,
        &mut clipboard::Null,
        &mut shell,
        &viewport,
    );
    assert!(
        !shell.is_layout_invalid(),
        "an unchanged truncated result does not relayout repeatedly when the caption is constrained to zero height"
    );
}

#[test]
fn the_match_the_reader_is_at_is_painted_apart_from_the_others() {
    use iced::advanced::{Layout, layout, renderer::Renderer as _, widget::Tree};
    let (mut app, target, _) = runtime("needle");
    drop(find_for_test(&mut app, target, "needle".into()));
    let theme = cosmic::theme::active();
    let mut renderer = crate::app::tests::headless_renderer();
    let viewport = iced::Rectangle::with_size(iced::Size::new(400.0, 100.0));
    // Kept from one draw to the next, as a transcript row is: what says which
    // match the reader is at is read as it is painted.
    let mut leaves: Vec<_> = ["source", "another"]
        .into_iter()
        .map(|item| {
            let mut element = selectable_prose::logical_text(
                vec![iced::widget::text::Span::new("a needle")].into(),
                iced::Pixels(14.0),
                iced::Font::default(),
                target,
                Some("needle"),
                selectable_prose::Logical::new(1, 0).of(item),
            );
            let mut tree = Tree::new(&element);
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, viewport.size()),
            );
            (element, tree, node)
        })
        .collect();
    let mut strong = |index: usize| {
        let (element, tree, node) = &mut leaves[index];
        renderer.reset(viewport);
        element.as_widget().draw(
            tree,
            &mut renderer,
            &theme,
            &iced::advanced::renderer::Style::default(),
            Layout::new(node),
            iced::mouse::Cursor::Unavailable,
            &viewport,
        );
        let cosmic::Renderer::Secondary(renderer) = &mut renderer else {
            panic!("headless renderer must use tiny-skia")
        };
        let marks: Vec<_> = renderer
            .layers()
            .iter()
            .flat_map(|layer| layer.quads.iter())
            .map(|(quad, background)| (*background, quad.border.width))
            .collect();
        let [mark] = marks[..] else {
            panic!("one word is marked: {marks:?}")
        };
        assert!(
            mark == (design::find_current_wash(&theme).into(), 1.0)
                || mark == (design::find_match_wash(&theme).into(), 0.0)
        );
        mark.1 > 0.0
    };
    let marked = &app.chat_runtime(target).unwrap().find_navigation.marked;
    marked.land(&[(1, 2..8)].into());
    assert!(strong(0), "the match the reader was brought to");
    assert!(!strong(1), "a match in another message");
    app.chat_runtime_mut(target)
        .unwrap()
        .find_navigation
        .marked
        .owner
        .store(owner("another"), Ordering::Release);
    assert!(!strong(0), "the reader has gone on from it");
    assert!(strong(1));
    assert_eq!(
        owner("another"),
        owner("another:native-part:1:layout:0-9:0-0"),
        "every part of a long message reads as one"
    );
}
/// A match's row leads to the words it quotes, those that stand closest
/// together, and only they are marked as the ones the reader is at.
#[test]
fn a_row_leads_to_the_passage_it_quotes() {
    let far = format!("The linker {} needs memory.", "and so on ".repeat(30));
    let other = ["Nothing of it is said here."; 7].join("\n\n");
    let near = "Then linker memory grew.";
    let (mut app, target, _) = runtime(&format!("{far}\n\n{other}\n\n{near}"));
    drop(find_for_test(&mut app, target, "linker memory".into()));
    let runtime = app.chat_runtime_mut(target).unwrap();
    let row = runtime.find_navigation.whole.current().unwrap().row.clone();
    let quote = &row.passage.as_ref().unwrap().text;
    assert!(quote.contains(near), "{quote}");
    let intent = runtime.find_navigation.guard();
    let task = app.resume_find_navigation(target, intent, false);
    let reply = finish_indexing_for_test(&mut app, task);
    drop(app.handle_chat_ui(reply));

    let runtime = app.chat_runtime_mut(target).unwrap();
    let pending = runtime.find_navigation.pending.as_ref().unwrap();
    let hit = pending.hit.clone().unwrap();
    let (catalog, _) = runtime.selection_document();
    assert_eq!(catalog.text(hit.identity).as_deref(), Some(near));
    assert_eq!(hit.byte, "Then ".len());
    let query = find::Query::prepare("linker memory", &|| true).unwrap();
    for (identity, text) in catalog.search_blocks() {
        let found = query.highlights(&text, 100, &|| true).unwrap().ranges;
        let strong = quoted(target, (identity, 0), &found);
        let wanted = if &*text == near { 0..2 } else { 0..0 };
        assert_eq!(strong, wanted, "{text}");
    }
    // A text drawn from further on in the same source.
    let leaf = [0..6, 40..46];
    assert_eq!(quoted(target, (hit.identity, 12), &leaf), 0..1);
}
#[test]
fn two_mounted_common_match_leaves_keep_full_per_leaf_budget_and_refuse_stale_source() {
    let (mut app, target, _) = runtime("needle");
    drop(app.handle_chat_ui(Action::Find(target, "needle".into())));
    let cache = flow_layout::Cache::default();
    let text = "needle ".repeat(find::HIGHLIGHT_LIMIT + 1);
    let entries: Vec<_> = (0..2)
        .map(|identity| {
            let entry = cache.entry(
                identity + 70,
                vec![iced::widget::text::Span::new(text.clone())].into(),
            );
            entry.borrow_mut().bind_target(target);
            entry
                .borrow_mut()
                .configure(600.0, iced::Pixels(14.0), iced::Font::default());
            entry.borrow_mut().set_find_visible(true);
            entry
        })
        .collect();
    assert!(cache.complete_fixture());
    for entry in &entries {
        let id = entry.borrow_mut().find_request_id(target).unwrap();
        finish_highlight(&mut app, target, id);
    }
    for entry in &entries {
        let marks = entry.borrow_mut().find_highlights(target);
        assert_eq!(marks.len(), find::HIGHLIGHT_LIMIT);
        assert!(marks.truncated(), "4096 is a truthful per-leaf limit");
    }
    let old = entries[0].borrow().prepared().unwrap();
    let context = highlight_context(target).unwrap();
    let found = Highlight {
        clock: context.clock.clone(),
        epoch: context.epoch,
        source: Arc::downgrade(&old.plain),
        marks: Marks::default(),
    };
    assert!(found.current(target, &old.plain));
    let rewritten: Arc<str> = text.clone().into();
    assert!(
        !found.current(target, &rewritten),
        "equal bytes in another ready allocation cannot certify painted prefix identity"
    );
    drop(app.handle_chat_ui(Action::Find(target, "NEEDLE".into())));
    assert!(
        !found.current(target, &old.plain),
        "same-length query edit has a new explicit intent epoch"
    );
}
#[test]
fn many_visible_leaves_admit_without_starvation_and_nonvisible_eviction_wakes_readmission() {
    let (mut app, target, _) = runtime("needle");
    drop(app.handle_chat_ui(Action::Find(target, "needle".into())));
    let cache = flow_layout::Cache::default();
    let entries: Vec<_> = (0..70)
        .map(|identity| {
            let entry = cache.entry(
                identity + 1000,
                vec![iced::widget::text::Span::new("needle ".repeat(80))].into(),
            );
            entry.borrow_mut().bind_target(target);
            entry
                .borrow_mut()
                .configure(600.0, iced::Pixels(14.0), iced::Font::default());
            entry.borrow_mut().set_find_visible(true);
            entry
        })
        .collect();
    assert!(cache.complete_fixture());
    for entry in &entries {
        let id = entry.borrow_mut().find_request_id(target).unwrap();
        finish_highlight(&mut app, target, id);
    }
    for entry in &entries {
        assert_eq!(entry.borrow_mut().find_highlights(target).len(), 80);
        assert!(
            entry.borrow_mut().find_request_id(target).is_none(),
            "idle visible peers do not perpetually evict each other"
        );
    }
    let id = entries[0].borrow().id_for_find_test();
    let other = entries[1].borrow().id_for_find_test();
    entries[0].borrow_mut().set_find_visible(false);
    let before = available_epoch();
    flow_layout::evict_find_highlights(other);
    assert_ne!(
        available_epoch(),
        before,
        "actual bounded output retirement emits coalesced availability"
    );
    entries[0].borrow_mut().set_find_visible(true);
    let held = admit().unwrap();
    drop(app.find_highlight(target, id));
    assert!(
        entries[0].borrow_mut().find_request_id(target).is_none(),
        "busy executor demand coalesces rather than redraw-looping"
    );
    drop(held);
    assert_eq!(
        entries[0].borrow_mut().find_request_id(target),
        Some(id),
        "same slot release wakes deferred visible work"
    );
    let held = admit().unwrap();
    let attempt = available_epoch();
    assert!(admit().is_none());
    drop(held); // The actual resource releases before the UI records deferral.
    entries[0].borrow_mut().defer_find_highlights_at(attempt);
    assert_eq!(
        entries[0].borrow_mut().find_request_id(target),
        Some(id),
        "release-before-deferral cannot lose the only idle wake"
    );
    finish_highlight(&mut app, target, id);
    assert_eq!(entries[0].borrow_mut().find_highlights(target).len(), 80);
    assert!(
        entries
            .iter()
            .all(|entry| entry.borrow_mut().find_request_id(target).is_none())
    );
}
#[test]
fn same_source_pointer_provider_transition_revokes_old_query_authority() {
    let (mut app, target, _) = runtime("stable needle");
    drop(app.handle_chat_ui(Action::Find(target, "needle".into())));
    let runtime = app.chat_runtime_mut(target).unwrap();
    let source = runtime.snapshot.items[0].clone();
    let old = runtime
        .find_navigation
        .raw
        .accepted
        .as_ref()
        .unwrap()
        .clone();
    let old_epoch = old.query_epoch;
    runtime.session.launch.provider = Provider::Codex;
    runtime.refresh_find_work();
    assert!(Arc::ptr_eq(&source, &runtime.snapshot.items[0]));
    assert_ne!(
        old_epoch,
        runtime.find_navigation.search.load(Ordering::Acquire),
        "provider changes revoke coordination interpretation even with identical source pointers"
    );
    assert!(
        old.query_epoch
            != runtime
                .find_navigation
                .raw
                .accepted
                .as_ref()
                .unwrap()
                .query_epoch
    );
}
#[test]
fn stable_group_and_query_marks_survive_unrelated_source_publication_but_rewrites_refuse() {
    let (mut app, target, handle) = runtime("stable NEEDLE");
    drop(app.handle_chat_ui(Action::Find(target, "needle".into())));
    let runtime = app.chat_runtime_mut(target).unwrap();
    let stable = runtime.snapshot.items[0].clone();
    let key = runtime.find_matches[0].clone();
    let query_epoch = runtime.find_navigation.search.load(Ordering::Acquire);
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.items.push(Arc::new(chat::Item {
        id: "unrelated".into(),
        role: chat::Role::User,
        content: ItemContent::Text {
            text: "later absent".repeat(10_000),
            thinking: false,
            phase: chat::Phase::Final,
        },
        at: None,
        started_at: None,
    }));
    handle.publish_snapshot_for_test(snapshot.clone());
    app.chat_runtime_mut(target).unwrap().refresh();
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(
        runtime.find_navigation.search.load(Ordering::Acquire),
        query_epoch
    );
    assert!(
        runtime.find_matches.contains(&key),
        "stable earlier result remains current during unrelated giant append"
    );
    assert!(
        !runtime.find_navigation.raw.complete,
        "changed/new sources remain pending"
    );
    snapshot.generation += 1;
    snapshot.items[0] = Arc::new(chat::Item {
        content: ItemContent::Text {
            text: "same-id replacement absent".into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        ..(*stable).clone()
    });
    handle.publish_snapshot_for_test(snapshot);
    app.chat_runtime_mut(target).unwrap().refresh();
    assert!(
        !app.chat_runtime_mut(target)
            .unwrap()
            .find_matches
            .contains(&key),
        "unknown same-ID rewrite cannot reuse old match authority"
    );
}
fn raw_reply(task: Task<Message>) -> Action {
    use iced::futures::StreamExt;
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    executor.block_on(async {
        let mut stream = iced::runtime::task::into_stream(task).expect("actual admitted raw task");
        while let Some(effect) = stream.next().await {
            if let iced::runtime::Action::Output(cosmic::Action::App(Message::ChatUi(
                reply @ Action::FindGroups(..),
            ))) = effect
            {
                return reply;
            }
        }
        panic!("raw task must return typed completion")
    })
}
#[test]
fn pressure_reply_retains_same_slot_and_observes_release_before_delivery_without_stale_error_overwrite()
 {
    preparation::retirement_barrier();
    let (mut app, target, handle) = runtime("initial needle");
    drop(app.handle_chat_ui(Action::Find(target, "needle".into())));
    let runtime = app.chat_runtime_mut(target).unwrap();
    let own = runtime
        .find_navigation
        .raw
        .accepted
        .as_ref()
        .unwrap()
        ._metadata
        .permit
        .as_ref()
        .unwrap()
        .num_permits();
    let capacity = metadata_capacity();
    let before = capacity.permits.available_permits();
    let blocker = MetadataBudget {
        permit: Some(
            capacity
                .permits
                .clone()
                .try_acquire_many_owned(before as u32)
                .unwrap(),
        ),
        epoch: capacity.epoch,
    };
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    let old = snapshot.items[0].clone();
    snapshot.items[0] = Arc::new(chat::Item {
        content: ItemContent::Text {
            text: "new needle λ ".repeat(10_000),
            thinking: false,
            phase: chat::Phase::Final,
        },
        ..(*old).clone()
    });
    handle.publish_snapshot_for_test(snapshot);
    app.chat_runtime_mut(target).unwrap().refresh();
    let reply = raw_reply(app.resume_current_find(target, false));
    assert!(
        admit().is_none(),
        "even failed indexing keeps SAME sole admission until error consumption"
    );
    let old_reply = reply.clone();
    let held = preparation::hold_retirement();
    let epoch = metadata_epoch();
    drop(blocker);
    assert_ne!(
        metadata_epoch(),
        epoch,
        "actual competing allocation releases BEFORE delayed completion delivery"
    );
    let task = app.handle_chat_ui(reply);
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert!(
        runtime.find_navigation.raw.accepted.is_none(),
        "pressure retires this Runtime's own displaced reservation rather than deadlocking replacement"
    );
    assert!(runtime.find_navigation.raw.failed.is_none());
    assert!(runtime.find_searching());
    assert_eq!(
        metadata_capacity().permits.available_permits(),
        before,
        "old actual plan remains reserved behind stalled FIFO"
    );
    let run = runtime.find_navigation.raw.run;
    let alive = runtime
        .find_navigation
        .raw
        .in_flight
        .as_ref()
        .unwrap()
        .clone();
    assert!(
        alive.load(Ordering::Acquire),
        "release-before-delivery makes newest work immediately eligible"
    );
    drop(app.handle_chat_ui(old_reply));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.find_navigation.raw.run, run);
    assert!(Arc::ptr_eq(
        runtime.find_navigation.raw.in_flight.as_ref().unwrap(),
        &alive
    ));
    assert!(
        runtime.find_navigation.raw.failed.is_none(),
        "late duplicate error cannot overwrite admitted newer run"
    );
    held.send(()).unwrap();
    preparation::retirement_barrier();
    assert_eq!(
        metadata_capacity().permits.available_permits(),
        before + own,
        "own metadata capacity returns only after real old plan destruction"
    );
    let reply = raw_reply(task);
    drop(app.handle_chat_ui(reply));
    assert!(
        app.chat_runtime_mut(target)
            .unwrap()
            .find_navigation
            .raw
            .complete
    );
}
#[test]
fn empty_edit_clears_matches_disclosures_and_pending_without_source_capture() {
    let (mut app, target, _) = runtime("needle");
    drop(app.handle_chat_ui(Action::Find(target, "needle".into())));
    assert_eq!(app.chat_runtime_mut(target).unwrap().find_matches.len(), 1);
    drop(app.handle_chat_ui(Action::Find(target, String::new())));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert!(runtime.find_matches.is_empty());
    assert_eq!(runtime.find_index, 0);
    assert!(runtime.find_navigation.pending.is_none());
    assert!(runtime.find_navigation.raw.stamp.is_none());
    assert!(runtime.find_navigation.raw.in_flight.is_none());
    assert!(runtime.find_disclosure.owned_count() == 0);
}
#[test]
fn selected_group_survives_small_metadata_publication_and_next_advances() {
    let (mut app, target, handle) = runtime("first needle");
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.items.push(Arc::new(chat::Item {
        id: "second".into(),
        role: chat::Role::User,
        content: ItemContent::Text {
            text: "second needle".into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        at: None,
        started_at: None,
    }));
    handle.publish_snapshot_for_test(snapshot.clone());
    app.chat_runtime_mut(target).unwrap().refresh();
    drop(find_for_test(&mut app, target, "needle".into()));
    // The reader is at the end, so theirs is the last of the two.
    let last = app.chat_runtime_mut(target).unwrap().find_matches[1].clone();
    assert_eq!(app.chat_runtime_mut(target).unwrap().find_index, 1);
    snapshot.generation += 1;
    snapshot.items[0] = Arc::new(chat::Item {
        at: Some(123),
        ..(*snapshot.items[0]).clone()
    });
    handle.publish_snapshot_for_test(snapshot);
    app.chat_runtime_mut(target).unwrap().refresh();
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.find_matches[runtime.find_index], last);
    drop(step_for_test(&mut app, target, true));
    assert_eq!(app.chat_runtime_mut(target).unwrap().find_index, 0);
}
#[test]
fn visible_failure_is_explicit_and_retry_starts_new_intent() {
    let (mut app, target, _) = runtime("needle");
    let reply = raw_reply(app.handle_chat_ui(Action::Find(target, "n".repeat(700_000))));
    drop(app.handle_chat_ui(reply));
    let runtime = app.chat_runtime_mut(target).unwrap();
    let old = runtime.find_navigation.search.load(Ordering::Acquire);
    assert!(
        runtime.find_error().is_some(),
        "actual admitted query overflow is a visible refusal, never 0 successful matches"
    );
    assert!(!runtime.find_searching());
    drop(app.handle_chat_ui(Action::FindRetry(target)));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert!(runtime.find_error().is_none());
    assert_ne!(runtime.find_navigation.search.load(Ordering::Acquire), old);
}

/// How often `task` resumes the navigation before its deadline.
fn resumes(task: Task<Message>) -> usize {
    use iced::futures::StreamExt;
    let Some(mut stream) = iced::runtime::task::into_stream(task) else {
        return 0;
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async {
            let mut resumes = 0;
            while let Some(effect) = stream.next().await {
                if let iced::runtime::Action::Output(cosmic::Action::App(Message::ChatUi(action))) =
                    effect
                {
                    match action {
                        Action::FindResume(..) => resumes += 1,
                        Action::FindExpired(..) => break,
                        _ => {}
                    }
                }
            }
            resumes
        })
}
/// Every chunk of an answer, and every row prepared for it, asks Find to go
/// on. They share one resume rather than each starting its own.
#[test]
fn a_navigation_is_resumed_once_however_many_ask() {
    let (mut app, target, _) = runtime("needle");
    let begun = find_for_test(&mut app, target, "needle".into());
    let asked = (0..8).map(|_| app.resume_current_find(target, true));
    let tasks = Task::batch(std::iter::once(begun).chain(asked.collect::<Vec<_>>()));
    assert_eq!(resumes(tasks), 1);

    let intent = app
        .chat_runtime_mut(target)
        .unwrap()
        .find_navigation
        .guard();
    drop(app.handle_chat_ui(Action::FindResume(target, intent)));
    let asked = (0..8).map(|_| app.resume_current_find(target, true));
    let tasks = Task::batch(asked.collect::<Vec<_>>());
    assert_eq!(
        resumes(tasks),
        1,
        "one that has come lets the next be asked for"
    );
}
/// A navigation refused the worker slot goes on when the slot is free, and
/// asks for nothing until then.
#[test]
fn a_navigation_without_a_slot_waits_for_it() {
    preparation::retirement_barrier();
    let (mut app, target, _) = runtime("needle");
    drop(find_for_test(&mut app, target, "needle".into()));
    let navigation = |app: &mut Cagents| {
        let runtime = app.chat_runtime_mut(target).unwrap();
        (
            runtime.find_navigation.guard(),
            runtime.find_navigation.waits_for_slot(),
        )
    };
    let (intent, waits) = navigation(&mut app);
    assert!(!waits);
    // The catalog is prepared first; the slot is for searching it.
    let mut task = app.handle_chat_ui(Action::FindResume(target, intent.clone()));
    let held = admit().unwrap();
    while let Some(mut stream) = iced::runtime::task::into_stream(task) {
        use iced::futures::StreamExt;
        let prepared = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                while let Some(effect) = stream.next().await {
                    if let iced::runtime::Action::Output(cosmic::Action::App(Message::ChatUi(
                        action @ (Action::SelectionPrepared(..) | Action::FindResume(..)),
                    ))) = effect
                    {
                        return Some(action);
                    }
                }
                None
            });
        let Some(prepared) = prepared else {
            break;
        };
        task = app.handle_chat_ui(prepared);
    }
    assert!(navigation(&mut app).1);
    drop(held);
    let task = app.handle_chat_ui(Action::FindAvailable);
    let reply = finish_indexing_for_test(&mut app, task);
    assert!(matches!(reply, Action::FindIndexed(..)));
    assert!(!navigation(&mut app).1);
}

/// Where Find goes for the match the reader is at: the block and the byte in it.
fn landing(app: &mut Cagents, target: Target) -> Option<(u64, usize)> {
    let intent = app
        .chat_runtime_mut(target)
        .unwrap()
        .find_navigation
        .guard();
    let task = app.resume_find_navigation(target, intent, false);
    let Action::FindIndexed(_, _, _, _, result) = finish_indexing_for_test(app, task) else {
        panic!("the catalog's reply")
    };
    let hit = result.unwrap().take().unwrap().unwrap()?;
    Some((hit.identity, hit.byte))
}

/// The reader's own message as the conversation shown now holds it.
fn asked(runtime: &Runtime) -> Arc<chat::Item> {
    raw_items(runtime)
        .iter()
        .find(|item| item.id == "sent" && item.role == chat::Role::User)
        .cloned()
        .expect("the message is shown")
}

/// A match in what a message quotes opens that quote; one in its question
/// opens the question. The quote the reader had open comes back.
#[test]
fn find_opens_the_quote_or_the_question_a_match_is_in() {
    let quote = |file: &str, code: &str| {
        format!("About {file}:3, in the staged changes:\n\n```diff\n{code}\n```\n\n")
    };
    let question = format!("{}I wonder.", "One line of a long question.\n".repeat(20));
    let sent = Arc::new(chat::Item {
        id: "sent".into(),
        role: chat::Role::User,
        content: ItemContent::Text {
            text: format!(
                "{}{}{question}",
                quote("src/a.rs", "+let apple = 1;"),
                quote("src/b.rs", " let fig = 1;\n-let pear = 2;")
            ),
            thinking: false,
            phase: Default::default(),
        },
        at: None,
        started_at: None,
    });
    let same_id = Arc::new(chat::Item {
        id: "sent".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: "echo ok".into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: None,
            output: "ok".into(),
        },
        at: None,
        started_at: None,
    });
    let mut earlier = (*sent).clone();
    earlier.id = "earlier".into();
    if let ItemContent::Text { text, .. } = &mut earlier.content {
        *text = "Check the status.".into();
    }
    let earlier = Arc::new(earlier);
    for (scope, items, child) in [
        ("the conversation", vec![sent.clone()], false),
        (
            "a row that shares its ID",
            vec![same_id.clone(), sent.clone()],
            false,
        ),
        (
            "a row of an earlier turn that shares its ID",
            vec![earlier, same_id, sent.clone()],
            false,
        ),
        ("a subagent", vec![sent.clone()], true),
    ] {
        let (mut app, target, handle) = runtime("unrelated");
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.generation += 1;
        if child {
            snapshot.subagents = vec![chat::Subagent {
                id: "child".into(),
                kind: "reviewer".into(),
                description: "Scoped child".into(),
                status: chat::ToolStatus::Succeeded,
                model: None,
                waiting: false,
                detail: String::new(),
                background: true,
                items,
            }];
        } else {
            snapshot.items = items;
        }
        handle.publish_snapshot_for_test(snapshot);
        app.chat_runtime_mut(target).unwrap().refresh();
        if child {
            drop(app.handle_chat_ui(Action::SelectSubagent(target, Some("child".into()))));
        }
        let runtime = app.chat_runtime_mut(target).unwrap();
        preparation::drain_fixture(runtime);
        let row = runtime.row_target(&asked(runtime));
        let press = |app: &mut Cagents, index| {
            let part = prompt::quote_part(index);
            drop(app.handle_chat_ui(Action::Unfold(target, row.clone(), part)));
        };
        let search = |app: &mut Cagents, query: &str| {
            drop(find_for_test(app, target, query.into()));
            let runtime = app.chat_runtime_mut(target).unwrap();
            preparation::drain_fixture(runtime);
            let sent = asked(runtime);
            (runtime.open_quote(&sent), runtime.row_expanded(&sent))
        };
        let block = |path: &[u32]| selection::logical_identity("sent", path);
        press(&mut app, 0);

        assert_eq!(search(&mut app, "pear"), (Some(1), false), "{scope}");
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert_eq!(runtime.find_matches.len(), 1, "{scope}");
        let lines = runtime.prepared_prompt(&asked(runtime)).unwrap().quotes[1]
            .code()
            .clone();
        let quoted = block(&prompt::quote_path(1));
        assert!(tool_uncapped(target, quoted, &lines), "{scope}");
        assert_eq!(
            landing(&mut app, target),
            Some((quoted, lines.find("pear").unwrap())),
            "{scope}"
        );

        // The reader's own quote is back for the next query.
        assert_eq!(search(&mut app, "wonder"), (Some(0), true), "{scope}");
        assert_eq!(
            landing(&mut app, target),
            Some((block(&[2]), question.find("wonder").unwrap())),
            "{scope}"
        );

        // The chip names what the lines are of: nothing has to open.
        assert_eq!(search(&mut app, "staged"), (Some(0), false), "{scope}");
        assert_eq!(search(&mut app, ""), (Some(0), false), "{scope}");

        // Folding what the search opened is the reader's choice.
        assert_eq!(search(&mut app, "pear"), (Some(1), false), "{scope}");
        press(&mut app, 1);
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert_eq!(runtime.open_quote(&asked(runtime)), None, "{scope}");
        assert_eq!(search(&mut app, ""), (None, false), "{scope}");
    }
}

/// Going to another match folds the quote the last one was in.
#[test]
fn stepping_from_a_match_in_a_quote_folds_it() {
    let (mut app, target, handle) = runtime("The apple is counted once.");
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    let mut sent = (*snapshot.items[0]).clone();
    sent.id = "sent".into();
    sent.role = chat::Role::User;
    if let ItemContent::Text { text, .. } = &mut sent.content {
        *text =
            "About src/a.rs:3, in the staged changes:\n\n```rs\nlet apple = 1;\n```\n\nWhy one?"
                .into();
    }
    snapshot.items.insert(0, Arc::new(sent));
    handle.publish_snapshot_for_test(snapshot);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.refresh();
    preparation::drain_fixture(runtime);
    drop(find_for_test(&mut app, target, "apple".into()));
    let mut landed = Vec::new();
    for _ in 0..4 {
        drop(step_for_test(&mut app, target, true));
        drop(settle_current_find_for_test(&mut app, target));
        let runtime = app.chat_runtime_mut(target).unwrap();
        let there = lands_on_for_test(runtime, "sent");
        assert_eq!(runtime.open_quote(&asked(runtime)), there.then_some(0));
        landed.push(there);
    }
    assert!(landed.contains(&true) && landed.contains(&false));
}

/// Opening a subagent and coming back each search what is shown then, though
/// nothing else happens in the chat.
#[test]
fn find_counts_the_matches_of_the_subagent_opened_and_of_the_chat_come_back_to() {
    preparation::retirement_barrier();
    let (mut app, target, handle) = runtime("unrelated");
    // More than is searched in place.
    let messages = |count: usize| -> Vec<_> {
        let snapshot = handle.snapshot();
        (0..count)
            .map(|index| {
                let mut item = (*snapshot.items[0]).clone();
                item.id = format!("item-{index}");
                if let ItemContent::Text { text, .. } = &mut item.content {
                    *text = format!("needle {index}");
                }
                Arc::new(item)
            })
            .collect()
    };
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.items = messages(20);
    snapshot.subagents = vec![chat::Subagent {
        id: "child".into(),
        kind: "reviewer".into(),
        description: "Scoped child".into(),
        status: chat::ToolStatus::Succeeded,
        model: None,
        waiting: false,
        detail: String::new(),
        background: true,
        items: messages(30),
    }];
    handle.publish_snapshot_for_test(snapshot);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.refresh();
    preparation::drain_fixture(runtime);
    drop(find_for_test(&mut app, target, "needle".into()));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.find_count(), "message 1 of 20");

    for (selected, found) in [(Some("child"), "30 messages"), (None, "20 messages")] {
        // The search before this one gives up its slot as it is dropped.
        preparation::retirement_barrier();
        let shown = app.handle_chat_ui(Action::SelectSubagent(target, selected.map(str::to_owned)));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert_eq!(runtime.find_count(), "Searching…");
        // Only what choosing the row asked for goes on.
        let reply = raw_reply(shown);
        drop(app.handle_chat_ui(reply));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert_eq!(runtime.find_count(), found, "{selected:?}");
    }
}

/// `answer`, and a question that holds the text once above it.
fn asked_and_answered(answer: &str) -> (Cagents, Target, Arc<ClientHandle>) {
    asked_before(&["Where is the needle?"], answer)
}
/// `answer`, and the `questions` above it. They are numbered upwards from it,
/// as Next goes through them, so that the last one is `question-0`.
fn asked_before(questions: &[&str], answer: &str) -> (Cagents, Target, Arc<ClientHandle>) {
    let (mut app, target, handle) = runtime(answer);
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    for (index, asked) in questions.iter().rev().enumerate() {
        let mut question = (*snapshot.items[0]).clone();
        question.id = format!("question-{index}");
        question.role = chat::Role::User;
        if let ItemContent::Text { text, .. } = &mut question.content {
            *text = (*asked).into();
        }
        snapshot.items.insert(0, Arc::new(question));
    }
    handle.publish_snapshot_for_test(snapshot);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.refresh();
    preparation::drain_fixture(runtime);
    (app, target, handle)
}
/// Adds `more` to the answer, as an agent does that is `busy` with it still
/// or has just ended it, and has the row they are at searched where it is due.
fn write_on(app: &mut Cagents, target: Target, handle: &ClientHandle, more: &str, busy: bool) {
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.busy = busy;
    if !more.is_empty() {
        let answer = snapshot.items.last_mut().unwrap();
        let mut longer = (**answer).clone();
        if let ItemContent::Text { text, .. } = &mut longer.content {
            text.push_str(more);
        }
        *answer = Arc::new(longer);
    }
    handle.publish_snapshot_for_test(snapshot);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.refresh();
    preparation::drain_fixture(runtime);
    preparation::retirement_barrier();
    let task = settle_current_find_for_test(app, target);
    let runtime = app.chat_runtime_mut(target).unwrap();
    if runtime.find_navigation.pending() {
        let reply = finish_indexing_for_test(app, task);
        drop(app.handle_chat_ui(reply));
    }
}
/// Presses Next, or Previous where `back`, as often as it says and before any
/// row is searched.
fn press(app: &mut Cagents, target: Target, presses: &[bool]) {
    for back in presses {
        drop(app.handle_chat_ui(Action::FindNext(target, *back)));
    }
}
/// The match the reader comes to: its item, its byte in the paragraph it is
/// in, and which it is of how many there. Presses that wait take them through
/// more than one row.
fn come_to(app: &mut Cagents, target: Target) -> (String, usize, Option<String>) {
    for _ in 0..8 {
        let runtime = app.chat_runtime_mut(target).unwrap();
        if let Some((item, _, byte)) = runtime.find_navigation.current_hit() {
            let here = runtime.find_here();
            let here = here.map(|(at, of)| format!("{at} of {of}"));
            return (item.to_owned(), byte, here);
        }
        preparation::drain_fixture(runtime);
        preparation::retirement_barrier();
        let task = app.resume_current_find(target, false);
        let reply = finish_indexing_for_test(app, task);
        drop(app.handle_chat_ui(reply));
    }
    panic!("the reader comes to a match");
}
fn place(item: &str, byte: usize, here: Option<&str>) -> (String, usize, Option<String>) {
    (item.to_owned(), byte, here.map(str::to_owned))
}

/// Next goes down through the matches of one message and on to the next, and
/// Previous back the same way, around both ends.
#[test]
fn find_goes_through_each_match_of_a_message_and_on_to_the_next() {
    let (mut app, target, _handle) = asked_and_answered("The needle.\n\nA needle and a needle.");
    drop(find_for_test(&mut app, target, "needle".into()));
    let first = place("source", 4, Some("1 of 3"));
    let second = place("source", 2, Some("2 of 3"));
    let third = place("source", 15, Some("3 of 3"));
    let question = place("question-0", 13, None);
    assert_eq!(come_to(&mut app, target), first);
    for (back, wanted, count) in [
        (false, &second, "2 of 3 in message 1 of 2"),
        (false, &third, "3 of 3 in message 1 of 2"),
        (false, &question, "message 2 of 2"),
        (false, &first, "1 of 3 in message 1 of 2"),
        (true, &question, "message 2 of 2"),
        (true, &third, "3 of 3 in message 1 of 2"),
        (true, &second, "2 of 3 in message 1 of 2"),
        (true, &first, "1 of 3 in message 1 of 2"),
    ] {
        press(&mut app, target, &[back]);
        assert_eq!(&come_to(&mut app, target), wanted);
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert_eq!(runtime.find_count(), count);
        let said = runtime.find_said().unwrap();
        assert!(said.starts_with(count), "{said}");
        let hit = runtime.find_navigation.pending.as_ref().unwrap();
        let hit = hit.hit.clone().unwrap();
        let found = [2..8, 15..21];
        let strong = quoted(target, (hit.identity, 0), &found);
        if wanted == &second {
            assert_eq!(strong, 0..1, "only the one they are at stands out");
        } else if wanted == &third {
            assert_eq!(strong, 1..2);
        }
    }
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.find_counted(false), "1/3 · 1/2");
    assert_eq!(
        runtime.find_count_tip(),
        "Match 1 of 3 in this message. 2 messages contain this text, newest first."
    );
}

/// However quickly Next and Previous are pressed, each goes one match on, and
/// one undoes the other.
#[test]
fn quick_presses_go_one_match_on_each() {
    let questions = ["Any needle?", "Is a needle this needle?"];
    let (mut app, target, _handle) = asked_before(&questions, "A needle and a needle.");
    drop(find_for_test(&mut app, target, "needle".into()));
    let first = place("source", 2, Some("1 of 2"));
    let last = place("source", 15, Some("2 of 2"));
    let next_first = place("question-0", 5, Some("1 of 2"));
    let next_last = place("question-0", 17, Some("2 of 2"));
    let oldest = place("question-1", 4, None);
    let (next, back) = (false, true);
    let cases: [(&[bool], _); 10] = [
        (&[next], &last),
        (&[next, next], &next_last),
        (&[back, back], &last),
        // On through a message that is not searched yet.
        (&[next, next, next], &oldest),
        (&[back, back, back], &last),
        (&[next, next, next, next], &first),
        (&[next, next, back], &last),
        (&[next, back], &last),
        (&[next, next, back], &next_first),
        (&[back, next, next, back], &next_first),
    ];
    for (presses, wanted) in cases {
        press(&mut app, target, presses);
        assert_eq!(&come_to(&mut app, target), wanted, "{presses:?}");
    }
}

/// While earlier messages are read for the next match, Previous takes back the
/// Next that waits for them, and does no more.
#[test]
fn a_press_back_takes_back_the_one_that_waits_for_earlier_messages() {
    use crate::chat::find::{Earlier, Found, Place, Start};
    let (mut app, target, _handle) = asked_and_answered("A needle and a needle.");
    drop(find_for_test(&mut app, target, "needle".into()));
    come_to(&mut app, target);
    press(&mut app, target, &[false, false]);
    let question = place("question-0", 13, None);
    assert_eq!(come_to(&mut app, target), question);
    let navigation = &mut app.chat_runtime_mut(target).unwrap().find_navigation;
    let ask = whole::Ask {
        from: Start::Newest,
        retry: false,
        after: Duration::ZERO,
    };
    let found = Found {
        matches: Vec::new(),
        start: 2,
        end: 0,
        next: Place::default(),
        known: None,
        newest: None,
        since: None,
        done: true,
        earlier: Earlier::Loading,
        words: true,
    };
    let answer = Some(Ok(Some(found)));
    navigation.whole.answer(1, 1, ask, answer, Instant::now());

    assert_eq!(navigation.press(false), 1, "the row holds no other");
    navigation.entry = Some(Within::First);
    navigation.whole.step(false);
    assert_eq!(navigation.whole.go(), None);
    assert!(navigation.whole.held().is_some());
    assert_eq!(navigation.press(true), 0);
    assert!(!navigation.whole.awaits(), "nothing is waited for");
    assert!(navigation.entry.is_none());
    assert_eq!(navigation.steps, 0, "they stay at their match");
    assert_eq!(navigation.whole.current().unwrap().item, "question-0");
}

/// The next match can be far down a message, in text that is not drawn yet.
#[test]
fn find_goes_to_a_match_far_below_the_first_in_a_message() {
    let between = "And so on, at some length.\n\n".repeat(400);
    let end = "Here is the needle at the end.";
    let (mut app, target, _handle) = asked_and_answered(&format!("The needle.\n\n{between}{end}"));
    drop(find_for_test(&mut app, target, "needle".into()));
    assert_eq!(
        come_to(&mut app, target),
        place("source", 4, Some("1 of 2"))
    );
    press(&mut app, target, &[false]);
    assert_eq!(
        come_to(&mut app, target),
        place("source", 12, Some("2 of 2"))
    );
    let runtime = app.chat_runtime_mut(target).unwrap();
    let (_, identity, _) = runtime.find_navigation.current_hit().unwrap();
    let (catalog, _) = runtime.selection_document();
    assert_eq!(catalog.text(identity).as_deref(), Some(end));
}

/// What an agent adds to the message the reader is in leaves them at their
/// match, and is counted once it has all been written.
#[test]
fn text_added_to_a_message_leaves_the_reader_at_their_match() {
    let (mut app, target, handle) = asked_and_answered("A needle and a needle");
    drop(find_for_test(&mut app, target, "needle".into()));
    assert_eq!(
        come_to(&mut app, target),
        place("source", 2, Some("1 of 2"))
    );
    press(&mut app, target, &[false]);
    let second = place("source", 15, Some("2 of 2"));
    assert_eq!(come_to(&mut app, target), second);

    // While they are still on the way to it.
    write_on(&mut app, target, &handle, " and a needle", false);
    let second = place("source", 15, Some("2 of 3"));
    assert_eq!(come_to(&mut app, target), second);

    // Once they are there, nothing moves them.
    let navigation = &mut app.chat_runtime_mut(target).unwrap().find_navigation;
    navigation.land_for_test();
    let count = |app: &Cagents| app.chat_runtime(target).unwrap().find_count();
    write_on(&mut app, target, &handle, " and a needle", true);
    assert!(!app.chat_runtime(target).unwrap().find_navigation.pending());
    assert_eq!(count(&app), "2 of 3+ in message 1 of 2");
    let was = app.chat_runtime(target).unwrap().find_navigation.moves();

    // The answer has ended, and nobody pressed anything.
    write_on(&mut app, target, &handle, "", false);
    let navigation = &app.chat_runtime(target).unwrap().find_navigation;
    assert!(!navigation.pending(), "it brings them nowhere");
    assert_eq!(navigation.moves(), was);
    assert_eq!(count(&app), "2 of 4 in message 1 of 2");
    for (byte, here) in [(28, "3 of 4"), (41, "4 of 4")] {
        press(&mut app, target, &[false]);
        assert_eq!(come_to(&mut app, target), place("source", byte, Some(here)));
    }

    // Text that holds no other sends them on to the next message.
    write_on(&mut app, target, &handle, " and no more", false);
    press(&mut app, target, &[false]);
    assert_eq!(come_to(&mut app, target), place("question-0", 13, None));
}

/// Text that arrives before a press is carried out has it carried out in what
/// the message holds then.
#[test]
fn presses_while_text_arrives_are_all_carried_out() {
    let (mut app, target, handle) = asked_and_answered("A needle and a needle");
    drop(find_for_test(&mut app, target, "needle".into()));
    come_to(&mut app, target);
    press(&mut app, target, &[false]);
    write_on(&mut app, target, &handle, " and a needle", false);
    press(&mut app, target, &[false]);
    let third = place("source", 28, Some("3 of 3"));
    assert_eq!(come_to(&mut app, target), third);

    // In a message they have only just come to as well.
    press(&mut app, target, &[false, false, false]);
    write_on(&mut app, target, &handle, " and a needle", false);
    press(&mut app, target, &[false]);
    let third = place("source", 28, Some("3 of 4"));
    assert_eq!(come_to(&mut app, target), third);
}

/// A message come to by stepping is gone through from its first match, or
/// back from its last. One taken from the list opens at what its row quotes.
#[test]
fn several_words_are_stepped_through_from_the_first_match() {
    let between = "And so on, at some length.\n\n".repeat(60);
    let answer = format!("A linker is new.\n\n{between}The linker ran out of memory.");
    let (mut app, target, _handle) = asked_before(&["Is it memory or the linker?"], &answer);
    drop(find_for_test(&mut app, target, "memory linker".into()));
    let first = place("source", 2, Some("1 of 3"));
    let said = place("source", 4, Some("2 of 3"));
    let last = place("source", 22, Some("3 of 3"));
    let question = place("question-0", 6, Some("1 of 2"));
    let question_last = place("question-0", 20, Some("2 of 2"));
    assert_eq!(come_to(&mut app, target), said, "the first landing");
    let step = |back| Action::FindNext(target, back);
    for (action, wanted) in [
        (step(false), &last),
        (step(false), &question),
        (step(true), &last),
        (step(false), &question),
        (step(false), &question_last),
        (step(false), &first),
        (step(true), &question_last),
        (Action::FindChoose(target, "source".into()), &said),
    ] {
        drop(app.handle_chat_ui(action));
        assert_eq!(&come_to(&mut app, target), wanted);
    }
}

/// What Find opened for a match stays as it is while the reader steps to
/// another in the same message, with nothing folded and opened again.
#[test]
fn stepping_within_a_message_leaves_what_find_opened_open() {
    let (mut app, target, handle) = runtime("Counted once.");
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    let mut sent = (*snapshot.items[0]).clone();
    sent.id = "sent".into();
    sent.role = chat::Role::User;
    if let ItemContent::Text { text, .. } = &mut sent.content {
        *text = "About src/a.rs:3, in the staged changes:\n\n\
                 ```rs\nlet apple = apple;\n```\n\nWhy one?"
            .into();
    }
    snapshot.items.insert(0, Arc::new(sent));
    handle.publish_snapshot_for_test(snapshot);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.refresh();
    preparation::drain_fixture(runtime);
    drop(find_for_test(&mut app, target, "apple".into()));
    assert_eq!(come_to(&mut app, target).2.as_deref(), Some("1 of 2"));
    let opened = |app: &Cagents| {
        let runtime = app.chat_runtime(target).unwrap();
        assert_eq!(runtime.open_quote(&asked(runtime)), Some(0));
        (
            runtime.expanded.stamp(),
            runtime.unfolded.stamp(),
            runtime.opened.stamp(),
        )
    };
    let was = opened(&app);
    press(&mut app, target, &[false]);
    assert_eq!(opened(&app), was);
    assert_eq!(come_to(&mut app, target).2.as_deref(), Some("2 of 2"));
    assert_eq!(opened(&app), was);
}

/// A row of the list leads to the first match of its message, and the next
/// one is that message's second. The arrow keys pass the others by.
#[test]
fn find_goes_on_from_the_row_taken_from_the_list() {
    let (mut app, target, _handle) = asked_and_answered("A needle and a needle.");
    drop(find_for_test(&mut app, target, "needle".into()));
    let first = place("source", 2, Some("1 of 2"));
    let second = place("source", 15, Some("2 of 2"));
    let question = place("question-0", 13, None);
    assert_eq!(come_to(&mut app, target), first);
    let next = || Action::FindNext(target, false);
    let choose = |item: &str| Action::FindChoose(target, item.to_owned());
    for (press, wanted) in [
        (next(), &second),
        (choose("source"), &first),
        (next(), &second),
        (choose("question-0"), &question),
        (next(), &first),
        (Action::FindArrow(target, false), &question),
        (Action::FindArrow(target, true), &first),
    ] {
        drop(app.handle_chat_ui(press));
        assert_eq!(&come_to(&mut app, target), wanted);
    }
}

/// Rapid keystrokes echo immediately in the Find bar without running a search
/// or rebuilding transcript highlights until the debounce fires, while stale
/// debounce epochs are ignored, clearing commits at once, and Enter flushes
/// directly to the first match (#1149).
#[test]
fn find_input_debounces_keystrokes_and_flushes_on_clear_or_enter() {
    let (mut app, target, _handle) = asked_and_answered("A needle and a needle.");
    drop(app.open_find(target));

    let initial_revision = render_revision(target);
    let first_wait = app.handle_chat_ui(Action::FindInput(target, "n".into()));
    assert!(iced::runtime::task::into_stream(first_wait).is_some());
    let first_epoch = app
        .chat_runtime(target)
        .unwrap()
        .find_navigation
        .typing_epoch;

    let runtime = app.chat_runtime(target).unwrap();
    assert_eq!(runtime.find_input_text(), Some("n"));
    assert_eq!(runtime.find.as_deref(), Some(""));
    assert_eq!(runtime.find_count(), "Searching…");
    assert_eq!(render_revision(target), initial_revision);

    // A second keystroke advances the epoch; an older epoch completion is a no-op.
    let _second_wait = app.handle_chat_ui(Action::FindInput(target, "needle".into()));
    let second_epoch = app
        .chat_runtime(target)
        .unwrap()
        .find_navigation
        .typing_epoch;
    assert_ne!(second_epoch, first_epoch);
    drop(app.handle_chat_ui(Action::FindDebounced(target, first_epoch)));
    assert_eq!(
        app.chat_runtime(target).unwrap().find.as_deref(),
        Some(""),
        "stale debounce epoch must not commit an earlier prefix"
    );

    // The latest epoch commits the drafted query and runs the search.
    let committed = app.handle_chat_ui(Action::FindDebounced(target, second_epoch));
    drop(finish_raw_find_for_test(&mut app, target, committed));
    assert_eq!(
        app.chat_runtime(target).unwrap().find.as_deref(),
        Some("needle")
    );
    assert_eq!(
        come_to(&mut app, target),
        place("source", 2, Some("1 of 2"))
    );
    let active_revision = render_revision(target);
    assert_ne!(active_revision, initial_revision);

    // Typing a new draft leaves highlight revision untouched until debounce.
    let _draft_wait = app.handle_chat_ui(Action::FindInput(target, "needle!".into()));
    assert_eq!(render_revision(target), active_revision);
    assert_eq!(app.chat_runtime(target).unwrap().find_count(), "Searching…");
    assert_eq!(
        app.chat_runtime(target).unwrap().find_count_tip(),
        "Messages that contain this text"
    );

    // Clearing to empty commits immediately without waiting for debounce.
    drop(app.handle_chat_ui(Action::FindInput(target, String::new())));
    let runtime = app.chat_runtime(target).unwrap();
    assert_eq!(runtime.find.as_deref(), Some(""));
    assert_eq!(runtime.find_input_text(), Some(""));
    assert!(runtime.find_navigation.draft.is_none());

    // Pressing Enter while a draft is pending flushes immediately to match 1
    // (closing an open list) instead of skipping ahead to match 2.
    app.chat_runtime_mut(target).unwrap().find_navigation.list = List::Open;
    let _third_wait = app.handle_chat_ui(Action::FindInput(target, "needle".into()));
    assert_eq!(app.chat_runtime(target).unwrap().find.as_deref(), Some(""));
    let entered = app.handle_chat_ui(Action::FindEnter(target));
    drop(finish_raw_find_for_test(&mut app, target, entered));
    let runtime = app.chat_runtime(target).unwrap();
    assert_eq!(runtime.find.as_deref(), Some("needle"));
    assert_eq!(runtime.find_navigation.list, List::Taken);
    assert_eq!(
        come_to(&mut app, target),
        place("source", 2, Some("1 of 2"))
    );

    // Closing Find while a new draft is pending remembers the drafted text.
    let _fourth_wait = app.handle_chat_ui(Action::FindInput(target, "remembered".into()));
    app.chat_runtime_mut(target).unwrap().close_find();
    assert_eq!(
        app.chat_runtime(target).unwrap().find_navigation.last,
        "remembered"
    );
}

/// So many messages that hold "needle", more than 16 of which are searched off
/// the UI thread.
fn needles(handle: &ClientHandle, count: usize) -> Vec<Arc<chat::Item>> {
    let snapshot = handle.snapshot();
    (0..count)
        .map(|index| {
            let mut item = (*snapshot.items[0]).clone();
            item.id = format!("item-{index}");
            if let ItemContent::Text { text, .. } = &mut item.content {
                *text = format!("needle {index}");
            }
            Arc::new(item)
        })
        .collect()
}

/// A chat with 20 matches for "needle", the newest in "item-19".
fn searchable() -> (Cagents, Target, Arc<ClientHandle>) {
    preparation::retirement_barrier();
    let (mut app, target, handle) = runtime("unrelated");
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.items = needles(&handle, 20);
    handle.publish_snapshot_for_test(snapshot);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.refresh();
    preparation::drain_fixture(runtime);
    (app, target, handle)
}

/// A wheel over the transcript, which only its widget hears.
fn wheel_away(app: &mut Cagents, target: Target) {
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.find_navigation.guard().cancel();
}

/// Someone who scrolls before the search is done reads on where they are, and
/// what they ask for next starts from there.
#[test]
fn a_search_moves_nobody_who_scrolled_since_they_asked() {
    let (mut app, target, _handle) = searchable();
    let typed = app.handle_chat_ui(Action::Find(target, "needle".into()));
    wheel_away(&mut app, target);
    drop(finish_raw_find_for_test(&mut app, target, typed));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.find_count(), "20 messages");
    assert!(!runtime.find_navigation.pending());

    drop(step_for_test(&mut app, target, false));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.find_count(), "message 1 of 20");
    assert!(lands_on_for_test(runtime, "item-19"));

    // Arrow keys also take back navigation after scrolling away.
    wheel_away(&mut app, target);
    drop(app.handle_chat_ui(Action::FindArrow(target, false)));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert!(lands_on_for_test(runtime, "item-18"));

    // The next search starts from where they are, not from that match.
    wheel_away(&mut app, target);
    let typed = app.handle_chat_ui(Action::Find(target, "needle 1".into()));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert!(runtime.find_navigation.whole.needs_origin());
    drop(finish_raw_find_for_test(&mut app, target, typed));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert!(lands_on_for_test(runtime, "item-19"));

    // Neither does scrolling before Find is opened again hold it back.
    wheel_away(&mut app, target);
    drop(app.handle_chat_ui(Action::CloseFind(target)));
    drop(open_for_test(&mut app, target));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert!(!runtime.find_navigation.pending());
    drop(find_for_test(&mut app, target, "needle".into()));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert!(lands_on_for_test(runtime, "item-19"));
}

/// A chat hidden before the reader comes to their match brings them there once
/// it is shown again, unless they had gone elsewhere.
#[test]
fn a_chat_shown_again_goes_on_to_the_match_it_was_going_to() {
    for (resized, scrolled) in [(false, false), (true, false), (false, true)] {
        let (mut app, target, _handle) = searchable();
        drop(find_for_test(&mut app, target, "needle".into()));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert!(lands_on_for_test(runtime, "item-19"));
        if resized {
            runtime.find_navigation.guard().outdate();
        }
        if scrolled {
            wheel_away(&mut app, target);
        }
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.set_visible(false).unwrap();
        assert!(!runtime.find_navigation.pending());
        runtime.set_visible(true).unwrap();
        preparation::drain_fixture(runtime);
        drop(settle_current_find_for_test(&mut app, target));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert_eq!(runtime.find_count(), "message 1 of 20");
        assert_eq!(lands_on_for_test(runtime, "item-19"), !scrolled);
    }
}

/// If the match a scrolled reader left disappears and gives way to its
/// neighbour, resuming Find still steps cleanly through the neighbour's
/// matches instead of staying on the vanished row.
#[test]
fn a_vanished_match_while_scrolled_keeps_stepping_through_its_neighbour() {
    let (mut app, target, handle) =
        asked_before(&["Is a needle this needle?"], "A needle and a needle.");
    drop(app.open_find(target));
    drop(find_for_test(&mut app, target, "needle".into()));
    assert_eq!(
        come_to(&mut app, target),
        place("source", 2, Some("1 of 2"))
    );

    wheel_away(&mut app, target);
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    for item in &mut snapshot.items {
        if item.id == "source" {
            let mut updated = (**item).clone();
            if let ItemContent::Text { text, .. } = &mut updated.content {
                *text = "No match here.".into();
            }
            *item = Arc::new(updated);
        }
    }
    handle.publish_snapshot_for_test(snapshot);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.refresh();
    preparation::drain_fixture(runtime);
    drop(settle_current_find_for_test(&mut app, target));
    assert!(!app.chat_runtime(target).unwrap().find_navigation.pending());

    drop(app.handle_chat_ui(Action::FindEnter(target)));
    assert_eq!(
        come_to(&mut app, target),
        place("question-0", 5, Some("1 of 2"))
    );
    press(&mut app, target, &[false]);
    assert_eq!(
        come_to(&mut app, target),
        place("question-0", 17, Some("2 of 2"))
    );
}

fn find_capable_handle(
    session: chat::Session,
    snapshot: Snapshot,
    on_find: impl Fn(chat::find::Request) -> Option<chat::find::Found> + Send + 'static,
) -> (Arc<ClientHandle>, std::thread::JoinHandle<()>) {
    use crate::terminal_ipc::{
        ClientEnvelope, ClientRequest, FrameCodec, MAX_FRAME_BYTES, PROTOCOL_VERSION,
        ServerEnvelope, ServerMessage, ServerResponse,
        capabilities::{Capabilities, Capability},
        named::{ChatFind, ChatFindReply, Frame, NamedEnvelope, Operation as _},
    };
    use std::os::unix::net::UnixStream;

    let (client, mut server) = UnixStream::pair().unwrap();
    let proof = session.proof.clone().expect("fixture proof");
    let attached_session = session.clone();
    let thread = std::thread::spawn(move || {
        let timeout = Some(Duration::from_secs(5));
        server.set_read_timeout(timeout).unwrap();
        server.set_write_timeout(timeout).unwrap();
        let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
        let connect: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(connect.request, ClientRequest::Connect { .. }));
        codec
            .write(
                &mut server,
                &Capabilities::only(Capability::ChatFind).with_frame(ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(connect.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: proof.clone(),
                            resumed: Vec::new(),
                        },
                    },
                }),
            )
            .unwrap();
        let start = loop {
            let envelope: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            match envelope.request {
                ClientRequest::ChatReadExitedQueue { source, .. } => {
                    codec
                        .write(
                            &mut server,
                            &ServerEnvelope {
                                version: PROTOCOL_VERSION,
                                request_id: Some(envelope.request_id),
                                proof: proof.clone(),
                                message: ServerMessage::Response {
                                    response: ServerResponse::ChatExitedQueue {
                                        source: source.id,
                                        queued: None,
                                    },
                                },
                            },
                        )
                        .unwrap();
                }
                ClientRequest::ChatStart { .. } => break envelope,
                other => panic!("unexpected startup request: {other:?}"),
            }
        };
        codec
            .write(
                &mut server,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(start.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::ChatAttached {
                            session: attached_session,
                            snapshot,
                        },
                    },
                },
            )
            .unwrap();
        loop {
            match codec.read_decoding::<Frame<ClientEnvelope>>(&mut server, Frame::decode) {
                Ok(Some(Frame::Baseline(ClientEnvelope {
                    request_id,
                    request: ClientRequest::ChatRead { chat_id, .. },
                    ..
                }))) => {
                    if codec
                        .write(
                            &mut server,
                            &ServerEnvelope {
                                version: PROTOCOL_VERSION,
                                request_id: Some(request_id),
                                proof: proof.clone(),
                                message: ServerMessage::Response {
                                    response: ServerResponse::ChatSnapshot {
                                        chat_id,
                                        snapshot: None,
                                    },
                                },
                            },
                        )
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(Some(Frame::Baseline(ClientEnvelope { request_id, .. }))) => {
                    if codec
                        .write(
                            &mut server,
                            &ServerEnvelope {
                                version: PROTOCOL_VERSION,
                                request_id: Some(request_id),
                                proof: proof.clone(),
                                message: ServerMessage::Response {
                                    response: ServerResponse::Accepted,
                                },
                            },
                        )
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(Some(Frame::Named(envelope))) => {
                    let ChatFind(request) = envelope.decode_payload::<ChatFind>().unwrap();
                    let found = on_find(request);
                    let reply = NamedEnvelope::new(
                        PROTOCOL_VERSION,
                        envelope.request_id,
                        proof.clone(),
                        ChatFind::CAPABILITY,
                        ChatFindReply(found),
                    )
                    .unwrap();
                    if codec.write(&mut server, &reply.wire()).is_err() {
                        break;
                    }
                }
                Ok(None) | Err(_) => break,
            }
        }
    });
    let handle = Arc::new(ClientHandle::fixture_start_on(client, session, |_| {}).unwrap());
    assert!(handle.finds(), "fixture handle negotiated ChatFind");
    (handle, thread)
}

fn take_find_whole(task: Task<Message>) -> Action {
    use iced::futures::StreamExt;

    let mut stream = iced::runtime::task::into_stream(task).expect("whole-chat find task");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(effect) = stream.next().await {
                    if let iced::runtime::Action::Output(cosmic::Action::App(Message::ChatUi(
                        action @ Action::FindWhole(..),
                    ))) = effect
                    {
                        return action;
                    }
                }
                panic!("whole-chat find task returned no Action::FindWhole")
            })
            .await
            .expect("whole-chat find task timed out")
        })
}

fn earlier_match(item: &str) -> chat::find::Found {
    chat::find::Found {
        matches: vec![chat::find::Match {
            item: item.into(),
            index: 0,
            ..chat::find::Match::default()
        }],
        start: 2,
        end: 0,
        next: chat::find::Place::default(),
        known: None,
        newest: None,
        since: None,
        done: true,
        earlier: chat::find::Earlier::None,
        words: false,
    }
}

/// Resuming a saved Claude chat while whole-conversation Find is in flight
/// retires the old target's Find request, restarts Find on the live handle,
/// ignores the stale reply, and keeps subsequent queries working.
#[test]
fn resuming_saved_chat_while_find_whole_is_in_flight_restarts_find_cleanly() {
    use crate::app::chat_ui::tests::{chat_runtime, live_app_for, presentation_text};

    let setup_saved = || {
        let (mut app, card, _) = live_app_for(Provider::Claude, Some("saved-claude-find"));
        app.workspace.resize_viewport(1_600.0);
        assert_eq!(
            app.workspace.visibility(card),
            Some(VisibilityClass::Visible)
        );
        let mut source = chat_runtime(&app, card).session.clone();
        source.native_continuity = chat::NativeContinuity::ReconnectOnly;
        source.terminal = None;
        app.replace_chat_conversation(card, source.clone());
        let saved_snapshot = Snapshot {
            session_id: source.launch.session_id.clone(),
            exited: true,
            has_earlier: true,
            history_loading: true,
            history: chat::HistoryExtent {
                before: 1,
                ..Default::default()
            },
            read_only_reason: Some(chat::ReadOnlyReason::NOT_STARTED.into()),
            items: vec![presentation_text("window-0", "recent message")],
            ..Default::default()
        };
        let (old_handle, old_server) =
            find_capable_handle(source.clone(), saved_snapshot.clone(), |_| {
                Some(earlier_match("stale-needle"))
            });
        let t1 = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(t1).unwrap();
        runtime.session = source.clone();
        runtime.connection = Connection::Live(old_handle);
        runtime.snapshot = Arc::new(saved_snapshot);
        runtime.show(true);
        preparation::drain_fixture(runtime);
        (app, card, t1, source, old_server)
    };
    let live_reply = |request: chat::find::Request| match request.query.as_str() {
        "needle" => Some(earlier_match("earlier-needle")),
        "second" => Some(earlier_match("earlier-second")),
        _ => None,
    };

    // Case 1: Action::FindWhole(t1, ...) is in flight (waits == false) when Resume succeeds.
    let (mut app, card, t1, source, old_server) = setup_saved();
    drop(app.open_find(t1));
    let old_find_task = app.find_typed(t1, "needle".into());
    assert!(chat_runtime(&app, card).find_navigation.whole.has_asked());

    drop(app.handle_chat_ui(Action::ResumeSaved(t1)));
    let attempt = app
        .chat_ui
        .attempt(card)
        .expect("resume starts while Find searches saved history");
    assert_eq!(attempt.intent, chat::Intent::Start);
    let t2 = attempt.target;
    assert_ne!(t2, t1);

    let live_snapshot = Snapshot {
        ready: true,
        session_id: source.launch.session_id.clone(),
        has_earlier: true,
        history: chat::HistoryExtent {
            before: 1,
            ..Default::default()
        },
        items: vec![presentation_text("window-0", "recent message")],
        ..Default::default()
    };
    let (live_handle, live_server) = find_capable_handle(source, live_snapshot, live_reply);
    let ready_task = app.handle_chat_ui(Action::Ready(
        t2,
        super::super::Ready(Arc::new(Mutex::new(Some(Ok(live_handle))))),
    ));
    assert_eq!(chat_runtime(&app, card).target, t2);
    assert!(
        chat_runtime(&app, card).find_navigation.whole.has_asked(),
        "handle_chat_ready restarts whole-chat Find on the new handle"
    );

    // Deliver the stale Action::FindWhole(t1, ...) after retarget; it must be ignored.
    let stale_find = take_find_whole(old_find_task);
    assert!(matches!(stale_find, Action::FindWhole(target, ..) if target == t1));
    drop(app.handle_chat_ui(stale_find));
    assert!(chat_runtime(&app, card).find_navigation.whole.has_asked());

    // The restarted Find on t2 settles with matches and clears `asked`.
    let resumed_find = take_find_whole(ready_task);
    assert!(matches!(resumed_find, Action::FindWhole(target, ..) if target == t2));
    drop(app.handle_chat_ui(resumed_find));
    drop(app.handle_chat_ui(Action::FindFrom(t2, None)));
    let runtime = chat_runtime(&app, card);
    assert!(!runtime.find_navigation.whole.has_asked());
    assert!(runtime.find_navigation.whole.settled());
    assert_eq!(runtime.find_navigation.whole.len(), 1);
    assert_eq!(
        runtime
            .find_navigation
            .whole
            .current()
            .map(|hit| hit.item.as_str()),
        Some("earlier-needle")
    );

    // A subsequent Find query on t2 must also run cleanly.
    let next_task = app.find_typed(t2, "second".into());
    assert!(chat_runtime(&app, card).find_navigation.whole.has_asked());
    let next_find = take_find_whole(next_task);
    assert!(matches!(next_find, Action::FindWhole(target, ..) if target == t2));
    drop(app.handle_chat_ui(next_find));
    drop(app.handle_chat_ui(Action::FindFrom(t2, None)));
    let runtime = chat_runtime(&app, card);
    assert!(!runtime.find_navigation.whole.has_asked());
    assert!(runtime.find_navigation.whole.settled());
    assert_eq!(runtime.find_navigation.whole.len(), 1);
    assert_eq!(
        runtime
            .find_navigation
            .whole
            .current()
            .map(|hit| hit.item.as_str()),
        Some("earlier-second")
    );
    drop(app);
    old_server.join().unwrap();
    live_server.join().unwrap();

    // Case 2: A debounced Find draft waiting when Resume finishes flushes onto t2.
    let (mut app, card, t1, source, old_server) = setup_saved();
    drop(app.open_find(t1));
    let _wait = app.handle_chat_ui(Action::FindInput(t1, "needle".into()));
    assert_eq!(
        chat_runtime(&app, card).find_navigation.draft.as_deref(),
        Some("needle")
    );
    assert!(chat_runtime(&app, card).find_navigation.typing.is_some());

    drop(app.handle_chat_ui(Action::ResumeSaved(t1)));
    let t2 = app.chat_ui.attempt(card).unwrap().target;
    let live_snapshot = Snapshot {
        ready: true,
        session_id: source.launch.session_id.clone(),
        has_earlier: true,
        history: chat::HistoryExtent {
            before: 1,
            ..Default::default()
        },
        items: vec![presentation_text("window-0", "recent message")],
        ..Default::default()
    };
    let (live_handle, live_server) = find_capable_handle(source, live_snapshot, live_reply);
    let ready_task = app.handle_chat_ui(Action::Ready(
        t2,
        super::super::Ready(Arc::new(Mutex::new(Some(Ok(live_handle))))),
    ));
    let runtime = chat_runtime(&app, card);
    assert_eq!(runtime.find_navigation.draft, None);
    assert_eq!(runtime.find.as_deref(), Some("needle"));
    assert!(runtime.find_navigation.whole.has_asked());

    let resumed_find = take_find_whole(ready_task);
    assert!(matches!(resumed_find, Action::FindWhole(target, ..) if target == t2));
    drop(app.handle_chat_ui(resumed_find));
    drop(app.handle_chat_ui(Action::FindFrom(t2, None)));
    let runtime = chat_runtime(&app, card);
    assert!(!runtime.find_navigation.whole.has_asked());
    assert!(runtime.find_navigation.whole.settled());
    assert_eq!(runtime.find_navigation.whole.len(), 1);
    assert_eq!(
        runtime
            .find_navigation
            .whole
            .current()
            .map(|hit| hit.item.as_str()),
        Some("earlier-needle")
    );
    drop(app);
    old_server.join().unwrap();
    live_server.join().unwrap();
}
