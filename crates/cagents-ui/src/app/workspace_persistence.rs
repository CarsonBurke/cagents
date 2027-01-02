//! Workspace snapshot persistence, replica capture, chat handoffs, and attention state for [`Cagents`].

use super::*;
use cosmic::app::Task;

impl Cagents {
    /// Keeps the saved focus on a pane the window still holds open.
    ///
    /// The saved focus mirrors the strip's, and [`Self::apply_viewport`] is
    /// what carries one to the other. A pane can stop being open with no
    /// viewport update to carry the handoff - another client closes it, its
    /// project is removed - and storage refuses a workspace that focuses a
    /// pane it does not hold open, which sets the whole window aside. So every
    /// snapshot is settled here before it is taken. The strip is asked again
    /// rather than trusted: it can still show a pane whose close it could not
    /// take, and that pane is no more open for being on screen.
    pub(super) fn settle_focus(&mut self) {
        if self.durable.focused.is_none() || self.durable.focused_index().is_some() {
            return;
        }
        let focused = self.workspace.focused().filter(|id| {
            self.durable
                .cards
                .iter()
                .any(|card| card.id == *id && card.existence.is_open())
        });
        Arc::make_mut(&mut self.durable).focused = focused;
    }

    /// What was typed outside the chats and not sent, which the window saves.
    pub(super) fn unsent_text(&self) -> crate::model::UnsentText {
        let (chat, chat_picture) = self.unsent_quick_chat();
        crate::model::UnsentText {
            feedback: self.candidates_ui.unsent_feedback(),
            comments: self.candidates_ui.unsent_comments(),
            comment_chats: self.comment_chats.keys(),
            runs: self.palette.unsent_runs(),
            commits: self.sidebar_state.unsent_commits(),
            device_commits: self.device_ui.unsent_commits(),
            pull_requests: self.dialogs.unsent_pull_requests.clone(),
            merges: self.merge_pull_request.unsent_messages(),
            answers: self.unsent_answers(),
            automations: self.automation_ui.unsent(),
            commands: self.commands.pane.unsent(),
            agreed_bots: self.automation_ui.agreed_bots().clone(),
            chat,
            chat_picture,
            page_chats: self.unsent_page_chats(),
        }
    }

    /// Puts back what a window saved of what was typed in it, as it starts.
    pub(super) fn restore_unsent_text(&mut self, mut unsent: crate::model::UnsentText) {
        self.restore_quick_chat(&mut unsent);
        self.restore_page_chats(std::mem::take(&mut unsent.page_chats));
        self.candidates_ui = crate::candidates_ui::State::with_unsent_feedback(unsent.feedback);
        self.comment_chats =
            candidate_comments::Chats::restore(unsent.comment_chats, &unsent.comments);
        self.candidates_ui.restore_comments(unsent.comments);
        self.palette.restore_unsent_runs(unsent.runs);
        self.sidebar_state.restore_unsent_commits(unsent.commits);
        self.device_ui.restore_unsent_commits(unsent.device_commits);
        self.dialogs.unsent_pull_requests = unsent.pull_requests;
        self.merge_pull_request
            .restore_unsent_messages(unsent.merges);
        self.chat_ui.unsent_answers = unsent.answers;
        self.automation_ui.restore_unsent(unsent.automations);
        self.automation_ui.restore_agreed(unsent.agreed_bots);
        self.commands.pane.restore_unsent(unsent.commands);
    }

    /// Saves what was typed outside the chats, when it changed.
    pub(super) fn save_unsent_text_soon(&mut self) -> Task<Message> {
        if self.note_unsent_text() {
            self.save_durable_snapshot_soon()
        } else {
            Task::none()
        }
    }

    /// As [`Self::save_unsent_text_soon`], but at once: as what was typed is
    /// sent, and once it is answered, so that it doesn't come back.
    pub(super) fn save_unsent_text(&mut self) {
        if self.note_unsent_text() {
            self.persist();
        }
    }

    /// Saves the workspace and publishes its views, reported titles included.
    pub(super) fn persist(&mut self) {
        let _ = self.persist_workspace();
    }

    /// As [`Self::persist`], for navigation, reported titles, or daemon-driven
    /// updates that can be reconstructed and need not force a disk flush on
    /// their own.
    pub(super) fn persist_reconstructible(&mut self) {
        self.reported_title_save.cards.clear();
        self.reported_title_save.scroll = false;
        let _ = self.save_projected_workspace_with_durability(
            false,
            crate::session::WriteDurability::Reconstructible,
            |app, _| app.publish_view_changes(),
        );
    }

    pub(super) fn persist_workspace(&mut self) -> Option<Arc<WorkspaceState>> {
        self.reported_title_save.cards.clear();
        self.reported_title_save.scroll = false;
        self.save_workspace()
    }

