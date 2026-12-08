//! Stop idle providers whose next managed prompt can reopen the same conversation.
use super::*;
use crate::host::{account_lifecycle, agent_execution, service};
use std::collections::BTreeMap;

const CHECK_INTERVAL: Duration = Duration::from_secs(60);
const RETRY_BACKOFF: Duration = Duration::from_secs(5 * 60);
const UNKNOWN_CACHE_IDLE: Duration = Duration::from_secs(30 * 60);

pub(in crate::host) fn start(host: &SharedHost) -> std::io::Result<()> {
    let host = Arc::downgrade(host);
    let mut retry_at = BTreeMap::new();
    service::periodic("cagents-provider-retirement", CHECK_INTERVAL, move || {
        let Some(host) = host.upgrade() else {
            return service::Next::Stop;
        };
        if host.lock().unwrap_or_else(|p| p.into_inner()).shutting_down {
            return service::Next::Stop;
        }
        collect(&host, agent_execution::now(), &mut retry_at);
        service::Next::Continue
    })?;
    Ok(())
}

fn deadline(finished_at: u64, cache_expires_at: Option<u64>) -> u64 {
    cache_expires_at.map_or_else(
        || finished_at.saturating_add(UNKNOWN_CACHE_IDLE.as_millis() as u64),
        |expiry| expiry.max(finished_at),
    )
}

fn candidate(state: &HostState, id: TerminalId, record: &Record, now: u64) -> Option<Spare> {
    if state.window_claims_session(id)
        || state.held_followups.contains_key(&id)
        || state
            .mailbox
            .as_ref()
            .is_some_and(|courier| courier.has_pending_compaction(id))
        || record
            .subscribers
            .keys()
            .any(|client| *client != agent_execution::EXECUTION_CLIENT)
        || state
            .chat_work_instances
            .get(&id)
            .is_some_and(|(instance, work)| {
                *instance == record.execution_instance && work.has_pending()
            })
    {
        return None;
    }
    let candidate = spare(state, id, record)?;
    if !candidate.handle.supports_provider_retirement()
        || candidate.handle.confirmed_session_id().is_none()
        || candidate.handle.failure().is_some()
    {
        return None;
    }
    let (activity, context_tokens) = candidate.handle.prompt_cache();
    let cache_expires_at = state
        .prompt_cache
        .estimate(Provider::Claude, None, activity, context_tokens)
        .map(|cache| cache.expires_at());
    (now >= deadline(candidate.finished_at, cache_expires_at)).then_some(candidate)
}

fn serving(state: &HostState) -> bool {
    !state.shutting_down && state.startup_state() == crate::terminal_ipc::StartupState::Ready
}

fn collect(host: &SharedHost, now: u64, retry_at: &mut BTreeMap<TerminalId, Instant>) {
    let gate = crate::host::client::control_gate(host);
    let tick = Instant::now();
    retry_at.retain(|_, retry| *retry > tick);
    let (candidates, registry) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(registry) = state.execution_registry.clone().filter(|_| serving(&state)) else {
            return;
        };
        let candidates = state
            .chats
            .iter()
            .filter(|(id, _)| !retry_at.contains_key(id))
            .filter_map(|(&id, record)| candidate(&state, id, record, now))
            .collect::<Vec<_>>();
        (candidates, registry)
    };
    for spare in candidates {
        let Some(_control) = gate.try_shared() else {
            return;
        };
        if agent_execution::mailbox::defers_for_update(host)
            || account_lifecycle::ensure_idle(host).is_err()
        {
            return;
        }
        let id = spare.id;
        let Some(retirement) = Retirement::reserve(host, &registry, spare, now) else {
            continue;
        };
        if !retirement.close(host) {
            retry_at.insert(id, Instant::now() + RETRY_BACKOFF);
        }
    }
}

struct Retirement {
    spare: Spare,
    _fence: Reservation,
}

