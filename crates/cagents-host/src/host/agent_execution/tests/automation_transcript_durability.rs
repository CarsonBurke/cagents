//! Durable saving of bounded headless automation transcripts strictly before
//! retained-helper retirement across Antigravity, Muse, and Omp.
use super::*;
use crate::{
    automations::{SessionMode, Visibility},
    chat::runtime::{Handle, IdleCloseOutcome, RetirementInspection},
    daemon::owned_children::DetachedWork,
    host::chat::{retained_actor, upgrade_resolution},
    model::CardKind,
    terminal_ipc::ProtocolErrorCode,
};
use std::sync::atomic::{AtomicBool, Ordering};

const NON_HISTORY_PROVIDERS: [Provider; 3] = [Provider::Antigravity, Provider::Muse, Provider::Omp];

fn wait_until(mut condition: impl FnMut() -> bool, reason: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !condition() {
        assert!(Instant::now() < deadline, "{reason}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct HelperCleanup(crate::daemon::holder_registry::Record);

impl Drop for HelperCleanup {
    fn drop(&mut self) {
        for process in [&self.0.root, &self.0.holder] {
            if process.is_current() {
                // SAFETY: terminates only this test's own leaked provider or
                // retained helper if an assertion panics before retirement.
                unsafe {
                    libc::kill(process.pid, libc::SIGKILL);
                }
            }
        }
    }
}

struct FreshRun {
    accepted: Accepted,
    done: Run,
    handle: Handle,
    identity: crate::chat::runtime::ActorIdentity,
    confirmed: String,
    expected_last_id: String,
}

fn install_providers(root: &Path) {
    acp_mode::install_fixture_scripts(root);
    acp_mode::install_fixture_provider(root, "agy", "agy");
    acp_mode::install_fixture_provider(root, "muse", "muse");
    let agy_settings = crate::agent::antigravity::settings_path(None, &root.join("home"));
    std::fs::create_dir_all(agy_settings.parent().unwrap()).unwrap();
    std::fs::write(&agy_settings, r#"{"toolPermission":"strict"}"#).unwrap();
    std::fs::create_dir_all(root.join("config/muse")).unwrap();

    let omp = root.join("bin/omp");
    std::fs::write(
        &omp,
        r#"#!/bin/sh
set -eu
[ "${1:-}" != config ] || exit 1
printf '{"type":"ready"}\n'
n=0
while IFS= read -r frame; do
  id=${frame#*'"id":"'}; id=${id%%'"'*}
  kind=${frame#*'"type":"'}; kind=${kind%%'"'*}
  data='{}'
  case "$kind" in
    negotiate_protocol) ;;
    get_state)
      if [ -e "$HOME/../omp-hold-state" ]; then
        : > "$HOME/../omp-state-held"
        while [ ! -e "$HOME/../omp-release-state" ]; do /bin/sleep 0.01; done
        rm -f "$HOME/../omp-hold-state"
      fi
      data='{"sessionId":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","isStreaming":false,"isCompacting":false,"isSettled":true}'
      ;;
    get_available_models) data='{"models":[]}' ;;
    get_available_commands) data='{"commands":[]}' ;;
    get_subagents) data='{"subagents":[]}' ;;
    set_subagent_subscription) data='{"level":"events"}' ;;
    get_messages_page) data='{"messages":[],"nextCursor":null}' ;;
    get_session_stats)
      data=$(printf '{"tokens":{"input":%s,"output":%s},"cost":%se-4}' "$((7 * n))" "$((3 * n))" "$n")
      ;;
    prompt)
      n=$((n + 1))
      printf '{"type":"response","id":"%s","command":"prompt","success":true}\n' "$id"
      printf '{"type":"agent_start"}\n'
      asked=$(printf '{"id":"prompt-%s","role":"user","content":[{"type":"text","text":"Report what changed"}],"timestamp":%s}' "$n" "$n")
      printf '{"type":"message_start","message":%s}\n{"type":"message_end","message":%s}\n' "$asked" "$asked"
      reply=$(printf '{"id":"message-%s","role":"assistant","content":[{"type":"text","text":"OMP_RESULT_%s"}],"stopReason":"stop","timestamp":%s,"usage":{"input":7,"output":3,"cost":{"total":0.0001}}}' "$n" "$n" "$n")
      printf '{"type":"message_end","message":%s}\n' "$reply"
      printf '{"type":"agent_end","isTerminal":true,"yielded":true,"messages":[%s]}\n' "$reply"
      printf '{"type":"prompt_result","id":"%s","status":"completed","agentInvoked":true,"sessionSettled":true}\n' "$id"
      continue
      ;;
    abort) ;;
    *) exit 17 ;;
  esac
  printf '{"type":"response","id":"%s","command":"%s","success":true,"data":%s}\n' "$id" "$kind" "$data"