    /// Hands the writer this window's snapshot without projecting shared
    /// views, for a save of state that none of them reads.
    ///
    /// The snapshot still takes the strip's order into the active channel,
    /// and a pane moved or closed in the strip since the last save changes
    /// what that channel's view holds. Such a save publishes as
    /// [`Self::persist`] does.
    pub(super) fn save_snapshot(&mut self) {
        self.save_snapshot_with_durability(crate::session::WriteDurability::Durable);
    }

    /// As [`Self::save_snapshot`], without forcing a power-loss disk flush on
    /// its own. Any user-authored changes in the snapshot are still promoted
    /// to durable by the store.
    pub(super) fn save_snapshot_reconstructible(&mut self) {
        self.save_snapshot_with_durability(crate::session::WriteDurability::Reconstructible);
    }

    fn save_snapshot_with_durability(&mut self, durability: crate::session::WriteDurability) {
        let _ = self.save_projected_workspace_with_durability(false, durability, |app, moved| {
            if moved {
                app.reported_title_save.cards.clear();
                app.reported_title_save.scroll = false;
                app.publish_view_changes();
            }
        });
    }

    /// Saves the workspace, leaving reported titles waiting for their deferred save.
    pub(super) fn save_workspace(&mut self) -> Option<Arc<WorkspaceState>> {
        self.save_workspace_with_view_publication(Self::publish_view_changes)
    }

    /// Snapshot the active strip before publishing its exact pane projection.
    /// Shared reconciliation supplies an already projected publication pass.
    pub(super) fn save_workspace_with_view_publication(
        &mut self,
        publish: impl FnOnce(&mut Self),
    ) -> Option<Arc<WorkspaceState>> {
        self.save_projected_workspace(false, |app, _| publish(app))
    }

    /// `publish` is told whether taking the strip's order changed a channel's
    /// panes; see [`Self::snapshot_workspace_scope`].
    pub(super) fn save_projected_workspace(
        &mut self,
        replica: bool,
        publish: impl FnOnce(&mut Self, bool),
    ) -> Option<Arc<WorkspaceState>> {
        self.save_projected_workspace_with_durability(
            replica,
            crate::session::WriteDurability::Durable,
            publish,
        )
    }

    pub(super) fn save_projected_workspace_with_durability(
        &mut self,
        replica: bool,
        durability: crate::session::WriteDurability,
        publish: impl FnOnce(&mut Self, bool),
    ) -> Option<Arc<WorkspaceState>> {
        self.shared_views.prune_restoration_requests(&self.durable);
        if !self.durable.pending_terminal_creations.is_empty() {
            let open = self
                .durable
                .cards
                .iter()
                .filter(|card| {
                    card.existence.is_open() && matches!(card.kind, CardKind::Terminal(_))
                })
                .map(|card| card.id)
                .collect::<HashSet<_>>();
            if self
                .durable
                .pending_terminal_creations
                .iter()
                .any(|id| !open.contains(id))
            {
                Arc::make_mut(&mut self.durable)
                    .pending_terminal_creations
                    .retain(|id| open.contains(id));
            }
        }
        self.shared_views
            .forget_settled_creations(&self.durable.pending_terminal_creations);
        #[cfg(test)]
        terminal_output_tests::record_persist();
        let mut phase = WorkspaceProjectionTiming::new(true);
        phase.mark("save_prepare");
        let moved = self.snapshot_workspace_scope();
        phase.mark("save_scope_snapshot");
        publish(self, moved);
        phase.mark("save_publish");
        // Ordered identity work needs its exact complete snapshot now. Scope
        // projection alone is not authority to coalesce these checkpoints.
        tracing::debug!(target: "cagents::workspace_pipeline", stage = "replica_snapshot_policy",
            replica, has_writer = self.session.is_some(),
            adoptions = self.shared_views.adoptions.len(), restorations = self.shared_views.restorations.len(),
            chat_adoptions = self.shared_views.chat_adoptions.len(),
            chat_returns = self.shared_views.chat_returns.len(), "Considered replica snapshot capture");
        if replica
            && self.session.is_some()
            && self.shared_views.adoptions.is_empty()
            && self.shared_views.restorations.is_empty()
            && !self.shared_views.chats_need_recording()
        {
            self.mark_replica_snapshot(Instant::now());
            None
        } else {
            self.capture_prepared_workspace_with_durability(true, durability)
        }
    }

    pub(super) fn mark_replica_snapshot(&mut self, now: Instant) {
        let Some(writer) = &self.session else {
            return;
        };
        if let Some(pending) = &mut self.replica_capture.pending {
            pending.changes = pending
                .changes
                .merge(crate::session::SnapshotChanges::at(now));
        } else {
            self.replica_capture.generation = self.replica_capture.generation.wrapping_add(1);
            self.replica_capture.pending = Some(ReplicaSnapshotDebt {
                changes: crate::session::SnapshotChanges::at(now),
                registry: self.workspace_model.identity,
                workspace: self.durable.id,
                writer: writer.writer_identity(),
            });
            self.replica_capture.rejected = false;
        }
    }

