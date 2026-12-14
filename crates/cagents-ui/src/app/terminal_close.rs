use super::close_queue::{Effect, QueuedCardClose, Transition};
use super::daemon_recovery::KeptPane;
use super::device_keys::PaneEndpoint;
use super::terminal_release::Shown;
use super::*;
use crate::{
    control::ControlClient, terminal::ipc::TerminalCloseResult, upgrade::UnreadableProcess,
};

#[derive(Debug, Clone)]
pub(super) struct CloseIntent {
    pub card: CardId,
    pub terminal: TerminalId,
    pub proof: HostSessionProof,
    completed_source: Option<TerminalSession>,
    /// The pane as Close found it. Only this exact state may be retired on a
    /// proof that its terminal is gone.
    saved_source: Option<TerminalSession>,
    /// The connection to this terminal was lost, so no close may be sent to
    /// it: Close may only ask whether the terminal is proven gone.
    probe_only: bool,
    pub generation: u64,
    pub restore_card: Option<CardId>,
    pub pending: bool,
    pub active: bool,
    pub detail: Option<String>,
    /// Processes Close couldn't read, which kept the pane: the person may
    /// close it anyway and leave them running.
    unreadable: Vec<UnreadableProcess>,
    /// Processes the person chose to leave running. Close passes over these
    /// and signals nothing.
    leave: Vec<UnreadableProcess>,
    /// The close under way may stop what the terminal runs.
    allow_active: bool,
    /// The daemon couldn't be reached to say whether the terminal still runs,
    /// so Close asks before closing a pane that may.
    unconfirmed: bool,
    /// Closing can only prove the terminal gone, never stop it, as for a
    /// shared terminal whose worker this window never saw: what runs it may
    /// be another window's.
    leaves_running: bool,
    restore_keyboard_nav: bool,
}

impl CloseIntent {
    /// Whether the dialog is on screen: asking about active processes,
    /// reporting why the pane was kept, or closing beside processes left
    /// running at the person's word.
    fn shows_dialog(&self) -> bool {
        self.active || self.detail.is_some() || !self.leave.is_empty()
    }

    /// What the dialog's title says it asks or reports.
    fn title(&self) -> String {
        if self.offers_leaving() {
            leave_running_title(&self.unreadable)
        } else if self.detail.is_some() {
            "Pane kept".into()
        } else if self.unconfirmed {
            "Close a terminal that may be running?".into()
        } else if self.active || self.leave.is_empty() {
            // Close anyway can meet a terminal the daemon hosts after all,
            // which asks about its active processes as any Close does.
            "Close active processes?".into()
        } else {
            "Closing pane".into()
        }
    }

    /// What the dialog's body says beneath its title.
    fn body(&self) -> &str {
        self.detail.as_deref().unwrap_or(if self.pending {
            "Checking terminal identity and closing…"
        } else if self.unconfirmed && self.leaves_running {
            UNCONFIRMED_SHARED_CLOSE
        } else if self.unconfirmed && !self.leave.is_empty() {
            UNCONFIRMED_LEAVING_CLOSE
        } else if self.unconfirmed {
            UNCONFIRMED_CLOSE
        } else {
            "This terminal or its paired conversation still owns running processes. Closing stops them."
        })
    }

    /// The question about a terminal the daemon couldn't be reached about
    /// doesn't offer to stop asking: it follows the one about active
    /// processes, which does. Once that is turned off, neither is asked.
    fn offers_dont_ask_again(&self) -> bool {
        self.active && self.detail.is_none() && !self.unconfirmed
    }

    /// The report can offer to close beside what it names.
    fn offers_leaving(&self) -> bool {
        self.detail.is_some() && !self.unreadable.is_empty()
    }

    /// What the dialog asks: whether to close beside processes left running
    /// (and, once the person said yes, that close under way), a report of why
    /// the pane was kept, or whether to stop the processes.
    fn question(&self) -> dialog_ui::Question {
        if self.offers_leaving() {
            dialog_ui::Question::LeaveTerminalProcessesRunning
        } else if self.detail.is_some() {
            dialog_ui::Question::TerminalPaneKept
        } else if !self.active && !self.leave.is_empty() {
            dialog_ui::Question::LeaveTerminalProcessesRunning
        } else {
            dialog_ui::Question::CloseActiveTerminal
        }
    }
}

/// A hidden pane's close answer, delivered once no other dialog is open.
#[derive(Debug)]
pub(super) struct HeldCloseAnswer {
    card: CardId,
    terminal: TerminalId,
    proof: HostSessionProof,
    generation: u64,
    outcome: CloseOutcome,
}

#[derive(Debug, Clone)]
pub enum CloseOutcome {
    Closed,
    ClosedWithBasis(super::shared_views::TerminalRemovalReceipt),
    Active,
    Stale,
    /// The owner correlated a refusal before any cleanup could take effect.
    SourceChanged,
    /// The owning daemon answered and the terminal is proven gone. Nothing was
    /// stopped: there is nothing left to stop.
    NotHosted,
    NotHostedWithBasis(super::shared_views::TerminalRemovalReceipt),
    /// Not proven gone, for the reason given. Nothing was sent to the terminal.
    Kept(KeptPane),
    Unreachable(String),
}

#[derive(Debug, Clone)]
pub enum CompletedCloseOutcome {
    Closed,
    ClosedWithBasis(super::shared_views::TerminalRemovalReceipt),
    NotHostedWithBasis(super::shared_views::TerminalRemovalReceipt),
    Active(HostSessionProof),
    Kept {
        proof: HostSessionProof,
        kept: KeptPane,
    },
    SourceChanged,
}

#[cfg(test)]
impl CloseIntent {
    pub(super) fn is_probe_only(&self) -> bool {
        self.probe_only
    }
}

fn target_matches(intent: &CloseIntent, state: Option<&CardState>) -> bool {
    intent.completed_source.is_none()
        && matches!(state, Some(CardState { kind: CardKind::Terminal(session), .. })
        if session.id == intent.terminal && session.continuity.live_proof().as_ref() == Some(&intent.proof))
}

fn terminal_session(state: Option<&CardState>) -> Option<&TerminalSession> {
    match state {
        Some(CardState {
            kind: CardKind::Terminal(session),
            ..
        }) => Some(session),
        _ => None,
    }
}

fn exited_target_matches(intent: &CloseIntent, state: Option<&CardState>) -> bool {
    matches!(state, Some(CardState { kind: CardKind::Terminal(session), .. })
        if session.id == intent.terminal
            && intent.completed_source.as_ref().is_none_or(|source| source == session)
            && matches!(session.continuity,
            TerminalContinuity::Exited { .. } | TerminalContinuity::RelaunchAvailable { last_exit: Some(_), .. }))
}

impl Cagents {
    /// Runs after every update, because not every way a close ends reports back:
    /// a retained chat's close can fail, or a pane can be refused at commit, with
    /// nothing left to tell the queue. Without this the workspace's only removal
    /// stays taken and the panes behind it stay disabled on "Checking…" until
    /// the next launch. Records whether that work can change the projection
    /// owed by the update that just called it.
    pub(super) fn settle_close_queue(&mut self) -> (Task<Message>, bool) {
        let mut advanced = false;
        if let Some(card) = self
            .workspace
            .pending_close()
            .map(|pending| pending.unmounting)
            && self.queued_card_closes.commit_delivered_for(card)
            && !self.removal_owner_running(card)
        {
            self.abandon_removal(card);
            advanced = true;
        }
        // A pane hidden for a close that ended some other way, or was
        // dropped, comes back.
        let stranded: Vec<_> = self
            .hidden_closes
            .iter()
            .copied()
            .filter(|card| {
                !self.removal_owner_running(*card) && !self.closed_terminal_cards.contains(card)
            })
            .collect();
        advanced |= !stranded.is_empty();
        for card in stranded {
            self.bring_back_closing_pane(card);
        }
        // An answer held behind another dialog is heard once that closes.
        let held = if self.modal_beside_terminal_close_is_open() {
            None
        } else {
            self.held_close_answer.take()
        };
        advanced |= held.is_some();
        let held = held.map_or_else(Task::none, |answer| {
            self.terminal_close_finished(
                answer.card,
                answer.terminal,
                answer.proof,
                answer.generation,
                answer.outcome,
            )
        });
        // A hidden pane whose terminal closed while another removal held the
        // strip is removed once the strip is free.
        let waiting = self
            .workspace
            .pending_close()
            .is_none()
            .then(|| {
                self.hidden_closes
                    .iter()
                    .copied()
                    .find(|card| self.closed_terminal_cards.contains(card))
            })
            .flatten();
        advanced |= waiting.is_some();
        let removal = waiting.map_or_else(Task::none, |card| self.request_card_removal(card));
        let (returns, removed_returns) = self.take_away_returns_after_removal();
        advanced |= removed_returns || !self.kept_panes.is_empty();
        let kept = Task::batch([held, self.return_kept_panes(), removal, returns]);
        let queued = self.queued_card_closes.len();
        if queued == 0 {
            (kept, advanced)
        } else {
            let next = self.next_queued_card_close();
            (
                Task::batch([kept, next]),
                advanced || queued != self.queued_card_closes.len(),
            )
        }
    }

    /// Gives up removing `card`, which stays open, comes back to its place,
    /// and can be closed again.
    pub(super) fn abandon_removal(&mut self, card: CardId) {
        self.drop_staged_terminal_release(card);
        self.shared_views.removals.remove(&card);
        self.shared_views.detached_closes.remove(&card);
        if self
            .workspace
            .pending_close()
            .is_some_and(|pending| pending.unmounting == card)
        {
            let _ = self.workspace.cancel_close(card);
        }
        self.bring_back_closing_pane(card);
        self.queued_card_closes
            .update(Transition::RemovalAbandoned(card));
        self.closed_terminal_cards.remove(&card);
        self.proven_gone_cards.remove(&card);
        // Asked for again while it was closing, the pane is still here: once
        // given up, the request is answered, and must not bring the pane
        // straight back after the next close that does go through.
        if self
            .card_state(card)
            .is_some_and(|state| self.reopen_utility.as_ref() == Some(&state.kind))
        {
            self.reopen_utility = None;
        }
    }

    /// Brings the rest of the window up to date with panes that came back:
    /// what they show, the saved focus, and the keyboard.
    pub(super) fn return_kept_panes(&mut self) -> Task<Message> {
        if self.kept_panes.is_empty() {
            return Task::none();
        }
        // A dialog that came back with the pane keeps the keyboard; the pane
        // takes it back when the dialog closes.
        if self.modal_is_open() {
            self.workspace.take_widget_focus_request();
        }
        let kept = std::mem::take(&mut self.kept_panes);
        let tasks: Vec<_> = kept
            .into_iter()
            .map(|update| self.apply_viewport(update, false, DurableChange::None))
            .collect();
        Task::batch(tasks)
    }

    /// Takes a terminal pane out of the strip while the daemon closes its
    /// terminal, so the pane goes as soon as the reader closes it. Only a
    /// close that cannot come back to ask whether to stop what still runs
    /// hides its pane; one that may ask stays in sight until the daemon
    /// answers (#2068). Nothing is removed or reserved: the pane, its terminal
    /// and everything saved about them stay until the daemon has closed the
    /// terminal, and come back if it doesn't. Other panes close meanwhile as
    /// they always do.
    fn hide_closing_pane(&mut self, card: CardId) -> Task<Message> {
        if self.hidden_closes.contains(&card) {
            return Task::none();
        }
        let Ok(update) = self.workspace.hide_card(card) else {
            return Task::none();
        };
        self.hidden_closes.insert(card);
        let viewport = self.apply_viewport(update, false, DurableChange::None);
        match self.workspace.focused() {
            // The keyboard went to the pane beside it, or is owed to a chat
            // still starting there until its input is drawn.
            Some(next) if next != card => {
                self.keyboard_owed = self.owes_chat_input(next).then_some(next);
                viewport
            }
            // With no pane left in sight, the toolbar has it.
            _ => Task::batch([
                viewport,
                iced::widget::operation::focus(widget::Id::new(TOOLBAR_FOCUS_ID))
                    .map(cosmic::Action::App),
            ]),
        }
    }

    /// Whether `card` is out of sight while its close is decided: a terminal
    /// whose close the daemon is asked for, or a closed chat a shared view
    /// put back while its conversation stops. As far as the reader knows it
    /// is gone, so nothing may focus it or list it.
    pub(super) fn closes_out_of_sight(&self, card: CardId) -> bool {
        self.hidden_closes.contains(&card) || self.returned_close_is_hidden(card)
    }

    /// Re-hides the panes still closing after the strip was rebuilt, as a
    /// worktree or project switch does.
    pub(super) fn rehide_closing_panes(&mut self) {
        let returned = self.returned_closes();
        for card in self.hidden_closes.iter().chain(&returned) {
            // A pane in another strip is hidden again when its strip is built.
            let _ = self.workspace.hide_card(*card);
        }
    }

    /// Returns a pane hidden for a close that didn't complete. The strip
    /// changes now; the rest of the window catches up at the end of the
    /// update.
    fn bring_back_closing_pane(&mut self, card: CardId) {
        if !self.hidden_closes.remove(&card) {
            return;
        }
        if let Some(update) = self.workspace.show_card(card) {
            self.kept_panes.push(update);
        }
    }

    /// Whether something is still working towards removing `card` once its
    /// reservation has reached the commit.
    fn removal_owner_running(&self, card: CardId) -> bool {
        self.terminal_close
            .as_ref()
            .is_some_and(|intent| intent.card == card)
            || self.completed_release == Some(card)
            || self.chat_close_owned(card)
    }

