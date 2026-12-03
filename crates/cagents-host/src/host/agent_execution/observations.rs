//! Direct native actors hand this daemon their exact run observations. Keep
//! uncommitted observations across a temporary registry failure. This is live
//! custody only: if the daemon dies the existing unconfirmed-run recovery
//! applies. Retained Claude actors use their own helper's journal.

use super::{SharedRegistry, announce, now, registry, save_confirmed_identity};
use crate::{
    agent_execution::{HostedSession, ResultSummary, State, Update, same_chat_process},
    chat,
    host::{service, state::SharedHost},
    model::{RunId, TerminalId},
};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use uuid::Uuid;

const RETRY: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct Owner {
    session: TerminalId,
    instance: Uuid,
    run: RunId,
}

#[derive(Default)]
pub(in crate::host) struct Observations {
    pending: BTreeMap<Owner, Pending>,
    retrying: bool,
}

impl Observations {
    fn record(
        &mut self,
        host: &SharedHost,
        registry: &SharedRegistry,
        owner: Owner,
        changed: &mut bool,
    ) -> Result<(), String> {
        if let Some(pending) = self.pending.get_mut(&owner) {
            pending.record(host, registry, owner, changed)?;
            self.pending.remove(&owner);
        }
        Ok(())
    }
}

struct Pending {
    source: chat::Session,
    started: Option<Observation>,
    activity: Option<Observation>,
    finished: Option<Observation>,
}

struct Observation {
    update: Update,
    at: u64,
    reporter: Reporter,
}

enum Reporter {
    Provider,
    UnconfirmedStop { provider_key: String },
}

impl Pending {
    fn new(source: chat::Session) -> Self {
        Self {
            source,
            started: None,
            activity: None,
            finished: None,
        }
    }

    fn observe(&mut self, update: Update, reporter: Reporter) {
        if self.finished.is_some() {
            return;
        }
        let observation = Observation {
            update,
            at: now(),
            reporter,
        };
        match observation.update {
            Update::Started { .. } => {
                self.started.get_or_insert(observation);
            }
            // Once a newer activity state is observed, committing the
            // intervening states would only momentarily show outdated status.
            Update::Waiting | Update::Resumed => self.activity = Some(observation),
            Update::Finished { .. } => self.finished = Some(observation),
        }
    }

    fn record(
        &mut self,
        host: &SharedHost,
        registry: &SharedRegistry,
        owner: Owner,
        changed: &mut bool,
    ) -> Result<(), String> {
        let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let exact_actor = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chats
            .get(&owner.session)
            .is_some_and(|record| record.execution_instance == owner.instance);
        if !exact_actor {
            return Ok(());
        }
        let mut run = store.agent_run(owner.run)?;
        let agent = store.agent(run.agent)?;
        if run.state.is_terminal()
            || agent.closed
            || !matches!(&agent.session, Some(HostedSession::Chat(source))
                if same_chat_process(source, &self.source))
            || (run.state == State::Accepted && store.agent_run_is_queued(owner.run)?)
        {
            return Ok(());
        }
        for observation in [&mut self.started, &mut self.activity, &mut self.finished] {
            let Some(Observation {
                update,
                at,
                reporter,
            }) = observation
            else {
                continue;
            };
            let recorded_already = match (&*update, run.state) {
                (Update::Started { provider_key }, State::Running | State::Waiting) => {
                    if run.provider_key.as_ref() != Some(provider_key) {
                        // A different provider turn already owns this run.
                        return Ok(());
                    }
                    true
                }
                // The latest activity can already match the stored state.
                (Update::Waiting, State::Waiting) | (Update::Resumed, State::Running) => true,
                _ => false,
            };
            if !recorded_already {
                let recorded = match reporter {
                    Reporter::Provider => {
                        store.report_agent_run(owner.run, run.revision, update.clone(), *at)?
                    }
                    Reporter::UnconfirmedStop { provider_key } => {
                        if run.provider_key.as_deref() != Some(provider_key.as_str()) {
                            return Ok(());
                        }
                        // A person stopped this exact run. Its unknown outcome
                        // must not be treated as an update's resumable stop.
                        store.update_agent_run(owner.run, run.revision, update.clone(), *at)?
                    }
                };
                *changed |= recorded.revision != run.revision;
                run = recorded;
            }
            // A failed write leaves this observation and its successors here.
            *observation = None;
        }
        Ok(())
    }
}

pub(in crate::host) fn observed(
    host: &SharedHost,
    session: TerminalId,
    instance: Uuid,
    run: RunId,
    update: Update,
) {
    observe(host, session, instance, run, update, Reporter::Provider);
}

