//! Private retained Claude fixtures and automatic retirement contracts.
use super::*;
use crate::{host::fixture_test, process::CommandSpec};

const MODE: &str = "CAGENTS_RETAINED_AUTOMATION_TEST";
const SCOPE: &str = "CAGENTS_RETAINED_AUTOMATION_AUTHORITY_PRESENCE";

fn wait_until(mut condition: impl FnMut() -> bool, reason: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !condition() {
        assert!(Instant::now() < deadline, "{reason}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub(in crate::host) fn isolated_retained() -> bool {
    isolated_retained_case(false)
}

pub(super) fn isolated_retained_with_console() -> bool {
    isolated_retained_case(true)
}

fn isolated_retained_case(console_cli: bool) -> bool {
    if crate::retained_fixture::run_isolated() {
        return true;
    }
    if std::env::var(MODE).as_deref() != Ok("fixture") {
        let directory = fixture_test::root(".tmp", std::path::Path::new("/var/tmp"));
        let root = directory.path();
        for path in ["bin", "home/.claude", "tmp", "project"] {
            std::fs::create_dir_all(root.join(path)).unwrap();
        }
        install_claude(&root.join("bin/claude"));
        let helper = std::path::PathBuf::from(
            std::env::var_os(fixture_test::MATCHED_HELPER)
                .expect("retained automation requires the same-head cagentsd executable"),
        );
        assert!(helper.is_absolute());
        let thread = std::thread::current();
        let exact = thread.name().unwrap();
        let command =
            fixture_test::exact(CommandSpec::new(std::env::current_exe().unwrap()), exact);
        let command = if console_cli {
            std::fs::create_dir(root.join("console")).unwrap();
            command.env("CAGENTS_TEST_CONSOLE_CLI", root.join("console/cagents"))
        } else {
            command
        };
        let command = fixture_test::retain_env(command, fixture_test::RETAINED_ENV);
        let command = fixture_test::private_paths(command, root, &root.join("run"))
            .env(MODE, "fixture")
            .env(
                SCOPE,
                if Authority::from_environment() != Authority::default() {
                    "present"
                } else {
                    "absent"
                },
            )
            .env("CAGENTS_RETAINED_ACTOR_FIXTURE", "1")
            .env("CAGENTS_EXECUTION_FIXTURE", root)
            .env("CLAUDE_CONFIG_DIR", root.join("home/.claude"))
            .env("TMPDIR", root.join("tmp"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.join("bin").display()),
            )
            .timeout(Duration::from_secs(120));
        fixture_test::run_logged(&command, root, "test.stdout", "test.stderr")
            .assert_passed(&command);
        return true;
    }

    let inherited = match std::env::var(SCOPE).as_deref() {
        Ok("present") => true,
        Ok("absent") => false,
        _ => panic!("retained automation fixture lost its authority presence marker"),
    };
    assert_eq!(
        Authority::from_environment() != Authority::default(),
        inherited,
        "retained automation child lost its inherited authority scope"
    );
    false
}

/// A conversation an update just handed this daemon, as the update's census
/// and its recovered lineage describe it.
pub(in crate::host) struct HandedOver {
    _directory: tempfile::TempDir,
    store: std::sync::Arc<crate::upgrade::handoff::Store>,
    census: chat::Session,
    serving: crate::model::HostSessionProof,
}

impl HandedOver {
    /// Records `current`, which this daemon serves, as the replacement an
    /// update issued for the conversation the daemon before it listed.
    pub(in crate::host) fn record(host: &SharedHost, current: &chat::Session) -> Self {
        let serving = host.lock().unwrap().proof().clone();
        let mut census = current.clone();
        census.proof.as_mut().unwrap().host_incarnation = "replaced".into();
        let mut replacement = current.clone();
        replacement.proof = Some(serving.clone());
        let directory = tempfile::tempdir().unwrap();
        let store =
            std::sync::Arc::new(crate::upgrade::handoff::Store::open(directory.path()).unwrap());
        store
            .record_recovered(&[crate::upgrade::handoff::RecoveredChat {
                evidence: crate::upgrade::handoff::Chat {
                    source: census.clone(),
                    launch: census.launch.clone(),
                    previous_sources: vec![],
                },
                replacement,
                aliases: vec![],
            }])
            .unwrap();
        host.set_upgrade_evidence(Some(store.clone()));
        Self {
            _directory: directory,
            store,
            census,
            serving,
        }
    }

    /// Whether the update's verifier would account for the conversation
    /// as closed on purpose by the daemon serving it.
    pub(in crate::host) fn closed_on_purpose(&self) -> bool {
        self.store
            .recovered_chats()
            .unwrap()
            .proves_retired(&self.census, &self.serving)
    }
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn completed_retained_automation_retires_only_after_exact_idle_close() {
    if isolated_retained() {
        return;
    }
    let inherited = Authority::from_environment() != Authority::default();
    let (host, request, path) = fixture();
    if inherited {
        assert!(
            matches!(
                process(&host, Authority::from_environment(), Operation::List),
                Err(error) if error == "This agent session authority is no longer registered"
            ),
            "an unrelated inherited delegation must not acquire this private registry's authority"
        );
    }
    host.lock().unwrap().native_chat_capacity = 1;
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
    let automation = automation_fixture(&host, &request);
    let accepted = claim_fixture(&host, &automation);
    assert_eq!(
        accepted.agent.origin,
        Origin::Automation { id: automation.id }
    );
    dispatch_accepted(&host, accepted.clone()).unwrap();
    let done = settled(&host, accepted.run.id);
    assert_eq!(done.state, State::Succeeded);
    let HostedSession::Chat(source) = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap()
        .session
        .unwrap()
    else {
        panic!("automation did not establish its native source");
    };
    let handle = host.lock().unwrap().chats[&source.id].handle();
    let identity = handle
        .actor_identity()
        .expect("this regression must execute the real retained helper");
    struct Cleanup {
        host: SharedHost,
        id: crate::model::TerminalId,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if self.host.lock().unwrap().chats.contains_key(&self.id)
                && let Err(error) = crate::host::chat::process(
                    &self.host,
                    EXECUTION_CLIENT,
                    ClientRequest::ChatClose { chat_id: self.id },
                )
            {
                eprintln!(
                    "retained automation fixture cleanup failed: {}",
                    error.message
                );
            }
        }
    }
    let _cleanup = Cleanup {
        host: host.clone(),
        id: source.id,
    };
    // An update handed this conversation over just before its run finished.
    let current = host.lock().unwrap().chats[&source.id].current_session();
    let handed = HandedOver::record(&host, &current);
    let capacity = || crate::host::chat::capacity::status(&host);
    assert_eq!(capacity().used, 1);
    assert!(identity.record.holder.is_current());
    assert!(identity.record.root.is_current());
    {
        use std::os::unix::fs::MetadataExt;
        let selected = std::fs::metadata(
            std::env::var_os("CAGENTS_TEST_RETAINED_ACTOR_HELPER")
                .expect("retained fixture lost its matched helper"),
        )
        .unwrap();
        let running =
            std::fs::metadata(format!("/proc/{}/exe", identity.record.holder.pid)).unwrap();
        assert_eq!(
            (running.dev(), running.ino()),
            (selected.dev(), selected.ino()),
            "retained holder must execute the selected matched helper"
        );
        assert!(identity.record.holder.is_current());
    }

    let idle = handle.snapshot(None).unwrap();
    assert!(idle.ready && !idle.busy && !idle.waiting && idle.requests.is_empty());
    assert_eq!(
        handle
            .try_close_if_idle(idle.generation.wrapping_add(1))
            .unwrap(),
        crate::chat::runtime::IdleCloseOutcome::Changed,
        "a typed stale-generation response must retain this exact idle owner",
    );
    assert!(!handle.is_completed());
    assert_eq!(handle.actor_identity(), Some(identity.clone()));
    assert!(identity.record.root.is_current());
    assert_eq!(capacity().used, 1);
    assert_eq!(
        reconcile_agent_run(&host, &done, false).unwrap(),
        Reconciliation::Idle
    );

    // Provider work can arrive between the scheduler's completed run and its
    // cleanup decision. This is deliberately not an interactive takeover: it
    // checks the provider's own atomic busy refusal and reconciliation fence.
    handle
        .command(Command::Prompt {
            text: "HOLD_CLEANUP_BUSY".into(),
            mode: PromptMode::Send,
            attachments: Vec::new(),
        })
        .unwrap();
    let root = path.parent().unwrap();
    wait_until(
        || root.join("cleanup-busy").exists(),
        "private provider did not enter its busy gate",
    );
    wait_until(
        || {
            handle
                .snapshot(None)
                .is_some_and(|snapshot| snapshot.busy && !snapshot.waiting)
        },
        "retained busy state was not published",
    );
    assert!(
        handle
            .try_close_if_idle(handle.snapshot(None).unwrap().generation)
            .is_err()
    );
    assert_eq!(
        reconcile_agent_run(&host, &done, true).unwrap(),
        Reconciliation::Busy
    );
    assert!(
        !handed.closed_on_purpose(),
        "a provider that stayed busy was not closed, so nothing accounts for losing it"
    );
    assert!(!handle.is_completed());
    assert_eq!(handle.actor_identity(), Some(identity.clone()));
    assert!(identity.record.holder.is_current());
    assert!(identity.record.root.is_current());
    assert_eq!(capacity().used, 1);
    std::fs::write(root.join("cleanup-release"), b"continue").unwrap();
    wait_until(
        || {
            handle.snapshot(None).is_some_and(|snapshot| {
                snapshot.ready
                    && !snapshot.busy
                    && !snapshot.waiting
                    && snapshot.requests.is_empty()
            })
        },
        "private retained provider did not settle",
    );

    assert_eq!(
        reconcile_agent_run(&host, &done, true).unwrap(),
        Reconciliation::Closed
    );
    assert_eq!(
        reconcile_agent_run(&host, &done, true).unwrap(),
        Reconciliation::Closed
    );
    assert!(handle.is_completed());
    assert!(
        handed.closed_on_purpose(),
        "the update accounts for the conversation its run's release closed"
    );
    assert!(!identity.record.root.is_current());
    assert!(identity.record.holder.reaped());
    let registry = registry(&host).unwrap();
    let registry = registry.lock().unwrap();
    assert!(registry.agent(accepted.agent.id).unwrap().closed);
    assert_eq!(registry.agent_run(done.id).unwrap(), done);
    let retirement = registry
        .native_actor_retirement(identity.instance)
        .unwrap()
        .expect("automatic Close must durably retire its exact helper");
    assert_eq!(retirement.owner(), &identity.record);
    assert_eq!(retirement.source().id, source.id);
    drop(registry);
    assert_eq!(capacity().used, 0);
    assert!(host.lock().unwrap().chats.is_empty());
    assert!(host.lock().unwrap().chat_spawning.is_empty());
    assert!(host.lock().unwrap().native_closing.is_empty());
    assert_eq!(
        std::fs::read_to_string(root.join("prompts"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_replaced_fresh_automation_releases_its_handle_and_reopens_from_history() {
    if isolated_retained() {
        return;
    }
    use crate::automations::SessionMode;
    use crate::model::CardId;

    let (host, request, path) = fixture();
    host.lock().unwrap().native_chat_capacity = 1;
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
    let store = registry(&host).unwrap();

    let automation = automation_fixture(&host, &request);
    let mut definition = automation.definition.clone();
    definition.session_mode = SessionMode::Fresh;
    let (_, identity) = store
        .lock()
        .unwrap()
        .automation_for_start(automation.id)
        .unwrap();
    let automation = store
        .lock()
        .unwrap()
        .edit_automation(
            automation.id,
            automation.revision,
            definition,
            now(),
            identity,
        )
        .unwrap();
    let accepted = claim_fixture(&host, &automation);
    dispatch_accepted(&host, accepted.clone()).unwrap();
    let done = settled(&host, accepted.run.id);
    assert_eq!(done.state, State::Succeeded);
    let firing = store
        .lock()
        .unwrap()
        .reconcile_automation_run(done.id, now())
        .unwrap()
        .unwrap();
    let card = CardId::from_uuid(accepted.agent.id.as_uuid());

    let authoritative = store.lock().unwrap().agent(accepted.agent.id).unwrap();
    let Some(HostedSession::Chat(source)) = &authoritative.session else {
        panic!("expected the exact hosted conversation");
    };
    let original = host.lock().unwrap().chats[&source.id].handle();
    let conversation = original
        .confirmed_session_id()
        .expect("the fixture provider confirmed its conversation");
    save_confirmed_claude_history(&path, &conversation, &automation.definition.prompt);
    let current = host.lock().unwrap().chats[&source.id].current_session();
    let handed = HandedOver::record(&host, &current);
    let control = host.lock().unwrap().control_gate.clone();
    {
        let _admission = control.shared();
        assert_eq!(
            reconcile_agent_run_under_control(&host, &done, AutomationRelease::Fresh).unwrap(),
            Reconciliation::Idle
        );
    }
    assert!(
        handed.closed_on_purpose(),
        "the update accounts for the conversation a finished fresh run stopped"
    );
    assert!(
        !crate::host::chat::chat_list_inventory(&host.lock().unwrap())
            .iter()
            .any(|listed| listed.id == source.id),
        "the stopped conversation is no longer listed, so only the record accounts for it"
    );
    assert_eq!(crate::host::chat::capacity::status(&host).used, 0);
    assert!(original.is_completed());
    {
        let mut store = store.lock().unwrap();
        let current = store.agent(accepted.agent.id).unwrap();
        assert!(!current.closed);
        assert!(store.agent_process_ended(current.id).unwrap());
        store
            .finish_automation_release(firing.id, &current, now())
            .unwrap();
        let pane = store.pane_view(card).unwrap().unwrap();
        assert_eq!(pane.scope, current.placement);
        assert_eq!(pane.panes.len(), 1);
    }
    let response = crate::host::chat::process(
        &host,
        17,
        ClientRequest::ChatAttach {
            session: source.clone(),
        },
    )
    .unwrap();
    let ServerResponse::ChatAttached { session, snapshot } = response else {
        panic!("the finished conversation did not attach");
    };
    assert_eq!(session.id, source.id);
    assert!(snapshot.exited);
    assert!(!snapshot.items.is_empty());

    // A window may restore this pane offscreen and discard the attachment's
    // body. Revealing it hydrates the same final snapshot without a helper.
    crate::host::chat::process(
        &host,
        17,
        ClientRequest::ChatVisibility {
            chat_id: source.id,
            visible: true,
        },
    )
    .unwrap();
    let read = |after_generation| {
        crate::host::chat::process(
            &host,
            17,
            ClientRequest::ChatRead {
                chat_id: source.id,
                after_generation,
            },
        )
        .unwrap()
    };
    assert!(matches!(
        read(None),
        ServerResponse::ChatSnapshot { chat_id, snapshot: Some(body) }
            if chat_id == source.id && body.exited
                && body.generation == snapshot.generation && body.items == snapshot.items
    ));
    assert!(matches!(
        read(Some(snapshot.generation)),
        ServerResponse::ChatSnapshot { chat_id, snapshot: None } if chat_id == source.id
    ));
    drop(original);

    let next = claim_fixture(&host, &automation);
    dispatch_accepted(&host, next.clone()).unwrap();
    assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
    {
        let state = host.lock().unwrap();
        assert_eq!(state.chats.len(), 1);
        assert!(!state.chats.contains_key(&source.id));
    }
    let history_source = {
        let mut store = store.lock().unwrap();
        assert!(store.pane_view(card).unwrap().is_none());
        let detail = store.automation_run_detail(firing.id).unwrap();
        let previous = detail
            .agent
            .expect("the first run still has its exact agent");
        let history_source = previous.session.unwrap();
        store
            .open_automation_pane(previous.id, &history_source)
            .unwrap();
        let HostedSession::Chat(history_source) = history_source else {
            panic!("expected the first run's conversation");
        };
        history_source
    };
    let response = crate::host::chat::process(
        &host,
        18,
        ClientRequest::ChatAttach {
            session: history_source,
        },
    )
    .unwrap();
    let ServerResponse::ChatAttached { session, snapshot } = response else {
        panic!("Run history did not reopen the first conversation");
    };
    assert_eq!(session.id, source.id);
    assert!(!snapshot.items.is_empty());
    assert_eq!(
        std::fs::read_to_string(path.parent().unwrap().join("prompts"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    crate::host::finish_chat_shutdown(&host).unwrap();
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_hidden_fresh_automation_reopens_its_saved_conversation_from_history() {
    if isolated_retained() {
        return;
    }
    use crate::automations::{SessionMode, Visibility};
    use crate::model::CardId;

    let (host, request, path) = fixture();
    let proof = host.lock().unwrap().proof().clone();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let store = registry(&host).unwrap();
    let automation = automation_fixture(&host, &request);
    let mut definition = automation.definition.clone();
    definition.session_mode = SessionMode::Fresh;
    definition.visibility = Some(Visibility::Headless);
    let automation = {
        let mut store = store.lock().unwrap();
        let (_, identity) = store.automation_for_start(automation.id).unwrap();
        store
            .edit_automation(
                automation.id,
                automation.revision,
                definition,
                now(),
                identity,
            )
            .unwrap()
    };
    let accepted = claim_fixture(&host, &automation);
    dispatch_accepted(&host, accepted.clone()).unwrap();
    let done = settled(&host, accepted.run.id);
    assert_eq!(done.state, State::Succeeded);
    let (firing, chat_id) = {
        let mut store = store.lock().unwrap();
        let firing = store
            .reconcile_automation_run(done.id, now())
            .unwrap()
            .unwrap();
        let source = store.agent(accepted.agent.id).unwrap().session.unwrap();
        (firing, source.id())
    };
    let card = CardId::from_uuid(accepted.agent.id.as_uuid());
    let handle = host.lock().unwrap().chats[&chat_id].handle();
    let conversation = handle.confirmed_session_id().unwrap();
    save_confirmed_claude_history(&path, &conversation, &automation.definition.prompt);
    let control = host.lock().unwrap().control_gate.clone();
    wait_until(
        || {
            let _admission = control.shared();
            match reconcile_agent_run_under_control(&host, &done, AutomationRelease::Fresh).unwrap()
            {
                Reconciliation::Idle => true,
                Reconciliation::Busy => false,
                other => panic!("hidden chat settled as {other:?}"),
            }
        },
        "the hidden run did not release its provider",
    );
    assert!(handle.is_completed());
    assert!(!host.lock().unwrap().chats.contains_key(&chat_id));
    assert_eq!(crate::host::chat::capacity::status(&host).used, 0);

    let source = {
        let mut store = store.lock().unwrap();
        assert!(store.pane_view(card).unwrap().is_none());
        let agent = store
            .automation_run_detail(firing.id)
            .unwrap()
            .agent
            .unwrap();
        assert!(!agent.closed);
        assert!(store.agent_process_ended(agent.id).unwrap());
        store
            .finish_automation_release(firing.id, &agent, now())
            .unwrap();
        assert!(
            store
                .automation(automation.id)
                .unwrap()
                .active_firing
                .is_none()
        );
        assert!(store.pane_view(card).unwrap().is_none());
        let source = agent.session.unwrap();
        assert_eq!(
            store.open_automation_pane(agent.id, &source).unwrap().id,
            card
        );
        let HostedSession::Chat(source) = source else {
            panic!("expected the saved native conversation");
        };
        source
    };
    assert!(matches!(
        crate::host::chat::process(&host, 17, ClientRequest::ChatAttach { session: source })
            .unwrap(),
        ServerResponse::ChatAttached { session, snapshot }
            if session.id == chat_id && snapshot.exited && !snapshot.items.is_empty()
    ));
    assert_eq!(crate::host::chat::capacity::status(&host).used, 0);
    assert_eq!(
        std::fs::read_to_string(path.parent().unwrap().join("prompts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    crate::host::finish_chat_shutdown(&host).unwrap();
}

/// The helper of a provider that exits by itself goes on, and publishes how the
/// conversation ended only once it is closed.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_finished_run_settles_after_its_provider_exits_by_itself() {
    if isolated_retained() {
        return;
    }
    a_fresh_run_settles_after_its_provider_exits(false);
}

/// The same where the provider crashes in the middle of the run: the run
/// failed, and nothing of it keeps its automation from going on.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_failed_run_settles_after_its_provider_crashes_in_the_middle_of_it() {
    if isolated_retained() {
        return;
    }
    a_fresh_run_settles_after_its_provider_exits(true);
}

fn a_fresh_run_settles_after_its_provider_exits(in_its_turn: bool) {
    use crate::automations::SessionMode;

    let (host, request, path) = fixture();
    let proof = host.lock().unwrap().proof().clone();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let store = registry(&host).unwrap();
    let automation = automation_fixture(&host, &request);
    let mut definition = automation.definition.clone();
    definition.session_mode = SessionMode::Fresh;
    let automation = {
        let mut store = store.lock().unwrap();
        let (_, identity) = store.automation_for_start(automation.id).unwrap();
        store
            .edit_automation(
                automation.id,
                automation.revision,
                definition,
                now(),
                identity,
            )
            .unwrap()
    };
    let root = path.parent().unwrap();
    if in_its_turn {
        std::fs::write(root.join("crash-mid-turn"), "").unwrap();
    }
    let accepted = claim_fixture(&host, &automation);
    dispatch_accepted(&host, accepted.clone()).unwrap();
    let done = settled(&host, accepted.run.id);
    assert_eq!(done.provider_exit().is_some(), in_its_turn, "{done:?}");
    if !in_its_turn {
        assert_eq!(done.state, State::Succeeded);
    }
    let source = store
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap()
        .session
        .unwrap();
    let handle = host.lock().unwrap().chats[&source.id()].handle();
    let helper = handle.actor_identity().unwrap().record.holder;

    if !in_its_turn {
        let pid: libc::pid_t = std::fs::read_to_string(root.join("provider-pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: the PID names the run's own provider, which is still running
        // until this signal ends it.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    }
    wait_until(|| handle.is_completed(), "the provider never exited");
    assert!(helper.is_current(), "the provider's helper goes on");

    let control = host.lock().unwrap().control_gate.clone();
    wait_until(
        || {
            let _admission = control.shared();
            match reconcile_agent_run_under_control(&host, &done, AutomationRelease::Fresh).unwrap()
            {
                Reconciliation::Idle => true,
                Reconciliation::Busy => false,
                other => panic!("the finished run settled as {other:?}"),
            }
        },
        "the finished run was never let go of",
    );
    wait_until(|| !helper.is_current(), "the helper was never let go of");
    assert!(
        store
            .lock()
            .unwrap()
            .agent_process_ended(accepted.agent.id)
            .unwrap()
    );
    let kept = handle
        .snapshot(None)
        .expect("the run's conversation is kept");
    assert!(kept.exited);
    assert!(!kept.items.is_empty());
    if in_its_turn {
        let kept = format!("{:?}", kept.items);
        assert!(kept.contains("HALF_OF_THE_WORK"), "{kept}");
    }
    let mut store = store.lock().unwrap();
    let firing = store
        .reconcile_automation_run(done.id, now())
        .unwrap()
        .unwrap();
    let agent = store.agent(done.agent).unwrap();
    store
        .finish_automation_release(firing.id, &agent, now())
        .unwrap();
    let released = store.automation(automation.id).unwrap();
    assert_eq!((released.active_firing, released.blocked), (None, None));
    drop(store);
    crate::host::finish_chat_shutdown(&host).unwrap();
}

/// A window that opens after the daemon restarted restores each pane, and
/// resumes a Claude conversation the daemon will not hand it. A run that
/// finished has nothing to resume: it opens read-only, or says why not
/// without leave to start its provider.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_finished_run_stays_finished_when_a_window_opens_after_a_restart() {
    if isolated_retained() {
        return;
    }
    use crate::automations::SessionMode;
    use crate::host::chat::upgrade_resolution;

    let (host, request, path) = fixture();
    let proof = host.lock().unwrap().proof().clone();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let store = registry(&host).unwrap();
    let automation = automation_fixture(&host, &request);
    let mut definition = automation.definition.clone();
    definition.session_mode = SessionMode::Fresh;
    let automation = {
        let mut store = store.lock().unwrap();
        let (_, identity) = store.automation_for_start(automation.id).unwrap();
        store
            .edit_automation(
                automation.id,
                automation.revision,
                definition,
                now(),
                identity,
            )
            .unwrap()
    };
    let accepted = claim_fixture(&host, &automation);
    dispatch_accepted(&host, accepted.clone()).unwrap();
    let done = settled(&host, accepted.run.id);
    assert_eq!(done.state, State::Succeeded);
    let HostedSession::Chat(source) = store
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap()
        .session
        .unwrap()
    else {
        panic!("expected the exact hosted conversation");
    };
    let handle = host.lock().unwrap().chats[&source.id].handle();
    let conversation = handle.confirmed_session_id().unwrap();
    save_confirmed_claude_history(&path, &conversation, &automation.definition.prompt);
    // A window that read the pane before the provider named the conversation
    // writes the descriptor it saw.
    let forget = || {
        use crate::{model::CardKind, workspace_model::views::Change};
        let mut store = store.lock().unwrap();
        let scope = store.agent(accepted.agent.id).unwrap().placement;
        let view = store.view_snapshot(&scope).unwrap().0.unwrap();
        let shows = |kind: &CardKind| matches!(kind, CardKind::Chat(chat) if chat.id == source.id);
        let before = view.panes.iter().find(|pane| shows(&pane.kind)).unwrap();
        let mut pane = before.clone();
        let CardKind::Chat(chat) = &mut pane.kind else {
            unreachable!()
        };
        assert!(chat.launch.session_id.take().is_some());
        store
            .apply(&ModelEdit::ChangeView {
                scope,
                expected_revision: view.revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Update {
                    before: before.clone(),
                    pane,
                },
            })
            .unwrap();
        let saved = store.chat_pane_descriptor(source.id).unwrap().unwrap();
        saved.launch.session_id
    };
    // It could have been cleared while its process ran.
    assert_eq!(forget(), None);
    let control = host.lock().unwrap().control_gate.clone();
    wait_until(
        || {
            let _admission = control.shared();
            match reconcile_agent_run_under_control(&host, &done, AutomationRelease::Fresh).unwrap()
            {
                Reconciliation::Idle => true,
                Reconciliation::Busy => false,
                other => panic!("the finished run settled as {other:?}"),
            }
        },
        "the finished run did not release its provider",
    );
    let named = {
        let store = store.lock().unwrap();
        store.chat_pane_descriptor(source.id).unwrap().unwrap()
    };
    assert_eq!(
        named.launch.session_id.as_deref(),
        Some(conversation.as_str()),
        "the finished run's pane names its conversation again"
    );
    assert_eq!(forget().as_deref(), Some(conversation.as_str()));
    // What the window saved: the pane with the conversation it last showed.
    let source = {
        let store = store.lock().unwrap();
        assert!(store.agent_process_ended(accepted.agent.id).unwrap());
        store.chat_pane_descriptor(source.id).unwrap().unwrap()
    };
    assert!(source.native_continuity.is_retained_actor());
    let window = 17;

    drop((handle, control, store));
    crate::host::finish_chat_shutdown(&host).unwrap();
    drop(host);
    drop(lease);
    let restart = |name: &str| {
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new(name),
            boot_id: proof.boot_id.clone(),
            host_incarnation: HostIncarnation::new(name),
        };
        let lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
        let mut state = HostState::new(proof);
        state.install_model(Registry::at(&path).unwrap());
        state.register_client(window);
        (Arc::new(crate::host::state::HostLock::new(state)), lease)
    };
    let ended = |host: &SharedHost| {
        registry(host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_process_ended(accepted.agent.id)
            .unwrap()
    };
    let projects = path.parent().unwrap().join("home/.claude/projects");
    let aside = projects.with_extension("aside");

    let starts = || {
        std::fs::read_to_string(path.parent().unwrap().join("spawns"))
            .unwrap()
            .lines()
            .count()
    };
    let ran = starts();
    assert!(ran > 0);

    // Again after a second restart, from the reader the first one opened.
    let mut shown = source.clone();
    for name in ["restarted", "restarted-again"] {
        let (host, lease) = restart(name);
        // Its transcript is out of reach for now, as on a disk not mounted.
        std::fs::rename(&projects, &aside).unwrap();
        let refused = upgrade_resolution::resolve(&host, window, &shown).unwrap_err();
        assert_eq!(
            (refused.code, refused.retryable),
            (
                crate::terminal_ipc::ProtocolErrorCode::TerminalNotFound,
                true
            ),
            "{name}: {refused:?}"
        );
        assert!(ended(&host) && host.lock().unwrap().chats.is_empty());

        std::fs::rename(&aside, &projects).unwrap();
        let resolved = upgrade_resolution::resolve(&host, window, &shown).unwrap();
        assert!(resolved.is_saved_history_projection_of(&source), "{name}");
        assert_eq!(resolved.proof.as_ref(), Some(host.proof()));
        assert!(ended(&host));
        assert!(
            host.lock().unwrap().chats[&source.id]
                .handle()
                .is_read_only_history()
        );
        shown = resolved;
        crate::host::finish_chat_shutdown(&host).unwrap();
        drop(host);
        drop(lease);
    }
    assert_eq!(starts(), ran, "nothing started the finished run's provider");

    // Somebody opens the run and answers it: their start from its reader takes
    // over the conversation its agent still holds from the first daemon.
    let (host, _lease) = restart("answered");
    let reader = upgrade_resolution::resolve(&host, window, &shown).unwrap();
    let store = registry(&host).unwrap();
    let held = || store.lock().unwrap().finished_run_source(&reader).unwrap();
    assert_eq!(held().map(|held| held.id), Some(source.id));
    let mut elsewhere = reader.clone();
    elsewhere.launch.recipe.working_directory = "/elsewhere".into();
    assert_eq!(
        store
            .lock()
            .unwrap()
            .finished_run_source(&elsewhere)
            .unwrap(),
        None,
        "only the run's own transcript names it"
    );
    store
        .lock()
        .unwrap()
        .open_automation_pane(accepted.agent.id, &HostedSession::Chat(source.clone()))
        .unwrap();
    assert!(ended(&host), "opening it starts nothing");
    crate::host::chat::process(
        &host,
        window,
        ClientRequest::ChatStart {
            session: reader.clone(),
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap_or_else(|error| panic!("the finished run was not resumed: {error:?}"));
    assert_eq!(starts(), ran + 1);
    assert!(!ended(&host));
    let HostedSession::Chat(resumed) = store
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap()
        .session
        .unwrap()
    else {
        panic!("expected the resumed conversation");
    };
    assert_eq!(resumed.id, source.id);
    assert_eq!(resumed.launch.session_id, source.launch.session_id);
    assert_eq!(resumed.proof.as_ref(), Some(host.proof()));
    assert_eq!(
        held(),
        None,
        "a run that goes on is no longer a finished one"
    );
    let late = store
        .lock()
        .unwrap()
        .adopt_authenticated_agent_session(
            &[
                HostedSession::Chat(reader.clone()),
                HostedSession::Chat(source.clone()),
            ],
            &HostedSession::Chat(reader.clone()),
        )
        .unwrap_err();
    assert!(late.contains("another session lineage"), "{late}");
    crate::host::finish_chat_shutdown(&host).unwrap();
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_reused_automation_chat_is_opened_again_after_its_provider_ends() {
    if isolated_retained() {
        return;
    }
    goes_on_in_its_chat_after(|handle| {
        wait_until(
            || {
                handle.try_close_if_idle(handle.resident_generation()).ok()
                    == Some(crate::chat::runtime::IdleCloseOutcome::Granted)
            },
            "the idle provider did not stop",
        );
        wait_until(|| handle.is_completed(), "the provider did not end");
    });
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_reused_automation_chat_is_opened_again_after_its_helper_dies() {
    if isolated_retained() {
        return;
    }
    goes_on_in_its_chat_after(|handle| {
        let owner = handle.actor_identity().unwrap().record;
        assert!(owner.holder.is_current());
        // SAFETY: the PID names this fixture's own helper, checked just now.
        assert_eq!(unsafe { libc::kill(owner.holder.pid, libc::SIGKILL) }, 0);
        wait_until(
            || handle.lost_helper() && !owner.root.is_current(),
            "the helper and its provider did not end",
        );
    });
}

/// An automation that goes on in the same chat keeps to it when `end` ends the
/// chat's provider once a run is done, before the run is let go of. The next
/// run isn't sent at first, and its scheduler's next try opens the
/// conversation again for it.
fn goes_on_in_its_chat_after(end: impl FnOnce(&chat::runtime::Handle)) {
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
    let store = registry(&host).unwrap();
    let automation = automation_fixture(&host, &request);
    let first = claim_fixture(&host, &automation);
    dispatch_accepted(&host, first.clone()).unwrap();
    let done = settled(&host, first.run.id);
    assert_eq!(done.state, State::Succeeded);

    let chat = || {
        let agent = store.lock().unwrap().agent(first.agent.id).unwrap();
        agent.session.unwrap().id()
    };
    let source = chat();
    let handle = host.lock().unwrap().chats[&source].handle();
    let conversation = handle.confirmed_session_id().unwrap();
    save_confirmed_claude_history(&path, &conversation, &automation.definition.prompt);
    end(&handle);
    release_fixture(&host, &done);

    let second = claim_fixture(&host, &automation);
    assert_eq!(second.agent.id, first.agent.id);
    dispatch_accepted(&host, second.clone()).unwrap();
    wait_until(
        || {
            let mut store = store.lock().unwrap();
            let firing = store
                .reconcile_automation_run(second.run.id, now())
                .unwrap()
                .unwrap();
            firing.retry_cause().is_some()
        },
        "the run did not come back unsent",
    );
    // As the courier does, which this fixture doesn't run.
    wait_until(
        || !crate::host::chat::retained_actor::settle_lost_helpers(&host),
        "the dead helper was not settled",
    );
    assert_eq!(
        start(&host, &second).unwrap(),
        Start::Sent { resumed: true }
    );
    let done = settled(&host, second.run.id);
    assert_eq!(done.state, State::Succeeded, "{done:?}");
    assert_ne!(chat(), source, "a new process took the agent over");
    let reopened = host.lock().unwrap().chats[&chat()].handle();
    assert_eq!(
        reopened.confirmed_session_id().as_deref(),
        Some(conversation.as_str())
    );
    crate::host::finish_chat_shutdown(&host).unwrap();
}

/// An automation that goes on in the same chat keeps to it when its provider
/// crashes in the middle of a run: once that provider is proved gone, the next
/// run opens the conversation again. Two such runs in a row are too many.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_reused_automation_chat_is_opened_again_after_its_provider_crashes_in_a_run() {
    if isolated_retained() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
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
    let store = registry(&host).unwrap();
    let automation = automation_fixture(&host, &request);
    let hosted = |run: &Run| {
        let agent = store.lock().unwrap().agent(run.agent).unwrap();
        host.lock().unwrap().chats[&agent.session.unwrap().id()].handle()
    };
    let lines = |file: &str| {
        std::fs::read_to_string(root.join(file))
            .unwrap()
            .lines()
            .count()
    };

    let first = claim_fixture(&host, &automation);
    dispatch_accepted(&host, first.clone()).unwrap();
    let done = settled(&host, first.run.id);
    assert_eq!(done.state, State::Succeeded);
    let conversation = hosted(&done).confirmed_session_id().unwrap();
    save_confirmed_claude_history(&path, &conversation, &automation.definition.prompt);
    release_fixture(&host, &done);

    std::fs::write(root.join("crash-mid-turn"), "").unwrap();
    let second = claim_fixture(&host, &automation);
    assert_eq!(second.agent.id, first.agent.id);
    dispatch_accepted(&host, second.clone()).unwrap();
    let crashed = settled(&host, second.run.id);
    assert!(crashed.provider_exit().is_some(), "{crashed:?}");
    let handle = hosted(&crashed);
    let owner = handle.actor_identity().unwrap().record;
    wait_until(|| handle.is_completed(), "the provider did not end");
    assert!(owner.holder.is_current(), "the provider's helper goes on");
    release_fixture(&host, &crashed);
    assert!(!owner.root.is_current());
    wait_until(
        || !owner.holder.is_current(),
        "the helper was never let go of",
    );
    // A release that has to be tried again finds it settled.
    assert_eq!(
        reconcile_agent_run(&host, &crashed, false).unwrap(),
        Reconciliation::Idle
    );

    let third = claim_fixture(&host, &automation);
    assert_eq!(third.agent.id, first.agent.id);
    dispatch_accepted(&host, third.clone()).unwrap();
    wait_until(
        || {
            let mut store = store.lock().unwrap();
            let firing = store
                .reconcile_automation_run(third.run.id, now())
                .unwrap()
                .unwrap();
            firing.retry_cause().is_some()
        },
        "the run did not come back unsent",
    );
    assert_eq!(start(&host, &third).unwrap(), Start::Sent { resumed: true });
    let crashed = settled(&host, third.run.id);
    assert!(crashed.provider_exit().is_some(), "{crashed:?}");
    let handle = hosted(&crashed);
    assert_eq!(
        handle.confirmed_session_id().as_deref(),
        Some(conversation.as_str()),
        "the next run goes on in the same conversation"
    );
    assert_eq!(host.lock().unwrap().chats.len(), 1);
    assert_eq!(lines("spawns"), 2, "one process at a time ran it");
    assert_eq!(lines("prompts"), 3, "no prompt was sent twice");

    wait_until(|| handle.is_completed(), "the provider did not end");
    assert_eq!(
        reconcile_agent_run(&host, &crashed, false).unwrap(),
        Reconciliation::ExitedAgain
    );
    let owner = handle.actor_identity().unwrap().record;
    assert!(owner.holder.is_current(), "its chat is left as it is");
    crate::host::finish_chat_shutdown(&host).unwrap();
}

/// #4327, end to end: a retained Claude conversation whose provider stopped
/// reopens by itself for the next prompt. It reopens in the directory the
/// agent was accepted in, and not at all while a link stands at that path.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_stopped_agent_reopens_only_in_the_directory_it_was_accepted_in() {
    if isolated_retained() {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap().to_path_buf();
    let nested = root.join("project").join("nested");
    std::fs::create_dir(&nested).unwrap();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.target.directory = nested.clone();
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
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let session = || {
        let HostedSession::Chat(session) = registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap()
            .session
            .unwrap()
        else {
            panic!("the agent did not bind a native conversation");
        };
        session
    };
    struct Cleanup(SharedHost);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let chats: Vec<_> = self.0.lock().unwrap().chats.keys().copied().collect();
            for chat_id in chats {
                let _ = crate::host::chat::process(
                    &self.0,
                    EXECUTION_CLIENT,
                    ClientRequest::ChatClose { chat_id },
                );
            }
        }
    }
    let _cleanup = Cleanup(host.clone());
    let source = session();
    let directories = || {
        std::fs::read_to_string(root.join("directories"))
            .unwrap()
            .lines()
            .map(std::path::PathBuf::from)
            .collect::<Vec<_>>()
    };
    assert_eq!(directories(), [nested.as_path()]);

    // Its provider stops while the agent stays open.
    let handle = host.lock().unwrap().chats[&source.id].handle();
    handle
        .actor_identity()
        .expect("this regression must execute the real retained helper");
    // The fixture provider keeps no history, which a reopening reads. Claude
    // keys it by the resolved directory, so the place a link will lead to
    // gets the transcript too: the refusal below is then the daemon's own.
    let outside = root.join("outside");
    std::fs::create_dir(&outside).unwrap();
    for directory in [&nested, &outside] {
        let project: String = directory
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let history = root.join("home/.claude/projects").join(project);
        std::fs::create_dir_all(&history).unwrap();
        std::fs::write(
            history.join(format!("{}.jsonl", handle.confirmed_session_id().unwrap())),
            b"",
        )
        .unwrap();
    }
    wait_until(
        || {
            handle.snapshot(None).is_some_and(|idle| {
                idle.ready
                    && !idle.busy
                    && !idle.waiting
                    && idle.requests.is_empty()
                    && handle.try_close_if_idle(idle.generation).ok()
                        == Some(crate::chat::runtime::IdleCloseOutcome::Granted)
            })
        },
        "the idle provider did not stop",
    );
    assert!(handle.is_completed());

    let follow_up = |key: &str| Submit {
        name: None,
        destination: Destination::Existing(accepted.agent.id),
        prompt: "Carry on".into(),
        idempotency_key: key.into(),
    };
    // A link out of the project now stands where the directory was.
    let kept = root.join("kept");
    std::fs::rename(&nested, &kept).unwrap();
    std::os::unix::fs::symlink(&outside, &nested).unwrap();
    let error = super::super::prompt(&host, &Authority::default(), follow_up("swapped"), false)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("Cannot reopen the agent's conversation")
            && error.contains(nested.to_str().unwrap()),
        "{error}"
    );
    assert_eq!(directories().len(), 1, "nothing started: {error}");
    assert_eq!(session().id, source.id, "the agent keeps its conversation");

    // A window that resumes the conversation starts the agent's provider
    // too, under a new ID in the conversation's lineage. Prepared while the
    // directory was itself, its start meets the link and is refused as the
    // agent's.
    std::fs::remove_file(&nested).unwrap();
    std::fs::rename(&kept, &nested).unwrap();
    let ServerResponse::ChatResumePrepared { session: prepared } = crate::host::chat::process(
        &host,
        7,
        ClientRequest::ChatPrepareResume {
            source: source.clone(),
        },
    )
    .unwrap() else {
        panic!("the conversation's resume was not prepared");
    };
    assert_ne!(prepared.id, source.id);
    std::fs::rename(&nested, &kept).unwrap();
    std::os::unix::fs::symlink(&outside, &nested).unwrap();
    let error = crate::host::chat::process(
        &host,
        7,
        ClientRequest::ChatStart {
            session: prepared,
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap_err()
    .message;
    assert!(error.contains("is a symbolic link"), "{error}");
    assert_eq!(directories().len(), 1, "nothing started: {error}");

    // With its directory back, the next prompt reopens the conversation
    // there. The record may name another device, as after a boot: the start
    // judges the directory again and records it once the provider runs.
    std::fs::remove_file(&nested).unwrap();
    std::fs::rename(&kept, &nested).unwrap();
    let recorded = || {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_directory(accepted.agent.id)
            .unwrap()
            .unwrap()
    };
    let actual = recorded();
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .record_agent_directory(
            accepted.agent.id,
            crate::agent_execution::DirectoryIdentity {
                device: actual.device.wrapping_add(1),
                ..actual
            },
        )
        .unwrap();
    let (resumed, start) =
        super::super::prompt(&host, &Authority::default(), follow_up("restored"), false).unwrap();
    assert_eq!(start, Start::Sent { resumed: true });
    assert_eq!(settled(&host, resumed.run.id).state, State::Succeeded);
    assert_ne!(session().id, source.id, "a new process took the agent over");
    assert_eq!(directories(), [nested.as_path(), nested.as_path()]);
    assert_eq!(recorded(), actual);
}