    /// Every pane whose close the others have to wait for, each held until that
    /// pane settles. Whether a pane is owned, and whether the queue has to wait,
    /// are both read from this list, so they can't disagree.
    ///
    /// A chat's own close isn't here. It takes as long as its daemon takes to
    /// answer and needs nothing from another pane until its removal at the end,
    /// which `remove_chat_card` queues if another pane is holding it then.
    fn closes_under_way(&self) -> impl Iterator<Item = CardId> + '_ {
        let reserved = self
            .workspace
            .pending_close()
            .map(|pending| pending.unmounting);
        let asking = self.terminal_close.as_ref().map(|intent| intent.card);
        let dirty = self
            .dirty_repository_close
            .iter()
            .flat_map(|close| std::iter::once(close.card).chain(close.remaining.iter().copied()));
        reserved
            .into_iter()
            .chain(asking)
            .chain(self.completed_release)
            .chain(dirty)
            .chain(self.chrome_ui.closing_group.iter().copied())
    }

    /// Whether a close of a pane other than `card` has to finish first. The
    /// workspace removes one pane at a time, so a second started beside it would
    /// be refused at the end of its own close.
    ///
    /// A pane hidden while the daemon closes its terminal holds no removal,
    /// so only another terminal, whose close needs the same daemon request,
    /// waits for it; a chat or any other pane closes beside it.
    pub(super) fn another_close_under_way(&self, card: CardId) -> bool {
        self.close_blocking(card).is_some()
    }

    /// The pane whose close `card`'s has to wait for; see
    /// [`Self::another_close_under_way`].
    fn close_blocking(&self, card: CardId) -> Option<CardId> {
        let terminal = matches!(
            self.card_state(card).map(|state| &state.kind),
            Some(CardKind::Terminal(_))
        );
        // Once it holds the strip's removal, it is waited for like any other.
        let reserved = self
            .workspace
            .pending_close()
            .map(|pending| pending.unmounting);
        self.closes_under_way().find(|running| {
            *running != card
                && (terminal || reserved == Some(*running) || !self.hidden_closes.contains(running))
        })
    }

    /// Whether `blocker` holds the strip's removal with nothing left working
    /// towards it: no dialog, daemon request, editor question or group, only a
    /// reservation whose commit never came. Its pane is still on screen and
    /// can be closed again, so giving the reservation up loses nothing.
    fn removal_stranded(&self, blocker: CardId) -> bool {
        self.workspace
            .pending_close()
            .is_some_and(|pending| pending.unmounting == blocker)
            && !self.removal_owner_running(blocker)
            && !self.hidden_closes.contains(&blocker)
            && !self.chrome_ui.closing_group.contains(&blocker)
            && !self
                .dirty_repository_close
                .as_ref()
                .is_some_and(|close| close.card == blocker || close.remaining.contains(&blocker))
    }

    /// Queues `card`'s close behind `blocker`'s and tells the reader what it
    /// waits for, so a Close that can't start yet is never silent.
    fn queue_card_close_behind(&mut self, card: CardId, blocker: CardId, unasked: bool) {
        self.queue_card_close(card, unasked);
        let name = self.pane_name(blocker);
        let me = self.pane_name(card);
        let message = if self
            .dirty_repository_close
            .as_ref()
            .is_some_and(|close| close.card == blocker || close.remaining.contains(&blocker))
        {
            format!("{me} closes once you decide what to do with the unsaved changes in {name}.")
        } else if self.chrome_ui.closing_group.contains(&blocker) {
            format!("{me} closes once the panes already closing have gone.")
        } else if self
            .terminal_close
            .as_ref()
            .is_some_and(|intent| intent.card == blocker && !intent.pending)
        {
            format!("{me} closes once you answer the question about {name}.")
        } else if self
            .terminal_close
            .as_ref()
            .is_some_and(|intent| intent.card == blocker)
            || self.completed_release == Some(blocker)
        {
            format!(
                "{me} closes once {name} has finished closing. Cagents is waiting for its terminal to stop."
            )
        } else if self.removal_stranded(blocker) && self.close_waiting_its_turn(card) {
            format!(
                "{name} didn't finish closing, so {me} is waiting for it. Close {me} again to close it now; {name} stays open."
            )
        } else {
            format!("{me} closes once {name} has finished closing.")
        };
        self.status =
            Some(TransientNotice::warning(message).with_key(NoticeKey::CloseWaiting(card)));
    }

    /// A pane's title in quotes for a notice, which is read away from the
    /// pane, or "another pane" when it has none.
    pub(super) fn pane_name(&self, card: CardId) -> String {
        self.card_state(card)
            .map(|state| self.card_display_title(state).to_owned())
            .filter(|name| !name.is_empty())
            .map_or_else(|| "another pane".to_owned(), |name| format!("“{name}”"))
    }

    /// Whether `card`'s close only waits its turn behind another pane's, with
    /// nothing of its own started. Its Close stays available: pressed again,
    /// it says what it waits for, or stops waiting on a stranded removal. A
    /// chat's close has its own question and queue, so it is left out.
    pub(super) fn close_waiting_its_turn(&self, card: CardId) -> bool {
        self.queued_card_closes.contains(card)
            && !self.closes_under_way().any(|running| running == card)
            && !self.chat_close_owned(card)
            && !self.chat_has_parked_runtime(card)
            && !self
                .card_state(card)
                .is_some_and(|state| matches!(state.kind, CardKind::Chat(_)))
    }

    /// Whether the next queued pane has to wait: for a close under way, or for
    /// whatever would drop the message that starts it. The update tail tries
    /// again once none of them hold.
    fn close_queue_held(&self) -> bool {
        self.closes_under_way().next().is_some()
            || self.update_prepared
            || self.modal_is_open()
            || self.chrome_ui.is_open()
    }

    pub(super) fn queue_card_close(&mut self, card: CardId, unasked: bool) {
        let preserve_source = self.shared_views.removals.contains_key(&card);
        self.queued_card_closes
            .update(Transition::Enqueue(QueuedCardClose {
                card,
                unasked,
                preserve_source,
            }));
    }

    pub(super) fn next_queued_card_close(&mut self) -> Task<Message> {
        // Starting a pane runs a whole update, which comes back here. This loop
        // already moves on from whatever that update settles.
        if self.queued_card_closes.update(Transition::BeginDrain) != Effect::DrainQueue {
            return Task::none();
        }
        let mut tasks = Vec::new();
        let mut kept = 0;
        while !self.close_queue_held() {
            let Effect::ClosePane(QueuedCardClose {
                card,
                unasked,
                preserve_source,
            }) = self.queued_card_closes.update(Transition::TakeNext)
            else {
                break;
            };
            // It is starting, or gone: either way it waits no longer.
            self.resolve_notice(NoticeKey::CloseWaiting(card));
            let open = |app: &Self| {
                app.card_state(card)
                    .is_some_and(|state| state.existence.is_open())
            };
            if !open(self) {
                continue;
            }
            // Each nested update logs and clears the status, so one set before
            // the queue moved is held back for the caller to report.
            let earlier_notice = self.status.take();
            // Acquire the next close's ownership before returning a task.
            // A delayed CardId-only message would leave Retry free to
            // replace its terminal between dequeue and dispatch.
            tasks.push(if preserve_source {
                if unasked {
                    self.continue_card_close(card, true)
                } else if self
                    .card_state(card)
                    .is_some_and(|state| matches!(state.kind, CardKind::Chat(_)))
                    || self.chat_has_parked_runtime(card)
                {
                    self.continue_chat_close(card)
                } else {
                    self.continue_card_close(card, unasked)
                }
            } else {
                self.update(if unasked {
                    Message::CloseCardUnasked(card)
                } else {
                    Message::CloseCard(card)
                })
            });
            if self.status.is_none() {
                self.status = earlier_notice;
            }
            // Started, it holds the queue until it settles. Otherwise it was
            // turned away, and nothing else would tell the reader.
            if !self.close_queue_held() && open(self) && !self.pane_close_owned(card) {
                kept += 1;
            }
        }
        self.queued_card_closes.update(Transition::EndDrain);
        // Each turned-away pane's own reason, if it has one, is already a notice.
        if kept > 0 {
            let notice = TransientNotice::warning(if kept == 1 {
                "A pane was kept. Close it again."
            } else {
                "Some panes were kept. Close them again."
            });
            if let Some(earlier) = self.status.replace(notice) {
                self.report_notice(earlier);
            }
        }
        Task::batch(tasks)
    }

    /// Close was taken for this pane and hasn't settled, with no dialog to say
    /// so. An answering daemon takes moments, or about five seconds behind a
    /// recovery. One that doesn't answer holds this until its 40 second timeout.
    pub(super) fn terminal_close_in_progress(&self, card: CardId) -> bool {
        self.terminal_close.as_ref().is_some_and(|intent| {
            intent.card == card && intent.pending && !intent.active && intent.detail.is_none()
        }) || self.completed_release == Some(card)
            || self.queued_card_closes.contains(card)
    }

    /// Whether a pane's Close control takes a press. One waiting its turn
    /// behind another pane's close still does: pressed again, it says what it
    /// waits for, or stops waiting on a removal nothing will finish, as its
    /// notice promises. Every Close control the pane shows uses this, so the
    /// tab's and the pane's own never disagree.
    pub(super) fn close_control_enabled(&self, card: CardId) -> bool {
        !self.terminal_close_in_progress(card) || self.close_waiting_its_turn(card)
    }

    pub(super) fn terminal_close_dialog_visible(&self) -> bool {
        self.terminal_close
            .as_ref()
            .is_some_and(CloseIntent::shows_dialog)
    }

    /// Gives a visible close dialog the keyboard traversal to restore when it
    /// closes, in place of the one it recorded while a popup had suppressed
    /// it. Returns whether a dialog took it.
    pub(super) fn adopt_terminal_close_keyboard_nav(&mut self, restore: bool) -> bool {
        match self.terminal_close.as_mut() {
            Some(intent) if intent.shows_dialog() => {
                intent.restore_keyboard_nav = restore;
                true
            }
            _ => false,
        }
    }

    /// An accepted removal owns its pane until cancellation or commit, even
    /// while its asynchronous cleanup has no visible dialog.
    pub(super) fn pane_close_owned(&self, card: CardId) -> bool {
        self.closes_under_way().any(|running| running == card)
            || self.chat_close_owned(card)
            || self.queued_card_closes.contains(card)
            || self.chat_close_asked(card)
    }

    /// The title of the terminal close dialog on screen, if one is.
    #[cfg(test)]
    pub(super) fn terminal_close_dialog_title(&self) -> Option<String> {
        self.terminal_close
            .as_ref()
            .filter(|_| self.terminal_close_dialog_visible())
            .map(CloseIntent::title)
    }

    /// The daemon has been asked to close this pane's terminal and hasn't said
    /// how that went.
    pub(super) fn terminal_close_pending(&self, card: CardId) -> bool {
        self.terminal_close
            .as_ref()
            .is_some_and(|intent| intent.card == card && intent.pending)
            || self.completed_release == Some(card)
    }

    /// Closes a fenced pane, whatever its kind, or a kept copy of a draft,
    /// like any other pane - it leaves the shared view and can be reopened
    /// from recently closed - but asks nothing of its agent. Its saved
    /// session is unconfirmed or held only as saved draft data.
    pub(super) fn close_fenced_card(&mut self, card: CardId) -> Option<Task<Message>> {
        if !self.shared_views.quarantined.contains(&card) && !self.is_retained_chat_copy(card) {
            return None;
        }
        Some(self.request_card_removal(card))
    }

    pub(super) fn begin_card_close(&mut self, card: CardId) -> Task<Message> {
        self.reset_shared_removal_for_new_close(card);
        self.close_card_as(card, !self.asks(QUESTION), false)
    }

    pub(super) fn reset_shared_removal_for_new_close(&mut self, card: CardId) {
        if !self.pane_close_owned(card) {
            self.shared_views.removals.remove(&card);
            self.shared_views.detached_closes.remove(&card);
        }
    }

    pub(super) fn continue_card_close(&mut self, card: CardId, unasked: bool) -> Task<Message> {
        self.close_card_as(card, unasked || !self.asks(QUESTION), unasked)
    }

    /// Closes `card` without asking whether to stop what its terminal is
    /// running, for a close the reader already asked for in so many words -
    /// cancelling a sign-in, say. The daemon's identity checks still apply.
    pub(super) fn close_card_unasked(&mut self, card: CardId) -> Task<Message> {
        self.reset_shared_removal_for_new_close(card);
        self.close_card_as(card, true, true)
    }

    /// Closes `card` from outside the strip on screen, which has no widget
    /// for it to hand focus from. It only retires the card: whatever the
    /// card ran must already have ended or been closed through the daemon,
    /// as a worktree's deletion retires the cards it held.
    pub(super) fn retire_offstrip_card(&mut self, card: CardId) -> Task<Message> {
        if self.workspace.order().any(|id| id == card)
            || self
                .card_state(card)
                .is_none_or(|state| !state.existence.is_open())
        {
            return Task::none();
        }
        if !self.prepare_shared_removal(card) {
            return Task::none();
        }
        // Read before anything persists the scope, which prunes the closed
        // card from its channel's membership.
        let emptied = self.close_emptied_channels(&[card]);
        self.retire_lsp_card(card);
        self.sidebar_state.forget_card_attention(card);
        let kept = self.keep_unsent_on_close(card);
        self.chat_discard(card);
        self.cards.remove(&card);
        self.lifecycle.remove(card);
        Arc::make_mut(&mut self.durable).card_scopes.remove(&card);
        let operation_id = self.record_detached_close(card);
        if let Some(state) = self.card_state_mut(card) {
            state.existence = Existence::Closed {
                tombstone: crate::model::Tombstone {
                    operation_id,
                    closed_at_unix_ms: unix_millis(),
                    reason: Some("closed by user".into()),
                },
            };
        }
        self.persist();
        if kept {
            self.report_kept_chat_work();
        }
        Task::batch([emptied, self.sync_chrome()])
    }

    fn close_card_as(&mut self, card: CardId, allow_active: bool, unasked: bool) -> Task<Message> {
        // Any pane waits behind a chat's question, so no second dialog opens
        // underneath it and takes its keys.
        if self.chat_close_asked(card) {
            return Task::none();
        }
        if self.chat_close_dialog_visible() {
            self.queue_card_close(card, unasked);
            let me = self.pane_name(card);
            self.status = Some(
                TransientNotice::warning(format!(
                    "{me} closes once you answer the question about the chat that is closing."
                ))
                .with_key(NoticeKey::CloseWaiting(card)),
            );
            return Task::none();
        }
        if let Some(closed) = self.close_fenced_card(card) {
            return closed;
        }
        if self.pane_transfer_pending(card) {
            self.status = Some(TransientNotice::warning(
                "This pane is moving to a channel. Wait for the move to finish before closing it.",
            ));
            return Task::none();
        }
        if let Some(reason) = self.review_checkout_blocker(card) {
            self.status = Some(TransientNotice::warning(reason));
            return Task::none();
        }
        // Wait for the close under way, rather than have it refuse this pane at
        // the end of its own close.
        if let Some(blocker) = self.close_blocking(card) {
            // Asked again while it waits on a reservation nothing will
            // commit, the reader is told they may stop waiting: the stranded
            // pane stays open and this close goes ahead.
            let asked_again = self.queued_card_closes.contains(card);
            if asked_again && self.removal_stranded(blocker) {
                tracing::warn!(%blocker, "gave up a pane removal that was never committed");
                self.abandon_removal(blocker);
            }
            if let Some(blocker) = self.close_blocking(card) {
                self.queue_card_close_behind(card, blocker, unasked);
                return Task::none();
            }
        }
        // Starting now, it no longer waits its turn: the queue must not start
        // it a second time.
        self.queued_card_closes.update(Transition::Withdraw(card));
        self.resolve_notice(NoticeKey::CloseWaiting(card));
        // This pane's own close is already running or asking, or the daemon has
        // answered and only its removal is left.
        if self
            .terminal_close
            .as_ref()
            .is_some_and(|intent| intent.card == card)
            || self.completed_release == Some(card)
            || self.closed_terminal_cards.contains(&card)
        {
            return Task::none();
        }
        if !self.prepare_shared_removal(card)
            && !self.close_despite_refused_capture(card, allow_active)
        {
            return Task::none();
        }
        // Closing here only asks nothing of the daemon: what the pane ran
        // stays for the windows that still show it, or is released once its
        // views have said none does.
        if self.closes_here_only(card) {
            self.closed_terminal_cards.insert(card);
            return self.request_card_removal(card);
        }
        if let Some(session) = self.ended_terminal(card).cloned() {
            let authority = self.terminal_cleanup_authority(card);
            let endpoint = self.card_endpoint(card);
            self.completed_release = Some(card);
            let out_of_sight = if allow_active {
                self.hide_closing_pane(card)
            } else {
                Task::none()
            };
            let release = cosmic::task::future(async move {
                let source = session.clone();
                let result = tokio::task::spawn_blocking(move || {
                    release_ended_terminal(endpoint, source, &authority, allow_active, &[])
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
                Message::CompletedTerminalClosed {
                    card,
                    session: Box::new(session),
                    allow_active,
                    result: result.map(Box::new),
                }
            });
            return Task::batch([out_of_sight, release]);
        }
        if self.pending_terminal_spawn(card) {
            self.status = Some(TransientNotice::warning(
                "This terminal is still starting, so the pane was kept. Close it again once it has started.",
            ));
            return Task::none();
        }
        if let Some(CardState {
            kind: CardKind::Terminal(session),
            ..
        }) = self.card_state(card)
            && let Some(proof) = session
                .continuity
                .live_proof()
                .or_else(|| self.uncertain_terminal_proofs.get(&card).cloned())
        {
            let uncertain = self.uncertain_terminal_proofs.contains_key(&card);
            let probe_only = (uncertain && session.continuity.live_proof().is_some())
                || self.shared_terminal_removal_needs_receipt(card);
            self.terminal_close = Some(CloseIntent {
                card,
                terminal: session.id,
                proof,
                completed_source: None,
                saved_source: Some(session.clone()),
                probe_only,
                generation: 0,
                restore_card: self.workspace.focused(),
                pending: false,
                unreadable: Vec::new(),
                leave: Vec::new(),
                allow_active: false,
                // Cagents lost contact with its daemon, so it may still be
                // running: Close asks, then closes the pane and stops it once
                // the daemon answers.
                unconfirmed: uncertain && !probe_only,
                leaves_running: false,
                active: uncertain && !probe_only,
                detail: None,
                restore_keyboard_nav: self.core.keyboard_nav(),
            });
            if self.terminal_close.as_ref().unwrap().unconfirmed {
                // Someone who chose not to be asked about running terminals
                // isn't asked about one that may be running either.
                if allow_active {
                    return self.close_unconfirmed_terminal();
                }
                self.core.set_keyboard_nav(false);
                return self.open_terminal_close_question();
            }
            return self.start_terminal_close(allow_active);
        }
        if !unasked && let Some(asked) = self.ask_before_chat_close(card) {
            return asked;
        }
        self.request_card_removal(card)
    }

    pub(super) fn completed_terminal_closed(
        &mut self,
        card: CardId,
        session: TerminalSession,
        allow_active: bool,
        result: Result<CompletedCloseOutcome, String>,
    ) -> Task<Message> {
        if self.completed_release == Some(card) {
            self.completed_release = None;
        }
        if !self.card_state(card).is_some_and(|state| {
            state.existence.is_open()
                && matches!(&state.kind, CardKind::Terminal(current) if current == &session)
        }) {
            // The pane holds another terminal now, as a relaunch gives it:
            // this close was for the one it held.
            self.bring_back_closing_pane(card);
            if matches!(&result, Ok(CompletedCloseOutcome::SourceChanged)) {
                return Task::batch([
                    self.readmit_shared_terminal_after_source_refusal(card),
                    self.next_queued_card_close(),
                ]);
            }
            return self.next_queued_card_close();
        }
        let absent = matches!(&result, Ok(CompletedCloseOutcome::NotHostedWithBasis(_)));
        match result {
            Ok(
                CompletedCloseOutcome::ClosedWithBasis(basis)
                | CompletedCloseOutcome::NotHostedWithBasis(basis),
            ) => {
                if !self.accept_shared_removal_receipt(card, basis) {
                    // Released, but another window changed the pane
                    // meanwhile: it closes here, and stays where it shows.
                    return self.close_pane_here(card);
                }
                if absent {
                    self.proven_gone_cards.insert(card);
                }
                self.closed_terminal_cards.insert(card);
                self.request_card_removal(card)
            }
            Ok(CompletedCloseOutcome::Closed) => {
                self.closed_terminal_cards.insert(card);
                self.request_card_removal(card)
            }
            // Another window runs this pane's terminal now. The pane closes
            // here and stays there, still running what it runs.
            Ok(CompletedCloseOutcome::SourceChanged) if self.source_changed_elsewhere(card) => {
                self.close_pane_here(card)
            }
            // Only this window shows it, so there is no one to leave it to.
            Ok(CompletedCloseOutcome::SourceChanged) => {
                self.bring_back_closing_pane(card);
                self.status = Some(TransientNotice::warning(TERMINAL_CHANGED));
                Task::batch([
                    self.readmit_shared_terminal_after_source_refusal(card),
                    self.next_queued_card_close(),
                ])
            }
            Ok(CompletedCloseOutcome::Active(proof)) => {
                self.bring_back_closing_pane(card);
                self.ask_completed_terminal_close(card, session, proof, None)
            }
            Ok(CompletedCloseOutcome::Kept { proof, kept }) if !kept.unreadable.is_empty() => {
                self.bring_back_closing_pane(card);
                self.ask_completed_terminal_close(card, session, proof, Some(kept))
            }
            // This window can never prove it gone: the pane stays, saying
            // where it can be closed, rather than owe a release it can't make.
            Ok(CompletedCloseOutcome::Kept { kept, .. })
                if super::daemon_recovery::never_provable_here(&kept).is_some() =>
            {
                self.bring_back_closing_pane(card);
                self.status = Some(TransientNotice::warning(kept.reason));
                self.next_queued_card_close()
            }
            // The daemon couldn't release it now. The pane closes anyway, and
            // the window releases its terminal in the background.
            Ok(CompletedCloseOutcome::Kept { kept, .. }) => {
                tracing::warn!(reason = %kept.reason, %card, "releasing a closed terminal later");
                let release = self.owed_release(card, session, None, allow_active, Vec::new());
                self.close_pane_releasing_later(card, release, true)
            }
            Err(error) => {
                tracing::warn!(%error, %card, "releasing a closed terminal later");
                let release = self.owed_release(card, session, None, allow_active, Vec::new());
                self.close_pane_releasing_later(card, release, true)
            }
        }
    }

    fn ask_completed_terminal_close(
        &mut self,
        card: CardId,
        session: TerminalSession,
        proof: HostSessionProof,
        kept: Option<KeptPane>,
    ) -> Task<Message> {
        let (detail, unreadable) = kept
            .map(|kept| (Some(kept.reason), kept.unreadable))
            .unwrap_or_default();
        self.terminal_close = Some(CloseIntent {
            card,
            terminal: session.id,
            proof,
            completed_source: Some(session),
            saved_source: None,
            probe_only: false,
            generation: 0,
            restore_card: self.workspace.focused(),
            restore_keyboard_nav: self.core.keyboard_nav(),
            pending: false,
            active: detail.is_none(),
            detail,
            unreadable,
            leave: Vec::new(),
            allow_active: false,
            unconfirmed: false,
            leaves_running: false,
        });
        self.core.set_keyboard_nav(false);
        self.open_terminal_close_question()
    }

    /// Ends the close under way, restoring the keyboard its dialog took.
    /// Nothing it sent is outstanding any more: what is left of it, if
    /// anything, the window's background release owns.
    fn finish_terminal_close_dialog(&mut self) -> CloseIntent {
        let intent = self.terminal_close.take().expect("a close is under way");
        if intent.shows_dialog() {
            self.core.set_keyboard_nav(intent.restore_keyboard_nav);
        }
        self.terminal_close_attempts.remove(&intent.terminal);
        intent
    }

    /// The release `intent` still owes its terminal once its pane is gone.
    fn owed_release_for(&self, intent: &CloseIntent) -> crate::model::ReleasingTerminal {
        let (source, proof) = match (&intent.completed_source, &intent.saved_source) {
            (Some(source), _) => (source.clone(), None),
            (None, Some(source)) => (source.clone(), Some(intent.proof.clone())),
            (None, None) => unreachable!("a close names the terminal it closes"),
        };
        // It may stop what runs only as far as the close could; a caller
        // that knows the person chose more says so.
        let mut release = self.owed_release(
            intent.card,
            source,
            proof,
            intent.allow_active,
            intent.leave.clone(),
        );
        release.probe_only = intent.probe_only;
        release.last_worker = self
            .shared_views
            .terminal_source_workers
            .get(&intent.card)
            .filter(|(terminal, _)| *terminal == intent.terminal)
            .map(|(_, worker)| worker.clone());
        release
    }

    /// Close on a terminal the daemon couldn't be reached about, confirmed:
    /// the pane closes, and the window stops the terminal once it can.
    fn close_unconfirmed_terminal(&mut self) -> Task<Message> {
        // The pane still holds the terminal the question was about: as Close
        // found it, which a terminal whose connection was lost may still be
        // with no live proof, or as it is still hosted or has since ended.
        let matches = self.terminal_close.as_ref().is_some_and(|intent| {
            let state = self.card_state(intent.card);
            terminal_session(state).is_some_and(|current| {
                intent
                    .saved_source
                    .as_ref()
                    .or(intent.completed_source.as_ref())
                    == Some(current)
            }) || target_matches(intent, state)
                || exited_target_matches(intent, state)
        });
        // Asked as Close found the daemon unreachable, unless it answers
        // again by now, or before asking it, as for a terminal whose
        // connection was lost with no live proof.
        let asked = self.daemon_health_ui.health.unavailable()
            && self
                .terminal_close
                .as_ref()
                .is_some_and(|intent| self.terminal_close_attempts.contains(&intent.terminal));
        if !matches {
            // The pane holds another terminal now, which the person wasn't
            // asked about: nothing is closed, and the dialog says so.
            let intent = self.terminal_close.as_mut().unwrap();
            intent.unconfirmed = false;
            intent.leaves_running = false;
            intent.detail = Some(TERMINAL_CHANGED_NOTHING_CLOSED.into());
            self.core.set_keyboard_nav(false);
            return self.open_terminal_close_question();
        }
        let intent = self.finish_terminal_close_dialog();
        let mut release = self.owed_release_for(&intent);
        // The person chose to close it though it may still run: the release
        // ends it, rather than only proving it gone, unless all it may do is
        // prove it gone, which the question said.
        release.probe_only = intent.leaves_running;
        release.allow_active = true;
        self.close_pane_releasing_later(intent.card, release, asked)
    }

    pub(super) fn pending_terminal_spawn(&self, card: CardId) -> bool {
        matches!(self.cards.get(&card), Some(CardRuntime::Loading))
            && self.terminal_start_in_flight(card)
            && terminal_continuity(self.card_state(card))
                .is_some_and(|continuity| continuity.live_proof().is_none())
    }

    pub(super) fn request_card_removal(&mut self, card: CardId) -> Task<Message> {
        if self
            .card_state(card)
            .is_some_and(|state| !state.existence.is_open())
        {
            self.abandon_removal(card);
            return self.next_queued_card_close();
        }
        if !self.prepare_shared_removal(card) || !self.shared_removal_ready(card) {
            self.abandon_removal(card);
            return self.next_queued_card_close();
        }
        // A hidden pane whose terminal has closed reserved nothing while it
        // waited, so another pane's removal may hold the strip now. It stays
        // hidden and takes its turn once that one settles.
        if self.hidden_closes.contains(&card)
            && self
                .workspace
                .pending_close()
                .is_some_and(|pending| pending.unmounting != card)
        {
            return Task::none();
        }
        let reservation = match self.workspace.pending_close() {
            Some(handoff) if handoff.unmounting == card => Ok(handoff),
            // An application page such as Settings is a visit: closing it
            // takes the user back to the pane they came to it from.
            _ => {
                let back = self
                    .card_state(card)
                    .is_some_and(|state| state.kind.is_utility())
                    .then(|| self.workspace.arrived_from(card))
                    .flatten();
                self.workspace.request_close_returning_to(card, back)
            }
        };
        match reservation {
            Ok(handoff) => {
                // A fresh commit is on its way to this reservation.
                self.queued_card_closes.update(Transition::RemovalScheduled);
                self.card_removal(handoff)
            }
            Err(error) => {
                self.abandon_removal(card);
                tracing::warn!(%error, "pane removal was refused");
                self.status = Some(TransientNotice::error(super::shared_views::PANE_KEPT));
                // Nothing will settle this close, so the queue moves on now. It
                // waits by itself for a removal still on its way.
                self.next_queued_card_close()
            }
        }
    }

    /// Moves focus off a card whose removal the workspace has reserved, then
    /// commits that removal.
    pub(super) fn card_removal(
        &mut self,
        handoff: crate::workspace::FocusHandoff,
    ) -> Task<Message> {
        // A neighbour that is a chat still starting has no input to take the
        // keyboard yet; it is owed the keyboard once the input is drawn.
        if let crate::workspace::FocusTarget::Card(next) = handoff.target {
            self.keyboard_owed = self.owes_chat_input(next).then_some(next);
        }
        workspace_widget::focus_handoff_then(
            handoff,
            widget::Id::new(TOOLBAR_FOCUS_ID),
            |next| self.card_keyboard_focus(next),
            Message::CommitClose(handoff.unmounting),
        )
        .map(cosmic::Action::App)
    }

    /// Commits the workspace reservation before retiring any runtime or saved
    /// identity. A failed or stale reservation leaves the card untouched.
    pub(super) fn commit_card_removal(
        &mut self,
        id: CardId,
        replacement: Option<(
            LaunchRecipe,
            (usize, usize),
            Option<(TerminalId, TerminalId)>,
        )>,
    ) -> Option<Task<Message>> {
        if let Some(reason) = self.review_checkout_blocker(id) {
            if self
                .workspace
                .pending_close()
                .is_some_and(|pending| pending.unmounting == id)
            {
                let _ = self.workspace.cancel_close(id);
            }
            self.bring_back_closing_pane(id);
            self.status = Some(TransientNotice::warning(reason));
            return None;
        }
        let handoff = self.workspace.pending_close();
        let replacing = replacement.is_some();
        if !replacing && (!self.prepare_shared_removal(id) || !self.shared_removal_ready(id)) {
            self.abandon_removal(id);
            return None;
        }
        let closed_descriptor = self.card_state(id).cloned();
        // Read before the close prunes the chat from its channels.
        let home = replacing.then(|| self.slots_home(id)).flatten();
        let update = match self.workspace.commit_close(id) {
            Ok(update) => {
                self.hidden_closes.remove(&id);
                if !replacing {
                    self.forget_stop_of_removed(id);
                }
                update
            }
            Err(error) => {
                self.status = Some(TransientNotice::error(error.to_string()));
                return None;
            }
        };
        // Read before anything persists the scope, which prunes the
        // closed card from its channel's membership.
        let emptied = if replacing {
            Task::none()
        } else {
            self.close_emptied_channels(&[id])
        };
        // Nothing of a terminal proven gone is left to bring back. Reopening
        // could only run its saved command again, unasked. Nor of a pane
        // that gave way to another holding its conversation, or that goes
        // while another holds it, as a closed pane a shared view put back
        // does once its conversation has reopened.
        let kept = self.keep_unsent_on_close(id);
        if let Some(card) = closed_descriptor.filter(|card| {
            (!replacing || kept)
                && !self.proven_gone_cards.remove(&id)
                && !self.reopen_superseded(id)
                && !matches!(&card.kind, CardKind::Chat(session)
                    if session.launch.session_id.is_some()
                        && self.existing_conversation_card(session, Some(id)).is_some())
        }) {
            // A pane closed again holding the same conversation, as one a
            // shared view put back is, is listed once, where it closed last.
            let again = |closed: &CardState| {
                closed.id == id
                    && match (&closed.kind, &card.kind) {
                        (CardKind::Chat(earlier), CardKind::Chat(now)) => {
                            super::chat_ui::shares_conversation(earlier, now)
                        }
                        (earlier, now) => earlier == now,
                    }
            };
            self.recently_closed.retain(|(closed, _)| !again(closed));
            self.recently_closed
                .push((card, self.closed_pane_destination(id)));
            if self.recently_closed.len() > 32 {
                self.recently_closed.remove(0);
            }
        }
        // Its daemon's answer was only for this close. A pane the registry
        // keeps after all comes back as one that hasn't been closed, so
        // Close works on it again and it shows its ended shell (#3266).
        self.closed_terminal_cards.remove(&id);
        self.retire_lsp_card(id);
        self.sidebar_state.forget_card_attention(id);
        self.chat_discard(id);
        if kept {
            self.report_kept_chat_work();
        }
        // A draft still waiting out its debounce is the last thing
        // typed into the pane; closing it is not discarding it.
        let settings = if matches!(self.cards.get(&id), Some(CardRuntime::Settings)) {
            self.flush_settings_drafts()
        } else {
            Task::none()
        };
        let utility = self
            .card_state(id)
            .filter(|card| card.kind.is_utility())
            .map(|card| card.kind.clone());
        if let Some(runtime) = self.cards.remove(&id) {
            match runtime {
                CardRuntime::Terminal(_handle) => {
                    // Explicit confirmation already obtained the daemon acknowledgement.
                    // Dropping the surface only detaches; never send a second shutdown.
                }
                #[cfg(feature = "integrated-browser")]
                CardRuntime::Browser(browser) => {
                    self.begin_browser_teardown(browser.handle);
                }
                CardRuntime::Loading
                | CardRuntime::Failed(_)
                | CardRuntime::Completed
                | CardRuntime::Repository(_)
                | CardRuntime::Chat(_)
                | CardRuntime::PullRequests(_)
                | CardRuntime::Settings
                | CardRuntime::Accounts
                | CardRuntime::Automations => {}
                // A reopened board starts from the daemon's, not this one.
                CardRuntime::Work => {
                    self.work_ui.reset();
                    self.worktrees_ui.reset();
                    self.candidates_ui.reset();
                }
            }
        }
        self.lifecycle.remove(id);
        if let Some(CardKind::Terminal(session)) = self.card_state(id).map(|card| &card.kind) {
            let terminal = session.id;
            self.retained_outputs.remove(&terminal);
        }
        // A closed card is never reopened, so its filing and admission are spent.
        let durable = Arc::make_mut(&mut self.durable);
        durable.card_scopes.remove(&id);
        durable.pending_chat_admissions.remove(&id);
        // A pane closed before its views answered has its removal captured
        // once they have, under the operation its tombstone names now.
        let operation_id = self.record_detached_close(id);
        let release = self.commit_terminal_release(id);
        if let Some(card) = self.card_state_mut(id) {
            card.existence = Existence::Closed {
                tombstone: crate::model::Tombstone {
                    operation_id,
                    closed_at_unix_ms: unix_millis(),
                    reason: Some("closed by user".into()),
                },
            };
        }
        let closed = self.apply_viewport(update, true, DurableChange::Content);
        // A chat returned to a terminal is replaced only now that it
        // is closed, so no state ever holds both.
        let replacement = replacement
            .map(|(launch, slot, succession)| {
                self.open_chat_replacement(launch, slot, succession, home)
            })
            .unwrap_or_else(Task::none);
        let reopen = match utility {
            Some(kind) if self.reopen_utility.as_ref() == Some(&kind) => {
                self.reopen_utility = None;
                self.open_utility_card(kind)
            }
            _ => Task::none(),
        };
        // A project closed in another window waits for its open editors. Closing
        // the last of them, or discarding its edits, releases the close here,
        // once any replacement is in place for the census to see.
        let projects = if self.project_ui.closing.is_empty() {
            Task::none()
        } else {
            self.complete_closed_projects()
        };
        let focus = if !replacing
            && handoff
                .is_some_and(|handoff| handoff.target != crate::workspace::FocusTarget::Unchanged)
        {
            match self.workspace.focused() {
                Some(card) => self.focus_pane_keyboard(card),
                None => iced::widget::operation::focus(widget::Id::new(TOOLBAR_FOCUS_ID))
                    .map(cosmic::Action::App),
            }
        } else {
            Task::none()
        };
        Some(
            Task::batch([
                closed,
                release,
                projects,
                replacement,
                settings,
                emptied,
                reopen,
                focus,
            ])
            .chain(self.next_queued_card_close()),
        )
    }

    pub(super) fn cancel_terminal_close(&mut self) -> Task<Message> {
        // A close already submitted to the owner cannot be recalled safely.
        if self
            .terminal_close
            .as_ref()
            .is_some_and(|intent| intent.pending)
        {
            return Task::none();
        }
        let Some(intent) = self.terminal_close.take() else {
            return Task::none();
        };
        self.dismiss_confirmation(QUESTION);
        // Dismissing a report ends the attempt it reported on. The fence
        // exists so one intent cannot submit two concurrent requests and so
        // no automatic path retries a request whose fate is unknown; it is
        // not a permanent refusal to ever close this terminal again. A
        // later explicit close captures its source again. Shared closes carry
        // that source's worker receipt when a terminal ID is reused. The
        // question about a terminal the daemon couldn't be reached about
        // reports an unanswered close just as a report does.
        if intent.detail.is_some() || intent.unconfirmed {
            self.terminal_close_attempts.remove(&intent.terminal);
        }
        self.core.set_keyboard_nav(intent.restore_keyboard_nav);
        let card = resolve_restore_card(intent.restore_card, Some(intent.card), |card| {
            self.workspace.order().any(|id| id == card)
        });
        if let Some(card) = card {
            let _ = self.workspace.focus(card);
        }
        match card {
            Some(card) => self.focus_pane_keyboard(card),
            None => iced::widget::operation::focus(widget::Id::new(TOOLBAR_FOCUS_ID))
                .map(cosmic::Action::App),
        }
        .chain(self.next_queued_card_close())
    }

    pub(super) fn confirm_terminal_close(&mut self) -> Task<Message> {
        let Some(intent) = self.terminal_close.as_ref() else {
            return Task::none();
        };
        if !intent.pending && intent.offers_leaving() {
            return self.close_leaving_unreadable();
        }
        if !intent.pending && intent.unconfirmed {
            return self.close_unconfirmed_terminal();
        }
        if intent.pending || !intent.active || intent.detail.is_some() {
            return Task::none();
        }
        // The opt-out is committed only by Close, never by toggling or Cancel.
        // Do not persist a stale target's dialog either.
        let save = if target_matches(intent, self.card_state(intent.card))
            || exited_target_matches(intent, self.card_state(intent.card))
        {
            self.commit_confirmation(QUESTION)
        } else {
            self.dismiss_confirmation(QUESTION);
            Task::none()
        };
        Task::batch([save, self.start_terminal_close(true)])
    }

    /// "Close anyway" on a pane kept only by processes Close couldn't read.
    /// Close proves everything else again, and passes over exactly the
    /// processes the dialog named. It sends nothing to them, or to anything.
    fn close_leaving_unreadable(&mut self) -> Task<Message> {
        let Some(intent) = self.terminal_close.as_mut() else {
            return Task::none();
        };
        let named = std::mem::take(&mut intent.unreadable);
        intent.leave.extend(named);
        intent.detail = None;
        // An active terminal still asks, as any Close does, unless the
        // person chose not to be asked.
        self.start_terminal_close(!self.asks(QUESTION))
    }

    fn start_terminal_close(&mut self, allow_active: bool) -> Task<Message> {
        let Some(intent) = self.terminal_close.as_ref() else {
            return Task::none();
        };
        if intent.pending || intent.detail.is_some() {
            return Task::none();
        }
        if !target_matches(intent, self.card_state(intent.card))
            && !exited_target_matches(intent, self.card_state(intent.card))
        {
            self.terminal_close.as_mut().unwrap().detail =
                Some(TERMINAL_CHANGED_NOTHING_CLOSED.into());
            self.core.set_keyboard_nav(false);
            return self.open_terminal_close_question();
        }
        if !self.terminal_close_attempts.insert(intent.terminal) {
            self.terminal_close.as_mut().unwrap().detail = Some(
                "A close was already attempted, so the pane was kept until Cagents knows how it ended."
                    .into(),
            );
            self.core.set_keyboard_nav(false);
            return self.open_terminal_close_question();
        }
        self.terminal_close_generation = self.terminal_close_generation.wrapping_add(1);
        let intent = self.terminal_close.as_mut().unwrap();
        // Exit events may arrive before this request completes. Only the PTY
        // owner's kill receipt identifies an intentional exit; pending intent
        // alone must never suppress a concurrent crash or a rejected close.
        intent.pending = true;
        intent.allow_active = allow_active;
        intent.generation = self.terminal_close_generation;
        let intent = intent.clone();
        let authority = self.terminal_cleanup_authority(intent.card);
        let last_worker = self
            .shared_views
            .terminal_source_workers
            .get(&intent.card)
            .filter(|(terminal, _)| *terminal == intent.terminal)
            .map(|(_, worker)| worker.clone());
        // A close that won't stop to ask lets the pane leave now; the
        // daemon's answer either removes it for good or brings it back with
        // what happened.
        let out_of_sight = if allow_active {
            self.hide_closing_pane(intent.card)
        } else {
            Task::none()
        };
        let endpoint = self.card_endpoint(intent.card);
        let close = cosmic::task::future(async move {
            let card = intent.card;
            let terminal = intent.terminal;
            let proof = intent.proof.clone();
            let generation = intent.generation;
            let outcome = tokio::task::spawn_blocking(move || {
                revalidate_and_close(
                    endpoint,
                    &intent,
                    allow_active,
                    &authority,
                    last_worker.as_ref(),
                )
            })
            .await
            .unwrap_or_else(|error| {
                CloseOutcome::Unreachable(format!("Close worker failed: {error}"))
            });
            Message::TerminalCloseFinished {
                card,
                terminal,
                proof,
                generation,
                outcome: Box::new(outcome),
            }
        });
        Task::batch([out_of_sight, close])
    }

    pub(super) fn terminal_close_finished(
        &mut self,
        card: CardId,
        terminal: TerminalId,
        proof: HostSessionProof,
        generation: u64,
        outcome: CloseOutcome,
    ) -> Task<Message> {
        let Some(intent) = self.terminal_close.as_ref() else {
            return Task::none();
        };
        if !intent.pending
            || intent.card != card
            || intent.terminal != terminal
            || intent.proof != proof
            || intent.generation != generation
        {
            return Task::none();
        }
        // A receipt for another source than the removal captured: the
        // registry holds something else for the pane now.
        let mut receipt_refused = false;
        let outcome = match outcome {
            CloseOutcome::ClosedWithBasis(basis) => {
                if self.accept_shared_removal_receipt(card, basis) {
                    CloseOutcome::Closed
                } else {
                    receipt_refused = true;
                    CloseOutcome::Stale
                }
            }
            CloseOutcome::NotHostedWithBasis(basis) => {
                if self.accept_shared_removal_receipt(card, basis) {
                    CloseOutcome::NotHosted
                } else {
                    receipt_refused = true;
                    CloseOutcome::Stale
                }
            }
            outcome => outcome,
        };
        let (identity_matches, still_saved) = {
            let intent = self.terminal_close.as_ref().unwrap();
            let identity_matches = target_matches(intent, self.card_state(card))
                || exited_target_matches(intent, self.card_state(card));
            let still_saved = intent
                .saved_source
                .as_ref()
                .or(intent.completed_source.as_ref())
                .is_some_and(|saved| terminal_session(self.card_state(card)) == Some(saved));
            (identity_matches, still_saved)
        };
        let starting = self.terminal_start_in_flight(card);
        // A close the person may end the terminal by that the daemon couldn't
        // finish closes the pane anyway. The window releases its terminal in
        // the background, or, if another window runs it now, leaves it there.
        // A terminal the daemon still hosts but can't prove gone, as one
        // whose connection was lost, is only ever proved gone, never stopped,
        // so its pane stays and says why.
        // Someone who chose not to be asked about running terminals isn't
        // asked about one that may be running either.
        let unasked = !self.asks(QUESTION);
        let closes_anyway = {
            let intent = self.terminal_close.as_ref().unwrap();
            identity_matches
                && match &outcome {
                    CloseOutcome::SourceChanged => self.source_changed_elsewhere(card),
                    CloseOutcome::Unreachable(_) => {
                        intent.allow_active && (!intent.probe_only || unasked)
                    }
                    CloseOutcome::Kept(kept) => {
                        kept.unreadable.is_empty()
                            && super::daemon_recovery::never_provable_here(kept).is_none()
                            && intent.allow_active
                            && !intent.probe_only
                    }
                    CloseOutcome::Stale => intent.allow_active && intent.completed_source.is_some(),
                    _ => false,
                }
        };
        // Unreachable before the person said it may stop what runs, or for
        // a terminal that may only be proved gone, as one whose connection
        // was lost: Close asks whether to close a terminal that may still be
        // running.
        let asks_unconfirmed =
            identity_matches && matches!(outcome, CloseOutcome::Unreachable(_)) && !closes_anyway;
        // Only a pane that stays is said to have been kept.
        if receipt_refused && !closes_anyway {
            self.shared_removal_refused();
        }
        // A close that ends with nothing to say: every other outcome brings
        // the pane back with a question or a report.
        let settles_quietly = closes_anyway
            || match outcome {
                CloseOutcome::NotHosted => identity_matches && still_saved && !starting,
                CloseOutcome::Closed => identity_matches,
                _ => false,
            };
        // A hidden pane that has to come back with a question or a report
        // waits for another pane's open dialog, rather than open beneath it.
        // Its own close's dialog, still open after the person confirmed
        // closing beside an active process, is where that report goes. What
        // decides is the outcome once its basis and identity are checked: a
        // close of a terminal another window has replaced since comes back as
        // a report.
        if self.hidden_closes.contains(&card)
            && self.modal_beside_terminal_close_is_open()
            && !settles_quietly
        {
            self.held_close_answer = Some(HeldCloseAnswer {
                card,
                terminal,
                proof,
                generation,
                outcome,
            });
            return Task::none();
        }
        if closes_anyway {
            let intent = self.finish_terminal_close_dialog();
            if matches!(outcome, CloseOutcome::SourceChanged) {
                return self.close_pane_here(card);
            }
            if let CloseOutcome::Unreachable(error)
            | CloseOutcome::Kept(KeptPane { reason: error, .. }) = &outcome
            {
                tracing::warn!(%error, %card, "releasing a closed terminal later");
            }
            let mut release = self.owed_release_for(&intent);
            if intent.probe_only && matches!(outcome, CloseOutcome::Unreachable(_)) {
                // Closed without asking, as the person chose: the release
                // stops it, unless all it may do is prove a shared terminal
                // gone, leaving it to the windows that show it.
                release.probe_only = self.shared_terminal_removal_needs_receipt(card);
                release.allow_active = true;
            }
            return self.close_pane_releasing_later(card, release, true);
        }
        if asks_unconfirmed {
            if let CloseOutcome::Unreachable(error) = &outcome {
                tracing::warn!(%error, %card, "terminal close was not confirmed");
            }
            self.bring_back_closing_pane(card);
            let shared_probe = self.shared_terminal_removal_needs_receipt(card);
            let intent = self.terminal_close.as_mut().unwrap();
            intent.restore_card = self.workspace.focused();
            intent.restore_keyboard_nav = self.core.keyboard_nav();
            intent.pending = false;
            intent.active = true;
            intent.unconfirmed = true;
            intent.leaves_running = intent.probe_only && shared_probe;
            self.core.set_keyboard_nav(false);
            return self.open_terminal_close_question();
        }
        let intent = self.terminal_close.as_ref().unwrap();
        match outcome {
            CloseOutcome::NotHosted if identity_matches && still_saved && !starting => {
                if intent.shows_dialog() {
                    self.core.set_keyboard_nav(intent.restore_keyboard_nav);
                }
                self.terminal_close = None;
                // No request was sent, so nothing is outstanding for the fence.
                self.terminal_close_attempts.remove(&terminal);
                self.closed_terminal_cards.insert(card);
                self.proven_gone_cards.insert(card);
                self.request_card_removal(card)
            }
            CloseOutcome::Closed if identity_matches => {
                if intent.shows_dialog() {
                    self.core.set_keyboard_nav(intent.restore_keyboard_nav);
                }
                self.terminal_close = None;
                // Answered, so nothing is outstanding for the fence to hold. A
                // pane the workspace then won't remove can be closed again.
                self.terminal_close_attempts.remove(&terminal);
                self.closed_terminal_cards.insert(card);
                self.request_card_removal(card)
            }
            CloseOutcome::Active if identity_matches => {
                // The owner positively declined to close: a later explicit Close
                // may issue a fresh, independently fenced request.
                self.terminal_close_attempts.remove(&terminal);
                self.bring_back_closing_pane(card);
                let intent = self.terminal_close.as_mut().unwrap();
                intent.restore_card = self.workspace.focused();
                intent.restore_keyboard_nav = self.core.keyboard_nav();
                intent.pending = false;
                intent.active = true;
                self.core.set_keyboard_nav(false);
                self.open_terminal_close_question()
            }
            outcome => {
                let source_changed = matches!(&outcome, CloseOutcome::SourceChanged);
                // `Stale` and a mismatched identity both mean the request was
                // never applied to the card's terminal, so nothing is left
                // outstanding for the fence to hold.
                if !matches!(outcome, CloseOutcome::Unreachable(_)) {
                    self.terminal_close_attempts.remove(&terminal);
                }
                self.bring_back_closing_pane(card);
                let intent = self.terminal_close.as_mut().unwrap();
                intent.restore_card = self.workspace.focused();
                intent.restore_keyboard_nav = self.core.keyboard_nav();
                intent.pending = false;
                intent.unreadable = match &outcome {
                    CloseOutcome::Kept(kept) => kept.unreadable.clone(),
                    _ => Vec::new(),
                };
                intent.detail = Some(match outcome {
                    CloseOutcome::NotHosted if starting => {
                        "This terminal is starting, so the pane was kept. Close it again when it finishes.".into()
                    }
                    CloseOutcome::Closed
                    | CloseOutcome::ClosedWithBasis(_)
                    | CloseOutcome::NotHostedWithBasis(_)
                    | CloseOutcome::Active
                    | CloseOutcome::Stale
                    | CloseOutcome::SourceChanged
                    | CloseOutcome::NotHosted => {
                        TERMINAL_CHANGED.into()
                    }
                    CloseOutcome::Kept(kept) => kept.reason,
                    CloseOutcome::Unreachable(error) => {
                        tracing::warn!(%error, "terminal close was not confirmed");
                        "Cagents couldn't confirm this terminal closed, so it may still be running. The pane was kept and Cagents won't retry on its own. Try Close again in a moment. If this keeps happening, leave the pane in place.".into()
                    }
                });
                self.core.set_keyboard_nav(false);
                Task::batch([
                    self.open_terminal_close_question(),
                    if source_changed {
                        self.readmit_shared_terminal_after_source_refusal(card)
                    } else {
                        Task::none()
                    },
                ])
            }
        }
    }

    /// Focuses where the terminal close question on screen opens: the
    /// routine one on Close, a report or Close anyway on keeping the pane.
    fn open_terminal_close_question(&mut self) -> Task<Message> {
        let Some(question) = self.terminal_close.as_ref().map(CloseIntent::question) else {
            return Task::none();
        };
        self.open_question(question, cancel_id(), confirm_id())
    }

    pub(super) fn terminal_close_dialog(&self) -> Option<Element<'_, Message>> {
        let intent = self.terminal_close.as_ref()?;
        // Idle shells never show an active-process confirmation, even briefly.
        if !self.terminal_close_dialog_visible() {
            return None;
        }
        let mut rows: Vec<Element<'_, Message>> = vec![
            crate::design::title(intent.title()).into(),
            // Panes can share a title's first words, and a group close asks
            // about each in turn, so this says exactly which one is meant.
            crate::design::caption(
                self.card_chrome
                    .get(&intent.card)
                    .map(|chrome| chrome.title.as_str())
                    .or_else(|| {
                        self.card_state(intent.card)
                            .map(|card| self.card_display_title(card))
                    })
                    .unwrap_or("Terminal")
                    .to_owned(),
            )
            .into(),
            crate::design::body(intent.body()).into(),
        ];
        if intent.offers_dont_ask_again() {
            rows.push(self.dont_ask_again_control(QUESTION, !intent.pending));
        }
        // A detail is an outcome the dialog is reporting, not a question it is
        // asking: it offers one way out rather than a refusal beside a
        // destructive button that can never be pressed. The dismissal keeps
        // the cancel id so focus traversal stays one rule for both shapes.
        // Keeping the pane stays the focused, first choice; closing beside
        // processes Close couldn't rule out is the deliberate one.
        let buttons = if intent.offers_leaving() {
            vec![super::dialog_ui::confirmation_actions(
                crate::ui_controls::button::secondary("Keep pane")
                    .id(cancel_id())
                    .on_press_maybe((!intent.pending).then_some(Message::CancelTerminalClose)),
                crate::ui_controls::button::destructive("Close anyway")
                    .id(confirm_id())
                    .on_press_maybe((!intent.pending).then_some(Message::ConfirmTerminalClose)),
            )]
        } else if intent.detail.is_some() {
            vec![
                crate::ui_controls::button::primary("Dismiss")
                    .id(cancel_id())
                    .on_press_maybe((!intent.pending).then_some(Message::CancelTerminalClose))
                    .into(),
            ]
        } else {
            vec![super::dialog_ui::confirmation_actions(
                crate::ui_controls::button::secondary("Cancel")
                    .id(cancel_id())
                    .on_press_maybe((!intent.pending).then_some(Message::CancelTerminalClose)),
                crate::ui_controls::button::destructive("Close")
                    .id(confirm_id())
                    .on_press_maybe(
                        (!intent.pending && intent.active).then_some(Message::ConfirmTerminalClose),
                    ),
            )]
        };
        // A long reason the daemon kept the pane scrolls; the answers stay
        // in reach.
        Some(super::dialog_ui::confirmation_surface(
            intent.question(),
            widget::column::with_children(rows).spacing(space::M),
            widget::row::with_children(buttons).spacing(space::S),
            560.0,
        ))
    }
}

