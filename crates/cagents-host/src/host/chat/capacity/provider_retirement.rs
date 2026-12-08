//! Stop idle providers whose next managed prompt can reopen the same conversation.
use super::*;
use crate::daemon::owned_children::DetachedWork;
use crate::host::{account_lifecycle, agent_execution, service};

const CHECK_INTERVAL: Duration = Duration::from_secs(60);
const RETRY_INTERVAL: Duration = Duration::from_secs(5);
const UNKNOWN_CACHE_IDLE: Duration = Duration::from_secs(30 * 60);

pub(in crate::host) fn start(host: &SharedHost) -> std::io::Result<()> {
    let host = Arc::downgrade(host);
    let mut pending = Vec::new();
    service::spawn("cagents-provider-retirement", CHECK_INTERVAL, move || {
        let Some(host) = host.upgrade() else {
            pending.clear();
            return service::Next::Stop;
        };
        if host.lock().unwrap_or_else(|p| p.into_inner()).shutting_down {
            pending.clear();
            return service::Next::Stop;
        }
        collect(&host, agent_execution::now(), &mut pending);
        drop(host);
        thread::sleep(if pending.is_empty() {
            CHECK_INTERVAL
        } else {
            RETRY_INTERVAL
        });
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
    if !candidate.handle.supports_idle_close_fence()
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

fn collect(host: &SharedHost, now: u64, pending: &mut Vec<Retirement>) {
    let gate = crate::host::client::control_gate(host);
    pending.retain(|retirement| {
        let Some(_control) = gate.try_shared() else {
            return true;
        };
        !retirement.resolved()
    });
    let (candidates, registry) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(registry) = state.execution_registry.clone().filter(|_| serving(&state)) else {
            return;
        };
        let candidates = state
            .chats
            .iter()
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
        let Some(retirement) = Retirement::reserve(host, &registry, spare, now) else {
            continue;
        };
        pending.push(retirement);
        if pending.last().is_some_and(Retirement::close) {
            pending.pop();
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

    /// False keeps the reservation. The helper can execute an authenticated
    /// close after its RPC disconnects, so accept sends as queued until the
    /// close completes or the actor invalidates its exact generation.
    fn close(&self) -> bool {
        let id = self.spare.id;
        match self
            .spare
            .handle
            .try_stop_if_idle(self.spare.generation, DetachedWork::Spare)
        {
            Ok(closed) => {
                if closed {
                    tracing::info!(chat = %id, "retired an idle Claude provider");
                }
                true
            }
            Err(error) => {
                tracing::debug!(chat = %id, %error, "idle provider close was not confirmed");
                self.resolved()
            }
        }
    }

    fn resolved(&self) -> bool {
        let handle = &self.spare.handle;
        // An absent helper cannot act on a late RPC. Release our fence so
        // the ordinary lost-owner path can inspect its custody and receipts.
        if let Some(identity) = handle.actor_identity() {
            use crate::daemon::holder_registry::Process;
            let holder = identity.record.holder;
            match Process::read(holder.pid) {
                Ok(current) if current != holder => return true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
                _ => {}
            }
        }
        if !handle.is_completed() {
            if handle.fence_idle_close(self.spare.generation).is_ok() {
                return true;
            }
            let _ = handle.refresh_retained_state();
        }
        if !handle.is_completed() || handle.owns_work() {
            return false;
        }
        // The provider can already be gone while its helper is still
        // committing the final publication a resume needs.
        handle.decide_detached_work(DetachedWork::Spare);
        handle.close().is_ok()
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

        collect(&host, u64::MAX, &mut Vec::new());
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
        let mut pending = Vec::new();

        collect(&host, expiry - 1, &mut pending);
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
        collect(&host, expiry, &mut pending);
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
            collect(&host, expiry, &mut pending);
            assert!(process.is_current());
        }
        {
            let work = agent_execution::begin_courier_work(&host, source.id, &handle).unwrap();
            collect(&host, expiry, &mut pending);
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
        assert!(retirement.close());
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
}
