//! Stop idle providers whose next managed prompt can reopen the same conversation.
use super::*;
use crate::host::{account_lifecycle, agent_execution, service, state::DeliberateClose};
use crate::upgrade::handoff::CloseReason;
use std::{
    collections::BTreeMap,
    sync::{Condvar, Mutex},
};

const CHECK_INTERVAL: Duration = Duration::from_secs(60);
const RETRY_BACKOFF: Duration = Duration::from_secs(5 * 60);
const UNKNOWN_CACHE_IDLE: Duration = Duration::from_secs(30 * 60);

pub(in crate::host) fn start(host: &SharedHost) -> std::io::Result<()> {
    let host = Arc::downgrade(host);
    let mut sweep = Sweep::default();
    service::periodic("cagents-provider-retirement", CHECK_INTERVAL, move || {
        let Some(host) = host.upgrade() else {
            return service::Next::Stop;
        };
        if host.lock().unwrap_or_else(|p| p.into_inner()).shutting_down {
            return service::Next::Stop;
        }
        sweep.collect(&host, agent_execution::now());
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

struct Candidate {
    id: TerminalId,
    instance: uuid::Uuid,
    provider: Provider,
    handle: Handle,
    generation: u64,
    finished_at: Option<u64>,
}

fn idle_candidate(state: &HostState, id: TerminalId, record: &Record) -> Option<Candidate> {
    let handle = &record.handle;
    let generation = handle.resident_generation();
    if state.held_followups.contains_key(&id)
        || state
            .mailbox
            .as_ref()
            .is_some_and(|courier| courier.has_pending_compaction(id))
        || state
            .chat_work_instances
            .get(&id)
            .is_some_and(|(instance, work)| {
                *instance == record.execution_instance && work.has_pending()
            })
        || !match record.session.launch.provider {
            Provider::Claude | Provider::Antigravity => true,
            Provider::Codex => cfg!(target_os = "linux") && record.session.owns_codex_listener(),
            _ => false,
        }
        || !can_stop(state, id, record)
        || !handle.supports_provider_retirement()
        || handle.confirmed_session_id().is_none()
        || handle.failure().is_some()
    {
        return None;
    }
    Some(Candidate {
        id,
        instance: record.execution_instance,
        provider: record.session.launch.provider,
        handle: handle.clone(),
        generation,
        finished_at: handle.finished_at(),
    })
}

impl Candidate {
    fn due(&self, state: &HostState, now: u64, observed_idle_at: u64) -> bool {
        let cache_expires_at = if matches!(self.provider, Provider::Claude | Provider::Codex) {
            let (activity, context_tokens) = self.handle.prompt_cache();
            state
                .prompt_cache
                .estimate(self.provider, None, activity, context_tokens)
                .map(|cache| cache.expires_at())
        } else {
            None
        };
        now >= deadline(
            self.finished_at.unwrap_or(observed_idle_at),
            cache_expires_at,
        )
    }
}

fn serving(state: &HostState) -> bool {
    !state.shutting_down && state.startup_state() == crate::terminal_ipc::StartupState::Ready
}

#[derive(Default)]
struct Sweep {
    observed_idle: BTreeMap<TerminalId, (uuid::Uuid, u64)>,
    retry_at: BTreeMap<TerminalId, Instant>,
}

impl Sweep {
    fn collect(&mut self, host: &SharedHost, now: u64) {
        let gate = crate::host::client::control_gate(host);
        let tick = Instant::now();
        self.retry_at.retain(|_, retry| *retry > tick);
        let (candidates, registry) = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            let Some(registry) = state.execution_registry.clone().filter(|_| serving(&state))
            else {
                self.observed_idle.clear();
                return;
            };
            let mut idle = BTreeMap::new();
            let mut candidates = Vec::new();
            for (&id, record) in &state.chats {
                let Some(candidate) = idle_candidate(&state, id, record) else {
                    continue;
                };
                // A provider which resumed an existing conversation may sit
                // ready indefinitely without reporting a turn finish. Time
                // its idle period from the first eligible sample instead.
                let observed_idle_at = match self.observed_idle.get(&id) {
                    Some(&(instance, since)) if instance == candidate.instance => since,
                    _ => now,
                };
                if candidate.finished_at.is_none() {
                    idle.insert(id, (candidate.instance, observed_idle_at));
                }
                if !self.retry_at.contains_key(&id) && candidate.due(&state, now, observed_idle_at)
                {
                    candidates.push((candidate, observed_idle_at));
                }
            }
            self.observed_idle = idle;
            (candidates, registry)
        };
        for (candidate, observed_idle_at) in candidates {
            let Some(_control) = gate.try_shared() else {
                return;
            };
            if agent_execution::mailbox::defers_for_update(host)
                || account_lifecycle::ensure_idle(host).is_err()
            {
                return;
            }
            let id = candidate.id;
            let Some(retirement) =
                Retirement::reserve(host, &registry, candidate, now, observed_idle_at)
            else {
                continue;
            };
            if !retirement.close(host) {
                self.retry_at.insert(id, Instant::now() + RETRY_BACKOFF);
            }
        }
    }
}

/// Lets a send that raced an idle close wait for its disposition without
/// holding the host lock or entering the provider's command queue.
#[derive(Default)]
pub(in crate::host) struct Completion {
    finished: Mutex<bool>,
    changed: Condvar,
}

impl Completion {
    pub(in crate::host) fn finish(&self) {
        *self.finished.lock().unwrap_or_else(|p| p.into_inner()) = true;
        self.changed.notify_all();
    }

    pub(in crate::host) fn wait(&self, until: Instant) -> bool {
        let finished = self.finished.lock().unwrap_or_else(|p| p.into_inner());
        let (finished, _) = self
            .changed
            .wait_timeout_while(
                finished,
                until.saturating_duration_since(Instant::now()),
                |finished| !*finished,
            )
            .unwrap_or_else(|p| p.into_inner());
        *finished
    }
}

struct Retirement {
    candidate: Candidate,
    interactive: bool,
    _fence: Reservation,
}

impl Retirement {
    fn reserve(
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        candidate: Candidate,
        now: u64,
        observed_idle_at: u64,
    ) -> Option<Self> {
        let id = candidate.id;
        let (agent, pane) = {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            let agent = registry.agent_for_session(id).ok()?;
            let pane = if agent.is_none() {
                Some(registry.chat_pane_descriptor(id).ok()??)
            } else {
                None
            };
            (agent, pane)
        };
        if candidate.provider == Provider::Codex {
            let source = match agent.as_ref().and_then(|agent| agent.session.as_ref()) {
                Some(crate::agent_execution::HostedSession::Chat(source)) => source,
                _ => pane.as_ref()?,
            };
            if super::super::require_reproducible_codex_account(source, &candidate.handle).is_err()
            {
                return None;
            }
        }
        // A managed prompt can start without a window. Fence that path as
        // well as the composer admission shared by all panes.
        let agent = agent.map(|agent| agent.id);
        let gate = agent.map(|agent| agent_execution::start_gate(host, agent));
        let _starts = gate.as_ref().map(|gate| gate.try_lock()).transpose().ok()?;
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let waiting = registry.pending_message_lineages().ok()?;
        let lineage = registry
            .session_lineage(id)
            .ok()?
            .unwrap_or(crate::agent_execution::Lineage(id));
        if owes_nothing(&registry, id, &waiting) != Ok(agent)
            || (pane.is_some()
                && (registry.chat_pane_descriptor(id).ok()? != pane
                    || registry.lineage_agent(lineage).ok()?.is_some()))
        {
            return None;
        }
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state.chats.get(&id)?;
        if !serving(&state)
            || !record.handle.same_attachment(&candidate.handle)
            || pane
                .as_ref()
                .is_some_and(|pane| *pane != record.current_session())
            || !idle_candidate(&state, id, record).is_some_and(|current| {
                current.instance == candidate.instance
                    && current.generation == candidate.generation
                    && current.due(&state, now, observed_idle_at)
            })
        {
            return None;
        }
        let source = record.session.clone();
        let fence = Reservation::closing(host, &mut state, &source).ok()?;
        state
            .retiring_providers
            .insert(id, Arc::new(Completion::default()));
        Some(Self {
            candidate,
            interactive: pane.is_some(),
            _fence: fence,
        })
    }

    fn close(&self, host: &SharedHost) -> bool {
        let id = self.candidate.id;
        let detached = if self.interactive || self.candidate.provider == Provider::Codex {
            crate::daemon::owned_children::DetachedWork::Spare
        } else {
            agent_execution::detached_work_on_close(host, id)
        };
        let stopping = match DeliberateClose::record(host, id, CloseReason::IdleProvider) {
            Ok(stopping) => stopping,
            Err(error) => {
                tracing::warn!(chat = %id, %error, "an idle provider stays until its stop can be recorded");
                return false;
            }
        };
        let retired = self
            .candidate
            .handle
            .try_retire_idle_provider(self.candidate.generation, detached);
        drop(stopping);
        match retired {
            Ok(true) => {
                tracing::info!(chat = %id, provider = %self.candidate.provider.label(), "retired an idle provider");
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
    fn an_ordinary_saved_pane_parks_and_queued_work_can_reopen_it() {
        use crate::{
            model::{CardId, CardKind},
            terminal_ipc::PaneChatStart,
            workspace_model::{
                ModelEdit,
                views::{Change, Pane, Scope},
            },
        };

        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let client = 17;
        {
            let mut state = host.lock().unwrap();
            state.register_client(client);
            state.chat_deliveries = Some(Arc::new(chat::runtime::Deliveries::in_memory().unwrap()));
        }
        let Destination::New(spec) = request.destination else {
            unreachable!();
        };
        let draft = chat::fresh_session(
            Provider::Claude,
            TerminalId::new(),
            spec.target.directory.clone(),
            &crate::account::Account::system(Provider::Claude),
        )
        .unwrap();
        let card = CardId::new();
        let scope = Scope::Worktree {
            repository: spec.target.repository,
            path: spec.target.directory,
        };
        let registry = agent_execution::registry(&host).unwrap();
        let mut store = registry.lock().unwrap();
        store
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![Pane {
                    id: card,
                    title: "Ordinary pane".into(),
                    user_title: None,
                    agent_title: None,
                    pending_terminal_start: false,
                    width_fraction: 0.5,
                    kind: CardKind::Chat(draft.clone()),
                    scope: None,
                }],
                closed: vec![],
            })
            .unwrap();
        let identity = store.model().unwrap().identity;
        drop(store);
        let call = |request| crate::host::chat::process(&host, client, request);
        let ServerResponse::ChatAttached { session, .. } = call(ClientRequest::ChatStartInPane {
            pane: PaneChatStart {
                registry: identity,
                card,
                source: draft.clone(),
                allow_local: false,
            },
            session: Session {
                id: TerminalId::new(),
                ..draft
            },
            execution_environment: Default::default(),
        })
        .unwrap() else {
            panic!("first Send did not start its pane");
        };
        let handle = host.lock().unwrap().chats[&session.id].handle.clone();
        agent_execution::tests::eventually(
            || handle.is_ready(),
            "first provider did not become ready",
        );
        let send = |id, text: &str| {
            call(ClientRequest::ChatDeliver {
                chat_id: id,
                command: chat::Command::Prompt {
                    text: text.into(),
                    attachments: Vec::new(),
                    mode: chat::PromptMode::Send,
                },
                delivery: chat::DeliveryKey::new_v4(),
            })
        };
        send(session.id, "Review the ordinary pane").unwrap();
        agent_execution::tests::eventually(
            || handle.finished_at().is_some() && handle.confirmed_session_id().is_some(),
            "first turn did not finish",
        );
        let source = host.lock().unwrap().chats[&session.id].current_session();
        agent_execution::tests::save_confirmed_claude_history(
            &path,
            source.launch.session_id.as_deref().unwrap(),
            "Review the ordinary pane",
        );
        let view = registry
            .lock()
            .unwrap()
            .view_snapshot(&scope)
            .unwrap()
            .0
            .unwrap();
        let before = view.panes[0].clone();
        let mut pane = before.clone();
        pane.kind = CardKind::Chat(source.clone());
        crate::host::workspace::edit(
            &host,
            client,
            ModelEdit::ChangeView {
                scope,
                expected_revision: view.revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Update { before, pane },
            },
        )
        .unwrap();
        assert!(
            registry
                .lock()
                .unwrap()
                .agent_for_session(source.id)
                .unwrap()
                .is_none()
        );
        agent_execution::tests::eventually(
            || {
                Sweep::default().collect(&host, u64::MAX);
                handle.provider_parked()
            },
            "the persisted ordinary pane's provider did not park",
        );
        let (successor, replacement) = agent_execution::reopen_parked(&host, source.id, &handle)
            .unwrap()
            .expect("queued work must be able to reopen the ordinary pane");
        assert_eq!(replacement.confirmed_session_id(), source.launch.session_id);
        assert!(
            registry
                .lock()
                .unwrap()
                .chat_pane_descriptor(successor)
                .unwrap()
                .is_some()
        );
        let reopened = host.lock().unwrap().chats[&successor].current_session();
        call(ClientRequest::ChatAttach { session: reopened }).unwrap();
        send(successor, "Continue the ordinary pane").unwrap();
        agent_execution::tests::eventually(
            || replacement.finished_at().is_some(),
            "the resumed pane did not finish the follow-up",
        );
        assert_eq!(
            std::fs::read_to_string(path.parent().unwrap().join("prompts")).unwrap(),
            "prompt\nprompt\n",
        );
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_parked_codex_successor_keeps_its_account_when_the_window_selects_another() {
        parked_codex_account(
            "a_parked_codex_successor_keeps_its_account_when_the_window_selects_another",
            false,
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_parked_codex_reopens_after_explicit_prepare_on_the_replacement_daemon() {
        parked_codex_account(
            "a_parked_codex_reopens_after_explicit_prepare_on_the_replacement_daemon",
            true,
        );
    }

    #[cfg(target_os = "linux")]
    fn parked_codex_account(test_name: &str, replace_daemon: bool) {
        use crate::agent_execution::HostedSession;
        use std::os::unix::fs::PermissionsExt;

        let exact = format!("host::chat::capacity::provider_retirement::tests::{test_name}");
        if agent_execution::tests::isolated(&exact).is_some() {
            return;
        }
        let (mut host, mut request, path) = fixture();
        let mut host_lease = lease(&host);
        let mut broker = notifications(&host);
        let root = path.parent().unwrap();
        std::fs::write(root.join(".cagents-fixture-root"), "").unwrap();
        let home = root.join("home/.codex");
        let alternate = root.join("home/alternate-codex");
        std::fs::create_dir(&alternate).unwrap();
        std::fs::write(alternate.join("fixture-idle-goal.json"), "null").unwrap();
        let program = root.join("bin/codex");
        let peer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/codex-tool-rows.py");
        std::fs::write(
            &program,
            format!(
                r#"#!/bin/sh
set -eu
export CODEX_HOME=${{CODEX_HOME:-"$HOME/.codex"}}
export CAGENTS_TOOL_ROWS_FIXTURE_ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd -P)
exec /usr/bin/python3 -I "{}" "$@" 2>>"$CAGENTS_TOOL_ROWS_FIXTURE_ROOT/codex.stderr"
"#,
                peer.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let thread = "72200000-1111-4111-8111-111111111111";
        std::fs::write(
            home.join("fixture-turn.json"),
            serde_json::json!({"threadId":thread,"name":"Idle Codex","items":[],"answer":"Done."})
                .to_string(),
        )
        .unwrap();
        std::fs::write(home.join("fixture-idle-goal.json"), "null").unwrap();
        std::fs::write(home.join("fixture-rollouts"), "").unwrap();
        std::fs::write(home.join("fixture-resume-audit"), "").unwrap();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!();
        };
        spec.provider = Provider::Codex;
        let accepted = agent_execution::submit(&host, &Authority::default(), request).unwrap();
        let run = settled(&host, accepted.run.id);
        assert_eq!(
            run.state,
            State::Succeeded,
            "{run:?}\n{}",
            std::fs::read_to_string(root.join("codex.stderr")).unwrap_or_default()
        );
        let agent = agent_execution::registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap();
        let Some(HostedSession::Chat(bound)) = agent.session else {
            panic!("Codex did not start a native chat");
        };
        let (source, handle) = {
            let state = host.lock().unwrap();
            let record = &state.chats[&bound.id];
            (record.current_session(), record.handle.clone())
        };
        assert_eq!(handle.confirmed_session_id().as_deref(), Some(thread));
        super::super::require_reproducible_codex_account(&source, &handle).unwrap();

        agent_execution::tests::eventually(
            || {
                // Send the eligibility check first, then give the idle goal
                // response a chance to arrive between simulated timer sweeps.
                Sweep::default().collect(&host, u64::MAX);
                handle.provider_parked()
            },
            "Codex did not park after confirming its goal was absent",
        );
        let client = 17;
        let ServerResponse::ChatAttached { session, snapshot } = crate::host::chat::process(
            &host,
            client,
            ClientRequest::ChatAttach {
                session: source.clone(),
            },
        )
        .unwrap() else {
            panic!("The saved pane did not attach to its paused conversation");
        };
        assert_eq!(session, source);
        assert!(snapshot.provider_parked);
        handle.preserve_for_restart().unwrap();
        {
            let state = host.lock().unwrap();
            assert!(state.provider_ended(source.id, &state.chats[&source.id]));
        }
        if replace_daemon {
            use crate::{
                host::state::{HostLock, HostState},
                model::{HostIncarnation, HostSessionId},
            };
            let old_proof = source.proof.clone().unwrap();
            assert!(source.native_continuity.retains_provider());
            drop(broker);
            drop(host_lease);
            drop(host);
            let fresh = HostSessionProof {
                host_session_id: HostSessionId::new("replacement-fixture"),
                host_incarnation: HostIncarnation::new("replacement-fixture"),
                boot_id: old_proof.boot_id,
            };
            let mut state = HostState::new(fresh.clone());
            state.install_model(crate::host::model::Registry::at(&path).unwrap());
            state.register_client(client);
            host = std::sync::Arc::new(HostLock::new(state));
            host_lease = lease(&host);
            broker = notifications(&host);

            let stopped =
                crate::host::chat::upgrade_resolution::resolve_existing(&host, client, &source)
                    .unwrap_err();
            assert_eq!(
                stopped.code,
                ProtocolErrorCode::TerminalNotFound,
                "{stopped:?}"
            );
            assert!(!host.lock().unwrap().chats.contains_key(&source.id));
            assert_eq!(
                std::fs::read_to_string(home.join("fixture-resume-audit")).unwrap(),
                ""
            );
        }
        let session = if replace_daemon {
            let prepare = || -> chat::Session {
                let ServerResponse::ChatResumePrepared { session } = crate::host::chat::process(
                    &host,
                    client,
                    ClientRequest::ChatPrepareResume {
                        source: source.clone(),
                    },
                )
                .unwrap() else {
                    panic!("Codex did not prepare its parked conversation");
                };
                session
            };
            let reopened = prepare();
            assert_ne!(reopened.proof, source.proof);
            assert_eq!(
                prepare(),
                reopened,
                "retry an already processed explicit prepare"
            );
            let ServerResponse::ChatAttached { session, .. } = crate::host::chat::process(
                &host,
                client,
                ClientRequest::ChatAttach {
                    session: reopened.clone(),
                },
            )
            .unwrap() else {
                panic!("Codex did not attach its original conversation");
            };
            assert_eq!(session, reopened);
            session
        } else {
            let execution_environment =
                crate::terminal_ipc::ChatExecutionEnvironment(BTreeMap::from([
                    ("CODEX_HOME".into(), alternate.to_str().unwrap().into()),
                    ("OPENAI_BASE_URL".into(), "https://example.invalid".into()),
                ]));
            let ServerResponse::ChatAttached { session, .. } = crate::host::chat::process(
                &host,
                client,
                ClientRequest::ChatResumeDirect {
                    source: source.clone(),
                    execution_environment,
                },
            )
            .unwrap() else {
                panic!("Codex did not reopen its parked conversation");
            };
            session
        };
        assert_eq!(session.id, source.id);
        let successor = host.lock().unwrap().chats[&session.id].handle.clone();
        agent_execution::tests::eventually(
            || successor.confirmed_session_id().as_deref() == Some(thread),
            "Codex did not confirm its original thread",
        );
        assert_eq!(
            successor.launch_account_scope().unwrap().canonical_home,
            home.canonicalize().unwrap()
        );
        assert_eq!(
            successor.recovery_environment().get("OPENAI_BASE_URL"),
            handle.recovery_environment().get("OPENAI_BASE_URL")
        );
        assert_eq!(
            std::fs::read_to_string(home.join("fixture-resume-audit")).unwrap(),
            format!("{thread}\n")
        );
        assert!(!alternate.join("fixture-idle-server-pid").exists());
        crate::host::finish_chat_shutdown(&host).unwrap();
        drop(broker);
        drop(host_lease);
    }

    #[test]
    fn a_resumed_provider_can_retire_without_receiving_a_turn() {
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

        // An update handed this conversation over while it sat idle.
        let current = host.lock().unwrap().chats[&source.id].current_session();
        let handed = agent_execution::tests::HandedOver::record(&host, &current);

        // A stop that left the conversation running withdraws its record:
        // whatever loses it later is a loss.
        let attempt = DeliberateClose::record(&host, source.id, CloseReason::IdleProvider).unwrap();
        assert!(handed.closed_on_purpose());
        drop(attempt);
        assert!(
            !handed.closed_on_purpose(),
            "a conversation still listed is not accounted as closed"
        );

        let mut sweep = Sweep::default();
        let now = agent_execution::now() + UNKNOWN_CACHE_IDLE.as_millis() as u64;
        sweep.collect(&host, now);
        assert!(
            host.lock().unwrap().chats[&source.id]
                .handle
                .provider_parked()
        );
        assert!(
            !crate::host::chat::chat_list_inventory(&host.lock().unwrap())
                .iter()
                .any(|listed| listed.id == source.id),
            "a parked provider's conversation is no longer listed"
        );
        assert!(
            handed.closed_on_purpose(),
            "the update accounts for the conversation whose idle provider stopped"
        );

        let client = agent_execution::EXECUTION_CLIENT;
        let ServerResponse::ChatResumePrepared { session } =
            crate::host::chat::process(&host, client, ClientRequest::ChatPrepareResume { source })
                .unwrap()
        else {
            panic!("the original conversation did not prepare a resume");
        };
        let ServerResponse::ChatAttached { session, .. } = crate::host::chat::process(
            &host,
            client,
            ClientRequest::ChatStart {
                session,
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            },
        )
        .unwrap() else {
            panic!("the original conversation did not reopen");
        };
        let handle = host.lock().unwrap().chats[&session.id].handle.clone();
        assert_eq!(
            handle.confirmed_session_id().as_deref(),
            Some(conversation.as_str())
        );
        assert_eq!(handle.finished_at(), None);
        let expiry = deadline(now, None);
        sweep.collect(&host, now);
        sweep.collect(&host, expiry - 1);
        assert!(handle.provider_process().unwrap().is_current());
        sweep.collect(&host, expiry);
        assert!(handle.provider_parked());

        let (next, _) = agent_execution::prompt(
            &host,
            &authority,
            Submit {
                name: None,
                destination: Destination::Existing(accepted.agent.id),
                prompt: "Continue after the idle restore".into(),
                idempotency_key: "after-idle-restore".into(),
            },
            false,
        )
        .unwrap();
        assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
        assert_eq!(confirmed_conversation(&host, &path, &next).1, conversation);

        let root = path.parent().unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("spawns"))
                .unwrap()
                .lines()
                .count(),
            3
        );
        assert_eq!(
            std::fs::read_to_string(root.join("prompts"))
                .unwrap()
                .lines()
                .count(),
            2
        );
        crate::host::finish_chat_shutdown(&host).unwrap();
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

        Sweep::default().collect(&host, u64::MAX);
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
        let mut sweep = Sweep::default();
        sweep.collect(&host, u64::MAX);
        {
            let state = host.lock().unwrap();
            assert!(!state.chat_spawning.contains_key(&source.id));
            assert!(!state.retiring_providers.contains_key(&source.id));
            assert!(state.chat_availability(source.id) == super::super::Availability::Retiring);
        }
        assert!(agent_execution::begin_courier_work(&host, source.id, &handle).is_none());
        assert!(sweep.retry_at[&source.id] > Instant::now() + CHECK_INTERVAL);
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
        sweep.collect(&host, u64::MAX);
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

        Sweep::default().collect(&host, u64::MAX);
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
    fn a_visible_chat_parks_and_refuses_fresh_input_before_delivery() {
        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        host.lock().unwrap().chat_deliveries =
            Some(Arc::new(chat::runtime::Deliveries::in_memory().unwrap()));
        let accepted = agent_execution::submit(&host, &Authority::default(), request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, _) = confirmed_conversation(&host, &path, &accepted);
        std::fs::write(
            path.parent().unwrap().join("context-usage"),
            r#"{"totalTokens":424242,"maxTokens":1000000}"#,
        )
        .unwrap();
        let handle = host.lock().unwrap().chats[&source.id].handle.clone();
        let provider = handle.provider_process().unwrap();
        let client = 17;
        crate::host::chat::process(
            &host,
            client,
            ClientRequest::ChatAttach {
                session: source.clone(),
            },
        )
        .unwrap();
        crate::host::chat::process(
            &host,
            client,
            ClientRequest::ChatVisibility {
                chat_id: source.id,
                visible: true,
            },
        )
        .unwrap();

        let mut sweep = Sweep::default();
        let admitted = agent_execution::admit_chat_input(&host, source.id, &handle).unwrap();
        sweep.collect(&host, u64::MAX);
        assert!(provider.is_current());
        // Opening the pane asks Claude for context usage. Its reply can
        // advance the actor generation while an idle close is being reserved.
        agent_execution::tests::eventually(
            || {
                handle.usage().context_tokens == 424242
                    && handle.check_update_readiness().unwrap()
                        == chat::runtime::UpdateReadiness::Idle
            },
            "the visible pane's initial context request did not settle",
        );
        admitted.finish(false);

        sweep.collect(&host, u64::MAX);
        assert!(handle.provider_parked());
        assert!(provider.reaped());
        let snapshot = handle.snapshot(None).unwrap();
        assert!(snapshot.exited && snapshot.provider_parked);
        let refusal = crate::host::chat::process(
            &host,
            client,
            ClientRequest::ChatDeliver {
                chat_id: source.id,
                command: chat::Command::Prompt {
                    text: "This reaches only the resumed provider".into(),
                    attachments: Vec::new(),
                    mode: chat::PromptMode::Send,
                },
                delivery: chat::DeliveryKey::new_v4(),
            },
        )
        .unwrap_err();
        assert_eq!(refusal.code, ProtocolErrorCode::NotAdmitted, "{refusal:?}");
        assert_eq!(refusal.message, chat::failure::PARKED_BEFORE_INPUT);
        assert_eq!(
            std::fs::read_to_string(path.parent().unwrap().join("prompts"))
                .unwrap()
                .lines()
                .count(),
            1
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
        let mut sweep = Sweep::default();

        sweep.collect(&host, expiry - 1);
        assert!(process.is_current());
        {
            let gate = agent_execution::start_gate(&host, accepted.agent.id);
            let _starting = gate.lock().unwrap();
            sweep.collect(&host, expiry);
            assert!(process.is_current());
        }
        {
            let work = agent_execution::begin_courier_work(&host, source.id, &handle).unwrap();
            sweep.collect(&host, expiry);
            assert!(process.is_current());
            work.finish(false);
        }

        let candidate = {
            let state = host.lock().unwrap();
            idle_candidate(&state, source.id, &state.chats[&source.id]).unwrap()
        };
        let retirement = Retirement::reserve(&host, &registry, candidate, expiry, expiry).unwrap();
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
            identity: None,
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
            idle_candidate(&state, source.id, &state.chats[&source.id]).unwrap()
        };
        let retirement = Retirement::reserve(&host, &registry, spare, u64::MAX, u64::MAX).unwrap();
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
        Sweep::default().collect(&host, u64::MAX);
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
            Sweep::default().collect(&host, u64::MAX);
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