/// Why a confirmed Close did nothing: the pane's terminal changed after the
/// question was asked.
const TERMINAL_CHANGED_NOTHING_CLOSED: &str = "This terminal changed before it could close, so nothing was closed. Try closing the pane again.";

/// Why Close kept a pane whose terminal changed before it could close.
const TERMINAL_CHANGED: &str =
    "This terminal changed before it could close, so the pane was kept. Try closing it again.";

/// What Close asks of a shared terminal the daemon couldn't be reached
/// about, which this window may only prove gone.
const UNCONFIRMED_SHARED_CLOSE: &str = "Cagents can't reach this terminal right now, so it may still be running. Closing removes the pane here now. Other windows keep showing it until its terminal ends.";

/// What Close asks of a terminal the daemon couldn't be reached about once
/// the person chose to leave some of its processes running, which closing
/// never stops.
const UNCONFIRMED_LEAVING_CLOSE: &str = "Cagents can't reach this terminal right now, so it may still be running. Closing removes the pane now and leaves the terminal running. Cagents finishes closing it once it ends.";

/// What Close asks of a terminal the daemon couldn't be reached about.
const UNCONFIRMED_CLOSE: &str = "Cagents can't reach this terminal right now, so it may still be running. Closing removes the pane now, and Cagents stops the terminal once it can reach it.";

/// The question Close anyway answers: "Close pane and leave ssh-agent
/// running?", or "…leave 3 processes running?".
fn leave_running_title(processes: &[UnreadableProcess]) -> String {
    match processes {
        [process] => format!(
            "Close pane and leave {} running?",
            process.name.as_deref().unwrap_or("a process")
        ),
        _ => format!(
            "Close pane and leave {} processes running?",
            processes.len()
        ),
    }
}

/// Closing a terminal ends its processes, but the pane can be opened again:
/// a routine question, unlike a report or Close anyway, which keep focus on
/// keeping the pane.
const QUESTION: settings::Confirmation = settings::Confirmation::CloseActiveTerminal;

fn cancel_id() -> widget::Id {
    widget::Id::new("dialog.terminal-close.cancel")
}

fn confirm_id() -> widget::Id {
    widget::Id::new("dialog.terminal-close.confirm")
}

struct CloseConnectionFailure {
    reason: String,
    update_needed: bool,
}

impl CloseConnectionFailure {
    fn outcome(self) -> CloseOutcome {
        if self.update_needed {
            CloseOutcome::Kept(self.reason.into())
        } else {
            CloseOutcome::Unreachable(self.reason)
        }
    }
}

fn close_connection_failure(
    error: crate::control::ControlError,
    device: Option<&str>,
) -> CloseConnectionFailure {
    if let (crate::control::ControlError::UnsupportedVersion { actual }, Some(device)) =
        (&error, device)
    {
        CloseConnectionFailure {
            reason: crate::device::Incompatible {
                device: device.to_owned(),
                actual: *actual,
            }
            .to_string(),
            update_needed: true,
        }
    } else {
        CloseConnectionFailure {
            reason: error.to_string(),
            update_needed: false,
        }
    }
}

/// Close can check or stop work only on an existing daemon: the one on the
/// pane's device.
fn connect_for_terminal_close(
    endpoint: PaneEndpoint,
) -> Result<ControlClient, CloseConnectionFailure> {
    let endpoint = endpoint.map_err(|unavailable| CloseConnectionFailure {
        reason: unavailable.to_string(),
        update_needed: false,
    })?;
    let failed =
        |error| close_connection_failure(error, endpoint.profile().map(|d| d.name.as_str()));
    let path = endpoint
        .existing_socket_path()
        .map_err(crate::control::ControlError::Connect)
        .map_err(failed)?;
    ControlClient::connect(&path).map_err(failed)
}

fn is_source_close_refusal(error: &crate::control::ControlError) -> bool {
    error.failure_class().is_some_and(|class| {
        class.reason == crate::terminal_ipc::ProtocolErrorCode::TerminalCloseSourceConflict
            && class.retry_advice() == crate::terminal_ipc::RetryAdvice::None
    })
}

fn source_close_outcome(
    result: Result<TerminalCloseResult, crate::control::ControlError>,
) -> CloseOutcome {
    match result {
        Ok(TerminalCloseResult::Closed) => CloseOutcome::Closed,
        Ok(TerminalCloseResult::Active) => CloseOutcome::Active,
        Ok(TerminalCloseResult::Unknown(reason)) => CloseOutcome::Unreachable(reason),
        Err(error) if is_source_close_refusal(&error) => CloseOutcome::SourceChanged,
        Err(error)
            if error.failure_class().is_some_and(|class| {
                class.reason == crate::terminal_ipc::ProtocolErrorCode::TerminalCloseSourceAbsent
                    && class.retry_advice() == crate::terminal_ipc::RetryAdvice::None
            }) =>
        {
            CloseOutcome::Stale
        }
        Err(error) => CloseOutcome::Unreachable(error.to_string()),
    }
}

fn revalidate_and_close(
    endpoint: PaneEndpoint,
    intent: &CloseIntent,
    allow_active: bool,
    authority: &super::shared_views::TerminalCleanupAuthority,
    last_worker: Option<&crate::workspace_model::views::TerminalRemovalBasis>,
) -> CloseOutcome {
    if let Some(source) = &intent.completed_source {
        let run = || -> Result<CloseOutcome, String> {
            let mut client = match connect_for_terminal_close(endpoint) {
                Ok(client) => client,
                Err(error) => return Ok(error.outcome()),
            };
            if client.proof() != &intent.proof || !intent.proof.is_complete() {
                return Ok(CloseOutcome::Stale);
            }
            let basis = match authority.read_basis(&mut client, source) {
                Err(error) if is_source_close_refusal(&error) => {
                    return Ok(CloseOutcome::SourceChanged);
                }
                result => result.map_err(|error| error.to_string())?,
            };
            if matches!(
                basis,
                crate::workspace_model::views::TerminalRemovalBasis::Absent { .. }
            ) {
                return Ok(
                    match super::daemon_recovery::prove_not_hosted_for(
                        endpoint,
                        source,
                        &intent.leave,
                        authority,
                    ) {
                        Ok(basis) => CloseOutcome::NotHostedWithBasis(basis),
                        Err(kept) => CloseOutcome::Kept(kept),
                    },
                );
            }
            if !may_release_hosted(&intent.leave, authority, &basis) {
                return Ok(CloseOutcome::SourceChanged);
            }
            let result = if authority.capture().is_some() || authority.worker().is_some() {
                client.close_captured_terminal_source(
                    source.clone(),
                    basis.clone(),
                    true,
                    allow_active,
                    authority.capture().cloned(),
                )
            } else {
                client.release_completed_terminal(source.clone(), allow_active)
            };
            Ok(match source_close_outcome(result) {
                CloseOutcome::Closed => CloseOutcome::ClosedWithBasis(authority.receipt(basis)),
                outcome => outcome,
            })
        };
        return run().unwrap_or_else(CloseOutcome::Unreachable);
    }
    // A holder loss can leave an ended result in the daemon after this window
    // dropped its surface. Its last observed worker may release that result
    // through the canonical capture. It cannot authorize an active close.
    if intent.probe_only
        && intent.leave.is_empty()
        && authority.worker().is_none()
        && let Some(source) = &intent.saved_source
        && let Some(worker) = last_worker
        && let Some(capture) = authority.capture()
        && let Some(outcome) = close_result_without_status(endpoint, source, worker, capture)
    {
        return match outcome {
            CloseOutcome::Closed => {
                CloseOutcome::ClosedWithBasis(authority.receipt(worker.clone()))
            }
            outcome => outcome,
        };
    }
    let mut basis = None;
    let outcome = close_or_prove_gone(
        intent,
        || match (intent.saved_source.as_ref(), hosted_close(authority)) {
            (Some(source), HostedClose::Worker(basis)) => close_hosted_terminal_source(
                endpoint,
                source,
                basis,
                allow_active,
                authority.capture().cloned(),
            ),
            (Some(source), HostedClose::Captured(capture)) => close_captured_source(
                endpoint,
                source,
                &intent.proof,
                authority,
                capture,
                allow_active,
            ),
            _ => close_hosted_terminal(endpoint, intent.terminal, &intent.proof, allow_active),
        },
        |source, leave| {
            basis = Some(super::daemon_recovery::prove_not_hosted_for(
                endpoint, source, leave, authority,
            )?);
            Ok(())
        },
    );
    match (outcome, basis) {
        (CloseOutcome::NotHosted, Some(basis)) => CloseOutcome::NotHostedWithBasis(basis),
        (outcome, _) => outcome,
    }
}

/// Releases a terminal that had already ended: the daemon drops what it kept
/// of it, or proves it no longer hosts it.
pub(super) fn release_ended_terminal(
    endpoint: PaneEndpoint,
    source: TerminalSession,
    authority: &super::shared_views::TerminalCleanupAuthority,
    allow_active: bool,
    leave: &[UnreadableProcess],
) -> Result<CompletedCloseOutcome, String> {
    let client = connect_for_terminal_close(endpoint).map_err(|error| error.reason)?;
    release_ended_terminal_with(endpoint, client, source, authority, allow_active, leave)
}

/// [`release_ended_terminal`] through a daemon connection already made.
fn release_ended_terminal_with(
    endpoint: PaneEndpoint,
    mut client: ControlClient,
    source: TerminalSession,
    authority: &super::shared_views::TerminalCleanupAuthority,
    allow_active: bool,
    leave: &[UnreadableProcess],
) -> Result<CompletedCloseOutcome, String> {
    let basis = match authority.read_basis(&mut client, &source) {
        Err(error) if is_source_close_refusal(&error) => {
            return Ok(CompletedCloseOutcome::SourceChanged);
        }
        result => result.map_err(|error| error.to_string())?,
    };
    if matches!(
        basis,
        crate::workspace_model::views::TerminalRemovalBasis::Absent { .. }
    ) {
        return Ok(
            match super::daemon_recovery::prove_not_hosted_for(endpoint, &source, leave, authority)
            {
                Ok(basis) => CompletedCloseOutcome::NotHostedWithBasis(basis),
                Err(kept) => CompletedCloseOutcome::Kept {
                    proof: client.proof().clone(),
                    kept,
                },
            },
        );
    }
    if !may_release_hosted(leave, authority, &basis) {
        return Ok(CompletedCloseOutcome::SourceChanged);
    }
    let outcome = if authority.capture().is_some() || authority.worker().is_some() {
        client.close_captured_terminal_source(
            source,
            basis.clone(),
            true,
            allow_active,
            authority.capture().cloned(),
        )
    } else {
        client.release_completed_terminal(source, allow_active)
    };
    let outcome = match outcome {
        Err(error) if is_source_close_refusal(&error) => {
            return Ok(CompletedCloseOutcome::SourceChanged);
        }
        result => result.map_err(|error| error.to_string())?,
    };
    match outcome {
        TerminalCloseResult::Closed => Ok(CompletedCloseOutcome::ClosedWithBasis(
            authority.receipt(basis),
        )),
        TerminalCloseResult::Active => Ok(CompletedCloseOutcome::Active(client.proof().clone())),
        TerminalCloseResult::Unknown(error) => Err(error),
    }
}

