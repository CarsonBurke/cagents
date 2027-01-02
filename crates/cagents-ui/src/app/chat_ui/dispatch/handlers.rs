use super::*;

impl Cagents {
    pub(in crate::app::chat_ui) fn handle_chat_switch(&mut self, card: CardId) -> Task<Message> {
        self.switch_chat(card, false)
    }

    /// Switches `card` between its chat and its terminal. One whose turn that
    /// would end asks first, unless `confirmed`.
    pub(in crate::app) fn switch_chat(&mut self, card: CardId, confirmed: bool) -> Task<Message> {
        if let Some(reason) = self.chat_switch_blocker(card) {
            self.status = Some(
                if self.chat_start_pending(card)
                    || self.codex_ending_for_chat(card)
                    || self.pending_terminal_spawn(card)
                {
                    TransientNotice::warning(Raised::Asked, reason.into_owned())
                } else {
                    TransientNotice::error(Raised::Asked, reason.into_owned())
                },
            );
            return Task::none();
        }
        if let Some(mut runtime) = self.chat_ui.parked.remove(&card) {
            if let Some(terminal) = runtime.session.terminal.as_ref()
                && let Some(origin) =
                    self.terminal_return_draft(terminal.id, Some(&runtime.session))
            {
                Arc::make_mut(&mut self.durable)
                    .kept_chat_drafts
                    .remove(&origin);
                self.chat_ui.kept_attachments.remove(&origin);
            }
            runtime.show(true);
            runtime.refresh();
            // Its labels missed whatever changed while it was parked.
            runtime.relabel_pull_requests();
            let session = runtime.session.clone();
            let handle_closed = runtime
                .handle()
                .is_some_and(|handle| !handle.is_connected());
            let mut closed_target = None;
            if handle_closed && !runtime.disconnected {
                runtime.set_disconnected(true);
                runtime
                    .error
                    .get_or_insert_with(|| "Chat connection closed".into());
                runtime.side_question_lost();
                closed_target = Some(runtime.target);
            }
            let disconnected = runtime.disconnected;
            if let Some(CardRuntime::Terminal(terminal)) =
                self.cards.insert(card, CardRuntime::Chat(runtime))
            {
                self.retire_switched_terminal(terminal, &session);
            }
            if let Some(target) = closed_target {
                self.end_idle_resume(target);
            }
            self.commit_chat_session(card, session);
            // It may have lost its connection behind the terminal, where
            // nothing brings it back.
            if disconnected {
                let rejoin = self.chat_connection_lost(card, Instant::now());
                let given_up = match closed_target {
                    Some(target) if !self.chat_reconnects_quietly(card) => {
                        self.give_up_put_off(target)
                    }
                    _ => Task::none(),
                };
                return Task::batch([rejoin, given_up]);
            }
            return Task::none();
        }
        match self.card_state(card).map(|state| &state.kind) {
            Some(CardKind::Terminal(terminal)) => {
                let source = terminal.continuity.live_proof();
                let session = match conversion(terminal) {
                    Ok(session) => session,
                    Err(error) => {
                        self.status = Some(TransientNotice::error(Raised::Asked, error));
                        return Task::none();
                    }
                };
                if source.is_none() && !session.owns_codex_listener() {
                    if session.launch.session_id.is_some() && self.ended_terminal(card).is_some() {
                        return self.continue_ended_terminal(card, session);
                    }
                    // Nothing is running, so there is nothing to take
                    // over and no handoff to authorize, and no exact
                    // conversation is known to have ended here: the same
                    // configuration opens a new conversation natively.
                    // Refusing here rejected the one case that needs no
                    // live process, which left a stopped agent terminal
                    // with no way into the chat at all.
                    //
                    // The new conversation opens as a card of its own
                    // beside the stopped terminal. It is not the
                    // terminal converted in place: a conversion is only
                    // ever the exact handoff of one conversation, and
                    // saved state refuses any other. Nor does it take
                    // the terminal's place, because the terminal may still
                    // relaunch a conversation it ran, which would otherwise
                    // be lost in one click.
                    let Some(recipe) =
                        crate::model::agent_recovery::fresh_recipe(&session.launch.recipe)
                    else {
                        self.status = Some(TransientNotice::error(
                            Raised::Asked,
                            "This terminal was started with options chat can't use, so it stays a terminal.",
                        ));
                        return Task::none();
                    };
                    // A terminal still starting may yet run its agent,
                    // and then switches to chat as that agent.
                    if self.pending_terminal_spawn(card) {
                        self.report_wait(
                            Wait::TerminalStart(card),
                            TransientNotice::warning(
                                Raised::Asked,
                                "This terminal is still starting. Switch once it has started or stopped.",
                            ),
                        );
                        return Task::none();
                    }
                    let terminal = terminal.id;
                    let draft_from = self.reclaim_stopped_terminal_draft(card, terminal, &session);
                    let unrestricted = bypasses_approvals(&recipe);
                    let fresh = chat::Session {
                        native_continuity: Default::default(),
                        owned_codex_listener: None,
                        id: crate::model::TerminalId::new(),
                        launch: chat::Launch {
                            recipe,
                            session_id: None,
                            ..session.launch
                        },
                        proof: None,
                        terminal: None,
                    };
                    self.status = Some(TransientNotice::warning(
                        Raised::Asked,
                        if unrestricted {
                            "This terminal's agent is not running, so a new chat was opened beside it, with this terminal's approvals and sandbox left off."
                        } else {
                            "This terminal's agent is not running, so a new chat was opened beside it."
                        },
                    ));
                    return self.insert_chat_card(fresh, Some(card), draft_from);
                }
                let run_by_hand = (source.is_some()
                    && session.launch.provider == Provider::Codex
                    && !codex_cli_view(terminal, &session))
                .then_some(terminal.id);
                if !confirmed && let Some(asked) = self.ask_before_chat_switch(card) {
                    return asked;
                }
                if let Some(terminal) = run_by_hand {
                    // The turn asked about may be over by now, and the person
                    // agreed to end no other.
                    let end_turn = confirmed && self.terminal_switch_would_end(card).is_some();
                    return self.end_codex_for_chat(card, terminal, end_turn);
                }
                // The daemon reattaches its exact managed thread automatically.
                // Unmanaged terminals are never matched by directory or recency.
                let terminate = session.launch.provider != Provider::Codex;
                self.start_chat(card, session, chat::Intent::Start, source, terminate)
            }
            Some(CardKind::Chat(_)) => {
                if self
                    .card_state(card)
                    .is_none_or(|state| !state.existence.is_open())
                {
                    return Task::none();
                }
                if !confirmed && let Some(asked) = self.ask_before_chat_switch(card) {
                    return asked;
                }
                // Only a connected conversation with a confirmed
                // identity can ask the daemon for its exact terminal;
                // every other card still has a terminal to become.
                let runtime = match self.cards.get(&card) {
                    Some(CardRuntime::Chat(runtime)) if runtime.connected_and_named() => runtime,
                    Some(CardRuntime::Chat(runtime))
                        if runtime.local_return_blocker().is_some() =>
                    {
                        self.status = runtime
                            .local_return_blocker()
                            .map(|blocker| TransientNotice::error(Raised::Asked, blocker));
                        return Task::none();
                    }
                    _ => return self.return_chat_locally(card),
                };
                if let Some(reason) = runtime.handoff_blocker() {
                    self.status = Some(TransientNotice::error(Raised::Asked, reason));
                    return Task::none();
                }
                let Some(handle) = runtime.handle().cloned() else {
                    return Task::none();
                };
                let mut session = runtime.session.clone();
                session.launch.session_id = handle.snapshot().session_id.clone();
                let terminal = match return_terminal(&session) {
                    Ok(terminal) => terminal,
                    Err(error) => {
                        self.status = Some(TransientNotice::error(Raised::Asked, error));
                        return Task::none();
                    }
                };
                let target = runtime.target;
                let _ = terminal;
                self.forget_routing_send(card);
                self.chat_ui.deferred_pane_resumes.remove(&card);
                self.chat_ui.phases.insert(
                    target.card,
                    Phase::Returning {
                        target,
                        local: None,
                        close_requested: false,
                    },
                );
                cosmic::task::future(async move {
                    let result = tokio::task::spawn_blocking(move || handle.return_terminal())
                        .await
                        .map_err(|error| chat::StartFailure::from(error.to_string()))
                        .and_then(|result| result);
                    Message::ChatUi(Action::HandoffFinished(target, result.map(Box::new)))
                })
            }
            _ => Task::none(),
        }
    }

