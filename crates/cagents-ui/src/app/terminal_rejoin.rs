//! Terminals that lost their connection rejoin what the daemon still hosts.
//!
//! A terminal's client gives its connection up a few seconds after it drops,
//! and the pane's one recovery attempt follows at once, while whatever cut
//! it, a sleeping computer or a lost link to a device, is usually still in
//! the way. Its process may run on untouched meanwhile. So the window looks
//! for each such terminal and attaches to it if the same daemon still hosts
//! it: once the daemon answers again, once the computer wakes, and, while an
//! attempt reaches no daemon at all, again shortly and then once a minute,
//! as it does for chats.
//!
//! While a terminal on another device waits on that, its pane says so
//! instead of offering Retry, which could only fail the same way, and the
//! window's banner says once what can't be reached. Each pane follows its
//! own device, not the window's. A daemon that answers without the
//! terminal, or a device that's back without its daemon, gives the pane its
//! Retry back: what happens next is the reader's decision. A pane on this
//! computer keeps Retry throughout, as it can start the daemon that
//! rejoining never will.
//!
//! Rejoining is attach-only. It reaches only a daemon that already runs,
//! over a device's no-start bridge in a device window, and only the exact
//! terminal the pane was showing, as that daemon still hosts it. It never
//! starts a daemon or launches a command.
use super::device_keys::PaneEndpoint;
use super::*;
use crate::device::DeviceEndpoint;

/// Terminal rejoin, background release, retained-output, and chat-to-terminal
/// handoff recovery state owned by [`Cagents`].
#[derive(Default)]
pub(super) struct RecoveryState {
    /// Terminals waiting to rejoin what the daemon still hosts, and those
    /// rejoining now (see `terminal_rejoin`).
    pub(super) rejoins: Rejoins,
    /// The last screen of each terminal that lost its connection and comes
    /// back by itself, which its pane shows meanwhile.
    lost_screens: HashMap<CardId, TerminalSurface>,
    /// Closed panes' terminals the window is releasing in the background
    /// (see `terminal_release`).
    pub(super) releases: terminal_release::Releases,
    pub(super) recovery_attempts: HashSet<TerminalId>,
    /// Restored ended terminals whose final screen the daemon was asked for.
    pub(super) retained_outputs: HashMap<TerminalId, terminal_end_ui::RetainedOutput>,
    /// Terminals whose handoff the daemon has yet to be told is saved, each
    /// with the daemon that hosted it, or none once it ended.
    pub(super) pending_handoffs: HashMap<TerminalId, Option<HostSessionProof>>,
    /// The handoffs above recorded while an acknowledgement was under way. Its
    /// flush may predate them, so its answer doesn't settle them.
    pub(super) handoffs_since_commit: HashSet<TerminalId>,
    /// The handoffs above that a user's return to terminal started, with their
    /// cards, until a flush has saved them. Others are ordinary terminal starts.
    pub(super) unsaved_chat_returns: HashMap<TerminalId, CardId>,
    pub(super) handoff_commit_inflight: bool,
}

impl RecoveryState {
    /// Records that `session` awaits a flush and then an acknowledgement.
    pub(super) fn owe_handoff(&mut self, session: &TerminalSession) {
        self.pending_handoffs
            .insert(session.id, session.continuity.live_proof());
        if self.handoff_commit_inflight {
            self.handoffs_since_commit.insert(session.id);
        }
    }
}

#[cfg(test)]
mod recovery_state_tests {
    use super::*;

    #[test]
    fn default_recovery_state_starts_empty() {
        let state = RecoveryState::default();
        assert!(state.recovery_attempts.is_empty());
        assert!(state.lost_screens.is_empty());
        assert!(state.retained_outputs.is_empty());
        assert!(state.pending_handoffs.is_empty());
        assert!(state.handoffs_since_commit.is_empty());
        assert!(state.unsaved_chat_returns.is_empty());
        assert!(!state.handoff_commit_inflight);
    }
}

/// When the window looks again after a round in which a terminal reached
/// no daemon: soon after the first, as the network may just be coming back,
/// then once a minute, as chats do.
const AGAIN: [Duration; 2] = [Duration::from_secs(15), Duration::from_secs(60)];
/// How many terminals rejoin at once.
const CONCURRENT: usize = 4;

/// Why a rejoin brought nothing back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// No daemon answered: the daemon, or the device that hosts it, is out
    /// of reach for now. The terminal waits for it.
    Unreached(String),
    /// The device answered, but no cagents daemon runs there. The pane
    /// keeps its Retry, and says why.
    NoDaemon(String),
    /// The daemon answered without the terminal, or refused to attach it.
    /// The pane keeps its Retry.
    Answered(String),
}

impl Refused {
    /// Why a connection to the daemon, or a request on it, failed: one that
    /// reached nothing, as when the device's link or the daemon's socket is
    /// gone, waits for it; a device whose no-start bridge found no daemon
    /// running is no outage; a daemon that answered and refused isn't either.
    pub(super) fn connecting(error: crate::control::ControlError, daemon_missing: bool) -> Self {
        use crate::control::ControlError;
        use crate::terminal_ipc::FrameError;
        let message = error.to_string();
        match error {
            ControlError::Connect(_)
            | ControlError::Configure(_)
            | ControlError::Frame(FrameError::Io(_))
            | ControlError::ReplyTimeout { .. }
            | ControlError::ConnectionClosed
                if daemon_missing =>
            {
                Self::NoDaemon(message)
            }
            ControlError::Connect(_)
            | ControlError::Configure(_)
            | ControlError::Frame(FrameError::Io(_))
            | ControlError::ReplyTimeout { .. }
            | ControlError::ConnectionClosed => Self::Unreached(message),
            _ => Self::Answered(message),
        }
    }
}

/// What a lost terminal's pane on another device shows while the window
/// brings it back by itself (see [`Cagents::terminal_rejoin_state`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TerminalRejoin {
    /// The pane's device is known to be out of reach: the window's banner
    /// says so of its primary, or the device isn't connected. The pane
    /// waits for it.
    Waiting,
    /// Nothing says the device is out of reach, and the window is
    /// reconnecting it. `attempting`: a look is out or queued now.
    Reconnecting { attempting: bool },
}

/// The terminals that are rejoining, or waiting to.
#[derive(Debug, Default)]
pub(super) struct Rejoins {
    /// Waiting their turn, in the order they go.
    queued: std::collections::VecDeque<CardId>,
    /// Rejoining now.
    in_flight: HashSet<CardId>,
    /// Whose last attempt reached no daemon, and so wait for one.
    unreached: HashSet<CardId>,
    /// The terminals a daemon answered for without them, which only the
    /// daemon answering again, a wake or the reader brings back up; and
    /// whether that was a device with no daemon running.
    answered: HashMap<CardId, (TerminalId, bool)>,
    /// Rounds in a row that ended with a terminal out of reach.
    misses: usize,
    /// The instant the timer that is out fires.
    due: Option<Instant>,
    /// The computer woke since the last look that found nothing to ask,
    /// so the network may still be coming back.
    woke: bool,
    /// Tests stand in for a device window, which a process selects once.
    #[cfg(test)]
    device_window: bool,
}

impl Cagents {
    /// Whether `card` is a terminal pane that failed because its connection
    /// to the daemon was lost, and that nothing else is putting back.
    fn terminal_rejoins(&self, card: CardId) -> Option<TerminalSession> {
        let state = self.card_state(card)?;
        let CardKind::Terminal(session) = &state.kind else {
            return None;
        };
        let lost = state.existence.is_open()
            && session.continuity.live_proof().is_some()
            && matches!(
                self.cards.get(&card),
                Some(CardRuntime::Failed(terminal_failure::Failure::Terminal(_)))
            )
            // The pane's connection, not its terminal, is what failed.
            && self.terminal_close_state.uncertain_proofs.contains_key(&card)
            && self.ended_terminal(card).is_none()
            && !self.terminal_start_in_flight(card)
            && !self.terminal_retry_pending(card)
            && !self.terminal_close_pending(card)
            && !self.pane_close_owned(card)
            && self.saved_terminal_current(card).is_none();
        lost.then(|| session.clone())
    }

    /// What `card`'s pane, on another device, shows in place of its failure
    /// while the window brings its terminal back by itself, if anything.
    ///
    /// It waits for its device while that device is known to be out of
    /// reach (see [`Self::device_out_of_reach`]). Otherwise, as just after
    /// a wake, it says it is reconnecting, rather than naming an outage
    /// nothing else on screen confirms. A fenced pane never rejoins, so its
    /// pane and tab say it is unavailable instead.
    pub(super) fn terminal_rejoin_state(&self, card: CardId) -> Option<TerminalRejoin> {
        let endpoint = self.card_endpoint(card);
        if !self.pane_rejoins_by_itself(&endpoint) || self.shared_views.quarantined.contains(&card)
        {
            return None;
        }
        let rejoins = &self.terminal_recovery.rejoins;
        let attempting = rejoins.in_flight.contains(&card) || rejoins.queued.contains(&card);
        let lost = || {
            self.terminal_rejoins(card).is_some_and(|session| {
                !rejoins
                    .answered
                    .get(&card)
                    .is_some_and(|(terminal, _)| *terminal == session.id)
            })
        };
        if self.device_out_of_reach(&endpoint) {
            return (attempting || lost()).then_some(TerminalRejoin::Waiting);
        }
        if attempting {
            return Some(TerminalRejoin::Reconnecting { attempting: true });
        }
        (rejoins.unreached.contains(&card) && lost())
            .then_some(TerminalRejoin::Reconnecting { attempting: false })
    }

