//! Conversations that lost their connection rejoin it without being asked.
//!
//! A daemon that restarts, or a connection that drops, leaves every open
//! conversation of this window disconnected. Each pane has a Reconnect
//! button, but a window can hold dozens of conversations, most of them out of
//! sight, and none of them hears from its agent again until someone finds
//! that button. So the window presses it for them: the conversations on
//! screen first, a few at a time, each waiting longer after a failure, and
//! only so many times. One that still cannot attach keeps its button and
//! the daemon's reason, and the window says once how the round went.
//!
//! An automatic attempt only ever puts a pane back on the conversation it
//! was showing ([`chat::Intent::Restore`]), as its Reconnect would. A
//! provider that went down with its daemon is started again on that
//! conversation, since nothing else can show it, and no message is sent to
//! it again. What still waited to be sent is treated as after Reconnect: a
//! message the provider had queued returns to the composer, and one the
//! pane held for a conversation not yet ready goes once it is. The pane of
//! an agent the daemon manages is the exception: only the daemon starts that
//! agent's provider, so its pane rejoins what the daemon still hosts or
//! keeps its button. An attempt never restarts a provider the
//! window saw stop, repeats a launch the reader asked for, gives a pane up
//! for a draft, or answers a refusal that needs a decision; those stay with
//! the pane's own controls. Like the window's own readers, it starts the
//! daemon where none runs, except in a window that may only attach to what
//! exists. A window on another device only rejoins what that device's daemon
//! still hosts ([`chat::Intent::RestoreExisting`]): its attempts go over the
//! bridge that never starts the device's daemon, and never start a provider.
//!
//! A pane can also be refused the first time it attaches, because the daemon
//! names the chat to every window while it is still bringing it up. Such a
//! pane is followed as if it had lost its connection, but its attempts only
//! attach: whoever is starting the agent is the one to start it.
//!
//! An outage is not the conversation's failure. An attempt that can start
//! nothing and found no daemon to ask, as across a night the window's
//! computer slept or its device was gone, gives nothing up: once its delays
//! are spent it keeps asking once a minute, and its pane waits under the
//! window's banner rather than offering a button. One that may start the
//! daemon stops after its delays, since a daemon that cannot start would be
//! started again and again. Either is asked again at once when the daemon
//! answers again or the computer wakes. A conversation the daemon answers
//! for, even to say it no longer hosts it, ends its attempts as before.
//!
//! None of this shows at first. A daemon that is replaced, as in an update,
//! is back within a moment, so for as long as that may take a conversation it
//! ran looks as it did, takes what the reader types, and sends what they send
//! once it is back ([`Rejoin::Quiet`]).
use super::*;
use crate::daemon_health::UNMENTIONED;

/// How long an attempt waits: the first after the connection is lost, each
/// later one after the attempt before it failed. A daemon that was killed is
/// usually back within a second or two, and one that takes longer is asked
/// less and less often.
const DELAYS: [Duration; 5] = [
    Duration::from_millis(500),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
];
/// How long an attempt waits while the window cannot reach the daemon, once
/// the delays are spent. Asking costs a connection, and the daemon answering
/// again or the computer waking asks at once.
const WHILE_AWAY: Duration = Duration::from_secs(60);
/// How many conversations attach at once. A restarted daemon may start a
/// provider for each, and a window can hold many more than it shows.
const CONCURRENT: usize = 4;
/// How long a restored connection has to hold before losing it again starts
/// the delays over. A connection that drops sooner continues where they
/// stood, so one that cannot stay up stops being retried.
const SETTLED_AFTER: Duration = Duration::from_secs(60);
/// How long a conversation waits to be looked at again while something of
/// the reader's is in the way, as an open file chooser is. Nothing reports
/// when that ends, and no attempt is spent.
const RECHECK: Duration = Duration::from_secs(2);
/// How long a conversation that is due stands behind what is already under
/// way before it is looked at again unprompted. An attempt's answer, or that
/// of the start it stands behind, looks sooner; this is for the one that
/// never answers, as when its pane closes first.
const STANDBY: Duration = Duration::from_secs(10);

/// Where one disconnected conversation stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Waiting for its next attempt, due at this instant.
    Waiting(Instant),
    /// The attempt this start is making.
    Attaching(Target),
    /// Back since this instant.
    Held(Instant),
    /// Left to its pane's Reconnect. `again`: nothing said another attempt
    /// could not work, so a daemon that comes back is worth asking again.
    GaveUp { again: bool },
}

#[derive(Debug)]
struct Lost {
    /// Attempts made since the connection last held.
    attempts: usize,
    step: Step,
    /// A due reconnect may use only the same registry and pane generation
    /// that waited for the shared writer.
    waiting_for_workspace: Option<(uuid::Uuid, Target)>,
    /// Its attempts only attach to what the daemon still hosts, so asking
    /// again costs a connection and can start nothing.
    attach_only: bool,
    /// The daemon refused it because it was still bringing the chat up, so
    /// these attempts wait for that and start nothing themselves.
    coming_up: bool,
    /// Its last attempt could not reach the daemon at all: what it waits on
    /// is the outage, not anything of its own.
    away: bool,
    /// Its last attempt reached the device and found no daemon running there.
    /// Attaching again would find the same, so its pane offers to start it.
    stopped: bool,
    /// The daemon answered again, or the computer woke, and the attempt that
    /// set out since, or is about to, has not answered yet. Nothing the
    /// reader presses could bring it back any sooner.
    returning: bool,
    /// Its attempts ran out because the daemon did not answer rather than
    /// refusing the chat, so the daemon becoming responsive again is worth
    /// asking once more.
    gave_up_unresponsive: bool,
    /// Until when nothing is said of it; see [`Rejoin::Quiet`].
    quiet_until: Option<Instant>,
    /// The automatic reconnect whose `Ready(Ok)` arrived while the pane was
    /// quiet and waits in `held_ready` for a file chooser or staging to finish.
    held_quiet: Option<Target>,
}

impl Lost {
    fn quiet(&self, now: Instant) -> bool {
        self.quiet_until.is_some_and(|until| now < until)
    }

    fn is_held_quiet(&self) -> bool {
        self.held_quiet
            .is_some_and(|target| self.step == Step::Attaching(target))
    }
}

/// How the window is bringing a disconnected conversation back by itself, as
/// its pane says it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Rejoin {
    /// It isn't: the pane's own controls are the way back.
    #[default]
    Left,
    /// It lost its connection a moment ago, and is as a rule back in another:
    /// the pane shows what it last knew and says nothing of it.
    Quiet,
    /// On its way back, and the reader may make its next attempt now.
    Following,
    /// On its way back, but its quick attempts are spent and it asks once a
    /// minute, without a banner to say why: the last reason shows in its
    /// transcript, and the reader may make its next attempt now.
    Lingering,
    /// The daemon answered again and the attempt that rejoins it is under way
    /// or due at once, so the pane offers nothing to hurry it.
    Rejoining,
    /// On its way back once the daemon or the device answers again, which the
    /// window's banner says is out of reach. The pane only says it waits.
    OutOfReach,
    /// Left to the reader: its device is back without a cagents daemon,
    /// which only the pane's Reconnect starts.
    DaemonStopped,
}

impl Rejoin {
    /// Every way a disconnected conversation's pane can read.
    pub(super) const ALL: [Self; 7] = [
        Self::Left,
        Self::Quiet,
        Self::Following,
        Self::Lingering,
        Self::Rejoining,
        Self::OutOfReach,
        Self::DaemonStopped,
    ];

    /// Whether the window is still bringing the conversation back.
    pub(super) fn follows(self) -> bool {
        matches!(
            self,
            Self::Quiet | Self::Following | Self::Lingering | Self::Rejoining | Self::OutOfReach
        )
    }
}

impl Runtime {
    /// Records how the window is bringing the conversation back, and shows
    /// or withholds its error in the transcript to match.
    ///
    /// A hidden pane catches up when it is shown, as every shown pane's
    /// failures are reconciled after each update.
    pub(super) fn set_rejoin(&mut self, rejoin: Rejoin) {
        if self.rejoin == rejoin {
            return;
        }
        self.rejoin = rejoin;
        if self.visible.load(Ordering::Relaxed) {
            self.reconcile_failure_ui();
        }
    }

    /// Whether the pane says nothing of its lost connection.
    pub(super) fn reconnects_quietly(&self) -> bool {
        self.disconnected && self.rejoin == Rejoin::Quiet
    }

    /// Whether the pane's stopped card speaks for its error: what dropped
    /// the connection, or why an attempt to make it again failed, while the
    /// window is still making it, or has found the device without its
    /// daemon. Raw transport words such as "Daemon disconnected" would only
    /// repeat the card in the transcript, and say less.
    fn rejoin_speaks_for_error(&self) -> bool {
        self.disconnected && !matches!(self.rejoin, Rejoin::Left | Rejoin::Lingering)
    }

    /// Whether the conversation has an error its transcript leaves to the
    /// pane's card (see [`Self::own_error`]).
    pub(super) fn error_withheld(&self) -> bool {
        self.error.is_some() && self.rejoin_speaks_for_error()
    }

    /// The conversation's own error, as its transcript and status report it.
    pub(super) fn own_error(&self) -> Option<&str> {
        self.error
            .as_deref()
            .filter(|_| !self.rejoin_speaks_for_error())
    }
}

#[derive(Debug, Default)]
pub(super) struct Reattach {
    chats: HashMap<CardId, Lost>,
    /// The instant the timer that is out fires, so a later one is not armed
    /// and an earlier one that still fires is not taken for it.
    wake: Option<Instant>,
    /// Whether the daemon could not be reached since it last answered.
    away: bool,
    /// Whether the daemon was slow to answer since it last answered in time.
    slow: bool,
    /// Conversations that came back since the window last said how it went.
    reconnected: HashSet<CardId>,
    /// The conversations the window last said could not come back.
    reported_failed: HashSet<CardId>,
}

impl Reattach {
    /// Whether any conversation is on its way back, or was given up on in a
    /// way another attempt could answer.
    pub(in crate::app) fn follows_any(&self) -> bool {
        self.chats.values().any(|lost| {
            matches!(
                lost.step,
                Step::Waiting(_) | Step::Attaching(_) | Step::GaveUp { again: true }
            )
        })
    }

    /// Whether `card`'s conversation lost a connection this still follows.
    pub(super) fn tracks(&self, card: CardId) -> bool {
        self.chats.contains_key(&card)
    }

    /// Whether `target` is an attempt this made, rather than the reader.
    pub(super) fn attaching(&self, target: Target) -> bool {
        self.chats
            .get(&target.card)
            .is_some_and(|lost| lost.step == Step::Attaching(target))
    }

    /// Whether `card`'s conversation is on its way back by itself.
    fn pending(&self, card: CardId) -> bool {
        self.chats
            .get(&card)
            .is_some_and(|lost| matches!(lost.step, Step::Waiting(_) | Step::Attaching(_)))
    }

    /// Whether `card`'s conversation is still on its way back, or was given
    /// up on without being told why another attempt could not work.
    fn unresolved(&self, card: CardId) -> bool {
        self.chats.get(&card).is_some_and(|lost| {
            matches!(
                lost.step,
                Step::Waiting(_) | Step::Attaching(_) | Step::GaveUp { again: true }
            )
        })
    }

    /// Whether `card`'s conversation waits for an attempt still to come.
    pub(super) fn waits(&self, card: CardId) -> bool {
        self.chats
            .get(&card)
            .is_some_and(|lost| matches!(lost.step, Step::Waiting(_)))
    }

    #[cfg(test)]
    fn attempts(&self, card: CardId) -> Option<usize> {
        self.chats.get(&card).map(|lost| lost.attempts)
    }

    #[cfg(test)]
    fn due(&self, card: CardId) -> Option<Instant> {
        match self.chats.get(&card)?.step {
            Step::Waiting(due) => Some(due),
            _ => None,
        }
    }

    #[cfg(test)]
    fn gave_up(&self, card: CardId) -> bool {
        self.chats
            .get(&card)
            .is_some_and(|lost| matches!(lost.step, Step::GaveUp { .. }))
    }
}

/// Whether a conversation may be put back by itself.
enum Readiness {
    /// Attach this saved conversation now.
    Now(Box<chat::Session>),
    /// Something of the reader's is in the way for the moment.
    Later,
    /// Another start already has its card, and its answer looks again.
    Awaited,
    /// The pane's own controls are the way back, or there is nothing to
    /// attach to, for the reason the log gives.
    Never(&'static str),
}

impl Cagents {
    /// A conversation the window was connected to lost that connection.
    pub(super) fn chat_connection_lost(&mut self, card: CardId, now: Instant) -> Task<Message> {
        self.follow_disconnected(card, false, now)
    }

    /// `card` was refused because the daemon is still bringing its chat up,
    /// which nothing reports the end of.
    pub(super) fn chat_still_coming_up(&mut self, card: CardId, now: Instant) -> Task<Message> {
        self.follow_disconnected(card, true, now)
    }