/// Whether a close may release the terminal `basis` finds hosted. Consent
/// to leave processes running never authorizes it, even when active Close
/// skips its dialog or the pane is already gone: what leaves processes
/// running only ever proves its terminal gone.
fn may_release_hosted(
    leave: &[UnreadableProcess],
    authority: &super::shared_views::TerminalCleanupAuthority,
    basis: &crate::workspace_model::views::TerminalRemovalBasis,
) -> bool {
    leave.is_empty() && authority.permits_resolved(basis)
}

/// Asks the daemon again to release the terminal of a pane that closed
/// before it could (see `terminal_release`). It makes the same
/// identity-checked request the pane's Close made: a terminal whose
/// connection was lost is only proved gone, unless the person chose to
/// close it anyway.
pub(super) fn release_owed_terminal(
    endpoint: PaneEndpoint,
    release: &crate::model::ReleasingTerminal,
    authority: &super::shared_views::TerminalCleanupAuthority,
    shown: super::terminal_release::Shown,
) -> super::terminal_release::ReleaseOutcome {
    use super::terminal_release::ReleaseOutcome;
    // Its device isn't connected: it waits, as for a daemon that is away,
    // and is never asked of another device.
    if let Err(unavailable) = endpoint {
        return ReleaseOutcome::daemon_away(unavailable.to_string());
    }
    if let Some(outcome) =
        prove_ended_release_gone(release, authority, |source, leave, authority| {
            super::daemon_recovery::prove_not_hosted_for(endpoint, source, leave, authority)
        })
    {
        return outcome;
    }
    let Some(proof) = release.proof.clone() else {
        let client = match connect_for_terminal_close(endpoint) {
            Ok(client) => client,
            Err(failure) if failure.update_needed => return ReleaseOutcome::failed(failure.reason),
            Err(failure) => return ReleaseOutcome::daemon_away(failure.reason),
        };
        return match release_ended_terminal_with(
            endpoint,
            client,
            release.source.clone(),
            authority,
            release.allow_active,
            &release.leave,
        ) {
            Ok(
                CompletedCloseOutcome::ClosedWithBasis(receipt)
                | CompletedCloseOutcome::NotHostedWithBasis(receipt),
            ) => ReleaseOutcome::Released(Some(receipt)),
            // Not something a release of an ended terminal answers today;
            // the foreground's tests stand in with it for a plain close.
            Ok(CompletedCloseOutcome::Closed) => ReleaseOutcome::Released(None),
            Ok(CompletedCloseOutcome::SourceChanged) => ReleaseOutcome::SourceChanged,
            Ok(CompletedCloseOutcome::Active(_)) => ReleaseOutcome::still_active(),
            Ok(CompletedCloseOutcome::Kept { kept, .. }) => {
                kept_release_outcome(kept, !release.leave.is_empty())
            }
            Err(error) => unreachable_release_outcome(error, daemon_answers(endpoint)),
        };
    };
    // A daemon that restarted meanwhile may have adopted the terminal, which
    // runs on under the new daemon's proof (see `proof_after_adoption`). A
    // shared terminal's worker is named under the daemon that hosted it as
    // it closed. Consent to leave processes running never stops the
    // terminal, so a release that leaves any only proves it gone, as it
    // always does.
    let adopted = if !may_follow_adoption(release) {
        None
    } else {
        let hosted_by = match authority.worker() {
            Some(crate::workspace_model::views::TerminalRemovalBasis::Worker { owner, .. }) => {
                owner
            }
            _ => &proof,
        };
        adopted_terminal_proof(endpoint, &release.source, hosted_by)
    };
    let (proof, authority) = match proof_after_adoption(authority, proof, adopted, shown) {
        Ok(asked) => asked,
        Err(Shown::RemovalOnItsWay) => {
            return ReleaseOutcome::NotYet {
                reason: "its pane's removal hasn't reached the other windows yet".into(),
                quiet: true,
            };
        }
        Err(_) => return ReleaseOutcome::SourceChanged,
    };
    let authority = &authority;
    let intent = CloseIntent {
        card: release.card,
        terminal: release.source.id,
        proof,
        completed_source: None,
        saved_source: Some(release.source.clone()),
        probe_only: release.probe_only,
        generation: 0,
        restore_card: None,
        pending: true,
        active: false,
        detail: None,
        unreadable: Vec::new(),
        leave: release.leave.clone(),
        allow_active: release.allow_active,
        unconfirmed: false,
        leaves_running: false,
        restore_keyboard_nav: false,
    };
    // A terminal whose connection was lost is only ever proved gone, as a
    // close in the foreground does, unless the person chose to close it
    // anyway, which the release then owes without the probe.
    let outcome = revalidate_and_close(
        endpoint,
        &intent,
        release.allow_active,
        authority,
        release.last_worker.as_ref(),
    );
    match outcome {
        CloseOutcome::ClosedWithBasis(receipt) | CloseOutcome::NotHostedWithBasis(receipt) => {
            ReleaseOutcome::Released(Some(receipt))
        }
        CloseOutcome::Closed | CloseOutcome::NotHosted => ReleaseOutcome::Released(None),
        CloseOutcome::SourceChanged => ReleaseOutcome::SourceChanged,
        CloseOutcome::Active => ReleaseOutcome::still_active(),
        CloseOutcome::Stale => ReleaseOutcome::failed("the daemon hosts it differently".into()),
        // One beside processes the person chose to leave running only ever
        // proves its terminal gone too.
        CloseOutcome::Kept(kept) => {
            kept_release_outcome(kept, release.probe_only || !release.leave.is_empty())
        }
        CloseOutcome::Unreachable(error) => {
            unreachable_release_outcome(error, daemon_answers(endpoint))
        }
    }
}

/// The proof and authority a release asks under once a restarted daemon has
/// `adopted` its terminal, or what the release comes to when it is no longer
/// this window's to make. A terminal only this window showed is released
/// under the new proof. A shared one's adopted source is a changed one to the
/// registry, as it is to the daemon: neither the capture nor the worker this
/// window's close named authorizes stopping it, and the windows that show it
/// hold it now. Once its removal has gone and no window shows it, none holds
/// it, and it is this window's alone to release, as one only it showed is;
/// while that removal is still on its way, the release waits for it. Where
/// the release is held back, it says where the pane may show.
fn proof_after_adoption(
    authority: &super::shared_views::TerminalCleanupAuthority,
    saved: HostSessionProof,
    adopted: Option<HostSessionProof>,
    shown: super::terminal_release::Shown,
) -> Result<
    (
        HostSessionProof,
        super::shared_views::TerminalCleanupAuthority,
    ),
    Shown,
> {
    use super::shared_views::TerminalCleanupAuthority;
    match (authority, adopted, shown) {
        (_, None, _) => Ok((saved, authority.clone())),
        (
            TerminalCleanupAuthority::Shared { .. },
            Some(_),
            Shown::Elsewhere | Shown::RemovalOnItsWay,
        ) => Err(shown),
        (_, Some(adopted), _) => Ok((adopted, TerminalCleanupAuthority::Local)),
    }
}

/// Whether the daemon on `endpoint` can be reached now.
fn daemon_answers(endpoint: PaneEndpoint) -> bool {
    connect_for_terminal_close(endpoint).is_ok()
}

/// A release that couldn't be asked for, or was lost partway: quiet while the
/// daemon is away, which its own status says; told of when it answers and
/// the request failed anyway.
fn unreachable_release_outcome(
    error: String,
    daemon_answers: bool,
) -> super::terminal_release::ReleaseOutcome {
    use super::terminal_release::ReleaseOutcome;
    if daemon_answers {
        ReleaseOutcome::failed(error)
    } else {
        ReleaseOutcome::daemon_away(error)
    }
}

/// A release of an ended terminal that may only prove it gone does only
/// that, through `prove`: it neither drops what the daemon kept of the
/// terminal nor stops anything, and waits quietly while it is still hosted.
/// `None` for any other release. (One of a terminal still running proves it
/// gone through its close, which never stops it either.)
pub(in crate::app) fn prove_ended_release_gone(
    release: &crate::model::ReleasingTerminal,
    authority: &super::shared_views::TerminalCleanupAuthority,
    prove: impl FnOnce(
        &TerminalSession,
        &[UnreadableProcess],
        &super::shared_views::TerminalCleanupAuthority,
    ) -> Result<super::shared_views::TerminalRemovalReceipt, KeptPane>,
) -> Option<super::terminal_release::ReleaseOutcome> {
    use super::terminal_release::ReleaseOutcome;
    if !release.probe_only || release.proof.is_some() {
        return None;
    }
    Some(match prove(&release.source, &release.leave, authority) {
        Ok(receipt) => ReleaseOutcome::Released(Some(receipt)),
        Err(kept) => kept_release_outcome(kept, true),
    })
}

/// What a release whose terminal couldn't be proved gone comes to. One that
/// may only prove it gone waits quietly while it still runs, as it is meant
/// to, and any waits quietly while the daemon is away. One this window can never prove gone, as a session's own window,
/// can't be made here at all. Anything else is a failure the window tells
/// of as it keeps trying.
fn kept_release_outcome(
    kept: KeptPane,
    probe_only: bool,
) -> super::terminal_release::ReleaseOutcome {
    use super::terminal_release::ReleaseOutcome;
    if let Some(unprovable) = super::daemon_recovery::never_provable_here(&kept) {
        return ReleaseOutcome::Unprovable(unprovable);
    }
    if kept.reason == crate::close_proof::UNREACHABLE {
        return ReleaseOutcome::daemon_away(kept.reason);
    }
    let still_runs = [
        crate::close_proof::STILL_HOSTED,
        crate::close_proof::CONTINUED,
    ]
    .contains(&kept.reason.as_str());
    if probe_only && kept.unreadable.is_empty() && still_runs {
        ReleaseOutcome::still_active()
    } else {
        ReleaseOutcome::failed(kept.reason)
    }
}

/// Whether a release may end its terminal where a restarted daemon adopted
/// it: not one that may only prove it gone, nor one whose person chose to
/// leave processes running, which never stops it.
fn may_follow_adoption(release: &crate::model::ReleasingTerminal) -> bool {
    !release.probe_only && release.leave.is_empty()
}

/// The proof `source` is hosted under now, if the daemon answering isn't
/// the one `saved` names but hosts it live, as one that adopted it after a
/// restart does.
fn adopted_terminal_proof(
    endpoint: PaneEndpoint,
    source: &TerminalSession,
    saved: &HostSessionProof,
) -> Option<HostSessionProof> {
    let mut client = connect_for_terminal_close(endpoint).ok()?;
    let current = client.proof().clone();
    if &current == saved || !current.is_complete() {
        return None;
    }
    adopted_proof(&client.list().ok()?, source, &current)
}

/// `source`'s live proof among `listed`, if it is `current`'s and what is
/// listed under its ID is the terminal it launched, not another one now
/// using the ID: only adoption carries a terminal across daemons unchanged.
fn adopted_proof(
    listed: &[crate::terminal::ipc::TerminalDescriptor],
    source: &TerminalSession,
    current: &HostSessionProof,
) -> Option<HostSessionProof> {
    listed
        .iter()
        .map(|descriptor| &descriptor.session)
        .find(|listed| listed.id == source.id)
        .filter(|listed| {
            listed.launch == source.launch
                && listed.owned_codex_listener == source.owned_codex_listener
                && listed.recovery_origin == source.recovery_origin
                && listed.predecessor == source.predecessor
        })
        .and_then(|listed| listed.continuity.live_proof())
        .filter(|proof| proof == current)
}

fn close_result_without_status(
    endpoint: PaneEndpoint,
    source: &TerminalSession,
    worker: &crate::workspace_model::views::TerminalRemovalBasis,
    capture: &crate::workspace_model::views::CapturedTerminalSource,
) -> Option<CloseOutcome> {
    use crate::workspace_model::views::TerminalRemovalBasis;
    let TerminalRemovalBasis::Worker { owner, .. } = worker else {
        return None;
    };
    let mut client = connect_for_terminal_close(endpoint).ok()?;
    if client.proof() != owner || !owner.is_complete() {
        return None;
    }
    let result = client.close_captured_terminal_source(
        source.clone(),
        worker.clone(),
        true,
        false,
        Some(capture.clone()),
    );
    // Older daemons and workers still running may refuse a release from a
    // live descriptor. Keep the pane's existing read-only absence check.
    if result.as_ref().is_err_and(|error| {
        error.failure_class().is_some_and(|class| {
            class.reason == crate::terminal_ipc::ProtocolErrorCode::InvalidRequest
        })
    }) {
        return None;
    }
    match source_close_outcome(result) {
        CloseOutcome::Active | CloseOutcome::Stale => None,
        outcome => Some(outcome),
    }
}

/// `close` is the only route that can stop anything, so a card whose connection
/// was lost never reaches it. Its `Stale` means the daemon doesn't host the saved
/// identity. That is what a dead terminal looks like, and also what an unknown
/// one looks like, so only a positive proof may retire the pane.
fn close_or_prove_gone(
    intent: &CloseIntent,
    close: impl FnOnce() -> CloseOutcome,
    prove: impl FnOnce(&TerminalSession, &[UnreadableProcess]) -> Result<(), KeptPane>,
) -> CloseOutcome {
    if !intent.probe_only && intent.leave.is_empty() {
        match close() {
            CloseOutcome::Stale => {}
            outcome => return outcome,
        }
    }
    let Some(saved) = &intent.saved_source else {
        return CloseOutcome::Stale;
    };
    match prove(saved, &intent.leave) {
        Ok(()) => CloseOutcome::NotHosted,
        Err(kept) => CloseOutcome::Kept(kept),
    }
}

fn close_hosted_terminal_source(
    endpoint: PaneEndpoint,
    source: &TerminalSession,
    basis: &crate::workspace_model::views::TerminalRemovalBasis,
    allow_active: bool,
    capture: Option<crate::workspace_model::views::CapturedTerminalSource>,
) -> CloseOutcome {
    let crate::workspace_model::views::TerminalRemovalBasis::Worker { owner, .. } = basis else {
        return CloseOutcome::Stale;
    };
    let mut client = match connect_for_terminal_close(endpoint) {
        Ok(client) => client,
        Err(error) => return error.outcome(),
    };
    if client.proof() != owner || !owner.is_complete() {
        return CloseOutcome::Stale;
    }
    source_close_outcome(client.close_captured_terminal_source(
        source.clone(),
        basis.clone(),
        false,
        allow_active,
        capture,
    ))
}

/// How a close of a terminal the daemon hosts is checked.
#[derive(Debug, PartialEq)]
pub(in crate::app) enum HostedClose<'a> {
    /// Against the worker the close captured.
    Worker(&'a crate::workspace_model::views::TerminalRemovalBasis),
    /// Against the registry's captured source, for a shared pane whose
    /// worker the close didn't name.
    Captured(&'a crate::workspace_model::views::CapturedTerminalSource),
    /// Against the daemon's proof alone, for a pane only this window shows.
    Proof,
}

pub(in crate::app) fn hosted_close(
    authority: &super::shared_views::TerminalCleanupAuthority,
) -> HostedClose<'_> {
    match (authority.worker(), authority.capture()) {
        (Some(basis), _) => HostedClose::Worker(basis),
        (None, Some(capture)) => HostedClose::Captured(capture),
        (None, None) => HostedClose::Proof,
    }
}

/// Closes a shared pane's terminal whose worker its capture didn't name,
/// with the registry checking, as it closes, that it still holds the
/// captured source: the worker the daemon hosts it under now is the one
/// stopped, and its receipt lets the pane's removal go. A worker the capture
/// found absent is a newly hosted one, which it never stops.
fn close_captured_source(
    endpoint: PaneEndpoint,
    source: &TerminalSession,
    proof: &HostSessionProof,
    authority: &super::shared_views::TerminalCleanupAuthority,
    capture: &crate::workspace_model::views::CapturedTerminalSource,
    allow_active: bool,
) -> CloseOutcome {
    let mut client = match connect_for_terminal_close(endpoint) {
        Ok(client) => client,
        Err(error) => return error.outcome(),
    };
    if client.proof() != proof || !proof.is_complete() {
        return CloseOutcome::Stale;
    }
    let basis = match authority.read_basis(&mut client, source) {
        Ok(basis) => basis,
        Err(error) if is_source_close_refusal(&error) => return CloseOutcome::SourceChanged,
        Err(error) => return CloseOutcome::Unreachable(error.to_string()),
    };
    // Not hosted: proving it gone is what remains.
    if !matches!(
        basis,
        crate::workspace_model::views::TerminalRemovalBasis::Worker { .. }
    ) {
        return CloseOutcome::Stale;
    }
    if !authority.permits_resolved(&basis) {
        return CloseOutcome::SourceChanged;
    }
    match source_close_outcome(client.close_captured_terminal_source(
        source.clone(),
        basis.clone(),
        false,
        allow_active,
        Some(capture.clone()),
    )) {
        CloseOutcome::Closed => CloseOutcome::ClosedWithBasis(authority.receipt(basis)),
        outcome => outcome,
    }
}

/// Asks the daemon to close `terminal`, provided the daemon is still the one
/// `proof` names and still hosts it as that session. A terminal that has
/// already ended counts as closed; one that is gone, or hosted under another
/// proof, is `Stale` and left alone.
pub(super) fn close_hosted_terminal(
    endpoint: PaneEndpoint,
    terminal: TerminalId,
    proof: &HostSessionProof,
    allow_active: bool,
) -> CloseOutcome {
    let run = || -> Result<CloseOutcome, String> {
        let mut client = match connect_for_terminal_close(endpoint) {
            Ok(client) => client,
            Err(error) => return Ok(error.outcome()),
        };
        if client.proof() != proof || !proof.is_complete() {
            return Ok(CloseOutcome::Stale);
        }
        let terminals = client.list().map_err(|error| error.to_string())?;
        let Some(descriptor) = terminals
            .iter()
            .find(|descriptor| descriptor.session.id == terminal)
        else {
            return Ok(CloseOutcome::Stale);
        };
        match &descriptor.session.continuity {
            TerminalContinuity::Exited { .. }
            | TerminalContinuity::RelaunchAvailable {
                last_exit: Some(_), ..
            } => {
                return client
                    .release_completed_terminal(descriptor.session.clone(), allow_active)
                    .map_err(|error| error.to_string())
                    .map(|outcome| match outcome {
                        TerminalCloseResult::Closed => CloseOutcome::Closed,
                        TerminalCloseResult::Active => CloseOutcome::Active,
                        TerminalCloseResult::Unknown(error) => CloseOutcome::Unreachable(error),
                    });
            }
            continuity if continuity.live_proof().as_ref() == Some(proof) => {}
            _ => return Ok(CloseOutcome::Stale),
        }
        Ok(
            match client
                .close_terminal_checked(terminal, allow_active)
                .map_err(|error| error.to_string())?
            {
                TerminalCloseResult::Closed => CloseOutcome::Closed,
                TerminalCloseResult::Active => CloseOutcome::Active,
                TerminalCloseResult::Unknown(detail) => CloseOutcome::Unreachable(detail),
            },
        )
    };
    run().unwrap_or_else(CloseOutcome::Unreachable)
}

#[cfg(test)]
pub(in crate::app) mod tests {
    use super::*;
    use crate::model::{BootId, HostIncarnation, HostSessionId};

    /// The dialog asks the question its destructive button answers.
    #[test]
    fn leaving_processes_running_is_asked_by_name() {
        let agent = UnreadableProcess::fixture(1, 10, "ssh-agent");
        assert_eq!(
            leave_running_title(std::slice::from_ref(&agent)),
            "Close pane and leave ssh-agent running?"
        );
        assert_eq!(
            leave_running_title(&[agent, UnreadableProcess::fixture(2, 10, "sshd-session")]),
            "Close pane and leave 2 processes running?"
        );
    }

    fn routing_intent(probe_only: bool, saved: Option<TerminalSession>) -> CloseIntent {
        CloseIntent {
            card: CardId::new(),
            terminal: TerminalId::new(),
            proof: HostSessionProof {
                host_session_id: HostSessionId::new("host"),
                boot_id: BootId::new("boot"),
                host_incarnation: HostIncarnation::new("incarnation"),
            },
            completed_source: None,
            saved_source: saved,
            probe_only,
            generation: 0,
            restore_card: None,
            pending: true,
            active: false,
            detail: None,
            unreadable: Vec::new(),
            leave: Vec::new(),
            allow_active: false,
            unconfirmed: false,
            leaves_running: false,
            restore_keyboard_nav: false,
        }
    }

    #[test]
    fn close_asks_for_proof_only_after_the_daemon_declines_the_saved_identity() {
        let app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let session = terminal_source(&app, card);
        let saved = routing_intent(false, Some(session.clone()));
        let no_proof = |_: &TerminalSession, _: &[UnreadableProcess]| -> Result<(), KeptPane> {
            panic!("the daemon answered, so no proof is needed")
        };
        assert!(matches!(
            close_or_prove_gone(&saved, || CloseOutcome::Closed, no_proof),
            CloseOutcome::Closed
        ));
        assert!(matches!(
            close_or_prove_gone(&saved, || CloseOutcome::Active, no_proof),
            CloseOutcome::Active
        ));
        assert!(matches!(
            close_or_prove_gone(&saved, || CloseOutcome::Unreachable("x".into()), no_proof),
            CloseOutcome::Unreachable(_)
        ));
        assert!(matches!(
            close_or_prove_gone(&saved, || CloseOutcome::Stale, |_, _| Ok(())),
            CloseOutcome::NotHosted
        ));
        assert!(matches!(
            close_or_prove_gone(&saved, || CloseOutcome::Stale, |_, _| Err("why".into())),
            CloseOutcome::Kept(kept) if kept.reason == "why"
        ));
        assert!(matches!(
            close_or_prove_gone(
                &routing_intent(false, None),
                || CloseOutcome::Stale,
                no_proof
            ),
            CloseOutcome::Stale
        ));
    }

    #[test]
    fn a_card_with_a_lost_connection_never_reaches_the_close_request() {
        let app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let session = terminal_source(&app, card);
        let probe = routing_intent(true, Some(session));
        let never = || -> CloseOutcome { panic!("a probe must not send a close") };
        assert!(matches!(
            close_or_prove_gone(&probe, never, |_, _| Ok(())),
            CloseOutcome::NotHosted
        ));
        assert!(matches!(
            close_or_prove_gone(&probe, never, |_, _| Err("still there".into())),
            CloseOutcome::Kept(_)
        ));
    }

    fn channel_close_fixture() -> (Cagents, CardId, crate::workspace_model::ChannelIncarnation) {
        use crate::workspace_model::{
            ModelChannel,
            views::{Pane, Scope, View},
        };
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let home = crate::workspace_model::ChannelIncarnation {
            registry: uuid::Uuid::new_v4(),
            channel: crate::model::ChannelId::new(),
            creation_ordinal: 4,
        };
        let project = ProjectId::new();
        app.active_workspace = Some("/tmp".into());
        app.workspace_model.identity = home.registry;
        app.workspace_model
            .projects
            .push(crate::workspace_model::ModelProject {
                repository: "/tmp".into(),
                name: "Fixture".into(),
                kind: Default::default(),
                ordinal: 1,
            });
        app.workspace_model.channels.push(ModelChannel {
            id: home.channel,
            repository: "/tmp".into(),
            title: "Retained Home".into(),
            title_source: Default::default(),
            ordinal: home.creation_ordinal,
            checkout: None,
            internal: false,
            agent_title: None,
        });
        let pane = Pane::from_card(app.card_state(card).unwrap(), None).unwrap();
        app.workspace_model.views.push(View {
            scope: Scope::Channel(home.channel),
            revision: 7,
            panes: vec![pane],
            retired: vec![],
            chat_pane_successions: Vec::new(),
        });
        let durable = Arc::make_mut(&mut app.durable);
        durable.active_channel = Some(home.channel);
        durable.channels.push(crate::model::ProjectChannel {
            id: home.channel,
            project_id: project,
            title: "Retained Home".into(),
            title_source: Default::default(),
            ordinal: home.creation_ordinal,
            shared: true,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        });
        // This reducer fixture has no resident worker. Supply its simulated
        // positive-absence receipt before testing canonical Home retirement.
        assert!(app.capture_shared_removal(card));
        assert!(app.accept_shared_removal_receipt(
            card,
            app.terminal_cleanup_authority(card).receipt(
                crate::workspace_model::views::TerminalRemovalBasis::Absent {
                    owner: HostSessionProof {
                        host_session_id: "fixture".into(),
                        boot_id: "boot".into(),
                        host_incarnation: "incarnation".into()
                    },
                    latest_worker: None,
                    history_epoch: 0,
                }
            )
        ));
        (app, card, home)
    }