    pub(super) fn snapshot_offer(
        &self,
        state: Arc<WorkspaceState>,
        ordinary: bool,
    ) -> crate::session::SnapshotOffer {
        self.snapshot_offer_with_durability(
            state,
            ordinary,
            crate::session::WriteDurability::Durable,
        )
    }

    pub(super) fn snapshot_offer_with_durability(
        &self,
        state: Arc<WorkspaceState>,
        ordinary: bool,
        durability: crate::session::WriteDurability,
    ) -> crate::session::SnapshotOffer {
        let changes = self.replica_capture.pending.as_ref().map(|pending| {
            if ordinary {
                pending
                    .changes
                    .merge(crate::session::SnapshotChanges::at(Instant::now()))
            } else {
                pending.changes
            }
        });
        crate::session::SnapshotOffer {
            state,
            changes,
            durability,
        }
    }

    pub(super) fn snapshot_offer_answered(&mut self, accepted: bool) {
        if accepted {
            #[cfg(test)]
            {
                self.replica_capture.offers += 1;
            }
            self.replica_capture.pending = None;
            self.replica_capture.generation = self.replica_capture.generation.wrapping_add(1);
            self.replica_capture.timer_armed = false;
            self.replica_capture.rejected = false;
            self.navigation_save = None;
            self.navigation_save_durable = false;
        } else if self.replica_capture.pending.is_some() {
            // A poisoned or closed queue cannot recover by spinning timers.
            // Retain the debt for an explicit save/recovery or replacement.
            self.replica_capture.rejected = true;
            self.replica_capture.timer_armed = false;
        }
    }

    pub(super) fn capture_prepared_workspace_with_durability(
        &mut self,
        ordinary: bool,
        durability: crate::session::WriteDurability,
    ) -> Option<Arc<WorkspaceState>> {
        let started =
            tracing::enabled!(target: "cagents::workspace_pipeline", tracing::Level::DEBUG)
                .then(Instant::now);
        let had_replica_debt = self.replica_capture.pending.is_some();
        let mut accepted = false;
        #[cfg(test)]
        {
            self.replica_capture.captures += 1;
        }
        let saved = self.persistent_workspace();
        self.record_shared_chat_identities();
        // Queue recovery and its exact replay checkpoint belong to the same
        // snapshot. An immediately following close cannot coalesce it away.
        let queue_checkpoints: Vec<_> = self
            .chat_ui
            .pending_queue_checkpoints
            .iter()
            .copied()
            .filter(|(origin, source)| {
                saved
                    .returned_chat_queues
                    .get(origin)
                    .and_then(|sources| sources.get(source))
                    .and_then(|recipient| *recipient)
                    .is_some_and(|recipient| {
                        saved.chat_drafts.contains_key(&recipient)
                            || saved.chat_draft_attachments.contains_key(&recipient)
                            || saved
                                .chat_waiting_messages
                                .get(&recipient)
                                .is_some_and(|queue| !queue.messages.is_empty())
                    })
            })
            .collect();
        let offer = self.snapshot_offer_with_durability(Arc::clone(&saved), ordinary, durability);
        if let Some(writer) = &self.session {
            let result = if self.shared_views.adoptions.is_empty()
                && self.shared_views.restorations.is_empty()
            {
                if queue_checkpoints.is_empty() {
                    writer.offer_snapshot(offer)
                } else {
                    writer.offer_conversion(offer)
                }
            } else {
                writer.offer_terminal_panes(
                    offer,
                    self.shared_views.adoptions.clone(),
                    self.shared_views.restorations.clone(),
                )
            };
            if result.is_ok() {
                self.shared_views.adoptions.clear();
                self.shared_views.restorations.clear();
            }
            accepted = result.is_ok();
            if accepted {
                for checkpoint in queue_checkpoints {
                    self.chat_ui.pending_queue_checkpoints.remove(&checkpoint);
                }
            }
            self.snapshot_offer_answered(accepted);
        } else if self.replica_capture.pending.is_none() {
            // Memory-only windows retain their existing navigation bookkeeping;
            // this is not an accepted offer and acknowledges no replica debt.
            self.navigation_save = None;
            self.navigation_save_durable = false;
        }
        if let Some(started) = started {
            let parent = SNAPSHOT_CAPTURE_PARENT.with(std::cell::Cell::get);
            tracing::debug!(target: "cagents::workspace_pipeline", stage = "window_snapshot_capture",
                elapsed_ns = started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                parent, had_replica_debt, accepted, "Prepared a local window snapshot");
        }
        accepted.then_some(saved)
    }

    pub(super) fn materialize_replica_snapshot(&mut self) {
        if self.replica_capture.pending.is_some() {
            let _ = self.capture_prepared_workspace_with_durability(
                false,
                crate::session::WriteDurability::Reconstructible,
            );
        }
    }