done
"#,
    )
    .unwrap();
    std::fs::set_permissions(&omp, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn start_leased_host(
    path: &Path,
    name: &str,
) -> (
    SharedHost,
    crate::daemon::HostLease,
    crate::model::HostSessionProof,
) {
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new(name),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new(name),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut state = HostState::new(proof.clone());
    state.install_model(Registry::at(path).unwrap());
    (
        Arc::new(crate::host::state::HostLock::new(state)),
        lease,
        proof,
    )
}

fn headless_fresh_automation(
    host: &SharedHost,
    request: &Submit,
    provider: Provider,
    prompt: &str,
) -> crate::automations::Automation {
    let Destination::New(mut spec) = request.destination.clone() else {
        unreachable!();
    };
    spec.provider = provider;
    crate::host::automations::service::create(
        host,
        crate::automations::Definition {
            name: format!("Headless transcript durability ({})", provider.label()),
            prompt: prompt.into(),
            agent: spec,
            when: crate::automations::When::Schedule(crate::automations::Schedule {
                pattern: crate::automations::SchedulePattern::Daily { hour: 3, minute: 0 },
                timezone: "UTC".into(),
            }),
            builtin: None,
            visibility: Some(Visibility::Headless),
            session_mode: SessionMode::Fresh,
            reuse_minutes: None,
            account_chosen: false,
            command: None,
            precheck: None,
            bot: Default::default(),
        },
    )
    .unwrap()
}

fn run_fresh_turn(host: &SharedHost, request: &Submit, provider: Provider) -> FreshRun {
    let automation = headless_fresh_automation(host, request, provider, "Report what changed");
    let accepted = claim_fixture(host, &automation);
    dispatch_accepted(host, accepted.clone()).unwrap();
    let done = settled(host, accepted.run.id);
    assert_eq!(done.state, State::Succeeded, "{provider:?}: {done:?}");
    let store = registry(host).unwrap();
    let HostedSession::Chat(source) = store
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap()
        .session
        .unwrap()
    else {
        panic!("expected a hosted chat for {provider:?}");
    };
    let handle = host.lock().unwrap().chats[&source.id].handle();
    let identity = handle
        .actor_identity()
        .expect("retained helper must own the automation");
    wait_until(
        || {
            handle.confirmed_session_id().is_some()
                && handle.snapshot(None).is_some_and(|snapshot| {
                    snapshot.ready
                        && !snapshot.busy
                        && !snapshot.waiting
                        && snapshot.requests.is_empty()
                        && !snapshot.items.is_empty()
                })
        },
        "retained automation provider never settled idle with confirmed conversation",
    );
    let confirmed = handle.confirmed_session_id().unwrap();
    let expected_last_id = handle
        .snapshot(None)
        .unwrap()
        .items
        .last()
        .unwrap()
        .id
        .clone();
    FreshRun {
        accepted,
        done,
        handle,
        identity,
        confirmed,
        expected_last_id,
    }
}

/// Stops the idle provider and leaves its helper for the daemon to retire.
fn close_idle(handle: &Handle) {
    wait_until(
        || {
            let Some(snapshot) = handle.snapshot(None) else {
                return false;
            };
            if !snapshot.ready || snapshot.busy || snapshot.waiting || !snapshot.requests.is_empty()
            {
                return false;
            }
            matches!(
                handle
                    .try_close_if_idle_for_resume(snapshot.generation, DetachedWork::Stop)
                    .unwrap(),
                IdleCloseOutcome::Granted
            )
        },
        "retained provider did not grant idle close for resume",
    );
    assert!(handle.is_completed());
}

/// Retires the helper of a run that finished but was not settled yet.
fn retire_before_settlement(host: &SharedHost, run: &FreshRun, proof: &HostSessionProof) {
    let store = registry(host).unwrap();
    let agent = run.accepted.agent.id;
    wait_until(
        || bound_chat(&store, agent).launch.session_id.as_ref() == Some(&run.confirmed),
        "the run's conversation was not recorded",
    );
    close_idle(&run.handle);
    // It retires once the daemon has recorded all it reported.
    wait_until(
        || run.handle.finish_retained_close().is_ok(),
        "the closed helper did not retire",
    );
    assert!(matches!(
        Handle::inspect_retained_retirement(&run.identity.record, proof).unwrap(),
        RetirementInspection::Verified(_)
    ));
    let store = store.lock().unwrap();
    assert!(
        store
            .native_actor_retirement(run.identity.instance)
            .unwrap()
            .is_none()
    );
    let HostedSession::Chat(bound) = store.agent(agent).unwrap().session.unwrap() else {
        panic!("expected a hosted chat");
    };
    assert!(store.automation_transcript(&bound).unwrap().is_none());
}

fn settle(host: &SharedHost, done: &Run) {
    let control = host.lock().unwrap().control_gate.clone();
    let _admission = control.shared();
    assert_eq!(
        reconcile_agent_run_under_control(host, done, AutomationRelease::Fresh).unwrap(),
        Reconciliation::Idle
    );
}

fn bound_chat(store: &SharedRegistry, agent_id: AgentId) -> chat::Session {
    match store.lock().unwrap().agent(agent_id).unwrap().session {
        Some(HostedSession::Chat(bound)) => bound,
        other => panic!("expected bound chat session, found {other:?}"),
    }
}

const WINDOW: u64 = 17;

/// Opens the finished run as a window does after a restart. Its pane still
/// names the daemon that ran it, so the window first asks this daemon what
/// became of the conversation, then attaches to the answer.
fn assert_reopens_saved_history(
    host: &SharedHost,
    agent_id: AgentId,
    run_id: RunId,
    expected_confirmed: &str,
    expected_last_id: &str,
    provider: Provider,
) {
    let store = registry(host).unwrap();
    let (bound, shown) = {
        let mut store = store.lock().unwrap();
        let firing = store
            .reconcile_automation_run(run_id, now())
            .unwrap()
            .unwrap();
        let agent = store.agent(agent_id).unwrap();
        assert!(!agent.closed, "{provider:?}");
        assert!(store.agent_process_ended(agent.id).unwrap(), "{provider:?}");
        store
            .finish_automation_release(firing.id, &agent, now())
            .unwrap();
        let session = agent.session.unwrap();
        let pane = store.open_automation_pane(agent.id, &session).unwrap();
        let (HostedSession::Chat(bound), CardKind::Chat(shown)) = (session, pane.kind) else {
            panic!("expected a chat and its pane for {provider:?}");
        };
        (bound, shown)
    };
    assert_eq!(
        bound.launch.session_id.as_deref(),
        Some(expected_confirmed),
        "{provider:?}"
    );
    let saved = store
        .lock()
        .unwrap()
        .automation_transcript(&bound)
        .unwrap()
        .unwrap_or_else(|| panic!("saved automation transcript missing for {provider:?}"));
    assert_eq!(saved.source.launch, bound.launch, "{provider:?}");
    assert_eq!(
        saved.source.launch.session_id.as_deref(),
        Some(expected_confirmed),
        "{provider:?}"
    );
    assert!(!saved.snapshot.items.is_empty(), "{provider:?}");
    assert_eq!(
        saved.snapshot.items.last().unwrap().id,
        expected_last_id,
        "{provider:?}"
    );

    let proof = host.lock().unwrap().proof().clone();
    assert_ne!(shown.proof.as_ref(), Some(&proof), "{provider:?}");
    host.lock().unwrap().register_client(WINDOW);
    let resolved = upgrade_resolution::resolve(host, WINDOW, &shown)
        .unwrap_or_else(|error| panic!("{provider:?} did not reopen: {error:?}"));
    assert_eq!(resolved.proof.as_ref(), Some(&proof), "{provider:?}");
    assert!(
        resolved.is_saved_history_projection_of(&shown),
        "{provider:?}"
    );
    let attached = crate::host::chat::process(
        host,
        WINDOW,
        ClientRequest::ChatAttach {
            session: resolved.clone(),
        },
    )
    .unwrap();
    let ServerResponse::ChatAttached { session, snapshot } = attached else {
        panic!("expected ChatAttached from saved automation history for {provider:?}");
    };
    // What a window checks before it shows the conversation as stopped.
    assert_eq!(session, resolved, "{provider:?}");
    assert_eq!(
        snapshot.session_id, resolved.launch.session_id,
        "{provider:?}"
    );
    assert!(
        snapshot.exited && snapshot.read_only_reason.is_some(),
        "{provider:?}"
    );
    assert!(!snapshot.items.is_empty(), "{provider:?}");
    assert_eq!(
        snapshot.items.last().unwrap().id,
        expected_last_id,
        "{provider:?}"
    );
    assert_eq!(crate::host::chat::capacity::status(host).used, 0);
}

/// C15-1: For providers without reopenable session-ID history, settling a fresh
/// retained automation commits `$.workspace_transcript` strictly before helper
/// retirement, with `saved.source.launch.session_id` matching `agent.session`.
/// Even if the daemon crashes right after `publish_retirement` (before
/// `settle_fresh_automation` completes) and retired receipts are compacted,
/// `automation_transcript` and `load_automation_history` succeed after restart.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn retained_headless_automation_saves_transcript_before_retirement_and_survives_post_retirement_crash()
 {
    if isolated_retained() {
        return;
    }
    let (initial_host, request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    install_providers(&root);
    drop(initial_host);

    for (index, provider) in NON_HISTORY_PROVIDERS.into_iter().enumerate() {
        let (host, lease, proof) = start_leased_host(&path, &format!("c15-1-live-{index}"));
        let run = run_fresh_turn(&host, &request, provider);
        let _cleanup = HelperCleanup(run.identity.record.clone());
        let store = registry(&host).unwrap();

        let saw_before_retirement = Arc::new(AtomicBool::new(false));
        let saw_before_flag = Arc::clone(&saw_before_retirement);
        let hook_store = Arc::clone(&store);
        let hook_identity = run.identity.clone();
        let hook_proof = proof.clone();
        let hook_confirmed = run.confirmed.clone();
        let hook_last_id = run.expected_last_id.clone();
        let hook_agent_id = run.accepted.agent.id;
        let _before_hook = retained_actor::before_retirement_for_test(move |_| {
            assert!(
                hook_identity.record.holder.is_current(),
                "helper must still be alive before publish_retirement ({provider:?})"
            );
            assert!(
                matches!(
                    Handle::inspect_retained_retirement(&hook_identity.record, &hook_proof)
                        .unwrap(),
                    RetirementInspection::Running
                ),
                "helper must not be retired yet ({provider:?})"
            );
            assert!(
                hook_store
                    .lock()
                    .unwrap()
                    .native_actor_retirement(hook_identity.instance)
                    .unwrap()
                    .is_none(),
                "retirement row must not commit before transcript save ({provider:?})"
            );
            let bound = bound_chat(&hook_store, hook_agent_id);
            assert_eq!(
                bound.launch.session_id.as_deref(),
                Some(hook_confirmed.as_str()),
                "{provider:?}"
            );
            let saved = hook_store
                .lock()
                .unwrap()
                .automation_transcript(&bound)
                .unwrap()
                .expect("$.workspace_transcript must already be durable before publish_retirement");
            assert_eq!(saved.source.launch, bound.launch, "{provider:?}");
            assert_eq!(
                saved.source.launch.session_id.as_deref(),
                Some(hook_confirmed.as_str()),
                "{provider:?}"
            );
            assert_eq!(
                saved.snapshot.items.last().unwrap().id,
                hook_last_id,
                "{provider:?}"
            );
            saw_before_flag.store(true, Ordering::Release);
            Ok(())
        });

        let saw_after_retirement = Arc::new(AtomicBool::new(false));
        let saw_after_flag = Arc::clone(&saw_after_retirement);
        let after_store = Arc::clone(&store);
        let after_identity = run.identity.clone();
        let _after_hook = retained_actor::after_retirement_for_test(move |_| {
            assert!(
                after_store
                    .lock()
                    .unwrap()
                    .native_actor_retirement(after_identity.instance)
                    .unwrap()
                    .is_some(),
                "retirement must have committed before simulated post-retirement crash"
            );
            saw_after_flag.store(true, Ordering::Release);
            Err("simulated crash right after publish_retirement".into())
        });

        let control = host.lock().unwrap().control_gate.clone();
        let deadline = Instant::now() + Duration::from_secs(15);
        let crash = loop {
            assert!(
                Instant::now() < deadline,
                "provider stayed busy before simulated post-retirement crash ({provider:?})"
            );
            let _admission = control.shared();
            match reconcile_agent_run_under_control(&host, &run.done, AutomationRelease::Fresh) {
                Ok(Reconciliation::Busy) => std::thread::sleep(Duration::from_millis(10)),
                Ok(other) => panic!("expected simulated post-retirement crash, got {other:?}"),
                Err(error) => break error,
            }
        };
        assert!(
            crash.contains("simulated crash right after publish_retirement"),
            "{provider:?}: {crash}"
        );
        assert!(
            saw_before_retirement.load(Ordering::Acquire),
            "{provider:?}"
        );
        assert!(saw_after_retirement.load(Ordering::Acquire), "{provider:?}");
        assert!(run.identity.record.holder.reaped(), "{provider:?}");
        assert!(
            !store
                .lock()
                .unwrap()
                .agent_process_ended(run.accepted.agent.id)
                .unwrap(),
            "post-retirement crash prevented settle_fresh_automation from running stopped()"
        );
        let (agent_id, done, confirmed, expected_last_id) = (
            run.accepted.agent.id,
            run.done,
            run.confirmed,
            run.expected_last_id,
        );
        drop((
            _after_hook,
            _before_hook,
            run.handle,
            control,
            store,
            host,
            lease,
        ));

        let (successor, successor_lease, _) =
            start_leased_host(&path, &format!("c15-1-after-crash-{index}"));
        retained_actor::compact_retired_receipts(&successor).unwrap();
        let control = successor.lock().unwrap().control_gate.clone();
        {
            let _admission = control.shared();
            assert_eq!(
                reconcile_agent_run_under_control(&successor, &done, AutomationRelease::Fresh)
                    .unwrap(),
                Reconciliation::Idle,
                "{provider:?}"
            );
        }
        assert_reopens_saved_history(
            &successor,
            agent_id,
            done.id,
            &confirmed,
            &expected_last_id,
            provider,
        );
        crate::host::finish_chat_shutdown(&successor).unwrap();
        drop((control, successor, successor_lease));
    }
}

/// C15-2: If the daemon crashes after `try_close_if_idle_for_resume` and before
/// `finish_close`, startup recovery (`restore_orphaned_native` ->
/// `finish_interrupted_exit`) persists `$.workspace_transcript` strictly before
/// retiring the helper.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn interrupted_exit_recovery_saves_automation_transcript_before_retirement() {
    if isolated_retained() {
        return;
    }
    let (initial_host, request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    install_providers(&root);
    drop(initial_host);

    for (index, provider) in NON_HISTORY_PROVIDERS.into_iter().enumerate() {
        let (host, lease, _proof) = start_leased_host(&path, &format!("c15-2-live-{index}"));
        let run = run_fresh_turn(&host, &request, provider);
        let _cleanup = HelperCleanup(run.identity.record.clone());
        let store = registry(&host).unwrap();

        close_idle(&run.handle);
        assert!(run.identity.record.holder.is_current(), "{provider:?}");
        let bound_before_crash = bound_chat(&store, run.accepted.agent.id);
        assert!(
            store
                .lock()
                .unwrap()
                .automation_transcript(&bound_before_crash)
                .unwrap()
                .is_none(),
            "transcript is not yet saved before finish_close ({provider:?})"
        );
        let (agent_id, run_id, identity, confirmed, expected_last_id) = (
            run.accepted.agent.id,
            run.done.id,
            run.identity,
            run.confirmed,
            run.expected_last_id,
        );
        // Simulate SIGKILL after try_close_if_idle_for_resume and before finish_close.
        drop((run.handle, store, host, lease));
        assert!(identity.record.holder.is_current(), "{provider:?}");

        let (successor, successor_lease, successor_proof) =
            start_leased_host(&path, &format!("c15-2-recover-{index}"));
        let successor_store = registry(&successor).unwrap();
        let saw_before_retirement = Arc::new(AtomicBool::new(false));
        let saw_before_flag = Arc::clone(&saw_before_retirement);
        let hook_store = Arc::clone(&successor_store);
        let hook_identity = identity.clone();
        let hook_proof = successor_proof.clone();
        let hook_confirmed = confirmed.clone();
        let hook_last_id = expected_last_id.clone();
        let _before_hook = retained_actor::before_retirement_for_test(move |_| {
            assert!(hook_identity.record.holder.is_current(), "{provider:?}");
            assert!(
                matches!(
                    Handle::inspect_retained_retirement(&hook_identity.record, &hook_proof)
                        .unwrap(),
                    RetirementInspection::Running
                ),
                "{provider:?}"
            );
            let bound = bound_chat(&hook_store, agent_id);
            let saved = hook_store
                .lock()
                .unwrap()
                .automation_transcript(&bound)
                .unwrap()
                .expect("finish_interrupted_exit must save transcript before publish_retirement");
            assert_eq!(saved.source.launch, bound.launch, "{provider:?}");
            assert_eq!(
                saved.source.launch.session_id.as_deref(),
                Some(hook_confirmed.as_str()),
                "{provider:?}"
            );
            assert_eq!(
                saved.snapshot.items.last().unwrap().id,
                hook_last_id,
                "{provider:?}"
            );
            saw_before_flag.store(true, Ordering::Release);
            Ok(())
        });

        crate::host::chat::restore_orphaned_native(&successor, &[]).unwrap();
        assert!(
            saw_before_retirement.load(Ordering::Acquire),
            "{provider:?}"
        );
        assert!(identity.record.holder.reaped(), "{provider:?}");
        assert!(successor.lock().unwrap().chats.is_empty(), "{provider:?}");
        drop(_before_hook);

        retained_actor::compact_retired_receipts(&successor).unwrap();
        assert_reopens_saved_history(
            &successor,
            agent_id,
            run_id,
            &confirmed,
            &expected_last_id,
            provider,
        );
        crate::host::finish_chat_shutdown(&successor).unwrap();
        drop((successor_store, successor, successor_lease));
    }
}

/// C15-3: Ordinary daemon shutdown (`finish_chat_shutdown`) running before
/// scheduler reconciliation persists `$.workspace_transcript` strictly before
/// retiring the helper.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn ordinary_daemon_shutdown_saves_automation_transcript_before_retirement() {
    if isolated_retained() {
        return;
    }
    let (initial_host, request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    install_providers(&root);
    drop(initial_host);

    for (index, provider) in NON_HISTORY_PROVIDERS.into_iter().enumerate() {
        let (host, lease, proof) = start_leased_host(&path, &format!("c15-3-live-{index}"));
        let run = run_fresh_turn(&host, &request, provider);
        let _cleanup = HelperCleanup(run.identity.record.clone());
        let store = registry(&host).unwrap();

        let bound_before_shutdown = bound_chat(&store, run.accepted.agent.id);
        assert!(
            store
                .lock()
                .unwrap()
                .automation_transcript(&bound_before_shutdown)
                .unwrap()
                .is_none(),
            "{provider:?}"
        );

        let saw_before_retirement = Arc::new(AtomicBool::new(false));
        let saw_before_flag = Arc::clone(&saw_before_retirement);
        let hook_store = Arc::clone(&store);
        let hook_identity = run.identity.clone();
        let hook_proof = proof.clone();
        let hook_confirmed = run.confirmed.clone();
        let hook_last_id = run.expected_last_id.clone();
        let hook_agent_id = run.accepted.agent.id;
        let _before_hook = retained_actor::before_retirement_for_test(move |_| {
            assert!(hook_identity.record.holder.is_current(), "{provider:?}");
            assert!(
                matches!(
                    Handle::inspect_retained_retirement(&hook_identity.record, &hook_proof)
                        .unwrap(),
                    RetirementInspection::Running
                ),
                "{provider:?}"
            );
            let bound = bound_chat(&hook_store, hook_agent_id);
            let saved = hook_store
                .lock()
                .unwrap()
                .automation_transcript(&bound)
                .unwrap()
                .expect("finish_chat_shutdown must save transcript before publish_retirement");
            assert_eq!(saved.source.launch, bound.launch, "{provider:?}");
            assert_eq!(
                saved.source.launch.session_id.as_deref(),
                Some(hook_confirmed.as_str()),
                "{provider:?}"
            );
            assert_eq!(
                saved.snapshot.items.last().unwrap().id,
                hook_last_id,
                "{provider:?}"
            );
            saw_before_flag.store(true, Ordering::Release);
            Ok(())
        });

        crate::host::finish_chat_shutdown(&host).unwrap();
        assert!(
            saw_before_retirement.load(Ordering::Acquire),
            "{provider:?}"
        );
        assert!(run.identity.record.holder.reaped(), "{provider:?}");
        let (agent_id, run_id, confirmed, expected_last_id) = (
            run.accepted.agent.id,
            run.done.id,
            run.confirmed,
            run.expected_last_id,
        );
        drop((_before_hook, run.handle, store, host, lease));

        let (successor, successor_lease, _) =
            start_leased_host(&path, &format!("c15-3-restarted-{index}"));
        retained_actor::compact_retired_receipts(&successor).unwrap();
        assert_reopens_saved_history(
            &successor,
            agent_id,
            run_id,
            &confirmed,
            &expected_last_id,
            provider,
        );
        crate::host::finish_chat_shutdown(&successor).unwrap();
        drop((successor, successor_lease));
    }
}

/// Ordering invariant: when `agent.session.launch.session_id` has not yet been
/// persisted before `finish_close` runs, `persist_confirmed_identity` commits
/// the confirmed conversation ID first and `persist_automation_transcript`
/// re-reads `bound` from the registry so `saved.source.launch` matches
/// `agent.session.launch`.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn late_confirmed_identity_is_persisted_before_saving_automation_transcript() {
    if isolated_retained() {
        return;
    }
    let (initial_host, request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    install_providers(&root);
    drop(initial_host);

    let (host, lease, proof) = start_leased_host(&path, "c15-late-identity-live");
    let store = registry(&host).unwrap();
    let automation =
        headless_fresh_automation(&host, &request, Provider::Omp, "Report what changed");
    let accepted = claim_fixture(&host, &automation);

    // Gate Omp's initial `get_state` reply so `bind_agent_for_claim` is
    // guaranteed to commit `session_id = None` before the provider can confirm
    // its conversation ID.
    std::fs::write(root.join("omp-hold-state"), "").unwrap();
    dispatch_accepted(&host, accepted.clone()).unwrap();
    wait_until(
        || {
            root.join("omp-state-held").exists()
                && store
                    .lock()
                    .unwrap()
                    .agent(accepted.agent.id)
                    .unwrap()
                    .session
                    .is_some()
        },
        "Omp automation did not bind unconfirmed session before state gate",
    );

    let initial_bound = bound_chat(&store, accepted.agent.id);
    assert_eq!(
        initial_bound.launch.session_id, None,
        "bind_agent_for_claim must commit an unconfirmed session while state is held"
    );
    let handle = host.lock().unwrap().chats[&initial_bound.id].handle();
    let identity = handle.actor_identity().unwrap();
    let _cleanup = HelperCleanup(identity.record.clone());
    assert_eq!(handle.confirmed_session_id(), None);

    // Now that `bind_agent_for_claim` has committed `session_id = None`, defer
    // only background identity updates from `OutcomesBroker` while the provider
    // confirms its conversation ID and finishes the turn.
    let fault = rusqlite::Connection::open(&path).unwrap();
    fault
        .execute_batch(
            "CREATE TRIGGER defer_confirmed_identity
             BEFORE UPDATE ON agents
             WHEN json_extract(NEW.record, '$.session.Chat.launch.session_id') IS NOT NULL
             BEGIN
                 SELECT RAISE(ABORT, 'defer confirmed identity until finish_close');
             END;",
        )
        .unwrap();

    std::fs::write(root.join("omp-release-state"), b"go").unwrap();
    wait_until(
        || {
            handle.confirmed_session_id().is_some()
                && handle.snapshot(None).is_some_and(|snapshot| {
                    snapshot.ready
                        && !snapshot.busy
                        && !snapshot.waiting
                        && snapshot.requests.is_empty()
                        && snapshot.items.len() >= 2
                })
        },
        "Omp automation did not confirm its identity and settle idle",
    );
    wait_until(
        || {
            handle
                .uncommitted_outcomes_until(Instant::now() + Duration::from_secs(5))
                .is_ok_and(|outcomes| {
                    outcomes.iter().any(|entry| {
                        matches!(
                            &entry.update,
                            crate::chat::runtime::Update::Execution {
                                run,
                                update: crate::agent_execution::Update::Finished {
                                    state: State::Succeeded,
                                    ..
                                },
                            } if *run == accepted.run.id
                        )
                    })
                })
        },
        "Omp automation did not publish its terminal outcome",
    );
    let confirmed = handle.confirmed_session_id().unwrap();
    let expected_last_id = handle
        .snapshot(None)
        .unwrap()
        .items
        .last()
        .unwrap()
        .id
        .clone();

    // Stop the background outcome broker before lifting the trigger so only
    // synchronous finish_close can persist the confirmed identity.
    let (terminals, _) = host.lock().unwrap().graceful_shutdown();
    assert!(terminals.is_empty());
    wait_until(
        || !retained_actor::broker_running(&host),
        "outcome broker did not stop during graceful_shutdown",
    );
    fault
        .execute_batch("DROP TRIGGER defer_confirmed_identity;")
        .unwrap();
    drop(fault);

    assert_eq!(
        bound_chat(&store, accepted.agent.id).launch.session_id,
        None,
        "agent.session must still lack confirmed session_id before finish_close"
    );

    let saw_before_retirement = Arc::new(AtomicBool::new(false));
    let saw_before_flag = Arc::clone(&saw_before_retirement);
    let hook_store = Arc::clone(&store);
    let hook_identity = identity.clone();
    let hook_proof = proof.clone();
    let hook_confirmed = confirmed.clone();
    let hook_last_id = expected_last_id.clone();
    let hook_agent_id = accepted.agent.id;
    let _before_hook = retained_actor::before_retirement_for_test(move |stale_source| {
        assert_eq!(
            stale_source.launch.session_id, None,
            "the pre-confirmation source read at finish_close entry had session_id = None"
        );
        assert!(hook_identity.record.holder.is_current());
        assert!(matches!(
            Handle::inspect_retained_retirement(&hook_identity.record, &hook_proof).unwrap(),
            RetirementInspection::Running
        ));
        let bound = bound_chat(&hook_store, hook_agent_id);
        assert_eq!(
            bound.launch.session_id.as_deref(),
            Some(hook_confirmed.as_str()),
            "persist_confirmed_identity must commit before persist_automation_transcript"
        );
        let saved = hook_store
            .lock()
            .unwrap()
            .automation_transcript(&bound)
            .unwrap()
            .expect("transcript must be saved against the re-read confirmed bound session");
        assert_eq!(
            saved.source.launch.session_id.as_deref(),
            Some(hook_confirmed.as_str())
        );
        assert_eq!(saved.source.launch, bound.launch);
        assert_eq!(saved.snapshot.items.last().unwrap().id, hook_last_id);
        saw_before_flag.store(true, Ordering::Release);
        Ok(())
    });

    crate::host::finish_chat_shutdown(&host).unwrap();
    assert!(saw_before_retirement.load(Ordering::Acquire));
    assert!(identity.record.holder.reaped());
    drop((_before_hook, handle, store, host, lease));

    let (successor, successor_lease, _) = start_leased_host(&path, "c15-late-identity-restarted");
    retained_actor::compact_retired_receipts(&successor).unwrap();
    assert_reopens_saved_history(
        &successor,
        accepted.agent.id,
        accepted.run.id,
        &confirmed,
        &expected_last_id,
        Provider::Omp,
    );
    crate::host::finish_chat_shutdown(&successor).unwrap();
    drop((successor, successor_lease));
}

/// Fail-closed durability: a SQLite write error while persisting
/// `$.workspace_transcript` returns `Err` and leaves the retained helper alive
/// and unretired so a retry after the error clears saves the transcript and
/// retires cleanly.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn transcript_db_write_failure_fails_closed_before_helper_retirement_and_recovers_on_retry() {
    if isolated_retained() {
        return;
    }
    let (initial_host, request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    install_providers(&root);
    drop(initial_host);

    let (host, lease, proof) = start_leased_host(&path, "c15-db-fault-live");
    let run = run_fresh_turn(&host, &request, Provider::Antigravity);
    let _cleanup = HelperCleanup(run.identity.record.clone());
    let store = registry(&host).unwrap();
    let bound = bound_chat(&store, run.accepted.agent.id);

    let fault = rusqlite::Connection::open(&path).unwrap();
    fault
        .execute_batch(
            "CREATE TRIGGER refuse_transcript_save
             BEFORE UPDATE ON automation_firings
             WHEN json_type(NEW.record, '$.workspace_transcript') = 'object'
             BEGIN
                 SELECT RAISE(ABORT, 'fixture automation transcript write failure');
             END;",
        )
        .unwrap();

    let control = host.lock().unwrap().control_gate.clone();
    let deadline = Instant::now() + Duration::from_secs(15);
    let failure = loop {
        assert!(
            Instant::now() < deadline,
            "provider stayed busy before transcript write fault"
        );
        let _admission = control.shared();
        match reconcile_agent_run_under_control(&host, &run.done, AutomationRelease::Fresh) {
            Ok(Reconciliation::Busy) => std::thread::sleep(Duration::from_millis(10)),
            Ok(other) => panic!("expected DB write failure, got {other:?}"),
            Err(error) => break error,
        }
    };
    assert!(
        failure.contains("fixture automation transcript write failure"),
        "{failure}"
    );
    assert!(
        run.identity.record.holder.is_current(),
        "helper must remain alive when saving $.workspace_transcript fails"
    );
    assert!(matches!(
        Handle::inspect_retained_retirement(&run.identity.record, &proof).unwrap(),
        RetirementInspection::Running
    ));
    assert!(
        store
            .lock()
            .unwrap()
            .native_actor_retirement(run.identity.instance)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .lock()
            .unwrap()
            .automation_transcript(&bound)
            .unwrap()
            .is_none()
    );

    fault
        .execute_batch("DROP TRIGGER refuse_transcript_save;")
        .unwrap();
    drop(fault);

    {
        let _admission = control.shared();
        assert_eq!(
            reconcile_agent_run_under_control(&host, &run.done, AutomationRelease::Fresh).unwrap(),
            Reconciliation::Idle
        );
    }
    assert!(run.identity.record.holder.reaped());
    assert!(
        store
            .lock()
            .unwrap()
            .native_actor_retirement(run.identity.instance)
            .unwrap()
            .is_some()
    );
    let (agent_id, run_id, confirmed, expected_last_id) = (
        run.accepted.agent.id,
        run.done.id,
        run.confirmed,
        run.expected_last_id,
    );
    drop((run.handle, control, store, host, lease));

    let (successor, successor_lease, _) = start_leased_host(&path, "c15-db-fault-restarted");
    retained_actor::compact_retired_receipts(&successor).unwrap();
    assert_reopens_saved_history(
        &successor,
        agent_id,
        run_id,
        &confirmed,
        &expected_last_id,
        Provider::Antigravity,
    );
    crate::host::finish_chat_shutdown(&successor).unwrap();
    drop((successor, successor_lease));
}

/// The helper can retire before the run is settled, as when it died once its
/// proof was published. The end this daemon read is then the only copy left.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_run_whose_helper_already_retired_settles_with_its_transcript() {
    if isolated_retained() {
        return;
    }
    let (initial_host, request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    install_providers(&root);
    drop(initial_host);

    for (index, provider) in NON_HISTORY_PROVIDERS.into_iter().enumerate() {
        let (host, lease, proof) = start_leased_host(&path, &format!("c15-retired-live-{index}"));
        let run = run_fresh_turn(&host, &request, provider);
        let _cleanup = HelperCleanup(run.identity.record.clone());
        retire_before_settlement(&host, &run, &proof);
        settle(&host, &run.done);
        let store = registry(&host).unwrap();
        assert!(
            store
                .lock()
                .unwrap()
                .native_actor_retirement(run.identity.instance)
                .unwrap()
                .is_some(),
            "{provider:?}"
        );
        drop((run.handle, store, host, lease));

        let (successor, successor_lease, _) =
            start_leased_host(&path, &format!("c15-retired-restarted-{index}"));
        retained_actor::compact_retired_receipts(&successor).unwrap();
        assert_reopens_saved_history(
            &successor,
            run.accepted.agent.id,
            run.done.id,
            &run.confirmed,
            &run.expected_last_id,
            provider,
        );
        crate::host::finish_chat_shutdown(&successor).unwrap();
        drop((successor, successor_lease));
    }
}

/// A retired helper that left no transcript has none to wait for. Its run
/// settles, and opening it says so rather than starting its provider.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_transcript_lost_with_its_retired_helper_does_not_hold_up_the_run() {
    if isolated_retained() {
        return;
    }
    let (initial_host, request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    install_providers(&root);
    drop(initial_host);

    let (host, lease, proof) = start_leased_host(&path, "c15-lost-live");
    let run = run_fresh_turn(&host, &request, Provider::Omp);
    let _cleanup = HelperCleanup(run.identity.record.clone());
    retire_before_settlement(&host, &run, &proof);
    run.handle.fixture_forget_end();
    assert!(run.handle.snapshot(None).is_none());
    settle(&host, &run.done);

    let store = registry(&host).unwrap();
    let agent = run.accepted.agent.id;
    let bound = bound_chat(&store, agent);
    {
        let mut store = store.lock().unwrap();
        assert!(
            store
                .native_actor_retirement(run.identity.instance)
                .unwrap()
                .is_some()
        );
        assert!(store.agent_process_ended(agent).unwrap());
        assert!(store.automation_transcript(&bound).unwrap().is_none());
        store
            .open_automation_pane(agent, &HostedSession::Chat(bound.clone()))
            .unwrap();
    }
    drop((run.handle, store, host, lease));

    let (successor, successor_lease, _) = start_leased_host(&path, "c15-lost-restarted");
    successor.lock().unwrap().register_client(WINDOW);
    let refused = upgrade_resolution::resolve(&successor, WINDOW, &bound).unwrap_err();
    assert_eq!(
        refused.code,
        ProtocolErrorCode::TerminalNotFound,
        "{refused:?}"
    );
    assert!(successor.lock().unwrap().chats.is_empty());
    crate::host::finish_chat_shutdown(&successor).unwrap();
    drop((successor, successor_lease));
}

/// Pruned-firing safety: when an old firing row was already removed by history
/// retention, generic `finish_close` (such as daemon shutdown) skips saving a
/// transcript and retires the retained helper cleanly without wedging close.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn generic_finish_close_skips_pruned_automation_firing_without_wedging_close() {
    if isolated_retained() {
        return;
    }
    let (initial_host, request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    install_providers(&root);
    drop(initial_host);

    let (host, lease, _proof) = start_leased_host(&path, "c15-pruned-firing");
    let run = run_fresh_turn(&host, &request, Provider::Omp);
    let _cleanup = HelperCleanup(run.identity.record.clone());
    let store = registry(&host).unwrap();
    let bound = bound_chat(&store, run.accepted.agent.id);

    let db = rusqlite::Connection::open(&path).unwrap();
    let deleted = db
        .execute(
            "DELETE FROM automation_firings WHERE run_id = ?1",
            [run.done.id.to_string()],
        )
        .unwrap();
    assert_eq!(deleted, 1);
    drop(db);

    assert!(
        !store
            .lock()
            .unwrap()
            .has_automation_firing_for_agent(run.accepted.agent.id)
            .unwrap()
    );

    crate::host::finish_chat_shutdown(&host).unwrap();
    assert!(run.identity.record.holder.reaped());
    assert!(
        store
            .lock()
            .unwrap()
            .native_actor_retirement(run.identity.instance)
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .lock()
            .unwrap()
            .automation_transcript(&bound)
            .unwrap()
            .is_none()
    );
    drop((run.handle, store, host, lease));
}