    pub(super) fn handle_chat_wake(&mut self, target: Target, wake: Wake) -> Task<Message> {
        // The wake is for the whole window, even if its sender has gone.
        if matches!(wake, Wake::HiddenBodyGrew) {
            warm::mark_dirty();
            self.trim_warm_chats();
            return Task::none();
        }
        if let Some(task) = self.saved_view_woke(target, &wake) {
            return task;
        }
        let wake = match wake {
            Wake::CompletedQueue {
                source,
                messages,
                current,
            } => {
                let Some(receipt) = CompletedChatQueue::new(*source, messages, current) else {
                    return Task::none();
                };
                if self.current_completed_queue_target(target, &receipt)
                    || self.reopening_completed_queue_target(target, &receipt)
                {
                    return self.restore_completed_chat_queues(target.card, vec![receipt], true);
                }
                if matches!(self.chat_ui.phases.get(&target.card),
                    Some(Phase::Starting(attempt)) if attempt.target == target
                        && attempt.reopening_admission.is_none())
                {
                    self.chat_ui
                        .completed_queues
                        .entry(target.card)
                        .or_insert_with(|| PendingCompletedChatQueues {
                            target,
                            receipts: Vec::new(),
                        })
                        .push(receipt);
                }
                return Task::none();
            }
            Wake::SideAnswer(answer) => {
                self.side_answered(target, answer);
                return Task::none();
            }
            wake => wake,
        };
        if let Some(started) = self.chat_ui.peer_started.get(&target.card)
            && self.chat_ui.draft_models.contains_key(&target.card)
            && self.chat_runtime(target).is_some_and(|runtime| {
                runtime.session.id == *started
                    && runtime
                        .handle()
                        .is_some_and(|handle| handle.has_accepted_user_input())
            })
        {
            self.chat_ui.draft_models.remove(&target.card);
        }
        // Ready refreshes the new handle. An early disconnect
        // carries a reason the handle's liveness cannot recover.
        if self.chat_start_pending(target.card) {
            if let Wake::Disconnected(error) = wake {
                if let Some(Phase::Starting(attempt)) = self.chat_ui.phases.get_mut(&target.card)
                    && attempt.target == target
                {
                    attempt.disconnect.get_or_insert(error);
                }
                return Task::none();
            }
            // The account reports go unread, as the recipe may already
            // name the account the conversation is moving to, but
            // not left queued: the queue wakes the surface only when
            // it fills from empty, so reports left behind would keep
            // every later one on this connection from waking it.
            if matches!(wake, Wake::AccountUsage)
                && let Some(handle) = self
                    .chat_runtime_mut(target)
                    .and_then(|runtime| runtime.handle())
            {
                handle.take_account_usage();
            }
            return Task::none();
        }
        // Before the runtime is borrowed, as the account it reports
        // on belongs to the whole window.
        if matches!(wake, Wake::AccountUsage) {
            return self.take_chat_account_usage(target);
        }
        let needs_name = self.channel_needs_name(target.card);
        let card_activity = self.sidebar_state.card_activity(target.card);
        let start_carries_message = self.start_carries_message(target.card);
        if let Some(runtime) = self.chat_ui.parked.get_mut(&target.card)
            && runtime.target == target
        {
            let current = match runtime.handle() {
                Some(handle) if matches!(wake, Wake::Changed) => Some(handle.snapshot()),
                _ => None,
            };
            // A queue that changes off screen is saved as it changes.
            let mut queue_changed = false;
            if let Some(snapshot) = &current {
                let ids = snapshot.queued_messages.iter().map(|message| &message.id);
                if !ids.clone().eq(runtime.parked_queue.iter()) {
                    runtime.parked_queue = ids.cloned().collect();
                    queue_changed = true;
                }
            }
            let mut given_up = Task::none();
            if let Wake::Disconnected(error) = wake {
                runtime.set_disconnected(true);
                runtime.error = Some(error);
                runtime.side_question_lost();
                self.end_idle_resume(target);
                given_up = self.give_up_put_off(target);
            }
            if let Some((name, source)) = current
                .filter(|_| needs_name)
                .and_then(|snapshot| self.observe_channel_name(target, &snapshot))
            {
                self.publish_observed_channel_name(target, name, source);
            }
            if queue_changed {
                if let Some(CardKind::Terminal(terminal)) =
                    self.card_state(target.card).map(|state| &state.kind)
                {
                    self.keep_chat_on_terminal_return(target.card, terminal.id, None);
                }
                self.persist();
            }
            return Task::batch([given_up, self.observe_update_resume_advance(target.card)]);
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card) else {
            return Task::none();
        };
        if runtime.target != target {
            return Task::none();
        }
        // Wakes come only from a live connection.
        let Some(handle) = runtime.handle().cloned() else {
            return Task::none();
        };
        if runtime.reopening.is_some()
            && (matches!(wake, Wake::Disconnected(_)) || handle.session() != runtime.session)
        {
            // Losing an attach-only reader cannot authorize a new actor.
            return self.reopening_chat_disconnected(target.card);
        }
        runtime.refresh_session();
        let lost = matches!(wake, Wake::Disconnected(_));
        match wake {
            Wake::ExitedQueue(..) | Wake::CompletedQueue { .. } => Task::none(),
            Wake::Changed => {
                // A hidden chat with a pending send follows the conversation
                // and gets ordinary changes instead of HiddenBodyGrew.
                if runtime.held().is_some() {
                    warm::mark_dirty();
                }
                let before = Arc::clone(&runtime.snapshot);
                let previous_limit = runtime.failure_ui.limit_occurrence;
                let rehydrating = runtime.presentation_evicted;
                let refresh_part =
                    crate::ui_trace::part(crate::ui_trace::Phase::Update, "wake refresh");
                let signed_in_before = runtime.signed_in_at;
                let refused_before = runtime.auth_error().is_some();
                runtime.refresh();
                let signed_out = !refused_before && runtime.auth_error().is_some();
                let signed_in = runtime.signed_in_at != signed_in_before;
                let draft_echo_settled = std::mem::take(&mut runtime.draft_echo_settled);
                let accepted_changed = runtime.commands.take_accepted_changed();
                drop(refresh_part);
                let rest_part = crate::ui_trace::part(crate::ui_trace::Phase::Update, "wake rest");
                // An exit can be reported after what answered the
                // last send, as the daemon reports one that happened
                // while it was busy only once it is free. Sending
                // again no longer applies: the provider's own report
                // and the way back to it stand instead.
                if runtime.snapshot.exited {
                    runtime.withdraw_send_answer();
                    runtime.side_question_stopped();
                }
                let settle_part =
                    crate::ui_trace::part(crate::ui_trace::Phase::Update, "wake settle");
                if rehydrating {
                    runtime.settle_opening();
                } else {
                    runtime.settle_streaming_answer();
                }
                drop(settle_part);
                // First hydration can load historical provider errors
                // never classified in this window. Current Snapshot/
                // Local rejection handoff is recorded by refresh itself.
                let new_limit =
                    !rehydrating && runtime.failure_ui.limit_occurrence != previous_limit;
                runtime.limit_refresh_pending |= new_limit
                    && runtime.visible.load(Ordering::Relaxed)
                    && matches!(
                        runtime.session.launch.provider,
                        Provider::Claude | Provider::Codex
                    );
                // What the provider holds is saved as it changes, so a
                // queue outlives a provider that goes with the computer.
                let restored_waiting =
                    runtime.restore_exited_queue(&mut self.chat_ui.returned_queue_messages);
                let queue_changed = before.queued_messages != runtime.snapshot.queued_messages;
                let ended = runtime.snapshot.exited || runtime.disconnected;
                let takes_commands = !ended && runtime.snapshot.ready;
                if takes_commands && runtime.held_choices.is_empty() {
                    runtime.followups_connected();
                }
                let mut deferred_idle_resume = if takes_commands {
                    runtime.take_idle_resume(target)
                } else {
                    None
                };
                // What was put off can wait for a provider that ended instead.
                let goes_again = runtime.commands.awaits_chat()
                    && (takes_commands || (runtime.snapshot.exited && runtime.connected()));
                let parked = runtime.silently_parked();
                let names_fork = runtime.names_new_fork();
                let fork = if names_fork {
                    runtime.fork_requested = false;
                    runtime.fork_seen = runtime.snapshot.forked.clone();
                    let forked = runtime.snapshot.forked.as_ref();
                    forked.and_then(|id| runtime.copy_named(id))
                } else {
                    None
                };
                let (state, background) = handle.take_activity();
                let activity = runtime.observed_activity(state);
                runtime.follow_activity(activity.state);
                let previous = std::mem::replace(&mut runtime.usage_limit, handle.limit());
                let limit_changed = previous != runtime.usage_limit;
                let reported_limit = limit_changed && runtime.usage_limit.is_some();
                runtime.set_agent_addresses(handle.agent_addresses());
                let limited = runtime.usage_limit.is_some();
                let colour_details = colour_pending_details(runtime);
                let session_id = runtime.session.id;
                handle.take_observed();
                let snapshot = handle.snapshot();
                if ended {
                    self.end_idle_resume(target);
                }
                // Pane names use the same bounded observation cache as
                // channel names, including secondary conversations. Only
                // the current primary may publish a channel suggestion.
                let observed_name = self.observe_channel_name(target, &snapshot);
                let title = observed_name.clone();
                if needs_name && let Some((name, source)) = observed_name {
                    self.publish_observed_channel_name(target, name, source);
                }
                self.decision_inbox.clear_disconnected(session_id);
                self.observe_agent_status_for_card(target.card, Some(activity), background);
                self.sync_decision_inbox_for(target.card, session_id);
                self.sidebar_state.set_card_limited(target.card, limited);
                if limit_changed {
                    self.refresh_limit_rows();
                }
                self.sidebar_state
                    .set_card_schedule(target.card, handle.schedule());
                self.commit_runtime_chat_session(target.card);
                self.trim_warm_chats();
                let title_changed =
                    title.is_some_and(|title| self.adopt_conversation_title(target, title));
                if queue_changed || restored_waiting || draft_echo_settled {
                    self.persist();
                } else if title_changed {
                    self.persist_reconstructible();
                }
                let save_accepted = if accepted_changed {
                    self.save_snapshot_soon()
                } else {
                    Task::none()
                };
                let refresh_limits = self.refresh_chat_limit_accounts();
                let refresh_login = if signed_in {
                    self.reread_mended_account(target)
                } else {
                    Task::none()
                };
                drop(rest_part);
                if names_fork && fork.is_none() {
                    self.say_in_chat(target.card, edit_in_new_chat::COPY_NOT_OPENED);
                }
                let _tasks_part =
                    crate::ui_trace::part(crate::ui_trace::Phase::Update, "wake tasks");
                Task::batch([
                    self.observe_update_resume_advance(target.card),
                    colour_details,
                    save_accepted,
                    refresh_limits,
                    refresh_login,
                    if reported_limit || signed_out {
                        self.refresh_alternates(target)
                    } else {
                        Task::none()
                    },
                    if new_limit {
                        self.await_limit_answer(target)
                    } else {
                        Task::none()
                    },
                    if limit_changed {
                        self.ask_limit_wait(target)
                    } else {
                        Task::none()
                    },
                    self.list_chat_models(target.card),
                    self.ask_stops_left_running(target),
                    self.ask_after_stop(target, false),
                    self.ask_edits(target),
                    self.resume_current_find(target, true),
                    // A command waiting for the turn a message
                    // starts goes once the conversation shows it.
                    if !goes_again {
                        self.next_chat_command(target)
                    } else if takes_commands || parked {
                        self.go_again(target, deferred_idle_resume.take())
                    } else {
                        self.give_up_put_off(target)
                    },
                    self.dispatch_queued(target),
                    self.resume_history_navigation(target),
                    // An open Files changed panel follows the edits.
                    self.follow_chat_changes(target, FollowChanges::Changed),
                    deferred_idle_resume.map_or_else(Task::none, |pending| {
                        self.dispatch_idle_resume(target, pending)
                    }),
                    fork.map_or_else(Task::none, |session| self.place_chat_fork(target, session)),
                ])
            }
            Wake::Observed => {
                handle.take_observed();
                self.commit_runtime_chat_session(target.card);
                Task::none()
            }
            // A hidden conversation learns of its limit this way too,
            // without reading its transcript.
            Wake::Limit => {
                let previous = std::mem::replace(&mut runtime.usage_limit, handle.limit());
                let limited = runtime.usage_limit.is_some();
                let limit_changed = previous != runtime.usage_limit;
                let reported_limit = limited && limit_changed;
                runtime.release_refused_send();
                self.sidebar_state.set_card_limited(target.card, limited);
                if limit_changed {
                    self.refresh_limit_rows();
                }
                // The daemon tells of the same limit again when what the
                // conversation waits for changes.
                Task::batch([
                    if reported_limit {
                        self.refresh_alternates(target)
                    } else {
                        Task::none()
                    },
                    self.ask_limit_wait(target),
                    // What waited for usage goes once there is some.
                    self.dispatch_queued(target),
                ])
            }
            // A hidden conversation's row learns this way that it
            // will run again by itself, without its transcript.
            Wake::Schedule => {
                self.sidebar_state
                    .set_card_schedule(target.card, handle.schedule());
                Task::none()
            }
            // A card's turn is drawn again only for what its
            // fingerprint holds, which counts the addresses.
            Wake::AgentAddresses => {
                runtime.set_agent_addresses(handle.agent_addresses());
                Task::none()
            }
            Wake::Activity => {
                let (state, background) = handle.take_activity();
                let activity = runtime.observed_activity(state);
                runtime.follow_activity(activity.state);
                let session_id = runtime.session.id;
                self.decision_inbox.clear_disconnected(session_id);
                self.commit_runtime_chat_session(target.card);
                self.observe_agent_status_for_card(target.card, Some(activity), background);
                self.sync_decision_inbox_for(target.card, session_id);
                self.trim_warm_chats();
                Task::none()
            }
            // Taken above, for a parked conversation too.
            Wake::AccountUsage => Task::none(),
            Wake::Disconnected(error) => {
                // The reader can accept the first message before its
                // command callback reaches the UI. Preserve that
                // execution across EOF, as the command-error path does.
                let awaiting_first_receipt = runtime.commands.first_prompt_awaits_receipt();
                let first_not_taken = runtime.queued.is_some()
                    && !handle.has_accepted_user_input()
                    && !awaiting_first_receipt;
                let pending_before_disconnect =
                    super::super::decision_inbox::pending_activity_before_disconnect(
                        runtime,
                        card_activity,
                    );
                runtime.set_disconnected(true);
                if runtime.lost_attachment() && !start_carries_message {
                    // A quick restart can race the last stopped snapshot.
                    // Keep what waited for that provider with the reader, unless
                    // this window's own fresh send started the resume.
                    runtime.hold_after_stop();
                }
                runtime.error = Some(error.clone());
                runtime.side_question_lost();
                let session = runtime.session.clone();
                self.end_idle_resume(target);
                self.decision_inbox
                    .note_disconnected(session.id, pending_before_disconnect);
                self.commit_chat_session(target.card, session);
                let rejoin = if lost {
                    // Nobody has to find this pane's Reconnect: the window
                    // tries the connection again by itself.
                    self.chat_connection_lost(target.card, Instant::now())
                } else {
                    Task::none()
                };
                if self.chat_reconnects_quietly(target.card) {
                    // Between the end of the connection and this, the queue
                    // reads its decision as one to look at again.
                    self.sync_decision_inbox_summary();
                    return rejoin;
                }
                self.chat_loss_shows(target.card);
                let given_up = if first_not_taken {
                    self.reattach_forget(target.card);
                    self.revert_chat_draft(target, Some(error))
                } else {
                    self.give_up_put_off(target)
                };
                Task::batch([rejoin, given_up])
            }
            Wake::SideAnswer(_) | Wake::HiddenBodyGrew => Task::none(),
        }
    }