    /// Hands the writer what a deferred save still holds. A write of one
    /// card's conversation made next then finds the window as it is, with a
    /// pane open that was closed until a moment ago, say.
    pub(super) fn save_deferred(&mut self) {
        let durable = self.navigation_save_durable;
        match (self.navigation_save, durable) {
            (Some(DeferredSave::Views), true) => self.persist(),
            (Some(DeferredSave::Views), false) => self.persist_reconstructible(),
            (Some(DeferredSave::Snapshot), true) => self.save_snapshot(),
            (Some(DeferredSave::Snapshot), false) => self.save_snapshot_reconstructible(),
            (None, _) => {}
        }
        self.materialize_replica_snapshot();
    }

    pub(super) fn arm_replica_capture(&mut self) -> Task<Message> {
        if self.replica_capture.timer_armed || self.replica_capture.rejected {
            return Task::none();
        }
        let Some(pending) = &self.replica_capture.pending else {
            return Task::none();
        };
        let delay = pending
            .changes
            .deadline()
            .saturating_duration_since(Instant::now());
        let generation = self.replica_capture.generation;
        self.replica_capture.timer_armed = true;
        cosmic::task::future(async move {
            tokio::time::sleep(delay).await;
            Message::ReplicaCaptureDue(generation)
        })
    }

    pub(super) fn replica_capture_due(&mut self, generation: u64, now: Instant) -> Task<Message> {
        if generation != self.replica_capture.generation || !self.replica_capture.timer_armed {
            tracing::debug!(target: "cagents::workspace_pipeline", stage = "replica_snapshot_wake", outcome = "stale", "Handled replica snapshot timer");
            return Task::none();
        }
        self.replica_capture.timer_armed = false;
        let Some(pending) = &self.replica_capture.pending else {
            tracing::debug!(target: "cagents::workspace_pipeline", stage = "replica_snapshot_wake", outcome = "stale", "Handled replica snapshot timer");
            return Task::none();
        };
        if pending.registry != self.workspace_model.identity
            || pending.workspace != self.durable.id
            || !self
                .session
                .as_ref()
                .is_some_and(|writer| writer.owns_writer(&pending.writer))
        {
            tracing::debug!(target: "cagents::workspace_pipeline", stage = "replica_snapshot_wake", outcome = "owner_changed", "Handled replica snapshot timer");
            self.replica_capture.rejected = true;
            return Task::none();
        }
        if now < pending.changes.deadline() {
            tracing::debug!(target: "cagents::workspace_pipeline", stage = "replica_snapshot_wake", outcome = "early", "Handled replica snapshot timer");
            return self.arm_replica_capture();
        }
        tracing::debug!(target: "cagents::workspace_pipeline", stage = "replica_snapshot_wake", outcome = "capture", "Handled replica snapshot timer");
        self.materialize_replica_snapshot();
        Task::none()
    }

    /// The window to save, after publishing this window's own edits to the
    /// shared views it shows. An edit saved but not published is undone by
    /// the next shared projection, and storage refuses the snapshot that
    /// projection saves when it reverts what storage already holds.
    ///
    /// Conversations the shared views re-pointed chat cards to are recorded
    /// with it, ahead of whichever write the caller makes with it.
    pub(super) fn shared_window_snapshot(&mut self) -> Arc<WorkspaceState> {
        self.shared_window_snapshot_with(Self::publish_view_changes)
    }

    pub(super) fn shared_window_snapshot_with(
        &mut self,
        publish: impl FnOnce(&mut Self),
    ) -> Arc<WorkspaceState> {
        self.snapshot_workspace_scope();
        publish(self);
        let saved = self.persistent_workspace();
        self.record_shared_chat_identities();
        saved
    }

    /// Records the conversations shared views re-pointed chat cards to since
    /// the last save, and the closed chat or terminal cards that were reopened
    /// as chats, for the write of the window's state that has to follow:
    /// storage refuses a write that re-points or reopens a card unless the
    /// change is recorded, and that write queues them ahead of itself.
    pub(super) fn record_shared_chat_identities(&mut self) {
        if !self.shared_views.chats_need_recording() {
            return;
        }
        let Some(writer) = &self.session else {
            return;
        };
        let adoptions = std::mem::take(&mut self.shared_views.chat_adoptions);
        writer.stage_chat_adoptions(adoptions.into_values());
        writer.stage_chat_returns(std::mem::take(&mut self.shared_views.chat_returns));
    }

