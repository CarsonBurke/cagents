//! Exact-worker reservations fence attachment while automatic cleanup runs.
use super::*;
use std::collections::HashSet;

/// The listener needs only workers that have released ownership. Notices
/// include the execution instance because a terminal ID can be reused before
/// the listener gets around to draining its inbox.
pub(super) struct Completions {
    sender: crossbeam_channel::Sender<(TerminalId, uuid::Uuid)>,
    receiver: crossbeam_channel::Receiver<(TerminalId, uuid::Uuid)>,
    observed: BTreeMap<TerminalId, Instant>,
}

impl Default for Completions {
    fn default() -> Self {
        let (sender, receiver) = crossbeam_channel::unbounded();
        Self {
            sender,
            receiver,
            observed: BTreeMap::new(),
        }
    }
}

impl Completions {
    pub(super) fn watch(&mut self, id: TerminalId, handle: &TerminalHandle) {
        self.observed.remove(&id);
        let sender = self.sender.clone();
        let instance = handle.execution_instance();
        handle.observe_completion(move || {
            if sender.send((id, instance)).is_ok() {
                crate::daemon::wake();
            }
        });
    }
}

enum RetentionVisit {
    Handoff,
    Terminal,
}

pub(in crate::host) struct Retirement {
    pub(in crate::host) handle: TerminalHandle,
    pub(in crate::host) ticket: uuid::Uuid,
    pub(in crate::host) failure: Option<String>,
    // An explicit close owns its response and final compaction. Automatic
    // maintenance must not consume that request's exact ticket underneath it.
    pub(in crate::host) explicit_close: bool,
}

impl Retirement {
    pub(in crate::host) fn submitting(handle: TerminalHandle) -> Self {
        Self {
            handle,
            ticket: uuid::Uuid::new_v4(),
            failure: None,
            explicit_close: false,
        }
    }

    pub(in crate::host) fn explicit_close(handle: TerminalHandle) -> Self {
        Self {
            explicit_close: true,
            ..Self::submitting(handle)
        }
    }
}

/// Owned map of pending terminal retirements that mirrors active non-failed
/// reservations into [`presentation::SharedPresentation`] so retention checks
/// run without acquiring `HostMutex<HostState>`.
pub(in crate::host) struct TerminalRetirements {
    entries: BTreeMap<TerminalId, Retirement>,
    presentation: presentation::SharedPresentation,
}

impl TerminalRetirements {
    pub(super) fn new(presentation: presentation::SharedPresentation) -> Self {
        Self {
            entries: BTreeMap::new(),
            presentation,
        }
    }

    pub(in crate::host) fn insert(
        &mut self,
        id: TerminalId,
        entry: Retirement,
    ) -> Option<Retirement> {
        let active = entry.failure.is_none().then(|| entry.handle.clone());
        self.presentation.set_retiring(id, active);
        self.entries.insert(id, entry)
    }

    pub(in crate::host) fn remove(&mut self, id: &TerminalId) -> Option<Retirement> {
        self.presentation.set_retiring(*id, None);
        self.entries.remove(id)
    }

    pub(in crate::host) fn mutate<R>(
        &mut self,
        id: &TerminalId,
        update: impl FnOnce(&mut Retirement) -> R,
    ) -> Option<R> {
        let entry = self.entries.get_mut(id)?;
        let result = update(entry);
        let active = entry.failure.is_none().then(|| entry.handle.clone());
        self.presentation.set_retiring(*id, active);
        Some(result)
    }
}

impl std::ops::Deref for TerminalRetirements {
    type Target = BTreeMap<TerminalId, Retirement>;

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl<'a> IntoIterator for &'a TerminalRetirements {
    type Item = (&'a TerminalId, &'a Retirement);
    type IntoIter = std::collections::btree_map::Iter<'a, TerminalId, Retirement>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter()
    }
}

impl HostState {
    pub(in crate::host) fn ensure_retention_available(
        &self,
        ids: &[TerminalId],
    ) -> Result<(), ProtocolError> {
        self.presentation.ensure_retention_available(ids)
    }

    pub(in crate::host) fn retire_terminal_if_current(
        &mut self,
        id: TerminalId,
        expected: &TerminalHandle,
    ) -> Option<(TerminalRecord, Option<Retirement>)> {
        if self
            .terminals
            .get(&id)
            .is_some_and(|record| record.handle.same_worker(expected))
        {
            let record = self.retire_terminal(id)?;
            let reservation = if self
                .terminal_retirements
                .get(&id)
                .is_some_and(|entry| entry.handle.same_worker(expected))
            {
                self.terminal_retirements.remove(&id)
            } else {
                None
            };
            self.retry_failed_ordinary_exit_cleanup();
            Some((record, reservation))
        } else {
            None
        }
    }