    pub(super) fn handle_chat_submit(&mut self, target: Target, mode: PromptMode) -> Task<Message> {
        if let Some(runtime) = self.chat_runtime(target) {
            runtime.find_navigation.reader_moved();
        }
        // It is on its way already and goes once the chat is back.
        if self.waits_for_chat_return(target.card)
            && self
                .chat_runtime(target)
                .is_some_and(Runtime::send_waits_for_provider)
        {
            return Task::none();
        }
        // Sending while dictating waits for the last words.
        if let Some(task) = self.dictation_send(target, mode) {
            return task;
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if runtime.session.launch.provider == Provider::Omp {
            let recovering = runtime.history.recalling_recoverable();
            runtime.refresh_session();
            if recovering && !runtime.history.recalling_recoverable() {
                return self.decline_send(
                    target,
                    SendRefusal::ProviderConversationChanged,
                    "The agent switched chats. Review the draft and send again.",
                );
            }
        }
        if runtime.choosing_attachments() {
            return self.decline_send(target, SendRefusal::FileChooserOpen, CHOOSING_REFUSAL);
        }
        // A side question goes beside whatever the conversation is
        // doing: no account routing, queue or wait for the turn. It
        // says itself why it can't be asked.
        if side_question::invocation(&runtime.composer.text()).is_some() {
            return self.ask_side_question(target);
        }
        let draft = runtime.is_draft();
        // Refuse before account routing, paste deferral or queue
        // mutation can consume the draft. Nothing goes past a first
        // message still on its way; the draft stays as written.
        if self.refuse_send(target) {
            return Task::none();
        }
        // Say why the message can't go before an attachment can
        // defer it to a pane that is already on its way elsewhere.
        if draft && self.pane_transfer_pending(target.card) {
            return self.decline_send(target, SendRefusal::PaneMoving, PANE_MOVING);
        }
        let in_box = self.quick_chat.shown_card() == Some(target.card);
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        // A first message the update restore refused may go again
        // once the restore isn't waited on, as the pane's Send again
        // sends it. An empty composer has nothing to send again.
        if runtime.update_restore_released() && runtime.composer_has_draft() {
            runtime.release_start_block();
        }
        if runtime.command_leaves_quotes(mode) {
            runtime.note_attempt("Take the quotes off to use this command.");
            return Task::none();
        }
        // What a device didn't receive belongs to the draft until it is
        // discarded: the message goes with it, not silently without.
        if runtime.attachment_inserts.unsent.is_some()
            && !matches!(
                slash_invocation(&runtime.composer.text(), &runtime.snapshot),
                Some(SlashInvocation::Permissions | SlashInvocation::PermissionsArguments)
            )
        {
            return self.retry_unsent_attachments(target, Some(mode));
        }
        if runtime.attachment_inserts.count() != 0 {
            match slash_invocation(&runtime.composer.text(), &runtime.snapshot) {
                Some(SlashInvocation::PermissionsArguments) => {
                    runtime.note_attempt(
                        "Use /permissions without arguments to open the permissions panel.",
                    );
                }
                Some(SlashInvocation::Permissions) => {
                    runtime.note_attempt(
                        "Wait for the paste to finish, or use the permissions button.",
                    );
                }
                _ => {
                    let deferred = runtime
                        .attachment_inserts
                        .admission
                        .defer_send(mode, runtime.snapshot.turn_generation);
                    // Sent again, so it waits once more.
                    if deferred {
                        runtime.end_standing(&composer_note::Standing::SendAgain);
                        runtime.drop_attempt_note();
                    }
                }
            }
            return Task::none();
        }
        // The box's pictures are all in by now, and the message goes as one
        // written in a pane does.
        if runtime.pictures_above && !in_box {
            runtime.name_pictures();
            runtime.show_pictures_above(false);
        }
        if let Some(sent) = self.send_plan_changes(target) {
            return sent;
        }
        // Routing an account writes the composer's conversation over
        // the card's, so catch up if the card has moved on first.
        let workspace_admitted = self.shared_views.reopening.is_none()
            && !self.chat_has_reopening_attachment(target.card);
        if workspace_admitted && let Some(stored) = self.replaced_draft(target) {
            return self.resume_replaced_draft(target, stored);
        }
        if workspace_admitted && let Some(sent) = self.send_on_next_account(target, mode) {
            return sent;
        }
        if workspace_admitted && let Some(refresh) = self.wait_for_routing_usage(target, mode) {
            return refresh;
        }
        if workspace_admitted
            && let Some((account, revision)) = self.automatic_chat_account(target, mode)
        {
            return self.send_on_automatic_account(target, account, revision, mode);
        }
        if workspace_admitted
            && let Some((current, runtime)) = self.automatic_chat_source(target, mode)
        {
            let only = self.chat_account_limited_to(runtime);
            let note = self.no_alternate_note(&current, only.as_ref(), runtime.chosen_model().id);
            return self.decline_send(target, SendRefusal::AccountUnavailable, note);
        }
        let held_for_update = self.chat_held_for_update(target);
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.update_holds = held_for_update;
        if matches!(
            slash_invocation(&runtime.composer.text(), &runtime.snapshot),
            Some(SlashInvocation::PermissionsArguments)
        ) {
            runtime
                .note_attempt("Use /permissions without arguments to open the permissions panel.");
            return Task::none();
        }
        if matches!(
            slash_invocation(&runtime.composer.text(), &runtime.snapshot),
            Some(SlashInvocation::Permissions)
        ) {
            runtime.finish_history_walk_after_send(&[]);
            runtime.error = None;
            let task = self.handle_chat_ui(Action::PermissionPicker(target, true));
            // Typed in the composer, so Escape returns there.
            if let Some(runtime) = self.chat_runtime_mut(target) {
                runtime.picker_opener = Some(card_control_id(target.card, "chat-composer"));
            }
            return task;
        }
        if runtime.composer.text().trim().is_empty() && runtime.attachments.is_empty() {
            return Task::none();
        }
        // Resuming is the composer's own command, answered here in
        // every state the conversation can be in.
        if let Some(query) = resume_invocation(&runtime.composer.text()) {
            let Some(task) = self.open_resume_from(target.card, query) else {
                return Task::none();
            };
            // The command is spent once the picker answers it; a draft
            // it leaves untouched gives its place to what is resumed. One
            // set aside to recall the command comes back, and keeps its
            // place.
            if let Some(runtime) = self.chat_runtime_mut(target) {
                runtime.finish_history_walk_after_send(&[]);
                runtime.error = None;
            }
            self.resume_ui.replace = self.chat_draft_is_empty(target.card).then_some(target.card);
            return task;
        }
        if runtime.is_draft() {
            // The chat would start only to refuse this and give it back.
            if let Err(refusal) = submission(
                &runtime.composer.text(),
                &runtime.snapshot,
                &runtime.attachments,
                PromptMode::Send,
            ) {
                return self.decline_send(target, SendRefusal::SubmissionRejected, refusal);
            }
            return self.route_chat_draft(target);
        }
        if runtime.goes_by_returning() {
            return self.send_by_returning(target, mode);
        }
        // A confirmed update holds new turns: the prompt waits in
        // the queue like any other until the update is installed.
        if runtime.holds_composer_prompt(mode, held_for_update) {
            // What waits goes as words, which a command sent outright isn't.
            if mode == PromptMode::Send
                && matches!(
                    slash_invocation(&runtime.composer.text(), &runtime.snapshot),
                    Some(SlashInvocation::Command(_) | SlashInvocation::Compact)
                )
            {
                return self.decline_send(
                    target,
                    SendRefusal::SubmissionRejected,
                    if held_for_update {
                        "This chat is about to be updated. Use this command once that is done."
                    } else {
                        "Send or remove the messages waiting here first, then use this command."
                    },
                );
            }
            runtime.clear_stop_on_return();
            runtime.queue_written(runtime.holds_until_connected());
            let busy = runtime.turn_under_way();
            let continued = self.update_resume_continued(target.card);
            let dispatched = if busy {
                Task::none()
            } else {
                self.dispatch_queued(target)
            };
            return Task::batch([continued, dispatched, self.follow_sent_message(target)]);
        }
        let unavailable = match mode {
            PromptMode::Steer if !runtime.snapshot.capabilities.steer => {
                Some("This chat can't accept a message in the current turn.")
            }
            PromptMode::Queue if !runtime.snapshot.capabilities.queue => {
                Some("This chat can't queue a message right now.")
            }
            PromptMode::Send if runtime.turn_under_way() => {
                // Providers without their own queue can still hold
                // a follow-up in this window until the turn ends.
                Some(if runtime.submit_modes().contains(&PromptMode::Steer) {
                    "The agent is working. Send your message while it works, or when it's done."
                } else {
                    "The agent is working. Choose Send when it's done, or wait until it is."
                })
            }
            _ => None,
        };
        if let Some(note) = unavailable {
            return self.decline_send(target, SendRefusal::ModeUnavailable, note);
        }
        let text = runtime.composer.text();
        let command = match submission(&text, &runtime.snapshot, &runtime.attachments, mode) {
            Ok(command) => command,
            Err(refusal) => {
                return self.decline_send(target, SendRefusal::SubmissionRejected, refusal);
            }
        };
        let continued = self.update_resume_continued(target.card);
        let sent = match self.enqueue_chat_command(
            target,
            command,
            Carrying::Draft,
            None,
            LatestReader::Follow,
        ) {
            Some(sent) => Task::batch([sent, self.follow_sent_message(target)]),
            None => self.decline_send(
                target,
                SendRefusal::CommandNotAdmitted,
                "The chat could not take this message. Send the draft again.",
            ),
        };
        Task::batch([continued, sent])
    }

    /// Takes the reader to the end of the conversation, where the message
    /// they just sent and its answer appear. What arrives without their
    /// asking leaves them where they are reading.
    pub(in crate::app::chat_ui) fn follow_sent_message(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.let_go_of_kept_place();
        if runtime.selected_subagent.is_some() {
            // The message is in the main transcript: it waits there for the
            // reader's return, and the subagent's keeps their place.
            runtime
                .scroll_memory
                .request_edge(None, scroll::Edge::Latest);
            return Task::none();
        }
        self.handle_chat_action(Action::Latest(target))
    }

    pub(super) fn handle_chat_handoff_finished(
        &mut self,
        target: Target,
        result: Result<Box<TerminalSession>, chat::StartFailure>,
    ) -> Task<Message> {
        let result = result.map(|terminal| *terminal);
        let Some(Phase::Returning {
            local: None,
            close_requested: close,
            ..
        }) = self.chat_ui.finish(target, |phase| {
            matches!(phase, Phase::Returning { local: None, .. })
        })
        else {
            return Task::none();
        };
        let Some(source) = self
            .chat_runtime_mut(target)
            .map(|runtime| runtime.return_session())
        else {
            return Task::none();
        };
        if !self.card_state(target.card).is_some_and(|card| {
            card.existence.is_open()
                && match &card.kind {
                    CardKind::Chat(saved) => {
                        saved == &source || background_close::only_confirms(saved, &source)
                    }
                    CardKind::Terminal(saved) => result.as_ref().is_ok_and(|terminal| {
                        terminal.id == saved.id
                            && terminal.launch == saved.launch
                            && terminal.continuity.live_proof() == saved.continuity.live_proof()
                    }),
                    _ => false,
                }
        }) {
            return Task::none();
        }
        // A close asked for during the return runs on whatever the
        // card turned out to be: the terminal it returned to, or the
        // chat that is still there when the return failed.
        let terminal = match result {
            Ok(terminal) => terminal,
            Err(failure) => {
                if failure.recovery == chat::Recovery::TerminalHandoffSourceClosed
                    && let Some(runtime) = self.chat_runtime_mut(target)
                {
                    runtime.refresh_session();
                    runtime.terminal_handoff_stopped = true;
                }
                let report = self.report_return_failed(target.card, failure.message);
                self.reread_chat_activity(target);
                return if close {
                    self.begin_chat_close(target.card)
                } else {
                    // The daemon may have switched the pane all the same and
                    // its answer been lost. What it published was held back
                    // for this switch, and shows now.
                    let shown = self.reconcile_shared_views();
                    let returned = self
                        .card_state(target.card)
                        .is_some_and(|card| matches!(card.kind, CardKind::Terminal(_)));
                    if returned {
                        self.resolve_notice(NoticeKey::ChatReturn(target.card));
                        return shown;
                    }
                    // Its turn may have ended meanwhile.
                    Task::batch([report, shown, self.dispatch_queued(target)])
                };
            }
        };
        self.resolve_notice(NoticeKey::ChatReturn(target.card));
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if let Some(reason) = runtime.handoff_blocker()
            && !close
        {
            self.status = Some(TransientNotice::error(Raised::Asked, reason));
            return Task::none();
        }
        // The terminal has the next turn. What waited here for it is kept in
        // the composer, and never goes by itself beside the terminal.
        if !runtime.followups_sending() {
            runtime.return_followups();
        }
        let Some(snapshot) = runtime.handle().map(|handle| handle.snapshot()) else {
            return Task::none();
        };
        runtime.session.launch.session_id = snapshot.session_id.clone();
        let preserve = runtime.session.launch.provider == Provider::Codex && !snapshot.exited;
        if preserve {
            runtime.session.terminal = Some(Box::new(terminal.clone()));
        }
        let session = runtime.session.clone();
        let chat = session.id;
        if preserve {
            // Save the confirmed thread and console for local conversion.
            // The daemon publishes the managed pane's final surface.
            if self.install_chat_session(target.card, session).is_some() {
                let _ = self.save_workspace_with_view_publication(|_| {});
            }
        } else {
            self.commit_chat_session(target.card, session);
        }
        let kept = self.keep_chat_on_terminal_return(target.card, terminal.id, None);
        if !preserve {
            // The words of its answers are with what was kept, which comes back.
            self.forget_unsent_answers(target.card, chat);
            self.stash_unsent_chat(target.card);
        }
        self.forget_terminal_chat_state(target.card);
        if preserve && let Some(CardRuntime::Chat(mut runtime)) = self.cards.remove(&target.card) {
            runtime.deferred_hold = false;
            // Nothing follows a parked conversation back.
            runtime.set_rejoin(reattach::Rejoin::Left);
            runtime.show(false);
            // The person reads it in the terminal from here.
            runtime.stop_holding();
            runtime.parked_queue = snapshot
                .queued_messages
                .iter()
                .map(|message| message.id.clone())
                .collect();
            self.chat_ui.parked.insert(target.card, runtime);
            self.trim_warm_chats();
        }
        // Enqueue the returned live proof checkpoint. The host retains
        // the transition receipt independently of this UI attachment.
        let task = self.finish_chat_terminal_handoff(target.card, terminal);
        self.chat_forget(target.card);
        if kept != KeptWork::Nothing && !close {
            self.report_notice(TransientNotice::success(
                Raised::Asked,
                if kept == KeptWork::UntilWindowCloses {
                    "Unsent chat work kept. Attachments that weren't sent are kept until this window closes. Switch back to chat or use Resume chat after closing the terminal."
                } else {
                    "Unsent chat work kept. Switch back to chat or use Resume chat after closing the terminal."
                },
            ));
        }
        if close {
            // Called rather than sent: a message could be dropped by a
            // modal opened meanwhile, losing the close the user asked for.
            // A chat parked behind its CLI closes first, exactly as a
            // close of that card does, and the CLI's close follows it.
            let close = if self.chat_has_parked_runtime(target.card) {
                self.begin_chat_close(target.card)
            } else {
                self.continue_card_close(target.card, false)
            };
            Task::batch([task, close])
        } else {
            task
        }
    }

    pub(super) fn handle_chat_scrolled(
        &mut self,
        target: Target,
        subagent: Option<String>,
        scroll: view::Scroll,
        direction: Option<view::Page>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if runtime.selected_subagent != subagent {
            return Task::none();
        }
        if let Some(id) = subagent {
            if direction.is_some() {
                runtime.find_navigation.cancel();
            }
            runtime.subagent_scroll.insert(id, scroll);
            return Task::none();
        }
        let current_layout = scroll.history_layout() == Some(runtime.history_layout());
        if let Some(reached_end) = runtime.kept_place.as_ref().map(|kept| kept.reached_end) {
            // Nothing is loaded beside rows kept over a reconnect. Moving
            // among them is what the next step looks for. Going on past their
            // end leads to the newest messages only where they were those:
            // what comes after any others loads with the reader's place.
            if direction.is_some() {
                runtime.find_navigation.cancel();
            }
            if current_layout {
                runtime.scroll = scroll;
                if reached_end && direction == Some(view::Page::Newer) && scroll.at_bottom() {
                    return self.handle_chat_action(Action::Latest(target));
                }
            }
            return Task::none();
        }
        let hold_requested = !runtime.window_held
            && runtime.visible.load(Ordering::Relaxed)
            && direction.is_some()
            && !scroll.at_bottom()
            && !runtime.snapshot.has_later
            && !runtime.disconnected;
        if direction.is_some() {
            runtime.find_navigation.cancel();
            runtime.history_space.reader_moved();
        }
        if !current_layout {
            // An old or provisional report can leave the live end.
            // Its pixels cannot decide where to seek or fetch next,
            // so keep the gesture for the settled layout to place.
            if hold_requested {
                runtime.defer_history_hold();
            }
            // A page already on its way answers the gesture.
            let paging = runtime
                .commands
                .iter()
                .any(|pending| pending.page.is_some());
            let page = match direction {
                _ if paging => None,
                Some(view::Page::Earlier)
                    if runtime.snapshot.has_earlier
                        && runtime
                            .deferred_page
                            .is_none_or(|page| page == HistoryNavigation::EarlierEdge) =>
                {
                    Some(HistoryNavigation::EarlierEdge)
                }
                Some(view::Page::Newer)
                    if runtime.snapshot.has_later && runtime.deferred_page.is_none() =>
                {
                    Some(HistoryNavigation::NewerEdge)
                }
                _ => None,
            };
            if page.is_some() {
                runtime.deferred_page = page;
            }
            if hold_requested || page.is_some() {
                return self.resume_history_navigation(target);
            }
            return Task::none();
        }
        runtime.scroll = scroll;
        if scroll.at_bottom() {
            runtime.deferred_hold = false;
            if !runtime.snapshot.has_later {
                runtime.unseen_activity = false;
            }
        }
        let sought = runtime.history_index(scroll);
        if sought.is_none() {
            // Reports queue behind the moves that make them, so one
            // from a moment ago in unloaded history can have asked
            // to land after the reader came back. The rows they see
            // now place them when the window arrives.
            runtime.scroll_memory.cancel_landing();
            runtime.sought = None;
            if matches!(
                runtime.deferred_page,
                Some(HistoryNavigation::Seek | HistoryNavigation::ContinueSeek)
            ) {
                runtime.deferred_page = None;
            }
        }
        // A page that failed says so, and is the reader's to retry.
        let failed = runtime.page_failure().map(|failure| failure.page);
        // A track click, a drag of the thumb or a fast fling can take
        // the reader past what is loaded. A page from the window's
        // edge would not reach them, so the window moves to them.
        if let Some(sought) = sought {
            if failed.is_some_and(|page| scroll.shows_space(page)) {
                return Task::none();
            }
            runtime.earlier_asked = None;
            runtime.later_asked = None;
            return self.follow_into_history(target, sought);
        }
        // The window holding the newest items follows them, each one
        // that arrives pushing the oldest out. A reader who moves
        // off its end holds it where it is, so that a turn going on
        // meanwhile does not push what they are reading out into the
        // space standing for unloaded history, where nothing asks
        // for it back while they hold still. Coming back to the end
        // follows the turn again, as End does, once whatever is
        // pending lets it.
        if runtime.window_held && scroll.at_bottom() && !runtime.snapshot.has_later {
            return self.handle_chat_action(Action::Latest(target));
        }
        let mut hold = Task::none();
        if hold_requested {
            runtime.defer_history_hold();
            if runtime.commands.is_idle() && runtime.queued.is_none() {
                runtime.deferred_hold = false;
                if let Some(index) = runtime.live_window_end() {
                    hold = self.chat_send(target, Command::Seek { index }, false);
                }
            }
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return hold;
        };
        // Pages are fetched ahead of the reader, within a couple of
        // screens of a loaded edge rather than at it.
        let (at_top, at_bottom) = (scroll.prefetch_earlier(), scroll.prefetch_later());
        // Leaving that reach is what arms the page at it, so a reader
        // who scrolls away and comes back asks again, while one who
        // stays put asks once.
        if !at_top || direction == Some(view::Page::Newer) {
            if runtime.deferred_page == Some(HistoryNavigation::EarlierEdge) {
                runtime.deferred_page = None;
            }
            runtime.earlier_asked = None;
        }
        if !at_bottom || direction == Some(view::Page::Earlier) {
            if runtime.deferred_page == Some(HistoryNavigation::NewerEdge) {
                runtime.deferred_page = None;
            }
            runtime.later_asked = None;
        }
        let height = Some(scroll.content());
        // A byte-bounded page can contain only collapsed tool output.
        // It fits at both edges, so the gesture chooses the next page;
        // layout and provider updates never start another fetch.
        if direction == Some(view::Page::Earlier)
            && at_top
            && runtime.snapshot.has_earlier
            && runtime.earlier_asked != height
            && failed != Some(view::Page::Earlier)
        {
            if !runtime.commands.is_idle() {
                if runtime
                    .commands
                    .iter()
                    .any(|pending| pending.page.is_none())
                    && runtime
                        .deferred_page
                        .is_none_or(|page| page == HistoryNavigation::EarlierEdge)
                {
                    runtime.deferred_page = Some(HistoryNavigation::EarlierEdge);
                }
                return hold;
            }
            // This gesture answers one a stale layout deferred.
            if runtime.deferred_page == Some(HistoryNavigation::EarlierEdge) {
                runtime.deferred_page = None;
            }
            return self.chat_send(target, Command::LoadEarlier, false);
        }
        if direction == Some(view::Page::Newer)
            && at_bottom
            && runtime.snapshot.has_later
            && runtime.later_asked != height
            && failed != Some(view::Page::Newer)
        {
            if !runtime.commands.is_idle() {
                if runtime.deferred_page.is_none() {
                    runtime.deferred_page = Some(HistoryNavigation::NewerEdge);
                }
                return hold;
            }
            if runtime.deferred_page == Some(HistoryNavigation::NewerEdge) {
                runtime.deferred_page = None;
            }
            return self.chat_send(target, Command::LoadLater, false);
        }
        if runtime.awaits_history_viewport() || scroll.unfilled().is_some() {
            return Task::batch([hold, self.resume_history_navigation(target)]);
        }
        hold
    }
}
