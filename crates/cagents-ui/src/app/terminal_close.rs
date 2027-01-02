use super::close_queue::{Effect, QueuedCardClose, Transition};
use super::daemon_recovery::KeptPane;
use super::device_keys::PaneEndpoint;
use super::held_press::CloseWait;
use super::terminal_release::Shown;
use super::*;
use crate::terminal::running::{Running, listed};
use crate::{
    control::ControlClient, terminal::ipc::TerminalCloseResult, upgrade::UnreadableProcess,
};

/// Active terminal-close dialog, queued closes, hidden-pane restore staging,
/// and daemon close-proof tracking owned by [`Cagents`].
#[derive(Default)]
pub(super) struct State {
    pub(super) intent: Option<CloseIntent>,
    pub(super) queued: close_queue::State,
    /// The ended pane whose terminal the daemon is being asked to release.
    pub(super) completed_release: Option<CardId>,
    /// That pane, where nobody pressed Close: anything but a finished
    /// release leaves it open, with nothing asked or reported.
    pub(super) tidying: Option<CardId>,
    /// Terminal panes hidden from the strip while the daemon is asked to
    /// close their terminals. Each comes back if its close doesn't complete.
    /// The strip's own record is lost when it is rebuilt; this one is not.
    pub(super) hidden: HashSet<CardId>,
    /// The daemon's answer for a hidden pane's close that has something to
    /// ask or report, held while another dialog is open so the two never
    /// open together.
    pub(super) held_answer: Option<HeldCloseAnswer>,
    /// The strip's change in bringing hidden panes back, applied at the end
    /// of the update.
    pub(super) kept_panes: Vec<crate::workspace::ViewportUpdate>,
    pub(super) attempts: HashSet<TerminalId>,
    pub(super) generation: u64,
    pub(super) closed_cards: HashSet<CardId>,
    /// Closing panes whose terminal the daemon proved gone, which reopening
    /// must not start again.
    pub(super) proven_gone_cards: HashSet<CardId>,
    pub(super) uncertain_proofs: HashMap<CardId, HostSessionProof>,
    /// Chats whose close their shared views hold up, which is made again.
    pub(super) held_chats: HashMap<CardId, chat_close::HeldClose>,
    /// What runs in the terminals that the open question closes together.
    running: Vec<Running>,
    /// Which read that is from.
    running_read: u64,
}

#[cfg(test)]
mod state_tests {
    use super::*;

    #[test]
    fn default_state_starts_clear() {
        let state = State::default();
        assert!(state.intent.is_none());
        assert!(state.completed_release.is_none());
        assert!(state.tidying.is_none());
        assert!(state.hidden.is_empty());
        assert!(state.held_answer.is_none());
        assert!(state.kept_panes.is_empty());
        assert!(state.attempts.is_empty());
        assert_eq!(state.generation, 0);
        assert!(state.closed_cards.is_empty());
        assert!(state.proven_gone_cards.is_empty());
        assert!(state.uncertain_proofs.is_empty());
        assert!(state.held_chats.is_empty());
    }
}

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
    /// Lingering processes still occupying an exited root's session whose
    /// membership Cagents couldn't prove (so it won't stop them).
    lingering: Vec<crate::terminal::ipc::LostProcess>,
    /// The programs that run in the terminal, by name, where that is known.
    running: Vec<String>,
    /// The terminal's root already exited with unconfirmed lingering processes;
    /// "Close anyway" explicitly retires it without signalling them.
    abandon_exited: bool,
    /// The close under way may stop what the terminal runs.
    allow_active: bool,
    /// The daemon couldn't be reached to say whether the terminal still runs,
    /// so Close asks before closing a pane that may.
    unconfirmed: bool,
    /// Closing can only prove the terminal gone, never stop it, as for a
    /// shared terminal whose worker this window never saw: what runs it may
    /// be another window's.
    leaves_running: bool,
    /// Whether this terminal belongs to a chat/agent rather than a standalone
    /// shell, so active-process close copy only mentions a chat when one exists.
    belongs_to_chat: bool,
    restore_keyboard_nav: bool,
}

impl CloseIntent {
    /// Whether the dialog is on screen: asking about active processes,
    /// reporting why the pane was kept, or closing beside processes left
    /// running at the person's word.
    fn shows_dialog(&self) -> bool {
        self.active || self.detail.is_some() || !self.leave.is_empty() || self.abandon_exited
    }

    /// What the dialog's title says it asks or reports.
    fn title(&self) -> String {
        if self.offers_leaving() {
            if self.abandon_exited {
                leave_lingering_title(&self.lingering)
            } else {
                leave_running_title(&self.unreadable)
            }
        } else if self.detail.is_some() {
            "Pane kept".into()
        } else if self.unconfirmed {
            "Close a terminal that may be running?".into()
        } else if self.active || (self.leave.is_empty() && !self.abandon_exited) {
            // Close anyway can meet a terminal the daemon hosts after all,
            // which asks about its active processes as any Close does.
            "Close a terminal that is running something?".into()
        } else {
            "Closing pane".into()
        }
    }

    /// What the dialog's body says beneath its title.
    fn body(&self) -> std::borrow::Cow<'_, str> {
        if let Some(detail) = &self.detail {
            return detail.into();
        }
        if !self.pending
            && !self.unconfirmed
            && let Some(stops) = stops_running(&self.running, self.belongs_to_chat)
        {
            return stops.into();
        }
        (if self.pending {
            "Closing…"
        } else if self.unconfirmed && self.leaves_running {
            UNCONFIRMED_SHARED_CLOSE
        } else if self.unconfirmed && !self.leave.is_empty() {
            UNCONFIRMED_LEAVING_CLOSE
        } else if self.unconfirmed {
            UNCONFIRMED_CLOSE
        } else if self.belongs_to_chat {
            "Closing stops what this terminal, or the chat it belongs to, is still running."
        } else {
            "Closing stops what is still running in this terminal."
        })
        .into()
    }

    /// The question about a terminal the daemon couldn't be reached about
    /// doesn't offer to stop asking: it follows the one about active
    /// processes, which does. Once that is turned off, neither is asked.
    fn offers_dont_ask_again(&self) -> bool {
        self.active && self.detail.is_none() && !self.unconfirmed
    }

    /// The report can offer to close beside what it names.
    fn offers_leaving(&self) -> bool {
        self.detail.is_some() && (!self.unreadable.is_empty() || self.abandon_exited)
    }

    /// What the dialog asks: whether to close beside processes left running
    /// (and, once the person said yes, that close under way), a report of why
    /// the pane was kept, or whether to stop the processes.
    fn question(&self) -> dialog_ui::Question {
        if self.offers_leaving() {
            dialog_ui::Question::LeaveTerminalProcessesRunning
        } else if self.detail.is_some() {
            dialog_ui::Question::TerminalPaneKept
        } else if !self.active && (!self.leave.is_empty() || self.abandon_exited) {
            dialog_ui::Question::LeaveTerminalProcessesRunning
        } else {
            dialog_ui::Question::CloseActiveTerminal
        }
    }
}

/// What closing a terminal that runs `programs` stops. `None` when none could
/// be named.
fn stops_running(programs: &[String], belongs_to_chat: bool) -> Option<String> {
    let listed = listed(programs)?;
    let (are, them) = match programs {
        [_] => ("is", "it"),
        _ => ("are", "them"),
    };
    let chat = if belongs_to_chat {
        ", and anything the chat it belongs to still runs"
    } else {
        ""
    };
    Some(format!(
        "{listed} {are} still running in this terminal. Closing stops {them}{chat}."
    ))
}

/// How long the question may wait for the names it says.
const NAMES_WITHIN: Duration = Duration::from_secs(3);

/// What runs in each of `terminals`, by name. Those of which that can't be
/// told are left out, as by a background service from before it could be
/// asked: closing still asks.
fn running_in(endpoint: PaneEndpoint, terminals: Vec<TerminalId>) -> Vec<Running> {
    let deadline = Instant::now() + NAMES_WITHIN;
    let Some(path) = endpoint
        .ok()
        .and_then(|endpoint| endpoint.existing_socket_path().ok())
    else {
        return Vec::new();
    };
    ControlClient::connect_before(&path, deadline)
        .and_then(|mut client| client.terminals_running(terminals, deadline))
        .unwrap_or_else(|error| {
            tracing::debug!(%error, "what runs in terminals could not be named");
            Vec::new()
        })
}

/// [`running_in`] one terminal.
fn running_in_one(endpoint: PaneEndpoint, terminal: TerminalId) -> Vec<String> {
    let running = running_in(endpoint, vec![terminal]).into_iter();
    running
        .filter(|one| one.terminal == terminal)
        .flat_map(|one| one.programs)
        .collect()
}

impl Cagents {
    /// Reads what runs in the terminals among `cards`, for a question that
    /// closes them together to name. It opens without waiting for that.
    pub(super) fn read_terminals_running(
        &mut self,
        cards: impl IntoIterator<Item = CardId>,
    ) -> Task<Message> {
        self.terminal_close_state.running.clear();
        self.terminal_close_state.running_read += 1;
        let read = self.terminal_close_state.running_read;
        let mut devices: Vec<(crate::device::DeviceKey, Vec<TerminalId>)> = Vec::new();
        for card in cards {
            let Some(terminal) = self.card_terminal(card) else {
                continue;
            };
            let device = self.card_device(card);
            match devices.iter_mut().find(|(one, _)| *one == device) {
                Some((_, terminals)) => terminals.push(terminal),
                None => devices.push((device, vec![terminal])),
            }
        }
        Task::batch(devices.into_iter().map(|(device, terminals)| {
            let endpoint = crate::device::registry().resolve(device);
            cosmic::task::future(async move {
                let running = tokio::task::spawn_blocking(move || running_in(endpoint, terminals));
                Message::TerminalsRunning {
                    read,
                    running: running.await.unwrap_or_default(),
                }
            })
        }))
    }