    pub(super) fn remove_terminal_record(&mut self, id: TerminalId) -> Option<TerminalRecord> {
        self.terminal_completions.observed.remove(&id);
        let removed = self.terminals.remove(&id);
        if removed.is_some() {
            self.inventory_changed();
        }
        removed
    }

    pub(in crate::host) fn observe_completed_terminals(&mut self, now: Instant) {
        let completions = &mut self.terminal_completions;
        for (id, instance) in completions.receiver.try_iter() {
            if self.terminals.get(&id).is_some_and(|record| {
                record.handle.execution_instance() == instance && record.handle.is_completed()
            }) {
                completions.observed.entry(id).or_insert(now);
            }
        }
    }

    fn protected_without_handoff_replacements(
        &self,
        id: TerminalId,
        handle: &TerminalHandle,
    ) -> bool {
        // A failed startup, held original, or held agent still owns this
        // recovery slot. Keep the record reachable until explicit Close or
        // adoption settles that custody.
        self.startup_custody.protects_terminal(&id)
            || self.publication_pending.contains_key(&id)
            || self.presentation.has_subscribers(id)
            || self.handoff_terminals.contains_key(&id)
            || self.chats.contains_key(&id)
            || self.chats.values().any(|record| {
                record
                    .paired_terminal
                    .as_ref()
                    .is_some_and(|paired| paired.same_worker(handle))
                    || record
                        .session()
                        .terminal
                        .as_ref()
                        .is_some_and(|terminal| terminal.id == id)
            })
            || self.chat_handoffs.contains_key(&id)
            || self.chat_spawning.contains_key(&id)
            || self.chat_bindings.contains_key(&id)
            || self.native_closing.contains_key(&id)
            || self.native_actor_startups.contains_key(&id)
            || super::super::chat::terminal_claim_pending(self, id)
            || !self.native_adoption_failures.is_empty()
    }

    /// Whether in-memory daemon custody, holds, handoffs, or chat ownership
    /// (including cross-ID paired terminals) still protects `id` (`handle`)
    /// from automatic terminal retirement.
    pub(in crate::host) fn terminal_retention_protected(
        &self,
        id: TerminalId,
        handle: &TerminalHandle,
    ) -> bool {
        self.protected_without_handoff_replacements(id, handle)
            || self
                .chat_handoffs
                .values()
                .any(|receipt| receipt.replacement().id == id)
    }

    fn retention_candidate(
        &self,
        id: TerminalId,
        record: &TerminalRecord,
        replacements: &HashSet<TerminalId>,
    ) -> bool {
        !self.shutting_down()
            && !self.is_shutting_down()
            && self.upgrade.is_none()
            // A failed worker join or holder release can revoke completion.
            && record.handle.is_completed()
            && !self.terminal_retirements.contains_key(&id)
            // Return-to-terminal receipts are keyed by the original chat,
            // while their replacement has its own terminal identity.
            && !replacements.contains(&id)
            && !self.protected_without_handoff_replacements(id, &record.handle)
    }