    pub(super) fn commit_chat_session(&mut self, card: CardId, session: crate::chat::Session) {
        if self.chat_has_reopening_attachment(card) {
            return;
        }
        if self.is_boxed_draft(card) {
            // No channel holds it yet; it is saved with what is typed in it.
            self.install_chat_session(card, session);
            return;
        }
        match self.install_chat_session(card, session) {
            Some(true) => {
                let saved = self.shared_window_snapshot();
                let offer = self.snapshot_offer(saved, true);
                if let Some(writer) = &self.session {
                    let accepted = writer.offer_conversion(offer).is_ok();
                    self.snapshot_offer_answered(accepted);
                }
            }
            Some(false) => self.persist(),
            None => {}
        }
    }

    /// Like [`Self::commit_chat_session`] using the card's mounted chat
    /// runtime directly, avoiding cloning the [`crate::chat::Session`] (and
    /// its launch environment) when durable state already holds the exact same
    /// session.
    pub(super) fn commit_runtime_chat_session(&mut self, card: CardId) {
        if self.chat_has_reopening_attachment(card) {
            return;
        }
        let changed_session = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => {
                let unchanged = self.card_state(card).is_some_and(|state| {
                    matches!(&state.kind, CardKind::Chat(current) if current == &runtime.session)
                });
                if unchanged {
                    None
                } else {
                    Some(runtime.session.clone())
                }
            }
            _ => return,
        };
        match changed_session {
            Some(session) => self.commit_chat_session(card, session),
            None => {
                self.lifecycle.remove(card);
                self.set_residency(card, Residency::Hot);
            }
        }
    }

    /// Puts `session` in card `card`'s durable state without saving it.
    /// `None` when the card already holds exactly that session; otherwise
    /// whether the card was converted from another kind.
    pub(super) fn install_chat_session(
        &mut self,
        card: CardId,
        session: crate::chat::Session,
    ) -> Option<bool> {
        let unchanged = self.card_state(card).is_some_and(
            |state| matches!(&state.kind, CardKind::Chat(current) if current == &session),
        );
        // A successful attachment completes hydration even when the provider
        // has not enriched the already-saved descriptor yet.
        self.lifecycle.remove(card);
        self.set_residency(card, Residency::Hot);
        if unchanged {
            return None;
        }
        if self.card_state(card).is_some_and(
            |state| matches!(&state.kind, CardKind::Chat(current) if current.id != session.id),
        ) {
            // An accepted identity replacement retires attribution, not journal news.
            self.sidebar_state.forget_card_attention(card);
        }
        let conversion = self
            .card_state(card)
            .is_some_and(|state| !matches!(state.kind, CardKind::Chat(_)));
        if let Some(state) = self.card_state_mut(card) {
            // A tab still carrying the default title names the provider it was
            // opened with; a provider switch on a fresh chat renames it so the
            // tab does not keep naming an agent it no longer talks to.
            if let CardKind::Chat(current) = &state.kind {
                let old = current.launch.provider.chat_title();
                if current.launch.provider != session.launch.provider && state.title == old {
                    state.title = session.launch.provider.chat_title().into();
                }
            }
            state.kind = CardKind::Chat(session);
        }
        self.card_chrome.remove(&card);
        Some(conversion)
    }

    /// Puts a new conversation in chat card `card` in place of the one it
    /// holds: another provider or account for a thread that has not begun, or
    /// a fresh start after a failed resume. Callers pass only a conversation
    /// that has not begun, which is all storage accepts this way.
    ///
    /// Storage refuses a snapshot that re-points a chat card at another
    /// conversation, so the replacement is recorded explicitly, together with
    /// the snapshot that shows it, the way a terminal relaunch records its new
    /// identity. Like any other edit, the new conversation is published to
    /// the card's shared view.
    pub(super) fn replace_chat_conversation(
        &mut self,
        card: CardId,
        session: crate::chat::Session,
    ) {
        let expected = match self.card_state(card).map(|state| &state.kind) {
            Some(CardKind::Chat(current)) if current != &session && !self.is_boxed_draft(card) => {
                current.id
            }
            _ => return self.commit_chat_session(card, session),
        };
        if self.install_chat_session(card, session.clone()).is_none() {
            return;
        }
        let saved = self.shared_window_snapshot();
        let offer = self.snapshot_offer(saved, true);
        if let Some(writer) = &self.session {
            let accepted = writer
                .offer_chat_identity(card, expected, session, offer)
                .is_ok();
            self.snapshot_offer_answered(accepted);
        }
    }

    pub(super) fn finish_chat_terminal_handoff(
        &mut self,
        card: CardId,
        session: TerminalSession,
    ) -> Task<Message> {
        if !self
            .card_state(card)
            .is_some_and(|state| state.existence.is_open())
        {
            return Task::none();
        }
        let residency = Residency::Hydrating {
            epoch: unix_millis().max(1) as u64,
        };
        let exposure = self.exposure(card);
        self.register_presence(card, exposure, residency);
        if let Some(state) = self.card_state_mut(card) {
            state.kind = CardKind::Terminal(session.clone());
        }
        self.terminal_close_state.closed_cards.remove(&card);
        self.terminal_close_state.proven_gone_cards.remove(&card);
        self.cards.insert(card, CardRuntime::Loading);
        self.card_chrome.remove(&card);
        let saved = self.shared_window_snapshot();
        let offer = self.snapshot_offer(saved, true);
        if let Some(writer) = &self.session {
            let accepted = writer.offer_conversion(offer).is_ok();
            self.snapshot_offer_answered(accepted);
        }
        self.terminal_recovery.owe_handoff(&session);
        self.terminal_recovery
            .unsaved_chat_returns
            .insert(session.id, card);
        let commit = self.commit_terminal_handoffs();
        let attach = self.start_terminal(
            card,
            session,
            exposure == Exposure::Visible,
            TerminalStartIntent::Background,
        );
        Task::batch([commit, attach])
    }

    /// The open card of a return to terminal that no flush has saved yet.
    pub(super) fn unsaved_chat_return(&self) -> Option<CardId> {
        self.terminal_recovery
            .unsaved_chat_returns
            .values()
            .copied()
            .find(|&card| {
                self.card_state(card)
                    .is_some_and(|state| state.existence.is_open())
            })
    }

    /// The flush is ordered after conversion snapshots. Never release daemon
    /// replay evidence based only on receiving or attaching its replacement.
    pub(super) fn commit_terminal_handoffs(&mut self) -> Task<Message> {
        if self.terminal_recovery.handoff_commit_inflight
            || self.terminal_recovery.pending_handoffs.is_empty()
            || self.save_health.as_ref().is_some_and(|health| {
                !matches!(
                    health.health,
                    SessionSaveHealth::Healthy | SessionSaveHealth::Recovered { .. }
                ) || health.window_state_refused()
            })
        {
            return Task::none();
        }
        self.materialize_replica_snapshot();
        let Some(writer) = &self.session else {
            return Task::none();
        };
        let Ok(flush) = writer.request_flush() else {
            return Task::none();
        };
        let terminals = self
            .terminal_recovery
            .pending_handoffs
            .iter()
            .map(|(&terminal, host)| (terminal, host.clone()))
            .collect::<Vec<_>>();
        self.terminal_recovery.handoff_commit_inflight = true;
        cosmic::task::future(async move {
            let joined = tokio::task::spawn_blocking(move || {
                flush
                    .recv_timeout(Duration::from_secs(30))
                    .map_err(|error| format!("session flush: {error}"))??;
                let results = crate::chat::client::acknowledge_terminal_handoffs(&terminals);
                Ok(terminals
                    .into_iter()
                    .map(|(terminal, _)| terminal)
                    .zip(results)
                    .collect())
            })
            .await;
            let result = joined
                .unwrap_or_else(|error| Err(format!("handoff acknowledgement worker: {error}")));
            Message::TerminalHandoffsCommitted { result }
        })
    }

    pub(super) fn agent_worktree(&self, card: CardId) -> Option<ActiveWorktreeKey> {
        #[cfg(test)]
        terminal_output_tests::record_owner_resolution();
        let state = self
            .card_state(card)
            .filter(|state| state.existence.is_open())?;
        if !matches!(state.kind, CardKind::Terminal(_) | CardKind::Chat(_)) {
            return None;
        }
        self.worktree_at(self.card_worktree(state)?)
    }

    /// Whether `project` holds the scope the workspace shows: the active
    /// channel's project, or the one with a worktree at or above `active`,
    /// which is either a worktree root or a directory no known root owned.
    pub(super) fn project_owns_active_scope(&self, project: ProjectId, active: &Path) -> bool {
        if let Some(channel) = self.durable.active_channel {
            return self
                .durable
                .channels
                .iter()
                .any(|known| known.id == channel && known.project_id == project);
        }
        self.sidebar_model.project(project).is_some_and(|project| {
            active.starts_with(&project.repository)
                || project
                    .worktrees
                    .iter()
                    .any(|worktree| active.starts_with(&worktree.path))
        })
    }

    /// Whether the person is attending to `card`: the focused pane of the
    /// focused window, chosen rather than only passed over by the pointer,
    /// with nothing covering it. Its updates are read as they come.
    pub(super) fn pane_is_active(&self, card: CardId) -> bool {
        self.window_exit.exit.is_none()
            && self.refresh_ui.focused
            && self.workspace.focused() == Some(card)
            && !self.hover_focused(card)
            && !self.modal_is_open()
            && self.shows_own_transcript(card)
    }

    /// Whether `card` shows its own news: not a chat pane showing one of its
    /// subagents' transcripts, which says nothing about the parent's.
    pub(super) fn shows_own_transcript(&self, card: CardId) -> bool {
        !matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime)) if !runtime.parent_transcript_selected())
    }

    pub(super) fn observe_agent_update_for_card(&mut self, card: CardId) {
        if self.pane_is_active(card)
            || !self
                .card_state(card)
                .is_some_and(|state| state.existence.is_open())
        {
            return;
        }
        if let Some(key) = self.agent_worktree(card) {
            self.sidebar_state
                .observe_agent_update(card, key.project_id, key.worktree_id);
        } else {
            self.sidebar_state.observe_card_update(card);
        }
    }

    pub(super) fn observe_agent_activity_for_card(
        &mut self,
        card: CardId,
        activity: Option<crate::agent::Activity>,
    ) {
        self.observe_agent_status_for_card(card, activity, None);
    }

    /// As [`Self::observe_agent_activity_for_card`], with what the agent
    /// left going while it does nothing itself.
    pub(super) fn observe_agent_status_for_card(
        &mut self,
        card: CardId,
        activity: Option<crate::agent::Activity>,
        background: Option<crate::agent::background::Background>,
    ) {
        let previous = self
            .sidebar_state
            .card_activity(card)
            .map(|activity| activity.state);
        let next = activity.map(|activity| activity.state);
        // One held open by what it left running has not finished, and is news
        // once that ends.
        let went_on = previous.is_some_and(crate::agent::ActivityState::goes_on);
        let has_finished = next.is_some_and(|next| next.at_rest() && !next.goes_on());
        self.sidebar_state.set_card_background(card, background);
        // Only an agent that carries on was answered. One that disconnects,
        // fails, or closes while waiting reports no state at all.
        if previous.is_some_and(crate::agent::ActivityState::waits_on_user)
            && next
                .is_some_and(|next| next == crate::agent::ActivityState::Working || next.at_rest())
        {
            let listed = self.attention_listed_rows();
            let placement = self.attention_placement(card, &listed);
            self.sidebar_state.settle_waiting_agent(card, &placement);
        }
        // One at work again was tried again, which deals with its failure.
        if next == Some(crate::agent::ActivityState::Working)
            && previous != next
            && self.sidebar_state.has_failed(card)
        {
            let listed = self.attention_listed_rows();
            let placement = self.attention_placement(card, &listed);
            self.sidebar_state.settle_failed_agent(card, &placement);
        }
        // A wait that changes what it waits for is still the one wait.
        if (next.is_some_and(crate::agent::ActivityState::waits_on_user)
            && !previous.is_some_and(crate::agent::ActivityState::waits_on_user))
            || (went_on && has_finished)
        {
            self.observe_agent_update_for_card(card);
        }
        if went_on && has_finished {
            self.came_to_rest(card);
        }
        // A turn that ends has often pushed a branch or opened a pull request;
        // one that stops to ask for permission has not finished anything.
        let finished = went_on && !next.is_some_and(crate::agent::ActivityState::is_unfinished);
        // Every terminal wake lands here, so a plain shell resolves nothing.
        let worktree = (finished || activity.is_some())
            .then(|| self.agent_worktree(card))
            .flatten();
        // The project the agent works in, whose pull requests its turn may
        // have changed, which for a pane moved to another project's channel
        // is not the channel's.
        if finished
            && let Some(project) = worktree
                .as_ref()
                .map(|key| key.project_id)
                .or_else(|| {
                    self.card_state(card)
                        .and_then(worktree_ui::card_directory)
                        .and_then(|directory| self.worktree_paths.project_of(directory))
                })
                .or_else(|| {
                    channels_holding(&self.durable.channels, card)
                        .next()
                        .map(|channel| channel.project_id)
                })
        {
            self.refresh_ui.mark_stale(project);
        }
        if let Some((key, activity)) = worktree.zip(activity) {
            self.sidebar_state
                .set_agent_activity(card, key.project_id, key.worktree_id, activity);
        } else if let Some(activity) = activity {
            self.sidebar_state.set_card_activity(card, activity);
        } else {
            self.sidebar_state.clear_agent_activity(card);
        }
    }

    pub(super) fn focus_attention_card(&mut self, id: CardId) -> Task<Message> {
        if self.window_exit.exit.is_some()
            || self.workspace_inputs_blocked()
            || self.focused_repository_is_saving()
            || self.window_exit.update_prepared
        {
            return Task::none();
        }
        let Some(card) = self
            .card_state(id)
            .filter(|card| card.existence.is_open() && !self.closes_out_of_sight(id))
            .cloned()
        else {
            return Task::none();
        };
        let channel = channels_holding(&self.durable.channels, id)
            .next()
            .map(|channel| channel.id);
        // In the workspace, a pane in a slot is only focused; another takes
        // the marked slot, and its place becomes where the window returns.
        let in_slot = self.is_workspace_slot(id);
        if self.slots_shown() && !in_slot {
            self.arrive_in_slots(slots::Arrival::Card(id));
        }
        // Going to a pane that is already open changes only where this
        // window is.
        let scope = if in_slot {
            Task::none()
        } else if let Some(channel) = channel {
            self.navigate_to_channel(channel)
        } else {
            let directory = self.unchanneled_card_worktree(&card).map(Path::to_path_buf);
            directory.map_or_else(Task::none, |directory| {
                self.navigate_to_worktree(directory, false)
            })
        };
        let arrived = self.settle_slots_arrival();
        let focus = Task::batch([arrived, self.focus_workspace_card(id)]);
        // Attention belongs to the native parent. Reveal its transcript before
        // acknowledging it, but only after navigation has actually succeeded.
        let (transcript, read, written) = if self.workspace.focused() == Some(id) {
            self.input_focus.hover_focus = None;
            let parent = match self.cards.get(&id) {
                Some(CardRuntime::Chat(runtime)) => Some(runtime.target),
                _ => None,
            };
            let transcript = parent.map_or_else(Task::none, |target| {
                self.handle_chat_ui(chat_ui::Action::SelectSubagent(target, None))
            });
            // What was written for it in a pane since closed comes with it, by
            // whichever way the person goes back.
            let written = self.return_kept_text(id);
            (transcript, self.mark_cards_read(vec![id]), written)
        } else {
            (Task::none(), Task::none(), Task::none())
        };
        Task::batch([scope, focus, transcript, read, written])
    }

    /// The user has read `card`'s update.
    pub(super) fn read_card_update(&mut self, card: CardId) {
        self.read_card_updates(&[card]);
    }

    /// The user has read these cards' updates. The rows the Attention list
    /// draws are gathered once, before any read changes them, and only when
    /// there is an update to read.
    pub(super) fn read_card_updates(&mut self, cards: &[CardId]) {
        let mut listed = None;
        for &card in cards {
            if !self.sidebar_state.has_card_update(card) {
                continue;
            }
            let listed = listed.get_or_insert_with(|| self.attention_listed_rows());
            let placement = self.attention_placement(card, listed);
            self.sidebar_state
                .acknowledge_agent_update(card, &placement);
        }
    }

    /// The rows the Attention list draws now. Only that list keeps rows, so
    /// nothing is gathered under another filter.
    pub(super) fn attention_listed_rows(&self) -> Vec<sidebar::SelectionRow> {
        if self.sidebar_state.filter() == sidebar::SidebarFilter::Attention {
            self.visible_sidebar_rows()
        } else {
            Vec::new()
        }
    }

    /// Where `card`'s attention shows among `listed`, so dealing with it
    /// keeps those rows in place.
    pub(super) fn attention_placement<'a>(
        &self,
        card: CardId,
        listed: &'a [sidebar::SelectionRow],
    ) -> sidebar::AttentionPlacement<'a> {
        if listed.is_empty() {
            return sidebar::AttentionPlacement::default();
        }
        sidebar::AttentionPlacement {
            channels: channels_holding(&self.durable.channels, card)
                .map(|channel| channel.id)
                .collect(),
            listed,
        }
    }

    pub(super) fn mark_cards_read(&mut self, cards: Vec<CardId>) -> Task<Message> {
        self.read_card_updates(&cards);
        let tasks: Vec<_> = cards
            .into_iter()
            .map(|card| {
                self.acknowledge_card_notices(card);
                self.acknowledge_terminal_output(card);
                self.acknowledge_chat_updates(card)
            })
            .collect();
        self.refresh_sidebar_channels();
        Task::batch(tasks)
    }

    pub(super) fn acknowledge_active_pane(&mut self) -> Task<Message> {
        self.acknowledge_active_pane_with_notices(true)
    }

    pub(super) fn acknowledge_active_pane_with_notices(
        &mut self,
        acknowledge_notices: bool,
    ) -> Task<Message> {
        let Some(card) = self
            .workspace
            .focused()
            .filter(|&card| self.pane_is_active(card))
        else {
            return Task::none();
        };
        if !self.sidebar_state.has_card_update(card) {
            return Task::none();
        }
        self.read_card_update(card);
        self.acknowledge_terminal_output(card);
        if acknowledge_notices {
            self.acknowledge_card_notices(card);
        }
        self.acknowledge_chat_updates(card)
    }

    /// Tells `card`'s terminal that its new output has been seen. Failing
    /// that only means the pane may show as unread again.
    fn acknowledge_terminal_output(&mut self, card: CardId) {
        let Some(CardRuntime::Terminal(handle)) = self.cards.get(&card) else {
            return;
        };
        let key = NoticeKey::Terminal(card, TerminalTopic::Unread);
        match handle.acknowledge_updates() {
            Ok(()) => self.resolve_notice(key),
            Err(error) => {
                self.status = Some(
                    TransientNotice::warning(Raised::Background, format!(
                        "Couldn't mark {}'s new output as read, so it may show as unread again.",
                        self.terminal_notice_pane(card)
                    ))
                    .with_cause(error)
                    .with_key(key),
                );
            }
        }
    }
}
