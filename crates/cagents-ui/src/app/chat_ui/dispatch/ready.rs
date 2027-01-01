use super::*;

/// What Resume says when the folder it needs is still gone.
const FOLDER_STILL_MISSING: &str =
    "That folder still isn't there. Restore it, then press Retry again.";

/// Whether a same-service `ChatAttach` refusal means the background service
/// no longer hosts that chat at all, as opposed to an explicit close
/// tombstone, a live cleanup attachment, a startup hold, or an account
/// refusal.
fn agent_attach_chat_missing(failure: &chat::StartFailure) -> bool {
    failure.recovery == chat::Recovery::Blocked
        && (failure.message.starts_with("Exact native chat not found")
            || failure.message
                == "The actor belongs to a managed agent; use its supported owned-agent close operation")
}

impl Cagents {
    pub(super) fn handle_chat_ready(&mut self, target: Target, ready: Ready) -> Task<Message> {
        let result = ready.0.lock().ok().and_then(|mut ready| ready.take());
        let Some(result) = result else {
            return Task::none();
        };
        let agent_attach_fallback = self.chat_ui.agent_attach_fallbacks.remove(&target);
        if let Some(session) = self.chat_ui.abandoned.remove(&target) {
            // The card was closed while this start was in flight.
            // Whatever the start produced is given up now; a failed
            // start is still checked against the inventory, because a
            // lost reply is not proof the daemon started nothing.
            if let Some(rollback) = self.chat_ui.first_send_rollbacks.get_mut(&target.card)
                && rollback.target == target
            {
                if let Ok(handle) = &result {
                    rollback.started = handle.session();
                }
                return self.end_chat_at(target, result.ok(), Some(session), retire_conversation);
            }
            return self.retire_chat(target.card, result.ok(), Some(session));
        }
        // Drain replica-only debt while the current start phase still
        // supplies the snapshot's admission projection. Recovery below
        // can commit identity authority without a complete snapshot, for a
        // card that storage may hold as closed until the deferred save of its
        // reopening.
        if let Some(Phase::Starting(attempt)) = self.chat_ui.phases.get(&target.card)
            && attempt.target == target
        {
            // A move to another account starts as the replacement already.
            if attempt.recovery.is_some()
                || matches!(&result, Ok(handle) if handle.session() != attempt.session)
            {
                self.save_deferred();
            } else {
                self.materialize_replica_snapshot();
            }
        }
        let Some(Phase::Starting(mut attempt)) = self
            .chat_ui
            .finish(target, |phase| matches!(phase, Phase::Starting(_)))
        else {
            return Task::none();
        };
        if result.is_err()
            && let Some(recovery) = &attempt.recovery
            && self.workspace_model.views.iter().any(|view| {
                view.panes.iter().any(|pane| {
                    pane.id == target.card
                        && matches!(&pane.kind, CardKind::Chat(shown)
                            if recovery.opened(&attempt.session, shown))
                })
            })
        {
            // The conversation did move, and only the answer was lost. Attach
            // to it, with what is typed here.
            return self.reconcile_shared_views();
        }
        let (account_source, account_committed, automatic_submit) = match attempt.recovery.take() {
            Some(recovery) => (Some(recovery.source), recovery.committed, recovery.submit),
            None => (None, false, None),
        };
        let upgrade = result
            .as_ref()
            .ok()
            .and_then(|handle| handle.authenticated_upgrade_recovery());
        let resumed_source = result
            .as_ref()
            .ok()
            .and_then(|handle| handle.resumed_from())
            .cloned();
        if !self.card_state(target.card).is_some_and(|card| {
            card.existence.is_open()
                && match &card.kind {
                    CardKind::Chat(session) => {
                        attempt.shared_attachment.as_ref().map_or_else(
                            || {
                                account_source
                                    .as_ref()
                                    .or(upgrade.map(|recovery| recovery.source()))
                                    .or(resumed_source.as_ref())
                                    .map_or(session.id == attempt.session.id, |source| {
                                        session == source
                                            || upgrade.is_some_and(|recovery| {
                                                // The workspace can publish the exact
                                                // successor before this reply arrives.
                                                source == recovery.source()
                                                    && session == recovery.replacement()
                                            })
                                    })
                            },
                            |attachment| session == attachment.session(),
                        )
                    }
                    CardKind::Terminal(session) => {
                        attempt.session.terminal.as_ref().is_some_and(|source| {
                            source.id == session.id && source.launch == session.launch
                        })
                    }
                    _ => false,
                }
        }) {
            if let Some(attachment) = &attempt.shared_attachment {
                // A late handle can only detach. The new projection
                // must qualify independently before using this draft.
                drop(result);
                let retained = self.retain_shared_upgrade_source(target.card, attachment.session());
                self.persist();
                return retained.0;
            }
            let terminal_changed = self.card_state(target.card).is_some_and(|card| {
                card.existence.is_open()
                    && matches!(&card.kind, CardKind::Terminal(current)
                        if attempt.session.terminal.as_ref().is_some_and(|source|
                            source.id != current.id || source.launch != current.launch))
            });
            // The conversation may have started, but this card can no longer
            // hold it. Leaving it alone left a daemon writer and its
            // provider process running with nothing on screen able to
            // reach them, so the start is undone here.
            let cleanup = match result {
                Ok(handle) if self.shared_views.attached.contains(&target.card) => {
                    // This was an attachment to a daemon-owned shared actor.
                    // A peer removing its pane only detaches this client.
                    drop(handle);
                    Task::none()
                }
                Ok(handle) => self.retire_chat(target.card, Some(handle), None),
                Err(_) => {
                    // A winning peer may have gained proof while this start was
                    // pending. Finish the attachment its model edge deferred.
                    self.adopt_stored_draft_session(target.card)
                }
            };
            if terminal_changed {
                return Task::batch([
                    cleanup,
                    self.drain_terminal(target.card, 0),
                    self.report_switch_failed(
                        target.card,
                        "The terminal changed while connecting. Try switching again.",
                        chat::Recovery::Retry,
                    ),
                ]);
            }
            return cleanup;
        }
        self.startup_gate.initial_panes.settled(
            target.card,
            attempt
                .shared_attachment
                .as_ref()
                .map_or(attempt.session.id, |attachment| attachment.session().id),
        );
        let result = match &attempt.shared_attachment {
            Some(SharedChatAttachment::Reissued(canonical)) => result.and_then(|handle| {
                if handle.session() != *canonical
                    || handle.proof() != canonical.proof
                    || handle.snapshot().session_id != canonical.launch.session_id
                {
                    return Err("The background service did not confirm the reissued chat.".into());
                }
                Ok(handle)
            }),
            _ => result,
        };
        if let Err(failure) = &result
            && attempt.shared_attachment.is_some()
        {
            tracing::warn!(
                card = %target.card,
                error = %failure.message,
                "a chat its shared view moved on did not reattach"
            );
            // Unproved lineage cannot bind the saved Content to the
            // canonical actor. Keep it as an inert copy and leave
            // reconnection explicit; no provider restart is authorized.
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card) {
                runtime.connection = Connection::AwaitingAdmission;
            }
            if let Some(pane) = self
                .workspace_model
                .views
                .iter()
                .flat_map(|view| &view.panes)
                .find(|pane| {
                    pane.id == target.card
                        && matches!(&pane.kind, CardKind::Chat(session)
                        if Some(session) == attempt.shared_attachment.as_ref().map(SharedChatAttachment::session))
                })
                .cloned()
            {
                // The card already shows what its view lists, and storage
                // still holds the source this attempt saved in its place.
                // Where storage itself refused the change, what it holds
                // stays.
                if !attempt.upgrade_unsaved
                    && let CardKind::Chat(canonical) = &pane.kind
                {
                    self.adopt_shared_chat_identity(target.card, &attempt.session, canonical);
                }
                let (retained, _) = self.retain_unresolved_shared_upgrade(&pane);
                self.persist();
                return retained;
            }
            return Task::none();
        }
        // The card never learned its conversation, but its open agent
        // did: the provider named the thread after the card's
        // descriptor was written. The card takes that exact ID and
        // reopens the conversation instead of reporting it lost. An
        // account recovery's own start is not redirected.
        if let Err(failure) = &result
            && account_source.is_none()
            && failure.recovery == chat::Recovery::Fresh
            && let Some(named) = self.open_agent_conversation(target.card, &attempt.session)
        {
            tracing::info!(card = %target.card, "reopening the chat the card's agent names");
            if let Some(state) = self.card_state_mut(target.card) {
                state.kind = CardKind::Chat(named.clone());
            }
            self.persist();
            return self.start_chat(target.card, named, attempt.intent, None, false);
        }
        // Resume attached to an open agent whose unconfirmed pane was closed
        // without stopping it, and the same background service no longer hosts
        // that chat. Fall back once to resuming the saved conversation the
        // ordinary way rather than leaving the pane behind a permanent refusal.
        if let Err(failure) = &result
            && attempt.intent == chat::Intent::Restore
            && account_source.is_none()
            && attempt.shared_attachment.is_none()
            && !self.workspace_write_held()
            && agent_attach_chat_missing(failure)
            && let Some(fallback) = agent_attach_fallback
            && let Some(task) = self.fallback_missing_agent_attach(target.card, fallback)
        {
            return task;
        }
        let missing_cli = result
            .as_ref()
            .err()
            .and_then(|failure| chat::failure::not_installed_provider(&failure.message));
        let result = result.map_err(|failure| self.explain_missing_provider(target.card, failure));
        match result {
            Ok(handle) => {
                if let Some(SharedChatAttachment::Upgrade(canonical)) = &attempt.shared_attachment
                    && handle.upgrade_recovery().is_none_or(|(source, resolved)| {
                        source != &attempt.session || resolved != canonical
                    })
                {
                    self.status = Some(TransientNotice::error(
                        attempt.raised(),
                        "This chat didn't open: what came back wasn't your saved chat. The saved one is untouched.",
                    ));
                    return Task::none();
                }
                if let Some(recovery) = handle.authenticated_upgrade_recovery() {
                    let source = recovery.source();
                    let resolved = recovery.replacement();
                    let replacement = handle.session();
                    if account_source.is_some()
                        || source != &attempt.session
                        || &replacement != resolved
                        || !recovery.validate()
                        || handle.snapshot().session_id != replacement.launch.session_id
                    {
                        self.status = Some(TransientNotice::error(
                            attempt.raised(),
                            "This chat didn't open: what came back wasn't your saved chat. The saved one is untouched.",
                        ));
                        return Task::none();
                    }
                    if !attempt.upgrade_committed {
                        let receipt = self
                            .session
                            .as_ref()
                            .ok_or_else(|| {
                                crate::session::ChatRebindError::Failed(
                                    "cagents can't save right now".into(),
                                )
                            })
                            .and_then(|writer| {
                                writer.rebind_authenticated_chat_upgrade(
                                    target.card,
                                    recovery.clone(),
                                )
                            });
                        self.chat_ui
                            .phases
                            .insert(target.card, Phase::Starting(attempt));
                        self.chat_ui.rebinding.insert(target);
                        let ready = Ready(Arc::new(Mutex::new(Some(Ok(handle)))));
                        return cosmic::task::future(async move {
                            let result = rebind_receipt(receipt)
                                .await
                                .map_err(|error| error.to_string());
                            Message::ChatUi(Action::UpgradeCommitted(target, ready, result))
                        });
                    }
                }
                if let Some(source) = &resumed_source {
                    let replacement = handle.session();
                    if account_source.is_some()
                        || source != &attempt.session
                        || !chat::is_retained_resume_commit(source, &replacement)
                        // A successor started on a saved conversation
                        // names it in its first snapshot; one that the
                        // daemon proved has none starts its own.
                        || replacement.launch.session_id.as_ref().is_some_and(|id| {
                            handle.snapshot().session_id.as_ref() != Some(id)
                        })
                    {
                        self.status = Some(TransientNotice::error(
                            attempt.raised(),
                            "This chat didn't reopen: what came back wasn't your saved chat. The saved one is untouched.",
                        ));
                        return self.retire_chat(target.card, Some(handle), None);
                    }
                    if !attempt.resume_committed {
                        let receipt = self
                            .session
                            .as_ref()
                            .ok_or_else(|| {
                                crate::session::ChatRebindError::Failed(
                                    "cagents can't save right now".into(),
                                )
                            })
                            .and_then(|writer| {
                                writer.rebind_chat_resume(target.card, source.clone(), replacement)
                            });
                        self.chat_ui
                            .phases
                            .insert(target.card, Phase::Starting(attempt));
                        self.chat_ui.rebinding.insert(target);
                        let ready = Ready(Arc::new(Mutex::new(Some(Ok(handle)))));
                        return cosmic::task::future(async move {
                            let result = rebind_receipt(receipt)
                                .await
                                .map_err(|error| error.to_string());
                            Message::ChatUi(Action::ResumeCommitted(target, ready, result))
                        });
                    }
                }
                if let Some(source) = &account_source {
                    let replacement = handle.session();
                    if !chat::is_account_recovery(source, &replacement)
                        || handle.snapshot().session_id != source.launch.session_id
                    {
                        self.status = Some(TransientNotice::error(
                            // Without a send to carry over, the person chose
                            // the account.
                            Raised::asked_if(automatic_submit.is_none()),
                            "This chat didn't continue on the other account: what came back wasn't your saved chat. It stays on its own account.",
                        ));
                        return self.retire_chat(target.card, Some(handle), None);
                    }
                    if !account_committed {
                        attempt.recovery = Some(AccountRecovery {
                            source: source.clone(),
                            committed: false,
                            submit: automatic_submit,
                        });
                        self.chat_ui
                            .phases
                            .insert(target.card, Phase::Starting(attempt));
                        let receipt = self
                            .session
                            .as_ref()
                            .ok_or_else(|| {
                                crate::session::ChatRebindError::Failed(
                                    "cagents can't save right now".into(),
                                )
                            })
                            .and_then(|writer| {
                                writer.rebind_chat_account(target.card, source.clone(), replacement)
                            });
                        let ready = Ready(Arc::new(Mutex::new(Some(Ok(handle)))));
                        return cosmic::task::future(async move {
                            let result = rebind_receipt(receipt)
                                .await
                                .map_err(|error| error.to_string());
                            Message::ChatUi(Action::AccountCommitted(target, ready, result))
                        });
                    }
                }
                if attempt.shared_attachment.is_some() {
                    Arc::make_mut(&mut self.durable)
                        .pending_chat_admissions
                        .remove(&target.card);
                }
                self.chat_ui.fresh_offers.remove(&target.card);
                self.chat_ui.blocked_starts.remove(&target.card);
                self.chat_ui.removed_accounts.remove(&target.card);
                self.chat_ui.failed_moves.remove(&target.card);
                self.chat_ui.restorable_accounts.remove(&target.card);
                let mut session = handle.session();
                session.proof = handle.proof();
                let completed = self.take_completed_chat_queues(target, &session);
                let completed_here = completed.iter().any(|receipt| receipt.current);
                let snapshot = handle.snapshot();
                self.reclaim_terminal_return_draft(target.card, &attempt.session, &session);
                // A saved proof names the daemon that hosted the
                // conversation. Another daemon started its provider
                // afresh, with none of the queue the last one held.
                let other_daemon =
                    attempt.session.proof.is_none() || attempt.session.proof != session.proof;
                let mut saved = self
                    .chat_ui
                    .waiting
                    .remove(&target.card)
                    .unwrap_or_default();
                let ended_here = completed_here && attempt.session.id == session.id;
                if ended_here {
                    saved.settle(|id| {
                        completed
                            .iter()
                            .any(|receipt| receipt.messages.iter().any(|named| named.id == id))
                    });
                }
                // A queue saved under an earlier daemon than the one
                // this conversation last connected through is older
                // than that connection: a build that keeps no queue
                // ran in between, and the queue is no longer news.
                // What a close stopped while its provider still held it
                // is held nowhere now, and comes back with the reopened
                // conversation unless the conversation shows it arrived.
                let stopped_in_place = saved.stopped && attempt.session.id == session.id;
                let (mut waiting, stopped) = if saved.stopped {
                    (Vec::new(), saved.messages)
                } else if saved.host.is_some() && saved.host == attempt.session.proof {
                    (saved.messages, Vec::new())
                } else {
                    (Vec::new(), Vec::new())
                };
                let returning = saved.returning;
                let channel_name = self.observe_channel_name(target, &snapshot);
                let title = channel_name.clone();
                let (state, background) = handle.take_activity();
                let activity = Activity::new(session.launch.provider, state);
                handle.take_observed();
                let visible =
                    self.workspace.visibility(target.card) == Some(VisibilityClass::Visible);
                // The daemon also keeps what a Codex that ended had queued,
                // and can offer it once more.
                let mut offered_again = false;
                let mut keeps_place = false;
                if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card) {
                    // A provider that ended took its queue with it,
                    // whichever daemon starts the next one.
                    let previous = runtime.latest_snapshot();
                    let detached = runtime.lost_attachment();
                    offered_again = (previous.exited || detached)
                        && runtime.session.id == session.id
                        && runtime.session.owned_codex_listener.is_some();
                    let mut asked_back = Vec::new();
                    let ended = previous.exited
                        || detached
                        || runtime.resume_failed
                        || resumed_source.is_some();
                    // One daemon goes on from another under the same proof, by
                    // its turn. Only a provider in a process of its own lives
                    // on, and one started in its place counts its turns anew.
                    let provider_ran_on = !ended
                        && if attempt.session.native_continuity.retains_provider()
                            && session.native_continuity.retains_provider()
                        {
                            !snapshot.ready || snapshot.turn_generation >= previous.turn_generation
                        } else {
                            let last = runtime.handle().and_then(|handle| handle.run().turn);
                            !other_daemon && last.is_none_or(|last| Some(last) == handle.run().turn)
                        };
                    // What went over the lost connection goes again, where the
                    // chat can tell what it has.
                    let goes_again = !detached
                        && (runtime.reconnects_quietly()
                            || runtime.commands.has_put_off()
                            || runtime.commands.awaits_chat());
                    if ended || other_daemon {
                        runtime.end_recalls(&previous);
                        for message in runtime.waiting_messages_in(&previous) {
                            if !waiting.iter().any(|saved| saved.id == message.id) {
                                waiting.push(message);
                            }
                        }
                    } else {
                        runtime.doubt_recalls(goes_again);
                        // What the daemon says of them already is taken here:
                        // a chat out of sight reads no snapshot until shown.
                        runtime.settle_recalls(&snapshot);
                        // A page that was shown until now has asked for none
                        // of what an earlier window asked back.
                        waiting.retain(|message| returning.contains(&message.id));
                        if !ended_here {
                            asked_back = std::mem::take(&mut waiting);
                        }
                    }
                    // An ended conversation goes on under a chat ID of its own.
                    let read_as = resumed_source
                        .as_ref()
                        .map_or(session.id, |source| source.id);
                    let kept_place = runtime
                        .place_to_keep(read_as, &snapshot)
                        .filter(|_| visible);
                    keeps_place = kept_place.is_some();
                    runtime.preparation.clear();
                    runtime.forget_local_presentations();
                    if runtime.retains_source_body() {
                        // The validated successor owns a new source,
                        // even if its generation and item IDs repeat.
                        runtime.warm = None;
                        runtime.release_transcript_caches();
                    }
                    // Resume was pressed, and the folder it needs is still
                    // gone: the card reads as it did, so say it was tried.
                    let folder_still_missing = attempt.intent == chat::Intent::Start
                        && stopped::missing_folder(&previous).is_some()
                        && stopped::missing_folder(&snapshot).is_some();
                    if runtime.target != target && runtime.awaits_edited() {
                        self.chat_ui.editing.remove(&target.card);
                    }
                    if runtime.target != target {
                        runtime.typed_as = Some(runtime.target);
                    }
                    runtime.retarget(target);
                    runtime.changes.reconnected();
                    runtime.connection = Connection::Live(handle);
                    runtime.close_start_pickers();
                    if runtime.session.id != session.id {
                        runtime.restored_queue = None;
                        runtime.forget_limit_wait();
                        runtime.waiting_work = Default::default();
                    }
                    runtime.complete_exit_queue = false;
                    let previous_session = runtime.replace_session(session.clone());
                    runtime.set_disconnected(false);
                    let cleared_previous = previous_session.id;
                    let cleared_current = session.id;
                    // Whatever the old handle was still sending may or may
                    // not have arrived. It goes again under the key this
                    // chat knows it by. Else it is shown as not confirmed,
                    // the daemon is asked, and what still waited behind it
                    // comes back to the composer.
                    if !(goes_again && cleared_previous == cleared_current)
                        && let Some(mut pending) = runtime.commands.doubt_in_flight()
                    {
                        runtime.let_go_as_unconfirmed(&mut pending);
                    }
                    let current = runtime.current_daemon_run();
                    let retains_provider = resumed_source.is_none()
                        && previous_session.native_continuity.retains_provider()
                        && runtime.session.native_continuity.retains_provider();
                    runtime
                        .commands
                        .keep_accepted_before_restart(current.as_ref(), retains_provider);
                    if !retains_provider && runtime.session.native_continuity.retains_provider() {
                        runtime
                            .commands
                            .mark_unconfirmed_lost_before_restart(current.as_ref(), false);
                    }
                    runtime.commands.ask_all_unconfirmed_again();
                    if goes_again {
                        runtime.commands.chat_is_back(provider_ran_on);
                    } else {
                        let after = runtime.commands.reconnecting_draft_position();
                        runtime.doubt_sent_answers();
                        let unsent = runtime.commands.abandon();
                        if !unsent.is_empty() {
                            runtime.restore_outgoing(unsent);
                            if let Some(after) = after {
                                runtime.await_reconnected_draft_echo(&previous_session, after);
                            }
                        }
                    }
                    runtime.forget_history_requests();
                    runtime.deferred_page = None;
                    runtime.error = None;
                    runtime.capacity_refusal = None;
                    runtime.missing_cli_failure = None;
                    runtime.resume_failed = false;
                    if attempt.intent == chat::Intent::Resume || !snapshot.exited {
                        runtime.terminal_handoff_stopped = false;
                    }
                    runtime.start_blocked = None;
                    runtime.withdraw_declined_send();
                    if !keeps_place {
                        runtime.logical_prose.release();
                    }
                    runtime.kept_place = kept_place;
                    runtime.resume_source_pinned = false;
                    runtime.load_recovered_prompts(&self.durable.recovered_chat_prompts);
                    runtime.show_attached(visible, activity.state);
                    runtime.go_on_returning(asked_back, &snapshot);
                    // Show the new connection's state at once, as a
                    // new runtime does, rather than the ended one's
                    // until the next publication: a resumed card must
                    // not offer Resume again in between.
                    runtime.refresh();
                    if folder_still_missing {
                        runtime.note_attempt(FOLDER_STILL_MISSING);
                    }
                    self.decision_inbox.clear_disconnected(cleared_previous);
                    self.decision_inbox.clear_disconnected(cleared_current);
                    self.sync_decision_inbox_summary();
                } else {
                    let mut runtime = Runtime::new(
                        target,
                        session.clone(),
                        Connection::Live(handle),
                        visible,
                        self.settings.syntax_theme(),
                    );
                    // Whatever was typed before this card last left the
                    // chat surface comes back with it, and what waited to
                    // be sent waits again.
                    self.restore_saved_draft(target.card, &mut runtime);
                    let current = runtime.current_daemon_run();
                    let retains_provider = resumed_source.is_none()
                        && attempt.session.native_continuity.retains_provider()
                        && runtime.session.native_continuity.retains_provider();
                    if !retains_provider && runtime.session.native_continuity.retains_provider() {
                        runtime
                            .commands
                            .mark_unconfirmed_lost_before_restart(current.as_ref(), false);
                    }
                    runtime.tool_groups_expanded = self.settings.chat_expand_tool_groups;
                    runtime.show_attached(visible, activity.state);
                    // The same daemon still hosts the provider that
                    // held the saved queue, and lists what it holds.
                    // It may have let go of what was asked back.
                    if !other_daemon && resumed_source.is_none() && !ended_here {
                        waiting.retain(|message| returning.contains(&message.id));
                        runtime.go_on_returning(std::mem::take(&mut waiting), &snapshot);
                    }
                    if let Some(CardRuntime::Terminal(terminal)) = self
                        .cards
                        .insert(target.card, CardRuntime::Chat(Box::new(runtime)))
                    {
                        self.retire_switched_terminal(terminal, &session);
                    }
                    self.decision_inbox.clear_disconnected(session.id);
                    self.sync_decision_inbox_summary();
                }
                // This chat's own last queue names all of it that was left,
                // but for what had been asked back.
                if ended_here {
                    waiting.retain(|message| returning.contains(&message.id));
                }
                // What the new provider lists is still waiting there,
                // and what its history shows sent has arrived. The
                // rest may never have reached the agent, or may have
                // just before the last one went: either way it is the
                // reader's to send again, edit or discard.
                for message in stopped {
                    if !waiting.iter().any(|saved| saved.id == message.id) {
                        waiting.push(message);
                    }
                }
                waiting.retain(|message| {
                    !completed.iter().any(|receipt| {
                        receipt
                            .messages
                            .iter()
                            .any(|returned| returned.id == message.id)
                    })
                });
                let waiting = unaccounted(&snapshot, waiting);
                let mut restored_waiting = !waiting.is_empty();
                let mut draft_echo_settled = false;
                let mut accepted_changed = false;
                if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card) {
                    runtime.settle_opening();
                    draft_echo_settled = std::mem::take(&mut runtime.draft_echo_settled);
                    accepted_changed = runtime.commands.take_accepted_changed();
                    if stopped_in_place || offered_again {
                        restored_waiting |= runtime.restore_confirmed_queue(
                            &snapshot,
                            &[QueueForDraft::of(&runtime.session, &waiting)],
                            RecoveredDelivery::Uncertain,
                            &mut self.chat_ui.returned_queue_messages,
                        );
                    } else {
                        runtime.restore_waiting(waiting, &mut self.chat_ui.returned_queue_messages);
                    }
                    if !completed_here {
                        restored_waiting |=
                            runtime.restore_exited_queue(&mut self.chat_ui.returned_queue_messages);
                    }
                }
                if let Some(CardRuntime::Chat(runtime)) = self.cards.get(&target.card) {
                    session = runtime.session.clone();
                }
                if matches!(
                    attempt.intent,
                    chat::Intent::Start | chat::Intent::RestoreExisting
                ) && self.saved_history_resume_matches(target.card, &attempt.session)
                    && session.id == attempt.session.id
                    && session.launch.session_id == attempt.session.launch.session_id
                    && session.native_continuity.retains_provider()
                    && session
                        .proof
                        .as_ref()
                        .is_some_and(HostSessionProof::is_complete)
                    && snapshot.read_only_reason.is_none()
                {
                    // Only a confirmed provider replacement turns the
                    // saved reader back into an ordinary conversation.
                    Arc::make_mut(&mut self.durable)
                        .history_chat_readers
                        .remove(&target.card);
                }
                let confirmed_idle_resume = !snapshot.exited
                    && (resumed_source.is_some()
                        || (attempt.intent == chat::Intent::Resume
                            && session.id == attempt.session.id
                            && snapshot.session_id == attempt.session.launch.session_id));
                // A message sent to a chat that wasn't connected goes once it
                // is back on the same conversation, or parked on it.
                let confirmed_reconnect = matches!(
                    attempt.intent,
                    chat::Intent::Restore
                        | chat::Intent::RestoreExisting
                        | chat::Intent::RetryStart
                        // A saved chat starts its provider this way.
                        | chat::Intent::Start
                ) && snapshot.read_only_reason.is_none()
                    && (!snapshot.exited || snapshot.provider_parked)
                    && session.launch.session_id == attempt.session.launch.session_id;
                let same_chat_id = session.id == attempt.session.id;
                self.chat_ui.explicit_starts.remove(&target.card);
                if account_source.is_some() {
                    // On another account it is an ordinary conversation, also
                    // where it was only read before.
                    Arc::make_mut(&mut self.durable)
                        .history_chat_readers
                        .remove(&target.card);
                    self.chat_ui.terminal_origin_cards.remove(&target.card);
                }
                self.resolve_notice(NoticeKey::ChatAttach(target.card));
                if account_source.is_some()
                    || resumed_source.is_some()
                    || attempt.shared_attachment.is_some()
                {
                    // Shared projection may already hold the canonical
                    // descriptor. Still save the confirmed draft and
                    // removal of its pending marker after the receipt.
                    self.install_chat_session(target.card, session.clone());
                    self.persist();
                } else {
                    self.commit_chat_session(target.card, session);
                }
                let queue_cleanup =
                    self.restore_completed_chat_queues(target.card, completed, true);
                // The draft that now holds them and the queue saved
                // without them are written together.
                let title_changed =
                    title.is_some_and(|title| self.adopt_conversation_title(target, title));
                if restored_waiting || draft_echo_settled {
                    self.persist();
                } else if title_changed || accepted_changed {
                    self.persist_reconstructible();
                }
                if let Some((name, source)) = channel_name {
                    self.publish_observed_channel_name(target, name, source);
                }
                let opening_name = self.request_opening_name(target).unwrap_or_else(Task::none);
                let activity = match self.cards.get(&target.card) {
                    Some(CardRuntime::Chat(runtime)) => runtime.observed_activity(activity.state),
                    _ => activity,
                };
                self.observe_agent_status_for_card(target.card, Some(activity), background);
                self.trim_warm_chats();
                // The client may have cached a limit or agent addresses
                // before it attached, or their wakes were discarded while
                // startup was pending. Read both from the installed handle
                // once the sidebar's activity entry exists.
                if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card)
                    && let Some(handle) = runtime.handle().cloned()
                {
                    let previous = std::mem::replace(&mut runtime.usage_limit, handle.limit());
                    let limit_changed = previous != runtime.usage_limit;
                    runtime.set_agent_addresses(handle.agent_addresses());
                    let limited = runtime.usage_limit.is_some();
                    self.sidebar_state.set_card_limited(target.card, limited);
                    self.sidebar_state
                        .set_card_schedule(target.card, handle.schedule());
                    if limit_changed {
                        self.refresh_limit_rows();
                    } else {
                        self.refresh_candidate_halts();
                    }
                }
                // A new request can reject before its first Changed
                // wake reaches this window. Historical reopen alone
                // does not manufacture a fresh limit occurrence.
                if matches!(
                    attempt.intent,
                    chat::Intent::Start | chat::Intent::RetryStart | chat::Intent::Resume
                ) && let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card)
                    && matches!(
                        runtime.session.launch.provider,
                        Provider::Claude | Provider::Codex
                    )
                    && runtime.failure_ui.active_account_limit()
                {
                    runtime.limit_refresh_pending = true;
                }
                let limits = self.refresh_chat_limit_accounts();
                // Reports that raced the attachment woke nothing.
                let usage = self.take_chat_account_usage(target);
                let cancelled = automatic_submit.as_ref().and_then(|send| send.cancelled);
                // Cancelling while the switch waited closed this
                // connection's sending side, so the daemon ends it
                // after this answer. The conversation is attached
                // again over a new one, as Reconnect would, rather
                // than reported as a lost connection.
                let reattach = cancelled == Some(Cancelled::WhileWaiting);
                let disconnect = attempt.disconnect.filter(|_| !reattach).or_else(|| {
                    let handle = self.chat_runtime_mut(target)?.handle()?;
                    (!reattach && !handle.is_connected()).then(|| "Chat connection closed".into())
                });
                // Use the ordinary disconnect path after installing
                // the handle and any complete queue receipts, before
                // trying to send the draft on that handle.
                let disconnected = disconnect.is_some() || reattach;
                let pending_stop = disconnected
                    .then(|| {
                        self.chat_card_runtime_mut(target)
                            .and_then(Runtime::take_stop_on_return)
                    })
                    .flatten();
                let disconnect_task = disconnect.map_or_else(Task::none, |error| {
                    self.handle_chat_ui_inner(Action::Wake(target, Wake::Disconnected(error)))
                });
                if cancelled.is_some() {
                    // The switch went ahead before the person's
                    // cancel reached it. The conversation stays on
                    // the account that now holds it; only the send
                    // is taken back.
                    self.note_cancelled_account_send(target);
                    if automatic_submit.as_ref().is_some_and(|send| send.queue)
                        && let Some(runtime) = self.chat_card_runtime_mut(target)
                    {
                        runtime.followups_stopped = true;
                    }
                }
                let confirmed = (confirmed_idle_resume || confirmed_reconnect) && !disconnected;
                let stop_confirmed = confirmed
                    || (!disconnected
                        && !snapshot.exited
                        && snapshot.read_only_reason.is_none()
                        && same_chat_id
                        && attempt.session.launch.session_id.is_none());
                let stop_target = if disconnected {
                    if let Some(stop) = pending_stop
                        && let Some(runtime) = self.chat_card_runtime_mut(target)
                        && stop.matches(&runtime.session, &snapshot)
                    {
                        runtime.stop_on_return = Some(stop);
                    }
                    None
                } else {
                    self.chat_card_runtime_mut(target)
                        .and_then(Runtime::take_stop_on_return)
                };
                // What waited for the chat's return waits for this one.
                if !disconnected
                    && let Some(runtime) = self.chat_card_runtime_mut(target)
                    && let Some((waits_for @ None, _)) = &mut runtime.idle_resume
                {
                    *waits_for = Some(target);
                }
                // It is back with its agent ended, which the message was to
                // start all the same.
                let starts_agent = if confirmed || disconnected {
                    None
                } else {
                    self.message_starting_agent(target, attempt.intent)
                };
                if !confirmed {
                    if starts_agent.is_none() {
                        self.end_idle_resume(target);
                    }
                } else if let Some(runtime) = self.chat_card_runtime_mut(target)
                    // What was chosen meanwhile is set first.
                    && runtime.held_choices.is_empty()
                    // Until it is ready, its provider can still fail to come.
                    && (runtime.snapshot.ready || runtime.silently_parked())
                {
                    runtime.followups_connected();
                }
                let mut idle_resume_action = None;
                if let Some(runtime) = self.chat_card_runtime_mut(target)
                    && let Some((waits_for, _)) = runtime.idle_resume.as_mut()
                {
                    let attempted = *waits_for.get_or_insert(target);
                    if !confirmed || attempted != target {
                        self.end_idle_resume(attempted);
                    } else if runtime.snapshot.ready || runtime.silently_parked() {
                        idle_resume_action = runtime.take_idle_resume(target);
                    }
                    // Otherwise it waits for the resumed provider's first
                    // ready Wake::Changed.
                }
                let put_off = match self.chat_card_runtime_mut(target) {
                    Some(runtime) if !disconnected && runtime.commands.awaits_chat() => {
                        let ended = runtime.snapshot.exited && !runtime.silently_parked();
                        if ended || runtime.snapshot.read_only_reason.is_some() {
                            self.give_up_put_off(target)
                        } else if runtime.snapshot.ready || runtime.snapshot.exited {
                            self.go_again(target, idle_resume_action.take())
                        } else {
                            // It goes with the provider's first ready
                            // Wake::Changed.
                            Task::none()
                        }
                    }
                    _ => Task::none(),
                };
                let stop_returned = if let Some(stop_target) = stop_target
                    && stop_confirmed
                    && self.chat_runtime(target).is_some_and(|runtime| {
                        let check_snapshot = if runtime.snapshot.items.is_empty()
                            && runtime.snapshot.generation == snapshot.generation
                        {
                            &snapshot
                        } else {
                            &runtime.snapshot
                        };
                        !runtime.disconnected
                            && !runtime.provider_stopped()
                            && stop_target.matches(&runtime.session, check_snapshot)
                    }) {
                    self.interrupt_live_turn(target)
                } else {
                    Task::none()
                };
                let automatic_mode = automatic_submit
                    // What waits here goes once connected again, so the
                    // settings it meets there are compared all the same.
                    .filter(|send| (send.queue || !disconnected) && send.cancelled.is_none())
                    .and_then(|send| self.automatic_send_after_switch(target, send));
                let submitted = if let Some(mode) = automatic_mode {
                    self.handle_chat_ui(Action::Submit(target, mode))
                } else if let Some(pending) = idle_resume_action {
                    self.dispatch_idle_resume(target, pending)
                } else if let Some(pending) = starts_agent {
                    match pending {
                        Some(pending) => self.wake_parked_chat(target, pending),
                        None => self.wake_for_messages(target),
                    }
                } else {
                    Task::none()
                };
                let submitted = Task::batch([stop_returned, submitted]);
                // The focused pane's input takes the keyboard once it
                // is drawn, unless the person chose another control
                // while it attached. An attachment that finishes
                // behind another pane leaves the keyboard with the
                // one in use.
                if self.workspace.focused() == Some(target.card) {
                    self.input_focus.keyboard_owed = Some(target.card);
                }
                let restored_queue = self.check_saved_reopened_queue_scope(target.card);
                if reattach {
                    // What would go over this connection goes over
                    // the next one, once it is attached.
                    let session = match self.cards.get(&target.card) {
                        Some(CardRuntime::Chat(runtime)) => Some(runtime.session.clone()),
                        _ => None,
                    };
                    let attach = session.map_or_else(Task::none, |session| {
                        self.start_chat(target.card, session, chat::Intent::Restore, None, false)
                    });
                    // A pane held for a reopen attaches with it.
                    // Any other that can't attach now is left to
                    // the window's own reconnecting, as after any
                    // lost connection.
                    let lost =
                        if self.chat_start_pending(target.card) || self.holds_reopen(target.card) {
                            Task::none()
                        } else {
                            self.handle_chat_ui_inner(Action::Wake(
                                target,
                                Wake::Disconnected("Chat connection closed".into()),
                            ))
                        };
                    return Task::batch([
                        self.observe_update_resume_advance(target.card),
                        self.check_update_resume_history(),
                        usage,
                        limits,
                        opening_name,
                        restored_queue,
                        queue_cleanup,
                        attach,
                        lost,
                    ]);
                }
                Task::batch([
                    self.observe_update_resume_advance(target.card),
                    self.check_update_resume_history(),
                    put_off,
                    submitted,
                    disconnect_task,
                    if keeps_place {
                        Self::await_kept_place(target)
                    } else {
                        Task::none()
                    },
                    if disconnected {
                        Task::none()
                    } else {
                        self.resume_find_after_retarget(target)
                    },
                    usage,
                    limits,
                    opening_name,
                    restored_queue,
                    queue_cleanup,
                    self.list_chat_models(target.card),
                    self.ask_stops_left_running(target),
                    self.ask_edits(target),
                    self.ask_after_stop(target, true),
                    self.ask_unconfirmed(target),
                    self.dispatch_queued(target),
                    self.show_refusal_on_reopen(target.card),
                    // A conversation can wait for usage in a process started
                    // since, which no limit was reported to.
                    if attempt.intent == chat::Intent::Start {
                        Task::none()
                    } else {
                        self.ask_limit_wait(target)
                    },
                    self.read_waiting_work_of(target),
                ])
            }
            Err(failure)
                if matches!(
                    self.cards.get(&target.card),
                    Some(CardRuntime::Chat(runtime)) if runtime.is_draft()
                ) =>
            {
                // A draft whose first message could not start it
                // stays a draft, with the message back where it was
                // written. Whatever the start left in the daemon is
                // given up, since a lost answer is not proof it
                // started nothing; the next send starts afresh under
                // an identity of its own.
                // Each refusal follows the reader's own send, so
                // each one asks for its account to be restored.
                let account_refused = matches!(failure.recovery, chat::Recovery::Account(_))
                    && attempt.session.launch.provider == Provider::Antigravity
                    && chat_account_home(&attempt.session).is_some();
                if account_refused {
                    // The local account list can still be catching up
                    // with the daemon's refusal.
                    self.chat_ui.removed_accounts.insert(target.card);
                }
                let needs_link = account_refused
                    && !self.chat_account_is_listed(
                        Provider::Antigravity,
                        &attempt.session.launch.recipe,
                    );
                let shared_source = match self.cards.get(&target.card) {
                    Some(CardRuntime::Chat(runtime)) => runtime
                        .queued
                        .as_ref()
                        .and_then(|queued| queued.shared_source.clone()),
                    _ => None,
                };
                self.unqueue_draft(target.card);
                let mut returning = None;
                if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card) {
                    returning = shared_source
                        .map(|source| (runtime.target, runtime.session.clone(), source));
                    runtime.capacity_refusal = (failure.recovery == chat::Recovery::Capacity)
                        .then(|| failure.message.clone());
                    runtime.missing_cli_failure =
                        missing_cli.map(|provider| (provider, failure.message.clone()));
                    runtime.start_blocked = blocked_recovery::Reopen::of(failure.recovery);
                    // The relink controls explain this refusal and
                    // disappear when the home becomes available again.
                    runtime.error = (!needs_link).then_some(failure.message);
                }
                let retire = if let Some((composer, draft, shared_source)) = returning {
                    self.chat_ui.first_send_rollbacks.insert(
                        target.card,
                        FirstSendRollback {
                            target,
                            composer,
                            draft,
                            started: attempt.session.clone(),
                            shared_source,
                        },
                    );
                    self.persist();
                    self.end_chat_at(
                        target,
                        None,
                        Some(attempt.session.clone()),
                        retire_conversation,
                    )
                } else {
                    self.retire_chat(target.card, None, Some(attempt.session.clone()))
                };
                let restore = match failure.recovery {
                    chat::Recovery::Account(removed) => self.offer_chat_account_restore(
                        target.card,
                        &attempt.session,
                        removed,
                        true,
                    ),
                    chat::Recovery::UpdateRecovery => self.update_refused(),
                    _ => Task::none(),
                };
                Task::batch([retire, restore])
            }
            Err(failure)
                if failure.recovery == chat::Recovery::AccountSwitchSourceClosed
                    && automatic_submit.is_some()
                    && account_source.is_some() =>
            {
                // The daemon proved the original stopped and refused
                // before the alternate provider started. Resume from
                // the original descriptor without the switch's submit.
                let source = account_source.expect("checked account switch source");
                if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card) {
                    runtime.refresh();
                    runtime.set_session(source.clone());
                    runtime.resume_failed = true;
                    runtime.error = Some(failure.message);
                    // Back where it was, it doesn't try the same again.
                    runtime.followups_stopped |=
                        automatic_submit.as_ref().is_some_and(|send| send.queue);
                }
                self.start_chat(target.card, source, chat::Intent::Resume, None, false)
            }
            Err(failure)
                if matches!(
                    failure.recovery,
                    chat::Recovery::Busy
                        | chat::Recovery::Unresponsive
                        | chat::Recovery::Unreached
                        | chat::Recovery::NotAdmitted
                ) && account_source.is_some()
                    && automatic_submit.is_some() =>
            {
                // The daemon never admitted the automatic switch, so
                // nothing moved: the conversation is still on its own
                // account and the candidate never started, so there
                // is nothing to retire and no account to restore.
                // One that went unanswered was looked for on the other
                // account first, and what the original shows says the rest.
                // A send the person cancelled was withdrawn as they
                // asked, and needs no explanation.
                tracing::info!(card = %target.card, recovery = ?failure.recovery, reason = %failure.message, "the background service did not admit an automatic account switch");
                let send = automatic_submit.expect("checked automatic account switch");
                self.keep_unswitched_conversation(
                    target.card,
                    send.queue,
                    send.cancelled.is_none().then_some(&failure),
                );
                Task::none()
            }
            Err(failure)
                if failure.recovery == chat::Recovery::NotAdmitted
                    && account_source.is_some()
                    && automatic_submit.is_none() =>
            {
                // A refused recovery never started a candidate. Keep
                // the original account problem and its recovery controls.
                let note =
                    if failure.message == crate::workspace_model::WORKSPACE_WRITER_UNAVAILABLE {
                        WAITING_FOR_WORKSPACE
                    } else {
                        &failure.message
                    };
                // Sending again is refused the same way, so the person picks
                // what to do, unless it only had to wait.
                if note != WAITING_FOR_WORKSPACE {
                    self.chat_ui.failed_moves.insert(target.card);
                }
                self.say_in_chat(target.card, note);
                self.end_idle_resume(target);
                Task::none()
            }
            Err(failure)
                if failure.recovery == chat::Recovery::Fresh
                    && attempt.session.launch.session_id.is_none()
                    && attempt.session.terminal.is_none()
                    && matches!(
                        self.card_state(target.card).map(|state| &state.kind),
                        Some(CardKind::Chat(_))
                    )
                    // An agent ran there, and giving up its card
                    // would end the agent and its conversation.
                    && !self.chat_runs_as_open_agent(target.card, &attempt.session)
                    // Nobody asked for this attempt, so it may not
                    // take the pane's transcript away either.
                    && !self.chat_ui.reattach.attaching(target) =>
            {
                // A conversation its provider never named, and that
                // no CLI terminal of the reader's holds, has nothing
                // to resume, so there is nothing to ask the reader
                // about: the card opens as a draft, as it would have
                // if nothing had started it. Chats opened before a
                // first message started anything come back this way
                // after an update.
                // Nothing is left to reopen, so an earlier report
                // that reopening failed no longer applies.
                self.resolve_notice(NoticeKey::ChatAttach(target.card));
                let mut draft = attempt.session.clone();
                draft.reset_owned_codex_listener();
                draft.proof = None;
                self.chat_ui.fresh_offers.remove(&target.card);
                self.chat_forget(target.card);
                self.replace_chat_conversation(target.card, draft.clone());
                let skills = self.open_chat_draft(target.card, draft);
                Task::batch([
                    skills,
                    self.end_chat(
                        target.card,
                        None,
                        Some(attempt.session),
                        give_up_failed_start,
                    ),
                ])
            }
            Err(mut failure) => {
                // Starting over would give up the agent's card, so its
                // conversation is refused for good, with Close to end it.
                let unnamed_agent = failure.recovery == chat::Recovery::Fresh
                    && attempt.session.launch.session_id.is_none()
                    && self.chat_runs_as_open_agent(target.card, &attempt.session);
                if unnamed_agent {
                    failure.recovery = chat::Recovery::Blocked;
                    failure.message = unnamed_agent_conversation(&attempt.session);
                }
                // The daemon refuses to join a chat it doesn't have as firmly
                // as one it won't let in. Nothing is running that this window
                // has to be let in to, so it is a saved chat like any other,
                // which a message goes on with.
                if failure.recovery == chat::Recovery::Blocked
                    && attempt.intent == chat::Intent::RestoreExisting
                    && self.card_never_attached(target.card)
                    && reattach::says_not_running(&failure.message)
                {
                    failure.recovery = chat::Recovery::Retry;
                }
                // A message sent while this only asked to join the chat goes
                // on waiting: the next attempt starts the agent for it.
                let restores_next = self.join_becomes_restore(target, &failure);
                if restores_next {
                    failure.recovery = chat::Recovery::Retry;
                }
                let blocked = if unnamed_agent {
                    Some(blocked_recovery::Reopen::UnnamedAgent)
                } else if account_source.is_none()
                    // A managed Codex conversation's reconnect reports this
                    // as one that may pass, which it can't by itself.
                    && matches!(
                        failure.recovery,
                        chat::Recovery::Blocked | chat::Recovery::Retry
                    )
                    && crate::workspace_model::refused_for_closed_project(&failure.message)
                    && self
                        .closed_agent_project(target.card, &attempt.session)
                        .is_some()
                {
                    Some(blocked_recovery::Reopen::ProjectClosed(attempt.intent))
                } else if self.join_refused(target, &attempt, &failure) {
                    Some(blocked_recovery::Reopen::NotAttached)
                } else {
                    blocked_recovery::Reopen::of(failure.recovery)
                };
                let mut running = Task::none();
                let update_refused = blocked == Some(blocked_recovery::Reopen::UpdateRecovery);
                if let Some(reopen) = blocked {
                    self.chat_ui.blocked_starts.insert(
                        target.card,
                        blocked_recovery::BlockedStart {
                            source: attempt.session.clone(),
                            reopen,
                            liveness: Default::default(),
                        },
                    );
                    if unnamed_agent {
                        running =
                            self.ask_unnamed_agent_running(target.card, attempt.session.clone());
                    }
                } else {
                    self.chat_ui.blocked_starts.remove(&target.card);
                }
                let account_removed = matches!(failure.recovery, chat::Recovery::Account(_))
                    || account_source.is_some();
                if account_removed {
                    self.chat_ui.removed_accounts.insert(target.card);
                }
                if account_source.is_some() {
                    self.chat_ui.failed_moves.insert(target.card);
                }
                let restore_account = match failure.recovery {
                    chat::Recovery::Account(removed) if account_source.is_none() => Some(removed),
                    _ => None,
                };
                // A card that cannot resume has to say what refused it
                // and offer the action that answers that refusal, so
                // the classification travels with the message rather
                // than being re-guessed from its wording.
                if failure.recovery == chat::Recovery::Fresh {
                    self.chat_ui.fresh_offers.insert(target.card);
                } else {
                    self.chat_ui.fresh_offers.remove(&target.card);
                }
                // The window goes on asking for a chat that it was to attach
                // by itself. One that isn't running has nothing to attach.
                let coming_up = failure.is_ownership_changing();
                // No daemon has answered for it yet, so restoring it is still
                // owed and is done once one is there.
                let owed = matches!(
                    attempt.intent,
                    chat::Intent::Restore | chat::Intent::RestoreExisting
                ) && failure.recovery == chat::Recovery::Unreached
                    && self
                        .card_endpoint(target.card)
                        .is_ok_and(|endpoint| !endpoint.is_remote());
                let asks_again = (owed
                    || matches!(
                        failure.recovery,
                        chat::Recovery::Retry | chat::Recovery::Busy | chat::Recovery::Unresponsive
                    ))
                    && !account_removed
                    && attempt.shared_attachment.is_none()
                    && !attempt.upgrade_unsaved
                    && matches!(
                        attempt.intent,
                        chat::Intent::Restore | chat::Intent::RestoreExisting
                    )
                    && !reattach::says_not_running(&failure.message);
                // A chat that only couldn't be reached, or that stopped with
                // its service, still has its saved conversation to read, so
                // it opens as one that isn't connected rather than as a pane
                // that failed.
                // One another window handed over, or whose place couldn't be
                // saved, was reached: that failure stays the pane's own.
                // One whose account was removed can be read in the account's
                // folder, under the ways to go on with it.
                if (owed
                    || matches!(
                        failure.recovery,
                        chat::Recovery::Retry
                            | chat::Recovery::Busy
                            | chat::Recovery::Unresponsive
                            | chat::Recovery::DaemonLost
                            | chat::Recovery::UpdateStopped
                            | chat::Recovery::RecheckOwner
                            | chat::Recovery::AfterRestart
                            | chat::Recovery::Account(_)
                    ))
                    && account_source.is_none()
                    && attempt.shared_attachment.is_none()
                    && !attempt.upgrade_unsaved
                    && matches!(
                        attempt.intent,
                        chat::Intent::Restore
                            | chat::Intent::RestoreExisting
                            | chat::Intent::RetryStart
                    )
                    && (self.opens_unconnected(target.card, &attempt.session)
                        || (asks_again && self.opens_to_connect(target.card, &attempt.session)))
                    || (blocked == Some(blocked_recovery::Reopen::NotAttached)
                        && self.opens_to_connect(target.card, &attempt.session))
                {
                    self.open_unconnected_chat(target, attempt.session.clone());
                }
                // It goes on with another account, so nothing went wrong.
                let goes_on = account_removed && self.goes_on_after_removal(target.card);
                if goes_on {
                    self.show_account_after_removal(target.card);
                }
                let mut left = false;
                let switch_notice = if let Some(CardRuntime::Chat(runtime)) =
                    self.cards.get_mut(&target.card)
                {
                    runtime.capacity_refusal = (failure.recovery == chat::Recovery::Capacity)
                        .then(|| failure.message.clone());
                    runtime.missing_cli_failure =
                        missing_cli.map(|provider| (provider, failure.message.clone()));
                    runtime.error = (!goes_on).then_some(failure.message);
                    runtime.start_blocked = blocked;
                    // A resume that failed leaves its card where it
                    // was, stopped with its conversation kept, so it
                    // tries again. Reconnecting instead would look for
                    // the actor the resume may already have ended.
                    runtime.resume_failed =
                        attempt.intent == chat::Intent::Resume && runtime.resumes_in_place();
                    runtime.set_disconnected(!runtime.resume_failed);
                    // One its reader asked for, or sent a message with, says
                    // that it failed and offers Retry.
                    let asks_again = asks_again
                        && matches!(
                            runtime.connect,
                            saved_view::Connect::Unasked | saved_view::Connect::Restoring
                        );
                    if failure.recovery == chat::Recovery::Fresh || goes_on {
                        // Connecting again wouldn't help, so the pane's line
                        // offers a new chat instead. A chat that goes on
                        // elsewhere does so with its next message.
                        runtime.connect = saved_view::Connect::default();
                    } else if !restores_next {
                        runtime.connect.fail();
                    }
                    runtime.retry_saved_view();
                    let quiet = runtime.reconnects_quietly();
                    if runtime
                        .start_blocked
                        .is_some_and(|reopen| reopen != blocked_recovery::Reopen::UpdateRecovery)
                        || runtime.resume_failed
                        || runtime.capacity_refusal.is_some()
                        || runtime.missing_cli_failure.is_some()
                        || matches!(
                            failure.recovery,
                            chat::Recovery::Fresh
                                | chat::Recovery::Blocked
                                | chat::Recovery::RecheckOwner
                                | chat::Recovery::AfterRestart
                                | chat::Recovery::Account(_)
                                | chat::Recovery::AccountSwitchSourceClosed
                                | chat::Recovery::TerminalHandoffSourceClosed
                        )
                    {
                        runtime.clear_stop_on_return();
                    }
                    let leaving = if goes_on {
                        self.message_goes_on_after_removal(target)
                    } else {
                        None
                    };
                    left = leaving.is_some();
                    if restores_next {
                        self.restore_for_message(target);
                    } else {
                        self.end_idle_resume(target);
                    }
                    let given_up = if quiet || restores_next {
                        Task::none()
                    } else {
                        self.observe_agent_activity_for_card(target.card, None);
                        self.give_up_put_off(target)
                    };
                    let again = if asks_again || coming_up {
                        let answered = !owed && failure.recovery != chat::Recovery::Unresponsive;
                        self.chat_not_let_in(target.card, answered, Instant::now())
                    } else {
                        Task::none()
                    };
                    Task::batch([given_up, again, leaving.unwrap_or_else(Task::none)])
                } else if matches!(
                    self.card_state(target.card).map(|state| &state.kind),
                    Some(CardKind::Chat(_))
                ) {
                    if failure.recovery == chat::Recovery::Capacity {
                        self.chat_ui.capacity_offers.insert(target.card);
                    } else {
                        self.chat_ui.capacity_offers.remove(&target.card);
                    }
                    self.fail_runtime_with(
                        target.card,
                        failure.message.clone(),
                        terminal_failure::Failure::ChatStart {
                            source: Box::new(attempt.session.clone()),
                            message: failure.message.clone(),
                        },
                    );
                    let elsewhere =
                        self.card_elsewhere(target.card) || crate::device::selected().is_some();
                    if update_refused
                        || blocked.is_some_and(|reopen| reopen.reopens_from(elsewhere))
                    {
                        // The pane says what the update did to it and
                        // offers what works now, so an error that it
                        // could not reopen would only alarm.
                        self.resolve_notice(NoticeKey::ChatAttach(target.card));
                    } else {
                        // The notice says what the reader lost in their
                        // terms; the pane keeps the daemon's reason, and
                        // the attempt that succeeds withdraws the notice.
                        let pane = self
                            .notice_pane_name(target.card)
                            .unwrap_or_else(|| "a chat".to_owned());
                        // A launch that names no conversation had none to
                        // reopen: starting it is what failed.
                        // An agent's conversation that ran is reopened,
                        // even though it was never named.
                        let verb = if attempt.intent == chat::Intent::Start
                            && attempt.session.launch.session_id.is_none()
                            && !unnamed_agent
                        {
                            "start"
                        } else {
                            "reopen"
                        };
                        self.status = Some(
                            TransientNotice::error(
                                attempt.raised(),
                                format!("Could not {verb} {pane}."),
                            )
                            .with_details(failure.message)
                            .with_key(NoticeKey::ChatAttach(target.card)),
                        );
                    }
                    Task::none()
                } else {
                    // Failed recognition/attachment must never replace or
                    // tear down the user's still-running terminal. The daemon
                    // may have switched the pane all the same, which was held
                    // back for this switch and shows now.
                    let report =
                        self.report_switch_failed(target.card, failure.message, failure.recovery);
                    let shown = self.reconcile_shared_views();
                    let switched = self
                        .card_state(target.card)
                        .is_some_and(|card| matches!(card.kind, CardKind::Chat(_)));
                    if switched {
                        self.resolve_notice(NoticeKey::ChatAttach(target.card));
                        shown
                    } else {
                        Task::batch([report, shown])
                    }
                };
                let cleanup = if account_source.is_some() {
                    self.retire_chat(target.card, None, Some(attempt.session.clone()))
                } else {
                    Task::none()
                };
                // A start that lost the shared pane to a conversation
                // another window began shows that conversation, not
                // the refused one, whose only action would close it.
                let moved_on = self
                    .workspace_model
                    .views
                    .iter()
                    .flat_map(|view| &view.panes)
                    .any(|pane| {
                        pane.id == target.card
                            && matches!(&pane.kind, CardKind::Chat(canonical)
                                if self.chat_shows_replaced_conversation(target.card, canonical))
                    });
                // A superseded attempt cannot restore its account on
                // behalf of the conversation this pane now holds.
                let restore = if !moved_on
                    && !left
                    && let Some(removed) = restore_account
                {
                    self.offer_chat_account_restore(target.card, &attempt.session, removed, false)
                } else {
                    Task::none()
                };
                Task::batch([
                    self.drain_terminal(target.card, 0),
                    if moved_on {
                        self.reconcile_shared_views()
                    } else {
                        Task::none()
                    },
                    cleanup,
                    running,
                    if update_refused && !moved_on {
                        self.update_refused()
                    } else {
                        Task::none()
                    },
                    switch_notice,
                    if account_removed {
                        self.reload_registry()
                    } else {
                        Task::none()
                    },
                    restore,
                ])
            }
        }
    }
}