    fn retention_candidates<'a>(
        &'a self,
        pinned: &'a BTreeSet<TerminalId>,
    ) -> impl Iterator<Item = (TerminalId, Instant, &'a TerminalRecord)> + 'a {
        self.retention_candidates_observed(pinned, |_| {})
    }

    fn retention_candidates_observed<'a>(
        &'a self,
        pinned: &'a BTreeSet<TerminalId>,
        mut visit: impl FnMut(RetentionVisit) + 'a,
    ) -> impl Iterator<Item = (TerminalId, Instant, &'a TerminalRecord)> + 'a {
        // Several deadline/expiry traversals run under HostState's lock. Do not
        // rescan every retained handoff for each unrelated completed terminal.
        // This membership belongs only to this borrow, so new/removed receipts
        // are observed by the next traversal without a persistent cache.
        let mut replacements = None;
        self.terminal_completions
            .observed
            .iter()
            .filter_map(move |(&id, &at)| {
                visit(RetentionVisit::Terminal);
                if pinned.contains(&id) {
                    return None;
                }
                let replacements = replacements.get_or_insert_with(|| {
                    self.chat_handoffs
                        .values()
                        .map(|receipt| {
                            visit(RetentionVisit::Handoff);
                            receipt.replacement().id
                        })
                        .collect()
                });
                let record = self.terminals.get(&id)?;
                self.retention_candidate(id, record, replacements)
                    .then_some((id, at, record))
            })
    }

    pub(in crate::host) fn terminal_retention_deadline(
        &self,
        retention: Duration,
        pinned: &BTreeSet<TerminalId>,
    ) -> Option<Instant> {
        self.retention_candidates(pinned)
            .filter_map(|(_, at, _)| at.checked_add(retention))
            .min()
    }

    pub(in crate::host) fn expired_terminal_handles(
        &self,
        now: Instant,
        retention: Duration,
        pinned: &BTreeSet<TerminalId>,
    ) -> Vec<(TerminalId, TerminalHandle)> {
        self.retention_candidates(pinned)
            .filter(|(_, at, _)| at.checked_add(retention).is_some_and(|at| at <= now))
            .map(|(id, _, record)| (id, record.handle.clone()))
            .collect()
    }

    pub(in crate::host) fn development_idle(&self) -> bool {
        self.clients.is_empty()
            && self.terminals.is_empty()
            && self.terminal_retirements.is_empty()
            && self.spawning.is_empty()
            && self.browser_logins_spawning.is_empty()
            && self.chat_spawning.is_empty()
            && self.chat_bindings.is_empty()
            && self.execution_startups.is_empty()
            && self.native_closing.is_empty()
            && self.chat_handoffs.is_empty()
            && self.native_actor_startups.is_empty()
            && self.native_adoption_failures.is_empty()
            && self.upgrade.is_none()
            && !self.shutting_down()
            && !self.is_shutting_down()
            && !self
                .chats
                .values()
                .any(|record| record.handle().owns_work() || record.returning_terminal())
            && self
                .account_lifecycle
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty()
            && self
                .worktree_removals
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty()
            && !self.worktree_restores.running()
            && !crate::daemon::child_reaper::has_outstanding_ownership()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BootId, HostIncarnation, HostSessionId, LaunchRecipe};

    fn observed_candidates(
        state: &HostState,
        pinned: &BTreeSet<TerminalId>,
    ) -> BTreeSet<TerminalId> {
        let mut handoffs = 0;
        let mut terminals = 0;
        let ids = state
            .retention_candidates_observed(pinned, |visit| match visit {
                RetentionVisit::Handoff => handoffs += 1,
                RetentionVisit::Terminal => terminals += 1,
            })
            .map(|(id, ..)| id)
            .collect();
        assert_eq!(
            handoffs,
            if state
                .terminal_completions
                .observed
                .keys()
                .all(|id| pinned.contains(id))
            {
                0
            } else {
                state.chat_handoffs.len()
            }
        );
        assert_eq!(terminals, state.terminal_completions.observed.len());
        ids
    }

    #[test]
    fn retention_tracks_only_the_registered_workers_that_complete() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("retention-completion-test"),
            boot_id: BootId::new("retention-completion-test"),
            host_incarnation: HostIncarnation::new("retention-completion-test"),
        });
        let recipe = LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), "IFS= read -r line".into()],
            working_directory: directory.path().to_owned(),
            environment: BTreeMap::new(),
            unset_environment: Default::default(),
        };
        let session = TerminalSession {
            id: TerminalId::new(),
            launch: recipe.clone(),
            owned_codex_listener: None,
            predecessor: None,
            recovery_origin: None,
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
        };
        let mut install = || {
            let handle =
                TerminalHandle::spawn(session.clone(), TerminalConfig::default(), |_| {}).unwrap();
            state
                .install_startup_parent(
                    None,
                    session.clone(),
                    handle.clone(),
                    false,
                    None,
                    None,
                    None,
                )
                .unwrap();
            handle
        };
        let original = install();
        original.shutdown().unwrap();
        assert!(original.is_completed());
        // Replace the record before draining the old worker's notification.
        let replacement = install();
        let completed = Instant::now();
        state.observe_completed_terminals(completed);
        let pinned = BTreeSet::new();
        assert!(!replacement.is_completed());
        assert!(observed_candidates(&state, &pinned).is_empty());
        assert_eq!(
            state.terminal_retention_deadline(Duration::ZERO, &pinned),
            None
        );

        replacement.shutdown().unwrap();
        assert!(replacement.is_completed());
        state.observe_completed_terminals(completed);
        let expired = state.expired_terminal_handles(completed, Duration::ZERO, &pinned);
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].0, session.id);
        assert!(expired[0].1.same_worker(&replacement));

        state.retire_terminal(session.id).unwrap();
        assert!(observed_candidates(&state, &pinned).is_empty());
    }

    #[test]
    fn retention_traversal_projects_each_handoff_once_and_preserves_original_exclusions() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("retention-traversal-test"),
            boot_id: BootId::new("retention-traversal-test"),
            host_incarnation: HostIncarnation::new("retention-traversal-test"),
        });
        state.register_client(1);
        let mut sessions = Vec::new();
        let mut handles = Vec::new();
        for _ in 0..3 {
            let recipe = LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: vec!["-c".into(), "exit 0".into()],
                working_directory: directory.path().to_owned(),
                environment: BTreeMap::new(),
                unset_environment: Default::default(),
            };
            let session = TerminalSession {
                id: TerminalId::new(),
                launch: recipe.clone(),
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                transcript_path: None,
                resume_hint: None,
                continuity: TerminalContinuity::RelaunchAvailable {
                    recipe,
                    last_exit: None,
                },
            };
            let handle =
                TerminalHandle::spawn(session.clone(), TerminalConfig::default(), |_| {}).unwrap();
            handle.shutdown().unwrap();
            assert!(handle.is_completed());
            state.reserve_spawn(session.id).unwrap();
            state
                .finish_spawn(1, session.clone(), handle.clone(), false)
                .unwrap();
            sessions.push(session);
            handles.push(handle);
        }
        drop(state.unregister_client(1));
        let completed = Instant::now();
        state.observe_completed_terminals(completed);
        let retention = Duration::from_secs(10);
        let deadline = completed + retention;
        let empty = BTreeSet::new();
        let all = sessions
            .iter()
            .map(|session| session.id)
            .collect::<BTreeSet<_>>();
        let handoff = |chat_id, replacement: &TerminalSession| {
            crate::host::chat::TerminalHandoff::new(
                crate::chat::Session {
                    id: chat_id,
                    launch: crate::chat::Launch {
                        provider: crate::agent::Provider::Claude,
                        recipe: replacement.launch.clone(),
                        session_id: Some("retention-policy-metadata".into()),
                        draft_model: None,
                    },
                    proof: None,
                    terminal: None,
                    owned_codex_listener: None,
                    native_continuity: Default::default(),
                },
                replacement.clone(),
                1,
                BTreeMap::new(),
                deadline,
            )
        };
        // These are retained transition metadata, not extra providers or PTYs.
        // Their replacement IDs are initially unrelated to all three workers.
        for _ in 0..48 {
            let chat_id = TerminalId::new();
            let mut replacement = sessions[0].clone();
            replacement.id = TerminalId::new();
            state
                .chat_handoffs
                .insert(chat_id, handoff(chat_id, &replacement));
        }
        assert_eq!(observed_candidates(&state, &empty), all);
        assert_eq!(
            state.terminal_retention_deadline(retention, &empty),
            Some(deadline)
        );
        assert!(
            state
                .expired_terminal_handles(completed, retention, &empty)
                .is_empty()
        );
        let expired = state.expired_terminal_handles(deadline, retention, &empty);
        assert_eq!(
            expired.iter().map(|(id, _)| *id).collect::<BTreeSet<_>>(),
            all
        );
        for (id, handle) in expired {
            assert!(handle.same_worker(&state.terminals[&id].handle));
        }

        let replacement = sessions[2].id;
        let mut expected = all.clone();
        expected.remove(&replacement);
        for _ in 0..2 {
            let chat_id = TerminalId::new();
            state
                .chat_handoffs
                .insert(chat_id, handoff(chat_id, &sessions[2]));
        }
        assert_eq!(observed_candidates(&state, &empty), expected);
        assert_eq!(
            state
                .expired_terminal_handles(deadline, retention, &empty)
                .iter()
                .map(|(id, _)| *id)
                .collect::<BTreeSet<_>>(),
            expected
        );
        assert_eq!(
            observed_candidates(&state, &BTreeSet::from([replacement])),
            expected
        );
        let original = sessions[1].id;
        let mut unrelated = sessions[0].clone();
        unrelated.id = TerminalId::new();
        state
            .chat_handoffs
            .insert(original, handoff(original, &unrelated));
        expected.remove(&original);
        assert_eq!(observed_candidates(&state, &empty), expected);
        let only = sessions[0].id;
        assert_eq!(
            observed_candidates(&state, &BTreeSet::from([only])),
            BTreeSet::new()
        );
        let pinned = BTreeSet::from([only]);
        assert_eq!(state.terminal_retention_deadline(retention, &pinned), None);
        assert!(
            state
                .expired_terminal_handles(deadline, retention, &pinned)
                .is_empty()
        );
        state.startup_custody.insert(only);
        assert!(observed_candidates(&state, &empty).is_empty());
        state.startup_custody.remove(&only);
        state
            .presentation
            .lock()
            .subscriptions
            .attach(2, only, TerminalVisibility::Hidden);
        assert!(observed_candidates(&state, &empty).is_empty());
        state.presentation.lock().subscriptions.detach(2, only);
        state
            .terminal_retirements
            .insert(only, Retirement::submitting(handles[0].clone()));
        assert!(observed_candidates(&state, &empty).is_empty());
        state.terminal_retirements.remove(&only);
        assert_eq!(observed_candidates(&state, &empty), expected);
        state.set_shutting_down(true);
        assert!(observed_candidates(&state, &empty).is_empty());
        state.set_shutting_down(false);
        state.set_shutdown_requested(true);
        assert!(observed_candidates(&state, &empty).is_empty());
        state.set_shutdown_requested(false);

        // No retained cache may keep a removed receipt's replacement excluded.
        state.chat_handoffs.clear();
        assert_eq!(observed_candidates(&state, &empty), all);
        assert_eq!(
            state.terminal_retention_deadline(retention, &empty),
            Some(deadline)
        );
        assert_eq!(state.terminals.len(), 3);
        for (session, handle) in sessions.iter().zip(&handles) {
            assert!(state.terminals[&session.id].handle.same_worker(handle));
        }
    }

    #[test]
    fn retention_checks_and_dropped_history_recheck_do_not_block_on_host_mutex() {
        let directory = tempfile::tempdir().unwrap();
        let host = Arc::new(HostLock::new(HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("retention-leaf-test"),
            boot_id: BootId::new("retention-leaf-test"),
            host_incarnation: HostIncarnation::new("retention-leaf-test"),
        })));
        let id = TerminalId::new();
        let recipe = LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), "exit 0".into()],
            working_directory: directory.path().to_owned(),
            environment: BTreeMap::new(),
            unset_environment: Default::default(),
        };
        let session = TerminalSession {
            id,
            launch: recipe.clone(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
        };
        let handle =
            TerminalHandle::spawn(session.clone(), TerminalConfig::default(), |_| {}).unwrap();
        {
            let mut state = host.lock().unwrap();
            state.register_client(1);
            state.reserve_spawn(id).unwrap();
            state
                .finish_spawn(1, session, handle.clone(), false)
                .unwrap();
            state
                .terminal_retirements
                .insert(id, Retirement::submitting(handle.clone()));
        }

        // Hold HostMutex<HostState> while checking retention availability and
        // dropped-session history recheck: neither may block on HostMutex.
        {
            let _host_guard = host.lock().unwrap();
            assert!(host.ensure_retention_available(&[id]).is_err());
            host.recheck_dropped_session_ids(&[id]);
        }

        // Setting a failure on the retirement unblocks retention checks.
        {
            let mut state = host.lock().unwrap();
            state.terminal_retirements.mutate(&id, |entry| {
                entry.failure = Some("cleanup failed".into());
            });
        }
        {
            let _host_guard = host.lock().unwrap();
            assert!(host.ensure_retention_available(&[id]).is_ok());
        }
        let _ = handle.shutdown();
    }

    #[test]
    fn retention_excludes_held_originals_held_agents_handoffs_and_cross_id_chats() {
        let mut state = HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("retention-holds-test"),
            boot_id: BootId::new("retention-holds-test"),
            host_incarnation: HostIncarnation::new("retention-holds-test"),
        });
        let recipe = LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), "exit 0".into()],
            working_directory: "/fixture".into(),
            environment: BTreeMap::new(),
            unset_environment: Default::default(),
        };
        let session = TerminalSession {
            id: TerminalId::new(),
            launch: recipe.clone(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: recipe.clone(),
                last_exit: None,
            },
        };
        let id = session.id;
        let worker = crate::terminal::RenderStreamFixture::new(|_| {});
        worker.complete();
        state.register_client(1);
        state.reserve_spawn(id).unwrap();
        state
            .finish_spawn(1, session.clone(), worker.handle.clone(), false)
            .unwrap();
        drop(state.unregister_client(1));
        state.observe_completed_terminals(Instant::now());

        let empty = BTreeSet::new();
        let expected = BTreeSet::from([id]);
        assert_eq!(observed_candidates(&state, &empty), expected);
        assert!(!state.terminal_retention_protected(id, &worker.handle));

        // 1. Individually held original (`held`, not `ids`) stays protected
        // while `StartupCustody::contains` preserves its exact semantics.
        state.hold_original(id, "source publication failed".into());
        assert!(!state.startup_custody.contains(&id));
        assert!(state.startup_custody.holds_original(&id));
        assert!(state.terminal_retention_protected(id, &worker.handle));
        assert!(observed_candidates(&state, &empty).is_empty());
        assert!(state.startup_custody.remove(&id));
        assert_eq!(observed_candidates(&state, &empty), expected);

        let held_agent = |sources| HeldAgent {
            agent: None,
            title: None,
            reason: "console reconnect failed".into(),
            helper: crate::daemon::holder_registry::Process {
                pid: i32::MAX - 1,
                start: 1,
            },
            sources,
            runs: None,
        };
        let chat_session = |chat_id, paired: Option<TerminalSession>| crate::chat::Session {
            id: chat_id,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: recipe.clone(),
                session_id: Some("retention-cross-id".into()),
                draft_model: None,
            },
            proof: None,
            terminal: paired.map(Box::new),
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };

        // 2. Held agent's same-ID console stays protected until settled.
        state.hold_agent(id, held_agent(Vec::new()));
        assert!(!state.startup_custody.contains(&id));
        assert!(state.startup_custody.holds_agent_terminal(&id));
        assert!(state.terminal_retention_protected(id, &worker.handle));
        assert!(observed_candidates(&state, &empty).is_empty());
        state.settle_native_adoption(id);
        assert_eq!(observed_candidates(&state, &empty), expected);

        // 3. Held agent referencing a cross-ID paired terminal stays protected.
        let chat_id = TerminalId::new();
        assert_ne!(chat_id, id);
        let paired_chat = chat_session(chat_id, Some(session));
        state.hold_agent(chat_id, held_agent(vec![paired_chat.clone()]));
        assert!(state.startup_custody.holds_agent_terminal(&id));
        assert!(state.terminal_retention_protected(id, &worker.handle));
        assert!(observed_candidates(&state, &empty).is_empty());
        state.settle_native_adoption(chat_id);
        assert_eq!(observed_candidates(&state, &empty), expected);

        // 4. `handoff_terminals` target stays protected until handoff settles.
        state.handoff_terminals.insert(id, chat_id);
        assert!(state.terminal_retention_protected(id, &worker.handle));
        assert!(observed_candidates(&state, &empty).is_empty());
        state.handoff_terminals.remove(&id);
        assert_eq!(observed_candidates(&state, &empty), expected);

        // 5. Cross-ID chat referencing the terminal by descriptor or worker.
        let insert_chat = |state: &mut HostState,
                           chat: &crate::chat::Session,
                           paired: Option<TerminalHandle>| {
            let (chat_handle, _) = crate::chat::runtime::Handle::fixture_remote_attachment_pair();
            let stream = crate::host::chat::presentation::ChatStream::shared(
                chat_handle,
                uuid::Uuid::nil(),
                chat,
                Default::default(),
                Default::default(),
            );
            state.chats.insert(
                chat.id,
                crate::host::chat::Record {
                    console_recipe: None,
                    paired_terminal: paired,
                    source_process: None,
                    completion_observed: false,
                    stream,
                },
            );
        };
        insert_chat(&mut state, &paired_chat, None);
        assert!(state.terminal_retention_protected(id, &worker.handle));
        assert!(observed_candidates(&state, &empty).is_empty());
        state.chats.remove(&chat_id);
        assert_eq!(observed_candidates(&state, &empty), expected);

        let worker_chat_id = TerminalId::new();
        let worker_chat = chat_session(worker_chat_id, None);
        let handle = worker.handle.clone();
        insert_chat(&mut state, &worker_chat, Some(handle));
        assert!(state.terminal_retention_protected(id, &worker.handle));
        assert!(observed_candidates(&state, &empty).is_empty());
        state.chats.remove(&worker_chat_id);
        assert_eq!(observed_candidates(&state, &empty), expected);

        // 6. Cross-ID spawning chat claiming the terminal stays protected.
        state.chat_spawning.insert(chat_id, paired_chat);
        assert!(state.terminal_retention_protected(id, &worker.handle));
        assert!(observed_candidates(&state, &empty).is_empty());
        state.chat_spawning.remove(&chat_id);
        assert_eq!(observed_candidates(&state, &empty), expected);
    }
}