    fn follow_disconnected(
        &mut self,
        card: CardId,
        coming_up: bool,
        now: Instant,
    ) -> Task<Message> {
        if let Readiness::Never(why) = self.reattach_readiness(card) {
            tracing::debug!(%card, why, "a chat that lost its connection is left to its pane");
            return Task::none();
        }
        // One that was never connected has nothing to show in the meantime.
        // Another device's service can be out of reach for long, unless it
        // said that it gives way to the next.
        let quiet = !coming_up
            && (matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime))
                    if runtime.handle().is_some_and(|handle| handle.daemon_left()))
                || self
                    .card_endpoint(card)
                    .is_ok_and(|endpoint| !endpoint.is_remote()));
        let lost = self.chat_ui.reattach.chats.entry(card).or_insert(Lost {
            attempts: 0,
            step: Step::Held(now),
            waiting_for_workspace: None,
            attach_only: false,
            coming_up: false,
            away: false,
            stopped: false,
            returning: false,
            gave_up_unresponsive: false,
            quiet_until: None,
            held_quiet: None,
        });
        match lost.step {
            // This is how the attempt went, which `reattach_answered` hears of
            // next. Its start is already over, so looking for what is due here
            // would take it for one that lost its card, and make the next
            // attempt at once, however many went before.
            Step::Attaching(_) => return Task::none(),
            // The attempt to come answers this loss.
            Step::Waiting(_) | Step::GaveUp { .. } => {}
            Step::Held(since) => {
                lost.returning = false;
                lost.gave_up_unresponsive = false;
                lost.coming_up = coming_up;
                lost.quiet_until = quiet.then(|| now + UNMENTIONED);
                lost.held_quiet = None;
                if now.saturating_duration_since(since) >= SETTLED_AFTER {
                    lost.attempts = 0;
                }
                lost.step = match DELAYS.get(lost.attempts) {
                    Some(delay) => Step::Waiting(now + *delay),
                    None => Step::GaveUp { again: true },
                };
                tracing::debug!(%card, attempts = lost.attempts, step = ?lost.step, "a chat lost its connection");
            }
        }
        // Whatever was due while its timer's firing is still on its way is
        // made here, and the timer armed for what is left.
        self.pump_reattach(now)
    }

    /// The daemon's health changed. One that answers after it could not be
    /// reached is asked for the conversations that lost it. One that only
    /// answered late kept its connections and gives up on nothing; what was
    /// waiting on it keeps its time.
    pub(in crate::app) fn chat_daemon_health_changed(&mut self, now: Instant) -> Task<Message> {
        use crate::daemon_health::State;
        let reattach = &mut self.chat_ui.reattach;
        let task = match self.daemon_health_ui.health {
            State::Away { .. }
            | State::Unreachable { .. }
            | State::Incompatible { .. }
            | State::Stopping { .. } => {
                reattach.away = true;
                Task::none()
            }
            State::Unresponsive { .. } => {
                reattach.slow = true;
                Task::none()
            }
            State::Responsive if std::mem::take(&mut reattach.away) => {
                reattach.slow = false;
                self.daemon_reachable_again(now)
            }
            State::Responsive if std::mem::take(&mut reattach.slow) => {
                // Answering one check in time doesn't say the daemon will
                // answer the next: one that keeps falling behind and catching
                // up would otherwise be asked as often as it stalls. What
                // waited on it keeps its minute, and its pane says the chat
                // is reconnecting rather than waiting for the daemon, with
                // Reconnect now for the reader who would rather not wait.
                // Local chats whose attempts ran out while the daemon did not
                // answer are asked again now that it does.
                let mut woke = false;
                let soon = now + DELAYS[0];
                let candidates: Vec<CardId> = reattach
                    .chats
                    .iter()
                    .filter_map(|(card, lost)| {
                        (lost.step == Step::GaveUp { again: true } && lost.gave_up_unresponsive)
                            .then_some(*card)
                    })
                    .collect();
                for lost in reattach.chats.values_mut() {
                    lost.away = false;
                }
                for card in candidates {
                    if matches!(self.reattach_readiness(card), Readiness::Never(_)) {
                        continue;
                    }
                    if let Some(lost) = self.chat_ui.reattach.chats.get_mut(&card) {
                        lost.gave_up_unresponsive = false;
                        lost.attempts = 0;
                        lost.coming_up = false;
                        lost.step = Step::Waiting(soon);
                        lost.returning = true;
                        woke = true;
                    }
                }
                if woke {
                    self.pump_reattach(now)
                } else {
                    Task::none()
                }
            }
            State::Responsive => Task::none(),
        };
        // Each pane waiting on the outage says so, or stops saying so.
        let given_up = self.show_reattaching(now);
        Task::batch([task, given_up])
    }

    /// This computer woke from sleep. Whatever lost its connection while it
    /// slept, or gave up because the network had not come back yet, is asked
    /// again now, with its attempts restored.
    pub(in crate::app) fn chat_computer_woke(&mut self, now: Instant) -> Task<Message> {
        self.reachable_again(now + DELAYS[0], now, |_, _| true)
    }

    /// Whether a conversation is on its way back, or was given up on in a
    /// way that another attempt could answer.
    pub(in crate::app) fn chat_reattach_follows_any(&self) -> bool {
        self.chat_ui.reattach.follows_any()
    }

    /// Whether the window cannot reach its daemon, or the device that hosts
    /// it, for now. What fails meanwhile is the outage's, not a
    /// conversation's. One that has just gone isn't out of reach yet: the
    /// window says nothing of it, so neither does any pane.
    pub(in crate::app) fn daemon_out_of_reach(&self) -> bool {
        use crate::daemon_health::State;
        matches!(
            self.daemon_health_ui.health,
            State::Unreachable { .. } | State::Unresponsive { .. } | State::Stopping { .. }
        )
    }

    /// Whether nobody can say for now what `card`'s conversation is doing:
    /// its connection was lost and the window is getting it back, or gave
    /// that up without being told why it couldn't, or it was started before
    /// and the service on its device that would know can't be asked. Its
    /// agent may be at work all the same.
    pub(in crate::app) fn chat_out_of_reach(&self, card: CardId) -> bool {
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => {
                let reattach = &self.chat_ui.reattach;
                runtime.disconnected
                    && !runtime.latest_snapshot().exited
                    && (reattach.pending(card)
                        || ((reattach.unresolved(card)
                            // The first start of one that only has its page
                            // yet may be what brings that service up.
                            || self.card_service_unavailable(card)
                                && !self.page_awaits_connection(card))
                            // A refusal its pane gives says where it stands.
                            && !matches!(self.reattach_readiness(card), Readiness::Never(_))))
            }
            Some(CardRuntime::Failed(_)) => {
                self.card_service_unavailable(card)
                    && self.card_state(card).is_some_and(|state| {
                        matches!(&state.kind, CardKind::Chat(session) if !session.is_unstarted())
                    })
            }
            _ => false,
        }
    }

    /// Whether `card`'s conversation is coming back without its pane saying
    /// so.
    pub(in crate::app) fn chat_reconnects_quietly(&self, card: CardId) -> bool {
        matches!(
            self.cards.get(&card),
            Some(CardRuntime::Chat(runtime)) if runtime.reconnects_quietly()
        )
    }

    /// Whether the start under way for `card` is an attempt of the window's
    /// that its pane says nothing of. It holds nothing of the reader's, so
    /// they write on meanwhile. Once a message of theirs waits for it,
    /// the pane says that it connects.
    pub(in crate::app) fn chat_rejoins_quietly(&self, card: CardId) -> bool {
        self.chat_attaches_quietly(card)
            && matches!(
                self.cards.get(&card),
                Some(CardRuntime::Chat(runtime)) if runtime.idle_resume.is_none()
            )
    }

    /// Whether the start under way for `card` is an attempt of the window's
    /// to bring its conversation back before its pane says that it was lost.
    fn chat_attaches_quietly(&self, card: CardId) -> bool {
        self.chat_reconnects_quietly(card)
            && self
                .chat_ui
                .attempt(card)
                .is_some_and(|attempt| self.chat_ui.reattach.attaching(attempt.target))
    }

    /// Whether a start under way for `card` turns away what its reader sends.
    /// The window's own attempt to bring a conversation back in silence
    /// doesn't: a message waits for it, and a second press changes nothing.
    pub(in crate::app) fn chat_start_refuses_sending(&self, card: CardId) -> bool {
        self.chat_start_pending(card) && !self.chat_attaches_quietly(card)
    }

    /// Whether something of the reader's waits for `card`'s conversation to
    /// come back, whichever attempt does it, and holds the composer until then.
    pub(in crate::app) fn waits_for_chat_return(&self, card: CardId) -> bool {
        matches!(
            self.cards.get(&card),
            Some(CardRuntime::Chat(runtime))
                if runtime.reconnects_quietly() && matches!(runtime.idle_resume, Some((None, _)))
        )
    }

    /// Whether `Action::Interrupt` for `card` is handled while this chat
    /// reconnects quietly, rather than being rejected as a pending start:
    /// either nothing waits for its return yet, or a Stop already does.
    pub(super) fn quiet_reconnect_takes_stop(&self, card: CardId) -> bool {
        matches!(
            self.cards.get(&card),
            Some(CardRuntime::Chat(runtime))
                if runtime.reconnects_quietly()
                    && (runtime.idle_resume.is_none() || runtime.stop_on_return.is_some())
        ) && !self.waiting_workspace_chat_transition(card)
            && !self.first_send_held(card)
            && (!self.chat_start_pending(card) || self.chat_attaches_quietly(card))
    }

    /// Stops `target`'s turn once its conversation is back. Unlike
    /// [`Self::run_once_returned`], the composer stays editable, and the Stop
    /// stays bound to this turn across visible reconnect or Away until it
    /// reaches that turn, that turn ends, or the person sends something new.
    pub(super) fn stop_once_returned(&mut self, target: Target, now: Instant) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.stop_on_return = Some(StopOnReturn::capture(runtime));
        let _ = runtime.present();
        // Nobody would answer while the daemon is known to be gone, and the
        // next one is asked as soon as it answers.
        if matches!(
            self.daemon_health_ui.health,
            crate::daemon_health::State::Away { .. }
        ) {
            return Task::none();
        }
        self.reattach_now(target.card, now)
    }

    /// Runs `pending` once `target`'s conversation is back. An attempt that
    /// fails meanwhile is one of several the pane says nothing of, so only the
    /// end of that silence ends the wait.
    pub(super) fn run_once_returned(
        &mut self,
        target: Target,
        pending: IdleResumeAction,
        now: Instant,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if matches!(pending, IdleResumeAction::Submit { .. }) {
            runtime.clear_stop_on_return();
        }
        runtime.idle_resume = Some((None, pending));
        let _ = runtime.present();
        // Nobody would answer while the daemon is known to be gone, and the
        // next one is asked as soon as it answers.
        if matches!(
            self.daemon_health_ui.health,
            crate::daemon_health::State::Away { .. }
        ) {
            return Task::none();
        }
        self.reattach_now(target.card, now)
    }

    /// `card`'s pane says from now on that its connection is lost, so what its
    /// agent did last no longer stands.
    pub(super) fn chat_loss_shows(&mut self, card: CardId) {
        self.end_wait_for_return(card);
        self.observe_agent_activity_for_card(card, None);
        self.sync_decision_inbox_summary();
    }

    /// `target`'s automatic reconnect already answered while the pane was quiet
    /// and waits only for the draft's file chooser or attachment staging.
    pub(super) fn note_reattach_held_ready(&mut self, target: Target) {
        if self.chat_reconnects_quietly(target.card)
            && let Some(lost) = self.chat_ui.reattach.chats.get_mut(&target.card)
            && lost.step == Step::Attaching(target)
        {
            lost.held_quiet = Some(target);
        }
    }

    /// `card`'s conversation lost its connection too long ago for its pane to
    /// say nothing of it.
    #[cfg(test)]
    pub(in crate::app) fn chat_loss_shows_for_test(&mut self, card: CardId) {
        if let Some(lost) = self.chat_ui.reattach.chats.get_mut(&card) {
            lost.quiet_until = None;
            lost.held_quiet = None;
        }
        drop(self.show_reattaching(Instant::now()));
    }

    /// The daemon answers again after it could not be reached. Whatever a
    /// conversation gave up on while it was away is worth asking of the one
    /// that is back, with a new set of attempts, and nothing still has a
    /// reason to wait out a long delay.
    fn daemon_reachable_again(&mut self, now: Instant) -> Task<Message> {
        self.reachable_again(now, now, |_, _| true)
    }

    /// `device`, other than the primary, answers again, or for the first
    /// time: as when the daemon does, for its conversations alone.
    pub(in crate::app) fn chat_device_reachable_again(
        &mut self,
        device: crate::device::DeviceKey,
        now: Instant,
    ) -> Task<Message> {
        let registry = crate::device::registry();
        self.reachable_again(now + DELAYS[0], now, |app, card| {
            registry.canonical(app.card_device(card)) == device
        })
    }

    /// Asks again at `soon` for the conversations `include` picks.
    fn reachable_again(
        &mut self,
        soon: Instant,
        now: Instant,
        include: impl Fn(&Self, CardId) -> bool,
    ) -> Task<Message> {
        let cards = self
            .cards
            .iter()
            .filter_map(|(card, runtime)| matches!(runtime, CardRuntime::Chat(_)).then_some(*card))
            .filter(|card| include(self, *card))
            .collect::<Vec<_>>();
        for card in cards {
            if matches!(self.reattach_readiness(card), Readiness::Never(_)) {
                continue;
            }
            // A page of a chat still being opened lost no connection. The
            // start under way brings its agent, and the page stays one to
            // read and write in until then.
            if !self.chat_ui.reattach.tracks(card) && self.page_awaits_connection(card) {
                continue;
            }
            let lost = self.chat_ui.reattach.chats.entry(card).or_insert(Lost {
                attempts: 0,
                step: Step::GaveUp { again: true },
                waiting_for_workspace: None,
                attach_only: false,
                coming_up: false,
                away: false,
                stopped: false,
                returning: false,
                gave_up_unresponsive: false,
                quiet_until: None,
                held_quiet: None,
            });
            // Whatever it waited on answers again; its next attempt says
            // whether it still does.
            lost.away = false;
            lost.stopped = false;
            lost.gave_up_unresponsive = false;
            match lost.step {
                Step::Waiting(due) => {
                    lost.attempts = 0;
                    lost.step = Step::Waiting(due.min(soon));
                    lost.returning = true;
                }
                Step::GaveUp { again: true } => {
                    lost.attempts = 0;
                    // Whatever was bringing it up is long done.
                    lost.coming_up = false;
                    lost.step = Step::Waiting(soon);
                    lost.returning = true;
                }
                // An attempt that set out before the daemon was back
                // counts for nothing against it.
                Step::Attaching(_) => {
                    lost.attempts = 0;
                    lost.returning = true;
                }
                // The daemon already said why not.
                Step::GaveUp { again: false } | Step::Held(_) => {}
            }
        }
        self.pump_reattach(now)
    }

    /// The timer armed for `due` fired. One that an earlier timer replaced
    /// still fires, and has nothing left to do.
    pub(super) fn reattach_due(&mut self, due: Instant, now: Instant) -> Task<Message> {
        if self.chat_ui.reattach.wake != Some(due) {
            return Task::none();
        }
        self.chat_ui.reattach.wake = None;
        self.pump_reattach(now)
    }

    pub(in crate::app) fn resume_workspace_reattach(&mut self) -> Task<Message> {
        self.pump_reattach(Instant::now())
    }

    /// The reader does not wait for `card`'s next attempt: it is made now.
    pub(super) fn reattach_now(&mut self, card: CardId, now: Instant) -> Task<Message> {
        if let Some(lost) = self.chat_ui.reattach.chats.get_mut(&card)
            && let Step::Waiting(due) = lost.step
        {
            lost.step = Step::Waiting(due.min(now));
        }
        self.pump_reattach(now)
    }

    /// `card` is gone, and with it whatever was owed to its conversation.
    pub(super) fn reattach_forget(&mut self, card: CardId) {
        if self.chat_ui.reattach.chats.remove(&card).is_some() {
            self.report_reattach();
        }
    }

    /// A start on a conversation this follows was answered: by a connection,
    /// by a refusal, or by nothing its card can use. `refused` is how the
    /// start failed, when it did.
    ///
    /// `current`: the start was still its card's when the answer arrived,
    /// rather than one another start had since taken the card from.
    pub(super) fn reattach_answered(
        &mut self,
        target: Target,
        refused: Option<chat::Recovery>,
        current: bool,
        now: Instant,
    ) -> Task<Message> {
        let card = target.card;
        // A start that waits on a receipt of its own answers again later, and
        // so does the one an attempt was handed on to, as when its card's
        // agent names the conversation the card did not. A start that took
        // the card from an attempt is not the attempt's: its answer is read
        // as the reader's.
        if let Some(Phase::Starting(attempt)) = self.chat_ui.phases.get(&card) {
            if current
                && let Some(lost) = self.chat_ui.reattach.chats.get_mut(&card)
                && lost.step == Step::Attaching(target)
            {
                lost.step = Step::Attaching(attempt.target);
            }
            return Task::none();
        }
        let connected = matches!(self.cards.get(&card),
            Some(CardRuntime::Chat(runtime)) if runtime.connected());
        // Its pane says what to do about the refusal, which another attempt
        // would only meet again.
        let blocked = matches!(self.cards.get(&card),
            Some(CardRuntime::Chat(runtime)) if runtime.start_blocked.is_some());
        // The attempt reached no daemon to ask: its connection or handshake
        // failed, or closed as it was installed while its device's service is away.
        let unreached = match refused {
            Some(chat::Recovery::Unreached | chat::Recovery::Unresponsive) => true,
            None => self.card_service_out_of_reach(card),
            Some(_) => false,
        };
        let reattach = &mut self.chat_ui.reattach;
        let Some(lost) = reattach.chats.get_mut(&card) else {
            return Task::none();
        };
        let automatic = lost.step == Step::Attaching(target);
        if connected {
            match lost.step {
                // Back while the window was on it, whoever's start got
                // there: its own, the daemon handing the pane its
                // conversation's new host, or the reader not waiting.
                Step::Waiting(_) | Step::Attaching(_) => {
                    // Nobody was told that it went.
                    if !lost.quiet(now) && lost.held_quiet != Some(target) {
                        reattach.reconnected.insert(card);
                    }
                    lost.step = Step::Held(now);
                    lost.away = false;
                    lost.stopped = false;
                    lost.returning = false;
                    lost.gave_up_unresponsive = false;
                    lost.held_quiet = None;
                    tracing::debug!(%card, automatic, "a chat reconnected");
                }
                // The reader's Reconnect did what the window gave up on.
                Step::GaveUp { .. } => {
                    reattach.chats.remove(&card);
                }
                Step::Held(_) => {}
            }
        } else if automatic {
            lost.held_quiet = None;
            // A connection that closed as it was installed reports no
            // refusal, and is as worth another attempt as one that says so.
            let again = !blocked
                && refused.is_none_or(|recovery| {
                    matches!(
                        recovery,
                        chat::Recovery::Retry
                            | chat::Recovery::Busy
                            | chat::Recovery::Unresponsive
                            | chat::Recovery::Unreached
                    )
                });
            // Only an attempt that can start nothing keeps asking through an
            // outage: one that may start the daemon stops after its delays,
            // as a daemon that cannot start would otherwise be started again
            // and again. The daemon answering again, or the computer waking,
            // asks again for both.
            lost.away = again && unreached && lost.attach_only;
            lost.stopped = refused == Some(chat::Recovery::DaemonStopped);
            // Its answer says where it stands now, whatever brought it on.
            lost.returning = false;
            lost.gave_up_unresponsive = false;
            let away = lost.away;
            tracing::debug!(%card, ?refused, attempts = lost.attempts, away, "an automatic reconnect failed");
            if refused == Some(chat::Recovery::UpdateRecovery) {
                // The window asks the daemon when its update restore ends,
                // and reopens this pane then (see `update_recovery`).
                reattach.chats.remove(&card);
            } else if lost.stopped {
                // Only starting the daemon brings the chat back, which is the
                // reader's to do. Should something else start it, the daemon
                // answering again asks once more.
                lost.step = Step::GaveUp { again: true };
            } else if let Some(delay) = DELAYS.get(lost.attempts).filter(|_| again) {
                lost.step = Step::Waiting(now + *delay);
            } else if again && away {
                // Nothing of the conversation's failed: the window could not
                // reach where it is hosted. It waits for that instead.
                lost.step = Step::Waiting(now + WHILE_AWAY);
            } else {
                lost.gave_up_unresponsive = again && unreached;
                lost.step = Step::GaveUp { again };
            }
        }
        self.pump_reattach(now)
    }

    /// Starts the attempts that are due, the conversations on screen first,
    /// says how it went once none is left under way, and arms the timer for
    /// the next.
    fn pump_reattach(&mut self, now: Instant) -> Task<Message> {
        // An attempt another start took the card from has no answer coming.
        for (card, lost) in &mut self.chat_ui.reattach.chats {
            if let Step::Attaching(target) = lost.step
                && !matches!(self.chat_ui.phases.get(card),
                    Some(Phase::Starting(attempt)) if attempt.target == target)
            {
                lost.step = Step::Waiting(now);
                lost.held_quiet = None;
            }
        }
        let registry = self.workspace_model.identity;
        let cards = &self.cards;
        if self.workspace_write_held() {
            // Reconcile the same waiting entries from the writable snapshot;
            // another timer cannot make the writer available sooner.
            self.chat_ui.reattach.wake = None;
            for (card, lost) in &mut self.chat_ui.reattach.chats {
                if matches!(lost.step, Step::Waiting(_))
                    && let Some(CardRuntime::Chat(runtime)) = cards.get(card)
                {
                    lost.waiting_for_workspace
                        .get_or_insert((registry, runtime.target));
                }
            }
            return self.show_reattaching(now);
        }
        self.chat_ui.reattach.chats.retain(|card, lost| {
            lost.waiting_for_workspace
                .take()
                .is_none_or(|(held_registry, target)| {
                    registry == held_registry
                        && matches!(cards.get(card),
                    Some(CardRuntime::Chat(runtime)) if runtime.target == target)
                })
        });
        let mut attaching = self
            .chat_ui
            .reattach
            .chats
            .values()
            .filter(|lost| matches!(lost.step, Step::Attaching(_)))
            .count();
        let mut due = self
            .chat_ui
            .reattach
            .chats
            .iter()
            .filter_map(|(card, lost)| match lost.step {
                Step::Waiting(due) if due <= now => Some((
                    self.workspace.visibility(*card) != Some(VisibilityClass::Visible),
                    due,
                    *card,
                )),
                _ => None,
            })
            .collect::<Vec<_>>();
        due.sort_unstable_by_key(|(hidden, due, _)| (*hidden, *due));
        // A window that speaks another protocol than a card's daemon cannot
        // attach to it, however often it asks. The daemon's banner says what
        // to do, and the daemon that answers after it is asked again.
        let mut tasks = Vec::new();
        for (_, _, card) in due {
            let incompatible = self.card_service_incompatible(card);
            let session = match self.reattach_readiness(card) {
                Readiness::Now(session) if !incompatible => session,
                Readiness::Later if !incompatible => {
                    if let Some(lost) = self.chat_ui.reattach.chats.get_mut(&card) {
                        lost.step = Step::Waiting(now + RECHECK);
                    }
                    continue;
                }
                // Still due: that start's answer comes here.
                Readiness::Awaited if !incompatible => continue,
                Readiness::Never(why) => {
                    tracing::debug!(%card, why, "a chat is left to its pane");
                    self.chat_ui.reattach.chats.remove(&card);
                    continue;
                }
                Readiness::Now(_) | Readiness::Later | Readiness::Awaited => {
                    self.chat_ui.reattach.chats.remove(&card);
                    continue;
                }
            };
            if attaching >= CONCURRENT {
                continue;
            }
            let coming_up = self
                .chat_ui
                .reattach
                .chats
                .get(&card)
                .is_some_and(|lost| lost.coming_up);
            let intent = automatic_intent(
                // A pane whose device isn't connected starts nothing.
                self.card_endpoint(card)
                    .map_or(true, |endpoint| endpoint.is_remote()),
                coming_up || self.chat_runs_as_open_agent(card, &session),
                crate::instance::window_restore_policy(),
            );
            let task = self.start_chat(card, *session, intent, None, false);
            let started = self.chat_ui.attempt(card).map(|attempt| attempt.target);
            let Some(lost) = self.chat_ui.reattach.chats.get_mut(&card) else {
                continue;
            };
            match started {
                Some(target) => {
                    lost.attach_only = intent == chat::Intent::RestoreExisting;
                    lost.attempts += 1;
                    lost.step = Step::Attaching(target);
                    attaching += 1;
                    tracing::debug!(%card, attempt = lost.attempts, "reconnecting a chat by itself");
                    tasks.push(task);
                }
                // Refused before it began, for a reason its pane now gives.
                None => lost.step = Step::GaveUp { again: false },
            }
        }
        // Whatever was closed since has nothing left to attach, one that got
        // back some other way has nothing left to retry, and a connection
        // that has held is as good as one that was never lost.
        let cards = &self.cards;
        self.chat_ui.reattach.chats.retain(|card, lost| {
            let Some(CardRuntime::Chat(runtime)) = cards.get(card) else {
                return false;
            };
            match lost.step {
                Step::Waiting(_) | Step::Attaching(_) => true,
                Step::GaveUp { .. } => !runtime.connected(),
                Step::Held(since) => now.saturating_duration_since(since) < SETTLED_AFTER,
            }
        });
        tasks.push(self.show_reattaching(now));
        self.report_reattach();
        tasks.push(self.arm_reattach(now));
        Task::batch(tasks)
    }

    /// Whether `card`'s conversation may be put back without being asked.
    fn reattach_readiness(&self, card: CardId) -> Readiness {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return Readiness::Never("it shows no chat");
        };
        let open = self
            .card_state(card)
            .is_some_and(|state| state.existence.is_open());
        let latest = runtime.latest_snapshot();
        let never = [
            (!runtime.disconnected, "it is connected"),
            (runtime.is_draft(), "it has not started"),
            (
                runtime.closed_elsewhere || self.chat_closed_elsewhere(card),
                "it was closed elsewhere",
            ),
            // Its provider had stopped: there is nothing to rejoin, and
            // starting it again is the reader's to ask for. An idle-parked
            // provider is still an ordinary chat to rejoin. The connection
            // may have reported that after the pane last read it.
            (
                latest.exited && !(latest.provider_parked && latest.read_only_reason.is_none()),
                "its agent had stopped",
            ),
            (runtime.resume_failed, "its resume failed"),
            (
                runtime.start_blocked.is_some() || self.chat_retry_blocked(card),
                "its start was refused",
            ),
            (runtime.capacity_refused(), "the background service is full"),
            (runtime.missing_cli_failed(), "its agent isn't installed"),
            (
                runtime.auth_error().is_some(),
                "its account needs signing in",
            ),
            (
                self.chat_ui.fresh_offers.contains(&card),
                "it offers a new chat",
            ),
            (
                self.chat_ui.removed_accounts.contains(&card),
                "its account was removed",
            ),
            // A launch the reader asked for is theirs to repeat.
            (
                self.chat_ui.explicit_starts.contains_key(&card),
                "the reader started it",
            ),
            (
                self.shared_views.quarantined.contains(&card),
                "its saved session is unconfirmed",
            ),
            (
                self.deleting_card_reason(card).is_some() || !open,
                "it is closing",
            ),
        ];
        if let Some((_, why)) = never.into_iter().find(|(holds, _)| *holds) {
            return Readiness::Never(why);
        }
        // A start of the reader's, the daemon handing the pane its
        // conversation's new host, or a reopen waiting for its conversation
        // to stop: each attaches the card itself.
        if self.chat_start_pending(card)
            || self.chat_awaiting_admission(card)
            || self.holds_reopen(card)
            || self.chat_has_reopening_attachment(card)
        {
            return Readiness::Awaited;
        }
        // What the pane's own Reconnect waits for, and an update about to
        // replace the daemon.
        if self.window_exit.update_prepared
            || runtime.commands.awaits_outcome()
            || runtime.choosing_attachments()
            || runtime.attachment_inserts.count() > 0
        {
            return Readiness::Later;
        }
        Readiness::Now(Box::new(runtime.session.clone()))
    }

    /// Tells each pane whether its conversation is on its way back.
    ///
    /// A pane waits on the outage only while the window's banner names it.
    /// One whose own attempt found nothing to reach before the banner did
    /// says it is reconnecting until the banner appears, rather than naming
    /// an outage nothing else on screen confirms. One that lost its
    /// connection only a moment ago says nothing, unless the banner does, and
    /// what was on its way to it is given up only then.
    fn show_reattaching(&mut self, now: Instant) -> Task<Message> {
        let away = self.daemon_out_of_reach();
        let reattach = &self.chat_ui.reattach;
        let mut told = Vec::new();
        let mut given_up = Vec::new();
        for (card, runtime) in &mut self.cards {
            if let CardRuntime::Chat(runtime) = runtime {
                let pending = reattach.pending(*card);
                let rejoin = match reattach.chats.get(card) {
                    Some(_) if pending && away => Rejoin::OutOfReach,
                    Some(lost) if pending && (lost.quiet(now) || lost.is_held_quiet()) => {
                        Rejoin::Quiet
                    }
                    Some(lost) if pending && lost.returning => Rejoin::Rejoining,
                    // Its quick attempts are spent while nothing on screen
                    // says what it waits on: its reason is the only word.
                    Some(lost) if pending && lost.attempts >= DELAYS.len() => Rejoin::Lingering,
                    Some(_) if pending => Rejoin::Following,
                    Some(lost) if runtime.disconnected && lost.stopped => Rejoin::DaemonStopped,
                    _ => Rejoin::Left,
                };
                let quiet = runtime.reconnects_quietly();
                runtime.set_rejoin(rejoin);
                if !runtime.disconnected || runtime.reconnects_quietly() {
                    continue;
                }
                if quiet {
                    told.push(*card);
                }
                // A first message waits out an attempt that is under way.
                if !runtime.commands.is_idle() || runtime.queued.is_some() {
                    given_up.push(runtime.target);
                }
            }
        }
        for card in told {
            // What was said once isn't taken back until the chat is.
            if let Some(lost) = self.chat_ui.reattach.chats.get_mut(&card) {
                lost.quiet_until = None;
                lost.held_quiet = None;
            }
            self.chat_loss_shows(card);
        }
        Task::batch(
            given_up
                .into_iter()
                .map(|target| self.give_up_put_off(target)),
        )
    }

    /// Arms the timer for the earliest attempt still to come, unless one
    /// that fires no later is already out.
    fn arm_reattach(&mut self, now: Instant) -> Task<Message> {
        let reattach = &mut self.chat_ui.reattach;
        let Some(due) = reattach
            .chats
            .values()
            .flat_map(|lost| {
                let next = match lost.step {
                    Step::Waiting(due) if due > now => Some(due),
                    // One already due stands behind an attempt or another
                    // start, whose answer looks again. Should none come, this
                    // does.
                    Step::Waiting(_) => Some(now + STANDBY),
                    _ => None,
                };
                // Its pane speaks once its quiet time is over.
                let speaks = lost.quiet_until.filter(|until| {
                    now < *until && matches!(lost.step, Step::Waiting(_) | Step::Attaching(_))
                });
                next.into_iter().chain(speaks)
            })
            .min()
        else {
            return Task::none();
        };
        if reattach.wake.is_some_and(|wake| wake > now && wake <= due) {
            return Task::none();
        }
        reattach.wake = Some(due);
        cosmic::task::future(async move {
            tokio::time::sleep_until(due.into()).await;
            action(Action::ReattachDue(due))
        })
    }

    /// Says how the attempts went, once, when none is left under way: how
    /// many conversations came back, and how many still wait for the reader.
    /// The notice that stands follows that second number down as the reader
    /// reconnects them.
    fn report_reattach(&mut self) {
        let reattach = &mut self.chat_ui.reattach;
        if reattach
            .chats
            .values()
            .any(|lost| matches!(lost.step, Step::Waiting(_) | Step::Attaching(_)))
        {
            return;
        }
        let failed = reattach
            .chats
            .iter()
            .filter_map(|(card, lost)| matches!(lost.step, Step::GaveUp { .. }).then_some(*card))
            .collect::<HashSet<_>>();
        // One that came back and was lost for good since counts once, as
        // what it ended as.
        let reconnected = std::mem::take(&mut reattach.reconnected)
            .difference(&failed)
            .count();
        if reconnected == 0 && failed == reattach.reported_failed {
            return;
        }
        // The reader reconnecting the rest takes the count down with them,
        // and a notice they dismissed is not raised again for that. One more
        // conversation left to them is news, whatever the count.
        let fewer = reconnected == 0 && failed.is_subset(&reattach.reported_failed);
        reattach.reported_failed = failed;
        let failed = reattach.reported_failed.len();
        if fewer
            && !self
                .notices
                .entries
                .iter()
                .any(|entry| entry.notice.key == Some(NoticeKey::ChatReattach))
        {
            return;
        }
        let chats = |count: usize| if count == 1 { "chat" } else { "chats" };
        let notice = match (reconnected, failed) {
            (0, 0) => return self.resolve_notice(NoticeKey::ChatReattach),
            (reconnected, 0) => TransientNotice::success(
                Raised::Background,
                format!("Reconnected {reconnected} {}.", chats(reconnected)),
            ),
            (0, failed) => TransientNotice::warning(
                Raised::Background,
                format!(
                    "{failed} {} couldn't reconnect. {FAILED_NEXT}",
                    chats(failed)
                ),
            ),
            (reconnected, failed) => TransientNotice::warning(
                Raised::Background,
                format!(
                    "Reconnected {reconnected} {}; {failed} couldn't reconnect. {FAILED_NEXT}",
                    chats(reconnected)
                ),
            ),
        };
        self.report_notice(notice.with_key(NoticeKey::ChatReattach));
    }
}

/// What an automatic attempt asks of the daemon. It only ever puts the pane
/// back on its conversation, and rejoins only what the daemon still hosts
/// where anything more would start what nobody asked for.
fn automatic_intent(
    remote: bool,
    daemon_starts_it: bool,
    policy: crate::instance::WindowRestorePolicy,
) -> chat::Intent {
    if remote || daemon_starts_it {
        // A device's ordinary bridge starts its daemon on connection, and
        // nothing may start one there unasked; an attach-only attempt goes
        // over the bridge that never does. An agent the daemon manages runs
        // where its registry says: a provider the window started beside it
        // would not be the agent's, and its pane would stop following it.
        // Nor may one be started beside a chat the daemon is bringing up.
        chat::Intent::RestoreExisting
    } else {
        // A window that may only attach to what exists keeps to that.
        chat::client::restore_intent(chat::Intent::Restore, policy)
    }
}

/// Where the reader finds what the attempts left for them.
const FAILED_NEXT: &str = "Each one says why in its pane.";

#[cfg(test)]
pub(super) mod tests {
    use super::super::tests::{
        answer_start, chat_runtime, chat_runtime_mut, fixture_handle, live_chat,
        live_chat_for_provider, settle, submit, visible_text, write,
    };
    use super::*;
    use crate::daemon_health::State as Health;

    pub(in crate::app::chat_ui) fn test_app() -> Cagents {
        crate::app::tests::context_inspector_test_app(false)
    }

    fn away() -> Health {
        Health::Unreachable {
            since: std::time::SystemTime::now(),
        }
    }

    /// The connection of `card`'s conversation dropped at `now`, long enough
    /// ago for its pane to say so.
    fn lose(app: &mut Cagents, card: CardId, now: Instant) {
        lose_quietly(app, card, now);
        app.chat_loss_shows_for_test(card);
    }

    /// The connection of `card`'s conversation drops at `now`.
    fn lose_quietly(app: &mut Cagents, card: CardId, now: Instant) {
        let target = chat_runtime(app, card).target;
        chat_runtime(app, card)
            .handle()
            .expect("a connected conversation")
            .disconnect_for_test();
        let runtime = app.chat_runtime_mut(target).expect("chat runtime");
        runtime.disconnected = true;
        runtime.error = Some("fixture: the daemon went away".into());
        drop(app.chat_connection_lost(card, now));
    }

    pub(in crate::app::chat_ui) fn attempt(app: &Cagents, card: CardId) -> Option<Target> {
        app.chat_ui.attempt(card).map(|attempt| attempt.target)
    }

    fn refuse(app: &mut Cagents, card: CardId, recovery: chat::Recovery) {
        let target = attempt(app, card).expect("an attempt is out");
        answer_start(
            app,
            target,
            Err(chat::StartFailure {
                message: "fixture: the daemon refused".into(),
                recovery,
            }),
        );
    }

    /// The attempt that is out for `card` brings back the conversation it
    /// asked for, or a first one.
    fn reconnect(app: &mut Cagents, card: CardId) {
        let attempt = app.chat_ui.attempt(card).expect("an attempt is out");
        let target = attempt.target;
        let thread = attempt.session.launch.session_id.clone();
        let handle = fixture_handle(app, card, thread.as_deref().or(Some("thread")));
        answer_start(app, target, Ok(handle));
    }

    /// The time is over for which a chat reconnects in silence.
    pub(in crate::app::chat_ui) fn end_the_silence(app: &mut Cagents) {
        drop(app.pump_reattach(Instant::now() + UNMENTIONED));
    }

    /// The attempt that is out for `card` finds nobody.
    pub(in crate::app::chat_ui) fn nobody_is_there(app: &mut Cagents, card: CardId) {
        let target = attempt(app, card).expect("an attempt is out");
        let refusal = chat::StartFailure {
            message: "fixture: nobody there".into(),
            recovery: chat::Recovery::Unreached,
        };
        super::super::tests::answer_start(app, target, Err(refusal));
    }

    /// Makes the attempt `card` waits for, and returns when it was due.
    pub(in crate::app::chat_ui) fn make_attempt(app: &mut Cagents, card: CardId) -> Instant {
        let due = app.chat_ui.reattach.due(card).expect("an attempt to come");
        drop(app.pump_reattach(due));
        assert!(attempt(app, card).is_some(), "the attempt started when due");
        due
    }

    fn activity(app: &Cagents, card: CardId) -> Option<crate::agent::ActivityState> {
        let reported = app.sidebar_state.card_activity(card)?;
        Some(reported.state)
    }

    /// A chat whose agent works, and whose daemon is replaced at `now`.
    fn working_chat_quietly_lost(app: &mut Cagents, now: Instant) -> CardId {
        use crate::agent::{Activity, ActivityState};
        let card = live_chat_for_provider(app, Provider::Claude, Some(THREAD));
        let working = Activity::new(Provider::Claude, ActivityState::Working);
        app.observe_agent_activity_for_card(card, Some(working));
        lose_quietly(app, card, now);
        card
    }