    /// Takes the answer to [`Self::read_terminals_running`], unless another
    /// question has asked since.
    pub(super) fn terminals_running(&mut self, read: u64, running: Vec<Running>) {
        if read == self.terminal_close_state.running_read {
            self.terminal_close_state.running.extend(running);
        }
    }

    /// What a question that closes `cards` says of what runs in their
    /// terminals. It says something from the start, so that the names, which
    /// come later, don't move its buttons. `working` are those already said to
    /// have an agent at work.
    pub(super) fn terminals_running_row(
        &self,
        cards: impl IntoIterator<Item = CardId>,
        working: &[CardId],
    ) -> Option<Element<'_, Message>> {
        let (mut terminals, mut others) = (Vec::new(), false);
        for card in cards {
            match self.card_terminal(card) {
                Some(terminal) if !working.contains(&card) => terminals.push(terminal),
                Some(_) => others = true,
                // An agent's console counts as a terminal too.
                None => {
                    others |= (self.card_state(card))
                        .is_some_and(|card| matches!(card.kind, CardKind::Terminal(_)));
                }
            }
        }
        let read = &self.terminal_close_state.running;
        let (said, running) = running_note(&terminals, others, read)?;
        Some(if running {
            notice_warning(said)
        } else {
            notice_body(said)
        })
    }

    /// The terminal `card` shows, unless an agent runs in it, which the
    /// question names itself.
    fn card_terminal(&self, card: CardId) -> Option<TerminalId> {
        let (terminal, kind) = project_ui::card_session(self.card_state(card)?)?;
        (kind == crate::worktree_deletion::SessionKind::Terminal).then_some(terminal)
    }
}

/// What closing `terminals` stops, by what was `read` of them, and whether
/// that is anything. `None` of no terminals. `others` close with them, of which
/// this says nothing.
fn running_note(
    terminals: &[TerminalId],
    others: bool,
    read: &[Running],
) -> Option<(String, bool)> {
    let read: Vec<&Running> = (terminals.iter())
        .filter_map(|terminal| read.iter().find(|one| one.terminal == *terminal))
        .collect();
    let them = match (terminals.len(), others) {
        (0, _) => return None,
        (1, false) => "the terminal",
        (1, true) => "the other terminal",
        (_, false) => "the terminals",
        (_, true) => "the other terminals",
    };
    let busy = read.iter().filter(|one| !one.programs.is_empty()).count();
    let programs: Vec<&String> = read.iter().flat_map(|one| &one.programs).collect();
    Some(match listed(&programs) {
        Some(listed) => {
            let are = if programs.len() == 1 { "is" } else { "are" };
            let one = if busy == 1 && terminals.len() > 1 {
                "one of "
            } else {
                ""
            };
            (
                format!("{listed} {are} still running in {one}{them}."),
                true,
            )
        }
        None if read.len() == terminals.len() => (format!("Nothing is running in {them}."), false),
        None => (format!("Anything running in {them} stops."), false),
    })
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
    /// Something runs in it: these programs, where they could be named.
    Active(Vec<String>),
    Stale,
    /// The owner correlated a refusal before any cleanup could take effect.
    SourceChanged,
    /// The owning daemon answered and the terminal is proven gone. Nothing was
    /// stopped: there is nothing left to stop.
    NotHosted,
    NotHostedWithBasis(super::shared_views::TerminalRemovalReceipt),
    /// Not proven gone, for the reason given. Nothing was sent to the terminal.
    Kept(KeptPane),
    /// The daemon answered: the root exited, but lingering process membership
    /// could not be proved, so nothing was signalled.
    Unconfirmed {
        reason: String,
        processes: Vec<crate::terminal::ipc::LostProcess>,
    },
    Unreachable(String),
}