    /// Whether `card`'s pane waits for its device (see
    /// [`Self::terminal_rejoin_state`]).
    #[cfg(test)]
    pub(super) fn terminal_waits_to_rejoin(&self, card: CardId) -> bool {
        self.terminal_rejoin_state(card) == Some(TerminalRejoin::Waiting)
    }

    /// Keeps what `card`'s terminal last showed, as its connection is given
    /// up, if its pane rejoins by itself.
    pub(super) fn keep_lost_screen(&mut self, card: CardId) {
        if !self.pane_rejoins_by_itself(&self.card_endpoint(card)) {
            return;
        }
        let Some(CardRuntime::Terminal(handle)) = self.cards.get(&card) else {
            return;
        };
        let frame = handle.frame();
        if !frame.detached && !frame.lines.is_empty() {
            let handle = handle.clone();
            self.terminal_recovery.lost_screens.insert(card, handle);
            // Nothing its menu offers can be done until it is back.
            self.terminal_ui
                .context
                .take_if(|context| context.card == card);
        }
    }

    /// What `card`'s terminal showed before its connection was lost, while
    /// the window brings it back by itself, and how that stands. The pane's
    /// own first attempt counts as reconnecting. Once the daemon answered
    /// without the terminal there is none: the pane offers Retry.
    pub(super) fn lost_screen(&self, card: CardId) -> Option<(&TerminalSurface, TerminalRejoin)> {
        let screen = self.terminal_recovery.lost_screens.get(&card)?;
        let CardKind::Terminal(session) = &self.card_state(card)?.kind else {
            return None;
        };
        if session.id != screen.terminal_id() {
            return None;
        }
        let state = match self.cards.get(&card)? {
            CardRuntime::Loading
                if self
                    .terminal_close_state
                    .uncertain_proofs
                    .contains_key(&card)
                    && !self.shared_views.quarantined.contains(&card)
                    && !self.terminal_recovery.rejoins.answered.contains_key(&card) =>
            {
                TerminalRejoin::Reconnecting { attempting: true }
            }
            CardRuntime::Failed(_) => self.terminal_rejoin_state(card)?,
            _ => return None,
        };
        Some((screen, state))
    }

    /// Lets go of the screen kept for `card`: its terminal is back, or its
    /// pane is gone.
    pub(super) fn drop_lost_screen(&mut self, card: CardId) {
        if let Some(screen) = self.terminal_recovery.lost_screens.remove(&card) {
            self.retire_terminal_surface(screen, false);
        }
    }

    /// The row `handle`, a new connection to the terminal `card` lost, has to
    /// be scrolled to for the reader to be where they were, unless that was
    /// at the end. Rows the terminal dropped since are no longer counted.
    pub(super) fn lost_scroll(&self, card: CardId, handle: &TerminalSurface) -> Option<u64> {
        let screen = self.terminal_recovery.lost_screens.get(&card)?;
        if screen.terminal_id() != handle.terminal_id() {
            return None;
        }
        let was = screen.frame().scroll;
        if !was.scrollable() || was.offset >= was.max_offset() {
            return None;
        }
        let now = handle.frame().scroll;
        Some(was.top().saturating_sub(now.pruned.max(was.pruned)))
    }

    /// The name of the device `card`'s terminal is on.
    pub(super) fn terminal_device_name(&self, card: CardId) -> String {
        device_name(&self.card_endpoint(card))
    }

    /// The reader would rather not wait for `card`'s next look: it is
    /// rejoined now, as the window would, attaching only to what the device
    /// still hosts.
    pub(super) fn rejoin_terminal_now(&mut self, card: CardId) -> Task<Message> {
        let rejoins = &self.terminal_recovery.rejoins;
        if rejoins.queued.contains(&card)
            || rejoins.in_flight.contains(&card)
            || self.terminal_rejoins(card).is_none()
        {
            return Task::none();
        }
        self.terminal_recovery.rejoins.queued.push_front(card);
        self.pump_terminal_rejoins()
    }

    /// What a failed pane says when its device came back without cagents
    /// running, so it couldn't reconnect by itself.
    pub(super) fn terminal_rejoin_found_no_daemon(&self, card: CardId) -> Option<String> {
        let endpoint = self.card_endpoint(card);
        if !self.pane_rejoins_by_itself(&endpoint) {
            return None;
        }
        let session = self.terminal_rejoins(card)?;
        (self.terminal_recovery.rejoins.answered.get(&card) == Some(&(session.id, true))).then(|| {
            format!(
                "{} is back, but cagents isn't running there, so this terminal couldn't reconnect by itself.",
                device_name(&endpoint)
            )
        })
    }

    /// Whether a lost pane on `endpoint` rejoins by itself instead of
    /// offering Retry: it is on another computer, whose daemon the window
    /// never starts by itself, or on a device that isn't connected.
    fn pane_rejoins_by_itself(&self, endpoint: &PaneEndpoint) -> bool {
        #[cfg(test)]
        if self.terminal_recovery.rejoins.device_window {
            return true;
        }
        endpoint
            .as_ref()
            .map_or(true, |endpoint| endpoint.is_remote())
    }

    /// Whether the device of a pane on `endpoint` is known to be out of
    /// reach: the window's banner says so of its primary, and a device that
    /// isn't connected is. The banner says nothing of any other device,
    /// whose panes say they are reconnecting while their looks reach
    /// nothing.
    fn device_out_of_reach(&self, endpoint: &PaneEndpoint) -> bool {
        match endpoint {
            Ok(endpoint) if *endpoint == crate::device::registry().primary() => {
                self.daemon_out_of_reach()
            }
            Ok(endpoint) => self.device_known_unavailable(*endpoint),
            Err(_) => true,
        }
    }

    /// What `card`'s pane in `state`, and its tab's tip, say it is doing.
    pub(super) fn terminal_rejoin_title(&self, card: CardId, state: TerminalRejoin) -> String {
        rejoin_title(state, &device_name(&self.card_endpoint(card)))
    }

    /// Looks again shortly for a terminal whose connection to a device
    /// other than the primary was just lost. The window's health follows
    /// only the primary, so nothing else would start the looks it waits on.
    pub(super) fn look_for_terminal_lost_off_the_primary(&mut self, card: CardId) -> Task<Message> {
        if self.terminal_recovery.rejoins.due.is_some()
            || self.card_endpoint(card).ok() == Some(crate::device::registry().primary())
        {
            return Task::none();
        }
        self.arm_terminal_rejoin(AGAIN[0])
    }

    /// Whether an open terminal that lost its connection to a device other
    /// than the primary still waits to rejoin it, so the window keeps
    /// looking on its own schedule, whatever the primary's health says.
    fn terminals_lost_off_the_primary(&self) -> bool {
        let primary = crate::device::registry().primary();
        self.terminal_close_state
            .uncertain_proofs
            .keys()
            .any(|&card| {
                if self.card_endpoint(card).ok() == Some(primary) {
                    return false;
                }
                // As the sweep would ask for it, or once the pane's own recovery,
                // still out, gives up.
                match self.terminal_rejoins(card) {
                    Some(session) => !self
                        .terminal_recovery
                        .rejoins
                        .answered
                        .get(&card)
                        .is_some_and(|(terminal, _)| *terminal == session.id),
                    None => {
                        self.terminal_start_in_flight(card)
                            && !self.terminal_recovery.rejoins.in_flight.contains(&card)
                            && self.ended_terminal(card).is_none()
                            && self
                                .card_state(card)
                                .is_some_and(|state| state.existence.is_open())
                    }
                }
            })
    }

    /// What a pane that rejoins by itself says, in place of its failure.
    /// Its card keeps the footprint of the larger state, so it doesn't jump
    /// or resize as the device goes away and comes back.
    pub(super) fn terminal_rejoin_view(
        &self,
        card: CardId,
        state: TerminalRejoin,
    ) -> Element<'_, Message> {
        let device = device_name(&self.card_endpoint(card));
        widget::container(terminal_rejoin_card(card, state, &device))
            .center(Length::Fill)
            .padding(space::XL)
            .into()
    }
}

/// The card a rejoining pane centers, naming its `device`. Its words keep
/// the width of the longer state's, so the card holds its width as its
/// device goes away and comes back; its button comes and goes with the
/// reader's choice, right beneath the words it belongs to.
fn terminal_rejoin_card<'a>(
    card: CardId,
    state: TerminalRejoin,
    device: &str,
) -> Element<'a, Message> {
    let states = [
        TerminalRejoin::Waiting,
        TerminalRejoin::Reconnecting { attempting: false },
    ]
    .map(|state| terminal_rejoin_words(state, device));
    let mut rows = vec![crate::ui_controls::reserving_width(
        terminal_rejoin_words(state, device),
        states,
    )];
    // Between looks, the reader may look now; while one is out, a press
    // could only make the same one.
    if let TerminalRejoin::Reconnecting { attempting } = state {
        rows.push(
            crate::ui_controls::button::secondary("Reconnect now")
                .on_press_maybe((!attempting).then_some(Message::TerminalRejoinNow(card)))
                .into(),
        );
    }
    widget::container(widget::column::with_children(rows).spacing(space::M))
        .class(cosmic::theme::Container::Card)
        .max_width(STATUS_SURFACE_MAX_WIDTH)
        .padding(space::XL)
        .into()
}