pub(in crate::host) fn observed_unconfirmed_stop(
    host: &SharedHost,
    session: TerminalId,
    instance: Uuid,
    run: RunId,
    provider_key: String,
    diagnostic: String,
) {
    observe(
        host,
        session,
        instance,
        run,
        Update::Finished {
            state: State::Interrupted,
            result: ResultSummary {
                diagnostic: Some(diagnostic),
                ..ResultSummary::default()
            },
        },
        Reporter::UnconfirmedStop { provider_key },
    );
}

fn observe(
    host: &SharedHost,
    session: TerminalId,
    instance: Uuid,
    run: RunId,
    update: Update,
    reporter: Reporter,
) {
    let (source, confirmed, continuity, observations) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(record) = state
            .chats
            .get(&session)
            .filter(|record| record.execution_instance == instance)
        else {
            return;
        };
        (
            record.session.clone(),
            record.handle.confirmed_session_id(),
            record.handle.native_continuity(),
            Arc::clone(&state.execution_observations),
        )
    };
    let Ok(registry) = registry(host) else { return };
    save_confirmed_identity(host, &registry, &source, confirmed, continuity);
    let owner = Owner {
        session,
        instance,
        run,
    };
    let mut changed = false;
    {
        // Serialize retries with provider callbacks, with no HostState or
        // registry lock held when acquiring this lock.
        let mut observations = observations.lock().unwrap_or_else(|p| p.into_inner());
        observations
            .pending
            .entry(owner)
            .or_insert_with(|| Pending::new(source))
            .observe(update, reporter);
        if let Err(error) = observations.record(host, &registry, owner, &mut changed) {
            tracing::warn!(%error, %run, "provider execution outcome is awaiting a registry write");
            if !observations.retrying {
                observations.retrying = start_retry(host);
            }
        }
    }
    if changed {
        announce(host, &registry);
    } else {
        crate::host::automations::wake(host);
    }
}

/// The caller has already joined or observed the completed exact actor and
/// still holds its removal or replacement reservation. Closing its registry
/// binding would cancel unfinished runs, so commit its received outcomes first.
pub(in crate::host) fn flush_before_retirement(
    host: &SharedHost,
    session: TerminalId,
    instance: Uuid,
) -> Result<(), String> {
    let observations = Arc::clone(
        &host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .execution_observations,
    );
    let mut observations = observations.lock().unwrap_or_else(|p| p.into_inner());
    let owners: Vec<_> = observations
        .pending
        .keys()
        .copied()
        .filter(|owner| owner.session == session && owner.instance == instance)
        .collect();
    if owners.is_empty() {
        return Ok(());
    }
    let registry = registry(host)?;
    let mut changed = false;
    let result = owners
        .into_iter()
        .try_for_each(|owner| observations.record(host, &registry, owner, &mut changed));
    drop(observations);
    if changed {
        announce(host, &registry);
    }
    result.map_err(|error| {
        tracing::warn!(%error, chat = %session, "could not record provider outcomes before retirement");
        "The provider stopped, but its run outcome still needs to be saved. Retry shortly.".into()
    })
}

fn start_retry(host: &SharedHost) -> bool {
    let host = Arc::downgrade(host);
    match service::spawn("provider-execution-storage", RETRY, move || {
        std::thread::sleep(RETRY);
        let Some(host) = host.upgrade() else {
            return service::Next::Stop;
        };
        retry(&host)
    }) {
        Ok(_) => true,
        Err(error) => {
            tracing::error!(%error, "could not start provider execution storage retries");
            false
        }
    }
}

