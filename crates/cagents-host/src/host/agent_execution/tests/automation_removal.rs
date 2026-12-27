//! Removing a finished schedule must not require a process from a prior boot.
use super::*;
use crate::agent_execution::ResultSummary;
use uuid::Uuid;

#[test]
fn removal_retires_only_completed_missing_providers_from_a_proven_previous_boot() {
    if isolated("host::agent_execution::tests::automation_removal::removal_retires_only_completed_missing_providers_from_a_proven_previous_boot").is_some() {
        return;
    }
    for case in 0..9 {
        let (host, request, path) = fixture();
        let automation = automation_fixture(&host, &request);
        let accepted = claim_fixture(&host, &automation);
        let Destination::New(spec) = &request.destination else {
            unreachable!()
        };
        let mut proof = host.lock().unwrap().proof().clone();
        if case != 1 {
            proof.boot_id = "previous-kernel-boot".into();
        }
        if case == 2 {
            proof.host_incarnation = "".into();
        }
        let source = chat::Session {
            id: crate::model::TerminalId::new(),
            launch: chat::Launch {
                provider: spec.provider,
                recipe: crate::model::LaunchRecipe {
                    program: "fixture-provider-never-started".into(),
                    arguments: vec![],
                    working_directory: spec.target.directory.clone(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some(Uuid::new_v4().to_string()),
                draft_model: None,
            },
            native_continuity: Default::default(),
            proof: (case != 3).then_some(proof),
            terminal: None,
            owned_codex_listener: None,
        };
        let store = registry(&host).unwrap();
        let (run, firing) = {
            let mut store = store.lock().unwrap();
            let agent = store
                .bind_agent(accepted.agent.id, None, HostedSession::Chat(source.clone()))
                .unwrap();
            store
                .fresh_agent_authority(&HostedSession::Chat(source.clone()))
                .unwrap();
            let run = store
                .update_agent_run(
                    accepted.run.id,
                    accepted.run.revision,
                    Update::Started {
                        provider_key: "saved-turn".into(),
                    },
                    100,
                )
                .unwrap();
            if case == 4 {
                (run, None)
            } else {
                let run = store
                    .update_agent_run(
                        run.id,
                        run.revision,
                        Update::Finished {
                            state: if case == 5 {
                                State::Interrupted
                            } else {
                                State::Succeeded
                            },
                            result: ResultSummary {
                                text: "Saved result".into(),
                                ..Default::default()
                            },
                        },
                        200,
                    )
                    .unwrap();
                let firing = store
                    .reconcile_automation_run(run.id, 200)
                    .unwrap()
                    .unwrap();
                if case != 5 {
                    store
                        .finish_automation_release(firing.id, &agent, 200)
                        .unwrap();
                }
                (run, Some(firing.id))
            }
        };
        if case == 6 {
            host.lock()
                .unwrap()
                .chat_spawning
                .insert(source.id, source.clone());
        }
        if case == 7 {
            host.lock().unwrap().reserve_spawn(source.id).unwrap();
        }
        if case == 8 {
            let agent = store.lock().unwrap().agent(accepted.agent.id).unwrap();
            let mut scheduler = store.lock().unwrap().execution_connection().unwrap();
            let next = scheduler
                .claim_automation(
                    automation.id,
                    automation.execution_revision,
                    None,
                    crate::automations::Trigger::Manual {
                        request: Uuid::new_v4(),
                    },
                    None,
                    true,
                    None,
                    300,
                )
                .unwrap()
                .accepted
                .unwrap();
            assert_eq!(next.agent.id, agent.id);
            // The cleanup snapshot preceded this acceptance on another WAL
            // connection. A local mutex cannot authorize its cancellation.
            assert!(
                store
                    .lock()
                    .unwrap()
                    .settle_historical_automation(&agent, &run, 400, false)
                    .is_err()
            );
            assert_eq!(scheduler.agent_run(next.run.id).unwrap(), next.run);
            assert!(!scheduler.agent(agent.id).unwrap().closed);
        }
        let remove = crate::automations::Request::Remove {
            id: automation.id,
            revision: automation.revision,
        };
        let result = if case == 0 {
            // Keep the retirement transaction waiting while a concurrent client
            // lists inventory. This is an actual WAL writer, not a test hook.
            let mut writer = rusqlite::Connection::open(&path).unwrap();
            let transaction = writer
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            let removing = host.clone();
            let worker = std::thread::spawn(move || {
                crate::host::automations::service::process_under_control(
                    &removing,
                    Authority::default(),
                    remove,
                )
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            let reserved = loop {
                if host.lock().unwrap().chat_spawning.contains_key(&source.id) {
                    break true;
                }
                if worker.is_finished() || Instant::now() >= deadline {
                    break false;
                }
                std::thread::sleep(Duration::from_millis(1));
            };
            // Genuine pending recovery can retain an old proof too. It must
            // remain visible; only the exact cleanup reservation is private.
            let mut pending = source.clone();
            pending.id = crate::model::TerminalId::new();
            pending.launch.session_id = Some(Uuid::new_v4().to_string());
            let current_proof = {
                let mut state = host.lock().unwrap();
                state.chat_spawning.insert(pending.id, pending.clone());
                state.proof().clone()
            };
            let inventory =
                crate::host::chat::process(&host, 2, crate::terminal_ipc::ClientRequest::ChatList);
            let capacity = crate::host::chat::capacity::status(&host);
            let duplicate_start_refused = host.lock().unwrap().reserve_spawn(source.id).is_err();
            host.lock().unwrap().chat_spawning.remove(&pending.id);
            // Always release the writer and join before assertions, including
            // the expected pre-fix failure, so no blocked worker is abandoned.
            transaction.rollback().unwrap();
            let result = worker.join().unwrap();
            assert!(reserved, "removal never reached its in-flight reservation");
            assert!(
                duplicate_start_refused,
                "cleanup must retain admission custody"
            );
            let crate::terminal_ipc::ServerResponse::ChatListed { sessions } = inventory.unwrap()
            else {
                panic!("expected chat inventory");
            };
            assert!(
                !sessions.iter().any(|session| session.id == source.id),
                "historical cleanup must not publish a current attachment: {sessions:?}"
            );
            assert_eq!(sessions.len(), 1, "ordinary pending recovery stays visible");
            assert_eq!(sessions[0].id, pending.id);
            assert_eq!(sessions[0].proof.as_ref(), Some(&current_proof));
            assert_eq!(capacity.resident, 0);
            assert!(capacity.residents.is_empty());
            assert_eq!(capacity.omitted_residents, 0);
            assert_eq!(capacity.spawning, 2, "admission counts remain conservative");
            result
        } else {
            crate::host::automations::service::process_under_control(
                &host,
                Authority::default(),
                remove,
            )
        };
        let store = store.lock().unwrap();
        if case == 0 {
            assert!(
                matches!(result, Ok(crate::automations::Response::Removed)),
                "{result:?}"
            );
            assert!(store.automation(automation.id).is_err());
            assert!(store.agent(accepted.agent.id).unwrap().closed);
            assert!(
                store
                    .retained_agent_authority_source(source.id)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                store
                    .automation_history(Some(automation.id), None, 50)
                    .unwrap()
                    .firings[0]
                    .id,
                firing.unwrap()
            );
        } else {
            assert!(
                result.is_err(),
                "case {case}: uncertain or current work must remain owned"
            );
            assert!(store.automation(automation.id).is_ok());
            assert!(!store.agent(accepted.agent.id).unwrap().closed);
            assert!(
                store
                    .retained_agent_authority_source(source.id)
                    .unwrap()
                    .is_some()
            );
        }
        assert_eq!(
            store.agent_run(run.id).unwrap(),
            run,
            "saved result is immutable"
        );
        let state = host.lock().unwrap();
        assert!(state.chats.is_empty());
        assert_eq!(
            state.chat_spawning.get(&source.id),
            (case == 6).then_some(&source),
            "cleanup releases only its own reservation"
        );
        drop(state);
        assert!(
            !path.parent().unwrap().join("spawns").exists(),
            "removal never launches or replays a provider"
        );
    }
}

/// An automation's agent whose run ended in `state` when a daemon was killed
/// together with its helper, which still runs until `helper` is ended.
#[cfg(target_os = "linux")] // Darwin requires exact same-boot retirement evidence.
struct Lost {
    host: SharedHost,
    run: Run,
    helper: std::process::Child,
}

#[cfg(target_os = "linux")]
fn lost_with_its_helper(state: State) -> Lost {
    use crate::daemon::holder_registry::{Kind, Process, Record};
    let (host, request, _path) = fixture();
    let automation = automation_fixture(&host, &request);
    let accepted = claim_fixture(&host, &automation);
    let Destination::New(spec) = &request.destination else {
        unreachable!()
    };
    let proof = host.lock().unwrap().proof().clone();
    let source = chat::Session {
        id: crate::model::TerminalId::new(),
        launch: chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: crate::model::LaunchRecipe {
                program: "fixture-provider-never-started".into(),
                arguments: vec![],
                working_directory: spec.target.directory.clone(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: Some(Uuid::new_v4().to_string()),
            draft_model: None,
        },
        native_continuity: chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
        proof: Some(proof.clone()),
        terminal: None,
        owned_codex_listener: None,
    };
    let helper = std::process::Command::new("sleep")
        .arg("600")
        .spawn()
        .unwrap();
    let process = Process::read(helper.id() as i32).unwrap();
    let store = registry(&host).unwrap();
    let run = {
        let mut store = store.lock().unwrap();
        store
            .bind_agent(accepted.agent.id, None, HostedSession::Chat(source.clone()))
            .unwrap();
        store
            .register_native_actor_ownership(
                Uuid::new_v4(),
                &Record {
                    version: 4,
                    build: None,
                    kind: Kind::Native,
                    application: crate::instance::APPLICATION_ID.into(),
                    boot: proof.boot_id,
                    terminal: source.id,
                    holder: process.clone(),
                    root: process,
                },
                &source,
                Err("no account scope"),
            )
            .unwrap();
        store
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Finished {
                    state,
                    result: Default::default(),
                },
                200,
            )
            .unwrap()
    };
    Lost { host, run, helper }
}

#[cfg(target_os = "linux")]
impl Lost {
    fn end_helper(&mut self) {
        self.helper.kill().unwrap();
        self.helper.wait().unwrap();
    }
}

/// A daemon killed together with the helpers of its agents leaves no word of
/// how they ended. What the helpers left tells, and until it does the agent
/// is kept.
#[cfg(target_os = "linux")]
#[test]
fn an_agent_lost_with_its_helper_is_released_once_nothing_of_it_runs() {
    if isolated("host::agent_execution::tests::automation_removal::an_agent_lost_with_its_helper_is_released_once_nothing_of_it_runs").is_some() {
        return;
    }
    let mut lost = lost_with_its_helper(State::Failed);
    let agent = lost.run.agent;
    let store = registry(&lost.host).unwrap();
    let release = |lost: &Lost| {
        reconcile_agent_run_under_control(&lost.host, &lost.run, AutomationRelease::Fresh)
    };
    let refused = release(&lost);
    lost.end_helper();
    assert!(refused.is_err(), "its helper still ran: {refused:?}");
    assert!(lost.host.lock().unwrap().chat_spawning.is_empty());
    assert!(!store.lock().unwrap().agent_process_ended(agent).unwrap());

    assert_eq!(release(&lost).unwrap(), Reconciliation::Idle);
    let store = store.lock().unwrap();
    assert!(store.agent_process_ended(agent).unwrap());
    assert!(!store.agent(agent).unwrap().closed);
    assert!(lost.host.lock().unwrap().chat_spawning.is_empty());
}

/// A chat that is opening, as for a window that shows it, is settled once it
/// has opened, rather than reported as one that can't be.
#[cfg(target_os = "linux")]
#[test]
fn an_agent_whose_chat_is_opening_is_settled_after_that() {
    if isolated("host::agent_execution::tests::automation_removal::an_agent_whose_chat_is_opening_is_settled_after_that").is_some() {
        return;
    }
    let mut lost = lost_with_its_helper(State::Failed);
    lost.end_helper();
    let agent = lost.run.agent;
    let agent = registry(&lost.host).unwrap().lock().unwrap().agent(agent);
    let Some(HostedSession::Chat(source)) = agent.unwrap().session else {
        unreachable!()
    };
    let release =
        || reconcile_agent_run_under_control(&lost.host, &lost.run, AutomationRelease::Fresh);
    lost.host
        .lock()
        .unwrap()
        .chat_spawning
        .insert(source.id, source.clone());
    assert_eq!(release().unwrap(), Reconciliation::Busy);
    let mut state = lost.host.lock().unwrap();
    assert!(state.clear_chat_reservation(&source), "it goes on opening");
    drop(state);

    assert_eq!(release().unwrap(), Reconciliation::Idle);
    assert!(lost.host.lock().unwrap().chat_spawning.is_empty());
}

/// One cut off mid-work is closed instead, by an automation that goes on
/// after that.
#[cfg(target_os = "linux")]
#[test]
fn an_interrupted_agent_lost_with_its_helper_is_closed() {
    if isolated("host::agent_execution::tests::automation_removal::an_interrupted_agent_lost_with_its_helper_is_closed").is_some() {
        return;
    }
    let mut lost = lost_with_its_helper(State::Interrupted);
    lost.end_helper();
    let store = registry(&lost.host).unwrap();
    let origin = store.lock().unwrap().agent(lost.run.agent).unwrap().origin;
    let closed = close_owned(
        &lost.host,
        &origin,
        lost.run.agent,
        None,
        chat::StopCause::Cagents,
    )
    .unwrap();
    assert!(closed.closed);
    assert!(lost.host.lock().unwrap().chat_spawning.is_empty());
}

#[cfg(target_os = "linux")]
impl Lost {
    fn open_history(&self) -> crate::host::provider_shutdown_tests::HistoryPage {
        let agent = registry(&self.host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(self.run.agent)
            .unwrap();
        let Some(HostedSession::Chat(source)) = agent.session else {
            unreachable!()
        };
        crate::host::provider_shutdown_tests::HistoryPage::open(&self.host, &source)
    }
}

/// A window reading the saved history of an agent's chat runs nothing of it:
/// the agent is let go of, or removed, on the same proof as without the
/// window, which keeps its page.
#[cfg(target_os = "linux")]
#[test]
fn an_open_history_page_does_not_hold_an_ended_agent() {
    if isolated("host::agent_execution::tests::automation_removal::an_open_history_page_does_not_hold_an_ended_agent").is_some() {
        return;
    }
    for release in [AutomationRelease::Fresh, AutomationRelease::Close] {
        let mut lost = lost_with_its_helper(State::Failed);
        let page = lost.open_history();
        let settle =
            |lost: &Lost| reconcile_agent_run_under_control(&lost.host, &lost.run, release);
        let refused = settle(&lost);
        lost.end_helper();
        assert!(refused.is_err(), "its helper still ran: {refused:?}");

        let closes = release == AutomationRelease::Close;
        assert_eq!(
            settle(&lost).unwrap(),
            if closes {
                Reconciliation::Closed
            } else {
                Reconciliation::Idle
            }
        );
        let agent = registry(&lost.host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(lost.run.agent)
            .unwrap();
        assert_eq!(agent.closed, closes);
        assert!(page.is_open(&lost.host));
        assert!(lost.host.lock().unwrap().chat_spawning.is_empty());
    }
}

/// So is one closed after it was cut off mid-work.
#[cfg(target_os = "linux")]
#[test]
fn closing_a_lost_agent_leaves_its_open_history_page() {
    if isolated("host::agent_execution::tests::automation_removal::closing_a_lost_agent_leaves_its_open_history_page").is_some() {
        return;
    }
    let mut lost = lost_with_its_helper(State::Interrupted);
    let page = lost.open_history();
    let origin = registry(&lost.host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(lost.run.agent)
        .unwrap()
        .origin;
    let close = |lost: &Lost| {
        close_owned(
            &lost.host,
            &origin,
            lost.run.agent,
            None,
            chat::StopCause::Cagents,
        )
    };
    let refused = close(&lost);
    lost.end_helper();
    assert!(refused.is_err(), "its helper still ran: {refused:?}");

    assert!(close(&lost).unwrap().closed);
    assert!(page.is_open(&lost.host));
    assert!(lost.host.lock().unwrap().chat_spawning.is_empty());
}