/// What the rejoin card says, beneath the last screen of the terminal it is
/// about. The button keeps its place while a look is out or the device is
/// away, so the screen above doesn't move as they come and go.
pub(super) fn terminal_rejoin_footer_view<'a>(
    card: CardId,
    state: TerminalRejoin,
    device: &str,
) -> Element<'a, Message> {
    let now = state == TerminalRejoin::Reconnecting { attempting: false };
    terminal_end_ui::footer_surface(
        widget::row::with_children(vec![
            widget::container(terminal_rejoin_words(state, device))
                .width(Length::Fill)
                .into(),
            // The screen above keeps keyboard focus, and Enter there presses
            // this, as it does an ended terminal's button.
            crate::interaction::tooltip(
                crate::ui_controls::button::secondary("Reconnect now")
                    .on_press_maybe(now.then_some(Message::TerminalRejoinNow(card))),
                crate::interaction::RichTip::new("Look for the terminal without waiting")
                    .shortcut_maybe(now.then_some("Enter")),
            ),
        ])
        .spacing(space::L)
        .align_y(Alignment::Center)
        .into(),
    )
}

/// What a rejoin card naming `device` says in `state`.
fn terminal_rejoin_words<'a>(state: TerminalRejoin, device: &str) -> Element<'a, Message> {
    let title = rejoin_title(state, device);
    let caption = match state {
        TerminalRejoin::Waiting => format!(
            "This terminal reconnects once {device} is back. Anything running in it may still be running there."
        ),
        TerminalRejoin::Reconnecting { .. } => {
            "This terminal reconnects by itself. Anything running in it may still be running there."
                .to_owned()
        }
    };
    widget::column::with_children(vec![
        widget::row::with_children(vec![
            crate::ui_controls::activity_spinner(
                f32::from(design::STATUS_ICON_SIZE),
                design::muted_icon_color,
            ),
            design::title(title).into(),
        ])
        .align_y(Alignment::Center)
        .spacing(space::S)
        .into(),
        design::caption(caption)
            .wrapping(cosmic::iced::widget::text::Wrapping::Word)
            .into(),
    ])
    .spacing(space::M)
    .into()
}

/// What a pane rejoining `device` in `state`, and its tab's tip, say.
fn rejoin_title(state: TerminalRejoin, device: &str) -> String {
    match state {
        TerminalRejoin::Waiting => format!("Waiting for {device}"),
        TerminalRejoin::Reconnecting { .. } => "Reconnecting".to_owned(),
    }
}

impl Cagents {
    /// Attaches every terminal that lost its connection to what the daemon
    /// still hosts, the panes on screen first. A few go at once, as with
    /// chats, so a window full of terminals doesn't open a connection for
    /// each in the same instant; each answer starts the next. Each attempt
    /// is the only one for its pane in this round, and a terminal the daemon
    /// already answered for isn't asked again.
    fn rejoin_lost_terminals(&mut self) -> Task<Message> {
        self.rejoin_lost_terminals_where(|_, _| true)
    }

    /// `device`, other than the primary, answers again, or for the first
    /// time: its lost terminals are asked for at once, including those it
    /// answered for before, as a device that came back may host them again.
    /// Other devices' panes keep their schedule.
    pub(super) fn rejoin_lost_terminals_on(
        &mut self,
        device: crate::device::DeviceKey,
    ) -> Task<Message> {
        let registry = crate::device::registry();
        let on_device =
            |app: &Self, card: CardId| registry.canonical(app.card_device(card)) == device;
        let answered = std::mem::take(&mut self.terminal_recovery.rejoins.answered);
        self.terminal_recovery.rejoins.answered = answered
            .into_iter()
            .filter(|(card, _)| !on_device(self, *card))
            .collect();
        self.rejoin_lost_terminals_where(on_device)
    }

    fn rejoin_lost_terminals_where(
        &mut self,
        include: impl Fn(&Self, CardId) -> bool,
    ) -> Task<Message> {
        let mut lost = self
            .durable
            .cards
            .iter()
            .filter_map(|state| {
                let card = state.id;
                if !include(self, card) {
                    return None;
                }
                let rejoins = &self.terminal_recovery.rejoins;
                if rejoins.queued.contains(&card) || rejoins.in_flight.contains(&card) {
                    return None;
                }
                let session = self.terminal_rejoins(card)?;
                (!rejoins
                    .answered
                    .get(&card)
                    .is_some_and(|(terminal, _)| *terminal == session.id))
                .then_some(card)
            })
            .collect::<Vec<_>>();
        lost.sort_by_key(|card| self.exposure(*card) != Exposure::Visible);
        self.terminal_recovery.rejoins.queued.extend(lost);
        self.pump_terminal_rejoins()
    }

    /// The daemon answers again: every lost terminal is asked for at once,
    /// including those a daemon answered for before, as a daemon that came
    /// back may host them again.
    fn rejoin_lost_terminals_again(&mut self) -> Task<Message> {
        let rejoins = &mut self.terminal_recovery.rejoins;
        rejoins.answered.clear();
        rejoins.misses = 0;
        rejoins.due = None;
        self.rejoin_lost_terminals()
    }

    /// The computer woke: as when the daemon answers again, and since the
    /// connections it cut may not have given up yet, nor the network come
    /// back, a look follows shortly and another a minute later, whatever
    /// the daemon's health says.
    pub(super) fn rejoin_lost_terminals_after_wake(&mut self) -> Task<Message> {
        let task = self.rejoin_lost_terminals_again();
        self.terminal_recovery.rejoins.woke = true;
        // Armed even while this round is under way: it may bring back the
        // panes it asked for while others the sleep cut haven't given up yet.
        Task::batch([task, self.arm_terminal_rejoin(AGAIN[0])])
    }

    /// A terminal's connection was lost again: whatever an earlier outage
    /// left on record for its pane no longer says anything about it.
    pub(super) fn forget_terminal_rejoin(&mut self, card: CardId) {
        let rejoins = &mut self.terminal_recovery.rejoins;
        rejoins.unreached.remove(&card);
        rejoins.answered.remove(&card);
    }

    /// The daemon's health changed. One that answers again, or took another's
    /// place, is asked at once for what lost it, and once more shortly after:
    /// a terminal still trying its old connection gives up only then. One
    /// that went away is looked at again soon for the same reason.
    pub(super) fn terminal_daemon_health_changed(&mut self, answered_again: bool) -> Task<Message> {
        if answered_again {
            let task = self.rejoin_lost_terminals_again();
            if self.shows_terminals() {
                Task::batch([task, self.arm_terminal_rejoin(AGAIN[0])])
            } else {
                task
            }
        } else if self.daemon_out_of_reach() && self.terminal_recovery.rejoins.due.is_none() {
            self.arm_terminal_rejoin(AGAIN[0])
        } else {
            Task::none()
        }
    }

    /// The timer armed for `due` fired. One that a later arming replaced
    /// still fires, and has nothing left to do.
    pub(super) fn terminal_rejoin_due(&mut self, due: Instant) -> Task<Message> {
        if self.terminal_recovery.rejoins.due != Some(due) {
            return Task::none();
        }
        self.terminal_recovery.rejoins.due = None;
        let task = self.rejoin_lost_terminals();
        if !self.terminal_recovery.rejoins.in_flight.is_empty() {
            // The round arms the next look once it ends.
            return task;
        }
        // Nothing to ask, as when the connections it waited for haven't
        // given up yet: while the daemon stays away, or just after a wake,
        // look again, as long as the window shows a terminal at all.
        let woke = std::mem::take(&mut self.terminal_recovery.rejoins.woke);
        if self.shows_terminals()
            && (woke || self.daemon_out_of_reach() || self.terminals_lost_off_the_primary())
        {
            return Task::batch([task, self.arm_terminal_rejoin(AGAIN[1])]);
        }
        task
    }

    /// Whether the window has a terminal open at all.
    fn shows_terminals(&self) -> bool {
        self.durable
            .cards
            .iter()
            .any(|state| state.existence.is_open() && matches!(state.kind, CardKind::Terminal(_)))
    }

    fn arm_terminal_rejoin(&mut self, after: Duration) -> Task<Message> {
        let due = Instant::now() + after;
        self.terminal_recovery.rejoins.due = Some(due);
        cosmic::task::future(async move {
            tokio::time::sleep_until(due.into()).await;
            Message::TerminalRejoinDue(due)
        })
    }