fn retry(host: &SharedHost) -> service::Next {
    let observations = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        Arc::clone(&state.execution_observations)
    };
    let Ok(registry) = registry(host) else {
        return service::Next::Continue;
    };
    let owners = observations
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .pending
        .keys()
        .copied()
        .collect::<Vec<_>>();
    let mut changed = false;
    for owner in owners {
        let _ = observations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .record(host, &registry, owner, &mut changed);
    }
    let next = {
        let mut observations = observations.lock().unwrap_or_else(|p| p.into_inner());
        observations.retrying = !observations.pending.is_empty();
        if observations.retrying {
            service::Next::Continue
        } else {
            service::Next::Stop
        }
    };
    if changed {
        announce(host, &registry);
    }
    next
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::Provider,
        agent_execution::{Destination, Origin, ResultSummary, Spec, Submit, Surface, Target},
        host::{
            chat::{Record, tests::direct_completion_actor},
            service::test_host,
        },
        model::ProjectKind,
        terminal_ipc::{ClientRequest, ServerResponse, TerminalCloseResult, TerminalDescriptor},
        workspace_model::ModelEdit,
    };

    #[test]
    fn direct_execution_retries_started_and_finished_before_dispatching_the_next_run() {
        check_retry("running", State::Accepted, Teardown::Keep);
        check_retry("succeeded", State::Running, Teardown::Keep);
    }

    #[test]
    fn idle_close_keeps_an_exact_result_until_the_registry_can_write_it() {
        check_retry("succeeded", State::Running, Teardown::Chat);
    }

    #[test]
    fn paired_terminal_close_keeps_its_exact_chat_result_until_the_registry_can_write_it() {
        check_retry("succeeded", State::Running, Teardown::PairedTerminal);
    }

    #[test]
    fn ordinary_shutdown_leaves_an_unsaved_result_interrupted_at_restart() {
        check_retry("succeeded", State::Running, Teardown::Shutdown);
    }

    #[derive(Clone, Copy)]
    enum Teardown {
        Keep,
        Chat,
        PairedTerminal,
        Shutdown,
    }

    fn check_retry(refused: &str, before_retry: State, teardown: Teardown) {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let host = test_host();
        let path = root.path().join("registry.sqlite3");
        let mut store = super::super::Registry::at(&path).unwrap();
        store
            .apply(&ModelEdit::OpenProject {
                repository: root.path().into(),
                name: "Execution retry fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let mut request = Submit {
            name: None,
            destination: Destination::New(Spec {
                provider: Provider::Antigravity,
                account: None,
                target: Target {
                    repository: root.path().into(),
                    directory: root.path().into(),
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            }),
            prompt: "First prompt".into(),
            idempotency_key: "first".into(),
        };
        let first = store.submit_agent(&Origin::User, &request, 1).unwrap();
        assert!(store.claim_agent_dispatch(&first, 2).unwrap());
        let session = TerminalId::new();
        let instance = Uuid::new_v4();
        let (handle, mut launch) = direct_completion_actor("exec /bin/true", root.path(), |_| {});
        launch.provider = Provider::Antigravity;
        crate::test_timing::eventually("the offline provider completes", || handle.is_completed());
        let paired_terminal = if matches!(teardown, Teardown::PairedTerminal) {
            host.lock().unwrap().register_client(17);
            let recipe = crate::model::LaunchRecipe {
                program: "/bin/cat".into(),
                arguments: Vec::new(),
                ..launch.recipe.clone()
            };
            let terminal = TerminalDescriptor::relaunchable(session, recipe, None).session;
            Some(
                crate::host::state::spawn_terminal_view_owned(
                    &host,
                    17,
                    terminal,
                    Default::default(),
                    None,
                    true,
                )
                .unwrap(),
            )
        } else {
            None
        };
        {
            let mut state = host.lock().unwrap();
            let terminal = paired_terminal
                .as_ref()
                .map(|(descriptor, _)| descriptor.session.clone());
            let source = chat::Session {
                id: session,
                launch,
                proof: Some(state.proof().clone()),
                terminal: terminal.clone().map(Box::new),
                owned_codex_listener: None,
                native_continuity: Default::default(),
            };
            store
                .bind_agent(first.agent.id, None, HostedSession::Chat(source.clone()))
                .unwrap();
            state.chats.insert(
                session,
                Record {
                    execution_instance: instance,
                    console_recipe: terminal.map(|terminal| terminal.launch),
                    paired_terminal: paired_terminal.as_ref().map(|(_, handle)| handle.clone()),
                    session: source,
                    handle,
                    source_process: None,
                    subscribers: BTreeMap::from([(17, false)]),
                    observations: Default::default(),
                    completion_observed: false,
                    returning_terminal: false,
                },
            );
        }
        request.destination = Destination::Existing(first.agent.id);
        request.idempotency_key = "second".into();
        let second = store.submit_agent(&Origin::User, &request, 3).unwrap();
        assert!(host.lock().unwrap().install_model(store));
        let registry = registry(&host).unwrap();
        registry
            .lock()
            .unwrap()
            .fixture_connection()
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER refuse_execution_state BEFORE UPDATE ON main.agent_runs
                     WHEN OLD.id = '{}' AND NEW.state = '{refused}'
                     BEGIN SELECT RAISE(ABORT, 'fixture registry write refusal'); END;",
                first.run.id
            ))
            .unwrap();
        let stored = |run| registry.lock().unwrap().agent_run(run).unwrap();
        let notify = |instance, run, update| {
            crate::host::chat::changed_owned(
                &Arc::downgrade(&host),
                session,
                instance,
                chat::runtime::Update::Execution { run, update },
            )
        };
        let started = |key: &str| Update::Started {
            provider_key: key.into(),
        };
        let finished = |text: &str| Update::Finished {
            state: State::Succeeded,
            result: ResultSummary {
                text: text.into(),
                ..Default::default()
            },
        };
        notify(instance, first.run.id, started("first-turn"));
        notify(instance, first.run.id, Update::Waiting);
        notify(instance, first.run.id, Update::Resumed);
        notify(instance, first.run.id, finished("first result"));
        if matches!(teardown, Teardown::Shutdown) {
            let shutdown_host = Arc::clone(&host);
            let refusal = crate::test_timing::returns(
                "ordinary shutdown reports the unsaved provider result",
                move || {
                    shutdown_host.lock().unwrap().graceful_shutdown();
                    crate::host::finish_chat_shutdown(&shutdown_host)
                },
            )
            .unwrap_err();
            assert!(refusal.contains("run outcome still needs to be saved"));
            assert_eq!(stored(first.run.id).state, before_retry);
            // The prior connection's TEMP trigger continues to refuse its
            // pending success while a replacement performs startup recovery.
            let mut restarted = super::super::Registry::at(&path).unwrap();
            restarted.interrupt_unproven_agent_runs(5).unwrap();
            let interrupted = restarted.agent_run(first.run.id).unwrap();
            assert_eq!(interrupted.state, State::Interrupted);
            assert!(
                interrupted
                    .result
                    .diagnostic
                    .as_deref()
                    .is_some_and(|diagnostic| diagnostic.contains("effects may have occurred"))
            );
            let queued = restarted.queued_agent_runs().unwrap();
            assert_eq!(queued.len(), 1);
            assert_eq!(queued[0].run.id, second.run.id);
            return;
        }
        let close_while_pending = matches!(teardown, Teardown::Chat | Teardown::PairedTerminal);
        let close = || {
            let host = Arc::clone(&host);
            crate::test_timing::returns("close of the completed fixture actor", move || {
                match teardown {
                    Teardown::Chat => crate::host::chat::process(
                        &host,
                        17,
                        ClientRequest::ChatClose { chat_id: session },
                    ),
                    Teardown::PairedTerminal => crate::host::client::process_request(
                        &host,
                        17,
                        ClientRequest::CloseTerminalChecked {
                            terminal_id: session,
                            allow_active: true,
                        },
                    )
                    .map(|(response, _, _)| response),
                    _ => unreachable!(),
                }
            })
        };
        if close_while_pending {
            for _ in 0..2 {
                let Err(refusal) = close() else {
                    panic!("the pane closed before its exact result could be saved");
                };
                assert!(refusal.retryable);
                assert!(
                    refusal
                        .message
                        .contains("run outcome still needs to be saved")
                );
                assert_eq!(
                    host.lock().unwrap().chats[&session].execution_instance,
                    instance
                );
                if let Some((_, terminal)) = &paired_terminal {
                    assert!(
                        host.lock().unwrap().terminals[&session]
                            .handle
                            .same_worker(terminal)
                    );
                }
                assert!(
                    !registry
                        .lock()
                        .unwrap()
                        .agent(first.agent.id)
                        .unwrap()
                        .closed
                );
            }
        }
        {
            let store = registry.lock().unwrap();
            assert_eq!(store.agent_run(first.run.id).unwrap().state, before_retry);
            assert!(store.queued_agent_runs().unwrap().is_empty());
            store
                .fixture_connection()
                .execute_batch("DROP TRIGGER refuse_execution_state")
                .unwrap();
        }
        if close_while_pending {
            assert!(matches!(
                close().unwrap(),
                ServerResponse::ChatClosed { .. }
                    | ServerResponse::TerminalCloseChecked {
                        outcome: TerminalCloseResult::Closed,
                        ..
                    }
            ));
            assert!(!host.lock().unwrap().chats.contains_key(&session));
        } else {
            crate::test_timing::eventually(
                "the first result is written by the retry worker",
                || stored(first.run.id).state == State::Succeeded,
            );
        }
        let done = stored(first.run.id);
        assert_eq!(done.state, State::Succeeded);
        assert_eq!(done.provider_key.as_deref(), Some("first-turn"));
        assert_eq!(done.result.text, "first result");
        if close_while_pending {
            assert!(
                registry
                    .lock()
                    .unwrap()
                    .agent(first.agent.id)
                    .unwrap()
                    .closed
            );
            assert_eq!(stored(second.run.id).state, State::Cancelled);
            return;
        }
        {
            let mut store = registry.lock().unwrap();
            let queued = store.queued_agent_runs().unwrap();
            assert_eq!(queued.len(), 1);
            assert_eq!(queued[0].run.id, second.run.id);
            assert!(store.claim_agent_dispatch(&queued[0], 4).unwrap());
        }
        notify(Uuid::new_v4(), second.run.id, started("wrong actor"));
        notify(instance, first.run.id, finished("old outcome"));
        let next = stored(second.run.id);
        assert_eq!(next.state, State::Accepted);
        assert!(next.provider_key.is_none());
        notify(instance, second.run.id, started("second-turn"));
        notify(instance, second.run.id, finished("second result"));
        assert_eq!(stored(first.run.id), done);
        let done = stored(second.run.id);
        assert_eq!(done.state, State::Succeeded);
        assert_eq!(done.provider_key.as_deref(), Some("second-turn"));
        assert_eq!(done.result.text, "second result");
    }
}