impl Retirement {
    fn reserve(
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        spare: Spare,
        now: u64,
    ) -> Option<Self> {
        let id = spare.id;
        // Only a managed agent has prompt admission that reopens a stopped
        // provider. Fence that admission before rechecking idle and custody.
        let agent = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_for_session(id)
            .ok()??;
        let gate = agent_execution::start_gate(host, agent.id);
        let _starts = gate.try_lock().ok()?;
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let waiting = registry.pending_message_lineages().ok()?;
        if owes_nothing(&registry, id, &waiting) != Ok(Some(agent.id)) {
            return None;
        }
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state.chats.get(&id)?;
        if !serving(&state)
            || !record.handle.same_attachment(&spare.handle)
            || !candidate(&state, id, record, now)
                .is_some_and(|current| current.generation == spare.generation)
        {
            return None;
        }
        let source = record.session.clone();
        let fence = Reservation::closing(host, &mut state, &source).ok()?;
        state.retiring_providers.insert(id);
        Some(Self {
            spare,
            _fence: fence,
        })
    }

    fn close(&self, host: &SharedHost) -> bool {
        let id = self.spare.id;
        let detached = agent_execution::detached_work_on_close(host, id);
        match self
            .spare
            .handle
            .try_retire_idle_provider(self.spare.generation, detached)
        {
            Ok(true) => {
                tracing::info!(chat = %id, "retired an idle Claude provider");
                true
            }
            Ok(false) => false,
            Err(error) => {
                tracing::debug!(chat = %id, %error, "idle provider close was not confirmed");
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_execution::{Authority, Destination, Start, State, Submit};
    use agent_execution::tests::{confirmed_conversation, fixture, isolated_retained, settled};

    fn lease(host: &SharedHost) -> crate::daemon::HostLease {
        let proof = host.lock().unwrap().proof().clone();
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        crate::daemon::HostLease::acquire(&paths, &proof).unwrap()
    }

    fn notifications(host: &SharedHost) -> crate::host::notifications::Broker {
        let broker = crate::host::notifications::Broker::start(
            host,
            crate::notifications::Application::Cagents,
        )
        .unwrap();
        host.lock().unwrap().notifications = Some(broker.handle());
        broker
    }

    #[test]
    fn retires_at_cache_expiry_or_after_thirty_minutes_without_an_estimate() {
        let finished = 90_000;
        assert_eq!(deadline(finished, Some(300_000)), 300_000);
        assert_eq!(deadline(finished, Some(600_000)), 600_000);
        assert_eq!(deadline(finished, Some(60_000)), finished);
        assert_eq!(deadline(finished, None), finished + 30 * 60 * 1000);
    }

    #[test]
    fn a_settled_turn_with_a_pending_permission_keeps_its_provider() {
        if isolated_retained() {
            return;
        }
        let (host, mut request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        request.prompt = "BACKGROUND_PERMISSION".into();
        let accepted = agent_execution::submit(&host, &Authority::default(), request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, _) = confirmed_conversation(&host, &path, &accepted);
        let handle = host.lock().unwrap().chats[&source.id].handle.clone();
        assert_eq!(handle.requests().len(), 1);

        collect(&host, u64::MAX, &mut BTreeMap::new());
        let requests = handle.requests();
        let [request] = requests.as_slice() else {
            panic!("the pending permission changed: {requests:?}");
        };
        assert!(handle.provider_process().unwrap().is_current());
        handle
            .command(chat::Command::Answer {
                request_id: request.id.clone(),
                action: "deny".into(),
                answers: Vec::new(),
            })
            .unwrap();
        let settled = Instant::now() + Duration::from_secs(5);
        while !handle.requests().is_empty() {
            assert!(
                Instant::now() < settled,
                "the fixture did not take the answer"
            );
            thread::sleep(Duration::from_millis(10));
        }
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_timed_out_retirement_releases_the_chat_and_cannot_close_it_late() {
        use crate::pinned_process::PinnedProcess;

        struct ContinueHelper(PinnedProcess);
        impl Drop for ContinueHelper {
            fn drop(&mut self) {
                let _ = self.0.signal(libc::SIGCONT);
            }
        }

        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let authority = Authority::default();
        let accepted = agent_execution::submit(&host, &authority, request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, _) = confirmed_conversation(&host, &path, &accepted);
        let handle = host.lock().unwrap().chats[&source.id].handle.clone();
        let holder = handle.actor_identity().unwrap().record.holder;
        let provider = handle.provider_process().unwrap();
        let helper = ContinueHelper(PinnedProcess::open(holder.pid as u32).unwrap());
        assert!(holder.is_current());
        assert!(helper.0.signal(libc::SIGSTOP).unwrap());
        let status_file = format!("/proc/{}/status", holder.pid);
        let until = Instant::now() + Duration::from_secs(2);
        while !std::fs::read_to_string(&status_file)
            .unwrap()
            .contains("State:\tT")
        {
            assert!(Instant::now() < until, "the helper did not stop");
            thread::sleep(Duration::from_millis(10));
        }
        let mut retry_at = BTreeMap::new();
        collect(&host, u64::MAX, &mut retry_at);
        {
            let state = host.lock().unwrap();
            assert!(!state.chat_spawning.contains_key(&source.id));
            assert!(!state.retiring_providers.contains(&source.id));
            assert!(state.chat_availability(source.id) == super::super::Availability::Retiring);
        }
        assert!(agent_execution::begin_courier_work(&host, source.id, &handle).is_none());
        assert!(retry_at[&source.id] > Instant::now() + CHECK_INTERVAL);
        let _courier = agent_execution::mailbox::Courier::start(&host).unwrap();
        let (followup, start) = agent_execution::prompt(
            &host,
            &authority,
            Submit {
                name: None,
                destination: Destination::Existing(accepted.agent.id),
                prompt: "Continue after the timed-out retirement".into(),
                idempotency_key: "after-retirement-timeout".into(),
            },
            false,
        )
        .unwrap();
        assert_eq!(start, Start::Queued { behind: None });
        drop(helper);

        assert_eq!(settled(&host, followup.run.id).state, State::Succeeded);
        assert!(provider.is_current(), "an expired request stopped Claude");
        assert!(
            host.lock().unwrap().chat_availability(source.id)
                == super::super::Availability::Running
        );
        collect(&host, u64::MAX, &mut retry_at);
        assert!(provider.is_current(), "retried before the chat's backoff");
        crate::host::chat::process(&host, 17, ClientRequest::ChatAttach { session: source })
            .unwrap();
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retirement_reaps_work_detached_by_an_unattended_agent() {
        use crate::agent_execution::Origin;
        use crate::daemon::holder_registry::Process;

        if isolated_retained() {
            return;
        }
        let (host, mut request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        request.prompt = "START_DETACHED_WORK".into();
        let registry = agent_execution::registry(&host).unwrap();
        let accepted = registry
            .lock()
            .unwrap()
            .submit_agent(&Origin::Browser, &request, agent_execution::now())
            .unwrap();
        agent_execution::dispatch_accepted(&host, accepted.clone()).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, _) = confirmed_conversation(&host, &path, &accepted);
        let pid_file = path.parent().unwrap().join("detached-pid");
        let until = Instant::now() + Duration::from_secs(5);
        let detached = loop {
            if let Some(pid) = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|pid| pid.trim().parse().ok())
            {
                break Process::read(pid).unwrap();
            }
            assert!(Instant::now() < until, "the detached fixture did not start");
            thread::sleep(Duration::from_millis(10));
        };

        collect(&host, u64::MAX, &mut BTreeMap::new());
        assert!(
            host.lock().unwrap().chats[&source.id]
                .handle
                .provider_parked()
        );
        assert!(
            detached.reaped(),
            "unattended detached work outlived retirement"
        );
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[test]
    fn a_prompt_racing_an_idle_close_reopens_the_same_conversation_once() {
        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let authority = Authority::default();
        let accepted = agent_execution::submit(&host, &authority, request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, conversation) = confirmed_conversation(&host, &path, &accepted);
        let handle = host.lock().unwrap().chats[&source.id].handle.clone();
        assert!(handle.actor_identity().is_some());
        let process = handle.provider_process().unwrap();
        let expiry = deadline(handle.finished_at().unwrap(), None);
        let registry = agent_execution::registry(&host).unwrap();
        let mut retry_at = BTreeMap::new();

        collect(&host, expiry - 1, &mut retry_at);
        assert!(process.is_current());
        // Even a hidden pane can send to its attachment at any moment.
        let window = 17;
        crate::host::chat::process(
            &host,
            window,
            ClientRequest::ChatAttach {
                session: source.clone(),
            },
        )
        .unwrap();
        collect(&host, expiry, &mut retry_at);
        assert!(process.is_current());
        crate::host::chat::process(
            &host,
            window,
            ClientRequest::ChatDetach { chat_id: source.id },
        )
        .unwrap();
        {
            let gate = agent_execution::start_gate(&host, accepted.agent.id);
            let _starting = gate.lock().unwrap();
            collect(&host, expiry, &mut retry_at);
            assert!(process.is_current());
        }
        {
            let work = agent_execution::begin_courier_work(&host, source.id, &handle).unwrap();
            collect(&host, expiry, &mut retry_at);
            assert!(process.is_current());
            work.finish(false);
        }

        let candidate = {
            let state = host.lock().unwrap();
            candidate(&state, source.id, &state.chats[&source.id], expiry).unwrap()
        };
        let retirement = Retirement::reserve(&host, &registry, candidate, expiry).unwrap();
        let _courier = agent_execution::mailbox::Courier::start(&host).unwrap();
        assert!(agent_execution::begin_courier_work(&host, source.id, &handle).is_none());
        let (followup, start) = agent_execution::prompt(
            &host,
            &authority,
            Submit {
                name: None,
                destination: Destination::Existing(accepted.agent.id),
                prompt: "Continue the original conversation".into(),
                idempotency_key: "after-idle-close".into(),
            },
            false,
        )
        .unwrap();
        assert_eq!(start, Start::Queued { behind: None });
        assert!(retirement.close(&host));
        assert!(handle.is_completed(), "idle provider kept its slot");
        assert!(process.reaped(), "idle provider was left behind");
        drop(retirement);

        assert_eq!(settled(&host, followup.run.id).state, State::Succeeded);
        let (reopened, _) = confirmed_conversation(&host, &path, &followup);
        assert_eq!(
            reopened.launch.session_id.as_deref(),
            Some(conversation.as_str())
        );
        let root = path.parent().unwrap();
        for file in ["spawns", "prompts"] {
            assert_eq!(
                std::fs::read_to_string(root.join(file))
                    .unwrap()
                    .lines()
                    .count(),
                2
            );
        }
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[test]
    fn a_parked_author_gets_exact_feedback_posted_during_and_after_retirement() {
        use crate::{
            agent::ActivityState,
            agent_execution::{Lineage, mailbox::State as MessageState},
            candidates::{Author, FeedbackDelivery},
            model::MessageId,
        };

        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let root = path.parent().unwrap();
        std::fs::write(root.join("capture-user-frames"), "").unwrap();
        let accepted = agent_execution::submit(&host, &Authority::default(), request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, conversation) = confirmed_conversation(&host, &path, &accepted);
        let registry = agent_execution::registry(&host).unwrap();
        let author = Author {
            session: source.id,
            lineage: registry
                .lock()
                .unwrap()
                .session_lineage(source.id)
                .unwrap()
                .unwrap_or(Lineage(source.id)),
            channel: None,
            transcript_item: None,
        };
        let send = |text: &str| {
            let key = uuid::Uuid::new_v4();
            let message = MessageId::from_uuid(key);
            assert_eq!(
                agent_execution::candidates::deliver_author(&host, &author, key, text.into())
                    .unwrap(),
                FeedbackDelivery::Sent { message },
            );
            message
        };
        let spare = {
            let state = host.lock().unwrap();
            candidate(&state, source.id, &state.chats[&source.id], u64::MAX).unwrap()
        };
        let retirement = Retirement::reserve(&host, &registry, spare, u64::MAX).unwrap();
        let during = "Candidate A\n\nPlease confirm feedback sent while retiring.";
        let first = send(during);
        assert!(retirement.close(&host));
        drop(retirement);

        let sessions = agent_execution::live_sessions(&host);
        let parked = sessions
            .iter()
            .find(|session| session.id == source.id)
            .unwrap();
        assert_eq!(parked.state, ActivityState::Idle);
        assert!(!parked.exited);
        assert!(!parked.chat.as_ref().unwrap().provider_running());
        let after = "Candidate A\n\nPlease confirm feedback sent after retirement.";
        let second = send(after);
        for id in [first, second] {
            assert_eq!(
                registry.lock().unwrap().message(id).unwrap().unwrap().state,
                MessageState::Pending,
            );
        }

        let _courier = agent_execution::mailbox::Courier::start(&host).unwrap();
        let received_by = Instant::now() + Duration::from_secs(10);
        let successor = loop {
            let received = {
                let store = registry.lock().unwrap();
                [first, second].map(|id| store.message(id).unwrap().unwrap())
            };
            if received
                .iter()
                .all(|message| message.state == MessageState::Delivered)
            {
                assert_eq!(received[0].to.session, received[1].to.session);
                let captured = std::fs::read_to_string(root.join("user-frames")).unwrap();
                if captured.lines().count() >= 3 {
                    break received[0].to.session.unwrap();
                }
            }
            assert!(
                Instant::now() < received_by,
                "the parked author did not receive both messages"
            );
            thread::sleep(Duration::from_millis(10));
        };
        assert_ne!(successor, source.id);
        let (reopened, _) = confirmed_conversation(&host, &path, &accepted);
        assert_eq!(reopened.id, successor);
        assert_eq!(
            reopened.launch.session_id.as_deref(),
            Some(conversation.as_str())
        );
        let captured = std::fs::read_to_string(root.join("user-frames")).unwrap();
        let messages: Vec<serde_json::Value> = captured
            .lines()
            .skip(1)
            .map(|frame| serde_json::from_str(frame).unwrap())
            .collect();
        assert_eq!(messages.len(), 2);
        for (message, expected) in messages.iter().zip([during, after]) {
            assert_eq!(message["origin"]["kind"], "human");
            assert_eq!(
                message["message"]["content"],
                serde_json::json!([{"type": "text", "text": expected}]),
            );
        }
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[test]
    fn a_compaction_reopens_a_parked_provider() {
        use crate::agent_execution::{CompactionState, Operation, Reply};

        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let root = path.parent().unwrap();
        std::fs::write(root.join("compact-provider"), "").unwrap();
        let authority = Authority::default();
        let accepted = agent_execution::submit(&host, &authority, request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, conversation) = confirmed_conversation(&host, &path, &accepted);
        collect(&host, u64::MAX, &mut BTreeMap::new());
        assert!(
            host.lock().unwrap().chats[&source.id]
                .handle
                .provider_parked()
        );

        let _courier = agent_execution::mailbox::Courier::start(&host).unwrap();
        let Reply::TrackedCompaction(compaction) = agent_execution::process(
            &host,
            authority.clone(),
            Operation::CompactTracked(source.id.to_string()),
        )
        .unwrap() else {
            panic!("the daemon did not return a tracked compaction");
        };
        let request = compaction.request.unwrap();
        let finished_by = Instant::now() + Duration::from_secs(10);
        loop {
            let Reply::TrackedCompaction(compaction) = agent_execution::process(
                &host,
                authority.clone(),
                Operation::CompactionStatus(request),
            )
            .unwrap() else {
                panic!("the daemon did not return the compaction status");
            };
            match compaction.compaction.state {
                CompactionState::Completed => break,
                CompactionState::Queued | CompactionState::Submitted => {}
                state => panic!("the reopened provider did not compact: {state:?}"),
            }
            assert!(
                Instant::now() < finished_by,
                "the reopened provider did not compact"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let (reopened, _) = confirmed_conversation(&host, &path, &accepted);
        assert_ne!(reopened.id, source.id);
        assert_eq!(
            reopened.launch.session_id.as_deref(),
            Some(conversation.as_str())
        );
        assert_eq!(
            std::fs::read_to_string(root.join("compactions")).unwrap(),
            "compact\n"
        );
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[test]
    fn a_parked_provider_restores_confirmed_settings_before_the_next_prompt() {
        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let root = path.parent().unwrap();
        std::fs::write(root.join("runtime-settings"), "").unwrap();
        let authority = Authority::default();
        let accepted = agent_execution::submit(&host, &authority, request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, conversation) = confirmed_conversation(&host, &path, &accepted);
        let handle = host.lock().unwrap().chats[&source.id].handle.clone();
        let settings_applied = |snapshot: &chat::Snapshot| {
            snapshot.permission_mode.as_deref() == Some("acceptEdits")
                && snapshot
                    .fast_mode
                    .as_ref()
                    .is_some_and(|mode| mode.enabled())
                && snapshot.selected_model.as_deref() == Some("updated-model")
                && snapshot.reasoning.as_deref() == Some("high")
        };
        for command in [
            chat::Command::SetPermissionMode {
                mode: "acceptEdits".into(),
            },
            chat::Command::SetModel {
                model: "updated-model".into(),
                reasoning: Some("high".into()),
            },
            chat::Command::SetFastMode { enabled: true },
        ] {
            handle.command(command).unwrap();
        }
        let confirm_by = Instant::now() + Duration::from_secs(5);
        loop {
            let snapshot = handle.snapshot(None).unwrap();
            if snapshot.ready && !snapshot.busy && settings_applied(&snapshot) {
                break;
            }
            assert!(
                Instant::now() < confirm_by,
                "fixture did not confirm runtime settings: mode={:?}, fast={:?}, model={:?}, effort={:?}",
                snapshot.permission_mode,
                snapshot.fast_mode,
                snapshot.selected_model,
                snapshot.reasoning,
            );
            thread::sleep(Duration::from_millis(10));
        }
        let park_by = Instant::now() + Duration::from_secs(5);
        while !handle.is_completed() {
            // A snapshot can see setting replies before the daemon's
            // resident state and the helper's input journal settle. Each
            // test tick represents another collection after retry backoff.
            handle.refresh_retained_state().unwrap();
            collect(&host, u64::MAX, &mut BTreeMap::new());
            if !handle.is_completed() {
                assert!(
                    Instant::now() < park_by,
                    "the provider did not park after settings settled"
                );
                thread::sleep(Duration::from_millis(25));
            }
        }
        assert!(handle.provider_parked());
        let frames = root.join("settings-frames");
        std::fs::write(&frames, "").unwrap();

        let (next, _) = agent_execution::prompt(
            &host,
            &authority,
            Submit {
                name: None,
                destination: Destination::Existing(accepted.agent.id),
                prompt: "Continue with the active settings".into(),
                idempotency_key: "carry-settings".into(),
            },
            false,
        )
        .unwrap();
        assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
        let (reopened, resumed_conversation) = confirmed_conversation(&host, &path, &next);
        assert_eq!(resumed_conversation, conversation);
        assert_eq!(reopened.launch.recipe, source.launch.recipe);
        let reopened_handle = host.lock().unwrap().chats[&reopened.id].handle.clone();
        assert!(settings_applied(&reopened_handle.snapshot(None).unwrap()));
        let received = std::fs::read_to_string(frames).unwrap();
        let before_prompt = received.split_once("first prompt").unwrap().0;
        for setting in [
            r#""model":"updated-model""#,
            r#""effortLevel":"high""#,
            r#""fastMode":true"#,
            r#""mode":"acceptEdits""#,
        ] {
            assert!(before_prompt.contains(setting), "{received}");
        }
        crate::host::finish_chat_shutdown(&host).unwrap();
    }
}