    fn assert_deferred_home_close(
        app: &mut Cagents,
        card: CardId,
        home: crate::workspace_model::ChannelIncarnation,
    ) {
        use crate::workspace_model::ModelEdit;
        assert!(!app.card_state(card).unwrap().existence.is_open());
        assert!(
            app.durable
                .channels
                .iter()
                .any(|channel| channel.id == home.channel)
        );
        assert!(
            !app.channel_ui.is_deleting(home.channel),
            "closing a pane is not explicit Home deletion"
        );
        assert!(
            app.durable
                .channels
                .iter()
                .find(|channel| channel.id == home.channel)
                .unwrap()
                .cards
                .is_empty(),
            "persist prunes closed membership after the original Home was captured"
        );
        assert!(app.channel_ui.retire_candidates.contains_key(&home));
        let (send, received) = test_model_channel();
        app.workspace_model_tx = send;
        app.retire_settled_empty_channels();
        assert!(
            received.try_recv().is_err(),
            "the old occupied canonical view is insufficient"
        );
        app.workspace_model.views[0].panes.clear();
        app.workspace_model.views[0].revision = 8;
        app.retire_settled_empty_channels();
        assert_eq!(
            received.try_recv().unwrap(),
            ModelEdit::RetireEmptyChannel {
                home,
                expected_view_revision: 8,
            }
        );
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn final_pane_commit_defers_home_retirement_to_canonical_work_and_view_proof() {
        let (mut app, card, home) = channel_close_fixture();
        app.workspace.request_close(card).unwrap();
        drop(app.commit_card_removal(card, None).unwrap());
        assert_deferred_home_close(&mut app, card, home);
    }

    #[test]
    fn final_offstrip_pane_close_defers_home_retirement_to_canonical_work_and_view_proof() {
        let (mut app, card, home) = channel_close_fixture();
        app.workspace = Cagents::rebuild_workspace(&WorkspaceState::default());
        drop(app.retire_offstrip_card(card));
        assert_deferred_home_close(&mut app, card, home);
    }

    pub(in crate::app) fn retry_close_fixture() -> (Cagents, CardId) {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.set_residency(card, Residency::Hot);
        let state = app.card_state_mut(card).unwrap();
        let CardKind::Terminal(session) = &mut state.kind else {
            unreachable!();
        };
        session.continuity = TerminalContinuity::Live {
            host_session_id: HostSessionId::new("host"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        };
        (app, card)
    }

    #[test]
    fn confirming_close_after_a_device_version_change_keeps_the_update_guidance() {
        let failure = close_connection_failure(
            crate::control::ControlError::UnsupportedVersion { actual: 263 },
            Some("fixture-device"),
        );
        assert!(matches!(failure.outcome(), CloseOutcome::Kept(kept)
            if kept.reason.contains("stop its cagents daemon")));
    }

    #[test]
    fn close_anyway_can_only_recheck_absence() {
        let (app, card) = retry_close_fixture();
        let mut intent = routing_intent(false, Some(terminal_source(&app, card)));
        intent
            .leave
            .push(UnreadableProcess::fixture(42, 100, "ssh-agent"));
        assert!(matches!(
            close_or_prove_gone(
                &intent,
                || panic!("Close anyway cannot act on a newly hosted terminal"),
                |_, leave| {
                    assert_eq!(leave, &intent.leave);
                    Ok(())
                }
            ),
            CloseOutcome::NotHosted
        ));
    }

    #[test]
    fn retry_of_a_cached_shared_terminal_waits_for_the_registry() {
        let (mut app, card) = retry_close_fixture();
        app.retire_ended_terminal(card, 0, None, false);
        app.cards.insert(card, CardRuntime::Completed);
        let terminal = terminal_source(&app, card);
        app.shared_views.attached.insert(card);
        app.workspace_model.identity = crate::workspace_model::NO_REGISTRY;
        drop(app.update(Message::RetryCard(card)));
        assert_eq!(terminal_source(&app, card), terminal);
        assert!(!app.terminal_start_in_flight(card));
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Completed)));
    }

    /// What the window owes the terminal `card` held, once its pane is gone.
    fn owed(app: &Cagents, card: CardId) -> Option<&crate::model::ReleasingTerminal> {
        app.durable
            .releasing_terminals
            .iter()
            .find(|release| release.card == card)
    }

    /// A restored ended terminal whose views have not answered yet.
    fn restored_ended_terminal() -> (Cagents, CardId) {
        let (mut app, card) = retry_close_fixture();
        app.retire_ended_terminal(card, 0, None, false);
        app.cards.insert(card, CardRuntime::Completed);
        let identity = uuid::Uuid::new_v4();
        app.workspace_model.identity = identity;
        std::sync::Arc::make_mut(&mut app.durable).workspace_model_identity = Some(identity);
        app.shared_views = super::super::shared_views::State::for_workspace(&app.durable);
        assert!(app.shared_views.held_ended.contains(&card));
        (app, card)
    }

    /// A restored window counts every saved terminal as shared until the
    /// registry answers. An ended one closes at once all the same: it asks
    /// nothing of the daemon yet, and its release waits for the views to say
    /// whether another window shows it. Once they have said none does, it is
    /// released as this window's own.
    #[test]
    fn an_ended_terminal_closes_at_once_after_a_restart() {
        let kept = |app: &Cagents| {
            app.notices
                .entries
                .iter()
                .any(|entry| entry.notice.message == super::super::shared_views::PANE_KEPT)
                || app
                    .status
                    .as_ref()
                    .is_some_and(|notice| notice.message == super::super::shared_views::PANE_KEPT)
        };
        let (mut app, card) = restored_ended_terminal();
        drop(app.update(Message::CloseCard(card)));
        assert!(!kept(&app), "held as shared, it closes all the same");
        assert_eq!(
            app.completed_release, None,
            "nothing is asked of the daemon"
        );
        assert!(app.closed_terminal_cards.contains(&card));
        drop(app.update(Message::CommitClose(card)));
        assert!(!app.card_state(card).unwrap().existence.is_open());
        let release = owed(&app, card).expect("its release is owed");
        assert_eq!(release.authority, None, "decided once the views answer");
        assert_eq!(release.proof, None);
        assert_eq!(app.terminal_release_in_flight(), None);
        assert!(
            app.shared_views.pending.is_empty(),
            "no registry removal is published for it"
        );

        drop(app.release_held_terminals());
        assert_eq!(
            app.terminal_release_in_flight(),
            Some(card),
            "no view lists it, so it is released as this window's own"
        );
        assert!(owed(&app, card).is_some(), "until the daemon says it is");

        // Closed after the views have answered, it is released as it closes.
        let (mut app, card) = restored_ended_terminal();
        drop(app.release_held_terminals());
        assert!(!app.shared_views.attached.contains(&card));
        drop(app.update(Message::CloseCard(card)));
        assert!(!kept(&app));
        assert_eq!(
            app.completed_release,
            Some(card),
            "its terminal is released and the pane closes"
        );
    }

    #[test]
    fn source_refusal_is_definitive_but_unknown_cleanup_remains_uncertain() {
        use crate::control::ControlError;
        let refusal = |retryable| ControlError::Remote {
            code: crate::terminal_ipc::ProtocolErrorCode::TerminalCloseSourceConflict,
            message: "The source changed before Close".into(),
            retryable,
        };
        assert!(matches!(
            source_close_outcome(Err(refusal(false))),
            CloseOutcome::SourceChanged
        ));
        assert!(matches!(
            source_close_outcome(Err(refusal(true))),
            CloseOutcome::Unreachable(_)
        ));
        assert!(matches!(
            source_close_outcome(Err(ControlError::ConnectionClosed)),
            CloseOutcome::Unreachable(_)
        ));
        assert!(matches!(
            source_close_outcome(Err(ControlError::Remote {
                code: crate::terminal_ipc::ProtocolErrorCode::TerminalCloseSourceAbsent,
                message: "The source disappeared".into(),
                retryable: false,
            })),
            CloseOutcome::Stale
        ));
        assert!(matches!(
            source_close_outcome(Ok(TerminalCloseResult::Unknown("retained".into()))),
            CloseOutcome::Unreachable(_)
        ));
    }

    /// A close the daemon couldn't answer asks whether to close a terminal
    /// that may still be running. Its fence holds while the question is open,
    /// and dismissing it ends the attempt, so a fresh close of the pane's
    /// replacement reaches the daemon rather than being refused for good.
    #[test]
    fn dismissing_an_unconfirmed_close_allows_fresh_close_of_the_replacement() {
        let (mut app, card) = retry_close_fixture();
        drop(app.begin_card_close(card));
        let intent = app.terminal_close.as_ref().unwrap().clone();
        assert!(app.terminal_close_attempts.contains(&intent.terminal));
        drop(app.terminal_close_finished(
            card,
            intent.terminal,
            intent.proof,
            intent.generation,
            CloseOutcome::Unreachable("reply lost".into()),
        ));
        assert!(
            app.terminal_close_attempts.contains(&intent.terminal),
            "nothing resends while the question is open"
        );
        let question = app.terminal_close.as_ref().unwrap();
        assert!(question.unconfirmed);
        assert_eq!(question.title(), "Close a terminal that may be running?");
        assert_eq!(question.body(), super::UNCONFIRMED_CLOSE);
        assert!(
            !question.offers_dont_ask_again(),
            "it follows the question about active processes"
        );
        assert!(app.terminal_close_dialog().is_some());
        assert!(app.card_state(card).unwrap().existence.is_open());
        drop(app.cancel_terminal_close());
        assert!(app.terminal_close_attempts.is_empty());
        assert!(owed(&app, card).is_none() && !app.closed_terminal_cards.contains(&card));
        let CardKind::Terminal(source) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!()
        };
        source.launch.arguments.push("replacement".into());
        let replacement = source.clone();
        drop(app.begin_card_close(card));
        let fresh = app.terminal_close.as_ref().unwrap();
        assert!(fresh.pending);
        assert_eq!(fresh.saved_source.as_ref(), Some(&replacement));
    }

    /// A terminal whose connection was lost is only proved gone, never
    /// stopped, unless the person says otherwise. When the daemon can't be
    /// reached to prove it, Close asks; closing anyway owes a release that
    /// may stop it, and keeping the pane owes nothing.
    #[test]
    fn a_probe_only_close_stops_its_terminal_only_once_the_person_confirms() {
        for confirm in [true, false] {
            let (mut app, card) = retry_close_fixture();
            app.settings.confirm_terminal_close = true;
            let proof = terminal_source(&app, card).continuity.live_proof().unwrap();
            app.uncertain_terminal_proofs.insert(card, proof);
            drop(app.begin_card_close(card));
            let intent = app.terminal_close.as_ref().unwrap().clone();
            assert!(intent.probe_only, "it is only proved gone");
            assert!(!intent.unconfirmed);
            drop(app.terminal_close_finished(
                card,
                intent.terminal,
                intent.proof,
                intent.generation,
                CloseOutcome::Unreachable("reply lost".into()),
            ));
            let question = app.terminal_close.as_ref().expect("Close asks");
            assert!(question.unconfirmed);
            assert!(app.card_state(card).unwrap().existence.is_open());
            if confirm {
                drop(app.update(Message::ConfirmTerminalClose));
                drop(app.update(Message::CommitClose(card)));
                assert!(!app.card_state(card).unwrap().existence.is_open());
                let release = owed(&app, card).expect("its release is owed");
                assert!(!release.probe_only, "the person chose to stop it");
                assert!(release.allow_active);
            } else {
                drop(app.cancel_terminal_close());
                assert!(app.card_state(card).unwrap().existence.is_open());
                assert!(owed(&app, card).is_none(), "nothing is owed");
            }
        }
    }

    /// Someone who chose not to be asked about running terminals isn't
    /// asked about one Cagents can't reach either: Close closes the pane at
    /// once and owes a release that stops the terminal, whether its
    /// connection was lost before Close or the daemon couldn't be reached
    /// as it closed.
    #[test]
    fn a_close_not_to_ask_about_closes_a_terminal_it_cant_reach_at_once() {
        // The daemon couldn't be reached as it closed.
        let (mut app, card) = retry_close_fixture();
        app.settings.confirm_terminal_close = false;
        let proof = terminal_source(&app, card).continuity.live_proof().unwrap();
        app.uncertain_terminal_proofs.insert(card, proof.clone());
        drop(app.begin_card_close(card));
        let intent = app.terminal_close.as_ref().unwrap().clone();
        assert!(intent.probe_only && intent.pending);
        drop(app.terminal_close_finished(
            card,
            intent.terminal,
            intent.proof,
            intent.generation,
            CloseOutcome::Unreachable("reply lost".into()),
        ));
        assert!(app.terminal_close.is_none(), "nothing is asked");
        drop(app.update(Message::CommitClose(card)));
        assert!(!app.card_state(card).unwrap().existence.is_open());
        let release = owed(&app, card).expect("its release is owed");
        assert!(release.allow_active && !release.probe_only, "it stops it");

        // Its connection was lost before Close, with no live proof.
        let (mut app, card) = retry_close_fixture();
        app.settings.confirm_terminal_close = false;
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!()
        };
        session.continuity = TerminalContinuity::Failed {
            typed_error: crate::model::RuntimeError {
                code: "connection-lost".into(),
                message: "the connection to its daemon was lost".into(),
            },
            retryable: true,
        };
        app.uncertain_terminal_proofs.insert(card, proof);
        drop(app.begin_card_close(card));
        assert!(app.terminal_close.is_none(), "nothing is asked");
        assert!(app.terminal_close_dialog().is_none());
        drop(app.update(Message::CommitClose(card)));
        assert!(!app.card_state(card).unwrap().existence.is_open());
        let release = owed(&app, card).expect("its release is owed");
        assert!(release.allow_active && !release.probe_only);
        assert_eq!(app.terminal_release_in_flight(), Some(card), "at once");
    }

    /// A close confirmed after the daemon couldn't be reached waits before
    /// asking it again while it still can't be, and asks at once if it
    /// answers again by the time the person confirms.
    #[test]
    fn a_confirmed_unreachable_close_asks_at_once_once_the_daemon_answers() {
        for unavailable in [true, false] {
            let (mut app, card) = retry_close_fixture();
            if unavailable {
                app.daemon_health_ui.health = crate::daemon_health::State::Unreachable {
                    since: std::time::SystemTime::UNIX_EPOCH,
                };
            }
            drop(app.begin_card_close(card));
            let intent = app.terminal_close.as_ref().unwrap().clone();
            drop(app.terminal_close_finished(
                card,
                intent.terminal,
                intent.proof,
                intent.generation,
                CloseOutcome::Unreachable("reply lost".into()),
            ));
            assert!(app.terminal_close.as_ref().unwrap().unconfirmed);
            drop(app.update(Message::ConfirmTerminalClose));
            drop(app.update(Message::CommitClose(card)));
            assert!(owed(&app, card).is_some());
            assert_eq!(
                app.terminal_release_in_flight(),
                (!unavailable).then_some(card),
                "unavailable: {unavailable}"
            );
        }
    }

    /// Confirming the question about a terminal Cagents couldn't reach
    /// closes nothing once the pane holds another terminal: the person was
    /// asked about the one before, and the dialog says so.
    #[test]
    fn confirming_an_unconfirmed_close_of_a_changed_terminal_closes_nothing() {
        let (mut app, card) = retry_close_fixture();
        drop(app.begin_card_close(card));
        let intent = app.terminal_close.as_ref().unwrap().clone();
        drop(app.terminal_close_finished(
            card,
            intent.terminal,
            intent.proof,
            intent.generation,
            CloseOutcome::Unreachable("reply lost".into()),
        ));
        assert!(app.terminal_close.as_ref().unwrap().unconfirmed);
        let CardKind::Terminal(source) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!()
        };
        source.id = TerminalId::new();
        drop(app.update(Message::ConfirmTerminalClose));
        let report = app.terminal_close.as_ref().expect("the dialog stays");
        assert!(!report.unconfirmed);
        assert_eq!(
            report.detail.as_deref(),
            Some(super::TERMINAL_CHANGED_NOTHING_CLOSED)
        );
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(owed(&app, card).is_none(), "nothing is owed");
        // Confirming the report does nothing more.
        drop(app.update(Message::ConfirmTerminalClose));
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(owed(&app, card).is_none());
    }

    /// A confirmed close of an ended shared terminal whose receipt names
    /// another source than the removal captured still closes the pane,
    /// without saying it was kept.
    #[test]
    fn a_pane_closing_despite_a_refused_receipt_isnt_said_to_be_kept() {
        let (mut app, card, _) = channel_close_fixture();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("host"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        };
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!()
        };
        session.continuity = TerminalContinuity::Exited {
            last_exit: crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            },
        };
        let session = session.clone();
        drop(app.ask_completed_terminal_close(card, session, proof.clone(), None));
        drop(app.update(Message::ConfirmTerminalClose));
        let intent = app.terminal_close.as_ref().unwrap().clone();
        assert!(intent.pending && intent.allow_active);
        let mut receipt = app.terminal_cleanup_authority(card).receipt(
            crate::workspace_model::views::TerminalRemovalBasis::Absent {
                owner: proof,
                latest_worker: None,
                history_epoch: 0,
            },
        );
        receipt.capture.as_mut().unwrap().model_sequence += 1;
        drop(app.terminal_close_finished(
            card,
            intent.terminal,
            intent.proof,
            intent.generation,
            CloseOutcome::ClosedWithBasis(receipt),
        ));
        assert!(app.terminal_close.is_none());
        drop(app.update(Message::CommitClose(card)));
        assert!(!app.card_state(card).unwrap().existence.is_open());
        assert!(
            app.status
                .as_ref()
                .is_none_or(|notice| notice.message != super::super::shared_views::PANE_KEPT),
            "{:?}",
            app.status
        );
    }

    /// Only a release that may stop its terminal follows it to the daemon
    /// that adopted it: not one that may only prove it gone, nor one whose
    /// person chose to leave processes running.
    #[test]
    fn only_a_release_that_may_stop_its_terminal_follows_its_adoption() {
        let (mut app, card) = retry_close_fixture();
        app.settings.confirm_terminal_close = false;
        drop(app.begin_card_close(card));
        let intent = app.terminal_close.as_ref().unwrap().clone();
        let mut release = app.owed_release_for(&intent);
        release.probe_only = false;
        assert!(super::may_follow_adoption(&release));
        release.probe_only = true;
        assert!(!super::may_follow_adoption(&release));
        release.probe_only = false;
        release.leave = vec![UnreadableProcess::fixture(7, 70, "ssh-agent")];
        assert!(!super::may_follow_adoption(&release));
    }

    /// A close beside processes the person chose to leave running never
    /// releases a terminal the daemon hosts, in the foreground or as a
    /// release owed after its pane is gone: it only proves it gone.
    #[test]
    fn leaving_processes_running_never_releases_a_hosted_terminal() {
        use super::super::shared_views::TerminalCleanupAuthority;
        let basis = crate::workspace_model::views::TerminalRemovalBasis::Worker {
            owner: HostSessionProof {
                host_session_id: HostSessionId::new("host"),
                boot_id: BootId::new("boot"),
                host_incarnation: HostIncarnation::new("incarnation"),
            },
            instance: uuid::Uuid::new_v4(),
        };
        let authority = TerminalCleanupAuthority::Local;
        assert!(super::may_release_hosted(&[], &authority, &basis));
        let leave = [UnreadableProcess::fixture(7, 70, "ssh-agent")];
        assert!(!super::may_release_hosted(&leave, &authority, &basis));
    }

    /// A release follows its terminal's adoption by a restarted daemon only
    /// when this window alone showed it, or no window shows it any more: a
    /// shared terminal's adopted source is left to the windows that show it.
    #[test]
    fn only_a_terminal_this_window_alone_showed_is_followed_to_its_adoption() {
        use super::super::shared_views::TerminalCleanupAuthority;
        use super::super::terminal_release::Shown;
        let proof = |incarnation: &str| HostSessionProof {
            host_session_id: HostSessionId::new("host"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new(incarnation),
        };
        let (saved, adopted) = (proof("before"), proof("after"));
        let local = TerminalCleanupAuthority::Local;
        let shared = TerminalCleanupAuthority::Shared {
            basis: Some(
                crate::workspace_model::views::TerminalRemovalBasis::Worker {
                    owner: saved.clone(),
                    instance: uuid::Uuid::new_v4(),
                },
            ),
            capture: None,
        };
        let follows = |authority: &TerminalCleanupAuthority,
                       adopted: Option<HostSessionProof>,
                       shown: Shown| {
            super::proof_after_adoption(authority, saved.clone(), adopted, shown)
        };
        for shown in [Shown::Elsewhere, Shown::RemovalOnItsWay, Shown::Nowhere] {
            assert_eq!(
                follows(&local, None, shown).ok(),
                Some((saved.clone(), local.clone()))
            );
            assert_eq!(
                follows(&shared, None, shown).ok(),
                Some((saved.clone(), shared.clone()))
            );
            assert_eq!(
                follows(&local, Some(adopted.clone()), shown).ok(),
                Some((adopted.clone(), local.clone()))
            );
        }
        assert!(
            matches!(
                follows(&shared, Some(adopted.clone()), Shown::Elsewhere),
                Err(Shown::Elsewhere)
            ),
            "the windows that show it hold it"
        );
        assert!(
            matches!(
                follows(&shared, Some(adopted.clone()), Shown::RemovalOnItsWay),
                Err(Shown::RemovalOnItsWay)
            ),
            "waits for its removal to go"
        );
        assert_eq!(
            follows(&shared, Some(adopted.clone()), Shown::Nowhere).ok(),
            Some((adopted, local)),
            "no window shows it any more: it is this window's to release"
        );
    }

    /// A release whose terminal couldn't be proved gone waits quietly only
    /// while it still runs and may only be proved gone, or while the daemon
    /// is away; one this window can never prove gone can't be made here;
    /// anything else is told of.
    #[test]
    fn a_kept_release_is_quiet_only_while_its_terminal_runs_or_the_daemon_is_away() {
        use super::super::terminal_release::ReleaseOutcome;
        let quiet = |outcome: ReleaseOutcome| match outcome {
            ReleaseOutcome::NotYet { quiet, .. } => Some(quiet),
            _ => None,
        };
        let kept = |reason: &str| KeptPane::from(reason);
        for still_runs in [
            crate::close_proof::STILL_HOSTED,
            crate::close_proof::CONTINUED,
        ] {
            assert_eq!(
                quiet(super::kept_release_outcome(kept(still_runs), true)),
                Some(true)
            );
            assert_eq!(
                quiet(super::kept_release_outcome(kept(still_runs), false)),
                Some(false)
            );
        }
        for probe_only in [true, false] {
            assert_eq!(
                quiet(super::kept_release_outcome(
                    kept(crate::close_proof::UNREACHABLE),
                    probe_only
                )),
                Some(true)
            );
            assert_eq!(
                quiet(super::kept_release_outcome(
                    kept("Cagents needs an update to reach this device's daemon."),
                    probe_only
                )),
                Some(false)
            );
            use super::super::daemon_recovery::{CANT_PROVE_HERE, OTHER_DEVICE_PROOF, Unprovable};
            for (reason, unprovable) in [
                (CANT_PROVE_HERE, Unprovable::Here),
                (OTHER_DEVICE_PROOF, Unprovable::OnAnotherComputer),
            ] {
                assert!(matches!(
                    super::kept_release_outcome(kept(reason), probe_only),
                    ReleaseOutcome::Unprovable(found) if found == unprovable
                ));
            }
        }
        // Processes it can't read are in the way, not the terminal running.
        let mut unreadable = kept(crate::close_proof::STILL_HOSTED);
        unreadable.unreadable = vec![UnreadableProcess::fixture(7, 70, "ssh-agent")];
        assert_eq!(
            quiet(super::kept_release_outcome(unreadable, true)),
            Some(false)
        );
    }

    /// A release that couldn't be asked for is quiet only while the daemon
    /// is away; one that fails while the daemon answers is told of.
    #[test]
    fn an_unreachable_release_is_quiet_only_while_the_daemon_is_away() {
        use super::super::terminal_release::ReleaseOutcome;
        assert!(matches!(
            super::unreachable_release_outcome("gone".into(), false),
            ReleaseOutcome::NotYet { quiet: true, .. }
        ));
        assert!(matches!(
            super::unreachable_release_outcome("refused".into(), true),
            ReleaseOutcome::NotYet { quiet: false, .. }
        ));
    }

    /// The adopted proof of a release's terminal is the live one the
    /// answering daemon hosts it under, and only that.
    #[test]
    fn a_terminal_adopted_after_a_daemon_restart_is_released_under_its_new_proof() {
        let app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let mut source = terminal_source(&app, card);
        let current = HostSessionProof {
            host_session_id: HostSessionId::new("host"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("next"),
        };
        source.continuity = TerminalContinuity::Live {
            host_session_id: current.host_session_id.clone(),
            boot_id: current.boot_id.clone(),
            host_incarnation: current.host_incarnation.clone(),
        };
        let mut descriptor = crate::terminal::ipc::TerminalDescriptor::relaunchable(
            source.id,
            source.launch.clone(),
            source.transcript_path.clone(),
        );
        descriptor.session = source.clone();
        let listed = [descriptor];
        assert_eq!(
            super::adopted_proof(&listed, &source, &current),
            Some(current.clone())
        );
        let unlisted = TerminalSession {
            id: TerminalId::new(),
            ..source.clone()
        };
        assert_eq!(
            super::adopted_proof(&listed, &unlisted, &current),
            None,
            "not hosted"
        );
        let mut relaunched = source.clone();
        relaunched.launch.program = "elsewhere".into();
        assert_eq!(
            super::adopted_proof(&listed, &relaunched, &current),
            None,
            "another terminal listed under its ID"
        );
        let mut succeeded = source.clone();
        succeeded.predecessor = Some(TerminalId::new());
        assert_eq!(
            super::adopted_proof(&listed, &succeeded, &current),
            None,
            "a different lineage under its ID"
        );
        let other = HostSessionProof {
            host_incarnation: HostIncarnation::new("other"),
            ..current.clone()
        };
        assert_eq!(
            super::adopted_proof(&listed, &source, &other),
            None,
            "hosted by another daemon than the one answering"
        );
    }

    /// A terminal whose connection was lost with no live proof is asked
    /// about before the daemon is. Confirmed, its release is asked for at
    /// once, not after the wait a failed ask would earn.
    #[test]
    fn a_confirmed_close_never_asked_of_the_daemon_releases_at_once() {
        let (mut app, card) = retry_close_fixture();
        let proof = terminal_source(&app, card).continuity.live_proof().unwrap();
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!()
        };
        session.continuity = TerminalContinuity::Failed {
            typed_error: crate::model::RuntimeError {
                code: "connection-lost".into(),
                message: "the connection to its daemon was lost".into(),
            },
            retryable: true,
        };
        app.uncertain_terminal_proofs.insert(card, proof);
        drop(app.begin_card_close(card));
        let question = app.terminal_close.as_ref().expect("Close asks first");
        assert!(question.unconfirmed && !question.pending);
        assert!(app.terminal_close_attempts.is_empty(), "nothing was sent");
        drop(app.update(Message::ConfirmTerminalClose));
        drop(app.update(Message::CommitClose(card)));
        assert!(!app.card_state(card).unwrap().existence.is_open());
        let release = owed(&app, card).expect("its release is owed");
        assert!(release.allow_active && !release.probe_only);
        assert_eq!(
            app.terminal_release_in_flight(),
            Some(card),
            "asked for at once"
        );
    }

    /// A shared terminal this window may only prove gone says so when the
    /// daemon can't be reached: closing leaves it to the windows that show
    /// it, rather than promising to stop it.
    #[test]
    fn the_question_for_a_terminal_only_proved_gone_says_it_keeps_running() {
        let (mut app, card) = retry_close_fixture();
        drop(app.begin_card_close(card));
        let intent = app.terminal_close.as_mut().unwrap();
        intent.pending = false;
        intent.unconfirmed = true;
        intent.leaves_running = true;
        assert_eq!(intent.body(), super::UNCONFIRMED_SHARED_CLOSE);
        intent.leaves_running = false;
        assert_eq!(intent.body(), super::UNCONFIRMED_CLOSE);
        // Nor does one the person chose to leave processes running beside.
        intent.leave = vec![UnreadableProcess::fixture(7, 70, "ssh-agent")];
        assert_eq!(intent.body(), super::UNCONFIRMED_LEAVING_CLOSE);
    }

    /// The daemon refusing a close as changed means another window runs
    /// the terminal only for a pane another window may show. A pane only
    /// this window shows has no one to leave it to: it stays, says why, and
    /// nothing is owed for it.
    #[test]
    fn a_source_refusal_of_a_pane_only_this_window_shows_keeps_it() {
        let (mut app, card) = retry_close_fixture();
        assert!(!app.source_changed_elsewhere(card));
        drop(app.begin_card_close(card));
        let intent = app.terminal_close.as_ref().unwrap().clone();
        drop(app.terminal_close_finished(
            card,
            intent.terminal,
            intent.proof,
            intent.generation,
            CloseOutcome::SourceChanged,
        ));
        let report = app.terminal_close.as_ref().expect("it says why");
        assert_eq!(report.detail.as_deref(), Some(super::TERMINAL_CHANGED));
        assert!(app.terminal_close_attempts.is_empty());
        assert!(!app.closes_here_only(card));
        assert!(!app.closed_terminal_cards.contains(&card));
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(owed(&app, card).is_none(), "nothing is owed for it");

        // An ended terminal's release refused as changed keeps its pane too.
        let (mut app, card) = retry_close_fixture();
        app.settings.confirm_terminal_close = false;
        app.retire_ended_terminal(card, 0, None, false);
        app.cards.insert(card, CardRuntime::Completed);
        let session = terminal_source(&app, card);
        drop(app.update(Message::CloseCard(card)));
        assert_eq!(app.completed_release, Some(card));
        drop(app.update(Message::CompletedTerminalClosed {
            card,
            session: Box::new(session),
            allow_active: true,
            result: Ok(Box::new(CompletedCloseOutcome::SourceChanged)),
        }));
        assert!(!app.workspace.is_hidden(card), "it is back");
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(!app.closes_here_only(card));
        assert!(owed(&app, card).is_none());
        assert!(
            app.notices
                .entries
                .iter()
                .any(|entry| entry.notice.message == super::TERMINAL_CHANGED),
            "it says why"
        );
    }

    fn terminal_source(app: &Cagents, card: CardId) -> TerminalSession {
        let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
            unreachable!();
        };
        session.clone()
    }

    fn queued_terminal(app: &mut Cagents, like: CardId) -> CardId {
        let mut state = super::super::tests::terminal_card_state();
        let card = state.id;
        let mut session = terminal_source(app, like);
        session.id = TerminalId::new();
        state.kind = CardKind::Terminal(session);
        Arc::make_mut(&mut app.durable).cards.push(state);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        card
    }

    /// Queued panes show that their close is being checked, so one that is
    /// turned away can't be allowed to hold up the rest.
    #[test]
    fn a_pane_that_refuses_its_turn_does_not_strand_the_queue() {
        let (mut app, first) = retry_close_fixture();
        let moving = queued_terminal(&mut app, first);
        let next = queued_terminal(&mut app, first);
        app.mark_pane_moving(moving);
        app.queue_card_close(moving, true);
        app.queue_card_close(next, true);
        drop(app.next_queued_card_close());
        assert!(!app.terminal_close_in_progress(moving));
        assert!(!app.pane_close_owned(moving));
        assert!(app.pane_close_owned(next), "the next pane got its turn");
        assert!(app.queued_card_closes.is_empty());
        assert!(
            app.status
                .as_ref()
                .is_some_and(|notice| notice.message.starts_with("A pane was kept"))
        );
    }

    /// Not every owner reports back: a retained chat's close can fail, or find
    /// its session changed, with nothing to tell the queue.
    #[test]
    fn a_turn_abandoned_without_settling_still_advances_the_queue() {
        let (mut app, first) = retry_close_fixture();
        let turn = queued_terminal(&mut app, first);
        let behind = queued_terminal(&mut app, first);
        app.queue_card_close(turn, true);
        app.queue_card_close(behind, true);
        drop(app.next_queued_card_close());
        assert!(app.terminal_close_pending(turn));

        drop(app.update(Message::DismissStatus));
        assert_eq!(app.queued_card_closes.len(), 1, "its owner still has it");

        app.terminal_close = None;
        drop(app.update(Message::DismissStatus));
        assert!(app.queued_card_closes.is_empty());
        assert!(app.terminal_close_pending(behind));
    }

    /// The exit report can reach the app before the daemon's answer does. By the
    /// time the removal commits the pane is gone, and nothing about it may still
    /// count as a close the queue has to wait for.
    #[test]
    fn a_live_pane_closed_on_its_turn_hands_the_queue_on_when_its_exit_won_the_race() {
        let (mut app, first) = retry_close_fixture();
        let turn = queued_terminal(&mut app, first);
        let behind = queued_terminal(&mut app, first);
        app.queue_card_close(turn, true);
        app.queue_card_close(behind, true);
        drop(app.next_queued_card_close());
        let intent = app.terminal_close.clone().expect("the turn is running");
        assert_eq!(intent.card, turn);

        app.retire_ended_terminal(turn, 0, None, true);
        drop(app.update(Message::TerminalCloseFinished {
            card: turn,
            terminal: intent.terminal,
            proof: intent.proof.clone(),
            generation: intent.generation,
            outcome: Box::new(CloseOutcome::Closed),
        }));
        drop(app.update(Message::CommitClose(turn)));

        assert!(!app.card_state(turn).unwrap().existence.is_open());
        assert!(!app.pane_close_owned(turn));
        assert!(
            !app.terminal_close_attempts.contains(&intent.terminal),
            "a settled close leaves no fence behind"
        );
        assert_eq!(
            app.terminal_close.as_ref().map(|intent| intent.card),
            Some(behind),
            "the pane behind it gets its turn"
        );
    }

    /// Between the daemon's answer and the commit there is nothing left to ask.
    /// A second request could only come back about a pane already gone.
    #[test]
    fn a_second_close_while_the_removal_commits_asks_the_daemon_nothing() {
        let (mut app, first) = retry_close_fixture();
        drop(app.update(Message::CloseCard(first)));
        let intent = app.terminal_close.clone().expect("the close is running");
        drop(app.update(Message::TerminalCloseFinished {
            card: first,
            terminal: intent.terminal,
            proof: intent.proof,
            generation: intent.generation,
            outcome: Box::new(CloseOutcome::Closed),
        }));
        assert!(app.terminal_close.is_none());
        drop(app.update(Message::CloseCard(first)));
        assert!(app.terminal_close.is_none(), "no second request");
        drop(app.update(Message::CommitClose(first)));
        assert!(!app.card_state(first).unwrap().existence.is_open());
    }

    /// Pressing Close again on a pane whose close is running starts nothing, and
    /// leaves that close as it was.
    #[test]
    fn a_second_close_while_its_own_close_runs_starts_nothing() {
        let (mut app, card) = retry_close_fixture();
        drop(app.update(Message::CloseCard(card)));
        let running = app.terminal_close.clone().expect("the close is running");
        assert_eq!(app.close_card_as(card, false, false).units(), 0);
        let after = app.terminal_close.clone().expect("the close still runs");
        assert_eq!(after.generation, running.generation);
        assert_eq!(after.pending, running.pending);
    }

    /// The same for an ended terminal, which is released rather than closed.
    #[test]
    fn a_second_close_while_its_own_release_runs_starts_nothing() {
        let (mut app, card) = retry_close_fixture();
        app.retire_ended_terminal(card, 0, None, false);
        app.cards.insert(card, CardRuntime::Completed);
        assert!(app.close_card_as(card, false, false).units() > 0);
        assert_eq!(app.completed_release, Some(card));
        assert_eq!(app.close_card_as(card, false, false).units(), 0);
    }

    /// A pane the daemon has closed but the workspace wouldn't remove is still
    /// there, so its Close and Retry have to keep working.
    #[test]
    fn a_pane_refused_after_its_terminal_closed_can_be_closed_again() {
        let (mut app, first) = retry_close_fixture();
        let holder = queued_terminal(&mut app, first);
        drop(app.update(Message::CloseCard(first)));
        let intent = app.terminal_close.clone().expect("the close is running");
        let _ = app.workspace.request_close(holder).unwrap();

        app.retire_ended_terminal(first, 0, None, true);
        drop(app.update(Message::TerminalCloseFinished {
            card: first,
            terminal: intent.terminal,
            proof: intent.proof,
            generation: intent.generation,
            outcome: Box::new(CloseOutcome::Closed),
        }));
        assert!(app.card_state(first).unwrap().existence.is_open());
        let _ = app.workspace.cancel_close(holder);

        assert!(!app.pane_close_owned(first));
        drop(app.update(Message::CloseCard(first)));
        assert!(
            app.pane_close_owned(first),
            "Close runs again instead of doing nothing"
        );
    }

    /// Whether `card` is in sight: taking room in the strip and mounted.
    fn in_sight(app: &Cagents, card: CardId) -> bool {
        app.workspace
            .geometry()
            .card(card)
            .is_some_and(|geometry| geometry.width() > 0.0)
            && app
                .workspace
                .visibility(card)
                .is_some_and(crate::workspace::VisibilityClass::is_mounted)
    }

    /// The app's own fixture of a pane whose close won't stop to ask.
    fn closing_unasked() -> (Cagents, CardId) {
        let (mut app, card) = retry_close_fixture();
        app.settings.confirm_terminal_close = false;
        (app, card)
    }

    /// Closing a terminal pane that won't stop to ask takes it away before
    /// the daemon has answered, and reserves nothing while it waits; the pane
    /// and its terminal are removed for good only once the daemon has
    /// answered.
    #[test]
    fn a_closed_terminal_pane_leaves_before_the_daemon_answers() {
        let (mut app, card) = closing_unasked();
        let neighbour = queued_terminal(&mut app, card);
        drop(app.update(Message::FocusCard(card)));
        assert!(in_sight(&app, card));

        drop(app.update(Message::CloseCard(card)));
        let intent = app.terminal_close.clone().expect("the close is running");
        assert!(intent.pending, "the daemon has not answered");
        assert!(!in_sight(&app, card), "the pane has gone");
        assert_eq!(
            app.workspace.pending_close(),
            None,
            "waiting holds no removal another pane needs"
        );
        let next = app
            .workspace
            .focused()
            .expect("another pane has the keyboard");
        assert_ne!(next, card, "with the keyboard");
        assert_eq!(app.durable.focused, Some(next), "saved with it");
        assert!(in_sight(&app, next));
        assert!(in_sight(&app, neighbour));
        assert!(
            app.card_state(card).unwrap().existence.is_open(),
            "nothing is removed until the daemon answers"
        );
        assert!(!app.terminal_close_dialog_visible());

        drop(app.update(Message::TerminalCloseFinished {
            card,
            terminal: intent.terminal,
            proof: intent.proof,
            generation: intent.generation,
            outcome: Box::new(CloseOutcome::Closed),
        }));
        drop(app.update(Message::CommitClose(card)));
        assert!(!app.card_state(card).unwrap().existence.is_open());
        assert!(app.workspace.card(card).is_none());
        assert!(app.hidden_closes.is_empty());
        assert_eq!(app.workspace.focused(), Some(next));
        assert!(
            app.notices.entries.is_empty() && app.status.is_none(),
            "a close is not news"
        );
    }

    /// A close that may stop to ask whether to end what still runs keeps its
    /// pane in sight until the daemon answers, so an active terminal never
    /// vanishes and comes back with the question (#2068).
    #[test]
    fn a_terminal_close_that_may_ask_keeps_its_pane_until_the_daemon_answers() {
        let (mut app, card) = retry_close_fixture();
        assert!(app.asks(QUESTION));
        let _neighbour = queued_terminal(&mut app, card);
        drop(app.update(Message::FocusCard(card)));
        drop(app.update(Message::CloseCard(card)));
        let intent = app.terminal_close.clone().expect("the close is running");
        assert!(intent.pending);
        assert!(in_sight(&app, card), "the pane stays while it may ask");
        assert_eq!(app.workspace.focused(), Some(card));

        drop(app.update(Message::TerminalCloseFinished {
            card,
            terminal: intent.terminal,
            proof: intent.proof,
            generation: intent.generation,
            outcome: Box::new(CloseOutcome::Active),
        }));
        assert!(in_sight(&app, card));
        assert!(app.terminal_close_dialog_visible(), "it asks");
        assert_eq!(
            app.terminal_close.as_ref().unwrap().restore_card,
            Some(card)
        );
    }

    /// A close that won't ask but finds its terminal changed, or kept by
    /// processes it couldn't read, brings the pane back where it was, with
    /// the keyboard, and the dialog that says what happened and what can be
    /// done.
    #[test]
    fn a_terminal_close_that_finds_its_terminal_changed_or_unreadable_brings_its_pane_back() {
        let outcomes: [fn() -> CloseOutcome; 2] = [
            || CloseOutcome::Stale,
            || {
                CloseOutcome::Kept(KeptPane {
                    reason: "a process could not be read".into(),
                    unreadable: vec![UnreadableProcess::fixture(42, 100, "ssh-agent")],
                })
            },
        ];
        for outcome in outcomes {
            let (mut app, card) = closing_unasked();
            let neighbour = queued_terminal(&mut app, card);
            drop(app.update(Message::FocusCard(card)));
            drop(app.update(Message::CloseCard(card)));
            let intent = app.terminal_close.clone().expect("the close is running");
            assert!(!in_sight(&app, card));

            let outcome = outcome();
            let label = format!("{outcome:?}");
            drop(app.update(Message::TerminalCloseFinished {
                card,
                terminal: intent.terminal,
                proof: intent.proof,
                generation: intent.generation,
                outcome: Box::new(outcome),
            }));
            assert!(in_sight(&app, card), "{label}: the pane is back");
            assert_eq!(app.workspace.pending_close(), None, "{label}");
            assert!(app.hidden_closes.is_empty(), "{label}");
            assert_eq!(app.workspace.focused(), Some(card), "{label}");
            assert!(app.terminal_close_dialog_visible(), "{label}: it says why");
            assert!(app.card_state(card).unwrap().existence.is_open(), "{label}");
            assert!(app.workspace.card(neighbour).is_some(), "{label}");
            assert_eq!(
                app.terminal_close.as_ref().unwrap().restore_card,
                Some(card),
                "{label}: dismissing the dialog returns to the pane"
            );
        }
    }

    /// A close that won't ask but the daemon couldn't finish, as when it
    /// can't be reached or can't yet say the terminal is gone, still closes
    /// the pane. The release is owed with the workspace, under the authority
    /// and consent the close had, and nothing is sent again meanwhile.
    #[test]
    fn an_unasked_close_the_daemon_cannot_finish_closes_and_owes_its_release() {
        let outcomes: [fn() -> CloseOutcome; 2] = [
            || CloseOutcome::Unreachable("reply lost".into()),
            || {
                CloseOutcome::Kept(KeptPane {
                    reason: "the daemon couldn't say yet".into(),
                    unreadable: Vec::new(),
                })
            },
        ];
        for outcome in outcomes {
            let (mut app, card) = closing_unasked();
            let neighbour = queued_terminal(&mut app, card);
            drop(app.update(Message::FocusCard(card)));
            drop(app.update(Message::CloseCard(card)));
            let intent = app.terminal_close.clone().expect("the close is running");
            let source = terminal_source(&app, card);

            let outcome = outcome();
            let label = format!("{outcome:?}");
            drop(app.update(Message::TerminalCloseFinished {
                card,
                terminal: intent.terminal,
                proof: intent.proof.clone(),
                generation: intent.generation,
                outcome: Box::new(outcome),
            }));
            assert!(!in_sight(&app, card), "{label}: the pane stays gone");
            assert!(!app.terminal_close_dialog_visible(), "{label}");
            assert!(app.terminal_close.is_none(), "{label}");
            assert!(app.terminal_close_attempts.is_empty(), "{label}");
            assert!(owed(&app, card).is_none(), "{label}: owed once it is gone");
            drop(app.update(Message::CommitClose(card)));
            assert!(
                !app.card_state(card).unwrap().existence.is_open(),
                "{label}"
            );
            assert!(app.workspace.card(neighbour).is_some(), "{label}");
            let release = owed(&app, card).expect("its release is owed");
            assert_eq!(release.source, source, "{label}");
            assert_eq!(release.proof.as_ref(), Some(&intent.proof), "{label}");
            assert_eq!(
                release.authority,
                Some(super::super::shared_views::TerminalCleanupAuthority::Local),
                "{label}"
            );
            assert!(release.allow_active, "{label}");
            assert!(!release.probe_only, "{label}");
            assert_eq!(
                app.terminal_release_in_flight(),
                None,
                "{label}: it is asked for again after a while, not at once"
            );
        }
    }

    /// A close given up some other way, with nothing left to answer for it,
    /// still brings its pane back.
    #[test]
    fn a_pane_hidden_for_a_close_that_was_dropped_comes_back() {
        let (mut app, card) = closing_unasked();
        let _neighbour = queued_terminal(&mut app, card);
        drop(app.update(Message::FocusCard(card)));
        drop(app.update(Message::CloseCard(card)));
        assert!(!in_sight(&app, card));
        app.terminal_close = None;
        drop(app.update(Message::DismissStatus));
        assert!(in_sight(&app, card));
        assert!(app.hidden_closes.is_empty());
        assert_eq!(app.workspace.focused(), Some(card));
    }

    /// An ended terminal's pane goes at once too when its release won't ask,
    /// and stays gone if the release fails, which is then owed; one that may
    /// ask stays.
    #[test]
    fn an_ended_terminal_pane_leaves_before_its_release_is_confirmed() {
        for released in [true, false] {
            let (mut app, card) = closing_unasked();
            let neighbour = queued_terminal(&mut app, card);
            drop(app.update(Message::FocusCard(card)));
            app.retire_ended_terminal(card, 0, None, true);
            drop(app.update(Message::CloseCard(card)));
            assert_eq!(app.completed_release, Some(card));
            assert!(!in_sight(&app, card), "the pane has gone");
            assert_ne!(app.workspace.focused(), Some(card));
            assert!(in_sight(&app, neighbour));

            let session = terminal_source(&app, card);
            drop(app.update(Message::CompletedTerminalClosed {
                card,
                session: Box::new(session.clone()),
                allow_active: true,
                result: if released {
                    Ok(Box::new(CompletedCloseOutcome::Closed))
                } else {
                    Err("the daemon went away".into())
                },
            }));
            assert!(!in_sight(&app, card), "the pane stays gone");
            drop(app.update(Message::CommitClose(card)));
            assert!(!app.card_state(card).unwrap().existence.is_open());
            assert!(app.workspace.card(card).is_none());
            assert_ne!(app.workspace.focused(), Some(card));
            if released {
                assert!(owed(&app, card).is_none());
            } else {
                let release = owed(&app, card).expect("its release is owed");
                assert_eq!(release.source, session);
                assert_eq!(release.proof, None, "an ended terminal is released");
                assert!(release.allow_active);
                assert!(
                    app.notices.entries.is_empty() && app.status.is_none(),
                    "a release owed is not news"
                );
            }
        }

        let (mut app, card) = retry_close_fixture();
        let _neighbour = queued_terminal(&mut app, card);
        drop(app.update(Message::FocusCard(card)));
        app.retire_ended_terminal(card, 0, None, true);
        drop(app.update(Message::CloseCard(card)));
        assert_eq!(app.completed_release, Some(card));
        assert!(
            in_sight(&app, card),
            "a release that may ask keeps its pane"
        );
    }

    /// A chat closed while a terminal's close waits on the daemon leaves at
    /// once: the hidden terminal holds no removal the chat has to wait for.
    /// The terminal's own close still finishes afterwards.
    #[test]
    fn a_chat_closed_while_a_terminal_closes_leaves_at_once() {
        let (mut app, terminal) = closing_unasked();
        // In the terminal's own strip.
        let directory = terminal_source(&app, terminal).launch.working_directory;
        let chat = crate::app::chat_ui::tests::live_chat_in(
            &mut app,
            crate::agent::Provider::Codex,
            &directory,
            Some("thread-beside-a-closing-terminal"),
        );
        assert!(
            app.workspace.order().any(|id| id == chat),
            "beside the terminal"
        );
        drop(app.update(Message::FocusCard(terminal)));
        assert!(in_sight(&app, terminal));
        drop(app.update(Message::CloseCard(terminal)));
        let intent = app.terminal_close.clone().expect("the close is running");
        assert!(intent.pending);
        assert!(!in_sight(&app, terminal));

        drop(app.update(Message::CloseCard(chat)));
        assert!(app.workspace.card(chat).is_none(), "the chat left at once");
        assert!(!app.card_state(chat).unwrap().existence.is_open());
        assert!(
            !app.queued_card_closes.contains(chat),
            "nothing waits for the terminal"
        );
        assert!(!in_sight(&app, terminal), "the terminal is still hidden");
        assert!(app.workspace.is_hidden(terminal));

        drop(app.update(Message::TerminalCloseFinished {
            card: terminal,
            terminal: intent.terminal,
            proof: intent.proof,
            generation: intent.generation,
            outcome: Box::new(CloseOutcome::Closed),
        }));
        drop(app.update(Message::CommitClose(terminal)));
        assert!(app.workspace.card(terminal).is_none());
        assert!(!app.card_state(terminal).unwrap().existence.is_open());
        assert!(app.hidden_closes.is_empty());
    }

    /// A hidden pane whose terminal closes while another pane's removal holds
    /// the strip stays hidden, and is removed once that removal settles; it
    /// never comes back for a refusal of its own making. Once it holds the
    /// strip's removal itself, other panes wait for it as for any other.
    #[test]
    fn a_hidden_pane_whose_terminal_closed_waits_for_the_strip() {
        let (mut app, card) = closing_unasked();
        let other = queued_terminal(&mut app, card);
        drop(app.update(Message::FocusCard(card)));
        drop(app.update(Message::CloseCard(card)));
        let intent = app.terminal_close.clone().expect("the close is running");
        assert!(app.workspace.is_hidden(card));
        // Another removal takes the strip meanwhile.
        app.workspace.request_close(other).unwrap();

        drop(app.update(Message::TerminalCloseFinished {
            card,
            terminal: intent.terminal,
            proof: intent.proof,
            generation: intent.generation,
            outcome: Box::new(CloseOutcome::Closed),
        }));
        assert!(app.workspace.is_hidden(card), "it stays out of sight");
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(app.status.is_none(), "{:?}", app.status);

        let _ = app.workspace.cancel_close(other);
        drop(app.settle_close_queue());
        assert_eq!(
            app.workspace
                .pending_close()
                .map(|pending| pending.unmounting),
            Some(card),
            "its removal goes ahead once the strip is free"
        );
        assert!(
            app.another_close_under_way(other),
            "and is waited for like any other"
        );
        drop(app.update(Message::CommitClose(card)));
        assert!(app.workspace.card(card).is_none());
        assert!(!app.card_state(card).unwrap().existence.is_open());
        assert!(app.hidden_closes.is_empty());
    }

    /// A hidden pane whose close comes back with something to say waits for
    /// a dialog another pane opened meanwhile, so the two never open
    /// together; it comes back with its own once that one closes. That
    /// includes a close the daemon carried out on a terminal another window
    /// has since put in the pane, which keeps the pane and says so.
    #[test]
    fn a_hidden_pane_brings_its_report_back_after_another_dialog() {
        for replaced in [false, true] {
            let (mut app, card) = closing_unasked();
            let _other = queued_terminal(&mut app, card);
            drop(app.update(Message::FocusCard(card)));
            drop(app.update(Message::CloseCard(card)));
            let intent = app.terminal_close.clone().expect("the close is running");
            app.resume_ui.open = true;
            assert!(app.modal_is_open());
            let outcome = if replaced {
                if let Some(CardKind::Terminal(session)) =
                    app.card_state_mut(card).map(|state| &mut state.kind)
                {
                    session.id = TerminalId::new();
                }
                CloseOutcome::Closed
            } else {
                CloseOutcome::Stale
            };

            drop(app.update(Message::TerminalCloseFinished {
                card,
                terminal: intent.terminal,
                proof: intent.proof,
                generation: intent.generation,
                outcome: Box::new(outcome),
            }));
            assert!(
                app.workspace.is_hidden(card),
                "replaced={replaced}: it waits out of sight"
            );
            assert!(!app.terminal_close_dialog_visible(), "replaced={replaced}");

            let while_blocked = crate::app::terminal_output_tests::projections();
            drop(app.update(Message::ChatUi(chat_ui::Action::Tick)));
            assert_eq!(
                crate::app::terminal_output_tests::projections(),
                while_blocked
            );

            app.resume_ui.open = false;
            let before = crate::app::terminal_output_tests::projections();
            let message = if replaced {
                Message::Viewport {
                    generation: app.workspace_view_generation,
                    event: WorkspaceViewportEvent::Resized(900.0),
                }
            } else {
                Message::ChatUi(chat_ui::Action::Tick)
            };
            drop(app.update(message));
            assert_eq!(crate::app::terminal_output_tests::projections(), before + 1);
            assert!(
                !app.workspace.is_hidden(card),
                "replaced={replaced}: it is back"
            );
            assert!(
                app.terminal_close_dialog_visible(),
                "replaced={replaced}: with what happened"
            );
            assert!(app.held_close_answer.is_none(), "replaced={replaced}");
        }
    }

    /// A hidden pane whose close ended as asked has nothing to bring back, so
    /// it goes while another dialog is open rather than wait behind it. So
    /// does one the daemon couldn't answer: it closes, owing its release.
    #[test]
    fn a_hidden_pane_closed_as_asked_goes_beside_another_dialog() {
        for outcome in [
            CloseOutcome::Closed,
            CloseOutcome::Unreachable("reply lost".into()),
        ] {
            let (mut app, card) = closing_unasked();
            let _other = queued_terminal(&mut app, card);
            drop(app.update(Message::FocusCard(card)));
            drop(app.update(Message::CloseCard(card)));
            let intent = app.terminal_close.clone().expect("the close is running");
            app.resume_ui.open = true;
            let label = format!("{outcome:?}");
            drop(app.update(Message::TerminalCloseFinished {
                card,
                terminal: intent.terminal,
                proof: intent.proof,
                generation: intent.generation,
                outcome: Box::new(outcome),
            }));
            assert!(app.held_close_answer.is_none(), "{label}: nothing waits");
            assert!(app.terminal_close.is_none(), "{label}: the close is over");
            assert!(
                app.closed_terminal_cards.contains(&card),
                "{label}: and the pane goes"
            );
        }
    }

    /// A pane closed beside an active process, once the person confirmed it,
    /// leaves while its own dialog shows the close under way. A close that
    /// then finds its terminal changed brings it back with the report in that
    /// dialog at once: the dialog it is shown in is not one it waits behind.
    /// One the daemon couldn't answer stays closed, and owes its terminal the
    /// stop the person confirmed.
    #[test]
    fn a_confirmed_active_close_comes_back_only_when_its_terminal_changed() {
        for outcome in [
            CloseOutcome::Unreachable("reply lost".into()),
            CloseOutcome::Stale,
        ] {
            let (mut app, card) = retry_close_fixture();
            app.settings.confirm_terminal_close = true;
            let _other = queued_terminal(&mut app, card);
            drop(app.update(Message::FocusCard(card)));
            drop(app.update(Message::CloseCard(card)));
            let intent = app.terminal_close.clone().expect("the close is running");
            assert!(in_sight(&app, card), "it stays while the daemon checks");
            drop(app.update(Message::TerminalCloseFinished {
                card,
                terminal: intent.terminal,
                proof: intent.proof,
                generation: intent.generation,
                outcome: Box::new(CloseOutcome::Active),
            }));
            assert!(app.terminal_close_dialog_visible(), "it asks");

            drop(app.update(Message::ConfirmTerminalClose));
            let intent = app.terminal_close.clone().expect("the close is running");
            assert!(intent.pending);
            assert!(app.workspace.is_hidden(card), "{outcome:?}: it leaves");
            assert!(
                app.terminal_close_dialog_visible(),
                "with the close under way"
            );
            let unreachable = matches!(outcome, CloseOutcome::Unreachable(_));
            drop(app.update(Message::TerminalCloseFinished {
                card,
                terminal: intent.terminal,
                proof: intent.proof.clone(),
                generation: intent.generation,
                outcome: Box::new(outcome.clone()),
            }));
            drop(app.settle_close_queue());
            assert!(
                app.held_close_answer.is_none(),
                "{outcome:?}: nothing waits"
            );
            if unreachable {
                assert!(app.workspace.is_hidden(card), "{outcome:?}: it stays gone");
                assert!(app.terminal_close.is_none(), "{outcome:?}: nothing to say");
                assert!(!app.terminal_close_dialog_visible());
                drop(app.update(Message::CommitClose(card)));
                assert!(!app.card_state(card).unwrap().existence.is_open());
                let release = owed(&app, card).expect("its release is owed");
                assert_eq!(release.proof.as_ref(), Some(&intent.proof));
                assert!(release.allow_active, "as the person confirmed");
                assert!(!release.probe_only);
            } else {
                assert!(!app.workspace.is_hidden(card), "{outcome:?}: it is back");
                assert!(app.card_state(card).unwrap().existence.is_open());
                assert!(
                    app.terminal_close
                        .as_ref()
                        .is_some_and(|intent| !intent.pending && intent.detail.is_some()),
                    "{outcome:?}: with what happened"
                );
                assert!(owed(&app, card).is_none());
            }
        }
    }

    /// Nothing that leads to a pane reaches one hidden while it closes:
    /// Ctrl+Tab passes over it, and a request to focus it, from the sidebar
    /// or anywhere else, does nothing and says nothing.
    #[test]
    fn a_hidden_pane_is_not_a_place_to_go() {
        let (mut app, card) = closing_unasked();
        let other = queued_terminal(&mut app, card);
        let third = queued_terminal(&mut app, card);
        drop(app.update(Message::FocusCard(card)));
        drop(app.update(Message::FocusCard(other)));
        drop(app.update(Message::FocusCard(card)));
        drop(app.update(Message::CloseCard(card)));
        assert!(app.workspace.is_hidden(card));
        let focused = app.workspace.focused().unwrap();
        assert_ne!(focused, card);

        let ctrl_tab = keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Tab),
            modified_key: keyboard::Key::Named(keyboard::key::Named::Tab),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Tab),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::CTRL,
            text: None,
            repeat: false,
        };
        let mut reached = HashSet::new();
        for _ in 0..4 {
            drop(app.update(Message::KeyEvent {
                event: ctrl_tab.clone(),
                captured: false,
            }));
            let now = app.workspace.focused().unwrap();
            assert_ne!(now, card, "Ctrl+Tab passes over it");
            reached.insert(now);
        }
        assert_eq!(
            reached,
            HashSet::from([other, third]),
            "and every press still goes somewhere"
        );

        let before = app.workspace.focused();
        drop(app.update(Message::FocusCard(card)));
        assert_eq!(app.workspace.focused(), before);
        drop(app.update(Message::Sidebar(SidebarAction::OpenCard { card })));
        assert_eq!(app.workspace.focused(), before);
        assert!(
            app.status.is_none() && app.notices.entries.is_empty(),
            "nothing says a closed pane is pending removal"
        );

        // Shown another strip, as another worktree's, it is still closing and
        // still no place to go.
        let _ = app.workspace.remove_cards(&HashSet::from([card]));
        assert!(!app.workspace.is_hidden(card));
        let before = app.workspace.focused();
        drop(app.update(Message::Sidebar(SidebarAction::OpenCard { card })));
        drop(app.update(Message::FocusCard(card)));
        assert_eq!(app.workspace.focused(), before);
        assert!(
            app.status.is_none() && app.notices.entries.is_empty(),
            "{:?}",
            app.status
        );
    }

    /// A chat beside a closing terminal that is still starting is owed the
    /// keyboard the terminal gave up, until its input is drawn.
    #[test]
    fn a_hidden_terminal_owes_the_keyboard_to_a_chat_still_starting() {
        let (mut app, card) = closing_unasked();
        let directory = terminal_source(&app, card).launch.working_directory;
        let (chat, _) = crate::app::chat_ui::tests::starting_chat_in(
            &mut app,
            crate::agent::Provider::Codex,
            &directory,
        );
        drop(app.update(Message::FocusCard(card)));
        let order: Vec<_> = app.workspace.shown().collect();
        let index = order.iter().position(|id| *id == card).unwrap();
        let neighbour = order
            .get(index + 1)
            .or_else(|| order.get(index.wrapping_sub(1)))
            .copied();
        assert_eq!(neighbour, Some(chat), "the chat takes over");
        assert!(app.owes_chat_input(chat));
        drop(app.update(Message::CloseCard(card)));
        assert_eq!(app.workspace.focused(), Some(chat));
        assert_eq!(app.keyboard_owed, Some(chat));
    }

    /// Each takes the workspace's only removal once the daemon has answered, so
    /// two asked at once would have one refused.
    #[test]
    fn ended_panes_closed_together_each_wait_their_turn() {
        let (mut app, first) = retry_close_fixture();
        let second = queued_terminal(&mut app, first);
        for card in [first, second] {
            app.retire_ended_terminal(card, 0, None, true);
        }
        app.chrome_ui.closing_group = vec![first, second];
        drop(app.close_pane_group());
        assert_eq!(app.completed_release, Some(first));
        assert!(app.terminal_close_in_progress(second));

        let session = terminal_source(&app, first);
        drop(app.update(Message::CompletedTerminalClosed {
            card: first,
            session: Box::new(session),
            allow_active: true,
            result: Ok(Box::new(CompletedCloseOutcome::Closed)),
        }));
        drop(app.update(Message::CommitClose(first)));
        assert!(!app.card_state(first).unwrap().existence.is_open());
        assert_eq!(app.completed_release, Some(second));
        assert!(app.status.is_none(), "neither pane was refused");
    }

    /// The message that starts a pane would be dropped behind a dialog, and the
    /// pane reported as kept. The queue waits for the dialog instead.
    #[test]
    fn an_open_dialog_holds_the_queue_instead_of_turning_panes_away() {
        let (mut app, first) = retry_close_fixture();
        let behind = queued_terminal(&mut app, first);
        app.queue_card_close(behind, false);
        app.device_ui.open = true;
        drop(app.next_queued_card_close());
        assert_eq!(app.queued_card_closes.len(), 1);
        assert!(app.status.is_none());

        app.device_ui.open = false;
        drop(app.update(Message::DismissStatus));
        assert_eq!(
            app.terminal_close.as_ref().map(|intent| intent.card),
            Some(behind)
        );
    }

    /// An update drops the message that starts the next pane, so the pane stays
    /// queued until the update lets go.
    #[test]
    fn an_update_holds_the_queue_until_it_lets_go() {
        let (mut app, first) = retry_close_fixture();
        let behind = queued_terminal(&mut app, first);
        app.queue_card_close(behind, false);
        app.update_prepared = true;
        drop(app.next_queued_card_close());
        assert_eq!(app.queued_card_closes.len(), 1);
        assert!(app.terminal_close.is_none());

        app.update_prepared = false;
        drop(app.next_queued_card_close());
        assert_eq!(
            app.terminal_close.as_ref().map(|intent| intent.card),
            Some(behind)
        );
        assert!(app.status.is_none());
    }

    /// A pane behind a discard dialog or in a group is spoken for, so Retry can't
    /// replace its terminal and another pane's close has to wait.
    #[test]
    fn a_pane_waiting_in_a_dirty_close_or_a_group_is_owned() {
        let (mut app, first) = retry_close_fixture();
        let behind = queued_terminal(&mut app, first);
        let bystander = queued_terminal(&mut app, first);
        app.cards.insert(
            first,
            CardRuntime::Repository(Box::new(RepositoryRuntime::dirty_fixture(first))),
        );
        drop(app.update(Message::CloseCard(first)));
        app.dirty_repository_close
            .as_mut()
            .unwrap()
            .remaining
            .push_back(behind);
        assert!(app.pane_close_owned(first));
        assert!(app.pane_close_owned(behind));
        assert!(!app.pane_close_owned(bystander));
        assert!(app.another_close_under_way(bystander));

        app.dirty_repository_close = None;
        assert!(!app.pane_close_owned(behind));
        assert!(!app.another_close_under_way(bystander));

        app.chrome_ui.closing_group = vec![behind];
        assert!(app.pane_close_owned(behind));
        assert!(!app.another_close_under_way(behind));
        assert!(!app.pane_close_owned(bystander));
        assert!(app.another_close_under_way(bystander));
    }

    /// The commit reached a pane that's still closing, so nothing has been lost
    /// until that close finishes without another one.
    #[test]
    fn a_delivered_commit_is_given_up_only_once_nothing_is_closing_the_pane() {
        let (mut app, first) = retry_close_fixture();
        app.workspace.request_close(first).unwrap();
        app.queued_card_closes.update(Transition::CommitDelivered {
            card: first,
            reserved: Some(first),
        });
        app.completed_release = Some(first);
        drop(app.settle_close_queue());
        assert!(app.workspace.pending_close().is_some());

        app.completed_release = None;
        drop(app.settle_close_queue());
        assert!(app.workspace.pending_close().is_none());
        assert!(!app.queued_card_closes.commit_delivered_for(first));
    }

    /// A close finishing after its first commit sends another, which the first
    /// one's record mustn't cancel while it's on its way.
    #[test]
    fn a_fresh_commit_is_not_mistaken_for_the_delivered_one() {
        let (mut app, first) = retry_close_fixture();
        app.workspace.request_close(first).unwrap();
        app.queued_card_closes.update(Transition::CommitDelivered {
            card: first,
            reserved: Some(first),
        });
        drop(app.request_card_removal(first));
        drop(app.settle_close_queue());
        assert!(app.workspace.pending_close().is_some());
    }

    /// Input stops while an update is being prepared, and a dropped commit is
    /// never sent again, so its reservation would block every later Close.
    #[test]
    fn a_removal_dropped_for_an_update_is_given_up() {
        let (mut app, first) = retry_close_fixture();
        app.workspace.request_close(first).unwrap();
        app.closed_terminal_cards.insert(first);
        app.update_prepared = true;
        drop(app.update(Message::CommitClose(first)));
        assert!(app.workspace.pending_close().is_none());
        assert!(app.card_state(first).unwrap().existence.is_open());
        assert!(!app.closed_terminal_cards.contains(&first));
        assert!(
            app.status.is_some(),
            "the pane stays, so the reader is told"
        );
    }

    /// Discarding an edit is the close the reader asked for. A pane already
    /// queued can't take its place while a message is on its way.
    #[test]
    fn a_discarded_edit_closes_ahead_of_the_panes_already_queued() {
        let (mut app, first) = retry_close_fixture();
        let behind = queued_terminal(&mut app, first);
        app.cards.insert(
            first,
            CardRuntime::Repository(Box::new(RepositoryRuntime::dirty_fixture(first))),
        );
        app.queue_card_close(behind, true);
        drop(app.update(Message::CloseCard(first)));
        assert!(app.dirty_repository_close.is_some());
        drop(app.update(Message::DiscardAndCloseRepository(first)));
        assert!(app.dirty_repository_close.is_none());
        assert_eq!(
            app.terminal_close.as_ref().map(|intent| intent.card),
            Some(first),
            "the discarded pane's close starts at once"
        );
        assert_eq!(
            app.queued_card_closes.front().map(|queued| queued.card),
            Some(behind)
        );
    }

    #[test]
    fn panes_turned_away_together_are_reported_together() {
        let (mut app, first) = retry_close_fixture();
        let moving = [
            queued_terminal(&mut app, first),
            queued_terminal(&mut app, first),
        ];
        for card in moving {
            app.mark_pane_moving(card);
            app.queue_card_close(card, true);
        }
        drop(app.next_queued_card_close());
        assert!(app.queued_card_closes.is_empty());
        assert!(
            moving
                .iter()
                .all(|card| !app.terminal_close_in_progress(*card))
        );
        assert!(
            app.status
                .as_ref()
                .is_some_and(|notice| notice.message.starts_with("Some panes")),
            "the rest would go without a word about them"
        );
    }

    #[test]
    fn panes_turned_away_before_one_that_closes_are_still_reported() {
        let (mut app, first) = retry_close_fixture();
        let moving = [
            queued_terminal(&mut app, first),
            queued_terminal(&mut app, first),
        ];
        let next = queued_terminal(&mut app, first);
        for card in moving {
            app.mark_pane_moving(card);
            app.queue_card_close(card, true);
        }
        app.queue_card_close(next, true);
        drop(app.next_queued_card_close());
        assert!(app.pane_close_owned(next));
        assert!(
            app.status
                .as_ref()
                .is_some_and(|notice| notice.message.starts_with("Some panes"))
        );
    }

    /// Another pane settling behind a refusal mustn't use up the group: the
    /// dialog blocks workspace messages, so each pane would be dropped unasked.
    #[test]
    fn a_visible_dialog_holds_the_queue_until_it_is_dismissed() {
        let (mut app, first) = retry_close_fixture();
        let next = queued_terminal(&mut app, first);
        drop(app.update(Message::CloseCardUnasked(first)));
        let intent = app.terminal_close.as_ref().unwrap().clone();
        // The terminal changed, so the pane comes back with a report.
        drop(app.update(Message::TerminalCloseFinished {
            card: first,
            terminal: intent.terminal,
            proof: intent.proof,
            generation: intent.generation,
            outcome: Box::new(CloseOutcome::Stale),
        }));
        assert!(app.terminal_close_dialog_visible());
        app.queue_card_close(next, true);
        drop(app.next_queued_card_close());
        assert_eq!(app.queued_card_closes.len(), 1);
        assert!(app.status.is_none());
        drop(app.update(Message::CancelTerminalClose));
        assert!(app.queued_card_closes.is_empty());
        assert!(app.pane_close_owned(next));
    }

    #[test]
    fn a_close_with_nothing_to_settle_still_advances_the_queue() {
        let (mut app, first) = retry_close_fixture();
        let next = queued_terminal(&mut app, first);
        let unknown = CardId::new();
        app.closed_terminal_cards.insert(unknown);
        app.queue_card_close(next, true);
        drop(app.request_card_removal(unknown));
        assert!(!app.closed_terminal_cards.contains(&unknown));
        assert!(app.status.is_some());
        assert!(app.pane_close_owned(next), "the next pane got its turn");
        assert!(app.queued_card_closes.is_empty());

        // A completed terminal's answer that arrives after its pane changed.
        let (mut app, first) = retry_close_fixture();
        let next = queued_terminal(&mut app, first);
        let mut replaced = terminal_source(&app, first);
        replaced.id = TerminalId::new();
        app.queue_card_close(next, true);
        drop(app.completed_terminal_closed(
            first,
            replaced.clone(),
            true,
            Ok(CompletedCloseOutcome::Closed),
        ));
        assert!(app.queued_card_closes.is_empty(), "the queue moved on");
        assert!(app.pane_close_owned(next));

        // A release the daemon couldn't complete closes its pane all the
        // same, owing the release, and the rest go on once it has gone.
        let (mut app, first) = retry_close_fixture();
        let next = queued_terminal(&mut app, first);
        let current = terminal_source(&app, first);
        app.queue_card_close(next, true);
        let reason = "the daemon closed the connection before responding";
        drop(app.completed_terminal_closed(first, current, true, Err(reason.into())));
        assert_eq!(app.completed_release, None);
        assert_eq!(
            app.workspace
                .pending_close()
                .map(|pending| pending.unmounting),
            Some(first),
            "its removal goes ahead"
        );
        drop(app.update(Message::CommitClose(first)));
        assert!(!app.card_state(first).unwrap().existence.is_open());
        assert!(owed(&app, first).is_some());
        assert!(app.queued_card_closes.is_empty(), "the queue moved on");
        assert!(app.pane_close_owned(next));
    }

    #[test]
    fn a_removal_refused_at_commit_still_advances_the_queue() {
        let (mut app, first) = retry_close_fixture();
        let next = queued_terminal(&mut app, first);
        app.closed_terminal_cards.insert(first);
        app.queue_card_close(next, true);
        // Nothing reserved this removal, so the workspace turns it down.
        drop(app.update(Message::CommitClose(first)));
        assert!(app.card_state(first).unwrap().existence.is_open());
        assert!(!app.closed_terminal_cards.contains(&first));
        assert!(app.queued_card_closes.is_empty(), "the queue moved on");
        assert!(app.pane_close_owned(next));
    }

    /// The dialog's popover keeps widget operations from the strip behind it, so
    /// moving focus there would highlight one tab over another pane's contents.
    /// The dialog names the pane instead, and the keyboard goes back on Dismiss.
    #[test]
    fn a_refusal_leaves_the_view_where_it_is() {
        let (mut app, first) = retry_close_fixture();
        let other = queued_terminal(&mut app, first);
        let _ = app.workspace.focus(first);
        app.workspace.take_widget_focus_request();
        app.set_residency(other, Residency::Hot);
        let state = app.card_state_mut(other).unwrap();
        let CardKind::Terminal(session) = &mut state.kind else {
            unreachable!();
        };
        session.continuity = TerminalContinuity::Live {
            host_session_id: HostSessionId::new("host"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        };
        drop(app.update(Message::CloseCard(other)));
        assert_eq!(app.workspace.focused(), Some(first), "still only checking");
        let intent = app.terminal_close.as_ref().unwrap().clone();
        assert_eq!(intent.card, other);
        drop(app.update(Message::TerminalCloseFinished {
            card: other,
            terminal: intent.terminal,
            proof: intent.proof,
            generation: intent.generation,
            outcome: Box::new(CloseOutcome::Kept("The pane was kept.".into())),
        }));
        assert!(app.terminal_close_dialog_visible());
        assert_eq!(app.workspace.focused(), Some(first));
        assert_eq!(
            app.workspace.take_widget_focus_request(),
            None,
            "the next frame would take the keyboard from the dialog"
        );
        drop(app.update(Message::CancelTerminalClose));
        assert_eq!(app.workspace.focused(), Some(first));
    }

    #[test]
    fn queued_close_keeps_its_original_terminal_when_completion_offers_retry() {
        let (mut app, first) = retry_close_fixture();
        let mut second = super::super::tests::terminal_card_state();
        let queued = second.id;
        second.kind = CardKind::Terminal(terminal_source(&app, first));
        let CardKind::Terminal(session) = &mut second.kind else {
            unreachable!();
        };
        session.id = TerminalId::new();
        Arc::make_mut(&mut app.durable).cards.push(second);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.settings.confirm_terminal_close = true;

        // Tasks stay unpolled: the request is owned, but no daemon is used.
        drop(app.update(Message::CloseCardUnasked(first)));
        assert!(app.terminal_close_pending(first));
        assert!(!app.terminal_close_dialog_visible());
        drop(app.update(Message::CloseCardUnasked(queued)));
        let queued_intent = QueuedCardClose {
            card: queued,
            unasked: true,
            preserve_source: false,
        };
        assert_eq!(app.queued_card_closes.front(), Some(&queued_intent));
        // Both clicks were taken, and neither pane has a dialog to say so.
        assert!(app.terminal_close_in_progress(first));
        assert!(app.terminal_close_in_progress(queued));

        // This is the same completion transition used by TerminalWake.
        app.retire_ended_terminal(queued, 0, None, false);
        app.cards.insert(queued, CardRuntime::Completed);
        let source = terminal_source(&app, queued);
        let residency = app.residency(queued).clone();
        assert!(app.ended_terminal(queued).is_some());
        assert!(app.pane_close_owned(queued));
        assert!(!app.terminal_start_in_flight(queued));
        drop(app.update(Message::RetryCard(queued)));
        assert_eq!(terminal_source(&app, queued), source);
        assert_eq!(*app.residency(queued), residency);
        assert!(matches!(
            app.cards.get(&queued),
            Some(CardRuntime::Completed)
        ));
        assert!(!app.terminal_start_in_flight(queued));
        assert_eq!(app.queued_card_closes.front(), Some(&queued_intent));
        assert!(app.terminal_close_pending(first));

        // A different completed pane still permits an explicit restart.
        let unrelated = super::super::tests::terminal_card_state();
        let other = unrelated.id;
        Arc::make_mut(&mut app.durable).cards.push(unrelated);
        app.retire_ended_terminal(other, 0, None, false);
        let old_other = terminal_source(&app, other).id;
        drop(app.update(Message::RetryCard(other)));
        assert_ne!(terminal_source(&app, other).id, old_other);
        assert!(app.terminal_start_in_flight(other));
        assert_eq!(terminal_source(&app, queued), source);
    }

    /// Retry can't relaunch a terminal whose release is under way, and a
    /// release that fails doesn't hand the pane back to Retry either: the pane
    /// closes, and the original terminal is owed its release.
    #[test]
    fn completed_release_owns_retry_through_a_failed_release() {
        let (mut app, card) = retry_close_fixture();
        app.retire_ended_terminal(card, 0, None, false);
        app.cards.insert(card, CardRuntime::Completed);
        let source = terminal_source(&app, card);
        drop(app.update(Message::CloseCard(card)));
        assert!(app.terminal_close_pending(card));
        assert!(app.pane_close_owned(card));
        assert!(app.terminal_close.is_none());
        drop(app.update(Message::CancelTerminalClose));
        drop(app.update(Message::RetryCard(card)));
        assert_eq!(terminal_source(&app, card), source);
        assert!(!app.terminal_start_in_flight(card));
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Completed)));
        assert!(app.terminal_close_pending(card));

        // A reported failure closes the pane all the same, which keeps it
        // from Retry until it has gone.
        drop(app.update(Message::CompletedTerminalClosed {
            card,
            session: Box::new(source.clone()),
            allow_active: false,
            result: Err("fixture release unavailable".into()),
        }));
        assert!(!app.terminal_close_pending(card));
        assert!(app.pane_close_owned(card), "its removal holds it");
        drop(app.update(Message::RetryCard(card)));
        assert_eq!(terminal_source(&app, card), source);
        assert!(!app.terminal_start_in_flight(card));
        drop(app.update(Message::CommitClose(card)));
        assert!(!app.card_state(card).unwrap().existence.is_open());
        let release = owed(&app, card).expect("the original's release is owed");
        assert_eq!(release.source, source);
        assert!(
            !release.allow_active,
            "the person never said to stop what it ran"
        );
    }

    #[test]
    fn a_completed_terminal_proven_gone_is_excluded_from_recently_closed() {
        use crate::workspace_model::views::TerminalRemovalBasis;

        let (mut app, card) = retry_close_fixture();
        let owner = terminal_source(&app, card).continuity.live_proof().unwrap();
        app.retire_ended_terminal(card, 0, None, false);
        app.cards.insert(card, CardRuntime::Completed);
        let session = terminal_source(&app, card);
        drop(app.update(Message::CloseCard(card)));
        drop(app.update(Message::CompletedTerminalClosed {
            card,
            session: Box::new(session),
            allow_active: true,
            result: Ok(Box::new(CompletedCloseOutcome::NotHostedWithBasis(
                super::super::shared_views::TerminalCleanupAuthority::Local.receipt(
                    TerminalRemovalBasis::Absent {
                        owner,
                        latest_worker: None,
                        history_epoch: 0,
                    },
                ),
            ))),
        }));
        assert!(app.proven_gone_cards.contains(&card));
    }

    #[test]
    fn a_completed_terminal_offers_to_close_beside_unreadable_processes() {
        let (mut app, card) = retry_close_fixture();
        let proof = terminal_source(&app, card).continuity.live_proof().unwrap();
        app.retire_ended_terminal(card, 0, None, false);
        app.cards.insert(card, CardRuntime::Completed);
        let source = terminal_source(&app, card);
        let process = UnreadableProcess::fixture(42, 100, "ssh-agent");
        drop(app.update(Message::CloseCard(card)));
        drop(app.update(Message::CompletedTerminalClosed {
            card,
            session: Box::new(source.clone()),
            allow_active: true,
            result: Ok(Box::new(CompletedCloseOutcome::Kept {
                proof,
                kept: KeptPane {
                    reason: "One process could not be read".into(),
                    unreadable: vec![process.clone()],
                },
            })),
        }));
        let intent = app.terminal_close.as_ref().unwrap();
        assert!(app.terminal_close_dialog_visible());
        assert!(intent.offers_leaving());
        assert!(!intent.active);
        assert!(app.card_state(card).unwrap().existence.is_open());

        drop(app.update(Message::ConfirmTerminalClose));
        let intent = app.terminal_close.as_ref().unwrap();
        assert!(intent.pending);
        assert_eq!(intent.completed_source.as_ref(), Some(&source));
        assert_eq!(intent.leave, [process]);
        assert!(!intent.active);
    }

    #[test]
    fn completed_close_confirmation_cancel_allows_a_fresh_explicit_retry() {
        let (mut app, card) = retry_close_fixture();
        let proof = terminal_source(&app, card).continuity.live_proof().unwrap();
        app.retire_ended_terminal(card, 0, None, false);
        app.cards.insert(card, CardRuntime::Completed);
        let source = terminal_source(&app, card);
        drop(app.update(Message::CloseCard(card)));
        drop(app.update(Message::CompletedTerminalClosed {
            card,
            session: Box::new(source.clone()),
            allow_active: true,
            result: Ok(Box::new(CompletedCloseOutcome::Active(proof))),
        }));
        assert!(app.terminal_close_dialog_visible());
        assert!(app.pane_close_owned(card));
        assert!(!app.terminal_close_pending(card));
        drop(app.update(Message::RetryCard(card)));
        assert_eq!(terminal_source(&app, card), source);
        assert!(!app.terminal_start_in_flight(card));

        drop(app.update(Message::CancelTerminalClose));
        assert!(!app.pane_close_owned(card));
        assert!(app.card_state(card).unwrap().existence.is_open());
        drop(app.update(Message::RetryCard(card)));
        let replacement = terminal_source(&app, card);
        assert_ne!(replacement.id, source.id);
        assert_eq!(replacement.predecessor, Some(source.id));
        assert_eq!(replacement.launch, source.launch);
        assert!(app.terminal_start_in_flight(card));
    }

    #[test]
    fn cancelling_one_close_acquires_the_next_before_a_delayed_retry() {
        let (mut app, first) = retry_close_fixture();
        let mut second = super::super::tests::terminal_card_state();
        let queued = second.id;
        let CardKind::Terminal(session) = &mut second.kind else {
            unreachable!();
        };
        session.continuity = terminal_source(&app, first).continuity;
        Arc::make_mut(&mut app.durable).cards.push(second);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.settings.confirm_terminal_close = true;
        drop(app.update(Message::CloseCardUnasked(first)));
        drop(app.update(Message::CloseCardUnasked(queued)));
        assert_eq!(app.queued_card_closes.front().unwrap().card, queued);
        app.retire_ended_terminal(queued, 0, None, false);
        app.cards.insert(queued, CardRuntime::Completed);
        let source = terminal_source(&app, queued);

        // The first owner declines, allowing its normal confirmation/Cancel.
        let intent = app.terminal_close.as_ref().unwrap().clone();
        drop(app.update(Message::TerminalCloseFinished {
            card: first,
            terminal: intent.terminal,
            proof: intent.proof,
            generation: intent.generation,
            outcome: Box::new(CloseOutcome::Active),
        }));
        assert!(app.terminal_close_dialog_visible());
        drop(app.update(Message::CancelTerminalClose));
        assert!(app.queued_card_closes.is_empty());
        assert!(app.terminal_close.is_none());
        assert!(app.terminal_close_pending(queued));
        assert!(app.pane_close_owned(queued));

        // The Cancel task is unpolled, so any other input can arrive before
        // its async release runs. Ownership must already fence this Retry.
        drop(app.update(Message::RetryCard(queued)));
        assert_eq!(terminal_source(&app, queued), source);
        assert!(!app.terminal_start_in_flight(queued));
        assert!(matches!(
            app.cards.get(&queued),
            Some(CardRuntime::Completed)
        ));
        drop(app.update(Message::CompletedTerminalClosed {
            card: queued,
            session: Box::new(source.clone()),
            allow_active: true,
            result: Ok(Box::new(CompletedCloseOutcome::Closed)),
        }));
        assert!(app.closed_terminal_cards.contains(&queued));
        assert_eq!(terminal_source(&app, queued), source);
        assert!(!app.terminal_start_in_flight(queued));
        drop(app.update(Message::CommitClose(queued)));
        assert!(!app.card_state(queued).unwrap().existence.is_open());
        assert!(app.card_state(first).unwrap().existence.is_open());
    }

    /// An ended terminal's release that fails still closes its pane, owing
    /// the release; one that answers for a terminal the pane no longer holds
    /// closes nothing.
    #[test]
    fn completed_close_owes_a_failed_release_and_ignores_a_replaced_card() {
        let exited = |app: &mut Cagents, card: CardId| {
            app.set_residency(card, Residency::Hot);
            let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
                unreachable!();
            };
            session.continuity = TerminalContinuity::Exited {
                last_exit: crate::model::TerminalExit {
                    code: Some(7),
                    signal: None,
                    occurred_at_unix_ms: 0,
                },
            };
            session.clone()
        };
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let source = exited(&mut app, card);
        let _pending = app.begin_card_close(card);
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(app.terminal_close_pending(card));
        let _ = app.update(Message::CompletedTerminalClosed {
            card,
            session: Box::new(source.clone()),
            allow_active: true,
            result: Err("holder unavailable".into()),
        });
        assert!(!app.terminal_close_pending(card));
        assert!(app.closed_terminal_cards.contains(&card));
        let _ = app.update(Message::CommitClose(card));
        assert!(!app.card_state(card).unwrap().existence.is_open());
        assert_eq!(
            owed(&app, card).map(|release| &release.source),
            Some(&source)
        );

        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let source = exited(&mut app, card);
        let _pending = app.begin_card_close(card);
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!();
        };
        session.id = TerminalId::new();
        let _ = app.update(Message::CompletedTerminalClosed {
            card,
            session: Box::new(source),
            allow_active: true,
            result: Ok(Box::new(CompletedCloseOutcome::Closed)),
        });
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(!app.closed_terminal_cards.contains(&card));
        assert!(owed(&app, card).is_none());
    }

    #[test]
    fn completed_terminal_with_live_conversation_uses_fenced_close_confirmation() {
        for proven_gone in [false, true] {
            let mut app = super::super::tests::context_inspector_test_app(true);
            let card = app.workspace.focused().unwrap();
            app.set_residency(card, Residency::Hot);
            let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
                unreachable!()
            };
            session.continuity = TerminalContinuity::Exited {
                last_exit: crate::model::TerminalExit {
                    code: Some(0),
                    signal: None,
                    occurred_at_unix_ms: 1,
                },
            };
            let source = session.clone();
            let proof = HostSessionProof {
                host_session_id: HostSessionId::new("paired"),
                boot_id: BootId::new("boot"),
                host_incarnation: HostIncarnation::new("incarnation"),
            };
            let _ = app.begin_card_close(card);
            let opening = app.update(Message::CompletedTerminalClosed {
                card,
                session: Box::new(source.clone()),
                allow_active: true,
                result: Ok(Box::new(CompletedCloseOutcome::Active(proof.clone()))),
            });
            // A routine question opens on its answer, so Enter closes the pane.
            assert_eq!(
                super::super::tests::focused_element(app.terminal_close_dialog().unwrap(), opening),
                Some(confirm_id())
            );
            assert!(matches!(
                super::super::dialog_ui::tests::enter_control(
                    app.terminal_close_dialog().unwrap(),
                    confirm_id()
                ),
                Message::ConfirmTerminalClose
            ));
            assert!(app.card_state(card).unwrap().existence.is_open());
            let _ = app.update(Message::ConfirmTerminalClose);
            let intent = app.terminal_close.as_ref().unwrap().clone();
            assert!(intent.pending);
            assert_eq!(intent.completed_source, Some(source));
            assert_eq!(intent.proof, proof);
            let outcome = if proven_gone {
                CloseOutcome::NotHostedWithBasis(app.terminal_cleanup_authority(card).receipt(
                    crate::workspace_model::views::TerminalRemovalBasis::Absent {
                        owner: proof,
                        latest_worker: None,
                        history_epoch: 0,
                    },
                ))
            } else {
                CloseOutcome::Closed
            };
            let _ = app.update(Message::TerminalCloseFinished {
                card,
                terminal: intent.terminal,
                proof: intent.proof,
                generation: intent.generation,
                outcome: Box::new(outcome),
            });
            assert!(app.closed_terminal_cards.contains(&card));
            assert_eq!(app.proven_gone_cards.contains(&card), proven_gone);
        }
    }

    #[test]
    fn close_dialog_over_a_popup_restores_the_readers_keyboard_nav() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.set_residency(card, Residency::Hot);
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!()
        };
        session.continuity = TerminalContinuity::Exited {
            last_exit: crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            },
        };
        let source = session.clone();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("paired"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        };
        app.notices.record(TransientNotice::warning("first"));
        app.core.set_keyboard_nav(true);
        let _ = app.update(Message::ChromeUi(chrome_ui::Action::ToggleNotices));
        assert!(app.chrome_ui.is_open());
        assert!(!app.core.keyboard_nav());

        // The completed close's confirmation arrives while the popup still
        // holds the shell's traversal aside.
        let _ = app.begin_card_close(card);
        let _ = app.update(Message::CompletedTerminalClosed {
            card,
            session: Box::new(source),
            allow_active: true,
            result: Ok(Box::new(CompletedCloseOutcome::Active(proof))),
        });
        assert!(app.terminal_close_dialog().is_some());
        assert!(
            !app.core.keyboard_nav(),
            "the dialog owns Tab while it is open"
        );

        let _ = app.update(Message::CancelTerminalClose);
        assert!(app.terminal_close.is_none());
        assert!(!app.chrome_ui.is_open());
        assert!(
            app.core.keyboard_nav(),
            "the reader's traversal survives the popup and the dialog"
        );
    }

    #[test]
    fn completed_confirmation_cannot_close_a_relaunched_card() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.set_residency(card, Residency::Hot);
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!()
        };
        let original_continuity = TerminalContinuity::Live {
            host_session_id: HostSessionId::new("paired"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        };
        let proof = original_continuity.live_proof().unwrap();
        session.continuity = TerminalContinuity::Exited {
            last_exit: crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            },
        };
        let source = session.clone();
        let _ = app.begin_card_close(card);
        let _ = app.update(Message::CompletedTerminalClosed {
            card,
            session: Box::new(source),
            allow_active: true,
            result: Ok(Box::new(CompletedCloseOutcome::Active(proof))),
        });
        let _ = app.update(Message::ConfirmTerminalClose);
        let intent = app.terminal_close.as_ref().unwrap().clone();
        assert!(intent.pending);
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!()
        };
        session.continuity = original_continuity;
        let _ = app.update(Message::TerminalCloseFinished {
            card,
            terminal: intent.terminal,
            proof: intent.proof,
            generation: intent.generation,
            outcome: Box::new(CloseOutcome::Closed),
        });
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(!app.closed_terminal_cards.contains(&card));
        assert!(app.terminal_close.as_ref().unwrap().detail.is_some());
    }

    #[test]
    fn an_invisible_pending_close_does_not_block_the_whole_workspace() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!();
        };
        session.continuity = TerminalContinuity::Live {
            host_session_id: HostSessionId::new("host"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        };
        app.core.set_keyboard_nav(true);
        let _close = app.begin_card_close(card);

        assert!(
            app.core.keyboard_nav(),
            "a hidden close keeps keyboard navigation"
        );
        assert!(app.terminal_close_pending(card));
        assert!(!app.modal_is_open());
        assert!(app.dialog().is_none());

        app.settings_reset_confirm = true;
        assert!(
            app.dialog().is_some(),
            "a hidden close cannot mask another dialog"
        );
        app.settings_reset_confirm = false;

        let intent = app.terminal_close.as_ref().unwrap();
        let (terminal, proof, generation) =
            (intent.terminal, intent.proof.clone(), intent.generation);
        app.core.set_keyboard_nav(false);
        let _dialog =
            app.terminal_close_finished(card, terminal, proof, generation, CloseOutcome::Active);
        assert!(app.modal_is_open());
        assert!(app.dialog().is_some());
        let _cancel = app.cancel_terminal_close();
        assert!(
            !app.core.keyboard_nav(),
            "dismissal keeps the reader's newer choice"
        );
    }

    #[test]
    fn queued_login_cancellation_keeps_its_unasked_intent() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let first = app.workspace.focused().unwrap();
        let CardKind::Terminal(session) = &mut app.card_state_mut(first).unwrap().kind else {
            unreachable!();
        };
        session.continuity = TerminalContinuity::Live {
            host_session_id: HostSessionId::new("host"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        };
        app.settings.confirm_terminal_close = true;
        let _ = app.close_card_unasked(first);
        assert!(app.terminal_close_pending(first));

        let mut login_state = super::super::tests::terminal_card_state();
        let login = login_state.id;
        let CardKind::Terminal(session) = &mut login_state.kind else {
            unreachable!();
        };
        session.continuity = terminal_source(&app, first).continuity;
        let login_terminal = session.id;
        Arc::make_mut(&mut app.durable).cards.push(login_state);
        let _ = app.begin_card_close(login);
        let _ = app.close_card_unasked(login);

        assert_eq!(
            app.queued_card_closes.front().copied(),
            Some(QueuedCardClose {
                card: login,
                unasked: true,
                preserve_source: false,
            }),
            "a later explicit cancellation upgrades a queued ordinary close"
        );
        app.terminal_close = None;
        // Its pane comes back, and the queue moves on.
        drop(app.settle_close_queue());
        assert!(app.queued_card_closes.is_empty());
        let next = app.terminal_close.as_ref().unwrap();
        assert_eq!((next.card, next.terminal), (login, login_terminal));
        assert_eq!(
            next.proof,
            terminal_source(&app, login)
                .continuity
                .live_proof()
                .unwrap()
        );
        assert!(next.pending);
        assert!(!next.active);
    }

    fn settings_beside(app: &mut Cagents) -> CardId {
        drop(app.update(Message::Sidebar(SidebarAction::OpenSettings)));
        app.utility_card(&CardKind::Settings).unwrap()
    }

    fn waiting_notice(app: &Cagents, card: CardId) -> Option<String> {
        let key = Some(NoticeKey::CloseWaiting(card));
        app.status
            .iter()
            .chain(app.notices.recent().map(|entry| &entry.notice))
            .find(|notice| notice.key == key)
            .map(|notice| notice.message.clone())
    }

    /// A Close that has to wait for another pane's says what it waits for,
    /// and the notice goes once the close starts.
    #[test]
    fn a_close_queued_behind_another_says_what_it_waits_for() {
        let (mut app, first) = retry_close_fixture();
        let settings = settings_beside(&mut app);
        app.completed_release = Some(first);
        drop(app.update(Message::CloseCard(settings)));
        assert!(app.card_state(settings).unwrap().existence.is_open());
        let title = app.card_state(first).unwrap().title.clone();
        let notice = waiting_notice(&app, settings).expect("the wait is reported");
        assert!(notice.contains(&title), "{notice}");
        assert!(notice.contains("terminal to stop"), "{notice}");

        app.completed_release = None;
        drop(app.next_queued_card_close());
        assert!(app.queued_card_closes.is_empty());
        assert!(!app.close_waiting_its_turn(settings));
        assert_eq!(
            app.workspace
                .pending_close()
                .map(|pending| pending.unmounting),
            Some(settings)
        );
        assert_eq!(waiting_notice(&app, settings), None);
        assert!(
            !app.notices
                .recent()
                .any(|entry| entry.notice.key == Some(NoticeKey::CloseWaiting(settings)))
        );
    }

    /// A removal reserved for a pane whose commit never arrives would hold
    /// every later close in the window. The pane waiting behind it says so,
    /// and closing it again gives the stranded reservation up: that pane
    /// stays open, and its late commit, if it ever comes, changes nothing.
    #[test]
    fn closing_again_stops_waiting_for_a_stranded_removal() {
        let (mut app, first) = retry_close_fixture();
        let settings = settings_beside(&mut app);
        app.workspace.request_close(first).unwrap();
        drop(app.update(Message::CloseCard(settings)));
        assert!(app.card_state(settings).unwrap().existence.is_open());
        let notice = waiting_notice(&app, settings).expect("the wait is reported");
        assert!(notice.contains("again to close it now"), "{notice}");
        // Every Close control the pane shows stays pressable, its tab's and an
        // unavailable pane's own button alike, so the advice can be followed.
        assert!(app.close_waiting_its_turn(settings));
        assert!(app.terminal_close_in_progress(settings));
        assert!(app.close_control_enabled(settings));
        assert!(!app.close_waiting_its_turn(first));

        drop(app.update(Message::CloseCard(settings)));
        assert_eq!(
            app.workspace
                .pending_close()
                .map(|pending| pending.unmounting),
            Some(settings)
        );
        assert!(app.queued_card_closes.is_empty());
        // The given-up pane's late commit starts nothing of its own: no
        // terminal close, and no place in the queue.
        drop(app.update(Message::CommitClose(first)));
        assert!(app.card_state(first).unwrap().existence.is_open());
        assert!(app.terminal_close.is_none());
        assert!(app.queued_card_closes.is_empty());
        drop(app.update(Message::CommitClose(settings)));
        assert!(!app.card_state(settings).unwrap().existence.is_open());
        assert!(app.card_state(first).unwrap().existence.is_open());
        assert!(app.workspace.order().any(|card| card == first));
        assert!(app.terminal_close.is_none());
        assert!(app.queued_card_closes.is_empty());
        assert_eq!(waiting_notice(&app, settings), None);
    }

    /// A pane mid-close for a reason of its own is waited for however often
    /// Close is pressed: only a stranded reservation is given up.
    #[test]
    fn closing_again_still_waits_for_a_close_that_is_running() {
        let (mut app, first) = retry_close_fixture();
        let settings = settings_beside(&mut app);
        app.workspace.request_close(first).unwrap();
        app.completed_release = Some(first);
        for _ in 0..2 {
            drop(app.update(Message::CloseCard(settings)));
            assert_eq!(
                app.workspace
                    .pending_close()
                    .map(|pending| pending.unmounting),
                Some(first)
            );
            let notice = waiting_notice(&app, settings).expect("the wait is reported");
            assert!(!notice.contains("again to close it now"), "{notice}");
            assert!(app.close_waiting_its_turn(settings));
        }
        assert_eq!(app.queued_card_closes.len(), 1);
    }

    /// A Close turned away by an update being prepared says why.
    #[test]
    fn a_close_during_update_preparation_says_why_it_waits() {
        let (mut app, _) = retry_close_fixture();
        let settings = settings_beside(&mut app);
        app.update_prepared = true;
        drop(app.update(Message::CloseCard(settings)));
        assert!(app.card_state(settings).unwrap().existence.is_open());
        let notice = app.status.as_ref().expect("the refusal is reported");
        assert!(
            notice.message.contains("update is being prepared"),
            "{notice:?}"
        );
    }

    /// A Close behind a dialog says the dialog comes first.
    #[test]
    fn a_close_behind_a_dialog_says_the_dialog_comes_first() {
        let (mut app, _) = retry_close_fixture();
        let settings = settings_beside(&mut app);
        app.settings_reset_confirm = true;
        drop(app.update(Message::CloseCard(settings)));
        assert!(app.card_state(settings).unwrap().existence.is_open());
        assert!(app.workspace.pending_close().is_none());
        let notice = app.status.as_ref().expect("the refusal is reported");
        assert!(notice.message.contains("open dialog first"), "{notice:?}");
    }

    /// A pane's Close pressed while a menu is open closes the menu and the
    /// pane, rather than being swallowed by the menu.
    #[test]
    fn a_close_under_an_open_menu_closes_the_menu_and_the_pane() {
        let (mut app, _) = retry_close_fixture();
        let settings = settings_beside(&mut app);
        app.notices.record(TransientNotice::warning("first"));
        drop(app.update(Message::ChromeUi(chrome_ui::Action::ToggleNotices)));
        assert!(app.chrome_ui.is_open());
        drop(app.update(Message::CloseCard(settings)));
        assert!(!app.chrome_ui.is_open());
        assert_eq!(
            app.workspace
                .pending_close()
                .map(|pending| pending.unmounting),
            Some(settings)
        );
        drop(app.update(Message::CommitClose(settings)));
        assert!(!app.card_state(settings).unwrap().existence.is_open());
    }
    /// Closing the pane being renamed drops the rename and closes it.
    #[test]
    fn closing_the_pane_being_renamed_closes_it() {
        let (mut app, _) = retry_close_fixture();
        let settings = settings_beside(&mut app);
        drop(app.update(Message::ChromeUi(chrome_ui::Action::Rename(settings))));
        assert!(app.chrome_ui.is_open());
        drop(app.update(Message::CloseCard(settings)));
        assert!(!app.chrome_ui.is_open());
        assert_eq!(
            app.workspace
                .pending_close()
                .map(|pending| pending.unmounting),
            Some(settings)
        );
    }

    /// Closing a pane while another is being renamed keeps that rename and
    /// says, naming the pane, why it stays.
    #[test]
    fn a_close_during_another_rename_says_to_finish_it() {
        let (mut app, first) = retry_close_fixture();
        let settings = settings_beside(&mut app);
        drop(app.update(Message::ChromeUi(chrome_ui::Action::Rename(first))));
        drop(app.update(Message::CloseCard(settings)));
        assert!(app.chrome_ui.is_open());
        assert!(app.workspace.pending_close().is_none());
        let notice = app.status.as_ref().expect("the refusal is reported");
        assert!(notice.message.contains("rename first"), "{notice:?}");
        assert!(notice.message.contains("“Settings”"), "{notice:?}");
    }

    /// Given up while Settings was asked for again, the close's pending
    /// reopen goes too: the next close that lands does not bring it back.
    #[test]
    fn a_given_up_close_forgets_its_reopen_request() {
        let (mut app, _) = retry_close_fixture();
        let settings = settings_beside(&mut app);
        app.workspace.request_close(settings).unwrap();
        drop(app.update(Message::Sidebar(SidebarAction::OpenSettings)));
        assert_eq!(app.reopen_utility, Some(CardKind::Settings));
        app.abandon_removal(settings);
        assert_eq!(app.reopen_utility, None);
    }
}