    /// Starts queued rejoins while fewer than [`CONCURRENT`] are under way.
    /// A pane that something else took up meanwhile is passed over.
    fn pump_terminal_rejoins(&mut self) -> Task<Message> {
        let mut tasks = Vec::new();
        while self.terminal_recovery.rejoins.in_flight.len() < CONCURRENT {
            let Some(card) = self.terminal_recovery.rejoins.queued.pop_front() else {
                break;
            };
            let Some(session) = self.terminal_rejoins(card) else {
                continue;
            };
            tracing::debug!(%card, terminal = %session.id, "rejoining a terminal that lost its connection");
            self.terminal_recovery.rejoins.in_flight.insert(card);
            self.begin_terminal_start(card);
            let sender = self.terminal_adoption.wake_tx.clone();
            let terminal = session.id;
            let endpoint = self.card_endpoint(card);
            tasks.push(cosmic::task::future(async move {
                let result =
                    tokio::task::spawn_blocking(move || rejoin(endpoint, card, session, sender))
                        .await
                        .map_err(|error| {
                            Refused::Unreached(format!("terminal worker join failed: {error}"))
                        })
                        .and_then(|result| result);
                Message::TerminalRejoined {
                    card,
                    terminal,
                    result: result.map(Box::new),
                }
            }));
        }
        Task::batch(tasks)
    }

    /// A rejoin was answered. A terminal the daemon still hosted is back in
    /// its pane; any other answer leaves the pane as it was. Once a round
    /// ends with a terminal out of reach, the window looks again later.
    pub(super) fn terminal_rejoined(
        &mut self,
        card: CardId,
        terminal: TerminalId,
        result: Result<Box<StartedTerminal>, Refused>,
    ) -> Task<Message> {
        let rejoins = &mut self.terminal_recovery.rejoins;
        rejoins.in_flight.remove(&card);
        match &result {
            Ok(_) => {
                rejoins.unreached.remove(&card);
                rejoins.answered.remove(&card);
            }
            Err(Refused::Unreached(_)) => {
                rejoins.unreached.insert(card);
            }
            Err(Refused::NoDaemon(_)) => {
                rejoins.unreached.remove(&card);
                rejoins.answered.insert(card, (terminal, true));
            }
            Err(Refused::Answered(_)) => {
                rejoins.unreached.remove(&card);
                rejoins.answered.insert(card, (terminal, false));
            }
        }
        let answered = self.answer_terminal_rejoin(card, terminal, result);
        let next = self.pump_terminal_rejoins();
        Task::batch([answered, next, self.terminal_rejoin_round_ended()])
    }

    /// Once nothing is left under way, arms the next look if a terminal
    /// still waits on a daemon it could not reach.
    fn terminal_rejoin_round_ended(&mut self) -> Task<Message> {
        let rejoins = &self.terminal_recovery.rejoins;
        if !rejoins.in_flight.is_empty() || !rejoins.queued.is_empty() {
            return Task::none();
        }
        // What closed panes left on record goes with them.
        let open = self
            .durable
            .cards
            .iter()
            .filter(|state| state.existence.is_open())
            .map(|state| state.id)
            .collect::<HashSet<_>>();
        let rejoins = &mut self.terminal_recovery.rejoins;
        rejoins.unreached.retain(|card| open.contains(card));
        rejoins.answered.retain(|card, _| open.contains(card));
        let screens = &self.terminal_recovery.lost_screens;
        let closed = screens
            .keys()
            .filter(|card| !open.contains(card))
            .copied()
            .collect::<Vec<_>>();
        for card in closed {
            self.drop_lost_screen(card);
        }
        let waiting = self
            .terminal_recovery
            .rejoins
            .unreached
            .iter()
            .any(|card| self.terminal_rejoins(*card).is_some());
        let rejoins = &mut self.terminal_recovery.rejoins;
        if !waiting {
            rejoins.misses = 0;
            return Task::none();
        }
        let after = AGAIN[rejoins.misses.min(AGAIN.len() - 1)];
        rejoins.misses += 1;
        self.arm_terminal_rejoin(after)
    }

    fn answer_terminal_rejoin(
        &mut self,
        card: CardId,
        terminal: TerminalId,
        result: Result<Box<StartedTerminal>, Refused>,
    ) -> Task<Message> {
        let still_lost = self.card_state(card).is_some_and(
            |state| matches!(&state.kind, CardKind::Terminal(session) if session.id == terminal),
        ) && matches!(
            self.cards.get(&card),
            Some(CardRuntime::Failed(terminal_failure::Failure::Terminal(_)))
        )
            // Still the lost connection this set out to repair, not a failure
            // of its own the pane came to meanwhile.
            && self.terminal_close_state.uncertain_proofs.contains_key(&card)
            && !self.terminal_retry_pending(card)
            && !self.terminal_close_pending(card)
            && !self.pane_close_owned(card);
        match result {
            Ok(started) if still_lost => {
                tracing::debug!(%card, %terminal, "a terminal rejoined what its daemon still hosts");
                // The pane takes the attachment as a start of its own does.
                let visible = self.exposure(card) == Exposure::Visible;
                let residency = Residency::Hydrating {
                    epoch: unix_millis().max(1) as u64,
                };
                self.set_residency(card, residency.clone());
                self.lifecycle.register(
                    card,
                    if visible {
                        Exposure::Visible
                    } else {
                        Exposure::Offscreen
                    },
                    residency,
                    Instant::now(),
                );
                self.cards.insert(card, CardRuntime::Loading);
                self.resolve_terminal_notices(card);
                self.terminal_started(card, TerminalStartIntent::Background, terminal, Ok(started))
            }
            Ok(started) => {
                // The reader acted on the pane meanwhile; theirs stands.
                // Disconnecting this client never stops the terminal.
                self.retire_terminal_surface(started.handle, false);
                self.finish_terminal_start(card)
            }
            Err(
                Refused::Unreached(reason) | Refused::NoDaemon(reason) | Refused::Answered(reason),
            ) => {
                tracing::debug!(%card, %terminal, reason, "a terminal could not rejoin");
                self.finish_terminal_start(card)
            }
        }
    }
}

/// The name of the device a pane on `endpoint` is on.
fn device_name(endpoint: &PaneEndpoint) -> String {
    endpoint
        .ok()
        .and_then(DeviceEndpoint::profile)
        .map_or_else(|| "the device".to_owned(), |device| device.name.clone())
}

/// Attaches `card` to the terminal its daemon still hosts, telling a daemon
/// out of reach from one that answered.
fn rejoin(
    endpoint: PaneEndpoint,
    card: CardId,
    session: TerminalSession,
    sender: async_channel::Sender<TerminalWakeup>,
) -> Result<StartedTerminal, Refused> {
    // A device that is away is waited on, as a daemon out of reach is.
    let endpoint = endpoint.map_err(|unavailable| Refused::Unreached(unavailable.to_string()))?;
    let socket = endpoint
        .existing_socket_path()
        .map_err(|error| Refused::Answered(error.to_string()))?;
    let client = crate::control::ControlClient::connect(&socket).map_err(|error| {
        // Read before anything else of the device's opens a stream.
        Refused::connecting(error, endpoint.existing_daemon_missing())
    })?;
    attach_initial_terminal_over(card, session, sender, socket, client)
        .map_err(|failure| Refused::Answered(failure.into_reason()))
}

#[cfg(test)]
mod tests {
    use super::super::terminal_output_tests::{Peer, fixture};
    use super::*;

    /// `card`'s connection to its daemon is lost for good, as its client
    /// reports once it gives up, and the pane's own recovery failed too.
    fn lose(app: &mut Cagents, card: CardId, peer: &Peer) -> (TerminalSession, HostSessionProof) {
        let proof = peer.handle.proof().expect("an attached terminal");
        app.terminal_close_state
            .uncertain_proofs
            .insert(card, proof.clone());
        app.fail_runtime(
            card,
            "terminal connect to cagents daemon: daemon connection was lost".into(),
        );
        let CardKind::Terminal(session) = app.card_state(card).unwrap().kind.clone() else {
            panic!("a terminal card")
        };
        (session, proof)
    }

    fn answer(
        app: &mut Cagents,
        card: CardId,
        session: &TerminalSession,
        result: Result<Box<StartedTerminal>, Refused>,
    ) {
        app.begin_terminal_start(card);
        drop(app.update(Message::TerminalRejoined {
            card,
            terminal: session.id,
            result,
        }));
        assert!(!app.terminal_start_in_flight(card), "the start is released");
    }

    /// The rejoin `card` has under way is answered with `refused`.
    fn refuse(app: &mut Cagents, card: CardId, session: &TerminalSession, refused: Refused) {
        assert!(
            app.terminal_recovery.rejoins.in_flight.contains(&card),
            "a rejoin is out"
        );
        drop(app.update(Message::TerminalRejoined {
            card,
            terminal: session.id,
            result: Err(refused),
        }));
    }