    /// A daemon that is replaced, as in an update, is back within a moment.
    /// Until then a chat reads as it did, and takes what its reader writes,
    /// also while the window attaches it again.
    #[test]
    fn a_chat_whose_daemon_is_replaced_reads_as_it_did() {
        use crate::agent::ActivityState;
        let mut app = test_app();
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some(THREAD));
        let shown = visible_text(&app, card);
        app.observe_agent_activity_for_card(
            card,
            Some(crate::agent::Activity::new(
                Provider::Claude,
                ActivityState::Working,
            )),
        );
        drop(app.update(Message::DaemonHealth(Health::Away {
            since: std::time::SystemTime::now(),
        })));
        lose_quietly(&mut app, card, Instant::now());
        let unchanged = |app: &Cagents| {
            assert_eq!(chat_runtime(app, card).rejoin, Rejoin::Quiet);
            assert_eq!(visible_text(app, card), shown);
            assert_eq!(activity(app, card), Some(ActivityState::Working));
        };
        unchanged(&app);

        // The next one answers, so nothing waits any longer.
        drop(app.update(Message::DaemonHealth(Health::Responsive)));
        assert!(attempt(&app, card).is_some(), "asked at once");
        unchanged(&app);
        write(&mut app, card, "Go on");
        assert_eq!(chat_runtime(&app, card).composer.text().trim(), "Go on");