#[cfg(test)]
mod device_tests {
    use super::*;

    fn away() -> crate::device::DeviceUnavailable {
        crate::device::DeviceUnavailable(super::super::device_keys::away())
    }

    fn session() -> TerminalSession {
        super::super::fresh_terminal_session(LaunchRecipe::shell("/tmp".into()).unwrap())
    }

    /// Closing a pane whose device isn't connected says so and reaches no
    /// daemon, and its terminal is never proved gone by another device.
    #[test]
    fn a_pane_whose_device_is_away_is_not_closed_elsewhere() {
        let failure = connect_for_terminal_close(Err(away())).err().unwrap();
        assert_eq!(failure.reason, away().to_string());
        assert!(!failure.update_needed);
        let kept = super::super::daemon_recovery::prove_not_hosted_for(
            Err(away()),
            &session(),
            &[],
            &super::super::shared_views::TerminalCleanupAuthority::Local,
        )
        .err()
        .unwrap();
        assert_eq!(kept.reason, away().to_string());
    }

    /// A closed pane's release keeps the device the pane was on, which the
    /// pane no longer says once it is gone, and while that device isn't
    /// connected it waits quietly rather than asking another device.
    #[test]
    fn a_release_goes_only_to_its_pane_s_device() {
        use super::super::device_keys::place_card_on;
        use super::super::terminal_release::{ReleaseOutcome, Shown};
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = CardId::new();
        place_card_on(&mut app, card, away().0);
        let crate::device::DeviceKey::Device(device) = away().0 else {
            unreachable!()
        };
        let proof = HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("host"),
            boot_id: crate::model::BootId::new("boot"),
            host_incarnation: crate::model::HostIncarnation::new("incarnation"),
        };
        for proof in [None, Some(proof)] {
            let mut release = app.owed_release(card, session(), proof, true, Vec::new());
            assert_eq!(release.device, Some(device));
            for probe_only in [false, true] {
                release.probe_only = probe_only;
                let outcome = release_owed_terminal(
                    app.card_endpoint(card),
                    &release,
                    &super::super::shared_views::TerminalCleanupAuthority::Local,
                    Shown::Nowhere,
                );
                assert!(
                    matches!(
                        &outcome,
                        ReleaseOutcome::NotYet { reason, quiet: true } if *reason == away().to_string()
                    ),
                    "{outcome:?}"
                );
            }
        }
        // One on the window's own device names none.
        let own = CardId::new();
        assert_eq!(
            app.owed_release(own, session(), None, false, Vec::new())
                .device,
            None
        );
    }
}