    fn unreachable(app: &mut Cagents) {
        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Unreachable {
                since: std::time::SystemTime::now(),
            },
        )));
    }

    /// A screen scrolled up in its history.
    fn screen() -> crate::terminal::RenderSnapshot {
        let mut screen = crate::terminal::RenderSnapshot::empty();
        screen.columns = 1;
        screen.rows = 1;
        screen.scroll.total = 100;
        screen.scroll.offset = 40;
        screen.scroll.len = 1;
        screen.scroll.pruned = 5;
        screen.lines = vec![Arc::new(crate::terminal::RowSnapshot {
            cells: vec![crate::terminal::CellSnapshot {
                text: crate::terminal::CellText::new("Z"),
                ..Default::default()
            }],
            ..Default::default()
        })]
        .into();
        screen
    }

    /// What a terminal showed stays in its pane while it is away, with what
    /// it waits for beneath, and it comes back scrolled to where it was.
    #[test]
    fn a_lost_terminal_keeps_its_screen_until_it_is_back() {
        use super::super::pane_retention::TerminalFooterProps;

        let (mut app, card, mut peer) = fixture();
        app.terminal_recovery.rejoins.device_window = true;
        peer.show(screen());
        let input = app.card_keyboard_focus(card);
        app.keep_lost_screen(card);
        let (session, proof) = lose(&mut app, card, &peer);
        unreachable(&mut app);

        let (shown, state) = app.lost_screen(card).expect("it is still shown");
        assert_eq!(shown.frame().lines[0].cells[0].text.as_str(), "Z");
        assert_eq!(state, TerminalRejoin::Waiting);
        assert!(!app.terminal_takes_input(card));
        assert_eq!(app.card_keyboard_focus(card), input, "focus stays put");
        assert!(matches!(
            app.terminal_footer_props(card, false, false),
            Some(TerminalFooterProps::Rejoining {
                state: TerminalRejoin::Waiting,
                ..
            })
        ));

        // The pane's own attempt to start it again is out.
        let failed = app.cards.insert(card, CardRuntime::Loading).unwrap();
        assert_eq!(
            app.lost_screen(card).map(|(_, state)| state),
            Some(TerminalRejoin::Reconnecting { attempting: true })
        );
        app.cards.insert(card, failed);

        drop(app.rejoin_lost_terminals());
        assert!(app.lost_screen(card).is_some());
        let hosted = Peer::new(session.clone(), proof);
        let handle = TerminalSurface::from(hosted.handle.clone());
        assert_eq!(app.lost_scroll(card, &handle), Some(40));
        drop(app.update(Message::TerminalRejoined {
            card,
            terminal: session.id,
            result: Ok(Box::new(StartedTerminal {
                handle,
                session: session.clone(),
                spawned: false,
                save_failure: None,
            })),
        }));
        assert!(app.terminal_recovery.lost_screens.is_empty());
        assert!(app.lost_screen(card).is_none());
        assert!(app.terminal_takes_input(card));
    }

    /// Once the device answers without the terminal its old screen would only
    /// hide that, and one at its end has no place to return to.
    #[test]
    fn a_lost_screen_goes_when_its_terminal_wont_come_back() {
        let (mut app, card, mut peer) = fixture();
        peer.show(screen());
        app.keep_lost_screen(card);
        assert!(
            app.terminal_recovery.lost_screens.is_empty(),
            "a pane on this computer keeps Retry"
        );

        app.terminal_recovery.rejoins.device_window = true;
        let mut end = screen();
        end.scroll.offset = end.scroll.max_offset();
        peer.show(end);
        app.keep_lost_screen(card);
        assert_eq!(app.lost_scroll(card, &peer.handle.clone().into()), None);
        let (session, _) = lose(&mut app, card, &peer);
        drop(app.rejoin_lost_terminals());
        assert!(app.lost_screen(card).is_some());
        refuse(
            &mut app,
            card,
            &session,
            Refused::Answered("no such terminal".into()),
        );
        assert!(app.lost_screen(card).is_none(), "the pane offers Retry");
        assert_eq!(app.terminal_rejoin_state(card), None);
    }

    /// The lost screen keeps the keyboard, so Enter in it is the way to
    /// Reconnect now without the mouse. A right click there opens nothing.
    #[test]
    fn enter_in_a_lost_screen_reconnects_between_looks() {
        let (mut app, card, mut peer) = fixture();
        app.terminal_recovery.rejoins.device_window = true;
        peer.show(screen());
        let menu = || {
            Message::TerminalFind(terminal_ui::Action::Context(
                card,
                cosmic::iced::Point::ORIGIN,
                None,
                None,
            ))
        };
        drop(app.update(menu()));
        assert!(app.terminal_context_menu_props(card).is_some());
        app.keep_lost_screen(card);
        assert!(app.terminal_context_menu_props(card).is_none());
        let (session, _) = lose(&mut app, card, &peer);
        drop(app.update(menu()));
        assert!(app.terminal_context_menu_props(card).is_none());

        let rejoins_on_enter = |app: &Cagents| {
            let (shown, _) = app.lost_screen(card).expect("it is still shown");
            let props = app.terminal_content_props(card, shown, app.card_state(card), None, true);
            assert!(props.paused && !props.relaunch_on_submit);
            props.rejoin_on_submit
        };
        drop(app.rejoin_lost_terminals());
        assert!(!rejoins_on_enter(&app), "a look is out");
        refuse(
            &mut app,
            card,
            &session,
            Refused::Unreached("fixture: nothing answered".into()),
        );
        assert!(rejoins_on_enter(&app));
        drop(app.update(Message::TerminalRejoinNow(card)));
        assert!(app.terminal_recovery.rejoins.in_flight.contains(&card));
        assert!(!rejoins_on_enter(&app));
        refuse(
            &mut app,
            card,
            &session,
            Refused::Unreached("fixture: nothing answered".into()),
        );
        unreachable(&mut app);
        assert!(!rejoins_on_enter(&app), "it waits for the device");
    }

    /// The card keeps its width as its device goes away and comes back, so
    /// it doesn't jump sideways in its pane, and grows only by the button
    /// the reader may press, leaving no empty room while it waits.
    #[test]
    fn the_rejoin_card_keeps_its_width_between_its_states() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{layout, widget::Tree};
        let (_app, card, _peer) = fixture();
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let size_in = |mut element: Element<'_, Message>, width| {
            let mut tree = Tree::new(&element);
            element
                .as_widget_mut()
                .layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(Size::ZERO, Size::new(width, 900.0)),
                )
                .size()
        };
        let size = |element: Element<'_, Message>| size_in(element, 1200.0);
        let card_size = |state| size(terminal_rejoin_card(card, state, "the device"));
        let waiting = card_size(TerminalRejoin::Waiting);
        let between = card_size(TerminalRejoin::Reconnecting { attempting: false });
        let asking = card_size(TerminalRejoin::Reconnecting { attempting: true });
        assert_eq!(between, asking);
        assert_eq!(waiting.width, between.width);
        assert!(waiting.height < between.height, "{waiting:?} {between:?}");
        // Said alone, the shorter words would narrow it.
        let words = |state| size(terminal_rejoin_words(state, "the device")).width;
        assert!(
            words(TerminalRejoin::Reconnecting { attempting: false })
                < words(TerminalRejoin::Waiting)
        );

        // In a narrow pane the waiting words take more lines, whose room
        // doesn't stay behind as a gap above the button.
        let device = "a workstation with quite a long name";
        let narrow = |state| {
            let words = size_in(terminal_rejoin_words(state, device), 260.0);
            let padding = 2.0 * space::XL;
            let whole = size_in(terminal_rejoin_card(card, state, device), 260.0 + padding);
            (words.height, whole.height - padding)
        };
        let button = size(
            crate::ui_controls::button::secondary("Reconnect now")
                .on_press(Message::TerminalRejoinNow(card))
                .into(),
        );
        let (waiting_words, waiting) = narrow(TerminalRejoin::Waiting);
        let (words, between) = narrow(TerminalRejoin::Reconnecting { attempting: false });
        assert!(words < waiting_words, "{words} {waiting_words}");
        assert!((waiting - waiting_words).abs() < 0.5);
        assert!(
            (between - (words + space::M + button.height)).abs() < 0.5,
            "{between} {words} {}",
            button.height
        );
    }

    /// While nothing answers, a lost terminal's pane in a device window
    /// waits for the device instead of offering Retry, and the window asks
    /// again shortly, then once a minute, until it can reach it.
    #[test]
    fn a_terminal_out_of_reach_waits_and_is_asked_again_each_minute() {
        let (mut app, card, peer) = fixture();
        app.terminal_recovery.rejoins.device_window = true;
        let (session, _) = lose(&mut app, card, &peer);
        assert!(
            !app.terminal_waits_to_rejoin(card),
            "reachable: Retry is the reader's"
        );
        let mark = |app: &Cagents| app.tab_status(card, "Starting").map(|status| status.mark);
        assert_eq!(mark(&app), Some(super::super::chrome_ui::TabMark::Warning));

        // The daemon goes away: the pane waits, and a look is armed.
        let armed = Instant::now();
        unreachable(&mut app);
        assert!(app.terminal_waits_to_rejoin(card));
        // Its tab keeps the terminal's own mark rather than a warning, and
        // its tip says what it waits for, as the pane does.
        let waiting = app
            .tab_status(card, "Starting")
            .expect("a waiting tab says so");
        assert_eq!(waiting.mark, super::super::chrome_ui::TabMark::Own);
        assert_eq!(
            waiting.label,
            app.terminal_rejoin_title(card, TerminalRejoin::Waiting)
        );
        // A fenced pane never rejoins: its tab says so, as its card does.
        app.shared_views.quarantined.insert(card);
        assert!(!app.terminal_waits_to_rejoin(card));
        assert_eq!(mark(&app), Some(super::super::chrome_ui::TabMark::Warning));
        app.shared_views.quarantined.remove(&card);
        let first = app.terminal_recovery.rejoins.due.expect("a look is armed");
        assert!(first >= armed + AGAIN[0] && first <= Instant::now() + AGAIN[0]);

        let mut gaps = Vec::new();
        let mut due = first;
        for _ in 0..3 {
            drop(app.update(Message::TerminalRejoinDue(due)));
            refuse(
                &mut app,
                card,
                &session,
                Refused::Unreached("fixture: nothing answered".into()),
            );
            assert!(
                app.terminal_waits_to_rejoin(card),
                "it waits while it looks"
            );
            let next = app
                .terminal_recovery
                .rejoins
                .due
                .expect("asked again later");
            gaps.push(next.saturating_duration_since(Instant::now()));
            due = next;
        }
        assert!(gaps[0] <= AGAIN[0]);
        assert!(
            gaps[1..]
                .iter()
                .all(|gap| *gap > AGAIN[0] && *gap <= AGAIN[1])
        );

        // A timer a later arming replaced does nothing.
        drop(app.update(Message::TerminalRejoinDue(first)));
        assert!(app.terminal_recovery.rejoins.in_flight.is_empty());

        // The daemon answers again: asked at once, and the wait ends with it.
        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Responsive,
        )));
        assert!(app.terminal_recovery.rejoins.in_flight.contains(&card));
        let last = app.terminal_recovery.rejoins.due.expect("one more look");

        // It is back: the look that follows finds nothing, and nothing is
        // left armed, nor on record.
        let hosted = Peer::new(session.clone(), peer.handle.proof().unwrap());
        let started = StartedTerminal {
            handle: hosted.handle.clone().into(),
            session: session.clone(),
            spawned: false,
            save_failure: None,
        };
        drop(app.update(Message::TerminalRejoined {
            card,
            terminal: session.id,
            result: Ok(Box::new(started)),
        }));
        assert!(matches!(
            app.cards.get(&card),
            Some(CardRuntime::Terminal(_))
        ));
        drop(app.update(Message::TerminalRejoinDue(last)));
        assert!(app.terminal_recovery.rejoins.in_flight.is_empty());
        assert_eq!(app.terminal_recovery.rejoins.due, None);
        assert!(app.terminal_recovery.rejoins.unreached.is_empty());
    }

    /// A terminal tries its old connection for some seconds after the daemon
    /// is back, or another took its place. One that gives up only after the
    /// window asked for the lost ones is still looked for, once.
    #[test]
    fn a_terminal_that_gives_up_after_the_daemon_is_back_is_looked_for() {
        use crate::app::notification_ui::Action;
        fn bind(app: &mut Cagents, id: &str) {
            drop(app.update_notifications(Action::HostDisconnected));
            drop(
                app.update_notifications(Action::HostBound(HostSessionProof {
                    host_session_id: crate::model::HostSessionId::new(id),
                    boot_id: crate::model::BootId::new("boot"),
                    host_incarnation: crate::model::HostIncarnation::new(id),
                })),
            );
        }
        for replaced_unseen in [false, true] {
            let (mut app, card, peer) = fixture();
            if replaced_unseen {
                bind(&mut app, "first");
                assert_eq!(app.terminal_recovery.rejoins.due, None);
                bind(&mut app, "second");
            } else {
                unreachable(&mut app);
                drop(app.update(Message::DaemonHealth(
                    crate::daemon_health::State::Responsive,
                )));
            }
            assert!(app.terminal_recovery.rejoins.in_flight.is_empty());

            let (session, _) = lose(&mut app, card, &peer);
            let due = app.terminal_recovery.rejoins.due.expect("one more look");
            assert!(due <= Instant::now() + AGAIN[0]);
            drop(app.update(Message::TerminalRejoinDue(due)));
            refuse(
                &mut app,
                card,
                &session,
                Refused::Answered("fixture: not hosted".into()),
            );
            assert_eq!(app.terminal_recovery.rejoins.due, None, "then it stops");
        }
    }

    /// A local window keeps Retry while its daemon is away, since Retry can
    /// start the daemon and rejoining never does; it still looks again.
    #[test]
    fn a_local_window_keeps_retry_while_its_daemon_is_away() {
        let (mut app, card, peer) = fixture();
        let (session, _) = lose(&mut app, card, &peer);
        unreachable(&mut app);
        assert!(!app.terminal_waits_to_rejoin(card));
        let due = app.terminal_recovery.rejoins.due.expect("a look is armed");
        drop(app.update(Message::TerminalRejoinDue(due)));
        refuse(
            &mut app,
            card,
            &session,
            Refused::Unreached("fixture: nothing answered".into()),
        );
        assert!(!app.terminal_waits_to_rejoin(card));
        assert!(
            app.terminal_recovery.rejoins.due.is_some(),
            "asked again later"
        );
    }

    /// In a window that shows several devices, a lost pane rejoins by
    /// itself as its own device dictates, not as the window's primary
    /// does: the primary's pane keeps Retry, while one on a device that
    /// isn't connected waits for it although the primary answers, and the
    /// window keeps looking for it on its own schedule.
    #[test]
    fn a_pane_on_a_device_that_isnt_connected_waits_and_is_looked_for() {
        let (mut app, card, peer) = fixture();
        let (session, _) = lose(&mut app, card, &peer);
        assert!(
            !app.terminal_waits_to_rejoin(card),
            "the primary's pane keeps Retry"
        );
        drop(app.look_for_terminal_lost_off_the_primary(card));
        assert_eq!(
            app.terminal_recovery.rejoins.due, None,
            "the primary's health leads"
        );
        assert!(!app.terminals_lost_off_the_primary());

        super::super::device_keys::place_card_on(&mut app, card, super::super::device_keys::away());
        assert!(!app.daemon_out_of_reach(), "the primary answers throughout");
        assert_eq!(
            app.terminal_rejoin_state(card),
            Some(TerminalRejoin::Waiting),
            "it waits for its device before any look"
        );
        let tab = app.tab_status(card, "Starting").expect("its tab says so");
        assert_eq!(tab.label, "Waiting for the device");

        // Losing it arms a look, and the window keeps looking while it waits.
        drop(app.look_for_terminal_lost_off_the_primary(card));
        let due = app.terminal_recovery.rejoins.due.expect("a look is armed");
        assert!(app.terminals_lost_off_the_primary());
        drop(app.update(Message::TerminalRejoinDue(due)));
        refuse(
            &mut app,
            card,
            &session,
            Refused::Unreached("That computer isn't connected to this window.".into()),
        );
        assert_eq!(
            app.terminal_rejoin_state(card),
            Some(TerminalRejoin::Waiting)
        );
        assert!(
            app.terminal_recovery.rejoins.due.is_some(),
            "asked again later"
        );

        // A device that answered without it leaves Retry to the reader, and
        // no look is kept up for it.
        let due = app.terminal_recovery.rejoins.due.unwrap();
        drop(app.update(Message::TerminalRejoinDue(due)));
        refuse(&mut app, card, &session, Refused::Answered("gone".into()));
        assert!(!app.terminals_lost_off_the_primary());
        assert_eq!(app.terminal_recovery.rejoins.due, None);

        // A pane whose terminal ended keeps no look up either, though its
        // connection's proof is still uncertain.
        app.forget_terminal_rejoin(card);
        assert!(app.terminals_lost_off_the_primary());
        app.retire_ended_terminal(card, 0, None, false);
        assert!(
            app.terminal_close_state
                .uncertain_proofs
                .contains_key(&card)
        );
        assert!(!app.terminals_lost_off_the_primary());
    }

    /// A pane on another connected device follows that device, whatever
    /// the primary's health: while the primary is out of reach, it says it
    /// is reconnecting rather than waiting, and every word names its own
    /// device.
    #[test]
    fn a_pane_on_another_connected_device_names_it_and_ignores_the_primarys_banner() {
        const CHILD: &str = "CAGENTS_TEST_REJOIN_ON_ANOTHER_DEVICE";
        const TEST: &str = "app::terminal_rejoin::tests::a_pane_on_another_connected_device_names_it_and_ignores_the_primarys_banner";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }

        // A saved device whose daemon has reported its ID, connected beside
        // this computer, which stays the primary.
        let id: crate::device::DeviceId = "0b7d1f0e-8f5c-4b51-9a4e-3f3f7d2c9a11".parse().unwrap();
        let configuration = crate::device::configuration_path().unwrap();
        std::fs::create_dir_all(configuration.parent().unwrap()).unwrap();
        std::fs::write(
            &configuration,
            format!(
                r#"{{"devices":[{{"name":"studio","host":"fixture-studio","executable":"cagents","device_id":"{id}"}}]}}"#
            ),
        )
        .unwrap();
        let studio = crate::device::registry().connect_saved("studio").unwrap();
        assert!(!crate::device::is_remote());
        assert_eq!(studio.device_id(), Some(id));

        let (mut app, card, peer) = fixture();
        let (session, _) = lose(&mut app, card, &peer);
        super::super::device_keys::place_card_on(
            &mut app,
            card,
            crate::device::DeviceKey::Device(id),
        );
        assert_eq!(app.card_endpoint(card).ok(), Some(studio));
        unreachable(&mut app);
        assert!(app.daemon_out_of_reach());
        // The primary's banner says nothing of this device.
        assert_eq!(app.terminal_rejoin_state(card), None, "nothing asked yet");
        drop(app.look_for_terminal_lost_off_the_primary(card));
        let due = app.terminal_recovery.rejoins.due.expect("a look is armed");
        drop(app.update(Message::TerminalRejoinDue(due)));
        assert_eq!(
            app.terminal_rejoin_state(card),
            Some(TerminalRejoin::Reconnecting { attempting: true })
        );
        refuse(
            &mut app,
            card,
            &session,
            Refused::Unreached("fixture: nothing answered".into()),
        );
        assert_eq!(
            app.terminal_rejoin_state(card),
            Some(TerminalRejoin::Reconnecting { attempting: false })
        );
        // Its words name its own device.
        assert_eq!(
            app.terminal_rejoin_title(card, TerminalRejoin::Waiting),
            "Waiting for studio"
        );
        let words = super::super::chat_ui::tests::texts(
            terminal_rejoin_words(
                TerminalRejoin::Waiting,
                &device_name(&app.card_endpoint(card)),
            ),
            cosmic::iced::Size::new(900.0, 600.0),
        )
        .join(" ");
        assert!(words.contains("once studio is back"), "{words}");
        // Once a request finds the device itself away, the pane waits for
        // it, whatever the primary's banner says; and once the device
        // answers again, the pane is asked for at once, not at the next look.
        let device = crate::device::DeviceKey::Device(id);
        let health = |state| {
            Message::DeviceHealth(std::sync::Arc::new([(device, state)].into_iter().collect()))
        };
        // Its first answer is news: nothing said it could be reached.
        app.terminal_recovery.rejoins.due = None;
        drop(app.update(health(crate::daemon_health::State::Responsive)));
        assert!(
            app.terminal_recovery.rejoins.in_flight.contains(&card),
            "asked at once"
        );
        refuse(
            &mut app,
            card,
            &session,
            Refused::Unreached("fixture: nothing answered".into()),
        );
        drop(app.update(health(crate::daemon_health::State::Unreachable {
            since: std::time::SystemTime::now(),
        })));
        assert_eq!(
            app.terminal_rejoin_state(card),
            Some(TerminalRejoin::Waiting)
        );
        app.terminal_recovery.rejoins.due = None;
        drop(app.update(health(crate::daemon_health::State::Responsive)));
        assert!(
            app.terminal_recovery.rejoins.in_flight.contains(&card),
            "asked at once"
        );
        assert_eq!(
            app.terminal_rejoin_state(card),
            Some(TerminalRejoin::Reconnecting { attempting: true })
        );
        // Answering again, it isn't news.
        drop(app.update(health(crate::daemon_health::State::Responsive)));
        refuse(
            &mut app,
            card,
            &session,
            Refused::Unreached("fixture: nothing answered".into()),
        );
        // Back without its daemon, it says so by name.
        drop(app.update(Message::TerminalRejoinNow(card)));
        refuse(
            &mut app,
            card,
            &session,
            Refused::NoDaemon("fixture".into()),
        );
        let said = app
            .terminal_rejoin_found_no_daemon(card)
            .expect("the pane says why");
        assert!(said.starts_with("studio is back"), "{said}");
    }

    /// A connection that reached nothing waits; a device whose bridge found
    /// no daemon there, or a daemon that answered and refused, doesn't.
    #[test]
    fn only_a_connection_that_reached_nothing_waits() {
        use crate::control::ControlError;
        use crate::terminal_ipc::FrameError;
        let io = || std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        let unreached = [
            ControlError::Connect(io()),
            ControlError::Frame(FrameError::Io(io())),
            ControlError::ConnectionClosed,
            ControlError::ReplyTimeout {
                timeout: Duration::from_secs(1),
                error: FrameError::Io(std::io::ErrorKind::TimedOut.into()),
            },
        ];
        for error in unreached {
            assert!(matches!(
                Refused::connecting(error, false),
                Refused::Unreached(_)
            ));
        }
        assert!(matches!(
            Refused::connecting(ControlError::ConnectionClosed, true),
            Refused::NoDaemon(_)
        ));
        for daemon_missing in [false, true] {
            assert!(matches!(
                Refused::connecting(
                    ControlError::UnsupportedVersion { actual: 1 },
                    daemon_missing
                ),
                Refused::Answered(_)
            ));
            assert!(matches!(
                Refused::connecting(ControlError::ProofMismatch, daemon_missing),
                Refused::Answered(_)
            ));
        }
    }

    /// A device back without its daemon gives the pane Retry, saying why.
    #[test]
    fn a_device_back_without_its_daemon_says_so() {
        let (mut app, card, peer) = fixture();
        app.terminal_recovery.rejoins.device_window = true;
        let (session, _) = lose(&mut app, card, &peer);
        unreachable(&mut app);
        let due = app.terminal_recovery.rejoins.due.expect("a look is armed");
        drop(app.update(Message::TerminalRejoinDue(due)));
        refuse(
            &mut app,
            card,
            &session,
            Refused::NoDaemon("fixture: no daemon".into()),
        );
        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Unresponsive {
                since: std::time::SystemTime::now(),
                timeout: Duration::from_secs(5),
                disk: false,
            },
        )));
        assert!(!app.terminal_waits_to_rejoin(card), "Retry is the reader's");
        let said = app
            .terminal_rejoin_found_no_daemon(card)
            .expect("the pane says why");
        assert!(said.contains("cagents isn't running there"), "{said}");

        // The connection is lost again later: the old answer says nothing
        // of the new outage.
        app.forget_terminal_rejoin(card);
        assert!(app.terminal_rejoin_found_no_daemon(card).is_none());
        assert!(app.terminal_waits_to_rejoin(card));
    }

    /// A rejoin can find the device unreachable before the window's banner
    /// says so, as just after a wake (#7245). The pane keeps its card until
    /// the banner appears, rather than naming an outage nothing else on
    /// screen confirms, and still looks again later.
    #[test]
    fn a_pane_waits_on_the_device_only_once_the_banner_says_it_is_away() {
        let (mut app, card, peer) = fixture();
        app.terminal_recovery.rejoins.device_window = true;
        let (session, _) = lose(&mut app, card, &peer);
        drop(app.update(Message::ComputerWoke(Duration::from_secs(3600))));
        let due = app.terminal_recovery.rejoins.due.expect("a look shortly");
        drop(app.update(Message::TerminalRejoinDue(due)));
        assert!(app.terminal_recovery.rejoins.in_flight.contains(&card));
        // No banner yet: it says it is reconnecting, as a chat does, with
        // nothing to press while its look is out.
        assert_eq!(
            app.terminal_rejoin_state(card),
            Some(TerminalRejoin::Reconnecting { attempting: true })
        );
        let tab = app.tab_status(card, "Starting").expect("its tab says so");
        assert_eq!(tab.label, "Reconnecting");
        assert_eq!(tab.mark, super::super::chrome_ui::TabMark::Own);
        refuse(
            &mut app,
            card,
            &session,
            Refused::Unreached("fixture: nothing answered".into()),
        );
        assert_eq!(
            app.terminal_rejoin_state(card),
            Some(TerminalRejoin::Reconnecting { attempting: false })
        );
        assert!(
            app.terminal_recovery.rejoins.due.is_some(),
            "asked again later"
        );
        // The reader need not wait for that look.
        drop(app.update(Message::TerminalRejoinNow(card)));
        assert!(app.terminal_recovery.rejoins.in_flight.contains(&card));
        refuse(
            &mut app,
            card,
            &session,
            Refused::Unreached("fixture: nothing answered".into()),
        );

        unreachable(&mut app);
        assert_eq!(
            app.terminal_rejoin_state(card),
            Some(TerminalRejoin::Waiting)
        );
    }

    /// After a wake, the window looks again shortly and a minute later even
    /// while the daemon seems fine, as connections the sleep cut may give
    /// up only then; then it stops.
    #[test]
    fn a_wake_looks_again_twice_and_then_stops() {
        let (mut app, _card, _peer) = fixture();
        drop(app.update(Message::ComputerWoke(Duration::from_secs(3600))));
        let first = app.terminal_recovery.rejoins.due.expect("a look shortly");
        assert!(first <= Instant::now() + AGAIN[0]);
        drop(app.update(Message::TerminalRejoinDue(first)));
        let second = app
            .terminal_recovery
            .rejoins
            .due
            .expect("and a minute later");
        assert!(second > Instant::now() + AGAIN[0]);
        drop(app.update(Message::TerminalRejoinDue(second)));
        assert_eq!(app.terminal_recovery.rejoins.due, None, "then it stops");
    }

    /// Only the daemon coming back asks again for what it answered without:
    /// one that was slow or away and answers again does, while the same
    /// answer every health check gives, or one outage turning into
    /// another, asks for nothing, as each would otherwise open a connection
    /// per lost terminal at every check.
    #[test]
    fn only_a_daemon_that_comes_back_asks_again() {
        let (mut app, card, peer) = fixture();
        let (session, _) = lose(&mut app, card, &peer);
        drop(app.rejoin_lost_terminals());
        refuse(
            &mut app,
            card,
            &session,
            Refused::Answered("fixture: not hosted".into()),
        );
        for _ in 0..3 {
            drop(app.update(Message::DaemonHealth(
                crate::daemon_health::State::Responsive,
            )));
            assert!(
                app.terminal_recovery.rejoins.in_flight.is_empty(),
                "a daemon that kept answering is not asked again"
            );
        }
        let slow = || {
            Message::DaemonHealth(crate::daemon_health::State::Unresponsive {
                since: std::time::SystemTime::now(),
                timeout: Duration::from_secs(5),
                disk: false,
            })
        };
        drop(app.update(slow()));
        unreachable(&mut app);
        drop(app.update(slow()));
        assert!(
            app.terminal_recovery.rejoins.in_flight.is_empty(),
            "nothing answered meanwhile"
        );
        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Responsive,
        )));
        assert!(
            app.terminal_recovery.rejoins.in_flight.contains(&card),
            "a daemon that came back may host it again"
        );
    }

    /// The window watches for this computer waking only while a wake could
    /// bring something back: a terminal that lost its connection, or a
    /// daemon out of reach. Otherwise nothing ticks.
    #[test]
    fn the_wake_is_watched_for_only_while_something_could_be_waiting() {
        let watched = |app: &Cagents| {
            !cosmic::iced::advanced::subscription::into_recipes(app.computer_wake_subscription())
                .is_empty()
        };
        let (mut app, card, peer) = fixture();
        assert!(!watched(&app), "nothing is lost");

        unreachable(&mut app);
        assert!(watched(&app), "the daemon is away");
        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Responsive,
        )));
        assert!(!watched(&app), "the daemon is back and nothing was lost");

        let (session, proof) = lose(&mut app, card, &peer);
        assert!(watched(&app), "a terminal waits to rejoin");
        drop(app.rejoin_lost_terminals());
        let hosted = Peer::new(session.clone(), proof);
        drop(app.update(Message::TerminalRejoined {
            card,
            terminal: session.id,
            result: Ok(Box::new(StartedTerminal {
                handle: hosted.handle.clone().into(),
                session: session.clone(),
                spawned: false,
                save_failure: None,
            })),
        }));
        assert!(matches!(
            app.cards.get(&card),
            Some(CardRuntime::Terminal(_))
        ));
        assert!(!watched(&app), "it rejoined");
    }

    /// The device answered without the terminal, or without its daemon:
    /// the pane gets its Retry back at once, and later looks pass it over
    /// until the daemon answers again or the computer wakes.
    #[test]
    fn a_daemon_that_answers_without_the_terminal_gives_retry_back() {
        let (mut app, card, peer) = fixture();
        app.terminal_recovery.rejoins.device_window = true;
        let (session, _) = lose(&mut app, card, &peer);
        drop(app.rejoin_lost_terminals_again());
        assert!(
            !app.terminal_waits_to_rejoin(card),
            "the daemon answers, so the pane keeps its card while it looks"
        );
        refuse(
            &mut app,
            card,
            &session,
            Refused::Answered("fixture: not hosted".into()),
        );
        assert!(!app.terminal_waits_to_rejoin(card));
        assert_eq!(
            app.terminal_recovery.rejoins.due, None,
            "nothing waits on an outage"
        );
        drop(app.rejoin_lost_terminals());
        assert!(
            app.terminal_recovery.rejoins.in_flight.is_empty(),
            "not asked again unprompted"
        );
        drop(app.update(Message::ComputerWoke(Duration::from_secs(3600))));
        assert!(
            app.terminal_recovery.rejoins.in_flight.contains(&card),
            "a wake asks again"
        );
    }

    /// A window full of terminals rejoins a few at a time, each answer
    /// starting the next, and none twice in one round.
    #[test]
    fn terminals_rejoin_a_few_at_a_time() {
        let (mut app, first, peer) = fixture();
        let (_, proof) = lose(&mut app, first, &peer);
        let template = app.card_state(first).unwrap().clone();
        let mut cards = vec![first];
        for _ in 0..CONCURRENT + 1 {
            let mut state = template.clone();
            state.id = CardId::new();
            let CardKind::Terminal(session) = &mut state.kind else {
                panic!("a terminal card")
            };
            session.id = TerminalId::new();
            let other = Peer::new(session.clone(), proof.clone());
            Arc::make_mut(&mut app.durable).cards.push(state.clone());
            app.cards
                .insert(state.id, CardRuntime::Terminal(other.handle.clone().into()));
            lose(&mut app, state.id, &other);
            cards.push(state.id);
        }
        assert!(
            cards
                .iter()
                .all(|card| app.terminal_rejoins(*card).is_some())
        );

        drop(app.rejoin_lost_terminals());
        let rejoining = &app.terminal_recovery.rejoins;
        assert_eq!(rejoining.in_flight.len(), CONCURRENT);
        assert_eq!(rejoining.queued.len(), cards.len() - CONCURRENT);
        // Looking again meanwhile adds nothing already on its way.
        drop(app.rejoin_lost_terminals());
        assert_eq!(
            app.terminal_recovery.rejoins.queued.len(),
            cards.len() - CONCURRENT
        );

        // Each answer starts the next.
        let answered = *app
            .terminal_recovery
            .rejoins
            .in_flight
            .iter()
            .next()
            .unwrap();
        let CardKind::Terminal(session) = app.card_state(answered).unwrap().kind.clone() else {
            panic!("a terminal card")
        };
        drop(app.update(Message::TerminalRejoined {
            card: answered,
            terminal: session.id,
            result: Err(Refused::Answered("fixture: not hosted".into())),
        }));
        assert_eq!(app.terminal_recovery.rejoins.in_flight.len(), CONCURRENT);
        assert_eq!(
            app.terminal_recovery.rejoins.queued.len(),
            cards.len() - CONCURRENT - 1
        );
        assert!(!app.terminal_recovery.rejoins.in_flight.contains(&answered));
    }

    #[test]
    fn a_terminal_that_lost_its_connection_rejoins_what_its_daemon_still_hosts() {
        let (mut app, card, peer) = fixture();
        let (session, proof) = lose(&mut app, card, &peer);
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Failed(_))));
        assert_eq!(
            app.terminal_rejoins(card).map(|session| session.id),
            Some(session.id)
        );

        let hosted = Peer::new(session.clone(), proof);
        let started = StartedTerminal {
            handle: hosted.handle.clone().into(),
            session: session.clone(),
            spawned: false,
            save_failure: None,
        };
        answer(&mut app, card, &session, Ok(Box::new(started)));
        assert!(matches!(
            app.cards.get(&card),
            Some(CardRuntime::Terminal(_))
        ));
        assert!(app.terminal_rejoins(card).is_none());
    }

    /// A terminal the daemon no longer hosts, or a daemon still out of
    /// reach, leaves the pane as it was: Retry is still the reader's.
    #[test]
    fn a_terminal_that_cannot_rejoin_keeps_its_pane_and_retry() {
        let (mut app, card, peer) = fixture();
        let (session, _) = lose(&mut app, card, &peer);
        let notices = app.notices.entries.len();
        answer(
            &mut app,
            card,
            &session,
            Err(Refused::Answered("The terminal is no longer hosted".into())),
        );
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Failed(_))));
        assert_eq!(app.notices.entries.len(), notices, "nothing new is said");
        assert!(
            app.terminal_rejoins(card).is_some(),
            "the next reachability or wake looks again"
        );
    }

    /// Only a lost connection is rejoined. A pane that failed for another
    /// reason, or one the reader is already starting, is left to them.
    #[test]
    fn only_a_lost_connection_that_nothing_else_is_answering_rejoins() {
        let (mut app, card, peer) = fixture();
        let (session, proof) = lose(&mut app, card, &peer);
        app.terminal_close_state.uncertain_proofs.remove(&card);
        assert!(
            app.terminal_rejoins(card).is_none(),
            "it failed for its own reason"
        );

        app.terminal_close_state
            .uncertain_proofs
            .insert(card, proof.clone());
        app.begin_terminal_start(card);
        assert!(
            app.terminal_rejoins(card).is_none(),
            "a start of its own is out"
        );
        drop(app.finish_terminal_start(card));

        // The reader pressed Retry while the rejoin was out: theirs stands.
        app.cards.insert(card, CardRuntime::Loading);
        let hosted = Peer::new(session.clone(), proof);
        let started = StartedTerminal {
            handle: hosted.handle.clone().into(),
            session: session.clone(),
            spawned: false,
            save_failure: None,
        };
        answer(&mut app, card, &session, Ok(Box::new(started)));
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
    }

    /// A rejoin that comes back after the pane failed for a reason of its
    /// own leaves that failure in place.
    #[test]
    fn a_rejoin_answered_after_a_failure_of_its_own_is_set_aside() {
        let (mut app, card, peer) = fixture();
        let (session, proof) = lose(&mut app, card, &peer);
        app.terminal_close_state.uncertain_proofs.remove(&card);
        let hosted = Peer::new(session.clone(), proof);
        let started = StartedTerminal {
            handle: hosted.handle.clone().into(),
            session: session.clone(),
            spawned: false,
            save_failure: None,
        };
        answer(&mut app, card, &session, Ok(Box::new(started)));
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Failed(_))));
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

    /// A pane whose device isn't connected waits for it, as for a daemon
    /// out of reach, and reaches no other device's daemon.
    #[test]
    fn a_pane_whose_device_is_away_waits_to_rejoin() {
        let (sender, _receiver) = async_channel::unbounded();
        let refused = rejoin(Err(away()), CardId::new(), session(), sender).err();
        assert!(matches!(
            refused,
            Some(Refused::Unreached(reason)) if reason == away().to_string()
        ));
    }
}