#[derive(Debug, Clone)]
pub enum CompletedCloseOutcome {
    Closed,
    ClosedWithBasis(super::shared_views::TerminalRemovalReceipt),
    NotHostedWithBasis(super::shared_views::TerminalRemovalReceipt),
    /// As [`CloseOutcome::Active`].
    Active(HostSessionProof, Vec<String>),
    Kept {
        proof: HostSessionProof,
        kept: KeptPane,
    },
    Unconfirmed {
        proof: HostSessionProof,
        reason: String,
        processes: Vec<crate::terminal::ipc::LostProcess>,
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
    /// Where the open question takes the keyboard back.
    pub(super) fn terminal_close_focus(&self) -> Option<widget::Id> {
        let intent = self.terminal_close_state.intent.as_ref()?;
        Some(
            intent
                .question()
                .initial_focus_if(!intent.pending, cancel_id(), confirm_id()),
        )
    }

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
            && self.terminal_close_state.queued.commit_delivered_for(card)
            && !self.removal_owner_running(card)
        {
            self.abandon_removal(card);
            advanced = true;
        }
        // A pane hidden for a close that ended some other way, or was
        // dropped, comes back.
        let stranded: Vec<_> = self
            .terminal_close_state
            .hidden
            .iter()
            .copied()
            .filter(|card| {
                !self.removal_owner_running(*card)
                    && !self.terminal_close_state.closed_cards.contains(card)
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
            self.terminal_close_state.held_answer.take()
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
                self.terminal_close_state
                    .hidden
                    .iter()
                    .copied()
                    .find(|card| self.terminal_close_state.closed_cards.contains(card))
            })
            .flatten();
        advanced |= waiting.is_some();
        let removal = waiting.map_or_else(Task::none, |card| self.request_card_removal(card));
        let (returns, removed_returns) = self.take_away_returns_after_removal();
        advanced |= removed_returns || !self.terminal_close_state.kept_panes.is_empty();
        let kept = Task::batch([held, self.return_kept_panes(), removal, returns]);
        let queued = self.terminal_close_state.queued.len();
        if queued == 0 {
            (kept, advanced)
        } else {
            let next = self.next_queued_card_close();
            (
                Task::batch([kept, next]),
                advanced || queued != self.terminal_close_state.queued.len(),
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
        self.terminal_close_state
            .queued
            .update(Transition::RemovalAbandoned(card));
        self.terminal_close_state.closed_cards.remove(&card);
        self.terminal_close_state.proven_gone_cards.remove(&card);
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
        if self.terminal_close_state.kept_panes.is_empty() {
            return Task::none();
        }
        // A dialog that came back with the pane keeps the keyboard; the pane
        // takes it back when the dialog closes.
        if self.modal_is_open() {
            self.workspace.take_widget_focus_request();
        }
        let kept = std::mem::take(&mut self.terminal_close_state.kept_panes);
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
        if self.terminal_close_state.hidden.contains(&card) {
            return Task::none();
        }
        let Ok(update) = self.workspace.hide_card(card) else {
            return Task::none();
        };
        self.terminal_close_state.hidden.insert(card);
        self.settle_hidden_pane(card, update)
    }

    /// Settles the strip and the keyboard once `card` was taken out of sight.
    pub(super) fn settle_hidden_pane(
        &mut self,
        card: CardId,
        update: ViewportUpdate,
    ) -> Task<Message> {
        let viewport = self.apply_viewport(update, false, DurableChange::None);
        match self.workspace.focused() {
            // The keyboard went to the pane beside it, or is owed to a chat
            // still starting there until its input is drawn.
            Some(next) if next != card => {
                self.input_focus.keyboard_owed = self.owes_chat_input(next).then_some(next);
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
        self.terminal_close_state.hidden.contains(&card) || self.returned_close_is_hidden(card)
    }

    /// Re-hides the panes still closing after the strip was rebuilt, as a
    /// worktree or project switch does.
    pub(super) fn rehide_closing_panes(&mut self) {
        let returned = self.returned_closes();
        for card in self.terminal_close_state.hidden.iter().chain(&returned) {
            // A pane in another strip is hidden again when its strip is built.
            let _ = self.workspace.hide_card(*card);
        }
        self.rehide_put_away();
    }

    /// Returns a pane hidden for a close that didn't complete. The strip
    /// changes now; the rest of the window catches up at the end of the
    /// update.
    fn bring_back_closing_pane(&mut self, card: CardId) {
        if !self.terminal_close_state.hidden.remove(&card) {
            return;
        }
        // One ended without its tab shows what kept it.
        self.put_away.remove(card);
        if let Some(update) = self.workspace.show_card(card) {
            self.terminal_close_state.kept_panes.push(update);
        }
    }

    /// Lists `card`, which is closing, for Reopen closed pane to bring back
    /// where it was, unless there is nothing to bring back. Its filing is read,
    /// so this comes before anything forgets it.
    fn offer_reopening(&mut self, card: CardState) {
        let id = card.id;
        // Nothing of a terminal proven gone is left to bring back. Reopening
        // could only run its saved command again, unasked. Nor of a pane
        // that gave way to another holding its conversation, or that goes
        // while another holds it, as a closed pane a shared view put back
        // does once its conversation has reopened.
        if self.terminal_close_state.proven_gone_cards.remove(&id)
            || self.reopen_superseded(id)
            // Reopened, an install, a clone or a sign-in would run again, unasked.
            || matches!(
                &card.kind,
                CardKind::Terminal(session) if runs_errand(&session.launch)
            )
            || self.conversation_open_elsewhere(&card).is_some()
        {
            return;
        }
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
        let destination = self.closed_pane_destination(id);
        self.log_closed_pane(card, destination);
    }

    /// Lists `card` among the panes Reopen closed pane brings back.
    fn log_closed_pane(&mut self, card: CardState, destination: Option<WorkspaceDestination>) {
        self.put_away.note_closed(card.id);
        if card.kind == CardKind::Settings {
            self.note_closed_page(card.id);
        }
        self.recently_closed.push((card, destination));
        if self.recently_closed.len() > 32 {
            self.recently_closed.remove(0);
        }
    }

    /// Closes the chat `card` when the strip on screen isn't its own, as one
    /// put away in another channel is. Its conversation ends separately, as
    /// for any chat close.
    pub(super) fn remove_offstrip_chat(&mut self, card: CardId) -> Option<Task<Message>> {
        let closed = self
            .card_state(card)
            .filter(|state| state.existence.is_open())?
            .clone();
        let destination = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&card))
            .map(|channel| WorkspaceDestination::Channel(channel.id));
        let retired = self.retire_offstrip_card(card);
        if self
            .card_state(card)
            .is_some_and(|state| state.existence.is_open())
        {
            return None;
        }
        self.log_closed_pane(closed, destination);
        Some(Task::batch([retired, self.next_queued_card_close()]))
    }

    /// Whether something is still working towards removing `card` once its
    /// reservation has reached the commit.
    fn removal_owner_running(&self, card: CardId) -> bool {
        self.terminal_close_state
            .intent
            .as_ref()
            .is_some_and(|intent| intent.card == card)
            || self.terminal_close_state.completed_release == Some(card)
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
        let asking = self
            .terminal_close_state
            .intent
            .as_ref()
            .map(|intent| intent.card);
        let dirty = self
            .dialogs
            .dirty_repository_close
            .iter()
            .flat_map(|close| std::iter::once(close.card).chain(close.remaining.iter().copied()));
        reserved
            .into_iter()
            .chain(asking)
            .chain(self.terminal_close_state.completed_release)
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
                && (terminal
                    || reserved == Some(*running)
                    || !self.terminal_close_state.hidden.contains(running))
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
            && !self.terminal_close_state.hidden.contains(&blocker)
            && !self.chrome_ui.closing_group.contains(&blocker)
            && !self
                .dialogs
                .dirty_repository_close
                .as_ref()
                .is_some_and(|close| close.card == blocker || close.remaining.contains(&blocker))
    }

    /// The close `card`'s, just asked for, has to wait for. Asked again while it
    /// waits on a reservation nothing will commit, as its notice says it may
    /// be, it waits no longer: the stranded pane stays open.
    pub(super) fn close_to_wait_for(&mut self, card: CardId) -> Option<CardId> {
        let blocker = self.close_blocking(card)?;
        if !self.terminal_close_state.queued.contains(card) || !self.removal_stranded(blocker) {
            return Some(blocker);
        }
        tracing::warn!(%blocker, "gave up a pane removal that was never committed");
        self.abandon_removal(blocker);
        self.close_blocking(card)
    }

    /// Queues `card`'s close behind `blocker`'s and tells the reader what it
    /// waits for, so a Close that can't start yet is never silent.
    pub(super) fn queue_card_close_behind(&mut self, card: CardId, blocker: CardId, unasked: bool) {
        self.queue_card_close(card, unasked);
        let name = self.pane_name(blocker);
        let me = self.pane_name(card);
        let message = if self
            .dialogs
            .dirty_repository_close
            .as_ref()
            .is_some_and(|close| close.card == blocker || close.remaining.contains(&blocker))
        {
            format!("{me} closes once you decide what to do with the unsaved changes in {name}.")
        } else if self.chrome_ui.closing_group.contains(&blocker) {
            format!("{me} closes once the panes already closing have gone.")
        } else if self
            .terminal_close_state
            .intent
            .as_ref()
            .is_some_and(|intent| intent.card == blocker && !intent.pending)
        {
            format!("{me} closes once you answer the question about {name}.")
        } else if self
            .terminal_close_state
            .intent
            .as_ref()
            .is_some_and(|intent| intent.card == blocker)
            || self.terminal_close_state.completed_release == Some(blocker)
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
        self.report_close_waiting(card, message);
    }

    /// Queues `card`'s close behind the question a closing chat is asking,
    /// and says so.
    pub(super) fn queue_card_close_behind_question(&mut self, card: CardId, unasked: bool) {
        self.queue_card_close(card, unasked);
        let me = self.pane_name(card);
        let asked = self
            .chat_close_asking()
            .and_then(|chat| self.notice_pane_name(chat))
            .unwrap_or_else(|| "the chat that is closing".to_owned());
        self.report_close_waiting(
            card,
            format!("{me} closes once you answer the question about {asked}."),
        );
    }

    fn report_close_waiting(&mut self, card: CardId, message: String) {
        self.status = Some(
            TransientNotice::warning(Raised::Asked, message)
                .with_key(NoticeKey::CloseWaiting(card)),
        );
    }

    /// Says why Close kept `card` open, under the pane's own key: a later
    /// Close replaces the report, and the pane closing withdraws it.
    pub(super) fn report_close_kept(&mut self, card: CardId, notice: TransientNotice) {
        self.status = Some(notice.with_key(NoticeKey::CloseKept(card)));
    }

    /// Says why Close kept `card` open while `condition` holds, withdrawing
    /// the report automatically once `condition` clears.
    pub(super) fn report_close_kept_while(
        &mut self,
        card: CardId,
        condition: CloseKeptCondition,
        notice: TransientNotice,
    ) {
        self.report_close_kept(card, notice.while_close_kept(condition));
    }

    /// [`Self::notice_pane_name`], or "another pane" for one without a name.
    pub(super) fn pane_name(&self, card: CardId) -> String {
        self.notice_pane_name(card)
            .unwrap_or_else(|| "another pane".to_owned())
    }

    /// Whether `card`'s close only waits its turn behind another pane's, with
    /// nothing of its own started. Its Close stays available: pressed again,
    /// it says what it waits for, or stops waiting on a stranded removal.
    pub(super) fn close_waiting_its_turn(&self, card: CardId) -> bool {
        self.terminal_close_state.queued.contains(card)
            && !self.closes_under_way().any(|running| running == card)
            && !self.chat_close_owned(card)
            && !self.chat_has_parked_runtime(card)
    }

    /// `card`'s close starts now, so it no longer waits its turn: the queue
    /// must not start it a second time.
    pub(super) fn stop_waiting_to_close(&mut self, card: CardId) {
        self.terminal_close_state
            .queued
            .update(Transition::Withdraw(card));
        self.resolve_notice(NoticeKey::CloseWaiting(card));
    }

    /// Whether the next queued pane has to wait: for a close under way, or for
    /// whatever would drop the message that starts it. The update tail tries
    /// again once none of them hold.
    fn close_queue_held(&self) -> bool {
        self.closes_under_way().next().is_some()
            || self.window_exit.update_prepared
            || self.modal_is_open()
            || self.chrome_ui.is_open()
    }

    pub(super) fn queue_card_close(&mut self, card: CardId, unasked: bool) {
        let preserve_source = self.shared_views.removals.contains_key(&card);
        self.terminal_close_state
            .queued
            .update(Transition::Enqueue(QueuedCardClose {
                card,
                unasked,
                preserve_source,
            }));
    }

    pub(super) fn next_queued_card_close(&mut self) -> Task<Message> {
        // Starting a pane runs a whole update, which comes back here. This loop
        // already moves on from whatever that update settles.
        if self
            .terminal_close_state
            .queued
            .update(Transition::BeginDrain)
            != Effect::DrainQueue
        {
            return Task::none();
        }
        let mut tasks = Vec::new();
        let mut kept = Vec::new();
        while !self.close_queue_held() {
            let Effect::ClosePane(QueuedCardClose {
                card,
                unasked,
                preserve_source,
            }) = self
                .terminal_close_state
                .queued
                .update(Transition::TakeNext)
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
                    // Its close was decided when it was asked for.
                    Message::EndCard(card)
                })
            });
            // Both stand: neither pane's reason may go unsaid.
            match (earlier_notice, self.status.is_some()) {
                (Some(earlier), true) => self.report_notice(earlier),
                (earlier, false) => self.status = earlier,
                (None, true) => {}
            }
            // Started, it holds the queue until it settles. Otherwise it was
            // turned away, and nothing else would tell the reader.
            if !self.close_queue_held()
                && open(self)
                && !self.pane_close_owned(card)
                && !self.terminal_close_state.held_chats.contains_key(&card)
                && !self.close_held(card)
            {
                kept.push(card);
            }
        }
        self.terminal_close_state
            .queued
            .update(Transition::EndDrain);
        // Each turned-away pane's own reason, if it has one, is already a
        // notice under its key. A pane without one is named, so the reader
        // knows which to close again.
        for card in kept {
            if self.notice_stands(NoticeKey::CloseKept(card)) {
                continue;
            }
            let notice = TransientNotice::warning(
                Raised::Asked,
                format!(
                    "{} was kept open. Close it again.",
                    self.notice_pane_subject(card)
                ),
            )
            .with_key(NoticeKey::CloseKept(card));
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
        self.terminal_close_state
            .intent
            .as_ref()
            .is_some_and(|intent| {
                intent.card == card && intent.pending && !intent.active && intent.detail.is_none()
            })
            || self.terminal_close_state.completed_release == Some(card)
            || self.terminal_close_state.queued.contains(card)
            || self.terminal_close_state.held_chats.contains_key(&card)
            || self.close_held(card)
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
        self.terminal_close_state
            .intent
            .as_ref()
            .is_some_and(CloseIntent::shows_dialog)
    }

    /// Gives a visible close dialog the keyboard traversal to restore when it
    /// closes, in place of the one it recorded while a popup had suppressed
    /// it. Returns whether a dialog took it.
    pub(super) fn adopt_terminal_close_keyboard_nav(&mut self, restore: bool) -> bool {
        match self.terminal_close_state.intent.as_mut() {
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
            || self.terminal_close_state.queued.contains(card)
            || self.chat_close_asked(card)
    }

    /// Whether the person closed `card` here and it only has yet to go. One a
    /// question is still open about may be kept, and nobody asked for a tidied
    /// one to go.
    pub(super) fn closing_as_asked(&self, card: CardId) -> bool {
        let questioned = self
            .terminal_close_state
            .intent
            .as_ref()
            .is_some_and(|intent| intent.card == card && intent.shows_dialog() && !intent.pending)
            || self.chat_close_asked(card);
        self.pane_close_owned(card)
            && !questioned
            && self.terminal_close_state.tidying != Some(card)
    }

    /// The title of the terminal close dialog on screen, if one is.
    #[cfg(test)]
    pub(super) fn terminal_close_dialog_title(&self) -> Option<String> {
        self.terminal_close_state
            .intent
            .as_ref()
            .filter(|_| self.terminal_close_dialog_visible())
            .map(CloseIntent::title)
    }

    /// The daemon has been asked to close this pane's terminal and hasn't said
    /// how that went.
    pub(super) fn terminal_close_pending(&self, card: CardId) -> bool {
        self.terminal_close_state
            .intent
            .as_ref()
            .is_some_and(|intent| intent.card == card && intent.pending)
            || self.terminal_close_state.completed_release == Some(card)
    }

    /// The daemon has been asked to close some terminal and hasn't said how
    /// that went, whether or not a dialog shows it. An update that took the
    /// window now would find the terminal gone and its pane still saved.
    pub(super) fn terminal_closing_in_background(&self) -> bool {
        self.terminal_close_state
            .intent
            .as_ref()
            .is_some_and(|intent| intent.pending)
            || self.terminal_close_state.completed_release.is_some()
    }

    /// A chat was closed and waits for its views to agree. An update that took
    /// the window now would bring it back with nothing said.
    pub(super) fn chat_closes_held(&self) -> bool {
        !self.terminal_close_state.held_chats.is_empty()
    }

    /// Closes a fenced pane, whatever its kind, or a kept copy of a draft,
    /// like any other pane - it leaves the shared view and can be reopened
    /// from recently closed - but asks nothing of its agent. Its saved
    /// session is unconfirmed or held only as saved draft data.
    pub(super) fn close_fenced_card(&mut self, card: CardId) -> Option<Task<Message>> {
        self.close_only_removes_pane(card)
            .then(|| self.request_card_removal(card))
    }

    /// Whether closing `card` leaves its agent as it is, as a fenced pane or
    /// a kept copy of a draft does.
    pub(super) fn close_only_removes_pane(&self, card: CardId) -> bool {
        self.shared_views.quarantined.contains(&card) || self.is_retained_chat_copy(card)
    }

    pub(super) fn begin_card_close(&mut self, card: CardId) -> Task<Message> {
        self.reset_shared_removal_for_new_close(card);
        self.close_card_as(card, !self.asks(QUESTION), false)
    }

    /// Closes `card` as its Close control does, for something else the reader
    /// asked for that leaves it no purpose. Behind another pane's close it
    /// waits its turn without saying so, as they pressed no Close.
    pub(super) fn close_card_in_turn(&mut self, card: CardId) -> Task<Message> {
        if self.chat_close_dialog_visible() || self.another_close_under_way(card) {
            self.reset_shared_removal_for_new_close(card);
            self.queue_card_close(card, false);
            return Task::none();
        }
        self.begin_card_close(card)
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

    /// Closes `card` once it has served its purpose, as a sign-in that worked
    /// has, for a reader who pressed no Close. What its terminal started may
    /// be theirs by now, as the browser a sign-in opened is, so the daemon is
    /// asked first, whether or not the strip on screen has the pane, and only
    /// its word that nothing runs closes it. Anything else leaves the pane as
    /// it is, with nothing said.
    pub(super) fn tidy_ended_terminal(&mut self, card: CardId) -> Task<Message> {
        if self.tidying_waits(card) || self.pane_close_owned(card) {
            return Task::none();
        }
        // What the pane holds, or where else it shows, isn't known.
        if self.shared_views.quarantined.contains(&card)
            || self.shared_views.held_ended.contains(&card)
            || self.shared_views_unanswered()
            || self.pane_transfer_pending(card)
        {
            return Task::none();
        }
        let Some(session) = self.ended_terminal(card).cloned() else {
            return Task::none();
        };
        self.reset_shared_removal_for_new_close(card);
        // Close would say why it kept the pane; nobody pressed it here.
        let earlier = self.status.take();
        let captured = self.prepare_shared_removal(card);
        self.status = earlier;
        if !captured {
            self.reset_shared_removal_for_new_close(card);
            return Task::none();
        }
        self.terminal_close_state.tidying = Some(card);
        self.release_ended_pane(card, session, false)
    }

    /// Whether [`Self::tidy_ended_terminal`] would leave `card` for now, as
    /// another pane is closing or an update is taking the window, which a
    /// close started now would stop.
    pub(super) fn tidying_waits(&self, card: CardId) -> bool {
        self.window_exit.update_prepared
            || self.chat_close_dialog_visible()
            || self.another_close_under_way(card)
    }

    /// Settles [`Self::tidy_ended_terminal`] with the daemon's answer.
    fn tidied_terminal(
        &mut self,
        card: CardId,
        result: Result<CompletedCloseOutcome, String>,
    ) -> Task<Message> {
        let (basis, absent) = match result {
            Ok(CompletedCloseOutcome::Closed) => (None, false),
            Ok(CompletedCloseOutcome::ClosedWithBasis(basis)) => (Some(basis), false),
            Ok(CompletedCloseOutcome::NotHostedWithBasis(basis)) => (Some(basis), true),
            kept => {
                tracing::debug!(%card, ?kept, "kept a finished terminal's pane");
                self.reset_shared_removal_for_new_close(card);
                return self.next_queued_card_close();
            }
        };
        // Another window changed the pane meanwhile, so it is theirs.
        if let Some(basis) = basis
            && !self.accept_shared_removal_receipt(card, basis)
        {
            self.reset_shared_removal_for_new_close(card);
            return self.next_queued_card_close();
        }
        // The strip can have changed while the daemon answered.
        if !self.workspace.order().any(|id| id == card) {
            return Task::batch([
                self.retire_offstrip_card(card),
                self.next_queued_card_close(),
            ]);
        }
        if absent {
            self.terminal_close_state.proven_gone_cards.insert(card);
        }
        self.terminal_close_state.closed_cards.insert(card);
        self.request_card_removal(card)
    }

    /// Asks the daemon to release the terminal that ended as `session` in
    /// `card`, ending what still runs for it only if `allow_active`.
    fn release_ended_pane(
        &mut self,
        card: CardId,
        session: TerminalSession,
        allow_active: bool,
    ) -> Task<Message> {
        let authority = self.terminal_cleanup_authority(card);
        let endpoint = self.card_endpoint(card);
        self.terminal_close_state.completed_release = Some(card);
        cosmic::task::future(async move {
            let source = session.clone();
            let result = tokio::task::spawn_blocking(move || {
                let terminal = source.id;
                let result =
                    release_ended_terminal(endpoint, source, &authority, allow_active, &[])?;
                Ok(match result {
                    CompletedCloseOutcome::Active(proof, _) => {
                        CompletedCloseOutcome::Active(proof, running_in_one(endpoint, terminal))
                    }
                    result => result,
                })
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
        })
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
        let kept = self.keep_unsent_on_close(card);
        self.chat_discard(card);
        self.teardown_removed_card(card);
        // A closed card is never reopened, so its filing and admission are spent.
        let durable = Arc::make_mut(&mut self.durable);
        durable.card_scopes.remove(&card);
        durable.pending_chat_admissions.remove(&card);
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
        self.report_kept_chat_work(&[(card, kept)]);
        Task::batch([emptied, self.sync_chrome()])
    }

    fn close_card_as(&mut self, card: CardId, allow_active: bool, unasked: bool) -> Task<Message> {
        // Any pane waits behind a chat's question, so no second dialog opens
        // underneath it and takes its keys. A chat whose close is held goes on
        // by itself; only one closed without asking has something to add.
        if self.chat_close_asked(card) || (!unasked && self.chat_close_held(card)) {
            return Task::none();
        }
        if self.chat_close_dialog_visible() {
            self.queue_card_close_behind_question(card, unasked);
            return Task::none();
        }
        if let Some(closed) = self.close_fenced_card(card) {
            return closed;
        }
        if self.pane_transfer_pending(card) {
            let notice = TransientNotice::warning(
                Raised::Asked,
                format!(
                    "{} is moving to a channel. Wait for the move to finish before closing it.",
                    self.notice_pane_subject(card)
                ),
            );
            self.report_close_kept_while(card, CloseKeptCondition::Transferring, notice);
            return Task::none();
        }
        if let Some(reason) = self.review_checkout_blocker(card) {
            self.report_close_kept_while(
                card,
                CloseKeptCondition::ReviewCheckout,
                TransientNotice::warning(Raised::Asked, reason),
            );
            return Task::none();
        }
        // Wait for the close under way, rather than have it refuse this pane at
        // the end of its own close.
        if let Some(blocker) = self.close_to_wait_for(card) {
            self.queue_card_close_behind(card, blocker, unasked);
            return Task::none();
        }
        self.stop_waiting_to_close(card);
        // This pane's own close is already running or asking, or the daemon has
        // answered and only its removal is left.
        if self
            .terminal_close_state
            .intent
            .as_ref()
            .is_some_and(|intent| intent.card == card)
            || self.terminal_close_state.completed_release == Some(card)
            || self.terminal_close_state.closed_cards.contains(&card)
        {
            return Task::none();
        }
        // Before its removal is captured, which takes what its start settles.
        // Pressed again while it waits for a start, it still does.
        if self.terminal_start_unsettled(card)
            || (self.close_held(card) && self.terminal_start_in_flight(card))
        {
            self.hold_close(card, CloseWait::Start, unasked);
            return Task::none();
        }
        if !self.prepare_shared_removal(card)
            && !self.close_despite_refused_capture(card, allow_active, unasked)
        {
            return self.close_chat_again_later(card, unasked);
        }
        // Closing here only asks nothing of the daemon: what the pane ran
        // stays for the windows that still show it, or is released once its
        // views have said none does.
        if self.closes_here_only(card) {
            self.terminal_close_state.closed_cards.insert(card);
            return self.request_card_removal(card);
        }
        if let Some(session) = self.ended_terminal(card).cloned() {
            let release = self.release_ended_pane(card, session, allow_active);
            let out_of_sight = if allow_active {
                self.hide_closing_pane(card)
            } else {
                Task::none()
            };
            return Task::batch([out_of_sight, release]);
        }
        if let Some(CardState {
            kind: CardKind::Terminal(session),
            ..
        }) = self.card_state(card)
            && let Some(proof) = session.continuity.live_proof().or_else(|| {
                self.terminal_close_state
                    .uncertain_proofs
                    .get(&card)
                    .cloned()
            })
        {
            let uncertain = self
                .terminal_close_state
                .uncertain_proofs
                .contains_key(&card);
            let probe_only = (uncertain && session.continuity.live_proof().is_some())
                || self.shared_terminal_removal_needs_receipt(card);
            self.terminal_close_state.intent = Some(CloseIntent {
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
                lingering: Vec::new(),
                running: Vec::new(),
                abandon_exited: false,
                allow_active: false,
                // Cagents lost contact with its daemon, so it may still be
                // running: Close asks, then closes the pane and stops it once
                // the daemon answers.
                unconfirmed: uncertain && !probe_only,
                leaves_running: false,
                active: uncertain && !probe_only,
                detail: None,
                belongs_to_chat: self.holds_agent(card),
                restore_keyboard_nav: self.core.keyboard_nav(),
            });
            if self
                .terminal_close_state
                .intent
                .as_ref()
                .unwrap()
                .unconfirmed
            {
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
        if self.terminal_close_state.completed_release == Some(card) {
            self.terminal_close_state.completed_release = None;
        }
        let tidying = self
            .terminal_close_state
            .tidying
            .take_if(|tidied| *tidied == card)
            .is_some();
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
        if tidying {
            return self.tidied_terminal(card, result);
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
                    self.terminal_close_state.proven_gone_cards.insert(card);
                }
                self.terminal_close_state.closed_cards.insert(card);
                self.request_card_removal(card)
            }
            Ok(CompletedCloseOutcome::Closed) => {
                self.terminal_close_state.closed_cards.insert(card);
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
                let notice = TransientNotice::warning(
                    Raised::Asked,
                    format!(
                        "{} changed before it could close, so it was kept open. Try closing it again.",
                        self.notice_pane_subject(card)
                    ),
                );
                self.report_close_kept(card, notice);
                Task::batch([
                    self.readmit_shared_terminal_after_source_refusal(card),
                    self.next_queued_card_close(),
                ])
            }
            Ok(CompletedCloseOutcome::Active(proof, running)) => {
                self.bring_back_closing_pane(card);
                let asked = self.ask_completed_terminal_close(card, session, proof, None);
                if let Some(intent) = &mut self.terminal_close_state.intent {
                    intent.running = running;
                }
                asked
            }
            Ok(CompletedCloseOutcome::Kept { proof, kept }) if !kept.unreadable.is_empty() => {
                self.bring_back_closing_pane(card);
                self.ask_completed_terminal_close(card, session, proof, Some(kept))
            }
            Ok(CompletedCloseOutcome::Unconfirmed {
                proof,
                reason,
                processes,
            }) => {
                self.bring_back_closing_pane(card);
                self.ask_unconfirmed_exited_terminal_close(card, session, proof, reason, processes)
            }
            // This window can never prove it gone: the pane stays, saying
            // where it can be closed, rather than owe a release it can't make.
            Ok(CompletedCloseOutcome::Kept { kept, .. })
                if super::daemon_recovery::never_provable_here(&kept).is_some() =>
            {
                self.bring_back_closing_pane(card);
                let message = match self.notice_pane_name(card) {
                    Some(pane) => format!("{pane}: {}", kept.shown()),
                    None => kept.shown(),
                };
                self.report_close_kept(card, TransientNotice::warning(Raised::Asked, message));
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
            .map(|kept| (Some(kept.shown()), kept.unreadable))
            .unwrap_or_default();
        self.terminal_close_state.intent = Some(CloseIntent {
            card,
            terminal: session.id,
            proof,
            completed_source: Some(session),
            saved_source: None,
            probe_only: false,
            generation: 0,
            restore_card: self.workspace.focused(),
            belongs_to_chat: self.holds_agent(card),
            restore_keyboard_nav: self.core.keyboard_nav(),
            pending: false,
            active: detail.is_none(),
            detail,
            unreadable,
            leave: Vec::new(),
            lingering: Vec::new(),
            running: Vec::new(),
            abandon_exited: false,
            allow_active: false,
            unconfirmed: false,
            leaves_running: false,
        });
        self.core.set_keyboard_nav(false);
        self.open_terminal_close_question()
    }

    fn ask_unconfirmed_exited_terminal_close(
        &mut self,
        card: CardId,
        session: TerminalSession,
        proof: HostSessionProof,
        reason: String,
        processes: Vec<crate::terminal::ipc::LostProcess>,
    ) -> Task<Message> {
        let detail = format_unconfirmed_exited_detail(&reason, &processes);
        self.terminal_close_state.intent = Some(CloseIntent {
            card,
            terminal: session.id,
            proof,
            completed_source: Some(session),
            saved_source: None,
            probe_only: false,
            generation: 0,
            restore_card: self.workspace.focused(),
            belongs_to_chat: self.holds_agent(card),
            restore_keyboard_nav: self.core.keyboard_nav(),
            pending: false,
            active: false,
            detail: Some(detail),
            unreadable: Vec::new(),
            leave: Vec::new(),
            lingering: processes,
            running: Vec::new(),
            abandon_exited: true,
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
        let intent = self
            .terminal_close_state
            .intent
            .take()
            .expect("a close is under way");
        if intent.shows_dialog() {
            self.core.set_keyboard_nav(intent.restore_keyboard_nav);
        }
        self.terminal_close_state.attempts.remove(&intent.terminal);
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
        if intent.abandon_exited {
            // It asks the daemon that hosts it to let it go, and stops
            // nothing, in a version that doesn't know the request either.
            release.abandon = true;
            release.proof = Some(intent.proof.clone());
            release.allow_active = false;
        }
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
        let matches = self
            .terminal_close_state
            .intent
            .as_ref()
            .is_some_and(|intent| {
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
                .terminal_close_state
                .intent
                .as_ref()
                .is_some_and(|intent| {
                    self.terminal_close_state
                        .attempts
                        .contains(&intent.terminal)
                });
        if !matches {
            // The pane holds another terminal now, which the person wasn't
            // asked about: nothing is closed, and the dialog says so.
            let intent = self.terminal_close_state.intent.as_mut().unwrap();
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

    /// Whether `card`'s start is under way, or over here while the registry
    /// has yet to list the pane with what it started. One it couldn't save is
    /// for the person to retry.
    pub(super) fn terminal_start_unsettled(&self, card: CardId) -> bool {
        self.pending_terminal_spawn(card)
            || self.terminal_insert_unanswered(card)
            || (terminal_continuity(self.card_state(card))
                .is_some_and(|continuity| continuity.live_proof().is_some())
                && self.terminal_save_reservation(card).is_some()
                && !self.terminal_save_failed(card))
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
        if self.terminal_close_state.hidden.contains(&card)
            && self
                .workspace
                .pending_close()
                .is_some_and(|pending| pending.unmounting != card)
        {
            return Task::none();
        }
        // A pane in another channel or worktree strip is not mounted in the
        // workspace strip, so retire it directly rather than asking the strip
        // for a focus-handoff reservation. Unknown cards fall through to the
        // strip so they still report the error and advance any queued closes.
        if self.card_state(card).is_some() && !self.workspace.order().any(|id| id == card) {
            let placement_only = self.close_only_removes_pane(card)
                || self.shared_views.detached_closes.contains_key(&card)
                || self.closes_here_only(card);
            if !placement_only
                && (self
                    .card_state(card)
                    .is_some_and(|state| matches!(state.kind, CardKind::Chat(_)))
                    || self.chat_has_parked_runtime(card))
            {
                return self.begin_chat_close(card);
            }
            return self.commit_offstrip_removal(card);
        }
        let reservation = match self.workspace.pending_close() {
            Some(handoff) if handoff.unmounting == card => Ok(handoff),
            // An application page such as Settings is a visit, and so is a
            // file, a comparison or a pull request: closing it takes the user
            // back to the pane they came to it from, not on to a chat they
            // haven't asked for. A window a page opened gives way to that
            // page.
            _ => {
                let back = self
                    .card_state(card)
                    .is_some_and(|state| {
                        state.kind.is_utility()
                            || matches!(
                                state.kind,
                                CardKind::Repository(_) | CardKind::PullRequests(_)
                            )
                    })
                    .then(|| self.workspace.arrived_from(card))
                    .flatten()
                    .or_else(|| self.page_opener(card));
                self.workspace.request_close_returning_to(card, back)
            }
        };
        match reservation {
            Ok(handoff) => {
                // A fresh commit is on its way to this reservation.
                self.terminal_close_state
                    .queued
                    .update(Transition::RemovalScheduled);
                self.card_removal(handoff)
            }
            Err(error) => {
                self.abandon_removal(card);
                tracing::warn!(%error, "pane removal was refused");
                let message =
                    super::shared_views::pane_kept(self.notice_pane_name(card).as_deref());
                self.report_close_kept(card, TransientNotice::error(Raised::Asked, message));
                // Nothing will settle this close, so the queue moves on now. It
                // waits by itself for a removal still on its way.
                self.next_queued_card_close()
            }
        }
    }

    /// Commits the removal of `card`, which the strip on screen doesn't have,
    /// as [`Self::commit_card_removal`] does for one it has.
    fn commit_offstrip_removal(&mut self, card: CardId) -> Task<Message> {
        // Its checkout can have been given something to do while the close
        // was decided.
        if let Some(reason) = self.review_checkout_blocker(card) {
            self.abandon_removal(card);
            self.report_close_kept_while(
                card,
                CloseKeptCondition::ReviewCheckout,
                TransientNotice::warning(Raised::Asked, reason),
            );
            return self.next_queued_card_close();
        }
        self.terminal_close_state.closed_cards.remove(&card);
        self.terminal_close_state.hidden.remove(&card);
        if let Some(state) = self.card_state(card).cloned() {
            self.offer_reopening(state);
        }
        let terminal = match self.card_state(card).map(|state| &state.kind) {
            Some(CardKind::Terminal(session)) => Some(session.id),
            _ => None,
        };
        let retired = self.retire_offstrip_card(card);
        if self
            .card_state(card)
            .is_some_and(|state| state.existence.is_open())
        {
            // Refused after all, so nothing is owed and nothing reopens.
            self.recently_closed.retain(|(closed, _)| closed.id != card);
            self.abandon_removal(card);
            return Task::batch([retired, self.next_queued_card_close()]);
        }
        if let Some(terminal) = terminal {
            self.terminal_recovery.retained_outputs.remove(&terminal);
        }
        let release = self.commit_terminal_release(card);
        self.persist();
        // A project closed in another window waits for its open editors.
        let projects = if self.project_ui.closing.is_empty() {
            Task::none()
        } else {
            self.complete_closed_projects()
        };
        Task::batch([retired, release, projects]).chain(self.next_queued_card_close())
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
            self.input_focus.keyboard_owed = self.owes_chat_input(next).then_some(next);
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
            self.report_close_kept_while(
                id,
                CloseKeptCondition::ReviewCheckout,
                TransientNotice::warning(Raised::Asked, reason),
            );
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
        // Read while the pane still shows what was opened there.
        let edit_opener = self.edit_to_close_to(id);
        let update = match self.workspace.commit_close(id) {
            Ok(update) => {
                self.terminal_close_state.hidden.remove(&id);
                if !replacing {
                    self.forget_stop_of_removed(id);
                }
                update
            }
            Err(error) => {
                let notice = TransientNotice::error(
                    Raised::Asked,
                    format!(
                        "{} couldn't be closed, so it was kept open. Close it again.",
                        self.notice_pane_subject(id)
                    ),
                )
                .with_workspace_error(error.to_string());
                self.report_close_kept(id, notice);
                return None;
            }
        };
        let handed_to = handoff
            .map(|handoff| handoff.target)
            .filter(|target| !replacing && *target != crate::workspace::FocusTarget::Unchanged);
        if handed_to.is_some() {
            // Answered below, where a control chosen since the close began
            // keeps the keyboard; the strip's own request would take it.
            self.workspace.take_widget_focus_request();
        }
        // Read before anything persists the scope, which prunes the
        // closed card from its channel's membership.
        let emptied = if replacing {
            Task::none()
        } else {
            self.close_emptied_channels(&[id])
        };
        let kept = self.keep_unsent_on_close(id);
        if let Some(card) =
            closed_descriptor.filter(|_| !replacing || kept != super::chat_ui::KeptWork::Nothing)
        {
            self.offer_reopening(card);
        }
        // Its daemon's answer was only for this close. A pane the registry
        // keeps after all comes back as one that hasn't been closed, so
        // Close works on it again and it shows its ended shell (#3266).
        self.chat_discard(id);
        self.report_kept_chat_work(&[(id, kept)]);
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
        self.teardown_removed_card(id);
        if let Some(CardKind::Terminal(session)) = self.card_state(id).map(|card| &card.kind) {
            let terminal = session.id;
            self.terminal_recovery.retained_outputs.remove(&terminal);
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
                match kind {
                    // The close dropped the list read for the pane asked for.
                    CardKind::Work => self.open_candidates(None),
                    kind => match self.project_page.project() {
                        Some(project) if kind == CardKind::Settings => {
                            self.open_project_page(project)
                        }
                        _ => self.open_utility_card(kind),
                    },
                }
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
        let focus = handed_to.map_or_else(Task::none, |target| {
            let focus = self.focus_pane_keyboard_after_close(target);
            // A comparison opened from an edit card closes back to the card,
            // unless its reader has carried on in the chat.
            match edit_opener {
                Some(chat) if self.workspace.focused() == Some(chat) => {
                    focus.chain(self.show_opened_edit(chat))
                }
                _ => focus,
            }
        });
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
            .terminal_close_state
            .intent
            .as_ref()
            .is_some_and(|intent| intent.pending)
        {
            return Task::none();
        }
        let Some(intent) = self.terminal_close_state.intent.take() else {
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
            self.terminal_close_state.attempts.remove(&intent.terminal);
        }
        self.core.set_keyboard_nav(intent.restore_keyboard_nav);
        let card = resolve_restore_card(intent.restore_card, Some(intent.card), |card| {
            self.workspace.order().any(|id| id == card)
        });
        if let Some(card) = card {
            let _ = self.workspace.focus(card);
        }
        match card {
            Some(card) if !self.modal_is_open() => self.focus_pane_keyboard(card),
            _ => self.focus_after_dialog(),
        }
        .chain(self.next_queued_card_close())
    }

    pub(super) fn confirm_terminal_close(&mut self) -> Task<Message> {
        let Some(intent) = self.terminal_close_state.intent.as_ref() else {
            return Task::none();
        };
        if !intent.pending && intent.offers_leaving() {
            return if intent.abandon_exited {
                self.close_abandoning_exited()
            } else {
                self.close_leaving_unreadable()
            };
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
        let Some(intent) = self.terminal_close_state.intent.as_mut() else {
            return Task::none();
        };
        let named = std::mem::take(&mut intent.unreadable);
        intent.leave.extend(named);
        intent.detail = None;
        // An active terminal still asks, as any Close does, unless the
        // person chose not to be asked.
        self.start_terminal_close(!self.asks(QUESTION))
    }

    /// "Close anyway" on an exited-root terminal whose lingering processes
    /// couldn't be proved to belong to it. Retires the hosted terminal record
    /// without signalling any lingering processes.
    fn close_abandoning_exited(&mut self) -> Task<Message> {
        let Some(intent) = self.terminal_close_state.intent.as_mut() else {
            return Task::none();
        };
        intent.detail = None;
        intent.active = false;
        self.start_terminal_close(true)
    }

    fn start_terminal_close(&mut self, allow_active: bool) -> Task<Message> {
        let Some(intent) = self.terminal_close_state.intent.as_ref() else {
            return Task::none();
        };
        if intent.pending || intent.detail.is_some() {
            return Task::none();
        }
        if !target_matches(intent, self.card_state(intent.card))
            && !exited_target_matches(intent, self.card_state(intent.card))
        {
            let intent = self.terminal_close_state.intent.as_mut().unwrap();
            intent.abandon_exited = false;
            intent.lingering.clear();
            intent.detail = Some(TERMINAL_CHANGED_NOTHING_CLOSED.into());
            self.core.set_keyboard_nav(false);
            return self.open_terminal_close_question();
        }
        if !self.terminal_close_state.attempts.insert(intent.terminal) {
            let intent = self.terminal_close_state.intent.as_mut().unwrap();
            intent.abandon_exited = false;
            intent.lingering.clear();
            intent.detail = Some(
                "A close was already attempted, so the pane was kept until Cagents knows how it ended."
                    .into(),
            );
            self.core.set_keyboard_nav(false);
            return self.open_terminal_close_question();
        }
        self.terminal_close_state.generation = self.terminal_close_state.generation.wrapping_add(1);
        let intent = self.terminal_close_state.intent.as_mut().unwrap();
        // Exit events may arrive before this request completes. Only the PTY
        // owner's kill receipt identifies an intentional exit; pending intent
        // alone must never suppress a concurrent crash or a rejected close.
        intent.pending = true;
        intent.allow_active = allow_active;
        intent.generation = self.terminal_close_state.generation;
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
                let outcome = revalidate_and_close(
                    endpoint,
                    &intent,
                    allow_active,
                    &authority,
                    last_worker.as_ref(),
                );
                match outcome {
                    CloseOutcome::Active(_) => {
                        CloseOutcome::Active(running_in_one(endpoint, intent.terminal))
                    }
                    outcome => outcome,
                }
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
        let Some(intent) = self.terminal_close_state.intent.as_ref() else {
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
            let intent = self.terminal_close_state.intent.as_ref().unwrap();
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
            let intent = self.terminal_close_state.intent.as_ref().unwrap();
            identity_matches
                && match &outcome {
                    CloseOutcome::SourceChanged => self.source_changed_elsewhere(card),
                    CloseOutcome::Unreachable(_) => {
                        intent.abandon_exited
                            || (intent.allow_active && (!intent.probe_only || unasked))
                    }
                    CloseOutcome::Kept(kept) => {
                        !intent.abandon_exited
                            && kept.unreadable.is_empty()
                            && super::daemon_recovery::never_provable_here(kept).is_none()
                            && intent.allow_active
                            && !intent.probe_only
                    }
                    CloseOutcome::Stale => {
                        !intent.abandon_exited
                            && intent.allow_active
                            && intent.completed_source.is_some()
                    }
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
            self.shared_removal_refused(card);
        }
        // A close that opens nothing: every other outcome brings the pane back
        // with a question or a report. One that waits for a start under way
        // has to begin to now, as this answer says nothing of what runs after.
        let settles_quietly = closes_anyway
            || match outcome {
                CloseOutcome::NotHosted => identity_matches && (still_saved || starting),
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
        if self.terminal_close_state.hidden.contains(&card)
            && self.modal_beside_terminal_close_is_open()
            && !settles_quietly
        {
            self.terminal_close_state.held_answer = Some(HeldCloseAnswer {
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
            if intent.probe_only
                && !intent.abandon_exited
                && matches!(outcome, CloseOutcome::Unreachable(_))
            {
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
            let intent = self.terminal_close_state.intent.as_mut().unwrap();
            intent.restore_card = self.workspace.focused();
            intent.restore_keyboard_nav = self.core.keyboard_nav();
            intent.pending = false;
            intent.active = true;
            intent.unconfirmed = true;
            intent.leaves_running = intent.probe_only && shared_probe;
            self.core.set_keyboard_nav(false);
            return self.open_terminal_close_question();
        }
        let intent = self.terminal_close_state.intent.as_ref().unwrap();
        match outcome {
            CloseOutcome::NotHosted if identity_matches && still_saved && !starting => {
                if intent.shows_dialog() {
                    self.core.set_keyboard_nav(intent.restore_keyboard_nav);
                }
                self.terminal_close_state.intent = None;
                // No request was sent, so nothing is outstanding for the fence.
                self.terminal_close_state.attempts.remove(&terminal);
                self.terminal_close_state.closed_cards.insert(card);
                self.terminal_close_state.proven_gone_cards.insert(card);
                self.request_card_removal(card)
            }
            CloseOutcome::Closed if identity_matches => {
                if intent.shows_dialog() {
                    self.core.set_keyboard_nav(intent.restore_keyboard_nav);
                }
                self.terminal_close_state.intent = None;
                // Answered, so nothing is outstanding for the fence to hold. A
                // pane the workspace then won't remove can be closed again.
                self.terminal_close_state.attempts.remove(&terminal);
                self.terminal_close_state.closed_cards.insert(card);
                self.request_card_removal(card)
            }
            CloseOutcome::Active(running) if identity_matches => {
                // The owner positively declined to close: a later explicit Close
                // may issue a fresh, independently fenced request.
                self.terminal_close_state.attempts.remove(&terminal);
                self.bring_back_closing_pane(card);
                let intent = self.terminal_close_state.intent.as_mut().unwrap();
                intent.restore_card = self.workspace.focused();
                intent.restore_keyboard_nav = self.core.keyboard_nav();
                intent.pending = false;
                intent.abandon_exited = false;
                intent.lingering.clear();
                intent.active = true;
                intent.running = running;
                self.core.set_keyboard_nav(false);
                self.open_terminal_close_question()
            }
            // Nothing was hosted for it yet, so there was nothing to stop. What
            // runs once it has started is asked about then.
            CloseOutcome::NotHosted if starting && identity_matches => {
                self.bring_back_closing_pane(card);
                self.finish_terminal_close_dialog();
                self.hold_close(card, CloseWait::Start, false);
                Task::none()
            }
            outcome => {
                let source_changed = matches!(&outcome, CloseOutcome::SourceChanged);
                let abandoned = intent.abandon_exited;
                // `Stale` and a mismatched identity both mean the request was
                // never applied to the card's terminal, so nothing is left
                // outstanding for the fence to hold. A rejected abandon_exited
                // attempt likewise reports its refusal cleanly without leaving
                // the pane's attempt fence wedged.
                if !matches!(outcome, CloseOutcome::Unreachable(_)) || abandoned {
                    self.terminal_close_state.attempts.remove(&terminal);
                }
                self.bring_back_closing_pane(card);
                let intent = self.terminal_close_state.intent.as_mut().unwrap();
                intent.restore_card = self.workspace.focused();
                intent.restore_keyboard_nav = self.core.keyboard_nav();
                intent.pending = false;
                intent.unreadable = match &outcome {
                    CloseOutcome::Kept(kept) => kept.unreadable.clone(),
                    _ => Vec::new(),
                };
                match &outcome {
                    CloseOutcome::Unconfirmed { processes, .. } => {
                        intent.abandon_exited = true;
                        intent.lingering = processes.clone();
                    }
                    _ => {
                        intent.abandon_exited = false;
                        intent.lingering.clear();
                    }
                }
                intent.detail = Some(match outcome {
                    CloseOutcome::Closed
                    | CloseOutcome::ClosedWithBasis(_)
                    | CloseOutcome::NotHostedWithBasis(_)
                    | CloseOutcome::Active(_)
                    | CloseOutcome::Stale
                    | CloseOutcome::SourceChanged
                    | CloseOutcome::NotHosted
                    // What was asked about isn't what the pane holds now.
                    | CloseOutcome::Unreachable(_) => TERMINAL_CHANGED.into(),
                    CloseOutcome::Kept(kept) => kept.shown(),
                    CloseOutcome::Unconfirmed { reason, processes } => {
                        format_unconfirmed_exited_detail(&reason, &processes)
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
        let Some(question) = self
            .terminal_close_state
            .intent
            .as_ref()
            .map(CloseIntent::question)
        else {
            return Task::none();
        };
        self.open_question(question, cancel_id(), confirm_id())
    }

    pub(super) fn terminal_close_dialog(&self) -> Option<Element<'_, Message>> {
        let intent = self.terminal_close_state.intent.as_ref()?;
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
        // Read as the dialog is drawn: the agent may have its answer since.
        if intent.active && intent.detail.is_none() && !intent.unconfirmed {
            let waits = self
                .agent_waits_on_person(intent.card)
                .then_some("Its agent is waiting for your answer.");
            let handed_out = self
                .agent_works_for_another(intent.card)
                .then_some(super::chat_close::HANDED_OUT);
            rows.extend(
                [waits, handed_out]
                    .into_iter()
                    .flatten()
                    .map(|line| crate::design::body(line).into()),
            );
        }
        // A detail is an outcome the dialog is reporting, not a question it is
        // asking: it offers one way out rather than a refusal beside a
        // destructive button that can never be pressed. The dismissal keeps
        // the cancel id so focus traversal stays one rule for both shapes.
        // Keeping the pane stays the focused, first choice; closing beside
        // processes Close couldn't rule out is the deliberate one.
        let actions = if intent.offers_leaving() {
            super::dialog_ui::confirmation_actions(
                crate::ui_controls::button::secondary("Keep pane")
                    .id(cancel_id())
                    .on_press_maybe((!intent.pending).then_some(Message::CancelTerminalClose)),
                crate::ui_controls::button::destructive("Close anyway")
                    .id(confirm_id())
                    .on_press_maybe((!intent.pending).then_some(Message::ConfirmTerminalClose)),
            )
        } else if intent.detail.is_some() {
            super::dialog_ui::closing_actions(
                None,
                [crate::ui_controls::button::primary("Dismiss")
                    .id(cancel_id())
                    .on_press_maybe((!intent.pending).then_some(Message::CancelTerminalClose))
                    .into()],
            )
        } else {
            super::dialog_ui::confirmation_actions_beside(
                intent
                    .offers_dont_ask_again()
                    .then(|| self.dont_ask_again_control(QUESTION, !intent.pending)),
                crate::ui_controls::button::secondary("Cancel")
                    .id(cancel_id())
                    .on_press_maybe((!intent.pending).then_some(Message::CancelTerminalClose)),
                crate::ui_controls::button::destructive("Close")
                    .id(confirm_id())
                    .on_press_maybe(
                        (!intent.pending && intent.active).then_some(Message::ConfirmTerminalClose),
                    ),
            )
        };
        // A long reason the daemon kept the pane scrolls; the answers stay
        // in reach.
        Some(super::dialog_ui::confirmation_surface(
            intent.question(),
            widget::column::with_children(rows).spacing(space::M),
            actions,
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

/// What to call `process`. Its whole command line may hold a secret, and in
/// that line a folder with a space looks like the end of the program's name.
fn lost_process_name(process: &crate::terminal::ipc::LostProcess) -> Option<String> {
    let started = process.command.split_whitespace().next().unwrap_or("");
    let file = started.rsplit('/').next().unwrap_or(started);
    let known = process.name.as_str();
    let same = !file.is_empty() && (file.starts_with(known) || known.starts_with(file));
    // What Node.js calls itself since version 24.
    if same || (known == "MainThread" && crate::terminal::running::interpreter(file)) {
        let command = std::slice::from_ref(&process.command);
        return crate::terminal::running::name(command, None, known);
    }
    (!known.is_empty()).then(|| known.to_owned())
}

fn leave_lingering_title(processes: &[crate::terminal::ipc::LostProcess]) -> String {
    match processes {
        [] => "Close pane and leave lingering processes running?".into(),
        [process] => {
            let label = lost_process_name(process)
                .unwrap_or_else(|| format!("PID {}", process.process.pid));
            format!("Close pane and leave {label} running?")
        }
        _ => format!(
            "Close pane and leave {} processes running?",
            processes.len()
        ),
    }
}

fn format_unconfirmed_exited_detail(
    reason: &str,
    processes: &[crate::terminal::ipc::LostProcess],
) -> String {
    const LISTED_PROCESSES: usize = 5;
    if processes.is_empty() {
        tracing::warn!(%reason, "exited terminal cleanup remained unconfirmed with no listed processes");
        return "The shell has ended, but background processes may still be running. Close the pane anyway to leave them running, or keep it open and try again.".to_owned();
    }
    let mut lines = vec![
        if processes.iter().all(|process| process.proved) {
            "The shell has ended, but these processes run as another user and can't be stopped here:"
        } else {
            "The shell has ended, but these processes may still be running in the background and won't be stopped:"
        }
        .to_owned(),
    ];
    for process in processes.iter().take(LISTED_PROCESSES) {
        lines.push(format!(
            "- {} (PID {})",
            lost_process_name(process).as_deref().unwrap_or("process"),
            process.process.pid
        ));
    }
    if processes.len() > LISTED_PROCESSES {
        lines.push(format!("- and {} more", processes.len() - LISTED_PROCESSES));
    }
    lines.push(String::new());
    lines.push(
        "Stop them yourself and try again, or close the pane anyway to leave them running."
            .to_owned(),
    );
    lines.join("\n")
}

/// Closing a terminal ends its processes, but the pane can be opened again:
/// a routine question, unlike a report or Close anyway, which keep focus on
/// keeping the pane.
pub(super) const QUESTION: settings::Confirmation = settings::Confirmation::CloseActiveTerminal;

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
        Ok(TerminalCloseResult::Active) => CloseOutcome::Active(Vec::new()),
        Ok(TerminalCloseResult::Unconfirmed { reason, processes }) => {
            CloseOutcome::Unconfirmed { reason, processes }
        }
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

/// Lets the ended terminal `intent` names go, as the person chose although
/// processes it started may run on. It stops nothing.
fn abandon_exited(
    endpoint: PaneEndpoint,
    intent: &CloseIntent,
    authority: &super::shared_views::TerminalCleanupAuthority,
) -> CloseOutcome {
    let Some(source) = intent
        .completed_source
        .as_ref()
        .or(intent.saved_source.as_ref())
    else {
        return CloseOutcome::Stale;
    };
    let mut client = match connect_for_terminal_close(endpoint) {
        Ok(client) => client,
        Err(error) => return error.outcome(),
    };
    if client.proof() != &intent.proof || !intent.proof.is_complete() {
        return CloseOutcome::Stale;
    }
    let basis = match authority.read_basis(&mut client, source) {
        Ok(basis) => basis,
        Err(error) => return abandon_failed(error),
    };
    if matches!(
        basis,
        crate::workspace_model::views::TerminalRemovalBasis::Absent { .. }
    ) {
        return match super::daemon_recovery::prove_not_hosted_for(
            endpoint,
            source,
            &intent.leave,
            authority,
        ) {
            Ok(basis) => CloseOutcome::NotHostedWithBasis(basis),
            Err(kept) => CloseOutcome::Kept(kept),
        };
    }
    if !authority.permits_resolved(&basis) {
        return CloseOutcome::SourceChanged;
    }
    let shared = authority.capture().is_some() || authority.worker().is_some();
    let result = client.abandon_exited_terminal(
        source.clone(),
        shared.then(|| basis.clone()),
        authority.capture().cloned(),
    );
    match result {
        Ok(TerminalCloseResult::Unknown(reason)) => not_abandoned(&reason),
        Err(error) => abandon_failed(error),
        answered => match source_close_outcome(answered) {
            CloseOutcome::Closed => CloseOutcome::ClosedWithBasis(authority.receipt(basis)),
            outcome => outcome,
        },
    }
}

/// What letting an ended terminal go, whatever it left running, comes to when
/// the daemon couldn't be asked, or refused.
fn abandon_failed(error: crate::control::ControlError) -> CloseOutcome {
    if error.is_transport_loss() || error.may_have_been_carried_out() {
        return CloseOutcome::Unreachable(error.to_string());
    }
    match source_close_outcome(Err(error)) {
        // It answered, and wouldn't.
        CloseOutcome::Unreachable(reason) => not_abandoned(&reason),
        outcome => outcome,
    }
}

/// The daemon kept a terminal the person chose to close whatever it left
/// running, as one that is running again. Close finds out what it is now.
fn not_abandoned(reason: &str) -> CloseOutcome {
    tracing::warn!(%reason, "terminal was not let go");
    CloseOutcome::Kept(
        "This terminal may still be running, so the pane was kept. Close it again to see what it runs."
            .into(),
    )
}

fn revalidate_and_close(
    endpoint: PaneEndpoint,
    intent: &CloseIntent,
    allow_active: bool,
    authority: &super::shared_views::TerminalCleanupAuthority,
    last_worker: Option<&crate::workspace_model::views::TerminalRemovalBasis>,
) -> CloseOutcome {
    if intent.abandon_exited {
        return abandon_exited(endpoint, intent, authority);
    }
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
                    match super::daemon_recovery::prove_gone_or_end_held_agent(
                        endpoint,
                        source,
                        &intent.leave,
                        authority,
                        allow_active,
                    ) {
                        Ok(basis) => CloseOutcome::NotHostedWithBasis(basis),
                        Err(kept) => kept_or_active(kept, allow_active),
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
            basis = Some(super::daemon_recovery::prove_gone_or_end_held_agent(
                endpoint,
                source,
                leave,
                authority,
                allow_active,
            )?);
            Ok(())
        },
    );
    match (outcome, basis) {
        (CloseOutcome::NotHosted, Some(basis)) => CloseOutcome::NotHostedWithBasis(basis),
        (CloseOutcome::Kept(kept), _) => kept_or_active(kept, allow_active),
        (outcome, _) => outcome,
    }
}

/// A pane kept for its own agent, which runs on without its console, asks as
/// any working agent's does before it ends the agent.
fn kept_or_active(kept: KeptPane, allow_active: bool) -> CloseOutcome {
    if !allow_active && crate::close_proof::kept_for_held_agent(&kept) {
        CloseOutcome::Active(Vec::new())
    } else {
        CloseOutcome::Kept(kept)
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
            match super::daemon_recovery::prove_gone_or_end_held_agent(
                endpoint,
                &source,
                leave,
                authority,
                allow_active,
            ) {
                Ok(basis) => CompletedCloseOutcome::NotHostedWithBasis(basis),
                Err(kept) if !allow_active && crate::close_proof::kept_for_held_agent(&kept) => {
                    CompletedCloseOutcome::Active(client.proof().clone(), Vec::new())
                }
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
        TerminalCloseResult::Active => Ok(CompletedCloseOutcome::Active(
            client.proof().clone(),
            Vec::new(),
        )),
        TerminalCloseResult::Unconfirmed { reason, processes } => {
            Ok(CompletedCloseOutcome::Unconfirmed {
                proof: client.proof().clone(),
                reason,
                processes,
            })
        }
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
            Ok(CompletedCloseOutcome::Active(..)) => ReleaseOutcome::still_active(),
            Ok(CompletedCloseOutcome::Kept { kept, .. }) => {
                kept_release_outcome(kept, !release.leave.is_empty())
            }
            Ok(CompletedCloseOutcome::Unconfirmed { reason, .. }) => ReleaseOutcome::failed(reason),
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
        lingering: Vec::new(),
        running: Vec::new(),
        abandon_exited: release.abandon,
        allow_active: release.allow_active,
        unconfirmed: false,
        leaves_running: false,
        belongs_to_chat: false,
        restore_keyboard_nav: false,
    };
    // A terminal whose connection was lost is only ever proved gone, as a
    // close in the foreground does, unless the person chose to close it
    // anyway, which the release then owes without the probe.
    let outcome = revalidate_and_close(
        endpoint,
        &intent,
        // One that may only prove its terminal gone ends no agent either.
        release.allow_active && !release.probe_only,
        authority,
        release.last_worker.as_ref(),
    );
    // Another daemon answers than the one that hosted it. What is left is to
    // prove it gone, which stops nothing either.
    let gone_since = release.abandon && matches!(outcome, CloseOutcome::Stale);
    let outcome = if gone_since {
        let intent = CloseIntent {
            abandon_exited: false,
            probe_only: true,
            ..intent
        };
        revalidate_and_close(
            endpoint,
            &intent,
            false,
            authority,
            release.last_worker.as_ref(),
        )
    } else {
        outcome
    };
    match outcome {
        CloseOutcome::ClosedWithBasis(receipt) | CloseOutcome::NotHostedWithBasis(receipt) => {
            ReleaseOutcome::Released(Some(receipt))
        }
        CloseOutcome::Closed | CloseOutcome::NotHosted => ReleaseOutcome::Released(None),
        CloseOutcome::SourceChanged => ReleaseOutcome::SourceChanged,
        CloseOutcome::Active(_) => ReleaseOutcome::still_active(),
        CloseOutcome::Stale => ReleaseOutcome::failed("the daemon hosts it differently".into()),
        // One beside processes the person chose to leave running only ever
        // proves its terminal gone too.
        CloseOutcome::Kept(kept) => kept_release_outcome(
            kept,
            release.probe_only || gone_since || !release.leave.is_empty(),
        ),
        CloseOutcome::Unconfirmed { reason, .. } => ReleaseOutcome::failed(reason),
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
/// to, and any waits quietly while the daemon is away or an agent runs on
/// without the terminal: its pane is gone, and that agent is ended where it
/// is listed. One this window can never prove gone, as a session's own
/// window, can't be made here at all. Anything else is a failure the window
/// tells of as it keeps trying.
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
    if crate::close_proof::kept_for_held_agent(&kept) {
        return ReleaseOutcome::still_active();
    }
    let still_runs = [
        crate::close_proof::STILL_HOSTED,
        crate::close_proof::CONTINUED,
    ]
    .contains(&kept.reason.as_str());
    if probe_only && kept.unreadable.is_empty() && still_runs {
        ReleaseOutcome::still_active()
    } else {
        ReleaseOutcome::failed(kept.shown())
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
        .filter(|listed| listed.same_terminal(source))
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
        CloseOutcome::Active(_) | CloseOutcome::Stale => None,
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
                        TerminalCloseResult::Active => CloseOutcome::Active(Vec::new()),
                        TerminalCloseResult::Unconfirmed { reason, processes } => {
                            CloseOutcome::Unconfirmed { reason, processes }
                        }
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
                TerminalCloseResult::Active => CloseOutcome::Active(Vec::new()),
                TerminalCloseResult::Unconfirmed { reason, processes } => {
                    CloseOutcome::Unconfirmed { reason, processes }
                }
                TerminalCloseResult::Unknown(detail) => CloseOutcome::Unreachable(detail),
            },
        )
    };
    run().unwrap_or_else(CloseOutcome::Unreachable)
}

#[cfg(test)]
pub(in crate::app) mod tests;

#[cfg(test)]
mod device_tests;