        reconnect(&mut app, card);
        let runtime = chat_runtime(&app, card);
        assert!(!runtime.disconnected);
        assert_eq!(runtime.composer.text().trim(), "Go on");
        assert!(notices(&app).is_empty(), "nobody was told that it went");
    }

    fn next_chat_action(
        executor: &tokio::runtime::Runtime,
        task: Task<Message>,
        wanted: fn(&Action) -> bool,
    ) -> Message {
        use iced::futures::StreamExt;
        executor.block_on(async move {
            let mut output = iced::runtime::task::into_stream(task).unwrap();
            while let Some(event) = output.next().await {
                if let iced::runtime::Action::Output(cosmic::Action::App(Message::ChatUi(action))) =
                    event
                    && wanted(&action)
                {
                    return Message::ChatUi(action);
                }
            }
            panic!("nothing followed");
        })
    }

    /// Attaching a file while a chat reconnects quietly is not refused with
    /// "still starting": the chooser and staging finish and keep the file
    /// across the reconnect, and cancelling the chooser lets the held start
    /// connect right away.
    #[test]
    fn attaching_a_file_while_reconnecting_quietly_is_kept_across_reconnect() {
        let _admission = attachment_draft::test_admission();
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let files = super::super::tests::chosen_files(directory.path(), 1);

        let mut app = test_app();
        let card = working_chat_quietly_lost(&mut app, Instant::now());
        write(&mut app, card, "Kept words");
        make_attempt(&mut app, card);
        let target = chat_runtime(&app, card).target;
        let attaching = attempt(&app, card).expect("reattach attempt in flight");
        assert!(app.chat_rejoins_quietly(card));
        assert!(app.takes_messages(card));
        assert!(
            chat_runtime(&app, card)
                .composer_action_rows(false, false)
                .contains(&(ComposerRow::Attach, true)),
            "attaching is offered while reconnecting quietly"
        );

        drop(app.update(Message::ChatUi(Action::Attach(target))));
        assert_eq!(chat_runtime(&app, card).composer_note(), None);
        assert!(chat_runtime(&app, card).choosing_attachments());
        let choice = attachment_inserts::Work::from_pending(
            chat_runtime(&app, card)
                .attachment_inserts
                .admission
                .pending_chooser()
                .expect("file chooser opened"),
        );

        let handle = fixture_handle(&app, card, Some(THREAD));
        let ready = Ready(Arc::new(Mutex::new(Some(Ok(handle)))));
        drop(app.update(Message::ChatUi(Action::Ready(attaching, ready.clone()))));
        assert!(app.holds_start(card));
        assert_eq!(attempt(&app, card), Some(attaching));
        assert_eq!(chat_runtime(&app, card).target, target);

        let staging = app.update(Message::ChatUi(Action::Attached(choice, Ok(Some(files)))));
        assert!(app.holds_start(card));
        assert_eq!(chat_runtime(&app, card).target, target);

        let staged = next_chat_action(&executor, staging, |action| {
            matches!(action, Action::AttachmentsPrepared(..))
        });
        let settled = app.update(staged);
        let offered = next_chat_action(&executor, settled, |action| {
            matches!(action, Action::Ready(..))
        });
        drop(app.update(offered));

        let runtime = chat_runtime(&app, card);
        assert!(runtime.connected());
        assert_eq!(runtime.target, attaching);
        assert_eq!(runtime.attachments.len(), 1);
        assert_eq!(runtime.composer.text().trim(), "Kept words");
        assert_eq!(runtime.composer_note(), None);
        assert!(!ready.connects(), "held start was handed over once");
        assert!(notices(&app).is_empty(), "nobody was told that it went");

        // Cancelling the file chooser releases a held reconnect immediately.
        let mut app = test_app();
        let card = working_chat_quietly_lost(&mut app, Instant::now());
        make_attempt(&mut app, card);
        let target = chat_runtime(&app, card).target;
        let attaching = attempt(&app, card).expect("reattach attempt in flight");
        drop(app.update(Message::ChatUi(Action::Attach(target))));
        let choice = attachment_inserts::Work::from_pending(
            chat_runtime(&app, card)
                .attachment_inserts
                .admission
                .pending_chooser()
                .expect("file chooser opened"),
        );
        let handle = fixture_handle(&app, card, Some(THREAD));
        let ready = Ready(Arc::new(Mutex::new(Some(Ok(handle)))));
        drop(app.update(Message::ChatUi(Action::Ready(attaching, ready))));
        assert!(app.holds_start(card));
        let cancelled = app.update(Message::ChatUi(Action::Attached(choice, Ok(None))));
        let offered = next_chat_action(&executor, cancelled, |action| {
            matches!(action, Action::Ready(..))
        });
        drop(app.update(offered));
        assert!(chat_runtime(&app, card).connected());
        assert!(chat_runtime(&app, card).attachments.is_empty());

        // An idle-parked chat reconnecting quietly still offers and accepts Attach.
        let mut app = test_app();
        let parked = live_chat_for_provider(&mut app, Provider::Claude, Some(THREAD));
        let live_handle = Arc::clone(chat_runtime(&app, parked).handle().unwrap());
        let mut snapshot = (*live_handle.snapshot()).clone();
        snapshot.exited = true;
        snapshot.provider_parked = true;
        snapshot.read_only_reason = None;
        snapshot.generation += 1;
        live_handle.publish_snapshot_for_test(snapshot);
        let target = chat_runtime(&app, parked).target;
        app.chat_runtime_mut(target).unwrap().refresh();
        lose_quietly(&mut app, parked, Instant::now());
        make_attempt(&mut app, parked);
        assert!(
            chat_runtime(&app, parked)
                .composer_action_rows(false, false)
                .contains(&(ComposerRow::Attach, true))
        );
        drop(app.update(Message::ChatUi(Action::Attach(target))));
        assert!(chat_runtime(&app, parked).choosing_attachments());
        assert_eq!(chat_runtime(&app, parked).composer_note(), None);
    }

    /// Pasting an image, dropping a file, removing an attachment, and quoting
    /// all stay in the composer while a chat reconnects quietly, survive the
    /// reconnect, and send cleanly once connected.
    #[test]
    fn pasting_and_dropping_while_reconnecting_quietly_survive_reconnect_and_send() {
        let _admission = attachment_draft::test_admission();
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let files = super::super::tests::chosen_files(directory.path(), 1);
        let drop_payload = || {
            file_drop::Payload::new(
                "text/uri-list".into(),
                format!("{}\n", Url::from_file_path(&files[0]).unwrap()).into_bytes(),
            )
        };

        // Pasting an image while attaching quietly, then pressing Send while it
        // loads, delivers both text and image once the held start connects.
        chat::attachment_assets::with_test_image(|image| {
            let token = image.reference.as_ref().unwrap().token();
            let mut app = test_app();
            let card = working_chat_quietly_lost(&mut app, Instant::now());
            write(&mut app, card, "See this");
            make_attempt(&mut app, card);
            let target = chat_runtime(&app, card).target;
            let attaching = attempt(&app, card).expect("reattach attempt in flight");

            drop(app.update(Message::ChatUi(Action::Paste(target))));
            assert_eq!(chat_runtime(&app, card).composer_note(), None);
            let paste = attachment_inserts::Work::from_pending(
                chat_runtime(&app, card)
                    .attachment_inserts
                    .admission
                    .pending_clipboard()
                    .expect("clipboard read started"),
            );

            let handle = fixture_handle(&app, card, Some(THREAD));
            let ready = Ready(Arc::new(Mutex::new(Some(Ok(handle)))));
            drop(app.update(Message::ChatUi(Action::Ready(attaching, ready))));
            assert!(app.holds_start(card));

            let bytes = b"fixture".to_vec();
            let probe = clipboard_image::Image::try_from((bytes, "image/png".into())).unwrap();
            let saving = app.update(Message::ChatUi(Action::PastedImage(paste, Ok(Some(probe)))));
            assert!(app.holds_start(card));
            assert_eq!(chat_runtime(&app, card).attachment_inserts.count(), 1);

            drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
            assert!(
                chat_runtime(&app, card)
                    .attachment_inserts
                    .admission
                    .has_pending_send()
            );
            assert_eq!(chat_runtime(&app, card).composer_note(), None);

            let image_job = match next_chat_action(&executor, saving, |action| {
                matches!(action, Action::ImageSaved(..))
            }) {
                Message::ChatUi(Action::ImageSaved(job, _)) => job,
                _ => unreachable!(),
            };
            let settled = app.update(Message::ChatUi(Action::ImageSaved(
                image_job,
                Ok(image.clone()),
            )));
            assert!(app.waits_for_chat_return(card));
            let offered = next_chat_action(&executor, settled, |action| {
                matches!(action, Action::Ready(..))
            });
            drop(app.update(offered));

            let runtime = chat_runtime(&app, card);
            assert!(runtime.connected());
            assert_eq!(runtime.target, attaching);
            assert!(runtime.idle_resume.is_none());
            let sent = runtime.commands.in_flight().expect("sent after reconnect");
            assert!(
                sent.sent
                    .as_deref()
                    .is_some_and(|text| text.contains("See this") && text.contains(&token)),
                "{:?}",
                sent.sent
            );
            assert_eq!(sent.sent_attachments, [image]);
            assert!(runtime.attachments.is_empty());
            assert!(notices(&app).is_empty());
        });

        // Dropping a file, quoting lines, and removing an attachment work while
        // reconnecting quietly.
        let mut app = test_app();
        let card = working_chat_quietly_lost(&mut app, Instant::now());
        write(&mut app, card, "Check");
        make_attempt(&mut app, card);
        let target = chat_runtime(&app, card).target;
        let attaching = attempt(&app, card).expect("reattach attempt in flight");

        let dropping = app.update(Message::ChatUi(Action::Dropped(target, drop_payload())));
        assert_eq!(chat_runtime(&app, card).composer_note(), None);
        assert_eq!(chat_runtime(&app, card).attachment_inserts.count(), 1);

        let handle = fixture_handle(&app, card, Some(THREAD));
        let ready = Ready(Arc::new(Mutex::new(Some(Ok(handle)))));
        drop(app.update(Message::ChatUi(Action::Ready(attaching, ready))));
        assert!(app.holds_start(card));

        let prepared = next_chat_action(&executor, dropping, |action| {
            matches!(action, Action::DropPrepared(..))
        });
        let settled = app.update(prepared);
        assert_eq!(chat_runtime(&app, card).attachments.len(), 1);
        drop(app.update(Message::ChatUi(Action::Quote(
            target,
            "About src/retry.rs:6, in the unstaged changes:\n\n```rs\nlet a;\n```\n\n".into(),
        ))));
        assert_eq!(chat_runtime(&app, card).composer_note(), None);
        assert_eq!(chat_runtime(&app, card).composer.quotes().len(), 1);

        let offered = next_chat_action(&executor, settled, |action| {
            matches!(action, Action::Ready(..))
        });
        drop(app.update(offered));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.connected());
        assert_eq!(runtime.attachments.len(), 1);
        assert_eq!(runtime.composer.quotes().len(), 1);

        // Removing an attachment during a quiet reconnect attempt is accepted.
        lose_quietly(&mut app, card, Instant::now());
        make_attempt(&mut app, card);
        assert!(app.chat_rejoins_quietly(card));
        let target = chat_runtime(&app, card).target;
        drop(app.update(Message::ChatUi(Action::RemoveAttachment(
            target,
            0,
            Removal::Pointer,
        ))));
        assert_eq!(chat_runtime(&app, card).composer_note(), None);
        assert!(chat_runtime(&app, card).attachments.is_empty());

        // A busy chat without native queueing accepts a drop and deferred Queue
        // send while quietly reconnecting, then queues it locally on reconnect.
        let mut app = test_app();
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some(THREAD));
        let live_handle = Arc::clone(chat_runtime(&app, card).handle().unwrap());
        let mut busy = (*live_handle.snapshot()).clone();
        busy.ready = true;
        busy.busy = true;
        busy.capabilities.queue = false;
        busy.capabilities.attachments = true;
        busy.generation += 1;
        live_handle.publish_snapshot_for_test(busy);
        let target = chat_runtime(&app, card).target;
        app.chat_runtime_mut(target).unwrap().refresh();
        lose_quietly(&mut app, card, Instant::now());
        make_attempt(&mut app, card);

        let dropping = app.update(Message::ChatUi(Action::Dropped(target, drop_payload())));
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Queue))));
        assert!(
            chat_runtime(&app, card)
                .attachment_inserts
                .admission
                .has_pending_send()
        );
        let prepared = next_chat_action(&executor, dropping, |action| {
            matches!(action, Action::DropPrepared(..))
        });
        drop(app.update(prepared));
        assert_eq!(chat_runtime(&app, card).composer_note(), None);
        assert!(app.waits_for_chat_return(card));
        assert!(app.chat_composer_read_only(card));
        // Once a message waits for return, the box is fixed and refuses paste.
        drop(app.update(Message::ChatUi(Action::Paste(target))));
        assert_eq!(chat_runtime(&app, card).attachment_inserts.count(), 0);
        assert!(chat_runtime(&app, card).composer_note().is_some());

        let attaching = attempt(&app, card).expect("reattach attempt in flight");
        let handle = fixture_handle(&app, card, Some(THREAD));
        let mut back = (*handle.snapshot()).clone();
        back.busy = true;
        back.capabilities.queue = false;
        back.capabilities.attachments = true;
        back.generation += 1;
        handle.publish_snapshot_for_test(back);
        answer_start(&mut app, attaching, Ok(handle));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.connected());
        assert!(runtime.idle_resume.is_none());
        assert_eq!(runtime.followups.len(), 1);
        assert_eq!(runtime.followups[0].attachments.len(), 1);
    }

    /// A quiet reconnect whose `Ready(Ok)` is already held for a file chooser
    /// or attachment staging stays quiet past `UNMENTIONED`, keeps the box
    /// writable, lets a deferred Send go, and raises no "Reconnected" notice
    /// once the held start connects.
    #[test]
    fn a_held_quiet_reconnect_stays_quiet_past_the_quiet_window() {
        let _admission = attachment_draft::test_admission();
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let files = super::super::tests::chosen_files(directory.path(), 1);
        let drop_payload = || {
            file_drop::Payload::new(
                "text/uri-list".into(),
                format!("{}\n", Url::from_file_path(&files[0]).unwrap()).into_bytes(),
            )
        };

        // File chooser open past `UNMENTIONED` while `Ready(Ok)` is held.
        let mut app = test_app();
        let lost = Instant::now();
        let card = working_chat_quietly_lost(&mut app, lost);
        write(&mut app, card, "Still browsing");
        make_attempt(&mut app, card);
        let target = chat_runtime(&app, card).target;
        let attaching = attempt(&app, card).expect("reattach attempt in flight");
        drop(app.update(Message::ChatUi(Action::Attach(target))));
        let choice = attachment_inserts::Work::from_pending(
            chat_runtime(&app, card)
                .attachment_inserts
                .admission
                .pending_chooser()
                .expect("file chooser opened"),
        );
        let handle = fixture_handle(&app, card, Some(THREAD));
        let ready = Ready(Arc::new(Mutex::new(Some(Ok(handle)))));
        drop(app.update(Message::ChatUi(Action::Ready(attaching, ready))));
        assert!(app.holds_start(card));

        app.chat_ui
            .reattach
            .chats
            .get_mut(&card)
            .unwrap()
            .quiet_until = Some(lost);
        drop(app.pump_reattach(Instant::now()));
        assert_eq!(chat_runtime(&app, card).rejoin, Rejoin::Quiet);
        assert!(app.chat_rejoins_quietly(card));
        assert!(!app.chat_composer_read_only(card));
        assert!(
            !visible_text(&app, card)
                .iter()
                .any(|text| text.contains("Reconnecting")),
            "held quiet reconnect must not show a lost-connection card"
        );

        let staging = app.update(Message::ChatUi(Action::Attached(
            choice,
            Ok(Some(files.clone())),
        )));
        let staged = next_chat_action(&executor, staging, |action| {
            matches!(action, Action::AttachmentsPrepared(..))
        });
        let settled = app.update(staged);
        let offered = next_chat_action(&executor, settled, |action| {
            matches!(action, Action::Ready(..))
        });
        drop(app.update(offered));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.connected());
        assert_eq!(runtime.attachments.len(), 1);
        assert_eq!(runtime.composer.text().trim(), "Still browsing");
        assert!(
            notices(&app).is_empty(),
            "held quiet reconnect must not raise a Reconnected notice"
        );

        // Dropped file with deferred Send past `UNMENTIONED` while `Ready(Ok)`
        // is held still sends with the attachment and raises no notice.
        let mut app = test_app();
        let lost = Instant::now();
        let card = working_chat_quietly_lost(&mut app, lost);
        write(&mut app, card, "Send after slow drop");
        make_attempt(&mut app, card);
        let target = chat_runtime(&app, card).target;
        let attaching = attempt(&app, card).expect("reattach attempt in flight");
        let dropping = app.update(Message::ChatUi(Action::Dropped(target, drop_payload())));
        let handle = fixture_handle(&app, card, Some(THREAD));
        let ready = Ready(Arc::new(Mutex::new(Some(Ok(handle)))));
        drop(app.update(Message::ChatUi(Action::Ready(attaching, ready))));
        assert!(app.holds_start(card));
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
        assert!(
            chat_runtime(&app, card)
                .attachment_inserts
                .admission
                .has_pending_send()
        );

        app.chat_ui
            .reattach
            .chats
            .get_mut(&card)
            .unwrap()
            .quiet_until = Some(lost);
        drop(app.pump_reattach(Instant::now()));
        assert_eq!(chat_runtime(&app, card).rejoin, Rejoin::Quiet);
        assert!(!app.chat_composer_read_only(card));

        let prepared = next_chat_action(&executor, dropping, |action| {
            matches!(action, Action::DropPrepared(..))
        });
        let settled = app.update(prepared);
        assert_eq!(chat_runtime(&app, card).composer_note(), None);
        assert_eq!(chat_runtime(&app, card).rejoin, Rejoin::Quiet);
        assert!(app.waits_for_chat_return(card));
        let offered = next_chat_action(&executor, settled, |action| {
            matches!(action, Action::Ready(..))
        });
        drop(app.update(offered));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.connected());
        assert!(runtime.idle_resume.is_none());
        let sent = runtime.commands.in_flight().expect("sent after reconnect");
        assert_eq!(sent.sent.as_deref().unwrap().trim(), "Send after slow drop");
        assert_eq!(sent.sent_attachments.len(), 1);
        assert!(notices(&app).is_empty());

        // An outage banner still overrides a held quiet reconnect.
        let mut app = test_app();
        let card = working_chat_quietly_lost(&mut app, Instant::now());
        make_attempt(&mut app, card);
        let target = chat_runtime(&app, card).target;
        let attaching = attempt(&app, card).expect("reattach attempt in flight");
        drop(app.update(Message::ChatUi(Action::Attach(target))));
        let handle = fixture_handle(&app, card, Some(THREAD));
        let ready = Ready(Arc::new(Mutex::new(Some(Ok(handle)))));
        drop(app.update(Message::ChatUi(Action::Ready(attaching, ready))));
        assert!(app.holds_start(card));
        drop(app.update(Message::DaemonHealth(away())));
        assert_eq!(chat_runtime(&app, card).rejoin, Rejoin::OutOfReach);

        // WaitingForWorkspace makes the box read-only during quiet reconnect,
        // and takes_messages agrees with dispatch.
        let mut app = test_app();
        let card = working_chat_quietly_lost(&mut app, Instant::now());
        make_attempt(&mut app, card);
        let target = chat_runtime(&app, card).target;
        let attaching = attempt(&app, card).expect("reattach attempt in flight");
        app.set_workspace_reopening(Some(
            crate::app::shared_views::WorkspaceReopening::Unverified,
        ));
        let handle = fixture_handle(&app, card, Some(THREAD));
        let ready = Ready(Arc::new(Mutex::new(Some(Ok(handle)))));
        drop(app.update(Message::ChatUi(Action::Ready(attaching, ready))));
        assert!(app.chat_rejoins_quietly(card));
        assert!(app.chat_composer_read_only(card));
        assert!(!app.takes_messages(card));
        drop(app.update(Message::ChatUi(Action::Attach(target))));
        assert!(!chat_runtime(&app, card).choosing_attachments());
    }

    /// What the reader sends while a chat's daemon is replaced goes once,
    /// when the chat is back, whether or not the window is already attaching
    /// it.
    #[test]
    fn a_message_sent_while_the_daemon_is_replaced_goes_once_it_is_back() {
        for attaching in [false, true] {
            let mut app = test_app();
            let card = working_chat_quietly_lost(&mut app, Instant::now());
            write(&mut app, card, "Go on");
            if attaching {
                make_attempt(&mut app, card);
            }
            submit(&mut app, card);
            // It is on its way, so another press has nothing to add.
            submit(&mut app, card);
            let runtime = chat_runtime(&app, card);
            assert!(runtime.idle_resume.is_some(), "attaching: {attaching}");
            assert_eq!(runtime.composer.text().trim(), "Go on");
            assert_eq!(runtime.composer_note(), None, "attaching: {attaching}");

            reconnect(&mut app, card);
            let runtime = chat_runtime(&app, card);
            assert!(runtime.idle_resume.is_none());
            assert_eq!(
                runtime
                    .commands
                    .in_flight()
                    .and_then(|sent| sent.sent.as_deref()),
                Some("Go on"),
                "attaching: {attaching}"
            );
        }
    }

    /// The attempts that fail while a daemon is replaced are nothing the
    /// reader hears of, so what they sent waits on for the one that brings the
    /// chat back.
    #[test]
    fn a_message_waits_through_the_attempts_that_fail() {
        for known in [false, true] {
            let mut app = test_app();
            let away = || Health::Away {
                since: std::time::SystemTime::now(),
            };
            if known {
                drop(app.update(Message::DaemonHealth(away())));
            }
            let card = working_chat_quietly_lost(&mut app, Instant::now());
            write(&mut app, card, "Go on");
            submit(&mut app, card);
            // Nobody would answer while the daemon is known to be gone.
            assert_eq!(attempt(&app, card).is_none(), known);
            if known {
                make_attempt(&mut app, card);
            }
            for recovery in [chat::Recovery::Unreached, chat::Recovery::Retry] {
                refuse(&mut app, card, recovery);
                let runtime = chat_runtime(&app, card);
                assert_eq!(runtime.rejoin, Rejoin::Quiet);
                assert!(runtime.send_under_way(), "known: {known}");
                assert_eq!(runtime.composer.text().trim(), "Go on");
                assert_eq!(runtime.composer_note(), None);
                assert!(
                    visible_text(&app, card)
                        .iter()
                        .any(|text| text == "Connecting to this chat…"),
                    "the pane says what the message waits for"
                );
                // It is what goes, so nothing changes it meanwhile.
                assert!(app.chat_composer_read_only(card));
                make_attempt(&mut app, card);
            }

            reconnect(&mut app, card);
            let runtime = chat_runtime(&app, card);
            assert!(runtime.idle_resume.is_none());
            assert_eq!(
                runtime
                    .commands
                    .in_flight()
                    .and_then(|sent| sent.sent.as_deref()),
                Some("Go on"),
                "known: {known}"
            );
        }
    }

    /// A permission mode or provider command chosen while a chat quietly
    /// reconnects keeps the window from changing program until it goes.
    #[test]
    fn a_permission_mode_or_command_waiting_on_quiet_reconnect_holds_the_window() {
        for pending in [
            IdleResumeAction::PermissionMode {
                mode: "plan".into(),
                remember: false,
            },
            IdleResumeAction::Command(Command::Compact),
        ] {
            let mut app = test_app();
            drop(app.update(Message::DaemonHealth(Health::Away {
                since: std::time::SystemTime::now(),
            })));
            let card = working_chat_quietly_lost(&mut app, Instant::now());
            let target = chat_runtime(&app, card).target;
            drop(app.run_once_returned(target, pending, Instant::now()));
            assert!(attempt(&app, card).is_none());

            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.rejoin, Rejoin::Quiet);
            assert!(runtime.send_under_way());
            assert!(!runtime.send_waits_for_provider());
            assert_eq!(
                runtime.unfinished_blocker(),
                Some("Wait for the pending chat command to finish first.")
            );
            assert!(app.window_update_blocker().is_some());

            // Changing the composer revision does not cancel a waiting
            // permission mode or provider command (unlike a waiting message).
            assert!(app.chat_composer_read_only(card));
            chat_runtime_mut(&mut app, card).revision += 1;
            assert!(chat_runtime(&app, card).send_under_way());

            make_attempt(&mut app, card);
            reconnect(&mut app, card);
            let runtime = chat_runtime(&app, card);
            assert!(runtime.idle_resume.is_none());
            assert!(!runtime.send_under_way());
        }
    }

    /// A message that waited for a chat that didn't come back in that time is
    /// still in its box, and the pane says that it wasn't sent. One attempt
    /// may still be out by then, and takes it along or says so itself.
    #[test]
    fn a_message_that_waited_in_vain_says_so() {
        for (attempting, failed_before) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let mut app = test_app();
            let lost = Instant::now();
            let card = working_chat_quietly_lost(&mut app, lost);
            if failed_before {
                // The card that said so isn't there while the window follows.
                chat_runtime_mut(&mut app, card).connect =
                    crate::app::chat_ui::saved_view::Connect::Failed;
            }
            write(&mut app, card, "Go on");
            submit(&mut app, card);
            refuse(&mut app, card, chat::Recovery::Unreached);
            if attempting {
                make_attempt(&mut app, card);
            }
            // Before the next attempt is due.
            app.chat_ui
                .reattach
                .chats
                .get_mut(&card)
                .unwrap()
                .quiet_until = Some(lost);
            drop(app.show_reattaching(lost));
            assert_eq!(chat_runtime(&app, card).idle_resume.is_some(), attempting);
            if attempting {
                refuse(&mut app, card, chat::Recovery::Unreached);
            }
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.rejoin, Rejoin::Following);
            assert!(runtime.idle_resume.is_none());
            assert_eq!(runtime.composer.text().trim(), "Go on");
            let said = visible_text(&app, card);
            assert!(
                said.iter().any(|text| text.contains("wasn't sent")),
                "attempting: {attempting}, failed before: {failed_before}: {said:?}"
            );
        }
    }

    /// A daemon that isn't back after the time a replacement may take, or
    /// that the window's banner says is away, is no longer waited for in
    /// silence.
    #[test]
    fn a_connection_that_stays_lost_is_told() {
        use crate::agent::ActivityState;
        let mut app = test_app();
        let lost = Instant::now();
        let card = working_chat_quietly_lost(&mut app, lost);
        make_attempt(&mut app, card);
        refuse(&mut app, card, chat::Recovery::Unreached);
        assert_eq!(chat_runtime(&app, card).rejoin, Rejoin::Quiet);
        assert_eq!(activity(&app, card), Some(ActivityState::Working));
        drop(app.pump_reattach(lost + UNMENTIONED));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.rejoin, Rejoin::Following);
        assert_eq!(runtime.conversation_status_base(true).1, "Reconnecting");
        assert_eq!(activity(&app, card), None);

        let mut app = test_app();
        let card = working_chat_quietly_lost(&mut app, Instant::now());
        drop(app.update(Message::DaemonHealth(away())));
        assert_eq!(chat_runtime(&app, card).rejoin, Rejoin::OutOfReach);
        assert_eq!(activity(&app, card), None);

        // Nothing says that another device's daemon is being replaced.
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        let device = crate::app::device_keys::away();
        crate::app::device_keys::place_card_on(&mut app, card, device);
        lose_quietly(&mut app, card, Instant::now());
        assert!(!chat_runtime(&app, card).reconnects_quietly());
    }

    /// The window looks again as the silence about a chat ends, also while an
    /// attempt of its is out that nothing answers.
    #[test]
    fn the_end_of_the_silence_is_looked_for() {
        let mut app = test_app();
        let lost = Instant::now();
        let card = working_chat_quietly_lost(&mut app, lost);
        make_attempt(&mut app, card);
        assert_eq!(app.chat_ui.reattach.wake, Some(lost + UNMENTIONED));
    }

    /// Between attempts and during one, nobody can say what the agent does, so
    /// it keeps one name and place rather than flicker to "starting".
    #[test]
    fn a_chat_being_reconnected_is_not_called_starting() {
        use crate::agent::standing::Standing;
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        lose(&mut app, card, Instant::now());
        app.observe_agent_activity_for_card(card, None);
        let standing = |app: &Cagents| {
            let state = app.card_state(card).expect("the chat's card");
            app.card_agent(state).map(|(_, standing)| standing)
        };
        assert_eq!(standing(&app), Some(Standing::NotConnected));
        make_attempt(&mut app, card);
        assert!(app.chat_start_pending(card));
        assert_eq!(standing(&app), Some(Standing::NotConnected));
    }

    #[test]
    fn a_due_reattach_keeps_its_attempt_until_the_workspace_is_writable() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        app.set_workspace_reopening(Some(
            crate::app::shared_views::WorkspaceReopening::Unverified,
        ));
        let lost = Instant::now() - DELAYS[0];
        lose(&mut app, card, lost);
        let due = app.chat_ui.reattach.due(card).unwrap();
        drop(app.pump_reattach(due));
        assert_eq!(app.chat_ui.reattach.due(card), Some(due));
        assert_eq!(app.chat_ui.reattach.attempts(card), Some(0));
        assert!(!app.chat_ui.reattach.gave_up(card));
        assert!(attempt(&app, card).is_none());
        assert!(notices(&app).is_empty());

        app.set_workspace_reopening(None);
        drop(app.resume_workspace_reattach());
        let started = attempt(&app, card).expect("the held attempt resumes");
        drop(app.resume_workspace_reattach());
        assert_eq!(attempt(&app, card), Some(started));
        assert_eq!(app.chat_ui.reattach.attempts(card), Some(1));
    }

    #[test]
    fn a_held_reattach_does_not_follow_a_different_registry() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        app.set_workspace_reopening(Some(
            crate::app::shared_views::WorkspaceReopening::Unverified,
        ));
        lose(&mut app, card, Instant::now() - DELAYS[0]);
        assert!(app.chat_ui.reattach.waits(card));

        app.workspace_model.identity = uuid::Uuid::new_v4();
        app.set_workspace_reopening(None);
        drop(app.resume_workspace_reattach());
        assert!(chat_runtime(&app, card).disconnected);
        assert!(!chat_runtime(&app, card).rejoin.follows());
        assert!(attempt(&app, card).is_none());
    }

    #[test]
    fn a_chat_that_lost_its_connection_behind_its_terminal_reconnects_once_shown() {
        let mut app = test_app();
        for lost in [true, false] {
            let card = live_chat(&mut app, Some("thread"));
            let target = chat_runtime(&app, card).target;
            let Some(CardRuntime::Chat(runtime)) = app.cards.remove(&card) else {
                panic!("chat runtime");
            };
            app.chat_ui.parked.insert(card, runtime);
            if lost {
                let wake = Wake::Disconnected("fixture".into());
                drop(app.handle_chat_ui(Action::Wake(target, wake)));
            }
            assert!(!app.chat_ui.reattach.tracks(card));

            drop(app.handle_chat_ui(Action::Switch(card)));
            assert_eq!(chat_runtime(&app, card).disconnected, lost);
            assert_eq!(app.chat_ui.reattach.waits(card), lost);
            assert_eq!(chat_runtime(&app, card).rejoin.follows(), lost);
        }
    }

    /// Refuses the attempt that is out, and checks the next waits `delay`.
    fn refuse_then_wait(app: &mut Cagents, card: CardId, delay: Duration) {
        let before = Instant::now();
        refuse(app, card, chat::Recovery::Retry);
        let after = Instant::now();
        let due = app.chat_ui.reattach.due(card).expect("another attempt");
        assert!(
            before + delay <= due && due <= after + delay,
            "the next attempt waits {delay:?}"
        );
    }

    fn notices(app: &Cagents) -> Vec<(NoticeSeverity, String)> {
        app.notices
            .entries
            .iter()
            .filter(|entry| entry.notice.key == Some(NoticeKey::ChatReattach))
            .map(|entry| (entry.notice.severity, entry.notice.message.clone()))
            .collect()
    }

    /// The acceptance case: a daemon that goes away and comes back puts
    /// every disconnected conversation back without a click, and says so
    /// once.
    #[test]
    fn disconnected_chats_reconnect_by_themselves_once_the_daemon_is_back() {
        let mut app = test_app();
        let first = live_chat(&mut app, Some("thread"));
        let second = live_chat(&mut app, Some("thread"));
        let lost = Instant::now() - DELAYS[0];
        drop(app.update(Message::DaemonHealth(away())));
        lose(&mut app, first, lost);
        lose(&mut app, second, lost);
        for card in [first, second] {
            let runtime = chat_runtime(&app, card);
            assert!(runtime.disconnected && runtime.rejoin.follows());
            assert_eq!(app.chat_ui.reattach.due(card), Some(lost + DELAYS[0]));
            assert!(attempt(&app, card).is_none(), "nothing starts unasked");
        }

        drop(app.update(Message::DaemonHealth(Health::Responsive)));
        for card in [first, second] {
            assert_eq!(
                app.chat_ui.attempt(card).map(|attempt| attempt.intent),
                Some(chat::Intent::Restore),
                "an automatic attempt only puts the pane back"
            );
        }
        reconnect(&mut app, first);
        assert!(notices(&app).is_empty(), "the other is still under way");
        reconnect(&mut app, second);
        for card in [first, second] {
            let runtime = chat_runtime(&app, card);
            assert!(!runtime.disconnected && !runtime.rejoin.follows());
            assert!(runtime.error.is_none());
        }
        assert_eq!(
            notices(&app),
            [(NoticeSeverity::Success, "Reconnected 2 chats.".to_owned())]
        );
    }

    const THREAD: &str = "019c7714-3b77-74d1-9866-e1f484aae2ab";

    /// A window's first attempt to attach to a chat, which `message` refuses.
    fn first_attach_refused(app: &mut Cagents, message: &str) -> CardId {
        let card = live_chat_for_provider(app, Provider::Claude, Some(THREAD));
        let session = chat_runtime(app, card).session.clone();
        app.chat_forget(card);
        app.cards.insert(card, CardRuntime::Loading);
        drop(app.open_chat(card, session, chat::Intent::Restore));
        let target = attempt(app, card).expect("the first attempt");
        answer_start(app, target, Err(chat::StartFailure::retry(message)));
        card
    }

    /// The daemon names an agent's new chat to every window while it is still
    /// bringing it up. A window that asks then is let in a little later,
    /// without the reader, and starts nothing beside it.
    #[test]
    fn a_first_attach_refused_while_the_chat_comes_up_asks_again() {
        let mut app = test_app();
        let card = first_attach_refused(&mut app, chat::OWNERSHIP_CHANGING);
        let runtime = chat_runtime(&app, card);
        assert!(runtime.disconnected && runtime.rejoin.follows());
        let guidance = runtime.stopped(false, false).guidance;
        assert!(!guidance.contains("Lost the connection"), "{guidance}");
        assert!(guidance.contains("isn't connected yet"), "{guidance}");

        make_attempt(&mut app, card);
        assert_eq!(
            app.chat_ui.attempt(card).map(|attempt| attempt.intent),
            Some(chat::Intent::RestoreExisting)
        );
        let target = attempt(&app, card).expect("an attempt is out");
        let handle = fixture_handle(&app, card, Some(THREAD));
        answer_start(&mut app, target, Ok(handle));
        let runtime = chat_runtime(&app, card);
        assert!(!runtime.disconnected && !runtime.rejoin.follows());
    }

    /// Its attempts end as those of any chat do, and none of them may start
    /// the chat's agent.
    #[test]
    fn a_chat_that_never_comes_up_keeps_its_button_and_is_not_started() {
        let mut app = test_app();
        let card = first_attach_refused(&mut app, chat::OWNERSHIP_CHANGING);
        for _ in DELAYS {
            make_attempt(&mut app, card);
            assert_eq!(
                app.chat_ui.attempt(card).map(|attempt| attempt.intent),
                Some(chat::Intent::RestoreExisting)
            );
            let target = attempt(&app, card).expect("an attempt is out");
            let refusal = format!("{} fixture: only attaches", chat::OWNERSHIP_CHANGING);
            answer_start(&mut app, target, Err(chat::StartFailure::retry(refusal)));
            assert!(attempt(&app, card).is_none(), "each attempt waits its turn");
        }
        assert!(app.chat_ui.reattach.gave_up(card));
        assert_eq!(
            chat_runtime(&app, card).stopped(false, false).primary,
            Some(("Reconnect", stopped::Press::Reconnect, true))
        );
    }

    /// A connection already closed as its answer arrives is a failed attempt,
    /// so the next one waits as after a refusal.
    #[test]
    fn a_connection_closed_as_it_arrives_waits_for_the_next_attempt() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        lose(&mut app, card, Instant::now());
        make_attempt(&mut app, card);
        let target = attempt(&app, card).expect("an attempt is out");
        let handle = fixture_handle(&app, card, Some("thread"));
        handle.disconnect_for_test();
        let before = Instant::now();
        answer_start(&mut app, target, Ok(handle));
        assert!(attempt(&app, card).is_none(), "nothing starts at once");
        assert_eq!(app.chat_ui.reattach.attempts(card), Some(1));
        let due = app.chat_ui.reattach.due(card).expect("another attempt");
        assert!(before + DELAYS[1] <= due && due <= Instant::now() + DELAYS[1]);
    }

    /// Any other refusal of a first attach stays the reader's to answer.
    #[test]
    fn a_first_attach_refused_for_another_reason_waits_for_the_reader() {
        let mut app = test_app();
        let card = first_attach_refused(&mut app, "fixture: nothing hosts this chat");
        assert!(chat_runtime(&app, card).disconnected);
        assert!(!app.chat_ui.reattach.tracks(card));
    }

    /// Each failure waits longer, and the attempts end: the pane then keeps
    /// its Reconnect button and the daemon's reason.
    #[test]
    fn a_chat_that_cannot_reconnect_backs_off_then_keeps_its_manual_control() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        let lost = Instant::now();
        lose(&mut app, card, lost);
        assert_eq!(app.chat_ui.reattach.due(card), Some(lost + DELAYS[0]));
        drop(app.pump_reattach(lost + DELAYS[0] - Duration::from_millis(1)));
        assert!(
            attempt(&app, card).is_none(),
            "an attempt waits its delay out"
        );
        for (made, delay) in DELAYS.iter().enumerate().skip(1) {
            make_attempt(&mut app, card);
            assert_eq!(app.chat_ui.reattach.attempts(card), Some(made));
            assert!(chat_runtime(&app, card).rejoin.follows());
            refuse_then_wait(&mut app, card, *delay);
            assert!(notices(&app).is_empty(), "nothing is said while it tries");
        }
        make_attempt(&mut app, card);
        refuse(&mut app, card, chat::Recovery::Retry);
        assert!(app.chat_ui.reattach.gave_up(card));
        assert_eq!(app.chat_ui.reattach.attempts(card), Some(DELAYS.len()));
        drop(app.pump_reattach(Instant::now() + Duration::from_secs(3600)));
        assert!(attempt(&app, card).is_none(), "the attempts are bounded");
        let runtime = chat_runtime(&app, card);
        assert!(runtime.disconnected && !runtime.rejoin.follows());
        assert_eq!(
            runtime.error.as_deref(),
            Some("fixture: the daemon refused")
        );
        assert_eq!(runtime.conversation_status_base(false).1, "Disconnected");
        assert_eq!(
            runtime.stopped(false, false).primary,
            Some(("Reconnect", stopped::Press::Reconnect, true))
        );
        assert_eq!(
            notices(&app),
            [(
                NoticeSeverity::Warning,
                format!("1 chat couldn't reconnect. {FAILED_NEXT}")
            )]
        );

        // The reader's own Reconnect withdraws the report once it works.
        let target = chat_runtime(&app, card).target;
        drop(app.update(Message::ChatUi(Action::Reconnect(target))));
        reconnect(&mut app, card);
        assert!(!chat_runtime(&app, card).disconnected);
        assert!(notices(&app).is_empty());
    }

    /// A window on another device rejoins only what that device's daemon
    /// still hosts: it never starts the daemon there, nor a provider. A
    /// window on this computer puts the pane back as its Reconnect would.
    #[test]
    fn a_device_window_only_rejoins_what_its_daemon_still_hosts() {
        use crate::instance::WindowRestorePolicy::{ExistingOnly, Ordinary};
        assert_eq!(
            automatic_intent(true, false, Ordinary),
            chat::Intent::RestoreExisting
        );
        assert_eq!(
            automatic_intent(true, true, Ordinary),
            chat::Intent::RestoreExisting
        );
        assert_eq!(
            automatic_intent(false, true, Ordinary),
            chat::Intent::RestoreExisting
        );
        assert_eq!(
            automatic_intent(false, false, ExistingOnly),
            chat::Intent::RestoreExisting
        );
        assert_eq!(
            automatic_intent(false, false, Ordinary),
            chat::Intent::Restore
        );
    }

    /// A conversation whose pane is on a device that isn't connected only
    /// ever attaches to what that device hosts, even in a window whose own
    /// attempts may start a daemon: it starts nothing anywhere. Its attempts
    /// reach no daemon, so it waits for the device instead of giving up.
    #[test]
    fn a_pane_on_an_unconnected_device_only_attaches_and_waits() {
        let mut app = test_app();
        let here = live_chat(&mut app, Some("thread"));
        let card = live_chat(&mut app, Some("thread"));
        crate::app::device_keys::place_card_on(&mut app, card, crate::app::device_keys::away());
        for lost in [here, card] {
            lose(&mut app, lost, Instant::now());
        }
        make_attempt(&mut app, here);
        assert_eq!(
            app.chat_ui.attempt(here).map(|attempt| attempt.intent),
            Some(chat::Intent::Restore),
            "the primary's pane may start this computer's daemon"
        );
        for _ in 0..DELAYS.len() + 2 {
            make_attempt(&mut app, card);
            let attempt = app.chat_ui.attempt(card).expect("an attempt is out");
            assert_eq!(attempt.intent, chat::Intent::RestoreExisting);
            assert!(app.chat_ui.reattach.chats[&card].attach_only);
            let (target, session, intent) =
                (attempt.target, attempt.session.clone(), attempt.intent);
            let admission = app.workspace_write_admission().expect("writable");
            let result = Cagents::connect_chat_actor(
                admission,
                app.card_endpoint(card),
                session,
                intent,
                None,
                false,
                None,
                None,
                None,
                None,
                |_| {},
            );
            let failure = result.err().expect("no daemon is reached");
            assert_eq!(failure.recovery, chat::Recovery::Unreached);
            answer_start(&mut app, target, Err(failure));
            assert!(app.chat_ui.reattach.tracks(card));
            assert!(
                !app.chat_ui.reattach.gave_up(card),
                "it waits for the device"
            );
        }
    }

    /// Makes `card`'s attempts attach only to what the daemon still hosts,
    /// as a device window's do: its agent is one the daemon manages.
    fn attach_only(app: &mut Cagents, card: CardId) {
        let source = chat_runtime(app, card).session.clone();
        app.workspace_model
            .agents
            .push(crate::app::channel_ui::close_tests::agent(&source));
    }

    /// The user's night: the computer the window reaches its chats through
    /// is gone for far longer than the attempts last. Failing to reach it
    /// gives nothing up, the panes wait quietly under the window's one
    /// banner, and they rejoin by themselves once it answers.
    #[test]
    fn an_outage_gives_nothing_up_and_ends_with_every_chat_back() {
        let mut app = test_app();
        let first = live_chat(&mut app, Some("thread"));
        let second = live_chat(&mut app, Some("thread"));
        for card in [first, second] {
            attach_only(&mut app, card);
        }
        drop(app.update(Message::DaemonHealth(away())));
        for card in [first, second] {
            lose(&mut app, card, Instant::now());
        }
        for round in 0..DELAYS.len() * 3 {
            for card in [first, second] {
                make_attempt(&mut app, card);
                assert!(
                    app.chat_ui.reattach.chats[&card].attach_only,
                    "it can start nothing"
                );
                let failed = Instant::now();
                refuse(&mut app, card, chat::Recovery::Unreached);
                if round >= DELAYS.len() {
                    let due = app.chat_ui.reattach.due(card).expect("it keeps waiting");
                    assert!(
                        failed + WHILE_AWAY <= due && due <= Instant::now() + WHILE_AWAY,
                        "once its delays are spent, it asks once a minute"
                    );
                }
            }
        }
        for card in [first, second] {
            assert!(
                !app.chat_ui.reattach.gave_up(card),
                "an outage is not a failure"
            );
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.rejoin, Rejoin::OutOfReach);
            let stopped = runtime.stopped(false, false);
            assert_eq!(stopped.primary, None, "no pane asks for a click");
            assert!(
                stopped.guidance.starts_with("This chat reconnects once"),
                "{}",
                stopped.guidance
            );
        }
        assert!(notices(&app).is_empty(), "nothing is reported as failed");

        // It answers again: every pane is asked for at once.
        drop(app.update(Message::DaemonHealth(Health::Responsive)));
        for card in [first, second] {
            assert!(chat_runtime(&app, card).rejoin != Rejoin::OutOfReach);
            assert!(attempt(&app, card).is_some(), "asked again");
        }
        for card in [first, second] {
            reconnect(&mut app, card);
            assert!(!chat_runtime(&app, card).disconnected);
        }
        assert_eq!(
            notices(&app),
            [(NoticeSeverity::Success, "Reconnected 2 chats.".to_owned())]
        );
    }

    /// A window that may start the daemon to reconnect does not keep doing
    /// so through an outage: a daemon that cannot start would be started
    /// again every minute. Its attempts end as before, and the daemon
    /// answering again asks for them anew.
    #[test]
    fn attempts_that_may_start_the_daemon_end_during_an_outage() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        drop(app.update(Message::DaemonHealth(away())));
        lose(&mut app, card, Instant::now());
        for _ in DELAYS {
            make_attempt(&mut app, card);
            assert!(!app.chat_ui.reattach.chats[&card].attach_only);
            refuse(&mut app, card, chat::Recovery::Unreached);
        }
        assert!(app.chat_ui.reattach.gave_up(card));
        drop(app.update(Message::DaemonHealth(Health::Responsive)));
        assert!(attempt(&app, card).is_some(), "asked anew");
    }

    /// The device answers, but no longer hosts the conversation: that is
    /// the conversation's own answer, not the outage's, even while the
    /// window's health still says the device is away. Its attempts end,
    /// and its pane says why and offers its button.
    #[test]
    fn a_conversation_the_device_no_longer_hosts_gets_its_button_back() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        attach_only(&mut app, card);
        drop(app.update(Message::DaemonHealth(away())));
        lose(&mut app, card, Instant::now());
        for _ in DELAYS {
            make_attempt(&mut app, card);
            refuse(&mut app, card, chat::Recovery::Retry);
            assert!(!app.chat_ui.reattach.chats[&card].away);
        }
        assert!(app.chat_ui.reattach.gave_up(card));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.rejoin, Rejoin::Left);
        assert!(runtime.stopped(false, false).primary.is_some());
    }

    /// The window giving up says nothing of the agent, which may be at work
    /// all the same: closing still asks, a question already open keeps
    /// saying so, and the tab's own close only takes the tab (#9818).
    #[test]
    fn a_chat_the_window_gave_up_on_may_still_be_working() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        let session = chat_runtime(&app, card).session.id;
        lose(&mut app, card, Instant::now());
        drop(app.update(Message::EndCard(card)));
        assert!(app.chat_close_asked(card));
        for _ in DELAYS {
            make_attempt(&mut app, card);
            refuse(&mut app, card, chat::Recovery::Retry);
        }
        assert!(app.chat_ui.reattach.gave_up(card));
        assert!(!app.daemon_out_of_reach());
        // What the open question reads as it is drawn.
        assert!(app.chat_close_dialog_visible());
        assert_eq!(app.chat_working_session(card), Some((session, false)));
        let text =
            super::super::tests::texts(app.chat_close_dialog(), iced::Size::new(900.0, 980.0))
                .join("\n");
        assert!(text.contains("It may still be working"), "{text}");
        drop(app.update(Message::CancelChatClose));

        drop(app.update(Message::EndCard(card)));
        assert!(app.chat_close_asked(card));
        drop(app.update(Message::CancelChatClose));
        app.observe_agent_activity_for_card(card, None);
        drop(app.update(Message::CloseCard(card)));
        assert!(app.dialogs.chat_close_confirm.is_none());
        assert!(app.is_put_away(card));
        assert!(
            app.card_state(card)
                .is_some_and(|state| state.existence.is_open())
        );
    }

    /// A refusal its pane explains is an answer, and closing the pane is one
    /// of the ways on from it, so that asks nothing.
    #[test]
    fn a_chat_that_was_refused_for_good_closes_unasked() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        lose(&mut app, card, Instant::now());
        make_attempt(&mut app, card);
        refuse(&mut app, card, chat::Recovery::Blocked);
        assert_eq!(app.chat_working_session(card), None);
    }

    /// Stopping the daemon on a chat's device, or speaking another protocol
    /// than its daemon, says nothing about whether its agent stopped: closing
    /// still asks, an open close question keeps saying it may still be working,
    /// and a chat on another device is not dropped when this computer's service
    /// is incompatible (#9818).
    #[test]
    fn a_chat_whose_device_service_stopped_or_is_incompatible_asks_and_keeps_going() {
        // Reattaching gives up because the daemon stopped while the close
        // question is already open: the dialog keeps its "may still be working"
        // wording, End chat still asks, and X only takes the tab.
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        let session = chat_runtime(&app, card).session.id;
        attach_only(&mut app, card);
        lose(&mut app, card, Instant::now());
        drop(app.update(Message::EndCard(card)));
        assert!(app.chat_close_asked(card));
        make_attempt(&mut app, card);
        refuse(&mut app, card, chat::Recovery::DaemonStopped);
        assert!(app.chat_ui.reattach.gave_up(card));
        assert_eq!(chat_runtime(&app, card).rejoin, Rejoin::DaemonStopped);
        assert!(app.chat_close_dialog_visible());
        assert_eq!(app.chat_working_session(card), Some((session, false)));
        let text =
            super::super::tests::texts(app.chat_close_dialog(), iced::Size::new(900.0, 980.0))
                .join("\n");
        assert!(text.contains("It may still be working"), "{text}");
        drop(app.update(Message::CancelChatClose));

        drop(app.update(Message::EndCard(card)));
        assert!(app.chat_close_asked(card));
        drop(app.update(Message::CancelChatClose));
        app.observe_agent_activity_for_card(card, None);
        drop(app.update(Message::CloseCard(card)));
        assert!(app.dialogs.chat_close_confirm.is_none());
        assert!(app.is_put_away(card));
        assert!(
            app.card_state(card)
                .is_some_and(|state| state.existence.is_open())
        );

        // Primary daemon becomes incompatible: primary chat stops reattaching
        // yet still asks on End chat and puts away on CloseCard, while a chat
        // on another device keeps its reattach entry untouched.
        let mut app = test_app();
        let here = live_chat(&mut app, Some("here"));
        let there = live_chat(&mut app, Some("there"));
        let here_session = chat_runtime(&app, here).session.id;
        let there_session = chat_runtime(&app, there).session.id;
        crate::app::device_keys::place_card_on(&mut app, there, crate::app::device_keys::away());
        let now = Instant::now();
        lose(&mut app, here, now);
        lose(&mut app, there, now);
        drop(app.update(Message::DaemonHealth(Health::Incompatible {
            since: std::time::SystemTime::now(),
            actual: 1,
        })));
        let due = app.chat_ui.reattach.due(here).unwrap();
        drop(app.pump_reattach(due));
        assert!(!app.chat_ui.reattach.tracks(here));
        assert!(
            app.chat_ui.reattach.tracks(there),
            "another device's chat is not evicted by this computer's protocol mismatch"
        );
        assert_eq!(app.chat_working_session(here), Some((here_session, false)));
        assert_eq!(
            app.chat_working_session(there),
            Some((there_session, false))
        );
        drop(app.update(Message::EndCard(here)));
        assert!(app.chat_close_asked(here));
        drop(app.update(Message::CancelChatClose));
        app.observe_agent_activity_for_card(here, None);
        drop(app.update(Message::CloseCard(here)));
        assert!(app.is_put_away(here));
    }

    /// A refusal that rules out another attempt (`Step::GaveUp { again: false }`)
    /// is an answer rather than an outage, so closing does not ask (#9818).
    #[test]
    fn a_chat_given_up_with_no_retry_closes_unasked() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        lose(&mut app, card, Instant::now());
        make_attempt(&mut app, card);
        refuse(&mut app, card, chat::Recovery::NotAdmitted);
        assert!(app.chat_ui.reattach.gave_up(card));
        assert!(!app.chat_out_of_reach(card));
        assert_eq!(app.chat_working_session(card), None);
    }

    /// A daemon that only answered late, then in time again, is not asked
    /// any sooner for what waited on it: one that keeps stalling and
    /// catching up would otherwise be asked at every stall.
    #[test]
    fn a_slow_daemon_answering_in_time_keeps_what_waited_on_it_to_its_minute() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        attach_only(&mut app, card);
        let unresponsive = || {
            Message::DaemonHealth(Health::Unresponsive {
                since: std::time::SystemTime::now(),
                timeout: Duration::from_secs(5),
                disk: false,
            })
        };
        drop(app.update(unresponsive()));
        lose(&mut app, card, Instant::now());
        for _ in 0..=DELAYS.len() {
            make_attempt(&mut app, card);
            refuse(&mut app, card, chat::Recovery::Unresponsive);
        }
        let later = app
            .chat_ui
            .reattach
            .due(card)
            .expect("it waits on the daemon");
        assert!(later > Instant::now() + WHILE_AWAY / 2);
        assert_eq!(chat_runtime(&app, card).rejoin, Rejoin::OutOfReach);
        // A daemon that keeps stalling and catching up is asked no more
        // often for it.
        for _ in 0..3 {
            drop(app.update(Message::DaemonHealth(Health::Responsive)));
            assert_eq!(app.chat_ui.reattach.due(card), Some(later));
            drop(app.update(unresponsive()));
        }
        drop(app.update(Message::DaemonHealth(Health::Responsive)));
        assert_eq!(app.chat_ui.reattach.due(card), Some(later));
        // The pane no longer waits on the daemon, which answers: it says the
        // chat is reconnecting and offers not to wait.
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.rejoin, Rejoin::Lingering);
        assert_eq!(
            runtime.stopped(false, false).primary,
            Some(("Reconnect now", stopped::Press::Reconnect, true))
        );
        assert!(runtime.says_reconnecting());
        // Once an attempt the reader asked for failed, its card stands there
        // and says only that, so the next attempt has to say it is under way.
        let runtime = chat_runtime_mut(&mut app, card);
        runtime.connect = crate::app::chat_ui::saved_view::Connect::Failed;
        assert!(!runtime.says_reconnecting());
    }

    /// The device came back without its daemon, as after a restart or an
    /// update overnight. Attaching again would only find it missing, so the
    /// window stops at once and the pane offers to start it, rather than
    /// waiting for a device that is already back.
    #[test]
    fn a_device_back_without_its_daemon_offers_to_start_it() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        attach_only(&mut app, card);
        lose(&mut app, card, Instant::now());
        make_attempt(&mut app, card);
        refuse(&mut app, card, chat::Recovery::DaemonStopped);
        assert!(app.chat_ui.reattach.gave_up(card));
        assert_eq!(app.chat_ui.reattach.due(card), None);
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.rejoin, Rejoin::DaemonStopped);
        let card_state = runtime.stopped(false, false);
        assert!(card_state.guidance.contains("cagents isn't running there"));
        assert_eq!(
            card_state.primary,
            Some(("Reconnect", stopped::Press::Reconnect, true))
        );
        // Should something else start it, the daemon answering again asks.
        drop(app.update(Message::DaemonHealth(Health::Unreachable {
            since: std::time::SystemTime::now(),
        })));
        drop(app.update(Message::DaemonHealth(Health::Responsive)));
        assert!(attempt(&app, card).is_some());
        assert!(chat_runtime(&app, card).rejoin != Rejoin::DaemonStopped);
    }

    /// Once the window gave up rejoining a device's chat because the device
    /// is back without its daemon, the reader's Reconnect is a start of
    /// their own: it may start the daemon, unlike the window's attach-only
    /// attempts, and once it connects the window no longer follows the chat.
    #[test]
    fn reconnect_after_a_rejoin_gave_up_takes_the_path_that_may_start_the_daemon() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        attach_only(&mut app, card);
        lose(&mut app, card, Instant::now());
        make_attempt(&mut app, card);
        assert_eq!(
            app.chat_ui.attempt(card).map(|attempt| attempt.intent),
            Some(chat::Intent::RestoreExisting)
        );
        refuse(&mut app, card, chat::Recovery::DaemonStopped);
        assert!(app.chat_ui.reattach.gave_up(card));

        let target = chat_runtime(&app, card).target;
        drop(app.update(Message::ChatUi(Action::Reconnect(target))));
        let started = app.chat_ui.attempt(card).expect("the reader's start");
        assert_eq!(started.intent, chat::Intent::Restore);
        assert!(
            !app.chat_ui.reattach.attaching(started.target),
            "it is the reader's, not the window's"
        );
        reconnect(&mut app, card);
        let runtime = chat_runtime(&app, card);
        assert!(!runtime.disconnected && runtime.rejoin != Rejoin::DaemonStopped);
        assert!(!app.chat_ui.reattach.tracks(card));
        assert!(!app.chat_ui.reattach.follows_any());
    }

    /// The window watches for this computer waking while a chat is on its
    /// way back or gave up in a way another attempt could answer, and not
    /// once the chat is back, or refused for a reason of its own.
    #[test]
    fn a_chat_keeps_the_wake_watched_for_only_while_a_wake_could_bring_it_back() {
        let watched = |app: &Cagents| {
            !cosmic::iced::advanced::subscription::into_recipes(app.computer_wake_subscription())
                .is_empty()
        };
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        assert!(!watched(&app));
        lose(&mut app, card, Instant::now());
        assert!(watched(&app), "it waits for its attempt");
        make_attempt(&mut app, card);
        reconnect(&mut app, card);
        assert!(!watched(&app), "it is back");

        lose(&mut app, card, Instant::now() + SETTLED_AFTER);
        make_attempt(&mut app, card);
        refuse(&mut app, card, chat::Recovery::Blocked);
        assert!(!chat_runtime(&app, card).rejoin.follows());
        assert!(!watched(&app), "only the reader can answer its refusal");
    }

    /// The window never saw the daemon go: its attempts failed on a link
    /// the computer's sleep had cut, and ran out before the network came
    /// back. Waking asks again at once, with the attempts restored.
    #[test]
    fn waking_asks_again_for_what_gave_up_while_the_computer_slept() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        lose(&mut app, card, Instant::now());
        for _ in DELAYS {
            make_attempt(&mut app, card);
            refuse(&mut app, card, chat::Recovery::Retry);
        }
        assert!(app.chat_ui.reattach.gave_up(card));
        assert!(
            app.chat_ui.reattach.follows_any(),
            "the wake is watched for"
        );
        assert_eq!(
            chat_runtime(&app, card).stopped(false, false).primary,
            Some(("Reconnect", stopped::Press::Reconnect, true))
        );

        let woke = Instant::now();
        drop(app.update(Message::ComputerWoke(Duration::from_secs(8 * 3600))));
        let due = app.chat_ui.reattach.due(card).expect("asked again");
        assert!(woke + DELAYS[0] <= due && due <= Instant::now() + DELAYS[0]);
        assert_eq!(app.chat_ui.reattach.attempts(card), Some(0));
        assert!(chat_runtime(&app, card).rejoin.follows());
        make_attempt(&mut app, card);
        reconnect(&mut app, card);
        assert!(!chat_runtime(&app, card).disconnected);
    }

    /// A conversation that refused for its own reason keeps its button and
    /// reason through an outage: only the outage's failures are waited out.
    #[test]
    fn a_refusal_of_its_own_still_ends_the_attempts_during_an_outage() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        drop(app.update(Message::DaemonHealth(away())));
        lose(&mut app, card, Instant::now());
        make_attempt(&mut app, card);
        refuse(&mut app, card, chat::Recovery::Blocked);
        assert!(
            !app.chat_ui
                .reattach
                .chats
                .get(&card)
                .is_some_and(|lost| lost.away)
        );
        assert!(!chat_runtime(&app, card).rejoin.follows());
        assert!(chat_runtime(&app, card).rejoin != Rejoin::OutOfReach);
    }

    /// A refusal that trying again cannot answer ends the attempts at once,
    /// also for the daemon that comes back: it already said no.
    #[test]
    fn a_refusal_that_retrying_cannot_answer_is_not_retried() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        lose(&mut app, card, Instant::now());
        make_attempt(&mut app, card);
        refuse(&mut app, card, chat::Recovery::Blocked);
        assert!(!chat_runtime(&app, card).rejoin.follows());
        drop(app.update(Message::DaemonHealth(away())));
        drop(app.update(Message::DaemonHealth(Health::Responsive)));
        drop(app.pump_reattach(Instant::now() + Duration::from_secs(3600)));
        assert!(attempt(&app, card).is_none());
        assert!(!chat_runtime(&app, card).rejoin.follows());
    }

    /// A daemon that comes back is asked again for what gave up while it
    /// was away, and at once rather than after a long delay.
    #[test]
    fn a_daemon_that_comes_back_gets_a_new_set_of_attempts() {
        let mut app = test_app();
        let exhausted = live_chat(&mut app, Some("thread"));
        let waiting = live_chat(&mut app, Some("thread"));
        lose(&mut app, exhausted, Instant::now());
        for _ in DELAYS {
            make_attempt(&mut app, exhausted);
            refuse(&mut app, exhausted, chat::Recovery::Retry);
        }
        assert!(app.chat_ui.reattach.gave_up(exhausted));
        lose(&mut app, waiting, Instant::now());
        for _ in 1..DELAYS.len() {
            make_attempt(&mut app, waiting);
            refuse(&mut app, waiting, chat::Recovery::Unreached);
        }
        let long = app.chat_ui.reattach.due(waiting).expect("a last attempt");

        let back = Instant::now();
        assert!(long > back + DELAYS[0]);
        drop(app.daemon_reachable_again(back));
        for card in [waiting, exhausted] {
            assert!(attempt(&app, card).is_some(), "asked at once");
            assert_eq!(app.chat_ui.reattach.attempts(card), Some(1));
            assert!(chat_runtime(&app, card).rejoin.follows());
        }
        reconnect(&mut app, waiting);
        reconnect(&mut app, exhausted);
        assert!(!chat_runtime(&app, exhausted).disconnected);
        assert_eq!(
            notices(&app),
            [(NoticeSeverity::Success, "Reconnected 2 chats.".to_owned())]
        );
    }

    /// A device other than the primary that could not be reached and
    /// answers again gives its own conversations a new set of attempts,
    /// due at once. The primary's, and another device's still away, keep
    /// their time, as do its own when it only answered late.
    #[test]
    fn a_device_that_answers_again_asks_only_for_its_own_chats() {
        let mut app = test_app();
        let here = live_chat(&mut app, Some("thread"));
        let there = live_chat(&mut app, Some("thread"));
        let beyond = live_chat(&mut app, Some("thread"));
        let device = crate::app::device_keys::away();
        let other = crate::device::DeviceKey::Device(
            "1c9e2f0e-8f5c-4b51-9a4e-3f3f7d2c9a11".parse().unwrap(),
        );
        crate::app::device_keys::place_card_on(&mut app, there, device);
        crate::app::device_keys::place_card_on(&mut app, beyond, other);
        for card in [here, there, beyond] {
            lose(&mut app, card, Instant::now());
            for _ in 1..DELAYS.len() {
                make_attempt(&mut app, card);
                refuse(&mut app, card, chat::Recovery::Unreached);
            }
        }
        let schedule = |app: &Cagents, card| {
            (
                app.chat_ui.reattach.due(card).expect("a last attempt"),
                app.chat_ui.reattach.attempts(card),
            )
        };
        let health = |states: &[(crate::device::DeviceKey, Health)]| {
            Message::DeviceHealth(std::sync::Arc::new(states.iter().cloned().collect()))
        };
        let slow = Health::Unresponsive {
            since: std::time::SystemTime::now(),
            timeout: Duration::from_secs(5),
            disk: false,
        };
        // Answering late and catching up gives nothing a new set.
        drop(app.update(health(&[(device, slow.clone()), (other, away())])));
        let before = [here, there, beyond].map(|card| schedule(&app, card));
        drop(app.update(health(&[(device, Health::Responsive), (other, away())])));
        assert_eq!(
            [here, there, beyond].map(|card| schedule(&app, card)),
            before
        );
        // Back after it could not be reached, only its own are asked again.
        drop(app.update(health(&[(device, away()), (other, away())])));
        let back = Instant::now();
        drop(app.update(health(&[(device, Health::Responsive), (other, away())])));
        let (due, attempts) = schedule(&app, there);
        assert!(due <= Instant::now() + DELAYS[0] && due >= back);
        assert_eq!(attempts, Some(0));
        assert_eq!(schedule(&app, here), before[0]);
        assert_eq!(schedule(&app, beyond), before[2]);
    }

    /// A window can hold far more conversations than a daemon should be
    /// asked to attach at once, and the ones on screen go first.
    #[test]
    fn attempts_are_bounded_in_number_and_start_with_the_visible_chats() {
        let mut app = test_app();
        let cards = (0..CONCURRENT + 4)
            .map(|_| live_chat(&mut app, Some("thread")))
            .collect::<Vec<_>>();
        // A window too narrow for all of them, looking at the last ones.
        let narrow = app.workspace.resize_viewport(900.0);
        drop(app.apply_viewport(narrow, false, DurableChange::None));
        let end = app.workspace.native_scroll(f32::MAX, 900.0);
        drop(app.apply_viewport(end, false, DurableChange::None));
        let visible = cards
            .iter()
            .copied()
            .filter(|card| app.workspace.visibility(*card) == Some(VisibilityClass::Visible))
            .collect::<Vec<_>>();
        assert!(
            !visible.is_empty() && visible.len() <= CONCURRENT,
            "the window shows some of its chats: {} of {}",
            visible.len(),
            cards.len()
        );
        let lost = Instant::now() - DELAYS[0];
        for card in &cards {
            lose(&mut app, *card, lost);
        }
        drop(app.pump_reattach(lost + DELAYS[0]));
        let out = |app: &Cagents| {
            cards
                .iter()
                .copied()
                .filter(|card| attempt(app, *card).is_some())
                .collect::<Vec<_>>()
        };
        assert_eq!(out(&app).len(), CONCURRENT);
        for card in &visible {
            assert!(attempt(&app, *card).is_some(), "a visible chat goes first");
        }
        // Each answer makes room for one more, until all are back.
        let first = out(&app)[0];
        reconnect(&mut app, first);
        assert_eq!(out(&app).len(), CONCURRENT);
        while let Some(card) = out(&app).first().copied() {
            reconnect(&mut app, card);
        }
        assert!(
            cards
                .iter()
                .all(|card| !chat_runtime(&app, *card).disconnected)
        );
        assert_eq!(
            notices(&app),
            [(
                NoticeSeverity::Success,
                format!("Reconnected {} chats.", cards.len())
            )]
        );
    }

    /// A connection that drops again straight away continues the delays
    /// rather than starting them over, so one that cannot stay up stops.
    #[test]
    fn a_connection_that_does_not_hold_keeps_counting_its_attempts() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        lose(&mut app, card, Instant::now());
        for made in 1..=DELAYS.len() {
            make_attempt(&mut app, card);
            reconnect(&mut app, card);
            assert!(!chat_runtime(&app, card).disconnected);
            assert_eq!(app.chat_ui.reattach.attempts(card), Some(made));
            lose(&mut app, card, Instant::now());
        }
        assert!(app.chat_ui.reattach.gave_up(card));
        assert!(!chat_runtime(&app, card).rejoin.follows());

        // One that held is treated as new when it is next lost.
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        lose(&mut app, card, Instant::now());
        make_attempt(&mut app, card);
        reconnect(&mut app, card);
        let later = Instant::now() + SETTLED_AFTER;
        lose(&mut app, card, later);
        assert_eq!(app.chat_ui.reattach.attempts(card), Some(0));
        assert_eq!(app.chat_ui.reattach.due(card), Some(later + DELAYS[0]));
    }

    /// What only the reader may decide is left to the pane's own controls.
    #[test]
    fn a_chat_whose_way_back_is_the_readers_choice_is_left_alone() {
        let mut app = test_app();
        // Its provider had stopped: attaching would start it again.
        let stopped = live_chat(&mut app, Some("thread"));
        let handle = Arc::clone(chat_runtime(&app, stopped).handle().unwrap());
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.exited = true;
        snapshot.generation += 1;
        handle.publish_snapshot_for_test(snapshot);
        let target = chat_runtime(&app, stopped).target;
        app.chat_runtime_mut(target).unwrap().refresh();
        assert!(chat_runtime(&app, stopped).snapshot.exited);
        // The daemon refused it for a reason a retry does not answer.
        let blocked = live_chat(&mut app, Some("thread"));
        let target = chat_runtime(&app, blocked).target;
        app.chat_runtime_mut(target).unwrap().start_blocked =
            Some(blocked_recovery::Reopen::AfterRestart);
        for card in [stopped, blocked] {
            lose(&mut app, card, Instant::now());
            assert!(!chat_runtime(&app, card).rejoin.follows());
        }
        drop(app.update(Message::DaemonHealth(away())));
        drop(app.update(Message::DaemonHealth(Health::Responsive)));
        drop(app.pump_reattach(Instant::now() + Duration::from_secs(3600)));
        for card in [stopped, blocked] {
            assert!(attempt(&app, card).is_none());
        }
    }

    /// A conversation that never recorded an identity cannot be resumed by a
    /// new daemon. The reader's own Reconnect then opens a draft in its
    /// place; an attempt nobody asked for must not take the pane away.
    #[test]
    fn an_automatic_attempt_never_turns_a_chat_into_a_draft() {
        let mut app = test_app();
        let card = live_chat(&mut app, None);
        lose(&mut app, card, Instant::now());
        make_attempt(&mut app, card);
        refuse(&mut app, card, chat::Recovery::Fresh);
        let runtime = chat_runtime(&app, card);
        assert!(!runtime.is_draft(), "the pane keeps its conversation");
        assert!(runtime.disconnected && !runtime.rejoin.follows());
        assert!(app.chat_ui.reattach.gave_up(card));
    }

    /// While something of the reader's is in the way the attempt waits,
    /// without spending one.
    #[test]
    fn an_attempt_waits_for_the_reader_to_finish_attaching_files() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        lose(&mut app, card, Instant::now());
        let target = chat_runtime(&app, card).target;
        let ticket = app
            .chat_runtime_mut(target)
            .unwrap()
            .begin_attachment_insert();
        let due = app.chat_ui.reattach.due(card).unwrap();
        drop(app.pump_reattach(due));
        assert!(attempt(&app, card).is_none());
        assert_eq!(app.chat_ui.reattach.attempts(card), Some(0));
        assert_eq!(app.chat_ui.reattach.due(card), Some(due + RECHECK));
        assert!(chat_runtime(&app, card).rejoin.follows());
        app.chat_runtime_mut(target)
            .unwrap()
            .cancel_attachment_insert(ticket.id(), None);
        make_attempt(&mut app, card);
    }

    /// A window the daemon no longer speaks the protocol of cannot attach
    /// however often it asks, so it does not ask, and its panes do not say
    /// it does: they keep their button, under the banner that says what the
    /// daemon needs.
    #[test]
    fn a_window_incompatible_with_the_daemon_leaves_its_chats_to_the_banner() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        drop(app.update(Message::DaemonHealth(Health::Incompatible {
            since: std::time::SystemTime::now(),
            actual: 1,
        })));
        lose(&mut app, card, Instant::now());
        let due = app.chat_ui.reattach.due(card).unwrap();
        drop(app.pump_reattach(due));
        assert!(attempt(&app, card).is_none());
        assert!(!chat_runtime(&app, card).rejoin.follows());
        assert!(notices(&app).is_empty());
        // The daemon that answers after it is asked.
        drop(app.update(Message::DaemonHealth(Health::Responsive)));
        assert!(chat_runtime(&app, card).rejoin.follows());
        assert!(attempt(&app, card).is_some());
    }

    /// The pane says its conversation is coming back, and still lets the
    /// reader ask at once.
    #[test]
    fn a_reconnecting_pane_says_so_and_keeps_its_button() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        lose(&mut app, card, Instant::now());
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.conversation_status_base(false).1, "Reconnecting");
        let stopped = runtime.stopped(false, false);
        assert!(
            stopped.guidance.contains("Reconnecting"),
            "{}",
            stopped.guidance
        );
        assert_eq!(
            stopped.primary,
            Some(("Reconnect now", stopped::Press::Reconnect, true))
        );
        make_attempt(&mut app, card);
        assert_eq!(
            chat_runtime(&app, card).conversation_status_base(true).1,
            "Reconnecting"
        );

        // The reader not waiting is counted like any other way back.
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        lose(&mut app, card, Instant::now());
        let target = chat_runtime(&app, card).target;
        drop(app.update(Message::ChatUi(Action::Reconnect(target))));
        reconnect(&mut app, card);
        assert!(!chat_runtime(&app, card).disconnected);
        drop(app.pump_reattach(Instant::now() + Duration::from_secs(3600)));
        assert!(attempt(&app, card).is_none(), "nothing is left to retry");
        assert_eq!(
            notices(&app),
            [(NoticeSeverity::Success, "Reconnected 1 chat.".to_owned())]
        );
    }

    /// As the window follows a lost conversation from one attempt to the
    /// next, its pane's notice changes words. Among the states that read
    /// alike it keeps one height, so the transcript doesn't move; it changes
    /// only as what the reader can do changes.
    #[test]
    fn the_outage_notice_keeps_its_height_among_states_that_read_alike() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{layout, widget::Tree};
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        lose(&mut app, card, Instant::now());
        let target = chat_runtime(&app, card).target;
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let height = |mut element: Element<'_, Message>, width: f32| {
            let mut tree = Tree::new(&element);
            element
                .as_widget_mut()
                .layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(Size::ZERO, Size::new(width, 2000.0)),
                )
                .size()
                .height
        };
        let set = |app: &mut Cagents, rejoin| {
            app.chat_runtime_mut(target)
                .expect("chat runtime")
                .set_rejoin(rejoin);
        };
        // How each state's notice is laid out at `width`: kept, and alone.
        let measure = |app: &mut Cagents, rejoin, width, waiting_for_workspace| {
            set(app, rejoin);
            let runtime = chat_runtime(app, card);
            let stopped = runtime.stopped(false, false);
            let alone = if waiting_for_workspace {
                stopped.waiting_for_workspace()
            } else {
                stopped
            };
            (
                height(
                    runtime.stopped_controls(false, false, false, waiting_for_workspace),
                    width,
                ),
                height(runtime.quiet_notice(alone, None), width),
            )
        };
        let groups: [&[Rejoin]; 2] = [
            &[Rejoin::Left, Rejoin::Following, Rejoin::Lingering],
            &[Rejoin::Rejoining, Rejoin::OutOfReach],
        ];
        for group in groups {
            // A width at which their words wrap differently said alone, so
            // the room kept is what holds them level.
            let mut differed = false;
            for width in (200..=700).step_by(10).map(|width| width as f32) {
                let sizes: Vec<_> = group
                    .iter()
                    .map(|rejoin| measure(&mut app, *rejoin, width, false))
                    .collect();
                assert!(
                    sizes.iter().all(|(kept, _)| *kept == sizes[0].0),
                    "{group:?} at {width}: {sizes:?}"
                );
                differed |= sizes.iter().any(|(_, alone)| *alone != sizes[0].1);
            }
            assert!(differed, "{group:?} never wrap differently");
        }
        // Also while the shared workspace is away, which takes the buttons
        // of some states but not others.
        for group in groups {
            let kept: Vec<_> = group
                .iter()
                .map(|rejoin| measure(&mut app, *rejoin, 420.0, true).0)
                .collect();
            assert!(
                kept.iter().all(|height| *height == kept[0]),
                "{group:?}: {kept:?}"
            );
        }
        // A device back without cagents changes what Reconnect does, so the
        // others keep no room for its longer words: kept together, a lost
        // chat would be as tall as one whose device came back without it.
        let (stopped, _) = measure(&mut app, Rejoin::DaemonStopped, 420.0, false);
        let (following, _) = measure(&mut app, Rejoin::Following, 420.0, false);
        assert!(following < stopped, "{following} < {stopped}");
        // A state without a button keeps no room for one.
        let (waiting, _) = measure(&mut app, Rejoin::OutOfReach, 420.0, false);
        assert!(waiting < following, "{waiting} < {following}");

        // A card that isn't following an outage keeps no room for one, though
        // it offers to connect as a lost one does.
        let runtime = app.chat_runtime_mut(target).expect("chat runtime");
        runtime.set_rejoin(Rejoin::Left);
        runtime.disconnected = false;
        runtime.connection = Connection::Connecting;
        let runtime = chat_runtime(&app, card);
        let stopped = runtime.stopped(false, false);
        assert_eq!(
            stopped.primary,
            Some(("Reconnect", stopped::Press::Reconnect, true))
        );
        assert_eq!(
            height(runtime.stopped_controls(false, false, false, false), 420.0),
            height(runtime.stopped_notice(stopped, None), 420.0)
        );
    }

    /// In a narrow pane, a quiet notice with Reconnect and Details stacks its
    /// buttons below the guidance instead of squeezing the guidance down to
    /// zero width; on a wider pane, they stay on one compact row.
    #[test]
    fn narrow_quiet_notice_stacks_buttons_instead_of_crushing_guidance() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{layout, widget::Tree};

        let mut app = test_app();
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("thread"));
        let target = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).expect("chat runtime");
        runtime.connection = Connection::Connecting;
        runtime.disconnected = true;
        runtime.set_rejoin(Rejoin::Left);

        let runtime = chat_runtime(&app, card);
        let stopped = runtime.stopped(false, false);
        assert_eq!(
            stopped.guidance,
            "Claude Code isn't connected. Send a message to continue."
        );
        assert_eq!(
            stopped.primary,
            Some(("Reconnect", stopped::Press::Reconnect, true))
        );

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let lay_out = |width: f32, details: Option<Element<'static, Message>>| {
            let mut element = runtime.quiet_notice(stopped.clone(), details);
            let mut tree = Tree::new(&element);
            element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(width, 2000.0)),
            )
        };

        // 260px pane minus 2 * space::M horizontal padding = 236px content width.
        let narrow = lay_out(236.0, Some(failure::diagnostics_room()));
        let narrow_children: Vec<_> = narrow.children().iter().map(layout::Node::bounds).collect();
        let [caption, reconnect, details] = narrow_children[..] else {
            panic!("expected caption, reconnect, details: {narrow_children:?}");
        };
        assert!(
            caption.width >= 180.0 && caption.height > 0.0,
            "guidance must stay legible at 236px: {caption:?}"
        );
        assert!(
            reconnect.y >= caption.y + caption.height,
            "reconnect stacks beneath guidance: {narrow_children:?}"
        );
        assert!(
            details.y >= caption.y + caption.height,
            "details stacks beneath guidance: {narrow_children:?}"
        );
        assert_eq!(reconnect.x, 0.0);
        assert!(
            reconnect.x + reconnect.width <= 236.0 + 0.5,
            "reconnect stays within pane: {narrow_children:?}"
        );
        assert!(
            details.x >= 0.0 && details.x + details.width <= 236.0 + 0.5,
            "details stays within pane: {narrow_children:?}"
        );
        assert!(
            details.y >= reconnect.y + reconnect.height
                || details.x >= reconnect.x + reconnect.width,
            "buttons must not overlap: {narrow_children:?}"
        );

        // Wide pane: stays on one compact horizontal row.
        let wide = lay_out(500.0, Some(failure::diagnostics_room()));
        let wide_children: Vec<_> = wide.children().iter().map(layout::Node::bounds).collect();
        let [caption, reconnect, details] = wide_children[..] else {
            panic!("expected caption, reconnect, details: {wide_children:?}");
        };
        assert!(
            caption.width >= 160.0 && caption.height > 0.0,
            "{wide_children:?}"
        );
        assert!(
            reconnect.x >= caption.x + caption.width,
            "reconnect sits beside guidance: {wide_children:?}"
        );
        assert!(
            details.x >= reconnect.x + reconnect.width,
            "details sits beside reconnect: {wide_children:?}"
        );
        assert!(
            details.x + details.width <= 500.0 + 0.5,
            "{wide_children:?}"
        );
        assert!(
            (caption.center_y() - reconnect.center_y()).abs() < 0.5
                && (reconnect.center_y() - details.center_y()).abs() < 0.5,
            "wide notice stays vertically centered on one row: {wide_children:?}"
        );
        assert!(
            wide.size().height < narrow.size().height,
            "wide single-row notice ({}) is shorter than narrow stacked ({})",
            wide.size().height,
            narrow.size().height
        );

        // Adding Details never shrinks the notice, so reserving room for it
        // keeps every state at the same height across narrow and wide panes.
        for width in (200..=700).step_by(10).map(|width| width as f32) {
            let without = lay_out(width, None).size().height;
            let with = lay_out(width, Some(failure::diagnostics_room()))
                .size()
                .height;
            assert!(
                without <= with,
                "at {width}: without details ({without}) > with details ({with})"
            );
        }
    }

    /// The wake that reports a lost connection is what starts all this.
    #[test]
    fn a_disconnect_wake_schedules_the_first_attempt() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        let target = chat_runtime(&app, card).target;
        let before = Instant::now();
        drop(app.update(Message::ChatUi(Action::Wake(
            target,
            Wake::Disconnected("fixture: the daemon went away".into()),
        ))));
        let due = app.chat_ui.reattach.due(card).expect("an attempt to come");
        assert!(before + DELAYS[0] <= due && due <= Instant::now() + DELAYS[0]);
        assert!(chat_runtime(&app, card).rejoin.follows());
        make_attempt(&mut app, card);
        reconnect(&mut app, card);
        assert!(!chat_runtime(&app, card).disconnected);

        // The connection that replaced it reports its own loss the same way.
        let target = chat_runtime(&app, card).target;
        let before = Instant::now();
        drop(app.update(Message::ChatUi(Action::Wake(
            target,
            Wake::Disconnected("fixture: the daemon went away again".into()),
        ))));
        let due = app.chat_ui.reattach.due(card).expect("another attempt");
        assert!(before + DELAYS[1] <= due && due <= Instant::now() + DELAYS[1]);
        assert!(chat_runtime(&app, card).rejoin.follows());
    }

    /// The timer is the only thing that makes a waiting attempt, so a dialog
    /// may not swallow it, and one an earlier timer replaced does nothing.
    #[test]
    fn the_timer_fires_under_a_dialog_and_only_the_one_that_is_out_counts() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        lose(&mut app, card, Instant::now() - DELAYS[0]);
        let out = app.chat_ui.reattach.wake.expect("a timer is out");
        assert!(!Action::ReattachDue(out).is_from_reader());
        let replaced = out - Duration::from_millis(1);
        drop(app.update(Message::ChatUi(Action::ReattachDue(replaced))));
        assert!(attempt(&app, card).is_none());
        assert_eq!(app.chat_ui.reattach.wake, Some(out));
        drop(app.update(Message::ChatUi(Action::ReattachDue(out))));
        assert!(attempt(&app, card).is_some());
    }

    /// A daemon that answered late lost no connection, so it gives nothing a
    /// new set of attempts: the bound holds however often it stalls.
    #[test]
    fn a_daemon_that_only_answered_late_restarts_nothing() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        lose(&mut app, card, Instant::now());
        for _ in DELAYS {
            make_attempt(&mut app, card);
            refuse(&mut app, card, chat::Recovery::Retry);
        }
        assert!(app.chat_ui.reattach.gave_up(card));
        drop(app.update(Message::DaemonHealth(Health::Unresponsive {
            since: std::time::SystemTime::now(),
            timeout: Duration::from_secs(5),
            disk: false,
        })));
        drop(app.update(Message::DaemonHealth(Health::Responsive)));
        assert!(app.chat_ui.reattach.gave_up(card));
        assert!(!chat_runtime(&app, card).rejoin.follows());
    }

    /// An attempt that set out while the daemon was away fails for that
    /// alone, and is made again as soon as the others.
    #[test]
    fn an_attempt_the_daemon_came_back_during_starts_over() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        drop(app.update(Message::DaemonHealth(away())));
        lose(&mut app, card, Instant::now());
        for _ in 1..DELAYS.len() {
            make_attempt(&mut app, card);
            refuse(&mut app, card, chat::Recovery::Unreached);
        }
        make_attempt(&mut app, card);
        drop(app.update(Message::DaemonHealth(Health::Responsive)));
        assert_eq!(app.chat_ui.reattach.attempts(card), Some(0));
        refuse_then_wait(&mut app, card, DELAYS[0]);
    }

    /// A start of the reader's has the card when the attempt comes due. The
    /// attempt does not start beside it: that start's answer is what looks
    /// again.
    #[test]
    fn an_attempt_stands_back_for_a_start_of_the_readers() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        lose(&mut app, card, Instant::now() - DELAYS[0]);
        let due = app.chat_ui.reattach.due(card).unwrap();
        let target = chat_runtime(&app, card).target;
        drop(app.update(Message::ChatUi(Action::Reconnect(target))));
        let readers = attempt(&app, card).expect("the reader's start");
        drop(app.pump_reattach(Instant::now()));
        assert_eq!(attempt(&app, card), Some(readers));
        assert_eq!(app.chat_ui.reattach.due(card), Some(due));
        assert_eq!(app.chat_ui.reattach.attempts(card), Some(0));
        // It failed for a reason another attempt may answer.
        refuse(&mut app, card, chat::Recovery::Retry);
        let own = attempt(&app, card).expect("the window's attempt");
        assert_ne!(own, readers);
        assert_eq!(app.chat_ui.reattach.attempts(card), Some(1));
    }

    /// A press that asked for a lost Claude chat's agent and failed leaves the
    /// chat for the window to bring back, as it was before the press.
    #[test]
    fn a_press_that_failed_leaves_the_chat_to_reconnect_by_itself() {
        let mut app = test_app();
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("thread"));
        lose(&mut app, card, Instant::now());
        for _ in DELAYS {
            make_attempt(&mut app, card);
            refuse(&mut app, card, chat::Recovery::Retry);
        }
        assert!(app.chat_ui.reattach.gave_up(card));
        let target = chat_runtime(&app, card).target;
        drop(app.update(Message::ChatUi(Action::Reconnect(target))));
        assert_eq!(
            app.chat_ui.attempt(card).map(|attempt| attempt.intent),
            Some(chat::Intent::RetryStart)
        );
        refuse(&mut app, card, chat::Recovery::Retry);

        let back = Instant::now();
        drop(app.daemon_reachable_again(back));
        assert_eq!(app.chat_ui.reattach.due(card), None);
        assert!(attempt(&app, card).is_some(), "asked at once");
        reconnect(&mut app, card);
        assert!(!chat_runtime(&app, card).disconnected);
    }

    /// A managed agent's provider is the daemon's to start. A provider the
    /// window started for its pane would run beside the agent, unknown to
    /// its registry, and the pane would stop following the agent.
    #[test]
    fn a_managed_agents_pane_only_rejoins_what_the_daemon_hosts() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        let source = chat_runtime(&app, card).session.clone();
        app.workspace_model
            .agents
            .push(crate::app::channel_ui::close_tests::agent(&source));
        lose(&mut app, card, Instant::now());
        make_attempt(&mut app, card);
        assert_eq!(
            app.chat_ui.attempt(card).map(|attempt| attempt.intent),
            Some(chat::Intent::RestoreExisting)
        );
        // Nothing hosts it any more, which an attachment that starts
        // nothing hears as a refusal to try again: every attempt stays one,
        // and the pane keeps its conversation and its button.
        for _ in 1..DELAYS.len() {
            refuse(&mut app, card, chat::Recovery::Retry);
            make_attempt(&mut app, card);
            assert_eq!(
                app.chat_ui.attempt(card).map(|attempt| attempt.intent),
                Some(chat::Intent::RestoreExisting)
            );
        }
        refuse(&mut app, card, chat::Recovery::Retry);
        assert!(app.chat_ui.reattach.gave_up(card));
        let runtime = chat_runtime(&app, card);
        assert!(!runtime.is_draft());
        assert!(runtime.disconnected && !runtime.rejoin.follows());
    }

    #[test]
    fn a_managed_chat_its_daemon_left_reopens_only_when_the_reader_asks() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        super::super::tests::write(&mut app, card, "Keep this unsent note.");
        let source = chat_runtime(&app, card).session.clone();
        app.workspace_model
            .agents
            .push(crate::app::channel_ui::close_tests::agent(&source));
        lose(&mut app, card, Instant::now());
        make_attempt(&mut app, card);
        assert_eq!(
            app.chat_ui.attempt(card).map(|attempt| attempt.intent),
            Some(chat::Intent::RestoreExisting)
        );
        refuse(&mut app, card, chat::Recovery::DaemonLost);
        assert!(app.chat_ui.reattach.gave_up(card));
        assert!(attempt(&app, card).is_none());
        assert_eq!(
            chat_runtime(&app, card).stopped(false, false).primary,
            Some((
                super::blocked_recovery::REOPEN_LABEL,
                stopped::Press::Reopen,
                true
            ))
        );
        drop(app.update(Message::ChatUi(Action::ReopenStopped(card))));
        let reopened = app.chat_ui.attempt(card).expect("the reader's reopen");
        assert_eq!(reopened.intent, chat::Intent::RetryStart);
        assert_eq!(reopened.session, source);
        assert_eq!(
            chat_runtime(&app, card).composer.text().trim_end(),
            "Keep this unsent note."
        );
    }

    /// Types `text` after what `card`'s message box holds, as keys do.
    fn type_on(app: &mut Cagents, card: CardId, text: &str) {
        use cosmic::iced::widget::text_editor::{Action as Editing, Edit, Motion};
        let target = chat_runtime(app, card).target;
        let keys = text.chars().map(|key| Editing::Edit(Edit::Insert(key)));
        for editing in std::iter::once(Editing::Move(Motion::DocumentEnd)).chain(keys) {
            drop(app.update(Message::ChatUi(Action::Composer(target, editing))));
        }
    }

    /// Someone typing while the daemon restarts loses nothing of it (#11793):
    /// not while the window tries again after the pane says that the chat is
    /// lost, nor as an attempt is refused, nor under the start they ask for.
    #[test]
    fn typing_goes_on_through_a_restart_of_the_daemon() {
        for refusal in [
            None,
            Some(chat::Recovery::Retry),
            Some(chat::Recovery::DaemonLost),
        ] {
            let mut app = test_app();
            let card = working_chat_quietly_lost(&mut app, Instant::now());
            type_on(&mut app, card, "One");
            make_attempt(&mut app, card);
            type_on(&mut app, card, " two");
            end_the_silence(&mut app);
            type_on(&mut app, card, " three");
            assert!(!app.chat_composer_read_only(card), "{refusal:?}");
            if let Some(refusal) = refusal {
                refuse(&mut app, card, refusal);
                type_on(&mut app, card, " four");
                assert!(!app.chat_composer_read_only(card), "{refusal:?}");
                if refusal == chat::Recovery::DaemonLost {
                    drop(app.update(Message::ChatUi(Action::ReopenStopped(card))));
                } else {
                    make_attempt(&mut app, card);
                }
            } else {
                type_on(&mut app, card, " four");
            }
            assert!(app.chat_start_pending(card), "{refusal:?}");
            type_on(&mut app, card, " five");
            assert!(!app.chat_composer_read_only(card), "{refusal:?}");
            assert!(app.chat_input_drawn(card), "{refusal:?}");
            reconnect(&mut app, card);
            type_on(&mut app, card, " six");
            assert_eq!(
                chat_runtime(&app, card).composer.text().trim_end(),
                "One two three four five six",
                "{refusal:?}"
            );
        }
    }

    /// Keys pressed as the chat comes back are still addressed to it as it was
    /// drawn before. They land in the message, and Enter sends nothing yet
    /// (#11793).
    #[test]
    fn what_is_typed_in_the_moment_a_chat_comes_back_is_kept() {
        use cosmic::iced::widget::text_editor::{Action as Editing, Edit, Motion};
        let mut app = test_app();
        let card = working_chat_quietly_lost(&mut app, Instant::now());
        type_on(&mut app, card, "Dont");
        make_attempt(&mut app, card);
        let drawn = chat_runtime(&app, card).target;
        reconnect(&mut app, card);
        assert_ne!(chat_runtime(&app, card).target, drawn);

        for editing in [
            Editing::Edit(Edit::Insert('!')),
            Editing::Move(Motion::DocumentStart),
            Editing::Edit(Edit::Insert('>')),
        ] {
            drop(app.update(Message::ChatUi(Action::Composer(drawn, editing))));
        }
        let text = |app: &Cagents| {
            chat_runtime(app, card)
                .composer
                .text()
                .trim_end()
                .to_owned()
        };
        assert_eq!(text(&app), ">Dont!");
        drop(app.update(Message::ChatUi(Action::ComposerUndo(drawn, false))));
        assert_eq!(text(&app), "Dont!");
        drop(app.update(Message::ChatUi(Action::ComposerUndo(drawn, true))));
        assert_eq!(text(&app), ">Dont!");
        drop(app.update(Message::ChatUi(Action::Submit(
            drawn,
            chat::PromptMode::Send,
        ))));
        assert_eq!(text(&app), ">Dont!");
    }

    /// Reopen chat waits for a file that is being chosen or read, and says so
    /// rather than doing nothing.
    #[test]
    fn reopening_says_that_it_waits_for_an_attachment() {
        let mut app = test_app();
        let card = working_chat_quietly_lost(&mut app, Instant::now());
        make_attempt(&mut app, card);
        end_the_silence(&mut app);
        refuse(&mut app, card, chat::Recovery::DaemonLost);
        crate::app::chat_ui::with_attachment_chooser_open_for_test(&mut app, card, |app| {
            drop(app.update(Message::ChatUi(Action::ReopenStopped(card))));
            assert!(!app.chat_start_pending(card));
            assert_eq!(
                crate::app::chat_ui::chat_composer_note_for_test(app, card),
                Some("Finish or cancel the file chooser before reconnecting the chat.")
            );
        });
        drop(app.update(Message::ChatUi(Action::ReopenStopped(card))));
        assert!(app.chat_start_pending(card));
    }

    /// A chat whose helper ended with its daemon is resumed by Reopen chat. To
    /// repeat its start is refused for such a chat, so it never opened, and the
    /// line that was there before stayed as if the agent still ran (#11793).
    #[test]
    fn reopening_a_chat_whose_helper_ended_resumes_it() {
        let mut app = test_app();
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some(THREAD));
        let kept = chat::NativeContinuity::RetainedClaudeActor {
            protocol: chat::NativeContinuity::RETAINED_ACTOR_PROTOCOL,
        };
        let target = chat_runtime(&app, card).target;
        app.chat_runtime_mut(target)
            .unwrap()
            .session
            .native_continuity = kept;
        let session = chat_runtime(&app, card).session.clone();
        app.card_state_mut(card).unwrap().kind = crate::model::CardKind::Chat(session.clone());
        lose_quietly(&mut app, card, Instant::now());
        make_attempt(&mut app, card);
        end_the_silence(&mut app);
        refuse(&mut app, card, chat::Recovery::DaemonLost);
        type_on(&mut app, card, "One");

        drop(app.update(Message::ChatUi(Action::ReopenStopped(card))));
        let reopened = app.chat_ui.attempt(card).expect("the reader's reopen");
        assert_eq!(reopened.intent, chat::Intent::Resume);
        assert_eq!(reopened.session, session);
        assert!(app.chat_opens_to_page(card), "it connects to its page");
        type_on(&mut app, card, " two");
        reconnect(&mut app, card);
        type_on(&mut app, card, " three");
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.composer.text().trim_end(), "One two three");
        assert!(runtime.connected() && runtime.start_blocked.is_none());
    }

    /// Reopening a chat whose agent ended with its daemon says that it
    /// connects, no longer that the connection was lost, nor that the message
    /// is to wait for the reopen it now has (#11793).
    #[test]
    fn reopening_puts_away_what_was_said_before_it() {
        let mut app = test_app();
        let card = working_chat_quietly_lost(&mut app, Instant::now());
        make_attempt(&mut app, card);
        end_the_silence(&mut app);
        refuse(&mut app, card, chat::Recovery::DaemonLost);
        type_on(&mut app, card, "Go on.");
        submit(&mut app, card);
        assert!(chat_runtime(&app, card).declined_send_note().is_some());

        drop(app.update(Message::ChatUi(Action::ReopenStopped(card))));
        assert_eq!(chat_runtime(&app, card).declined_send_note(), None);
        let shown = visible_text(&app, card).join("\n");
        assert!(!shown.contains("Lost the connection"), "{shown}");
        assert!(!shown.contains("Reopen this chat"), "{shown}");
        assert!(app.chat_opens_to_page(card), "it connects to its page");

        reconnect(&mut app, card);
        assert_eq!(chat_runtime(&app, card).composer_note(), None);
        assert_eq!(
            chat_runtime(&app, card).composer.text().trim_end(),
            "Go on."
        );
    }

    /// A managed Codex conversation's reconnect says that its closed project
    /// may pass. Its pane offers the way back at once instead.
    #[test]
    fn a_closed_project_ends_the_attempts_and_its_pane_offers_to_reopen_it() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        let agent = crate::app::channel_ui::close_tests::agent(&chat_runtime(&app, card).session);
        app.workspace_model
            .closed_projects
            .push(agent.spec.target.repository.clone());
        app.workspace_model.agents.push(agent);
        lose(&mut app, card, Instant::now());
        make_attempt(&mut app, card);
        let target = attempt(&app, card).expect("an attempt is out");
        answer_start(
            &mut app,
            target,
            Err(chat::StartFailure::retry("The target project is not open")),
        );
        assert!(app.chat_ui.reattach.gave_up(card));
        let runtime = chat_runtime(&app, card);
        assert!(!runtime.rejoin.follows());
        assert_eq!(
            runtime.stopped(false, false).primary,
            Some(("Reopen project", stopped::Press::Reopen, true))
        );
    }

    /// Reconnect now on an agent's pane makes the attempt the window was
    /// waiting to make, not the reader's own kind, which starts a provider.
    #[test]
    fn reconnect_now_on_a_managed_agents_pane_only_brings_its_attempt_forward() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        let source = chat_runtime(&app, card).session.clone();
        app.workspace_model
            .agents
            .push(crate::app::channel_ui::close_tests::agent(&source));
        lose(&mut app, card, Instant::now());
        assert_eq!(
            chat_runtime(&app, card).stopped(false, false).primary,
            Some(("Reconnect now", stopped::Press::Reconnect, true))
        );
        let target = chat_runtime(&app, card).target;
        drop(app.update(Message::ChatUi(Action::Reconnect(target))));
        assert_eq!(
            app.chat_ui.attempt(card).map(|attempt| attempt.intent),
            Some(chat::Intent::RestoreExisting)
        );
        assert_eq!(app.chat_ui.reattach.attempts(card), Some(1));
    }

    /// A daemon still restoring after an update refuses the attempt, and the
    /// window reopens what it refused once the restore ends. An agent's pane
    /// is still only put back on what the daemon hosts then.
    #[test]
    fn a_managed_agents_pane_starts_nothing_once_an_update_restore_ends() {
        use crate::terminal::ipc::StartupState;
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        let source = chat_runtime(&app, card).session.clone();
        app.workspace_model
            .agents
            .push(crate::app::channel_ui::close_tests::agent(&source));
        lose(&mut app, card, Instant::now());
        make_attempt(&mut app, card);
        let target = attempt(&app, card).unwrap();
        answer_start(
            &mut app,
            target,
            Err(chat::StartFailure {
                message: format!("{}: fixture", chat::STARTUP_RECOVERY_REFUSAL),
                recovery: chat::Recovery::UpdateRecovery,
            }),
        );
        assert!(!app.chat_ui.reattach.tracks(card), "the restore's to end");
        drop(app.update_recovery_answered(Ok(StartupState::Restoring { awaiting: 1 })));
        drop(app.update_recovery_answered(Ok(StartupState::Ready)));
        drop(app.update(Message::ChatUi(Action::UpdateRecoveryReady)));
        assert!(attempt(&app, card).is_none(), "nothing starts at once");
        // A later release finds nothing of this pane's left to retry.
        drop(app.update(Message::ChatUi(Action::UpdateRecoveryReady)));
        assert!(attempt(&app, card).is_none());
        make_attempt(&mut app, card);
        assert_eq!(
            app.chat_ui.attempt(card).map(|attempt| attempt.intent),
            Some(chat::Intent::RestoreExisting)
        );
    }

    /// What an attempt stands behind may never answer, as a start whose
    /// pane's close took its place. The conversation is looked at again
    /// without it.
    #[test]
    fn an_attempt_behind_a_start_that_never_answers_is_made_anyway() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        lose(&mut app, card, Instant::now() - DELAYS[0]);
        let target = chat_runtime(&app, card).target;
        drop(app.update(Message::ChatUi(Action::Reconnect(target))));
        let readers = attempt(&app, card).expect("the reader's start");
        let now = Instant::now();
        drop(app.pump_reattach(now));
        assert_eq!(app.chat_ui.reattach.wake, Some(now + STANDBY));
        app.chat_ui.phases.remove(&card);
        drop(app.update(Message::ChatUi(Action::ReattachDue(now + STANDBY))));
        let own = attempt(&app, card).expect("the window's attempt");
        assert_ne!(own, readers);
    }

    /// A start that takes the card from an attempt is the reader's: the
    /// attempt's late answer does not make it the window's, to be retried or
    /// kept from what the reader asked of it.
    #[test]
    fn a_start_that_took_the_card_from_an_attempt_is_not_the_windows() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        lose(&mut app, card, Instant::now());
        make_attempt(&mut app, card);
        let own = attempt(&app, card).unwrap();
        let session = chat_runtime(&app, card).session.clone();
        drop(app.start_chat(card, session, chat::Intent::Restore, None, false));
        let readers = attempt(&app, card).expect("the start that took the card");
        assert_ne!(readers, own);
        answer_start(
            &mut app,
            own,
            Err(chat::StartFailure {
                message: "fixture: the daemon refused".into(),
                recovery: chat::Recovery::Retry,
            }),
        );
        assert_eq!(attempt(&app, card), Some(readers));
        assert!(!app.chat_ui.reattach.attaching(readers));
        assert_eq!(app.chat_ui.reattach.attempts(card), Some(1));
    }

    /// The notice counts conversations, not connections: one that came back
    /// twice is one, and one that came back and was then lost for good is
    /// only one that could not.
    #[test]
    fn a_conversation_is_counted_once_however_often_it_came_back() {
        let mut app = test_app();
        let flapping = live_chat(&mut app, Some("thread"));
        let slow = live_chat(&mut app, Some("thread"));
        let lost_for_good = live_chat(&mut app, Some("thread"));
        // Lost a moment apart, so each attempt comes due in that order.
        let lost = Instant::now();
        for (card, later) in [flapping, slow, lost_for_good].into_iter().zip(0..) {
            lose(&mut app, card, lost + Duration::from_millis(later));
        }
        for card in [flapping, lost_for_good] {
            make_attempt(&mut app, card);
            reconnect(&mut app, card);
        }
        lose(&mut app, flapping, Instant::now());
        make_attempt(&mut app, flapping);
        reconnect(&mut app, flapping);
        lose(&mut app, lost_for_good, Instant::now());
        make_attempt(&mut app, lost_for_good);
        refuse(&mut app, lost_for_good, chat::Recovery::Blocked);
        // The third set out with the others, and answers last.
        assert!(notices(&app).is_empty(), "one is still under way");
        reconnect(&mut app, slow);
        assert_eq!(
            notices(&app),
            [(
                NoticeSeverity::Warning,
                format!("Reconnected 2 chats; 1 couldn't reconnect. {FAILED_NEXT}")
            )]
        );
    }

    /// The reader who dismissed the notice and reconnects the rest by hand
    /// is not told again each time the number goes down. Another
    /// conversation left to them is said, though the number is the same.
    #[test]
    fn a_dismissed_notice_stays_dismissed_as_the_reader_reconnects_the_rest() {
        fn give_up(app: &mut Cagents, card: CardId) {
            for _ in DELAYS {
                make_attempt(app, card);
                refuse(app, card, chat::Recovery::Retry);
            }
            assert!(app.chat_ui.reattach.gave_up(card));
        }
        let mut app = test_app();
        let first = live_chat(&mut app, Some("thread"));
        let second = live_chat(&mut app, Some("thread"));
        let third = live_chat(&mut app, Some("thread"));
        for card in [first, second] {
            lose(&mut app, card, Instant::now());
            give_up(&mut app, card);
        }
        assert_eq!(notices(&app).len(), 1);
        app.notices.clear();
        // A third is lost before the reader reconnects the first, so as
        // many are left to them after as before: one of them is new.
        let lost = Instant::now();
        lose(&mut app, third, lost);
        let target = chat_runtime(&app, first).target;
        drop(app.update(Message::ChatUi(Action::Reconnect(target))));
        reconnect(&mut app, first);
        assert!(!chat_runtime(&app, first).disconnected);
        assert!(notices(&app).is_empty());

        give_up(&mut app, third);
        assert_eq!(
            notices(&app),
            [(
                NoticeSeverity::Warning,
                format!("2 chats couldn't reconnect. {FAILED_NEXT}")
            )]
        );
    }

    /// A pane closed while it waits for the reader is no longer one of the
    /// conversations the notice counts.
    #[test]
    fn a_closed_pane_leaves_the_count() {
        let mut app = test_app();
        let kept = live_chat(&mut app, Some("thread"));
        let closed = live_chat(&mut app, Some("thread"));
        for card in [kept, closed] {
            lose(&mut app, card, Instant::now());
            make_attempt(&mut app, card);
            refuse(&mut app, card, chat::Recovery::Blocked);
        }
        assert_eq!(
            notices(&app),
            [(
                NoticeSeverity::Warning,
                format!("2 chats couldn't reconnect. {FAILED_NEXT}")
            )]
        );
        app.chat_forget(closed);
        assert_eq!(
            notices(&app),
            [(
                NoticeSeverity::Warning,
                format!("1 chat couldn't reconnect. {FAILED_NEXT}")
            )]
        );
        app.chat_forget(kept);
        assert!(notices(&app).is_empty());
    }

    /// The device answers again (#7245). Its chats' attempts are already on
    /// their way, so each pane says it is reconnecting and offers nothing to
    /// hurry it, rather than flashing "Lost the connection… Reconnect now"
    /// until the attempt answers. One whose attempt still fails is back to
    /// the reconnecting pane and its button.
    #[test]
    fn a_device_that_answers_again_shows_its_chats_reconnecting_without_a_button() {
        let mut app = test_app();
        let back = live_chat(&mut app, Some("thread"));
        let still_lost = live_chat(&mut app, Some("thread"));
        for card in [back, still_lost] {
            attach_only(&mut app, card);
        }
        drop(app.update(Message::DaemonHealth(away())));
        for card in [back, still_lost] {
            lose(&mut app, card, Instant::now());
            assert_eq!(chat_runtime(&app, card).rejoin, Rejoin::OutOfReach);
        }

        drop(app.update(Message::DaemonHealth(Health::Responsive)));
        let returning = |app: &Cagents, card| {
            let runtime = chat_runtime(app, card);
            assert_eq!(runtime.rejoin, Rejoin::Rejoining);
            let stopped = runtime.stopped(false, false);
            assert_eq!(stopped.primary, None, "nothing to press");
            assert!(
                stopped.guidance.starts_with("Reconnecting to this chat."),
                "{}",
                stopped.guidance
            );
            assert!(
                runtime
                    .send_refusal(false)
                    .is_some_and(|(reason, note)| reason == SendRefusal::Reconnecting
                        && note.starts_with("This chat is reconnecting")),
                "a message waits for the chat rather than its provider"
            );
        };
        for card in [back, still_lost] {
            returning(&app, card);
        }
        // Still so while the attempts are out.
        drop(app.pump_reattach(Instant::now() + DELAYS[0]));
        for card in [back, still_lost] {
            assert!(attempt(&app, card).is_some());
            returning(&app, card);
            assert_says_once(&app, card, "Reconnecting to this chat.");
        }

        reconnect(&mut app, back);
        assert!(!chat_runtime(&app, back).disconnected);
        refuse(&mut app, still_lost, chat::Recovery::Retry);
        let runtime = chat_runtime(&app, still_lost);
        assert_eq!(runtime.rejoin, Rejoin::Following);
        assert_eq!(
            runtime.stopped(false, false).primary,
            Some(("Reconnect now", stopped::Press::Reconnect, true))
        );
        let target = runtime.target;
        drop(app.update(Message::ChatUi(Action::Reconnect(target))));
        assert!(attempt(&app, still_lost).is_some());
        assert_says_once(&app, still_lost, "Reconnecting;");
    }

    /// The pane says `line` of its attempt, and not that it is connecting too.
    fn assert_says_once(app: &Cagents, card: CardId, line: &str) {
        let said = visible_text(app, card).join("\n");
        assert_eq!(said.matches(line).count(), 1, "{said}");
        assert!(!said.contains("Connecting to this chat"), "{said}");
    }

    /// A chat's own attempt can find the device unreachable before the
    /// window's banner says so (#7245). Its pane says it is reconnecting
    /// until the banner appears, and only then that it waits for the device,
    /// so it never names an outage nothing else on screen confirms.
    #[test]
    fn a_pane_waits_on_the_device_only_once_the_banner_says_it_is_away() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        attach_only(&mut app, card);
        // A shown pane's failures follow at once; a hidden one's when it is
        // shown.
        chat_runtime(&app, card)
            .visible
            .store(true, Ordering::Relaxed);
        lose(&mut app, card, Instant::now());
        for _ in 0..=DELAYS.len() {
            make_attempt(&mut app, card);
            refuse(&mut app, card, chat::Recovery::Unreached);
        }
        assert!(
            app.chat_ui.reattach.due(card).expect("it keeps waiting") > Instant::now() + DELAYS[4],
            "it still waits on the outage once a minute"
        );
        // Its quick attempts are spent with nothing on screen saying why:
        // its last reason waits under Details, and it can still be asked now.
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.rejoin, Rejoin::Lingering);
        let stopped = runtime.stopped(false, false);
        assert!(
            stopped
                .guidance
                .starts_with("Lost the connection to this chat. Reconnecting"),
            "{}",
            stopped.guidance
        );
        assert_eq!(
            stopped.primary,
            Some(("Reconnect now", stopped::Press::Reconnect, true))
        );
        assert_eq!(runtime.reported_errors().next(), None);
        assert_eq!(
            runtime
                .connection_failure()
                .map(|incident| incident.summary.as_str()),
            Some("fixture: the daemon refused")
        );

        drop(app.update(Message::DaemonHealth(away())));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.rejoin, Rejoin::OutOfReach);
        assert!(
            runtime
                .stopped(false, false)
                .guidance
                .starts_with("This chat reconnects once")
        );
        assert_eq!(runtime.reported_errors().next(), None);
        assert_eq!(
            runtime.send_refusal(false),
            Some((
                SendRefusal::Reconnecting,
                "This chat is reconnecting by itself. Send once it's back; your message is kept."
                    .into()
            ))
        );
    }

    /// What dropped the connection, and why an attempt to make it again
    /// failed, is the pane's card to say while the window is still making
    /// it (#7245): the transcript shows no raw "Daemon disconnected" row and
    /// the status no error. Once the window gives up, the pane's line
    /// discloses the last reason under Details, and nothing repeats it.
    #[test]
    fn a_lost_connection_is_no_transcript_failure_while_the_window_rejoins_it() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        // A shown pane's transcript follows at once; a hidden one's when it
        // is shown.
        chat_runtime(&app, card)
            .visible
            .store(true, Ordering::Relaxed);
        lose(&mut app, card, Instant::now());
        let runtime = chat_runtime(&app, card);
        assert!(runtime.error.is_some());
        assert_eq!(runtime.rejoin, Rejoin::Following);
        assert_eq!(runtime.reported_errors().next(), None);
        assert!(runtime.failure_ui.incidents.is_empty());
        assert_ne!(runtime.conversation_status_base(false).1, "Error");

        drop(app.update(Message::DaemonHealth(away())));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.rejoin, Rejoin::OutOfReach);
        assert!(runtime.failure_ui.incidents.is_empty());

        drop(app.update(Message::DaemonHealth(Health::Responsive)));
        for attempt in 1..=DELAYS.len() {
            // The daemon that answers is asked at once.
            if attempt > 1 {
                make_attempt(&mut app, card);
            }
            refuse(&mut app, card, chat::Recovery::Retry);
            if attempt < DELAYS.len() {
                assert!(chat_runtime(&app, card).failure_ui.incidents.is_empty());
            }
        }
        assert!(app.chat_ui.reattach.gave_up(card));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.rejoin, Rejoin::Left);
        assert_eq!(runtime.reported_errors().next(), None);
        assert_eq!(runtime.failure_ui.incidents.len(), 1);
        assert_eq!(
            runtime
                .connection_failure()
                .map(|incident| incident.summary.as_str()),
            Some("fixture: the daemon refused")
        );
    }

    /// A local chat whose attempts ran out while the daemon was unresponsive
    /// wakes once the daemon becomes responsive again, while a chat already
    /// waiting on its next delay is not sped up by health flaps.
    #[test]
    fn a_local_chat_that_gave_up_while_daemon_was_unresponsive_wakes_when_responsive() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        let unresponsive = || {
            Message::DaemonHealth(Health::Unresponsive {
                since: std::time::SystemTime::now(),
                timeout: Duration::from_secs(5),
                disk: false,
            })
        };
        drop(app.update(unresponsive()));
        lose(&mut app, card, Instant::now());
        for _ in DELAYS {
            make_attempt(&mut app, card);
            refuse(&mut app, card, chat::Recovery::Unresponsive);
        }
        assert!(app.chat_ui.reattach.gave_up(card));
        assert!(!chat_runtime(&app, card).rejoin.follows());

        let back = Instant::now();
        drop(app.update(Message::DaemonHealth(Health::Responsive)));
        let due = app.chat_ui.reattach.due(card).expect("asked again");
        assert!(back + DELAYS[0] <= due && due <= Instant::now() + DELAYS[0]);
        assert_eq!(app.chat_ui.reattach.attempts(card), Some(0));
        assert!(chat_runtime(&app, card).rejoin.follows());

        // Flapping while the woken chat is waiting does not speed it up again.
        make_attempt(&mut app, card);
        refuse(&mut app, card, chat::Recovery::Unresponsive);
        let next_due = app.chat_ui.reattach.due(card).expect("next delay");
        drop(app.update(unresponsive()));
        drop(app.update(Message::DaemonHealth(Health::Responsive)));
        assert_eq!(app.chat_ui.reattach.due(card), Some(next_due));

        make_attempt(&mut app, card);
        reconnect(&mut app, card);
        assert!(!chat_runtime(&app, card).disconnected);
    }

    /// An idle-parked chat still reconnects automatically when its daemon
    /// connection drops, while a read-only exited snapshot remains left alone.
    #[test]
    fn an_idle_parked_chat_reconnects_automatically_after_losing_its_connection() {
        let mut app = test_app();
        let parked = live_chat(&mut app, Some("thread"));
        let handle = Arc::clone(chat_runtime(&app, parked).handle().unwrap());
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.exited = true;
        snapshot.provider_parked = true;
        snapshot.read_only_reason = None;
        snapshot.generation += 1;
        handle.publish_snapshot_for_test(snapshot);
        let target = chat_runtime(&app, parked).target;
        app.chat_runtime_mut(target).unwrap().refresh();

        let read_only = live_chat(&mut app, Some("thread"));
        let ro_handle = Arc::clone(chat_runtime(&app, read_only).handle().unwrap());
        let mut ro_snapshot = (*ro_handle.snapshot()).clone();
        ro_snapshot.exited = true;
        ro_snapshot.provider_parked = true;
        ro_snapshot.read_only_reason = Some("Read-only history".into());
        ro_snapshot.generation += 1;
        ro_handle.publish_snapshot_for_test(ro_snapshot);
        let ro_target = chat_runtime(&app, read_only).target;
        app.chat_runtime_mut(ro_target).unwrap().refresh();

        lose(&mut app, parked, Instant::now());
        lose(&mut app, read_only, Instant::now());
        assert!(app.chat_ui.reattach.waits(parked));
        assert!(chat_runtime(&app, parked).rejoin.follows());
        assert!(!app.chat_ui.reattach.tracks(read_only));

        make_attempt(&mut app, parked);
        reconnect(&mut app, parked);
        assert!(!chat_runtime(&app, parked).disconnected);
    }

    /// Switching back from a terminal whose parked chat handle already closed
    /// (even before `Wake::Disconnected` is processed) marks it disconnected
    /// and starts automatic reattach.
    #[test]
    fn a_chat_whose_handle_closed_behind_its_terminal_reconnects_on_switch() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        let handle = Arc::clone(chat_runtime(&app, card).handle().unwrap());
        let Some(CardRuntime::Chat(runtime)) = app.cards.remove(&card) else {
            panic!("chat runtime");
        };
        app.chat_ui.parked.insert(card, runtime);
        handle.disconnect_for_test();
        assert!(!app.chat_ui.reattach.tracks(card));

        drop(app.handle_chat_ui(Action::Switch(card)));
        assert!(chat_runtime(&app, card).disconnected);
        assert!(app.chat_ui.reattach.waits(card));
        assert!(chat_runtime(&app, card).rejoin.follows());
    }

    /// A chat that disconnects while a turn is settling and a queued message
    /// waits behind it starts its reattach attempt on schedule instead of
    /// spinning on `RECHECK`, and sends the message once it is back.
    #[test]
    fn a_chat_disconnected_while_a_turn_is_settling_reattaches_without_spinning() {
        let mut app = test_app();
        let card = live_chat(&mut app, Some("thread"));
        let target = chat_runtime(&app, card).target;
        let handle = Arc::clone(chat_runtime(&app, card).handle().unwrap());
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.capabilities.queue = true;
        snapshot.generation += 1;
        handle.publish_snapshot_for_test(snapshot);
        app.chat_runtime_mut(target).unwrap().refresh();

        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text("First prompt"));
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
        settle(&mut app, card, Ok(()));
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text("Second prompt"));
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Queue))));
        assert!(chat_runtime(&app, card).commands.in_flight().is_none());
        assert_eq!(chat_runtime(&app, card).commands.waiting(), 1);

        drop(app.update(Message::ChatUi(Action::Wake(
            target,
            Wake::Disconnected("fixture: daemon went away".into()),
        ))));
        make_attempt(&mut app, card);
        reconnect(&mut app, card);
        let runtime = chat_runtime(&app, card);
        assert!(!runtime.disconnected);
        assert_eq!(runtime.composer.text().trim_end(), "");
        assert_eq!(
            runtime
                .commands
                .outgoing()
                .map(|outgoing| outgoing.prompt.text().trim_end().to_owned())
                .collect::<Vec<_>>(),
            ["Second prompt"]
        );
    }

    /// A busy chat whose daemon is replaced at `now` so it enters
    /// `Rejoin::Quiet` while still showing its running turn.
    fn busy_chat_quietly_lost(app: &mut Cagents, now: Instant) -> CardId {
        use crate::agent::{Activity, ActivityState};
        let card = live_chat_for_provider(app, Provider::Claude, Some(THREAD));
        let target = chat_runtime(app, card).target;
        let _ = app.chat_runtime_mut(target).unwrap().set_visible(true);
        let handle = Arc::clone(chat_runtime(app, card).handle().unwrap());
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.ready = true;
        snapshot.busy = true;
        snapshot.turn_generation = 2;
        snapshot.generation += 1;
        handle.publish_snapshot_for_test(snapshot);
        app.chat_runtime_mut(target).unwrap().refresh();
        assert!(chat_runtime(app, card).snapshot.busy);
        let working = Activity::new(Provider::Claude, ActivityState::Working);
        app.observe_agent_activity_for_card(card, Some(working));
        lose_quietly(app, card, now);
        card
    }

    /// Answers the in-flight reattach attempt for `card` with a fixture handle
    /// whose initial snapshot has been mutated by `mutate`.
    fn reconnect_with(app: &mut Cagents, card: CardId, mutate: impl FnOnce(&mut Snapshot)) {
        let attempt = app.chat_ui.attempt(card).expect("an attempt is out");
        let target = attempt.target;
        let thread = attempt.session.launch.session_id.clone();
        let handle = fixture_handle(app, card, thread.as_deref().or(Some("thread")));
        let _ = handle.set_visible(true);
        let mut snapshot = (*handle.snapshot()).clone();
        mutate(&mut snapshot);
        snapshot.generation += 1;
        handle.publish_snapshot_for_test(snapshot);
        answer_start(app, target, Ok(handle));
    }

    /// The Stop button's accessible `(label, is_disabled, description)` in
    /// `card`'s rendered pane.
    fn stop_button_a11y(app: &Cagents, card: CardId) -> Option<(String, bool, Option<String>)> {
        let renderer = crate::app::tests::headless_renderer();
        let mut chat = app.chat_view(card);
        let (tree, node) =
            test_support::laid_out(&mut chat, &renderer, iced::Size::new(960.0, 900.0));
        let accessible = chat.as_widget().a11y_nodes(
            iced::advanced::Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        test_support::a11y_nodes(&accessible)
            .map(iced_accessibility::A11yNode::node)
            .filter(|node| node.role() == iced_accessibility::accesskit::Role::Button)
            .map(|node| {
                (
                    node.label().unwrap_or_default().to_owned(),
                    node.is_disabled(),
                    node.description().map(str::to_owned),
                )
            })
            .find(|(label, _, _)| label.starts_with("Stop the turn") || label == "Stopping…")
    }

    /// Clicks the Stop button in `card`'s rendered pane and returns the
    /// messages published.
    fn click_stop_button(app: &Cagents, card: CardId) -> Vec<Message> {
        let renderer = crate::app::tests::headless_renderer();
        let viewport = iced::Rectangle::with_size(iced::Size::new(960.0, 900.0));
        let mut chat = app.chat_view(card);
        let (mut tree, node) = test_support::laid_out(&mut chat, &renderer, viewport.size());
        let accessible = chat.as_widget().a11y_nodes(
            iced::advanced::Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        let bounds = test_support::button_bounds(&accessible, "Stop the turn")
            .expect("Stop button should be rendered");
        let mut messages = Vec::new();
        test_support::click(
            &mut chat,
            &mut tree,
            iced::advanced::Layout::new(&node),
            &renderer,
            iced::mouse::Cursor::Available(test_support::centre(bounds)),
            &viewport,
            &mut messages,
        );
        messages
    }

    /// Focuses `card`'s composer and presses Escape, returning the messages
    /// published.
    fn press_escape_in_composer(app: &Cagents, card: CardId) -> Vec<Message> {
        use iced::advanced::{Layout, Shell, clipboard};
        let renderer = crate::app::tests::headless_renderer();
        let viewport = iced::Rectangle::with_size(iced::Size::new(960.0, 900.0));
        let mut chat = app.chat_view(card);
        let (mut tree, node) = test_support::laid_out(&mut chat, &renderer, viewport.size());
        test_support::operated(
            &mut chat,
            &mut tree,
            &node,
            &renderer,
            iced::advanced::widget::operation::focusable::focus::<()>(card_control_id(
                card,
                "chat-composer",
            )),
        );
        let escape = iced::Event::Keyboard(test_support::coded_key(
            keyboard::key::Named::Escape,
            keyboard::key::Code::Escape,
        ));
        let mut messages = Vec::new();
        chat.as_widget_mut().update(
            &mut tree,
            &escape,
            Layout::new(&node),
            iced::mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        messages
    }

    /// Pressing the Stop button or Escape on a busy chat during `Rejoin::Quiet`
    /// queues Stop without an "isn't connected" refusal, keeps the composer
    /// editable with Escape's normal modal priority, stays idempotent on repeat
    /// presses, survives failed attempts while quiet, and dispatches
    /// `Command::Interrupt` immediately once the live handle attaches still
    /// busy.
    #[test]
    fn stop_and_escape_during_quiet_reconnect_stop_a_still_busy_turn() {
        for attaching in [false, true] {
            for via_escape in [false, true] {
                let mut app = test_app();
                let card = busy_chat_quietly_lost(&mut app, Instant::now());
                if attaching {
                    make_attempt(&mut app, card);
                }
                let target = chat_runtime(&app, card).target;
                assert_eq!(chat_runtime(&app, card).rejoin, Rejoin::Quiet);
                assert_eq!(
                    stop_button_a11y(&app, card).map(|(label, disabled, _)| (label, disabled)),
                    Some(("Stop the turn".into(), false)),
                    "Stop button must be enabled during Rejoin::Quiet (attaching={attaching})"
                );

                // An open menu above the composer still takes Escape before
                // Stop during Rejoin::Quiet.
                if via_escape {
                    app.chat_runtime_mut(target).unwrap().composer_actions = true;
                    let dismissed = press_escape_in_composer(&app, card);
                    assert!(
                        dismissed.iter().any(|message| matches!(
                            message,
                            Message::ChatUi(Action::ComposerActions(actual, false))
                                if *actual == target
                        )),
                        "Escape should close the open + menu first: {dismissed:?}"
                    );
                    assert!(
                        !dismissed.iter().any(|message| matches!(
                            message,
                            Message::ChatUi(Action::Interrupt(..))
                        ))
                    );
                    app.chat_runtime_mut(target).unwrap().composer_actions = false;
                }

                let triggered = if via_escape {
                    press_escape_in_composer(&app, card)
                } else {
                    click_stop_button(&app, card)
                };
                assert!(
                    triggered.iter().any(|message| matches!(
                        message,
                        Message::ChatUi(Action::Interrupt(actual)) if *actual == target
                    )),
                    "attaching={attaching}, via_escape={via_escape}: {triggered:?}"
                );
                for message in triggered {
                    drop(app.update(message));
                }

                let runtime = chat_runtime(&app, card);
                assert!(runtime.stop_waits_for_return());
                assert!(runtime.stopping());
                assert!(runtime.idle_resume.is_none());
                assert_eq!(runtime.composer_note(), None);
                assert!(
                    !app.chat_composer_read_only(card),
                    "composer must stay editable while Stop waits for quiet reconnect"
                );
                assert!(
                    !visible_text(&app, card)
                        .iter()
                        .any(|text| text == "Connecting to this chat…"),
                    "Stop during Rejoin::Quiet must not flip the pane to Connecting"
                );
                assert_eq!(
                    stop_button_a11y(&app, card),
                    Some((
                        "Stopping…".into(),
                        true,
                        Some("Claude Code is stopping this turn.".into()),
                    ))
                );

                // With the composer empty and Stop already queued, pressing
                // Escape still closes an open menu before reporting that the
                // turn is already stopping.
                app.chat_runtime_mut(target).unwrap().composer_actions = true;
                let dismissed = press_escape_in_composer(&app, card);
                assert!(dismissed.iter().any(|message| matches!(
                    message,
                    Message::ChatUi(Action::ComposerActions(actual, false)) if *actual == target
                )));
                assert!(
                    !dismissed
                        .iter()
                        .any(|message| matches!(message, Message::ChatUi(Action::Interrupt(..))))
                );
                app.chat_runtime_mut(target).unwrap().composer_actions = false;

                // A second Escape on the empty editable composer reaches
                // Interrupt and reports already-stopping idempotently without
                // a "still starting" or "isn't connected" refusal.
                let again = press_escape_in_composer(&app, card);
                assert!(
                    again.iter().any(|message| matches!(
                        message,
                        Message::ChatUi(Action::Interrupt(actual)) if *actual == target
                    )),
                    "empty composer Escape should still reach Interrupt: {again:?}"
                );
                for message in again {
                    drop(app.update(message));
                }
                let runtime = chat_runtime(&app, card);
                assert!(runtime.stop_waits_for_return());
                assert_eq!(
                    runtime.composer_note(),
                    Some("Claude Code is already stopping this turn.")
                );

                // Survives a failed reconnect attempt while still quiet.
                if attempt(&app, card).is_none() {
                    make_attempt(&mut app, card);
                }
                refuse(&mut app, card, chat::Recovery::Unreached);
                assert_eq!(chat_runtime(&app, card).rejoin, Rejoin::Quiet);
                assert!(chat_runtime(&app, card).stop_waits_for_return());

                // Once the reconnected live handle attaches still busy,
                // Command::Interrupt dispatches immediately.
                make_attempt(&mut app, card);
                reconnect_with(&mut app, card, |snapshot| {
                    snapshot.busy = true;
                    snapshot.turn_generation = 2;
                });
                let runtime = chat_runtime(&app, card);
                assert!(runtime.connected());
                assert!(!runtime.stop_waits_for_return());
                assert!(runtime.idle_resume.is_none());
                assert!(runtime.commands.stopping());
                assert!(
                    runtime
                        .commands
                        .in_flight()
                        .is_some_and(commands::PendingCommand::stops_turn),
                    "queued Stop must dispatch immediately on Ready"
                );
                assert_eq!(runtime.error, None);
                assert!(notices(&app).is_empty());
            }
        }
    }

    /// A user prompt item for turn-identity tests.
    fn user_prompt_item(id: &str, text: &str) -> Arc<chat::Item> {
        Arc::new(chat::Item {
            started_at: None,
            id: id.into(),
            role: chat::Role::User,
            content: chat::ItemContent::Text {
                text: text.into(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            at: None,
        })
    }

    fn test_daemon_proof(daemon: &str) -> crate::model::HostSessionProof {
        crate::model::HostSessionProof {
            host_session_id: format!("{daemon}-host").into(),
            boot_id: format!("{daemon}-boot").into(),
            host_incarnation: format!("{daemon}-incarnation").into(),
        }
    }

    /// Drives automatic reattach through `DELAYS` until the card gives up in
    /// `Rejoin::Left` with no in-flight start attempt.
    fn exhaust_reattach_to_left(app: &mut Cagents, card: CardId) {
        if attempt(app, card).is_some() {
            refuse(app, card, chat::Recovery::Retry);
        }
        for _ in 0..=DELAYS.len() {
            if app.chat_ui.reattach.gave_up(card) {
                break;
            }
            make_attempt(app, card);
            refuse(app, card, chat::Recovery::Retry);
        }
        assert!(app.chat_ui.reattach.gave_up(card));
        assert_eq!(chat_runtime(app, card).rejoin, Rejoin::Left);
        assert!(attempt(app, card).is_none());
    }

    /// Submitting a new prompt while Stop waits for reconnect (either still in
    /// `Rejoin::Quiet` or after leaving `Quiet` to `Rejoin::Left` / Away) drops
    /// the pending Stop immediately so Stop is NOT sent when the chat returns
    /// and the new prompt goes cleanly.
    #[test]
    fn quiet_stop_drops_when_new_prompt_sent_meanwhile() {
        // Case A: quiet -> away -> daemon returns and retries give up (`Left`)
        // -> person submits a new prompt -> reconnects onto the same busy turn
        // -> Stop is NOT sent and the new prompt goes through.
        {
            let mut app = test_app();
            let card = busy_chat_quietly_lost(&mut app, Instant::now());
            let target = chat_runtime(&app, card).target;
            drop(app.update(Message::ChatUi(Action::Interrupt(target))));
            assert!(chat_runtime(&app, card).stop_waits_for_return());
            assert!(!app.chat_composer_read_only(card));

            drop(app.update(Message::DaemonHealth(away())));
            assert_eq!(chat_runtime(&app, card).rejoin, Rejoin::OutOfReach);
            assert!(chat_runtime(&app, card).stop_waits_for_return());
            drop(app.update(Message::DaemonHealth(Health::Responsive)));
            exhaust_reattach_to_left(&mut app, card);
            assert!(chat_runtime(&app, card).stop_waits_for_return());

            write(&mut app, card, "Send this instead");
            let mode = chat_runtime(&app, card).submit_modes()[0];
            assert_eq!(mode, PromptMode::Queue);
            drop(app.update(Message::ChatUi(Action::Submit(target, mode))));
            let runtime = chat_runtime(&app, card);
            assert!(
                !runtime.stop_waits_for_return(),
                "sending a new prompt while away must drop the pending Stop"
            );
            assert!(!runtime.stopping());
            assert!(attempt(&app, card).is_some());

            reconnect_with(&mut app, card, |snapshot| {
                snapshot.busy = true;
                snapshot.turn_generation = 2;
            });
            let runtime = chat_runtime(&app, card);
            assert!(runtime.connected());
            assert!(!runtime.stop_waits_for_return());
            assert!(
                !runtime.commands.stopping(),
                "Stop must not be sent after the person sent a new prompt"
            );
            assert_eq!(runtime.error, None);
            assert_eq!(runtime.followups.len(), 1);
            assert_eq!(runtime.followups[0].text.trim(), "Send this instead");
        }

        // Case B: quiet -> Stop -> person submits a new prompt while still
        // quiet -> reconnects (busy or idle) -> Stop is NOT sent and the new
        // prompt is kept and sent/queued cleanly.
        for still_busy in [true, false] {
            let mut app = test_app();
            let card = busy_chat_quietly_lost(&mut app, Instant::now());
            let target = chat_runtime(&app, card).target;
            drop(app.update(Message::ChatUi(Action::Interrupt(target))));
            assert!(chat_runtime(&app, card).stop_waits_for_return());

            write(&mut app, card, "Do this instead");
            let mode = chat_runtime(&app, card).submit_modes()[0];
            assert_eq!(mode, PromptMode::Queue);
            drop(app.update(Message::ChatUi(Action::Submit(target, mode))));
            let runtime = chat_runtime(&app, card);
            assert!(
                !runtime.stop_waits_for_return(),
                "submitting a new prompt must drop stop_on_return"
            );
            assert!(
                runtime.send_waits_for_provider(),
                "draft must be queued for reconnect, not silently swallowed"
            );
            assert_eq!(runtime.composer_note(), None);

            if attempt(&app, card).is_none() {
                make_attempt(&mut app, card);
            }
            reconnect_with(&mut app, card, |snapshot| {
                snapshot.busy = still_busy;
                snapshot.turn_generation = 2;
            });
            let runtime = chat_runtime(&app, card);
            assert!(runtime.connected());
            assert!(!runtime.stop_waits_for_return());
            assert!(runtime.idle_resume.is_none());
            assert!(!runtime.commands.stopping());
            assert_eq!(runtime.error, None);
            if still_busy {
                assert!(runtime.commands.is_idle());
                assert_eq!(runtime.followups.len(), 1);
                assert_eq!(runtime.followups[0].text.trim(), "Do this instead");
            } else {
                assert_eq!(
                    runtime
                        .commands
                        .in_flight()
                        .and_then(|pending| pending.sent.as_deref()),
                    Some("Do this instead"),
                    "idle chat sends the new prompt cleanly without sending Stop"
                );
            }
        }
    }

    /// A Stop pressed while `Rejoin::Quiet` stays with that turn when the chat
    /// goes visibly away (`OutOfReach` / `Following` / `Left`) and is sent ONCE
    /// when the person (or automatic reattach) reconnects onto that exact turn.
    #[test]
    fn quiet_stop_survives_away_and_person_reconnects_sending_stop_once() {
        // Case 1: quiet -> away (`OutOfReach`) -> retries exhausted (`Left`) ->
        // person clicks `Action::Reconnect` -> reconnects onto the same busy
        // turn -> Stop is sent once and never sent again on a later reconnect.
        {
            let mut app = test_app();
            let lost = Instant::now();
            let card = busy_chat_quietly_lost(&mut app, lost);
            let target = chat_runtime(&app, card).target;
            drop(app.update(Message::ChatUi(Action::Interrupt(target))));
            assert!(chat_runtime(&app, card).stop_waits_for_return());

            drop(app.update(Message::DaemonHealth(away())));
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.rejoin, Rejoin::OutOfReach);
            assert!(runtime.stop_waits_for_return());
            assert!(runtime.stopping());
            assert_eq!(runtime.composer_note(), None);
            assert_eq!(
                stop_button_a11y(&app, card),
                Some((
                    "Stopping…".into(),
                    true,
                    Some("Will stop this turn once reconnected.".into()),
                ))
            );

            // Daemon returns, automatic retries give up into `Left`, then the
            // person manually clicks Reconnect and delivers Stop once.
            drop(app.update(Message::DaemonHealth(Health::Responsive)));
            exhaust_reattach_to_left(&mut app, card);
            assert!(chat_runtime(&app, card).stop_waits_for_return());

            drop(app.update(Message::ChatUi(Action::Reconnect(target))));
            assert!(attempt(&app, card).is_some());
            reconnect_with(&mut app, card, |snapshot| {
                snapshot.busy = true;
                snapshot.turn_generation = 2;
            });
            let runtime = chat_runtime(&app, card);
            assert!(runtime.connected());
            assert!(!runtime.stop_waits_for_return());
            assert!(runtime.commands.stopping());
            assert!(
                runtime
                    .commands
                    .in_flight()
                    .is_some_and(commands::PendingCommand::stops_turn),
                "Stop must be sent once when the person reconnects to the same turn"
            );

            // Disconnecting and reconnecting again must NOT send Stop a second time.
            let id = runtime.commands.in_flight().unwrap().id;
            let target = runtime.target;
            app.chat_runtime_mut(target).unwrap().commands.finish(id);
            lose_quietly(&mut app, card, lost + Duration::from_secs(10));
            if attempt(&app, card).is_none() {
                make_attempt(&mut app, card);
            }
            reconnect_with(&mut app, card, |snapshot| {
                snapshot.busy = true;
                snapshot.turn_generation = 2;
            });
            assert!(chat_runtime(&app, card).commands.is_idle());
        }

        // Case 2: quiet window expires into `Following` while an attempt is in
        // flight -> Stop stays armed and fires once when that attempt connects
        // onto the same busy turn.
        {
            let mut app = test_app();
            let lost = Instant::now();
            drop(app.update(Message::DaemonHealth(Health::Away {
                since: std::time::SystemTime::now(),
            })));
            let card = busy_chat_quietly_lost(&mut app, lost);
            let target = chat_runtime(&app, card).target;
            drop(app.update(Message::ChatUi(Action::Interrupt(target))));
            assert!(chat_runtime(&app, card).stop_waits_for_return());

            drop(app.pump_reattach(lost + UNMENTIONED));
            let runtime = chat_runtime(&app, card);
            assert_ne!(runtime.rejoin, Rejoin::Quiet);
            assert!(attempt(&app, card).is_some());
            assert!(runtime.stop_waits_for_return());
            assert!(runtime.stopping());

            reconnect_with(&mut app, card, |snapshot| {
                snapshot.busy = true;
                snapshot.turn_generation = 2;
            });
            let runtime = chat_runtime(&app, card);
            assert!(runtime.connected());
            assert!(!runtime.stop_waits_for_return());
            assert!(
                runtime
                    .commands
                    .in_flight()
                    .is_some_and(commands::PendingCommand::stops_turn)
            );
        }

        // Case 3: hidden-tab reconnect (transcript evicted while hidden) still
        // matches the same actor and turn_generation and sends Stop once.
        {
            let mut app = test_app();
            let card = busy_chat_quietly_lost(&mut app, Instant::now());
            let target = chat_runtime(&app, card).target;
            Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot).items =
                vec![user_prompt_item("u1", "Long turn prompt")];
            drop(app.update(Message::ChatUi(Action::Interrupt(target))));
            assert!(chat_runtime(&app, card).stop_waits_for_return());

            // Hide the tab while away, then reconnect while still hidden.
            let _ = app.chat_runtime_mut(target).unwrap().set_visible(false);
            drop(app.update(Message::DaemonHealth(away())));
            drop(app.update(Message::DaemonHealth(Health::Responsive)));
            if attempt(&app, card).is_none() {
                make_attempt(&mut app, card);
            }
            let att = app.chat_ui.attempt(card).expect("attempt");
            let att_target = att.target;
            let handle = fixture_handle(&app, card, Some(THREAD));
            let mut snapshot = (*handle.snapshot()).clone();
            snapshot.ready = true;
            snapshot.busy = true;
            snapshot.turn_generation = 2;
            snapshot.items = vec![user_prompt_item("u1", "Long turn prompt")];
            snapshot.generation += 1;
            handle.publish_snapshot_for_test(snapshot);
            answer_start(&mut app, att_target, Ok(handle));

            let runtime = chat_runtime(&app, card);
            assert!(runtime.connected());
            assert!(!runtime.stop_waits_for_return());
            assert!(
                runtime
                    .commands
                    .in_flight()
                    .is_some_and(commands::PendingCommand::stops_turn),
                "hidden-tab reconnect on same actor must still deliver Stop"
            );
        }

        // Case 4: immediate-EOF reconnect (`!handle.is_connected()`) preserves
        // `stop_on_return` when the new handle's snapshot still matches the
        // running turn, and clears it when the new handle's snapshot shows the
        // turn already ended (even on a hidden tab).
        for eof_still_busy in [true, false] {
            let mut app = test_app();
            let card = busy_chat_quietly_lost(&mut app, Instant::now());
            let target = chat_runtime(&app, card).target;
            drop(app.update(Message::ChatUi(Action::Interrupt(target))));
            if attempt(&app, card).is_none() {
                make_attempt(&mut app, card);
            }
            let att = app.chat_ui.attempt(card).expect("attempt");
            let att_target = att.target;
            let dropped_handle = fixture_handle(&app, card, Some(THREAD));
            let _ = dropped_handle.set_visible(true);
            let mut snapshot = (*dropped_handle.snapshot()).clone();
            snapshot.ready = true;
            snapshot.busy = eof_still_busy;
            snapshot.turn_generation = 2;
            snapshot.generation += 1;
            dropped_handle.publish_snapshot_for_test(snapshot);
            dropped_handle.disconnect_for_test();
            answer_start(&mut app, att_target, Ok(dropped_handle));

            assert!(chat_runtime(&app, card).disconnected);
            assert_eq!(
                chat_runtime(&app, card).stop_waits_for_return(),
                eof_still_busy,
                "immediate-EOF reconnect must check the new handle's snapshot (busy={eof_still_busy})"
            );
            if eof_still_busy {
                if attempt(&app, card).is_none() {
                    make_attempt(&mut app, card);
                }
                reconnect_with(&mut app, card, |snapshot| {
                    snapshot.busy = true;
                    snapshot.turn_generation = 2;
                });
                assert!(
                    chat_runtime(&app, card)
                        .commands
                        .in_flight()
                        .is_some_and(commands::PendingCommand::stops_turn)
                );
            }
        }
    }

    /// A Stop kept across `Quiet -> Away` is dropped silently (and never hits a
    /// later turn) if the original turn ended meanwhile, if a later turn began
    /// on the same actor, or if a newer prompt (or unproven transcript) arrived
    /// on a recreated actor.
    #[test]
    fn quiet_stop_survives_away_and_drops_when_turn_ended_or_later_turn_started() {
        // Case A: turn ended meanwhile (idle or exited) -> person reconnects ->
        // Stop NOT sent, no error or composer note.
        for exited in [false, true] {
            let mut app = test_app();
            let card = busy_chat_quietly_lost(&mut app, Instant::now());
            let target = chat_runtime(&app, card).target;
            drop(app.update(Message::ChatUi(Action::Interrupt(target))));
            drop(app.update(Message::ChatUi(Action::Interrupt(target))));
            assert!(chat_runtime(&app, card).stop_waits_for_return());
            assert_eq!(
                chat_runtime(&app, card).composer_note(),
                Some("Claude Code is already stopping this turn.")
            );

            drop(app.update(Message::DaemonHealth(away())));
            assert_eq!(chat_runtime(&app, card).rejoin, Rejoin::OutOfReach);
            assert!(chat_runtime(&app, card).stop_waits_for_return());
            assert_eq!(
                chat_runtime(&app, card).composer_note(),
                None,
                "leaving Rejoin::Quiet clears the stale quiet stopping note"
            );
            drop(app.update(Message::DaemonHealth(Health::Responsive)));
            exhaust_reattach_to_left(&mut app, card);

            drop(app.update(Message::ChatUi(Action::Reconnect(target))));
            assert!(attempt(&app, card).is_some());
            reconnect_with(&mut app, card, |snapshot| {
                snapshot.busy = false;
                snapshot.exited = exited;
                snapshot.turn_generation = 2;
            });
            let runtime = chat_runtime(&app, card);
            assert!(runtime.connected());
            assert!(!runtime.stop_waits_for_return(), "exited={exited}");
            assert!(!runtime.stopping(), "exited={exited}");
            assert!(
                runtime.commands.is_idle(),
                "must not send Interrupt when turn ended (exited={exited})"
            );
            assert_eq!(runtime.error, None, "exited={exited}");
            assert_eq!(runtime.composer_note(), None, "exited={exited}");
        }

        // Case B: quiet -> away -> original turn ended and a newer turn
        // (`turn_generation = 3`) started on the same actor -> person reconnects
        // -> Stop is NOT sent to the later turn.
        {
            let mut app = test_app();
            let card = busy_chat_quietly_lost(&mut app, Instant::now());
            let target = chat_runtime(&app, card).target;
            drop(app.update(Message::ChatUi(Action::Interrupt(target))));
            drop(app.update(Message::DaemonHealth(away())));
            assert!(chat_runtime(&app, card).stop_waits_for_return());
            drop(app.update(Message::DaemonHealth(Health::Responsive)));
            exhaust_reattach_to_left(&mut app, card);

            drop(app.update(Message::ChatUi(Action::Reconnect(target))));
            assert!(attempt(&app, card).is_some());
            reconnect_with(&mut app, card, |snapshot| {
                snapshot.busy = true;
                snapshot.turn_generation = 3;
            });
            let runtime = chat_runtime(&app, card);
            assert!(runtime.connected());
            assert!(!runtime.stop_waits_for_return());
            assert!(!runtime.stopping());
            assert!(
                runtime.commands.is_idle(),
                "Stop for turn 2 must never interrupt turn 3"
            );
            assert_eq!(runtime.composer_note(), None);
        }

        // Case C: recreated non-retained actor (Codex across daemon restart
        // where proof changes and turn_generation restarts at 1): same user
        // prompt still stops once (including on a hidden tab); a newer remote
        // user prompt or unavailable live-end items (`has_later`) does NOT stop.
        for mode in ["same_prompt", "newer_prompt", "unproven_has_later"] {
            let mut app = test_app();
            let card = live_chat_for_provider(&mut app, Provider::Codex, Some(THREAD));
            let target = chat_runtime(&app, card).target;
            let _ = app.chat_runtime_mut(target).unwrap().set_visible(true);
            let handle = Arc::clone(chat_runtime(&app, card).handle().unwrap());
            let mut snapshot = (*handle.snapshot()).clone();
            snapshot.ready = true;
            snapshot.busy = true;
            snapshot.turn_generation = 4;
            snapshot.items = vec![user_prompt_item("u1", "First turn")];
            snapshot.generation += 1;
            handle.publish_snapshot_for_test(snapshot);
            app.chat_runtime_mut(target).unwrap().refresh();
            // Set a distinct pre-restart daemon proof BEFORE losing the
            // connection and pressing Stop, because `ClientHandle::fixture`
            // installs the fixture daemon's proof on reconnect.
            let before_proof = Some(test_daemon_proof("before-restart"));
            app.chat_runtime_mut(target).unwrap().session.proof = before_proof.clone();
            lose_quietly(&mut app, card, Instant::now());

            drop(app.update(Message::ChatUi(Action::Interrupt(target))));
            drop(app.update(Message::DaemonHealth(away())));
            assert!(chat_runtime(&app, card).stop_waits_for_return());
            drop(app.update(Message::DaemonHealth(Health::Responsive)));
            exhaust_reattach_to_left(&mut app, card);
            drop(app.update(Message::ChatUi(Action::Reconnect(target))));

            let att = app.chat_ui.attempt(card).expect("reconnect attempt");
            let att_target = att.target;
            let session = att.session.clone();
            let (items, has_later) = match mode {
                "same_prompt" => (vec![user_prompt_item("u1", "First turn")], false),
                "newer_prompt" => (
                    vec![
                        user_prompt_item("u1", "First turn"),
                        user_prompt_item("u2", "Second prompt from another window"),
                    ],
                    false,
                ),
                "unproven_has_later" => (vec![user_prompt_item("u1", "First turn")], true),
                _ => unreachable!(),
            };
            let restored = Arc::new(ClientHandle::fixture(
                session,
                Snapshot {
                    session_id: Some(THREAD.into()),
                    ready: true,
                    busy: true,
                    turn_generation: 1,
                    items,
                    has_later,
                    generation: 5,
                    ..Snapshot::default()
                },
            ));
            let _ = restored.set_visible(true);
            answer_start(&mut app, att_target, Ok(restored));
            let runtime = chat_runtime(&app, card);
            assert_ne!(
                runtime.session.proof, before_proof,
                "reconnected fixture must carry a distinct daemon proof"
            );
            assert!(runtime.connected());
            assert!(!runtime.stop_waits_for_return());
            if mode == "same_prompt" {
                assert!(
                    runtime
                        .commands
                        .in_flight()
                        .is_some_and(commands::PendingCommand::stops_turn),
                    "same turn on recreated Codex actor must be stopped once"
                );
            } else {
                assert!(
                    runtime.commands.is_idle(),
                    "recreated Codex actor ({mode}) must not stop a newer or unproven turn"
                );
            }
        }
    }

    /// A Stop queued while disconnected survives transient `UpdateRecovery`
    /// refusals during a daemon update restart, and clears silently when
    /// reconnect fails with a recovery showing nothing live can be stopped
    /// (`Blocked`, `Fresh`, `AfterRestart`, `Capacity`, `Account`, or missing
    /// CLI).
    #[test]
    fn queued_stop_clears_when_reconnect_cannot_reach_live_turn() {
        // Transient `UpdateRecovery` preserves `stop_on_return` so the update
        // follow-up reconnect can still stop the running turn.
        {
            let mut app = test_app();
            let card = busy_chat_quietly_lost(&mut app, Instant::now());
            let target = chat_runtime(&app, card).target;
            drop(app.update(Message::ChatUi(Action::Interrupt(target))));
            if attempt(&app, card).is_none() {
                make_attempt(&mut app, card);
            }
            refuse(&mut app, card, chat::Recovery::UpdateRecovery);
            let runtime = chat_runtime(&app, card);
            assert!(
                runtime.stop_waits_for_return(),
                "transient UpdateRecovery must keep stop_on_return armed"
            );
        }

        for recovery in [
            chat::Recovery::Blocked,
            chat::Recovery::Fresh,
            chat::Recovery::AfterRestart,
            chat::Recovery::Capacity,
            chat::Recovery::Account(None),
        ] {
            let mut app = test_app();
            let card = busy_chat_quietly_lost(&mut app, Instant::now());
            let target = chat_runtime(&app, card).target;
            drop(app.update(Message::ChatUi(Action::Interrupt(target))));
            if attempt(&app, card).is_none() {
                make_attempt(&mut app, card);
            }
            refuse(&mut app, card, recovery);
            let runtime = chat_runtime(&app, card);
            assert!(!runtime.stop_waits_for_return(), "recovery={recovery:?}");
            assert!(!runtime.stopping(), "recovery={recovery:?}");
            assert_eq!(runtime.composer_note(), None, "recovery={recovery:?}");
        }

        // Missing provider CLI also clears the queued Stop.
        {
            let mut app = test_app();
            let card = busy_chat_quietly_lost(&mut app, Instant::now());
            let target = chat_runtime(&app, card).target;
            drop(app.update(Message::ChatUi(Action::Interrupt(target))));
            if attempt(&app, card).is_none() {
                make_attempt(&mut app, card);
            }
            let att_target = attempt(&app, card).expect("attempt");
            answer_start(
                &mut app,
                att_target,
                Err(chat::StartFailure {
                    message: "Claude Code couldn't start: no executable `claude` was found on the PATH cagents starts agents with.".into(),
                    recovery: chat::Recovery::Retry,
                }),
            );
            let runtime = chat_runtime(&app, card);
            assert!(runtime.missing_cli_failure.is_some());
            assert!(!runtime.stop_waits_for_return());
            assert!(!runtime.stopping());
            assert_eq!(runtime.composer_note(), None);
        }
    }

    /// When Stop is genuinely disabled on a visibly disconnected busy chat,
    /// its disabled tooltip / accessible description explains why; while a
    /// transitioning `Rejoin::Quiet` pane does not leak disconnect copy.
    #[test]
    fn disabled_stop_button_explains_why_when_visibly_disconnected() {
        let mut app = test_app();
        let card = busy_chat_quietly_lost(&mut app, Instant::now());
        app.chat_loss_shows_for_test(card);
        assert_eq!(chat_runtime(&app, card).rejoin, Rejoin::Following);
        assert_eq!(
            stop_button_a11y(&app, card),
            Some((
                "Stop the turn".into(),
                true,
                Some("Reconnecting to this chat. Stop is available once it's back.".into()),
            ))
        );

        let target = chat_runtime(&app, card).target;
        app.chat_runtime_mut(target)
            .unwrap()
            .set_rejoin(Rejoin::Left);
        assert_eq!(
            stop_button_a11y(&app, card),
            Some((
                "Stop the turn".into(),
                true,
                Some("This chat isn't connected. Reconnect to stop this turn.".into()),
            ))
        );

        // Transitioning while `Rejoin::Quiet` (WaitingForWorkspace) disables
        // Stop without leaking visible-disconnect copy.
        let mut app = test_app();
        let card = busy_chat_quietly_lost(&mut app, Instant::now());
        make_attempt(&mut app, card);
        let attaching = attempt(&app, card).expect("reattach attempt in flight");
        app.set_workspace_reopening(Some(
            crate::app::shared_views::WorkspaceReopening::Unverified,
        ));
        let handle = fixture_handle(&app, card, Some(THREAD));
        let ready = Ready(Arc::new(Mutex::new(Some(Ok(handle)))));
        drop(app.update(Message::ChatUi(Action::Ready(attaching, ready))));
        assert!(app.waiting_workspace_chat_transition(card));
        assert_eq!(chat_runtime(&app, card).rejoin, Rejoin::Quiet);
        assert_eq!(
            stop_button_a11y(&app, card),
            Some((
                "Stop the turn".into(),
                true,
                Some("This chat isn't ready to stop right now.".into()),
            ))
        );
    }
}
