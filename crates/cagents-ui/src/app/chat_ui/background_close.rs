//! A closing pane leaves immediately. The daemon stops the provider and keeps
//! its result even if the window leaves once its handoff is accepted. A
//! refusal leaves the conversation running and offers a way back to it. Its
//! next close waits on its pane so a second refusal can show what it can end.
//!
//! A conversation reopened while it is stopping gets its pane at once, which
//! waits to attach until the stop settles, so no pane starts or attaches to a
//! provider that is being ended.
//!
//! A shared view can put the closed pane itself back while its conversation
//! stops: the registry refuses a removal it judges against a conversation
//! still running, which the stop then ends. That pane closed, so it stays out
//! of sight, and no one is told to close it again: once the stop settles it
//! goes, or comes back if the stop was refused.
use super::*;
use crate::app::{
    channel_ui::{ChatCloseConnectError, ChatToStop, daemon_leaves},
    device_refusals::THIS_COMPUTER,
};
use crate::model::StoppingChat;
use crate::persistence::SavedConversation;
use crate::{
    control::{ControlClient, ControlError, StillRuns},
    device::{DeviceEndpoint, DeviceKey},
    terminal::{ReadyDaemon, connect_ready_daemon_at, ipc::ChatCloseOutcome},
};
use std::time::SystemTime;
use uuid::Uuid;

#[cfg(test)]
mod receipt_connection_tests;

/// A conversation stopping in the background after its pane closed.
#[derive(Debug)]
pub(in crate::app) struct Closing {
    /// The pane that closed.
    card: CardId,
    /// The conversation as its pane closed.
    session: chat::Session,
    /// The device whose daemon runs it, and alone hears its stop.
    device: DeviceKey,
    /// When the person asked for the stop, so that a later try ends only what
    /// they asked it for.
    asked_at: SystemTime,
    receipt: Option<Uuid>,
    /// Whether the try under way sends its stop or the person takes it back.
    claim: Claim,
    reader: ReceiptReader,
    pub(super) awaiting_acceptance: bool,
    /// Panes that hold it again while it stops: reopens of it, and the
    /// closed pane itself when a shared view kept it. Each waits in its
    /// place, unattached, until the stop settles.
    reopens: Vec<CardId>,
    /// Whether its receipt waits, unread, for its device to answer again.
    /// It still holds its reopens meanwhile.
    pub(super) parked: bool,
    /// Whether the person was told it hasn't stopped, or asked again to stop
    /// it. They are told when it has.
    reported: bool,
    /// Whether an earlier window asked for it. The conversation may have been
    /// resumed since, in the closed pane a shared view kept.
    earlier: bool,
    /// Whether it is known to have stopped, for an earlier window, and only
    /// whether the conversation runs again is still to hear. Parked, it waits
    /// for its device to say.
    checking: bool,
    /// Its retries while its device's health says it answers but it can't
    /// be reached.
    retry: ParkedRetry,
}

/// Settles once, between a try at a stop and the person taking it back, which
/// comes first. A try can start the daemon, which takes seconds, so it claims
/// the stop only as the request goes out.
#[derive(Debug, Clone, Default)]
struct Claim(Arc<AtomicBool>);

impl Claim {
    /// Whether this caller is the first.
    fn take(&self) -> bool {
        !self.0.swap(true, Ordering::SeqCst)
    }
}

/// The retries of a stop whose device's health says it answers, though it
/// couldn't be reached: one chain at a time, backing off.
#[derive(Debug, Default)]
struct ParkedRetry {
    /// Names the one retry still due. A retry scheduled before, or one
    /// overtaken by a resume when the device answers, is stale.
    generation: u64,
    /// How many tries in a row failed to reach the device.
    failures: u32,
    /// Why the last of them failed.
    reason: String,
}

impl ParkedRetry {
    /// Why it keeps failing, once more than a restart may be in the way.
    fn why(&self) -> Option<&str> {
        (self.failures >= PARKED_RETRY_EXPLAINED && !self.reason.is_empty())
            .then_some(self.reason.as_str())
    }

    /// Schedules the next retry, making any other due one stale, and
    /// returns its generation and how long it waits: 5 s, doubling with
    /// each failure in a row, up to a minute.
    fn next(&mut self) -> (u64, Duration) {
        self.failures = self.failures.saturating_add(1);
        self.generation = self.generation.wrapping_add(1);
        let doublings = (self.failures - 1).min(4);
        (
            self.generation,
            (PARKED_RETRY * 2u32.pow(doublings)).min(PARKED_RETRY_CAP),
        )
    }

    /// Makes any retry still due stale: something else resumes the stop.
    fn overtake(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }
}

/// Per-device state for sending saved chat-close acknowledgements.
///
/// An entry stays in `chat_close_acknowledgements_pending` only while
/// `in_flight` or `retry_generation.is_some()`.
#[derive(Debug, Default)]
pub(super) struct PendingCloseAcknowledgements {
    /// Whether an acknowledgement request is currently in flight for this device.
    pub(super) in_flight: bool,
    /// Generation of the retry timer currently due for this device, if any.
    pub(super) retry_generation: Option<u64>,
    /// Whether the device answered again while a previous attempt was in
    /// flight, so any remaining receipts retry immediately once it finishes.
    resume_requested: bool,
    /// How many acknowledgement attempts in a row failed for this device.
    failures: u32,
}

impl PendingCloseAcknowledgements {
    fn next_backoff(&mut self) -> Duration {
        self.failures = self.failures.saturating_add(1);
        let doublings = (self.failures - 1).min(4);
        (PARKED_RETRY * 2u32.pow(doublings)).min(PARKED_RETRY_CAP)
    }
}

#[derive(Debug)]
struct BackgroundCloseReceipt {
    card: CardId,
    session: chat::Session,
    /// Whether the conversation still runs: the daemon refused to stop it,
    /// the reader chose to keep it running rather than wait for its
    /// computer, or it was, or may have been, resumed since it stopped.
    refused: bool,
    returned: bool,
    fenced_gives_way: bool,
}

impl BackgroundCloseReceipt {
    fn removes(&self, card: CardId) -> bool {
        card == self.card && ((!self.refused && self.returned) || self.fenced_gives_way)
    }
}

/// Only follow-on attachments wait for the writer, after the close itself
/// has settled. Each waiter is tied to the pane and conversation it held.
#[derive(Debug)]
pub(super) struct HeldBackgroundReopen {
    registry: Uuid,
    continuation: BackgroundReopen,
    waiters: Vec<(CardId, chat::Session)>,
}

#[derive(Debug)]
enum BackgroundReopen {
    Receipt(BackgroundCloseReceipt),
    SavedRefusal(chat::Session),
}

impl Closing {
    /// Leaves the stop waiting, with a notice that says it hasn't stopped.
    fn park(&mut self) {
        self.parked = true;
        self.reported = true;
    }

    /// Takes the stop back, for the person, unless it has been sent: a try
    /// under way then sends nothing.
    fn take_back(&self) -> bool {
        !self.checking && (self.receipt.is_none() || self.awaiting_acceptance) && self.claim.take()
    }

    fn read_receipt(
        &self,
        endpoint: DeviceEndpoint,
        target: Target,
        receipt: Uuid,
        ensure_ready: bool,
        delay: Duration,
    ) -> Task<Message> {
        let reader = self.reader.clone();
        let waits = Cagents::waits_for_device(self.device);
        cosmic::task::future(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let outcome = close_observer(move || {
                let connected = if ensure_ready {
                    drop(reader.take());
                    connect_ready_daemon_at(endpoint, crate::notifications::Application::Cagents)
                        .map_err(ChatCloseConnectError::from)
                } else {
                    // The next read starts the daemon if it must, and finds
                    // out whether what is in the way lasts.
                    reader
                        .connect_existing(endpoint.socket_path())
                        .map_err(ChatCloseConnectError::Unanswered)
                };
                Ok(match connected {
                    Ok(daemon) => reader.read(daemon, receipt),
                    // Another computer that can't be reached is waited for.
                    Err(ChatCloseConnectError::Refused(reason)) if waits => {
                        Err(ChatCloseConnectError::Unanswered(reason))
                    }
                    Err(error) => Err(error),
                })
            })
            .await
            .unwrap_or_else(|error| Err(ChatCloseConnectError::Unanswered(error)));
            Message::ChatUi(Action::ChatCloseOutcome(target, receipt, outcome))
        })
    }
}

/// How a stop comes to be sent, which decides what it may end. Any but the
/// first starts the daemon when none runs.
#[derive(Debug, Clone, Copy)]
enum Sending {
    /// As its pane closes.
    AsItCloses,
    /// The person asked again for one that was refused.
    AskedAgain,
    /// By itself, since it couldn't be sent when the person asked for it.
    Kept(SystemTime),
}

#[derive(Debug, Clone)]
pub enum CloseHandoff {
    AlreadyStopped,
    Accepted,
    Refused(String),
    Uncertain,
    /// Its device couldn't be reached, or this computer's daemon doesn't run
    /// or didn't answer in time, so it was never asked: the stop is still to
    /// be sent. So is one it was too busy for or got while it was stopping,
    /// or one the person took back first.
    Unreachable(String),
    /// Nothing was stopped: the conversation runs on as this instead.
    RunsElsewhere(Box<chat::Session>),
}

/// Whether a conversation an earlier window stopped runs again.
#[derive(Debug, Clone)]
pub enum RunsAgain {
    /// As this, or without a console to name.
    Yes(Option<Box<chat::Session>>),
    No,
    /// The service that would know can't say.
    Unknown,
    /// Another computer's service couldn't be reached, for this reason. It is
    /// asked once that computer answers.
    Unanswered(String),
}

/// Sends the stop of `session` on a connection already made, unless what it
/// finds there or the person taking it back first says otherwise.
fn send_stop(
    client: &mut ControlClient,
    receipt: Uuid,
    session: chat::Session,
    sending: Sending,
    claim: &Claim,
) -> CloseHandoff {
    let asked_at = match sending {
        Sending::Kept(asked_at) => Some(asked_at),
        Sending::AsItCloses | Sending::AskedAgain => None,
    };
    let session = if matches!(sending, Sending::AsItCloses) {
        session
    } else {
        match crate::app::channel_ui::chat_to_stop(client, &session, asked_at) {
            Ok(ChatToStop::Here(session)) => session,
            Ok(ChatToStop::Elsewhere(session)) => {
                return CloseHandoff::RunsElsewhere(Box::new(session));
            }
            Err(ChatCloseConnectError::Unanswered(reason)) => {
                return CloseHandoff::Unreachable(reason);
            }
            Err(ChatCloseConnectError::Refused(reason)) => return CloseHandoff::Refused(reason),
        }
    };
    if !claim.take() {
        return CloseHandoff::Unreachable("the person took the stop back".to_owned());
    }
    match client.begin_chat_close(receipt, session) {
        Ok(()) => CloseHandoff::Accepted,
        Err(error) if daemon_leaves(&error) => CloseHandoff::Unreachable(error.reason()),
        Err(
            error @ ControlError::Remote {
                retryable: true, ..
            },
        ) => CloseHandoff::Unreachable(error.reason()),
        Err(error @ ControlError::Remote { .. }) => CloseHandoff::Refused(error.reason()),
        Err(_) => CloseHandoff::Uncertain,
    }
}

pub(super) enum SharedChatClose {
    Refused(TerminalId),
    Pending(Target),
    RemoveReturned,
    Saved,
}

/// What a conversation kept running while its computer was away records as
/// its refusal. It is never shown, but says what happened to a build that
/// doesn't know `StoppingChat::kept_running`.
const KEPT_RUNNING: &str = "You kept it running rather than wait for its computer.";

/// Why a stop the last window never got to send wasn't made.
const NEVER_SENT: &str = "The window closed before cagents could stop it.";

/// Why a stop wasn't made of a conversation that another process runs now.
const RUNS_ELSEWHERE: &str = "What you ended was gone already, so nothing was stopped.";

/// What a parked stop that may have been sent adds while a pane reopened on
/// its conversation waits for it to settle.
const WAITING_PANE: &str = " Its reopened pane waits until then; close that pane to stop waiting.";

/// How long a stop its device didn't answer waits before trying again while
/// that device's health still says it answers.
const PARKED_RETRY: Duration = Duration::from_secs(5);
/// How many tries in a row fail before its notice says why.
const PARKED_RETRY_EXPLAINED: u32 = 3;
/// The longest such a retry waits.
const PARKED_RETRY_CAP: Duration = Duration::from_secs(60);

/// How a closed chat's stop settled.
enum CloseSettled {
    Stopped,
    Refused(String),
    /// It was asked to stop, and the window can't read whether it did, for
    /// this reason. The next window reads it again.
    Unread(String),
    /// The reader stopped waiting for the computer of a stop never sent, and
    /// left the conversation running there.
    KeptRunning,
    /// It stopped for an earlier window, and runs again as this, or may. Its
    /// closed pane is then as any other, and nothing is left of the stop.
    LeftAlone(Option<Box<chat::Session>>),
}

/// A stop being asked for is work under way, until a try goes unanswered.
fn under_way_severity(unanswered: bool) -> NoticeSeverity {
    if unanswered {
        NoticeSeverity::Warning
    } else {
        NoticeSeverity::Progress
    }
}

/// The conversation `title` as a notice names it, or `unnamed` without one.
fn named(title: &str, unnamed: &str) -> String {
    match title.trim() {
        "" => unnamed.to_owned(),
        title => format!("“{title}”"),
    }
}

/// What a reader is told when the conversation `title` they closed runs on
/// `on`, a computer that can't be reached: it isn't stopped yet, and when it
/// will be. With `asked`, the window may already have sent the stop, and
/// the computer answers whether it stopped once it is reached again. With
/// `answering`, the computer is connected and its health says it answers,
/// but it couldn't be reached, so the window keeps trying.
fn stops_when_connected(title: &str, on: &str, asked: bool, answering: bool) -> String {
    let conversation = named(title, "This chat");
    let (state, until) = if answering {
        ("didn't answer", "once that computer answers")
    } else {
        ("isn't connected", "once that computer is connected again")
    };
    if on == THIS_COMPUTER {
        // Its background service is slow, not away: there is no computer to
        // wait for, and the conversation may well be at work.
        return format!(
            "{conversation} hasn't stopped yet and may still be working. Cagents keeps trying to stop it."
        );
    }
    if asked {
        format!(
            "{conversation} is stopping on {on}, which {state}. Cagents will confirm it stopped {until}."
        )
    } else if answering {
        format!(
            "{conversation} runs on {on}, which {state}. Cagents keeps trying, and it will stop {until}."
        )
    } else {
        format!("{conversation} runs on {on}, which {state}. It will stop {until}.")
    }
}

/// Whether `current` is `closed` with nothing changed but what its provider has
/// confirmed since: the conversation's identity and how its provider is kept.
pub(super) fn only_confirms(closed: &chat::Session, current: &chat::Session) -> bool {
    if closed
        .launch
        .session_id
        .as_ref()
        .is_some_and(|id| current.launch.session_id.as_ref() != Some(id))
    {
        return false;
    }
    let mut learned = closed.clone();
    learned.launch.session_id = current.launch.session_id.clone();
    learned.learn_native_continuity_from(current);
    &learned == current
}

/// Whether two descriptors name one conversation: the same pane identity, or
/// the same provider conversation.
pub(in crate::app) fn shares_conversation(a: &chat::Session, b: &chat::Session) -> bool {
    a.id == b.id
        || (a.launch.provider == b.launch.provider
            && a.launch.session_id.is_some()
            && a.launch.session_id == b.launch.session_id)
}

/// A saved pane removal must match the conversation, even when another
/// window reuses the same chat ID for a replacement or a new draft.
pub(super) fn returned_pane_source_matches(
    source: &chat::Session,
    current: &chat::Session,
) -> bool {
    if current.is_unstarted() || source.launch.provider != current.launch.provider {
        return false;
    }
    match (&source.launch.session_id, &current.launch.session_id) {
        (Some(_), Some(_)) => crate::app::resume_ui::same_conversation(source, current),
        (Some(_), None) => false,
        (None, _) => source.id == current.id,
    }
}

impl Cagents {
    /// Saves what the provider has confirmed about the conversation of the
    /// closed pane `card`, so reopening it resumes that conversation rather
    /// than the one the card was saved with. The pane has already left its
    /// views, which hold what it was saved with, so only the closed card
    /// changes.
    pub(super) fn install_closing_identity(&mut self, card: CardId, session: &chat::Session) {
        let confirms = |state: &CardState| {
            state.id == card
                && matches!(&state.kind, CardKind::Chat(saved)
                    if saved != session && only_confirms(saved, session))
        };
        // What reopening the pane restores, recorded as it closed.
        if let Some((closed, _)) = self
            .recently_closed
            .iter_mut()
            .rev()
            .find(|(state, _)| confirms(state))
        {
            closed.kind = CardKind::Chat(session.clone());
        }
        if let Some(state) = self.card_state_mut(card)
            && confirms(state)
        {
            state.kind = CardKind::Chat(session.clone());
            self.persist();
        }
    }

    /// The endpoint a stop for `device` goes to now, or `None` while that
    /// device is away: not connected to this window or, for a device other
    /// than the primary, known not to answer. The primary is always asked,
    /// as it always was; another device is waited for rather than refused.
    fn close_endpoint_now(&self, device: DeviceKey) -> Option<DeviceEndpoint> {
        let registry = crate::device::registry();
        let endpoint = registry.resolve(device).ok()?;
        (endpoint == registry.primary() || !self.device_known_unavailable(endpoint))
            .then_some(endpoint)
    }

    /// Whether a stop for `device` waits for it when it is away: any device
    /// but the primary. This computer's daemon is never away in that sense:
    /// it is tried again, and started, until it answers (`park_unsent_stop`).
    fn waits_for_device(device: DeviceKey) -> bool {
        crate::device::registry().canonical(device) != DeviceKey::Primary
    }

    /// Stops the conversation a closed pane held, without the pane.
    pub(super) fn close_chat_in_background(
        &mut self,
        card: CardId,
        session: chat::Session,
        title: String,
        device: DeviceKey,
    ) -> Task<Message> {
        self.stop_in_background(card, session, title, device, false)
    }

    /// The chats this window closed that are still stopping.
    pub(super) fn chats_still_closing(&self) -> impl Iterator<Item = TerminalId> {
        self.chat_ui
            .background_closes
            .values()
            .map(|closing| closing.session.id)
    }

    /// [`Self::close_chat_in_background`], or with `again`, another try at a
    /// stop that was refused: that one starts the daemon when none runs,
    /// since only a daemon can end a provider that outlived the last, and
    /// says how it went.
    fn stop_in_background(
        &mut self,
        card: CardId,
        session: chat::Session,
        title: String,
        device: DeviceKey,
        again: bool,
    ) -> Task<Message> {
        self.notice_row.ask_stop(session.id);
        let asked_at = SystemTime::now();
        // The stop goes to the conversation's own `device`, recorded with it
        // so it still does once the pane is gone.
        let Some(endpoint) = self.close_endpoint_now(device) else {
            // Its device is away: the stop is saved without a
            // receipt and waits, parked, to be submitted once that device
            // answers again (`resume_stopping_chats_on`), never to another
            // device. Reopening it meanwhile waits for it, as for any stop,
            // and its notice offers to keep it running instead.
            let target = self.chat_ui.next_target(card);
            self.chat_ui.background_closes.insert(
                target,
                Closing {
                    card,
                    session: session.clone(),
                    device,
                    asked_at,
                    receipt: None,
                    claim: Claim::default(),
                    reader: ReceiptReader::default(),
                    awaiting_acceptance: false,
                    reopens: Vec::new(),
                    parked: true,
                    reported: true,
                    earlier: false,
                    checking: false,
                    retry: ParkedRetry::default(),
                },
            );
            let stopping = &mut Arc::make_mut(&mut self.durable).stopping_chats;
            stopping.retain(|stopping| stopping.session.id != session.id);
            stopping.push(StoppingChat {
                session,
                card,
                title,
                close_receipt: None,
                refused: None,
                dismissed: false,
                stopped: false,
                device: StoppingChat::recorded_device(device),
                kept_running: false,
                told_unread: false,
            });
            self.persist();
            return Task::none();
        };
        let target = self.chat_ui.next_target(card);
        let receipt = Uuid::new_v4();
        self.chat_ui.background_closes.insert(
            target,
            Closing {
                card,
                session: session.clone(),
                device,
                asked_at,
                receipt: Some(receipt),
                claim: Claim::default(),
                reader: ReceiptReader::default(),
                awaiting_acceptance: true,
                reopens: Vec::new(),
                parked: false,
                reported: again,
                earlier: false,
                checking: false,
                retry: ParkedRetry::default(),
            },
        );
        // Save the receipt before handing off. Even if the acknowledgement
        // is lost, the next window reads this receipt without issuing a stop.
        let stopping = &mut Arc::make_mut(&mut self.durable).stopping_chats;
        stopping.retain(|stopping| stopping.session.id != session.id);
        stopping.push(StoppingChat {
            session: session.clone(),
            card,
            title,
            close_receipt: Some(receipt),
            refused: None,
            dismissed: false,
            stopped: false,
            device: StoppingChat::recorded_device(device),
            kept_running: false,
            told_unread: false,
        });
        self.persist();
        let sending = if again {
            Sending::AskedAgain
        } else {
            Sending::AsItCloses
        };
        self.hand_off_close(endpoint, target, receipt, session, sending)
    }

    /// Sends the stop `target` of `session`, as `sending` says.
    fn hand_off_close(
        &self,
        endpoint: DeviceEndpoint,
        target: Target,
        receipt: Uuid,
        session: chat::Session,
        sending: Sending,
    ) -> Task<Message> {
        let flush = self.session.as_ref().map(|writer| writer.request_flush());
        // Another device that can't be reached hasn't been asked: its stop
        // waits for it. Not finding its daemon doesn't mean the conversation
        // ended there, as it does for this computer's.
        let closing = self.chat_ui.background_closes.get(&target);
        let waits = closing.is_some_and(|closing| Self::waits_for_device(closing.device));
        let claim = closing.map_or_else(Claim::default, |closing| closing.claim.clone());
        cosmic::task::future(async move {
            let handoff = close_observer(move || {
                // Once accepted, even a process crash must leave the next
                // window enough information to read the daemon's receipt.
                if let Some(flush) = flush {
                    flush?
                        .recv_timeout(Duration::from_secs(20))
                        .map_err(|error| error.to_string())??;
                }
                let reach = || {
                    if !matches!(sending, Sending::AsItCloses) {
                        crate::terminal::ensure_daemon_ready_on(
                            endpoint,
                            crate::notifications::Application::Cagents,
                        )
                        .map_err(ChatCloseConnectError::from)?;
                    }
                    let socket = endpoint
                        .socket_path()
                        .map_err(|error| ChatCloseConnectError::Refused(error.to_string()))?;
                    crate::app::channel_ui::connect_for_chat_close(&socket, &session)
                };
                let mut client = match reach() {
                    Ok(Some(client)) => client,
                    Ok(None) if waits => {
                        return Ok(CloseHandoff::Unreachable(
                            "That computer's background service isn't running.".to_owned(),
                        ));
                    }
                    Ok(None) => return Ok(CloseHandoff::AlreadyStopped),
                    // Never asked, so not refused either: this computer's
                    // daemon is tried again too, whether it doesn't run or
                    // was only slow.
                    Err(ChatCloseConnectError::Unanswered(reason)) => {
                        return Ok(CloseHandoff::Unreachable(reason));
                    }
                    Err(ChatCloseConnectError::Refused(reason)) if waits => {
                        return Ok(CloseHandoff::Unreachable(reason));
                    }
                    Err(ChatCloseConnectError::Refused(reason)) => return Err(reason),
                };
                Ok(send_stop(&mut client, receipt, session, sending, &claim))
            })
            .await
            .unwrap_or_else(CloseHandoff::Refused);
            Message::ChatUi(Action::ChatCloseAccepted(target, handoff))
        })
    }

    /// Whether the pane `card`, restoring `session`, waits for
    /// [`Self::resume_stopping_chats`] instead of attaching: its conversation
    /// is one the last window closed without hearing that it stopped, or
    /// whose stop was refused, or `card` is the closed pane a shared view put
    /// back after it stopped, which is still to go.
    pub(in crate::app) fn awaits_stop(&self, card: CardId, session: &chat::Session) -> bool {
        !self.is_saved_history_reader(card, session)
            && (self.pending_pane_removal(card, session)
                || self.durable.stopping_chats.iter().any(|stopping| {
                    returned_pane_source_matches(&stopping.session, session)
                        && !self.heard_stopped(stopping.session.id)
                        && (!stopping.stopped || stopping.card == card)
                }))
    }

    /// Whether this window heard the conversation `id` stop. Its stop stays
    /// saved only while the closed pane a shared view kept is still to go.
    fn heard_stopped(&self, id: TerminalId) -> bool {
        self.chat_ui
            .stopped_closes
            .values()
            .any(|stopped| stopped.id == id)
    }

    /// Whether the stop of the conversation the held chat `card` restores,
    /// `session`, no longer keeps it from going back to that conversation:
    /// there is none still to settle, or the daemon refused it, leaving the
    /// conversation running for the pane to attach to.
    pub(in crate::app) fn held_chat_stop_settled(
        &self,
        card: CardId,
        session: &chat::Session,
    ) -> bool {
        // Decided as `restore_released_held_chat` routes it: a refused stop
        // goes back to what runs, which waits for the workspace write.
        if self.refused_close_of(session).is_some() {
            !self.pending_pane_removal(card, session)
                && !self.workspace_write_held()
                && !self.background_reopen_is_held(card)
                // Another stop of it, not refused, still decides whether it runs.
                && !self.durable.stopping_chats.iter().any(|stopping| {
                    stopping.refused.is_none()
                        && returned_pane_source_matches(&stopping.session, session)
                        && !self.heard_stopped(stopping.session.id)
                        && (!stopping.stopped || stopping.card == card)
                })
        } else {
            !self.awaits_stop(card, session)
        }
    }

    /// Takes the released held chat `card`, which shows nothing now, back to
    /// its conversation `session`: to what still runs, saying why, when its
    /// stop was refused, as an admitted pane goes back to it.
    pub(in crate::app) fn restore_released_held_chat(
        &mut self,
        card: CardId,
        session: chat::Session,
    ) -> Task<Message> {
        match self.refused_close_of(&session) {
            Some(id) => self.restore_refused_in_place(card, id),
            None => self.open_chat(card, session, chat::Intent::Restore),
        }
    }

    /// Reads outstanding receipts and puts back refusals already presented
    /// by the last window. A stop it never sent is the person's to ask for
    /// again. A pane that reopened one before that window closed waits for
    /// the answer, as it did then, or goes back to the conversation still
    /// running. A closed pane a shared view put back after its conversation
    /// stopped goes, unless that runs again by now or nobody can say.
    pub(in crate::app) fn resume_stopping_chats(&mut self) -> Task<Message> {
        self.chat_ui.stops_resumed = true;
        self.hand_back_unsent_stops();
        self.take_unread_outcomes();
        let mut tasks = Vec::new();
        let pending_panes = self.durable.pending_chat_pane_removals.clone();
        for (&card, session) in &pending_panes {
            let task = if self
                .chat_return_session(card)
                .is_some_and(|current| !returned_pane_source_matches(session, &current))
            {
                self.keep_reused_return(card)
            } else {
                self.take_away_returned_close(card, session)
            };
            tasks.push(task);
        }
        tasks.extend(self.resume_stops(None));
        tasks.push(self.hide_returned_closes());
        tasks.push(self.acknowledge_saved_chat_closes());
        Task::batch(tasks)
    }

    /// Turns each stop the last window never got to send, to this computer or
    /// another, into one that couldn't be made, whose notice offers to stop
    /// the chat or open it. The person may have long forgotten it, and what
    /// they did with the chat since isn't known, so it doesn't go by itself.
    fn hand_back_unsent_stops(&mut self) {
        let asked = &self.chat_ui.background_closes;
        let unsent = |stopping: &StoppingChat| {
            stopping.close_receipt.is_none()
                && stopping.refused.is_none()
                && !stopping.stopped
                && !asked
                    .values()
                    .any(|closing| closing.session.id == stopping.session.id)
        };
        if !self.durable.stopping_chats.iter().any(unsent) {
            return;
        }
        for stopping in &mut Arc::make_mut(&mut self.durable).stopping_chats {
            if unsent(stopping) {
                stopping.refused = Some(NEVER_SENT.to_owned());
                stopping.dismissed = false;
            }
        }
        self.persist();
    }

    /// Makes each stop whose outcome the last window couldn't read one to be
    /// read again, as what was in the way may be gone. It stays saved that
    /// the person was told, for a window that closes before the answer.
    fn take_unread_outcomes(&mut self) {
        let unread = |stopping: &StoppingChat| {
            stopping.refused.is_some() && stopping.close_receipt.is_some()
        };
        if !self.durable.stopping_chats.iter().any(unread) {
            return;
        }
        for stopping in &mut Arc::make_mut(&mut self.durable).stopping_chats {
            if unread(stopping) {
                stopping.refused = None;
                stopping.told_unread = true;
            }
        }
    }

    /// Resumes the saved stops and pending close acknowledgements of
    /// conversations on `device`, which answers again: each stop this window
    /// asked for is submitted or its receipt read there, and each pending acknowledgement is sent
    /// there. A stop already being resumed is left to finish, one whose
    /// receipt waited for the device is read now, and a refused one, or one
    /// already heard to stop, is not asked again. Until the window has
    /// resumed its saved stops at launch (`resume_stopping_chats`), which
    /// asks every connected device, a device answering asks nothing.
    pub(in crate::app) fn resume_stopping_chats_on(&mut self, device: DeviceKey) -> Task<Message> {
        if !self.chat_ui.stops_resumed {
            return Task::none();
        }
        let device = crate::device::registry().canonical(device);
        let mut tasks = self.resume_stops(Some(device));
        tasks.push(self.acknowledge_saved_chat_closes_on(device, true));
        Task::batch(tasks)
    }

    /// Submits or reads the stop `target` parked while its device was away,
    /// if that device is connected now.
    pub(super) fn resume_parked_stop(&mut self, target: Target) -> Task<Message> {
        // This resume overtakes any retry still due, so one chain runs.
        if let Some(closing) = self.chat_ui.background_closes.get_mut(&target) {
            closing.retry.overtake();
        }
        let Some(closing) = self
            .chat_ui
            .background_closes
            .get(&target)
            .filter(|closing| closing.parked)
        else {
            return Task::none();
        };
        let Some(endpoint) = self.close_endpoint_now(closing.device) else {
            return Task::none();
        };
        if closing.checking {
            // It stopped, so nothing is sent: only the question is asked.
            return self.settle_earlier_stop(target);
        }
        if let Some(receipt) = closing.receipt {
            let closing = self.chat_ui.background_closes.get_mut(&target).unwrap();
            closing.parked = false;
            return closing.read_receipt(endpoint, target, receipt, true, Duration::ZERO);
        }
        // Saved without a receipt: submitted now, its receipt saved first,
        // as at launch.
        let session = closing.session.clone();
        let receipt = Uuid::new_v4();
        if let Some(saved) = Arc::make_mut(&mut self.durable)
            .stopping_chats
            .iter_mut()
            .find(|saved| saved.session.id == session.id)
        {
            saved.close_receipt = Some(receipt);
        }
        self.persist();
        let closing = self.chat_ui.background_closes.get_mut(&target).unwrap();
        closing.parked = false;
        closing.receipt = Some(receipt);
        closing.awaiting_acceptance = true;
        let sending = Sending::Kept(closing.asked_at);
        self.hand_off_close(endpoint, target, receipt, session, sending)
    }

    /// Resumes the saved stops, of every device or only of `only`. One whose
    /// device isn't connected is parked, its receipt unread, until it answers.
    fn resume_stops(&mut self, only: Option<DeviceKey>) -> Vec<Task<Message>> {
        let mut tasks = Vec::new();
        let pending_panes = self.durable.pending_chat_pane_removals.clone();
        let registry = crate::device::registry();
        for stopping in self.durable.stopping_chats.clone() {
            // A stop heard to have ended needs no daemon, so launch settled
            // it, unless its computer has yet to say whether it runs again.
            let needs_daemon = !stopping.stopped || stopping.close_receipt.is_some();
            let checking = || {
                self.chat_ui
                    .background_closes
                    .values()
                    .any(|closing| closing.checking && closing.session.id == stopping.session.id)
            };
            if only.is_some_and(|device| {
                stopping.refused.is_some()
                    || !(needs_daemon || checking())
                    || registry.canonical(stopping.device_key()) != device
            }) {
                continue;
            }
            let id = stopping.session.id;
            let reopened: Vec<_> = self
                .durable
                .cards
                .iter()
                .filter(|state| {
                    state.existence.is_open()
                        && matches!(&state.kind, CardKind::Chat(session)
                            if !self.is_saved_history_reader(state.id, session)
                                && returned_pane_source_matches(&stopping.session, session))
                })
                .map(|state| state.id)
                .filter(|card| self.awaits_attachment(*card))
                // Once stopped, only the closed pane itself is held.
                .filter(|card| {
                    (!stopping.stopped || *card == stopping.card)
                        && !pending_panes.contains_key(card)
                })
                .collect();
            // A refused stop's conversation still runs: a pane the view holds
            // goes back to it once admitted, as `attach_shared_chat` does.
            if stopping.refused.is_some() {
                if !stopping.kept_running {
                    self.chat_ui.close_refused.insert(id);
                }
                if self.workspace_write_held() {
                    let waiters = reopened
                        .into_iter()
                        .filter_map(|card| {
                            self.chat_return_session(card)
                                .map(|session| (card, session))
                        })
                        .collect();
                    self.hold_background_reopens(
                        BackgroundReopen::SavedRefusal(stopping.session),
                        waiters,
                    );
                } else {
                    tasks.push(self.resume_saved_refusal(id, reopened));
                }
                continue;
            }
            let asked = self
                .chat_ui
                .background_closes
                .iter()
                .find(|(_, closing)| closing.session.id == id)
                .map(|(target, _)| *target);
            if let Some(target) = asked {
                // One parked while its device was away goes on if it answers.
                tasks.push(self.resume_parked_stop(target));
                continue;
            }
            // One without a receipt was handed back at launch, or is this
            // window's own, above.
            if needs_daemon && stopping.close_receipt.is_none() {
                continue;
            }
            let device = registry.canonical(stopping.device_key());
            let endpoint = self.close_endpoint_now(device);
            // Its device is away: the stop waits for it, holding what
            // reopens it, as one this window closed does.
            let parked = needs_daemon && endpoint.is_none();
            let target = self.chat_ui.next_target(stopping.card);
            let mut reopens = reopened;
            // The closed pane itself, restored from its view and showing its
            // saved text until the view admits it, is held with the stop too.
            if !pending_panes.contains_key(&stopping.card)
                && self.chat_awaiting_admission(stopping.card)
                && self
                    .chat_return_session(stopping.card)
                    .is_some_and(|session| {
                        returned_pane_source_matches(&stopping.session, &session)
                    })
            {
                reopens.push(stopping.card);
            }
            // The closed pane itself, kept by a shared view, stays out of
            // sight from the start, as it did in the window that closed it.
            if reopens.contains(&stopping.card) {
                self.chat_ui.hidden_returns.insert(stopping.card);
            }
            let receipt = stopping.close_receipt;
            self.chat_ui.background_closes.insert(
                target,
                Closing {
                    card: stopping.card,
                    session: stopping.session,
                    device,
                    // Only a stop still to be sent asks when, and this one's
                    // receipt says it was.
                    asked_at: SystemTime::now(),
                    receipt,
                    claim: Claim::default(),
                    reader: ReceiptReader::default(),
                    awaiting_acceptance: false,
                    reopens,
                    parked,
                    reported: parked,
                    earlier: true,
                    checking: false,
                    retry: ParkedRetry::default(),
                },
            );
            if parked {
                continue;
            }
            tasks.push(match (receipt, endpoint) {
                (Some(receipt), Some(endpoint)) => self.chat_ui.background_closes[&target]
                    .read_receipt(endpoint, target, receipt, true, Duration::ZERO),
                _ => self.settle_earlier_stop(target),
            });
        }
        tasks
    }

    /// Reads `target`'s close receipt on its conversation's device. While
    /// that device isn't connected the close waits, its receipt kept saved
    /// and the panes that reopened it still held, and is read again when the
    /// device answers (`resume_stopping_chats_on`).
    fn read_close_receipt(
        &mut self,
        target: Target,
        receipt: Uuid,
        ensure_ready: bool,
        delay: Duration,
    ) -> Task<Message> {
        let Some(closing) = self.chat_ui.background_closes.get_mut(&target) else {
            return Task::none();
        };
        match crate::device::registry().resolve(closing.device) {
            Ok(endpoint) => closing.read_receipt(endpoint, target, receipt, ensure_ready, delay),
            Err(_) => {
                drop(closing.reader.take());
                closing.park();
                Task::none()
            }
        }
    }

    fn resume_saved_refusal(&mut self, id: TerminalId, reopened: Vec<CardId>) -> Task<Message> {
        let mut tasks = Vec::new();
        let mut cards = reopened.into_iter();
        if let Some(card) = cards.next() {
            tasks.push(self.attach_to_refused_close(card, id));
        }
        for card in cards {
            if let Some(session) = self.chat_return_session(card) {
                tasks.push(self.open_chat(card, session, chat::Intent::Restore));
            }
        }
        Task::batch(tasks)
    }

    fn hold_background_reopens(
        &mut self,
        continuation: BackgroundReopen,
        waiters: Vec<(CardId, chat::Session)>,
    ) {
        if !waiters.is_empty() {
            self.chat_ui
                .held_background_reopens
                .push(HeldBackgroundReopen {
                    registry: self.workspace_model.identity,
                    continuation,
                    waiters,
                });
        }
    }

    pub(super) fn background_close_accepted(
        &mut self,
        target: Target,
        handoff: CloseHandoff,
    ) -> Task<Message> {
        let Some(closing) = self.chat_ui.background_closes.get_mut(&target) else {
            return Task::none();
        };
        closing.awaiting_acceptance = false;
        let receipt = closing.receipt.expect("submitted close has a receipt");
        match handoff {
            CloseHandoff::AlreadyStopped => return self.background_close_finished(target, Ok(())),
            CloseHandoff::Refused(reason) => {
                return self.background_close_finished(target, Err(reason));
            }
            CloseHandoff::Unreachable(reason) => {
                tracing::debug!(%reason, "a closed chat's device didn't answer its stop");
                closing.retry.reason = reason;
                return self.park_unsent_stop(target);
            }
            CloseHandoff::RunsElsewhere(running) => {
                return self.leave_running_elsewhere(target, *running);
            }
            CloseHandoff::Accepted | CloseHandoff::Uncertain => {}
        }
        // Reached: the next failure to reach it starts from the shortest wait.
        if let Some(closing) = self.chat_ui.background_closes.get_mut(&target) {
            closing.retry.failures = 0;
        }
        if self.window_exit.exit.is_some() {
            return self.finish_close_handoffs_for_exit();
        }
        self.read_close_receipt(target, receipt, false, Duration::ZERO)
    }

    /// Settles the stop `target`, whose conversation goes on as `running`:
    /// what the window saved of it names that from now on, so its notice, or
    /// a pane that reopened it meanwhile, opens what runs.
    fn leave_running_elsewhere(&mut self, target: Target, running: chat::Session) -> Task<Message> {
        let id = running.id;
        if self
            .durable
            .stopping_chats
            .iter()
            .any(|stopping| stopping.session.id == id)
        {
            // It was ended too, and has a stop and a notice of its own.
            return self.settle_background_close(target, CloseSettled::KeptRunning);
        }
        let Some(closing) = self.chat_ui.background_closes.get_mut(&target) else {
            return Task::none();
        };
        let closed = std::mem::replace(&mut closing.session, running.clone()).id;
        if let Some(saved) = Arc::make_mut(&mut self.durable)
            .stopping_chats
            .iter_mut()
            .find(|saved| saved.session.id == closed)
        {
            saved.session = running;
        }
        self.notice_row.ask_stop(id);
        self.settle_background_close(target, CloseSettled::Refused(RUNS_ELSEWHERE.to_owned()))
    }

    /// Parks the stop `target` its device was never asked for, as one closed
    /// while that device was away: without a receipt, to be submitted when
    /// it answers again, or kept running instead. While the device's health
    /// still says it answers, it is tried again shortly, since health may
    /// not have noticed yet, and no change of it would resume the stop.
    fn park_unsent_stop(&mut self, target: Target) -> Task<Message> {
        let Some(closing) = self.chat_ui.background_closes.get_mut(&target) else {
            return Task::none();
        };
        let id = closing.session.id;
        let device = closing.device;
        drop(closing.reader.take());
        closing.receipt = None;
        closing.claim = Claim::default();
        closing.park();
        let closed = closing.card;
        let reopens = closing.reopens.clone();
        if let Some(saved) = Arc::make_mut(&mut self.durable)
            .stopping_chats
            .iter_mut()
            .find(|saved| saved.session.id == id)
        {
            saved.close_receipt = None;
        }
        self.persist();
        if self.window_exit.exit.is_some() {
            return self.finish_close_handoffs_for_exit();
        }
        // The person reopened it while it was being asked for, so nothing
        // ends it now that it wasn't. Another computer's stop waits on, as
        // its notice says.
        if !Self::waits_for_device(device)
            && reopens.into_iter().any(|card| {
                card != closed
                    && self.reopen_awaits_stop(card)
                    && !self.reopen_awaits_stop_for_history(card)
            })
        {
            return self.settle_background_close(target, CloseSettled::KeptRunning);
        }
        self.retry_parked_stop_while_answering(target, device)
    }

    /// Tries the parked stop `target` again, backing off, while `device`'s
    /// health doesn't yet know it to be away. Once it does, its return
    /// resumes the stop instead (`resume_stopping_chats_on`).
    fn retry_parked_stop_while_answering(
        &mut self,
        target: Target,
        device: DeviceKey,
    ) -> Task<Message> {
        if self.close_endpoint_now(device).is_none() {
            return Task::none();
        }
        let Some(closing) = self.chat_ui.background_closes.get_mut(&target) else {
            return Task::none();
        };
        let (generation, delay) = closing.retry.next();
        cosmic::task::future(async move {
            tokio::time::sleep(delay).await;
            Message::ChatUi(Action::RetryParkedStop(target, generation))
        })
    }

    /// The retry `generation` of the parked stop `target` is due: it goes
    /// on unless something since overtook it.
    pub(super) fn retry_parked_stop(&mut self, target: Target, generation: u64) -> Task<Message> {
        let due = self
            .chat_ui
            .background_closes
            .get(&target)
            .is_some_and(|closing| closing.parked && closing.retry.generation == generation);
        if !due {
            return Task::none();
        }
        self.resume_parked_stop(target)
    }

    fn finish_close_handoffs_for_exit(&mut self) -> Task<Message> {
        if !self.chat_ui.close_handoffs_pending() {
            return self.advance_exit(|exit| exit.chats_closed = true);
        }
        Task::none()
    }

    pub(super) fn background_close_outcome(
        &mut self,
        target: Target,
        receipt: Uuid,
        outcome: Result<ChatCloseOutcome, ChatCloseConnectError>,
    ) -> Task<Message> {
        let Some(closing) = self
            .chat_ui
            .background_closes
            .get(&target)
            .filter(|closing| closing.receipt == Some(receipt))
        else {
            return Task::none();
        };
        let device = closing.device;
        let id = closing.session.id;
        let earlier = closing.earlier;
        let reader = closing.reader.clone();
        if outcome.is_ok()
            && let Some(closing) = self.chat_ui.background_closes.get_mut(&target)
        {
            // Read: the next failure starts from the shortest wait.
            closing.retry.failures = 0;
        }

        let result = match outcome {
            Ok(ChatCloseOutcome::Finished(result)) => result,
            Ok(ChatCloseOutcome::Missing) => {
                return self.background_close_finished(
                    target,
                    Err(
                        "Cagents' background service has no record of being asked to stop it."
                            .into(),
                    ),
                );
            }
            Ok(ChatCloseOutcome::Pending) => {
                return if self.window_exit.exit.is_none() {
                    self.read_close_receipt(target, receipt, false, Duration::ZERO)
                } else {
                    drop(reader.take());
                    Task::none()
                };
            }
            // It would answer the same every time, so the person hears that the
            // chat may still run rather than nothing. Its receipt stays saved,
            // for the next window to read once that is put right.
            Err(ChatCloseConnectError::Refused(reason)) => {
                drop(reader.take());
                return self.settle_background_close(target, CloseSettled::Unread(reason));
            }
            Err(ChatCloseConnectError::Unanswered(error)) => {
                tracing::warn!(%error, "could not read the outcome of a closed chat");
                if let Some(closing) = self.chat_ui.background_closes.get_mut(&target) {
                    closing.retry.reason = error;
                }
                if self.window_exit.exit.is_some() {
                    return Task::none();
                }
                // Another device known not to answer is read again when it
                // does, rather than every few seconds meanwhile.
                if Self::waits_for_device(device) && self.close_endpoint_now(device).is_none() {
                    drop(reader.take());
                    if let Some(closing) = self.chat_ui.background_closes.get_mut(&target) {
                        closing.park();
                    }
                    return Task::none();
                }
                // Another device that answers by its health is read again
                // backing off; the primary every few seconds, as before.
                let delay = if Self::waits_for_device(device) {
                    self.chat_ui
                        .background_closes
                        .get_mut(&target)
                        .map_or(PARKED_RETRY, |closing| closing.retry.next().1)
                } else {
                    PARKED_RETRY
                };
                return self.read_close_receipt(target, receipt, true, delay);
            }
        };
        // The acknowledgement and the applied outcome must enter the same
        // snapshot, including when applying the outcome removes the stop.
        let device = crate::device::registry().canonical(device);
        Arc::make_mut(&mut self.durable)
            .pending_chat_close_acknowledgements
            .insert(receipt, device);
        let apply = if earlier && result.is_ok() {
            // What was read is saved with its acknowledgement, so a window
            // that closes before it knows whether the chat runs again asks
            // only that at its next launch.
            if let Some(stopping) = Arc::make_mut(&mut self.durable)
                .stopping_chats
                .iter_mut()
                .find(|stopping| stopping.session.id == id)
            {
                stopping.stopped = true;
                stopping.close_receipt = None;
            }
            self.persist();
            self.settle_earlier_stop(target)
        } else {
            self.background_close_finished(target, result)
        };
        Task::batch([apply, self.acknowledge_saved_chat_closes()])
    }

    /// Settles the stop `target`, which ended its conversation after an
    /// earlier window asked for it. A shared view can have kept the closed
    /// pane, and the conversation been resumed there since, so the service is
    /// asked what it runs before that pane is taken away. With another pane
    /// of it open here, taking the closed one away leaves nothing without a
    /// pane. Another computer that is away is asked once it answers.
    fn settle_earlier_stop(&mut self, target: Target) -> Task<Message> {
        let Some(closing) = self.chat_ui.background_closes.get_mut(&target) else {
            return Task::none();
        };
        closing.checking = true;
        closing.parked = false;
        let closing = &self.chat_ui.background_closes[&target];
        let card = closing.card;
        let returned = self
            .chat_return_session(card)
            .filter(|session| returned_pane_source_matches(&closing.session, session));
        let held = std::iter::once(closing.session.clone())
            .chain(returned)
            .collect::<Vec<_>>();
        if self.open_in_another_pane(card, &held) {
            return self.background_close_finished(target, Ok(()));
        }
        let waits = Self::waits_for_device(closing.device);
        let Some(endpoint) = self.close_endpoint_now(closing.device) else {
            let answer = if waits {
                RunsAgain::Unanswered(String::new())
            } else {
                RunsAgain::Unknown
            };
            return self.earlier_stop_checked(target, answer);
        };
        cosmic::task::future(async move {
            let running = close_observer(move || {
                let connected =
                    connect_ready_daemon_at(endpoint, crate::notifications::Application::Cagents)
                        .map_err(ChatCloseConnectError::from);
                Ok(match connected {
                    Ok(ReadyDaemon { mut client, .. }) => client
                        .still_runs(&held)
                        .map_err(ChatCloseConnectError::from),
                    // Another computer that can't be reached is waited for.
                    Err(ChatCloseConnectError::Refused(reason)) if waits => {
                        Err(ChatCloseConnectError::Unanswered(reason))
                    }
                    Err(error) => Err(error),
                })
            })
            .await
            .unwrap_or_else(|error| Err(ChatCloseConnectError::Unanswered(error)));
            let answer = match running {
                Ok(StillRuns::As(chat)) => RunsAgain::Yes(Some(chat)),
                Ok(StillRuns::WithoutConsole) => RunsAgain::Yes(None),
                Ok(StillRuns::No) => RunsAgain::No,
                Err(error) => {
                    tracing::warn!(?error, "could not tell whether a stopped chat runs again");
                    match error {
                        ChatCloseConnectError::Unanswered(reason) if waits => {
                            RunsAgain::Unanswered(reason)
                        }
                        _ => RunsAgain::Unknown,
                    }
                }
            };
            Message::ChatUi(Action::EarlierStopChecked(target, answer))
        })
    }

    /// Whether a pane other than `card` shows one of `held` here.
    fn open_in_another_pane(&self, card: CardId, held: &[chat::Session]) -> bool {
        self.durable.cards.iter().any(|state| {
            state.id != card
                && state.existence.is_open()
                && !self.shared_views.quarantined.contains(&state.id)
                && !self.chat_ui.hidden_returns.contains(&state.id)
                && matches!(&state.kind, CardKind::Chat(session)
                    if !self.is_saved_history_reader(state.id, session)
                        && held.iter().any(|held| shares_conversation(held, session)))
        })
    }

    /// Whether the conversation of the stop `target` runs again. Its pane
    /// goes only when it is known not to, and stays out of sight while its
    /// computer has yet to say.
    pub(super) fn earlier_stop_checked(
        &mut self,
        target: Target,
        answer: RunsAgain,
    ) -> Task<Message> {
        let settled = match answer {
            RunsAgain::No => CloseSettled::Stopped,
            RunsAgain::Yes(chat) => CloseSettled::LeftAlone(chat),
            RunsAgain::Unknown => CloseSettled::LeftAlone(None),
            RunsAgain::Unanswered(reason) => {
                let Some(closing) = self.chat_ui.background_closes.get_mut(&target) else {
                    return Task::none();
                };
                closing.parked = true;
                closing.retry.reason = reason;
                let device = closing.device;
                // It stays saved, for the next window to ask.
                return if self.window_exit.exit.is_some() {
                    Task::none()
                } else {
                    self.retry_parked_stop_while_answering(target, device)
                };
            }
        };
        self.settle_background_close(target, settled)
    }

    pub(in crate::app) fn chat_close_acknowledgement_save_ready(&self) -> bool {
        self.save_health.as_ref().is_none_or(|health| {
            matches!(
                health.health,
                SessionSaveHealth::Healthy | SessionSaveHealth::Recovered { .. }
            ) && !health.window_state_refused()
        })
    }

    pub(in crate::app) fn acknowledge_saved_chat_closes(&mut self) -> Task<Message> {
        if self.durable.pending_chat_close_acknowledgements.is_empty()
            || self.window_exit.exit.is_some()
            || !self.chat_close_acknowledgement_save_ready()
            || self.session.is_none()
        {
            return Task::none();
        }
        let registry = crate::device::registry();
        let mut devices = Vec::new();
        for (_, device) in self.durable.pending_chat_close_acknowledgements.iter() {
            let canonical = registry.canonical(device);
            if !devices.contains(&canonical) {
                devices.push(canonical);
            }
        }
        devices.sort_by_key(|device| *device != DeviceKey::Primary);
        let tasks: Vec<_> = devices
            .into_iter()
            .map(|device| self.acknowledge_saved_chat_closes_on(device, false))
            .collect();
        match tasks.len() {
            0 => Task::none(),
            1 => tasks.into_iter().next().unwrap(),
            _ => Task::batch(tasks),
        }
    }

    fn acknowledge_saved_chat_closes_on(
        &mut self,
        device: DeviceKey,
        overtake_retry: bool,
    ) -> Task<Message> {
        if self.window_exit.exit.is_some() || !self.chat_close_acknowledgement_save_ready() {
            return Task::none();
        }
        let registry = crate::device::registry();
        let device = registry.canonical(device);
        let receipts: BTreeSet<Uuid> = self
            .durable
            .pending_chat_close_acknowledgements
            .iter()
            .filter_map(|(receipt, recorded)| {
                (registry.canonical(recorded) == device).then_some(receipt)
            })
            .collect();
        if receipts.is_empty() {
            return Task::none();
        }
        if let Some(state) = self
            .chat_ui
            .chat_close_acknowledgements_pending
            .get_mut(&device)
        {
            if state.in_flight {
                if overtake_retry {
                    state.resume_requested = true;
                }
                return Task::none();
            }
            if state.retry_generation.is_some() && !overtake_retry {
                return Task::none();
            }
        }
        let Some(endpoint) = self.close_endpoint_now(device) else {
            return Task::none();
        };
        let Some(writer) = &self.session else {
            return Task::none();
        };
        let flush = writer.request_flush();
        let state = self
            .chat_ui
            .chat_close_acknowledgements_pending
            .entry(device)
            .or_default();
        state.in_flight = true;
        state.retry_generation = None;
        state.resume_requested = false;
        cosmic::task::future(async move {
            let attempted = receipts.clone();
            let result = close_observer(move || {
                flush?
                    .recv_timeout(Duration::from_secs(20))
                    .map_err(|error| error.to_string())??;
                let releasable = crate::persistence::releasable_chat_close_receipts(receipts)
                    .map_err(|error| error.to_string())?;
                if releasable.is_empty() {
                    // Another window still needs the answer. When it applies
                    // the close, it can acknowledge the same receipt.
                    return Ok((Vec::new(), false));
                }
                let count = releasable.len();
                let socket = endpoint.socket_path().map_err(|error| error.to_string())?;
                let mut client =
                    ControlClient::connect(&socket).map_err(|error| error.to_string())?;
                let mut acknowledged = Vec::new();
                for receipt in releasable {
                    match client.acknowledge_chat_close(receipt) {
                        Ok(()) => acknowledged.push(receipt),
                        Err(error) => {
                            tracing::warn!(%receipt, %error, "could not acknowledge the saved chat close outcome");
                            if !matches!(error, ControlError::Remote { .. }) {
                                break;
                            }
                        }
                    }
                }
                let retry = acknowledged.len() != count;
                Ok((acknowledged, retry))
            })
            .await;
            let (acknowledged, retry) = result.unwrap_or_else(|error| {
                tracing::warn!(%error, "could not acknowledge saved chat close outcomes");
                (Vec::new(), true)
            });
            Message::ChatUi(Action::ChatCloseAcknowledgementsFinished {
                device,
                attempted,
                acknowledged,
                retry,
            })
        })
    }

    pub(super) fn chat_close_acknowledgements_finished(
        &mut self,
        device: DeviceKey,
        attempted: BTreeSet<Uuid>,
        acknowledged: Vec<Uuid>,
        retry: bool,
    ) -> Task<Message> {
        let registry = crate::device::registry();
        let canonical = registry.canonical(device);
        if !acknowledged.is_empty() {
            let pending = &mut Arc::make_mut(&mut self.durable).pending_chat_close_acknowledgements;
            for receipt in acknowledged {
                pending.remove(&receipt);
            }
            self.save_snapshot();
        }
        let mut state = self
            .chat_ui
            .chat_close_acknowledgements_pending
            .remove(&device)
            .or_else(|| {
                self.chat_ui
                    .chat_close_acknowledgements_pending
                    .remove(&canonical)
            })
            .unwrap_or_default();
        state.in_flight = false;
        let resume_requested = std::mem::take(&mut state.resume_requested);
        if !retry {
            state.failures = 0;
        }
        let remaining_for_device: Vec<Uuid> = self
            .durable
            .pending_chat_close_acknowledgements
            .iter()
            .filter_map(|(receipt, recorded)| {
                (registry.canonical(recorded) == canonical).then_some(receipt)
            })
            .collect();
        if remaining_for_device.is_empty() || self.window_exit.exit.is_some() {
            return Task::none();
        }
        if retry {
            if resume_requested {
                self.chat_ui
                    .chat_close_acknowledgements_pending
                    .insert(canonical, state);
                let task = self.acknowledge_saved_chat_closes_on(canonical, true);
                self.prune_idle_close_acknowledgement_state(canonical);
                return task;
            }
            // Another device known to be away waits until it answers again
            // (`resume_stopping_chats_on`) rather than retrying on a timer.
            if Self::waits_for_device(canonical) && self.close_endpoint_now(canonical).is_none() {
                return Task::none();
            }
            let delay = state.next_backoff();
            self.chat_ui.chat_close_acknowledgement_generation = self
                .chat_ui
                .chat_close_acknowledgement_generation
                .wrapping_add(1);
            let generation = self.chat_ui.chat_close_acknowledgement_generation;
            state.retry_generation = Some(generation);
            self.chat_ui
                .chat_close_acknowledgements_pending
                .insert(canonical, state);
            return cosmic::task::future(async move {
                tokio::time::sleep(delay).await;
                Message::ChatUi(Action::RetryChatCloseAcknowledgements(
                    canonical, generation,
                ))
            });
        }
        if remaining_for_device
            .iter()
            .any(|receipt| !attempted.contains(receipt))
        {
            return self.acknowledge_saved_chat_closes_on(canonical, false);
        }
        Task::none()
    }

    fn prune_idle_close_acknowledgement_state(&mut self, device: DeviceKey) {
        if self
            .chat_ui
            .chat_close_acknowledgements_pending
            .get(&device)
            .is_some_and(|state| !state.in_flight && state.retry_generation.is_none())
        {
            self.chat_ui
                .chat_close_acknowledgements_pending
                .remove(&device);
        }
    }

    pub(super) fn retry_chat_close_acknowledgements(
        &mut self,
        device: DeviceKey,
        generation: u64,
    ) -> Task<Message> {
        let canonical = crate::device::registry().canonical(device);
        let key = if self
            .chat_ui
            .chat_close_acknowledgements_pending
            .contains_key(&canonical)
        {
            canonical
        } else {
            device
        };
        let due = self
            .chat_ui
            .chat_close_acknowledgements_pending
            .get_mut(&key)
            .is_some_and(|state| {
                if !state.in_flight && state.retry_generation == Some(generation) {
                    state.retry_generation = None;
                    true
                } else {
                    false
                }
            });
        if !due {
            return Task::none();
        }
        if key != canonical
            && let Some(state) = self
                .chat_ui
                .chat_close_acknowledgements_pending
                .remove(&key)
        {
            self.chat_ui
                .chat_close_acknowledgements_pending
                .insert(canonical, state);
        }
        let task = self.acknowledge_saved_chat_closes_on(canonical, false);
        self.prune_idle_close_acknowledgement_state(canonical);
        task
    }

    /// The daemon's answer to a background close.
    pub(super) fn background_close_finished(
        &mut self,
        target: Target,
        result: Result<(), String>,
    ) -> Task<Message> {
        self.settle_background_close(
            target,
            result.map_or_else(CloseSettled::Refused, |()| CloseSettled::Stopped),
        )
    }

    fn settle_background_close(&mut self, target: Target, settled: CloseSettled) -> Task<Message> {
        let Some(mut closing) = self.chat_ui.background_closes.remove(&target) else {
            return Task::none();
        };
        let id = closing.session.id;
        if closing.reported && matches!(settled, CloseSettled::Stopped) {
            let title = self
                .durable
                .stopping_chats
                .iter()
                .find(|stopping| stopping.session.id == id)
                .map_or("", |stopping| stopping.title.as_str());
            self.status = Some(TransientNotice::success(
                Raised::Asked,
                format!("Stopped {}.", named(title, "the chat")),
            ));
        }
        // A shared view put the closed pane back while its conversation
        // stopped. Its stop stays saved until the pane is gone, so a window
        // that closes first still takes the pane away at its next launch,
        // rather than restoring a closed chat.
        let returned = self.returned_with(&closing);
        let still_runs = !matches!(settled, CloseSettled::Stopped);
        let unread = matches!(settled, CloseSettled::Unread(_));
        let fenced_gives_way = still_runs
            && returned
            && !matches!(settled, CloseSettled::LeftAlone(_))
            && self.shared_views.quarantined.contains(&closing.card);
        let durable = Arc::make_mut(&mut self.durable);
        if let Some(stopping) = durable
            .stopping_chats
            .iter_mut()
            .find(|saved| saved.session.id == id)
            .filter(|_| !unread)
        {
            stopping.close_receipt = None;
        }
        match settled {
            CloseSettled::Stopped => {
                self.chat_ui.close_refused.remove(&id);
                self.chat_ui
                    .stopped_closes
                    .insert(closing.card, closing.session.clone());
                if returned {
                    durable
                        .stopping_chats
                        .iter_mut()
                        .filter(|stopping| stopping.session.id == id)
                        .for_each(|stopping| stopping.stopped = true);
                } else {
                    durable
                        .stopping_chats
                        .retain(|stopping| stopping.session.id != id);
                }
            }
            CloseSettled::Refused(reason) | CloseSettled::Unread(reason) => {
                tracing::warn!(%reason, "a closed chat isn't known to have stopped");
                self.chat_ui.close_refused.insert(id);
                if let Some(stopping) = durable
                    .stopping_chats
                    .iter_mut()
                    .find(|stopping| stopping.session.id == id)
                {
                    stopping.refused = Some(reason);
                    // This is news even after the wait for it was dismissed,
                    // unless an earlier window told the same.
                    stopping.dismissed &= unread && stopping.told_unread;
                }
            }
            CloseSettled::KeptRunning => {
                // Nothing was sent and nothing failed: the conversation
                // carries on, kept as a refusal already dismissed, which
                // nothing resumes or reports. A reopen by any route takes it
                // and attaches to what runs, without a refusal to show.
                // Its next close is an ordinary one, which waits for its
                // computer again rather than being refused outright.
                self.chat_ui.close_refused.remove(&id);
                if let Some(stopping) = durable
                    .stopping_chats
                    .iter_mut()
                    .find(|stopping| stopping.session.id == id)
                {
                    stopping.refused = Some(KEPT_RUNNING.to_owned());
                    stopping.kept_running = true;
                    stopping.dismissed = true;
                }
            }
            CloseSettled::LeftAlone(running) => {
                self.chat_ui.close_refused.remove(&id);
                durable
                    .stopping_chats
                    .retain(|stopping| stopping.session.id != id);
                // A reopen goes to what runs, whose identity may be new.
                if let Some(running) = running {
                    closing.session = *running;
                }
            }
        }
        if fenced_gives_way {
            durable
                .pending_chat_pane_removals
                .insert(closing.card, closing.session.clone());
        }
        self.persist();
        if !still_runs {
            self.finish_worktree_close_after_stop(closing.card);
        }
        if self.window_exit.exit.is_some() {
            // Nothing reopens on the way out. A refusal heard now is saved,
            // and reported when the window next opens.
            return self.finish_close_handoffs_for_exit();
        }
        // The closed pane itself first: a refused stop puts it back on what
        // still runs, which a reopen of the conversation then goes to.
        let mut reopens = closing.reopens;
        reopens.sort_by_key(|card| *card != closing.card);
        let close = BackgroundCloseReceipt {
            card: closing.card,
            session: closing.session,
            refused: still_runs,
            returned,
            fenced_gives_way,
        };
        let mut tasks = Vec::new();
        let mut waiters = Vec::new();
        for card in reopens {
            if self.workspace_write_held() && !close.removes(card) {
                if let Some(session) = self.chat_return_session(card) {
                    waiters.push((card, session));
                }
            } else {
                tasks.push(self.continue_background_reopen(card, &close));
            }
        }
        if fenced_gives_way {
            tasks.push(self.take_away_returned_close(close.card, &close.session));
        }
        self.hold_background_reopens(BackgroundReopen::Receipt(close), waiters);
        // A restored chat held behind this stop, showing its saved draft
        // because no view lists it, restores as this window's own now that
        // the stop no longer decides what it attaches to.
        tasks.push(self.release_held_chats());
        Task::batch(tasks)
    }

    pub(in crate::app) fn resume_workspace_background_reopens(&mut self) -> Task<Message> {
        if self.workspace_write_held() || self.window_exit.exit.is_some() {
            return Task::none();
        }
        let mut tasks = Vec::new();
        for held in std::mem::take(&mut self.chat_ui.held_background_reopens) {
            let mut current = Vec::new();
            for (card, expected) in held.waiters {
                if !self
                    .card_state(card)
                    .is_some_and(|state| state.existence.is_open())
                    || self.chat_return_session(card).as_ref() != Some(&expected)
                {
                    continue;
                }
                if held.registry == self.workspace_model.identity {
                    current.push(card);
                } else if self.reopen_awaits_stop(card) {
                    tasks.push(self.fail_reopening(
                        card,
                        "Your projects changed meanwhile. Review this chat before reopening it.",
                    ));
                }
            }
            match held.continuation {
                BackgroundReopen::Receipt(close) => {
                    tasks.extend(
                        current
                            .into_iter()
                            .map(|card| self.continue_background_reopen(card, &close)),
                    );
                }
                BackgroundReopen::SavedRefusal(source) => {
                    if !self
                        .durable
                        .stopping_chats
                        .iter()
                        .any(|stopping| stopping.session == source && stopping.refused.is_some())
                    {
                        continue;
                    }
                    current.retain(|&card| self.awaits_attachment(card));
                    tasks.push(self.resume_saved_refusal(source.id, current));
                }
            }
        }
        // A held chat whose refused stop waited for the write to come back
        // goes back to its conversation now.
        tasks.push(self.release_held_chats());
        Task::batch(tasks)
    }

    fn continue_background_reopen(
        &mut self,
        card: CardId,
        close: &BackgroundCloseReceipt,
    ) -> Task<Message> {
        // A closed pane its view fences never attaches, so a refused stop
        // does not bring it back on what still runs: it goes
        // after any reopen of the conversation has gone back to that, taking
        // what the closed pane had not sent while it is still out of sight.
        // Without one, the refusal's notice stays to reopen it.
        let goes = close.removes(card);
        let show = if goes {
            Task::none()
        } else {
            self.show_returned_close(card)
        };
        if close.fenced_gives_way && card == close.card {
            return show;
        }
        if close.refused && self.reopen_awaits_stop_for_history(card) {
            // Leave the refusal with the running actor. A History waiter
            // must finish on its detached reader even if another pane holds
            // the actor or the actor's checkout is still missing.
            let history = self.reopen_once_stopped(card, Some(close.session.clone()));
            return Task::batch([show, history]);
        }
        // One its view fences is never admitted, so never attaches: the
        // reopen goes back to what still runs instead.
        if close.refused
            && close.returned
            && card != close.card
            && !self.shared_views.quarantined.contains(&close.card)
            && self.reopen_awaits_stop(card)
            && let Some(session) = self.chat_return_session(close.card)
            && shares_conversation(&session, &close.session)
        {
            return Task::batch([show, self.supersede_reopening(card, close.card, &session)]);
        }
        let id = close.session.id;
        if self.reopen_awaits_stop(card) {
            // A refused stop leaves the conversation running: the reopen
            // goes back to it, its notice going with that.
            let still_running = close.refused.then(|| {
                self.take_refusal_to_show(id).unwrap_or_else(|| {
                    // Nothing to report, as when it was kept running, but
                    // the reopen still attaches to what runs rather than
                    // start another beside it.
                    self.chat_ui.refusals_to_show.entry(id).or_insert(None);
                    close.session.clone()
                })
            });
            return Task::batch([show, self.reopen_once_stopped(card, still_running)]);
        }
        // The closed pane itself stays hidden until an admitted view can
        // remove it, or goes back to what still runs if the stop was refused.
        if card == close.card && self.chat_awaiting_admission(card) {
            return if goes && !self.awaits_admission_to_go(card) {
                Task::batch([show, self.take_away_returned_close(card, &close.session)])
            } else {
                show
            };
        }
        if !self.awaits_attachment(card) {
            return show;
        }
        // A different conversation the view put in this pane is unrelated
        // to the close. Attach the current actor without reusing that receipt.
        let session = self.chat_return_session(card);
        if let Some(session) = session.filter(|session| {
            if card == close.card {
                !returned_pane_source_matches(&close.session, session)
            } else {
                !shares_conversation(&close.session, session)
            }
        }) {
            self.forget_saved_draft_echo(card);
            return Task::batch([show, self.open_chat(card, session, chat::Intent::Restore)]);
        }
        let follow_on = match (close.refused, card == close.card) {
            (true, true) => self.restore_refused_in_place(card, id),
            (true, false) => self.attach_to_refused_close(card, id),
            (false, true) => self.take_away_returned_close(card, &close.session),
            (false, false) => self
                .chat_return_session(card)
                .map_or_else(Task::none, |session| {
                    self.open_chat(card, session, chat::Intent::Restore)
                }),
        };
        Task::batch([show, follow_on])
    }

    /// Whether a shared view put the pane `closing` closed back, still
    /// holding the conversation being stopped and waiting, unattached, for
    /// the stop to settle.
    fn returned_with(&self, closing: &Closing) -> bool {
        closing.reopens.contains(&closing.card)
            && (self.awaits_attachment(closing.card) || self.chat_awaiting_admission(closing.card))
            && self
                .chat_return_session(closing.card)
                .is_some_and(|session| returned_pane_source_matches(&closing.session, &session))
    }

    /// Whether `card` is an open chat pane that has not yet attached to
    /// anything, as a reopen held behind a stopping conversation is.
    fn awaits_attachment(&self, card: CardId) -> bool {
        !self.cards.contains_key(&card)
            && self.card_state(card).is_some_and(|state| {
                state.existence.is_open() && matches!(state.kind, CardKind::Chat(_))
            })
    }

    /// Gives up the stop of `session`'s conversation, which the person
    /// reopens before this computer's daemon was asked for it, whether it
    /// waits or is being tried again, so the reopen goes to what still runs.
    /// `None` when no such stop is left: one already sent settles first, and
    /// another computer's waits for it.
    pub(in crate::app) fn keep_running_to_reopen(
        &mut self,
        session: &chat::Session,
    ) -> Option<Task<Message>> {
        let target = self
            .chat_ui
            .background_closes
            .iter()
            .find(|(_, closing)| {
                closing.reported
                    && !Self::waits_for_device(closing.device)
                    && shares_conversation(&closing.session, session)
                    && closing.take_back()
            })
            .map(|(target, _)| *target)?;
        Some(self.settle_background_close(target, CloseSettled::KeptRunning))
    }

    /// Reopens a conversation that is still stopping: its pane is put in
    /// place now and goes on with the reopen once the stop settles. `None`
    /// when the conversation is not stopping.
    pub(in crate::app) fn reopen_while_closing(
        &mut self,
        entry: &SavedConversation,
        read_history: bool,
    ) -> Option<Task<Message>> {
        let target = self
            .chat_ui
            .background_closes
            .iter()
            .find(|(_, closing)| {
                if read_history {
                    super::super::resume_ui::same_conversation(&closing.session, &entry.session)
                } else {
                    shares_conversation(&closing.session, &entry.session)
                }
            })
            .map(|(target, _)| *target)?;
        let (card, placed) = self.reopen_after_stop(entry.clone(), read_history);
        if let Some(card) = card
            && let Some(closing) = self.chat_ui.background_closes.get_mut(&target)
        {
            closing.reopens.push(card);
            // A first try that hasn't sent it yet sends nothing then, and
            // the pane goes to what still runs (`park_unsent_stop`).
            if !read_history && !Self::waits_for_device(closing.device) {
                closing.take_back();
            }
        }
        Some(placed)
    }

    /// Whether `card` is a reopen waiting, unattached, for its conversation to
    /// stop. Nothing else may attach it meanwhile.
    pub(in crate::app) fn holds_reopen(&self, card: CardId) -> bool {
        self.reopen_awaits_stop(card)
            || self
                .chat_ui
                .background_closes
                .values()
                .any(|closing| closing.reopens.contains(&card))
            || self.background_reopen_is_held(card)
    }

    fn background_reopen_is_held(&self, card: CardId) -> bool {
        self.chat_ui
            .held_background_reopens
            .iter()
            .any(|held| held.waiters.iter().any(|(waiter, _)| *waiter == card))
    }

    /// Whether the closed chat pane `card` goes through the stop of a
    /// conversation it started: a view that brings it back is handled here,
    /// out of sight, until that stop settles and its removal follows, or on
    /// what still runs when the daemon refused to stop it. An unstarted
    /// draft has nothing to stop, so nothing here waits for it.
    pub(in crate::app) fn chat_close_returns_through_stop(&self, card: CardId) -> bool {
        let started = |session: &chat::Session| !session.is_unstarted();
        self.chat_ui.stopped_closes.get(&card).is_some_and(started)
            || self
                .chat_ui
                .background_closes
                .values()
                .any(|closing| closing.card == card && started(&closing.session))
            || self
                .durable
                .stopping_chats
                .iter()
                .any(|stopping| stopping.card == card && started(&stopping.session))
            || ((self.chat_ui.hidden_returns.contains(&card)
                || self.chat_ui.returns_to_remove.contains(&card))
                && self.card_state(card).is_some_and(
                    |state| matches!(&state.kind, CardKind::Chat(session) if started(session)),
                ))
    }

    /// Whether this window still owes a stopped pane's removal, even if the
    /// scope cannot project the returned pane yet. Match the registry's
    /// conversation, since it may have put a successor in the same card.
    pub(in crate::app) fn chat_close_can_retry_removal(
        &self,
        card: CardId,
        session: &chat::Session,
    ) -> bool {
        let matches = |closed: &chat::Session| {
            !closed.is_unstarted() && returned_pane_source_matches(closed, session)
        };
        self.pending_pane_removal(card, session)
            || self.chat_ui.stopped_closes.get(&card).is_some_and(matches)
            || self
                .chat_ui
                .background_closes
                .values()
                .any(|closing| closing.card == card && matches(&closing.session))
    }

    /// Whether the conversation the closed pane `card` showed has yet to stop:
    /// its stop is under way, or was refused and can be asked for again.
    pub(in crate::app) fn chat_close_yet_to_stop(
        &self,
        card: CardId,
        session: &chat::Session,
    ) -> bool {
        let matches = |closed: &chat::Session| {
            !closed.is_unstarted() && returned_pane_source_matches(closed, session)
        };
        self.chat_ui
            .background_closes
            .values()
            .any(|closing| closing.card == card && matches(&closing.session))
            || self.durable.stopping_chats.iter().any(|stopping| {
                stopping.card == card && !stopping.stopped && matches(&stopping.session)
            })
    }

    /// Gives up the reopen held in `card`, which is closing.
    pub(super) fn release_held_reopen(&mut self, card: CardId) {
        for closing in self.chat_ui.background_closes.values_mut() {
            closing.reopens.retain(|held| *held != card);
        }
        self.chat_ui.held_background_reopens.retain_mut(|held| {
            held.waiters.retain(|(waiter, _)| *waiter != card);
            !held.waiters.is_empty()
        });
    }

    /// Whether `session`'s conversation is stopping after its pane closed, or
    /// its stop was refused.
    pub(in crate::app) fn has_background_close(&self, session: &chat::Session) -> bool {
        self.refused_close_of(session).is_some()
            || self
                .chat_ui
                .background_closes
                .values()
                .any(|closing| shares_conversation(&closing.session, session))
    }

    /// Whether the close lifecycle owns attachment of a pane the view admits.
    pub(super) fn shared_chat_close(
        &self,
        card: CardId,
        session: &chat::Session,
    ) -> Option<SharedChatClose> {
        if let Some(source) = self.durable.pending_chat_pane_removals.get(&card) {
            return returned_pane_source_matches(source, session)
                .then_some(SharedChatClose::RemoveReturned);
        }
        if let Some(id) = self.refused_close_of(session) {
            return Some(SharedChatClose::Refused(id));
        }
        if let Some((target, _)) = self
            .chat_ui
            .background_closes
            .iter()
            .find(|(_, closing)| returned_pane_source_matches(&closing.session, session))
        {
            return Some(SharedChatClose::Pending(*target));
        }
        if self
            .chat_ui
            .stopped_closes
            .get(&card)
            .is_some_and(|stopped| returned_pane_source_matches(stopped, session))
        {
            return Some(SharedChatClose::RemoveReturned);
        }
        self.awaits_stop(card, session)
            .then_some(SharedChatClose::Saved)
    }

    /// Attaches a chat pane a shared view put in the strip. One whose
    /// conversation is still stopping waits, unattached, for the stop to
    /// settle, as a reopen does; one whose stop was refused goes back to the
    /// conversation still running, and says why. A closed pane comes back so
    /// when the view refuses its removal.
    pub(in crate::app) fn attach_shared_chat(
        &mut self,
        card: CardId,
        session: chat::Session,
    ) -> Task<Message> {
        let close = self.shared_chat_close(card, &session);
        self.attach_shared_chat_with_close(card, session, close)
    }

    pub(super) fn attach_shared_chat_with_close(
        &mut self,
        card: CardId,
        session: chat::Session,
        close: Option<SharedChatClose>,
    ) -> Task<Message> {
        match close {
            Some(SharedChatClose::Refused(id)) => self.restore_refused_in_place(card, id),
            Some(SharedChatClose::Pending(target)) => {
                let closing = self
                    .chat_ui
                    .background_closes
                    .get_mut(&target)
                    .expect("classified background close is still pending");
                if !closing.reopens.contains(&card) {
                    closing.reopens.push(card);
                }
                if closing.card == card {
                    self.chat_ui.hidden_returns.insert(card);
                }
                self.hold_returned_unsent(card);
                Task::none()
            }
            Some(SharedChatClose::RemoveReturned) => {
                // The view never heard that this pane closed. Take it away
                // now or once its view places it in the strip.
                self.hold_returned_unsent(card);
                self.take_away_returned_close(card, &session)
            }
            Some(SharedChatClose::Saved) | None => {
                // A pane that was to go now holds another conversation.
                let kept = if self.chat_ui.stopped_closes.contains_key(&card)
                    || self.durable.pending_chat_pane_removals.contains_key(&card)
                {
                    self.keep_reused_return(card)
                } else {
                    Task::none()
                };
                if close.is_some() {
                    // Startup has yet to ask again about the saved stop.
                    self.hold_returned_unsent(card);
                    if self.stopping_close_of(card).is_some() {
                        self.chat_ui.hidden_returns.insert(card);
                        return Task::batch([kept, self.hide_returned_closes()]);
                    }
                    return kept;
                }
                Task::batch([kept, self.open_chat(card, session, chat::Intent::Restore)])
            }
        }
    }

    /// Removes returned panes once their strip is ready.
    pub(in crate::app) fn remove_returned_chats(&mut self) -> Task<Message> {
        let queued = &self.chat_ui.returns_to_remove;
        if queued.is_empty() {
            return Task::none();
        }
        let fenced_offstrip = queued.iter().copied().filter(|card| {
            self.workspace.card(*card).is_none()
                && self.shared_views.quarantined.contains(card)
                && self.durable.pending_chat_pane_removals.contains_key(card)
        });
        let ready = self
            .workspace
            .order()
            .filter(|card| queued.contains(card))
            .chain(fenced_offstrip)
            .collect::<Vec<_>>();
        Task::batch(
            ready
                .into_iter()
                .map(|card| self.take_away_queued_return(card))
                .collect::<Vec<_>>(),
        )
    }

    /// Removes returned panes that were waiting for the strip to be free.
    pub(in crate::app) fn take_away_returns_after_removal(&mut self) -> (Task<Message>, bool) {
        if !self.chat_ui.returns_await_removal || self.workspace.pending_close().is_some() {
            return (Task::none(), false);
        }
        self.chat_ui.returns_await_removal = false;
        (self.remove_returned_chats(), true)
    }

    /// Takes away again a closed pane a shared view brought back after its
    /// conversation stopped, once its strip is shown, keeping it out of sight
    /// meanwhile. Its stop stays saved until then, so a window that closes
    /// first takes it away at its next launch rather than restoring it.
    fn remove_when_placed(&mut self, card: CardId, session: &chat::Session) {
        // A pane already gone has nothing left to take away.
        if !self
            .card_state(card)
            .is_some_and(|state| state.existence.is_open())
        {
            return;
        }
        self.chat_ui.returns_to_remove.insert(card);
        self.chat_ui.hidden_returns.insert(card);
        if self.pending_pane_removal(card, session) {
            return;
        }
        if let Some(stopping) = self
            .durable
            .stopping_chats
            .iter()
            .position(|stopping| stopping.session.id == session.id)
        {
            if !self.durable.stopping_chats[stopping].stopped {
                Arc::make_mut(&mut self.durable).stopping_chats[stopping].stopped = true;
                self.persist();
            }
            return;
        }
        let title = self
            .card_state(card)
            .map(|state| self.card_display_title(state).to_owned())
            .unwrap_or_default();
        let device = StoppingChat::recorded_device(self.card_device(card));
        Arc::make_mut(&mut self.durable)
            .stopping_chats
            .push(StoppingChat {
                session: session.clone(),
                card,
                title,
                close_receipt: None,
                refused: None,
                dismissed: false,
                stopped: true,
                device,
                kept_running: false,
                told_unread: false,
            });
        self.persist();
    }

    /// Removes a returned pane after its view projection finishes. A fenced
    /// pane can also close from outside the strip.
    fn take_away_returned_close(&mut self, card: CardId, session: &chat::Session) -> Task<Message> {
        if !self.shared_views.applying
            && (self.workspace.order().any(|placed| placed == card)
                || (self.shared_views.quarantined.contains(&card)
                    && self.pending_pane_removal(card, session)))
        {
            self.take_away_queued_return(card)
        } else {
            self.remove_when_placed(card, session);
            Task::none()
        }
    }

    /// Takes away a returned pane without asking to stop its conversation.
    /// If the strip is busy, the pane stays out of sight until it can close.
    fn take_away_queued_return(&mut self, card: CardId) -> Task<Message> {
        let open = |app: &Self| {
            app.card_state(card)
                .is_some_and(|state| state.existence.is_open())
        };
        // Another window put a different conversation in the pane since: it
        // stays, and so does what runs it.
        let holds_return = self.chat_return_session(card).is_some_and(|current| {
            let saved = self.durable.pending_chat_pane_removals.get(&card);
            let stopped = self.chat_ui.stopped_closes.get(&card);
            if saved.is_some() || self.shared_views.quarantined.contains(&card) {
                return saved.or(stopped).is_some_and(|source| {
                    returned_pane_source_matches(source, &current)
                        && self
                            .workspace_model
                            .views
                            .iter()
                            .flat_map(|view| &view.panes)
                            .filter(|pane| pane.id == card)
                            .all(|pane| self.fenced_close_matches_return(card, &pane.kind))
                });
            }
            stopped.is_some_and(|stopped| returned_pane_source_matches(stopped, &current))
        });
        if open(self) && !holds_return {
            return self.keep_reused_return(card);
        }
        // Only an admitted pane's removal reaches its view, so one still
        // awaiting admission waits for it out of sight.
        if self.awaits_admission_to_go(card) {
            self.chat_ui.returns_to_remove.insert(card);
            self.chat_ui.hidden_returns.insert(card);
            return Task::none();
        }
        // While another pane's removal holds the strip, it waits for that to
        // finish rather than queue a close, which would ask the daemon again
        // to stop what has stopped, and could reach a conversation reopened
        // since.
        let placed = self.workspace.order().any(|placed| placed == card);
        if open(self)
            && placed
            && self
                .workspace
                .pending_close()
                .is_some_and(|pending| pending.unmounting != card)
        {
            self.chat_ui.returns_to_remove.insert(card);
            self.chat_ui.hidden_returns.insert(card);
            self.chat_ui.returns_await_removal = true;
            return Task::none();
        }
        let task = if !open(self) {
            None
        } else if placed {
            self.remove_chat_card(card, None)
        } else if self.shared_views.quarantined.contains(&card) {
            Some(self.retire_offstrip_card(card))
        } else {
            None
        };
        if !open(self) {
            // The returned pane's removal has committed. If its view still
            // holds it, keep the local tombstone after this one retry.
            self.forget_pending_pane_removal(card);
            self.chat_ui.stopped_closes.remove(&card);
            self.chat_ui.returns_to_remove.remove(&card);
            self.chat_ui.hidden_returns.remove(&card);
            // Nothing is left for its view to admit.
            if self.durable.pending_chat_admissions.contains_key(&card) {
                Arc::make_mut(&mut self.durable)
                    .pending_chat_admissions
                    .remove(&card);
                self.persist();
            }
        } else {
            self.chat_ui.returns_to_remove.insert(card);
            self.chat_ui.hidden_returns.insert(card);
        }
        task.unwrap_or_else(Task::none)
    }

    /// Holds `card` unattached, with what it had not sent: what its runtime
    /// shows, and, for the closed pane itself, what its close kept, so a
    /// save while it is back and its next close both keep it.
    fn hold_returned_unsent(&mut self, card: CardId) {
        self.stash_unsent_chat(card);
        self.cards.remove(&card);
        self.reclaim_kept_draft(card);
    }

    /// Keeps a pane that was to go because another window has put a
    /// different conversation in it, back in sight.
    fn keep_reused_return(&mut self, card: CardId) -> Task<Message> {
        self.forget_saved_draft_echo(card);
        let draft_reclaimed = self
            .durable
            .pending_chat_pane_removals
            .get(&card)
            .or_else(|| self.chat_ui.stopped_closes.get(&card))
            .cloned()
            .is_some_and(|source| self.reclaim_reused_pane_draft(card, source));
        // Forgotten while it is still known to have stopped.
        self.forget_stop_of_removed(card);
        let removal = Arc::make_mut(&mut self.durable)
            .pending_chat_pane_removals
            .remove(&card);
        self.chat_ui.returns_to_remove.remove(&card);
        self.chat_ui.stopped_closes.remove(&card);
        if draft_reclaimed || removal.is_some() {
            self.persist();
        }
        self.show_returned_close(card)
    }

    /// The closed descriptor still identifies the owner of any saved queue
    /// even when the stop was refused or its in-memory record is gone.
    pub(in crate::app) fn reclaim_replaced_closed_chat_draft(
        &mut self,
        card: CardId,
        source: &chat::Session,
        replacement: &chat::Session,
    ) {
        if !source.is_unstarted() && !returned_pane_source_matches(source, replacement) {
            self.forget_saved_draft_echo(card);
            self.reclaim_reused_pane_draft(card, source.clone());
        }
    }

    /// Admission is already replacing the pane. Let that path save the
    /// removal together with the replacement and its draft.
    pub(super) fn release_reused_pane_removal(&mut self, card: CardId) -> Task<Message> {
        self.forget_saved_draft_echo(card);
        Arc::make_mut(&mut self.durable)
            .pending_chat_pane_removals
            .remove(&card);
        self.chat_ui.returns_to_remove.remove(&card);
        self.show_returned_close(card)
    }

    /// Forgets the stop saved for the closed pane `card` once the pane is
    /// gone, its conversation having stopped. Until then the next launch
    /// would take the pane away.
    pub(in crate::app) fn forget_stop_of_removed(&mut self, card: CardId) {
        let settled = |app: &Self, stopping: &StoppingChat| {
            stopping.card == card
                && stopping.refused.is_none()
                && app.heard_stopped(stopping.session.id)
        };
        if !self
            .durable
            .stopping_chats
            .iter()
            .any(|stopping| settled(self, stopping))
        {
            return;
        }
        let kept = self
            .durable
            .stopping_chats
            .iter()
            .filter(|stopping| !settled(self, stopping))
            .cloned()
            .collect();
        Arc::make_mut(&mut self.durable).stopping_chats = kept;
        self.persist();
    }

    /// Forgets each stop saved only for a closed pane that has since gone by
    /// some other route, as another window closing it, or its worktree's
    /// removal: nothing is left for the next launch to take away.
    fn forget_stops_of_gone_returns(&mut self) {
        let gone = |app: &Self, card: CardId| {
            !app.card_state(card)
                .is_some_and(|state| state.existence.is_open())
        };
        let cards = self
            .chat_ui
            .returns_to_remove
            .iter()
            .copied()
            .filter(|card| gone(self, *card))
            .collect::<Vec<_>>();
        for card in &cards {
            self.chat_ui.returns_to_remove.remove(card);
        }
        let settled = self
            .durable
            .stopping_chats
            .iter()
            .filter(|stopping| {
                stopping.refused.is_none()
                    && self.heard_stopped(stopping.session.id)
                    && gone(self, stopping.card)
            })
            .map(|stopping| stopping.card)
            .collect::<Vec<_>>();
        for card in settled {
            self.forget_stop_of_removed(card);
        }
        let gone_panes = self
            .durable
            .pending_chat_pane_removals
            .keys()
            .copied()
            .filter(|card| gone(self, *card))
            .collect::<Vec<_>>();
        for card in gone_panes {
            self.forget_pending_pane_removal(card);
        }
    }

    fn forget_pending_pane_removal(&mut self, card: CardId) {
        if self.durable.pending_chat_pane_removals.contains_key(&card) {
            Arc::make_mut(&mut self.durable)
                .pending_chat_pane_removals
                .remove(&card);
            self.persist();
        }
    }

    fn pending_pane_removal(&self, card: CardId, session: &chat::Session) -> bool {
        self.durable
            .pending_chat_pane_removals
            .get(&card)
            .is_some_and(|source| returned_pane_source_matches(source, session))
    }

    pub(in crate::app) fn fenced_close_matches_return(
        &self,
        card: CardId,
        kind: &CardKind,
    ) -> bool {
        self.durable
            .pending_chat_pane_removals
            .get(&card)
            .or_else(|| self.chat_ui.stopped_closes.get(&card))
            .is_none_or(|source| {
                matches!(kind, CardKind::Chat(session) if returned_pane_source_matches(source, session))
            })
    }

    /// The saved stop of the pane while it still holds the same conversation.
    fn stopping_close_of(&self, card: CardId) -> Option<&StoppingChat> {
        let current = self.chat_return_session(card)?;
        self.durable.stopping_chats.iter().find(|stopping| {
            stopping.card == card
                && stopping.refused.is_none()
                && returned_pane_source_matches(&stopping.session, &current)
        })
    }

    /// Whether the closed pane `card` waits for its view to admit it before
    /// its removal can reach the view. A fenced pane can close without attaching.
    fn awaits_admission_to_go(&self, card: CardId) -> bool {
        self.chat_awaiting_admission(card) && !self.shared_views.quarantined.contains(&card)
    }

    /// Keeps out of sight each closed pane a shared view put back while its
    /// conversation stops, once the strip holds it, and brings back into
    /// sight one its close no longer holds.
    pub(in crate::app) fn hide_returned_closes(&mut self) -> Task<Message> {
        self.forget_stops_of_gone_returns();
        // A pane waiting for admission to go that its view fences instead
        // is never admitted: it goes now, by identity.
        let fenced = self
            .chat_ui
            .hidden_returns
            .iter()
            .filter(|card| self.shared_views.quarantined.contains(card))
            .filter_map(|card| {
                let stopped = self.chat_ui.stopped_closes.get(card);
                let saved = self.durable.pending_chat_pane_removals.get(card);
                Some((*card, stopped.or(saved)?.clone()))
            })
            .filter(|(card, _)| self.chat_awaiting_admission(*card))
            .collect::<Vec<_>>();
        let mut fenced_tasks = fenced
            .into_iter()
            .map(|(card, session)| self.take_away_returned_close(card, &session))
            .collect::<Vec<_>>();
        let held = self
            .chat_ui
            .background_closes
            .values()
            .filter(|closing| closing.reopens.contains(&closing.card))
            .map(|closing| closing.card)
            .chain(self.chat_ui.returns_to_remove.iter().copied())
            .chain(self.chat_ui.hidden_returns.iter().copied().filter(|card| {
                (self.chat_awaiting_admission(*card)
                    && self.chat_ui.stopped_closes.contains_key(card))
                    || self.stopping_close_of(*card).is_some()
                    || self.durable.pending_chat_pane_removals.contains_key(card)
            }))
            .collect::<HashSet<_>>();
        let released = self
            .chat_ui
            .hidden_returns
            .iter()
            .copied()
            .filter(|card| {
                !held.contains(card)
                    || !self
                        .card_state(*card)
                        .is_some_and(|state| state.existence.is_open())
            })
            .collect::<Vec<_>>();
        let mut tasks = released
            .into_iter()
            .map(|card| self.show_returned_close(card))
            .collect::<Vec<_>>();
        let shown = self
            .workspace
            .shown()
            .filter(|card| self.chat_ui.hidden_returns.contains(card))
            .collect::<Vec<_>>();
        for card in shown {
            if let Ok(update) = self.workspace.hide_card(card) {
                tasks.push(self.apply_viewport(update, false, DurableChange::None));
            }
        }
        tasks.append(&mut fenced_tasks);
        Task::batch(tasks)
    }

    /// The closed panes kept out of sight while their conversation stops.
    pub(in crate::app) fn returned_closes(&self) -> Vec<CardId> {
        self.chat_ui.hidden_returns.iter().copied().collect()
    }

    /// Whether `card` is a closed pane kept out of sight while its
    /// conversation stops or its removal waits.
    pub(in crate::app) fn returned_close_is_hidden(&self, card: CardId) -> bool {
        self.chat_ui.hidden_returns.contains(&card)
    }

    /// Brings a closed pane kept out of sight back into it.
    fn show_returned_close(&mut self, card: CardId) -> Task<Message> {
        if !self.chat_ui.hidden_returns.remove(&card) {
            return Task::none();
        }
        match self.workspace.show_card(card) {
            Some(update) => self.apply_viewport(update, false, DurableChange::None),
            None => Task::none(),
        }
    }

    /// Puts a pane that holds the conversation whose stop was refused back on
    /// it, as the pane now has it, saying why it could not be stopped.
    fn restore_refused_in_place(&mut self, card: CardId, id: TerminalId) -> Task<Message> {
        if self.workspace_write_held() || self.background_reopen_is_held(card) {
            return Task::none();
        }
        let Some(session) = self.chat_return_session(card) else {
            return Task::none();
        };
        // The pane may hold the conversation under a successor's identity,
        // which is the one it attaches with: the refusal it shows, and the
        // wait its next close keeps, follow that identity.
        if let Some((_, reason)) = self.take_close_failure(id) {
            // One kept running wasn't refused: its next close is ordinary.
            if reason.is_some() {
                self.chat_ui.close_refused.insert(session.id);
            }
            self.chat_ui.refusals_to_show.insert(session.id, reason);
        }
        self.open_chat(card, session, chat::Intent::Restore)
    }

    /// Takes a refused close out of the window's notices to show on the pane
    /// that goes back to its conversation, returning that conversation.
    fn take_refusal_to_show(&mut self, id: TerminalId) -> Option<chat::Session> {
        let (failure, reason) = self.take_close_failure(id)?;
        self.chat_ui.refusals_to_show.insert(id, reason);
        Some(failure.session)
    }

    /// Whether a refused conversation reopening on a new pane should attach to
    /// the provider the daemon kept for it rather than start another.
    pub(super) fn reopens_refused_close(&self, session: &chat::Session) -> bool {
        self.chat_ui.refusals_to_show.contains_key(&session.id)
    }

    /// Shows a refused close on the pane its conversation reopened on.
    pub(super) fn show_refusal_on_reopen(&mut self, card: CardId) -> Task<Message> {
        let Some(session) = self.chat_return_session(card) else {
            return Task::none();
        };
        let Some(Some(reason)) = self.chat_ui.refusals_to_show.remove(&session.id) else {
            return Task::none();
        };
        // The pane reached the daemon that refusal was waiting for, or the
        // process it spoke of, and shows that the conversation runs.
        if crate::app::channel_ui::awaits_service_to_stop(&reason) || reason == RUNS_ELSEWHERE {
            return Task::none();
        }
        self.refuse_chat_close(card, session, reason)
    }

    /// The refused close of the conversation `session` reopens, if any.
    pub(in crate::app) fn refused_close_of(&self, session: &chat::Session) -> Option<TerminalId> {
        self.durable
            .stopping_chats
            .iter()
            .find(|stopping| {
                stopping.refused.is_some()
                    && returned_pane_source_matches(&stopping.session, session)
            })
            .map(|stopping| stopping.session.id)
    }

    /// Takes a refused close out of the window's notices, returning it.
    /// Its reason is `None` when there is nothing to report, as when the
    /// reader kept the conversation running, or when nobody knows whether it
    /// stopped, which the pane then shows for itself.
    fn take_close_failure(&mut self, id: TerminalId) -> Option<(StoppingChat, Option<String>)> {
        let stopping = &mut Arc::make_mut(&mut self.durable).stopping_chats;
        let index = stopping
            .iter()
            .position(|stopping| stopping.session.id == id && stopping.refused.is_some())?;
        let mut failure = stopping.remove(index);
        self.give_up_unread_outcome(&failure);
        self.persist();
        let unknown = outcome_unknown(&failure);
        let reason = failure
            .refused
            .take()
            .filter(|_| !failure.kept_running && !unknown);
        Some((failure, reason))
    }

    /// Has the daemon let go of the outcome of `failure`'s stop, if it is
    /// still to be read: nothing in this window asks for it any more. It is
    /// told with the next outcome read, or at the next launch.
    fn give_up_unread_outcome(&mut self, failure: &StoppingChat) {
        if let Some(receipt) = failure.close_receipt {
            let device = crate::device::registry().canonical(failure.device_key());
            Arc::make_mut(&mut self.durable)
                .pending_chat_close_acknowledgements
                .insert(receipt, device);
        }
    }

    /// Puts a held pane back on the conversation whose stop was refused.
    fn attach_to_refused_close(&mut self, card: CardId, id: TerminalId) -> Task<Message> {
        let Some(session) = self
            .take_refusal_to_show(id)
            .or_else(|| self.chat_return_session(card))
        else {
            return Task::none();
        };
        let _ = self.install_chat_session(card, session.clone());
        self.persist();
        self.open_chat(card, session, chat::Intent::Restore)
    }

    /// A pane its view holds goes back to the conversation once admitted.
    /// A pane still due to close cannot take that reopen.
    fn waiting_refused_close_pane(&self, failure: &StoppingChat) -> Option<CardId> {
        self.durable
            .cards
            .iter()
            .find(|state| {
                state.existence.is_open()
                    && self.chat_awaiting_admission(state.id)
                    && !self.shared_views.quarantined.contains(&state.id)
                    && matches!(&state.kind, CardKind::Chat(session)
                        if !self.is_saved_history_reader(state.id, session)
                            && returned_pane_source_matches(&failure.session, session)
                            && !self.pending_pane_removal(state.id, session))
            })
            .map(|state| state.id)
    }

    fn existing_refused_actor_pane(&self, session: &chat::Session) -> Option<CardId> {
        self.existing_conversation_card_where(session, |pane| {
            !self.shared_views.quarantined.contains(&pane.id)
                // A transcript reader can show this thread under a different
                // native ID, without owning the still-running conversation.
                && !matches!(&pane.kind, CardKind::Chat(current) if current.id != session.id)
        })
    }

    fn refused_close_focus_while_held(&self, failure: &StoppingChat) -> Option<CardId> {
        self.waiting_refused_close_pane(failure)
            .or_else(|| self.existing_refused_actor_pane(&failure.session))
    }

    /// Reopens a conversation whose stop was refused, attached to the provider
    /// still running it, on a pane that says why it could not be stopped. A
    /// conversation already open is brought into view instead.
    pub(in crate::app) fn reopen_refused_close(&mut self, id: TerminalId) -> Task<Message> {
        let Some(failure) = self
            .durable
            .stopping_chats
            .iter()
            .find(|stopping| stopping.session.id == id && stopping.refused.is_some())
        else {
            return Task::none();
        };
        let held = self.workspace_write_held();
        let session = failure.session.clone();
        let waiting = self.waiting_refused_close_pane(failure);
        let existing = waiting.or_else(|| self.existing_refused_actor_pane(&session));
        if let Some(card) = existing {
            let (revealed, task) = self.reveal_conversation_card(card, &session);
            if revealed {
                self.close_resume();
                if !held && waiting.is_none() {
                    self.take_close_failure(id);
                }
            } else {
                self.report_conversation_scope_refusal();
            }
            return task;
        }
        if held {
            self.refuse_workspace_write();
            return Task::none();
        }
        // Keep the refused close and its draft until its workspace can open.
        let (selected, scope) = self.enter_resumed_conversation_home(failure.card, &session);
        if !selected {
            self.report_conversation_scope_refusal();
            return scope;
        }
        let Some((failure, reason)) = self.take_close_failure(id) else {
            return scope;
        };
        self.chat_ui.refusals_to_show.insert(id, reason);
        // It comes back where it closed, as it closed, with what it had not
        // sent.
        let entry = SavedConversation {
            card: failure.card,
            title: failure.title,
            session: failure.session,
            open: false,
            updated_at_unix_ms: 0,
        };
        Task::batch([
            scope,
            self.place_resumed_conversation_in_scope(entry, session, None, false)
                .1,
        ])
    }

    /// Takes a refused close out of the notices. Its conversation still
    /// runs, so the record stays: reopening it by any route attaches to what
    /// runs it, and that reopen takes the record.
    pub(super) fn dismiss_close_failure(&mut self, id: TerminalId) {
        let Some(failure) = Arc::make_mut(&mut self.durable)
            .stopping_chats
            .iter_mut()
            .find(|stopping| stopping.session.id == id && stopping.refused.is_some())
        else {
            return;
        };
        if !failure.dismissed {
            failure.dismissed = true;
            self.persist();
        }
    }

    fn close_failures(&self) -> impl Iterator<Item = (&StoppingChat, &str)> {
        self.durable
            .stopping_chats
            .iter()
            .filter(|stopping| !stopping.dismissed)
            .filter_map(|stopping| Some((stopping, stopping.refused.as_deref()?)))
    }

    pub(in crate::app) fn has_close_failure_notices(&self) -> bool {
        self.close_failures().next().is_some()
    }

    /// Whether a stop waits for its computer with a notice saying so.
    #[cfg(test)]
    pub(in crate::app) fn has_parked_stop_notices(&self) -> bool {
        self.noticed_parked_stops().next().is_some()
    }

    /// The stops parked while their device is away, oldest first, each
    /// with what the window saved of it.
    fn parked_stops(&self) -> impl Iterator<Item = (Target, &StoppingChat)> {
        self.parked_closes()
            .map(|(target, _, stopping)| (target, stopping))
    }

    fn parked_closes(&self) -> impl Iterator<Item = (Target, &Closing, &StoppingChat)> {
        self.durable.stopping_chats.iter().filter_map(|stopping| {
            self.chat_ui
                .background_closes
                .iter()
                .find(|(_, closing)| closing.parked && closing.session.id == stopping.session.id)
                .map(|(target, closing)| (*target, closing, stopping))
        })
    }

    /// The parked stops whose notice shows: those not dismissed, and a
    /// dismissed one again while a pane waits on it, which says why that
    /// pane doesn't attach. One that did stop shows only for such a pane,
    /// not for the closed pane itself, which is out of sight.
    /// Each comes with why it keeps failing, and whether a pane waits on it.
    fn noticed_parked_stops(&self) -> impl Iterator<Item = (&StoppingChat, Option<&str>, bool)> {
        self.parked_closes().filter_map(|(_, closing, stopping)| {
            let waiting = closing.reopens.iter().any(|&card| {
                !(closing.checking && card == closing.card)
                    && self
                        .card_state(card)
                        .is_some_and(|state| state.existence.is_open())
            });
            (waiting || !(stopping.dismissed || closing.checking)).then_some((
                stopping,
                closing.retry.why(),
                waiting,
            ))
        })
    }

    /// The reported stops being asked for now, each with how its tries went.
    /// Their notice stays through the try, rather than leave when it starts
    /// and come back when it fails too.
    fn reported_stops_under_way(&self) -> impl Iterator<Item = (&StoppingChat, &ParkedRetry)> {
        self.durable
            .stopping_chats
            .iter()
            .filter(|stopping| !stopping.dismissed)
            .filter_map(|stopping| {
                self.chat_ui
                    .background_closes
                    .values()
                    .find(|closing| {
                        closing.reported
                            && !closing.parked
                            && !closing.checking
                            && closing.session.id == stopping.session.id
                    })
                    .map(|closing| (stopping, &closing.retry))
            })
    }

    /// What the notices of stops still to settle amount to, if any: a
    /// warning once one went unanswered or waits for its computer.
    pub(in crate::app) fn unsettled_stop_severity(&self) -> Option<NoticeSeverity> {
        self.noticed_parked_stops()
            .map(|_| NoticeSeverity::Warning)
            .chain(
                self.reported_stops_under_way()
                    .map(|(_, retry)| under_way_severity(retry.failures > 0)),
            )
            .max()
    }

    /// Gives up the stop of `id`, which waits or is being tried again: its
    /// conversation keeps running, a pane reopened on it meanwhile attaches
    /// to it, and there is nothing to report. One that was sent as the
    /// person asked can't be taken back, and they are told so.
    pub(super) fn keep_running_parked_stop(&mut self, id: TerminalId) -> Task<Message> {
        let Some((target, taken_back)) = self
            .chat_ui
            .background_closes
            .iter()
            .find(|(_, closing)| closing.session.id == id)
            .map(|(target, closing)| (*target, closing.take_back()))
        else {
            return Task::none();
        };
        if taken_back {
            return self.settle_background_close(target, CloseSettled::KeptRunning);
        }
        let title = self
            .durable
            .stopping_chats
            .iter()
            .find(|stopping| stopping.session.id == id)
            .map_or("", |stopping| stopping.title.as_str());
        self.status = Some(TransientNotice::warning(
            Raised::Asked,
            format!("{} is already being stopped.", named(title, "This chat")),
        ));
        Task::none()
    }

    /// Asks again to stop the conversation whose stop was refused, as if its
    /// pane had just closed: under a receipt of its own, so what the earlier
    /// request left behind can't answer for this one. A second refusal is
    /// reported as the first was.
    pub(super) fn stop_refused_chat(&mut self, id: TerminalId) -> Task<Message> {
        let Some(refused) = self
            .durable
            .stopping_chats
            .iter()
            .find(|stopping| {
                stopping.session.id == id && stopping.refused.is_some() && !stopping.kept_running
            })
            .cloned()
        else {
            return Task::none();
        };
        let device = refused.device_key();
        self.give_up_unread_outcome(&refused);
        self.chat_ui.close_refused.remove(&id);
        self.stop_in_background(refused.card, refused.session, refused.title, device, true)
    }

    /// Hides the notice of the parked stop of `id`, which the window may
    /// already have sent. It still settles when its computer answers, and
    /// a refusal then is reported again.
    pub(super) fn dismiss_parked_stop(&mut self, id: TerminalId) {
        let parked = self
            .parked_stops()
            .any(|(_, stopping)| stopping.session.id == id && stopping.close_receipt.is_some());
        if !parked {
            return;
        }
        if let Some(stopping) = Arc::make_mut(&mut self.durable)
            .stopping_chats
            .iter_mut()
            .find(|stopping| stopping.session.id == id && !stopping.dismissed)
        {
            stopping.dismissed = true;
            self.persist();
        }
    }

    /// The stops Notices tells of, in its order: those waiting for their
    /// computer, those being asked for again, and those refused.
    pub(in crate::app) fn stop_notices(&self) -> Vec<(TerminalId, NoticeContent<'_>)> {
        let parked = self
            .noticed_parked_stops()
            .map(|(stopping, why, waiting)| self.parked_stop_notice(stopping, why, waiting));
        let under_way = self
            .reported_stops_under_way()
            .map(|(stopping, retry)| under_way_stop_notice(stopping, retry));
        let refused = self
            .close_failures()
            .map(|(failure, reason)| self.refused_stop_notice(failure, reason));
        parked.chain(under_way).chain(refused).collect()
    }

    /// What Notices says of the stop of `id`, while there is something to say.
    pub(in crate::app) fn stop_notice(&self, id: TerminalId) -> Option<NoticeContent<'_>> {
        self.stop_notices()
            .into_iter()
            .find_map(|(stop, notice)| (stop == id).then_some(notice))
    }

    /// How each stop Notices tells of is going.
    pub(in crate::app) fn standing_stops(&self) -> Vec<(TerminalId, NoticeSeverity)> {
        self.stop_notices()
            .into_iter()
            .map(|(id, notice)| (id, notice.severity))
            .collect()
    }

    fn parked_stop_notice<'a>(
        &self,
        stopping: &StoppingChat,
        why: Option<&'a str>,
        waiting: bool,
    ) -> (TerminalId, NoticeContent<'a>) {
        let id = stopping.session.id;
        // A stop the window may have sent can no longer be taken back, so
        // the reader can only stop being told about it, except while a pane
        // waits on it: then it says why.
        let asked = stopping.close_receipt.is_some();
        let device = stopping.device_key();
        let on = crate::app::device_refusals::computer_name(device);
        let mut message = if stopping.stopped {
            format!(
                "{} stopped. Once {on} answers, cagents will check whether it runs again.",
                named(&stopping.title, "The chat")
            )
        } else {
            stops_when_connected(
                &stopping.title,
                &on,
                asked,
                self.close_endpoint_now(device).is_some(),
            )
        };
        if (asked || stopping.stopped) && waiting {
            message.push_str(WAITING_PANE);
        }
        let notice = NoticeContent {
            severity: NoticeSeverity::Warning,
            message,
            note: None,
            details: why.map(Cow::Borrowed),
            actions: (!asked && !stopping.stopped)
                .then(|| keep_running_action(id, device))
                .into_iter()
                .collect(),
            dismiss: (asked && !stopping.dismissed).then(|| {
                NoticeAction::new(
                    "Dismiss",
                    "Dismiss notice",
                    format!("chat-close-parked.dismiss.{id}"),
                    Message::ChatUi(Action::DismissParkedStop(id)),
                )
            }),
        };
        (id, notice)
    }

    fn refused_stop_notice<'a>(
        &self,
        failure: &StoppingChat,
        reason: &'a str,
    ) -> (TerminalId, NoticeContent<'a>) {
        let id = failure.session.id;
        let hold = self
            .workspace_write_hold_reason()
            .filter(|_| self.refused_close_focus_while_held(failure).is_none());
        // What was to stop is gone, so there is only what runs to go to.
        let elsewhere = reason == RUNS_ELSEWHERE;
        let unknown = outcome_unknown(failure);
        let mut actions = Vec::new();
        if !elsewhere {
            actions.push(NoticeAction::new(
                "Stop it",
                "Ask again to stop the chat",
                format!("chat-close-failure.stop.{id}"),
                Message::ChatUi(Action::StopRefusedChat(id)),
            ));
        }
        if hold.is_none() {
            actions.push(NoticeAction::new(
                "Open",
                if unknown {
                    "Open the chat to see whether it stopped"
                } else {
                    "Open the chat that couldn't be stopped"
                },
                format!("chat-close-failure.reopen.{id}"),
                Message::ChatUi(Action::ReopenRefusedClose(id)),
            ));
        }
        let notice = NoticeContent {
            severity: NoticeSeverity::Error,
            message: if elsewhere {
                runs_elsewhere_message(&failure.title)
            } else if unknown {
                outcome_unknown_message(&failure.title)
            } else {
                close_failure_message(&failure.title)
            },
            note: hold.map(Cow::Borrowed),
            details: Some(ChatCloseOutcome::in_current_words(reason).into()),
            actions,
            dismiss: Some(NoticeAction::new(
                "Dismiss",
                "Dismiss notice",
                format!("chat-close-failure.dismiss.{id}"),
                Message::ChatUi(Action::DismissCloseFailure(id)),
            )),
        };
        (id, notice)
    }
}

/// Takes back a stop that hasn't been sent.
fn keep_running_action(id: TerminalId, device: DeviceKey) -> NoticeAction {
    NoticeAction::new(
        "Keep it running",
        if Cagents::waits_for_device(device) {
            "Stop waiting for its computer and leave the chat running there"
        } else {
            "Stop trying and leave the chat running"
        },
        format!("chat-close-parked.keep.{id}"),
        Message::ChatUi(Action::KeepRunningParkedStop(id)),
    )
}

/// A stop being asked for again, after the tries that `retry` counts.
fn under_way_stop_notice<'a>(
    stopping: &StoppingChat,
    retry: &'a ParkedRetry,
) -> (TerminalId, NoticeContent<'a>) {
    let unanswered = retry.failures > 0;
    let message = if unanswered {
        stops_when_connected(
            &stopping.title,
            &crate::app::device_refusals::computer_name(stopping.device_key()),
            false,
            true,
        )
    } else {
        format!("Stopping {}.", named(&stopping.title, "the chat"))
    };
    let notice = NoticeContent {
        severity: under_way_severity(unanswered),
        message,
        note: unanswered.then_some("Trying again now.".into()),
        details: retry.why().map(Cow::Borrowed),
        // An answer clears `unanswered`, so this goes once it was sent.
        actions: unanswered
            .then(|| keep_running_action(stopping.session.id, stopping.device_key()))
            .into_iter()
            .collect(),
        dismiss: None,
    };
    (stopping.session.id, notice)
}

/// One close receipt's reader. A pending answer permits another read on its
/// connection if the window still wants the outcome from the same endpoint.
#[derive(Debug, Clone, Default)]
struct ReceiptReader(Arc<Mutex<Option<ReadyDaemon>>>);

impl ReceiptReader {
    fn take(&self) -> Option<ReadyDaemon> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).take()
    }

    fn connect_existing(&self, socket: std::io::Result<PathBuf>) -> Result<ReadyDaemon, String> {
        let kept = self.take();
        let socket = socket.map_err(|error| error.to_string())?;
        if let Some(daemon) =
            kept.filter(|daemon| daemon.socket == socket && daemon.client.is_quiet())
        {
            return Ok(daemon);
        }
        let client = ControlClient::connect(&socket).map_err(|error| error.to_string())?;
        Ok(ReadyDaemon { socket, client })
    }

    fn read(
        &self,
        mut daemon: ReadyDaemon,
        receipt: Uuid,
    ) -> Result<ChatCloseOutcome, ChatCloseConnectError> {
        let outcome = daemon.client.read_chat_close(receipt)?;
        if matches!(outcome, ChatCloseOutcome::Pending) {
            *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(daemon);
        }
        Ok(outcome)
    }
}

/// A pending read or flush must never keep the window's async runtime alive.
async fn close_observer<T: Send + 'static>(
    observe: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let (reply, received) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("chat-close-receipt".into())
        .spawn(move || {
            let _ = reply.send(observe());
        })
        .map_err(|error| error.to_string())?;
    received.await.map_err(|error| error.to_string())?
}

/// What a refused close's notice says.
pub(in crate::app) fn close_failure_message(title: &str) -> String {
    format!(
        "Couldn't stop {}. It may still be running.",
        named(title, "a closed chat")
    )
}

/// Whether the stop `failure` was asked for and nobody can say how it went:
/// this window couldn't read that, or its daemon has no usable record of it.
fn outcome_unknown(failure: &StoppingChat) -> bool {
    failure.close_receipt.is_some()
        || failure
            .refused
            .as_deref()
            .is_some_and(ChatCloseOutcome::is_unknown)
}

/// What a stop's notice says when nobody can say how the stop went.
fn outcome_unknown_message(title: &str) -> String {
    format!(
        "Cagents can't tell whether {} stopped. It may still be running.",
        named(title, "a closed chat")
    )
}

/// What a stop's notice says of a conversation that another process runs now.
fn runs_elsewhere_message(title: &str) -> String {
    format!(
        "{} wasn't stopped. It was opened again or moved to another account, and runs there now. Open it to end it.",
        named(title, "A closed chat")
    )
}

#[cfg(test)]
impl Cagents {
    /// The close stopping `card`'s conversation in the background, if any.
    pub(in crate::app) fn background_close_for_test(&self, card: CardId) -> Option<Target> {
        self.chat_ui
            .background_closes
            .keys()
            .copied()
            .find(|target| target.card == card)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::shared_views::WorkspaceReopening;

    fn closing_chat(app: &mut Cagents, path: &Path) -> (CardId, Target, chat::Session) {
        let card = super::super::tests::live_chat_in(
            app,
            Provider::Codex,
            path,
            Some("7c50b3a3-6f7c-4a41-b4f9-cab5307e692a"),
        );
        let session = app.chat_return_session(card).unwrap();
        drop(app.update(Message::CloseCard(card)));
        let target = app.background_close_for_test(card).unwrap();
        (card, target, session)
    }

    /// A conversation on the primary saves its stop as it always has, with
    /// no device recorded, and stops there.
    #[test]
    fn a_stop_on_the_primary_records_no_device() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let (_, target, source) = closing_chat(&mut app, directory.path());
        let stopping = app
            .durable
            .stopping_chats
            .iter()
            .find(|stopping| stopping.session.id == source.id)
            .unwrap();
        assert_eq!(stopping.device, None);
        assert_eq!(stopping.device_key(), DeviceKey::Primary);
        assert!(stopping.close_receipt.is_some());
        let saved = serde_json::to_value(stopping).unwrap();
        assert!(saved.get("device").is_none(), "{saved}");
        assert_eq!(
            app.chat_ui.background_closes[&target].device,
            DeviceKey::Primary
        );
    }

    /// A conversation on a device that isn't connected is never stopped on
    /// another device: its stop is saved with its device and no receipt,
    /// and stays unasked through every resume until that device answers.
    #[test]
    fn a_stop_on_a_device_that_is_away_waits_for_that_device() {
        use crate::app::device_keys::{away, place_card_on};
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let card = super::super::tests::live_chat_in(
            &mut app,
            Provider::Codex,
            directory.path(),
            Some("7c50b3a3-6f7c-4a41-b4f9-cab5307e692a"),
        );
        place_card_on(&mut app, card, away());
        let session = app.chat_return_session(card).unwrap();
        drop(app.update(Message::CloseCard(card)));
        let parked = |app: &Cagents| {
            app.background_close_for_test(card)
                .filter(|target| app.chat_ui.background_closes[target].parked)
        };
        let target = parked(&app).expect("the stop waits, parked");
        assert_eq!(app.chat_ui.background_closes[&target].receipt, None);
        assert!(app.has_background_close(&session));
        let saved = |app: &Cagents| {
            app.durable
                .stopping_chats
                .iter()
                .find(|stopping| stopping.session.id == session.id)
                .cloned()
                .expect("the stop is saved")
        };
        let stopping = saved(&app);
        assert_eq!(stopping.device_key(), away());
        assert_eq!(stopping.close_receipt, None);
        assert_eq!(stopping.refused, None);
        // A warning says when it will stop and offers to keep it running;
        // nothing failed. It holds up no update: the next window offers it
        // again.
        assert!(app.has_parked_stop_notices());
        assert!(!app.has_close_failure_notices());
        assert_eq!(app.stop_notices().len(), 1);
        assert_eq!(
            app.notice_control_severity(),
            Some(crate::app::NoticeSeverity::Warning)
        );
        assert_eq!(
            app.parked_stops()
                .map(|(_, parked)| parked.session.id)
                .collect::<Vec<_>>(),
            [session.id]
        );
        assert!(!app.chat_ui.closing_in_background());
        assert_eq!(app.window_update_blocker(), None);
        // A stop never sent is given up rather than dismissed.
        drop(app.handle_chat_ui(Action::DismissParkedStop(session.id)));
        assert!(app.has_parked_stop_notices());

        for resume in [
            Cagents::resume_stopping_chats as fn(&mut Cagents) -> Task<Message>,
            |app| app.resume_stopping_chats_on(away()),
            |app| app.resume_stopping_chats_on(DeviceKey::Primary),
        ] {
            drop(resume(&mut app));
            assert_eq!(app.chat_ui.background_closes.len(), 1);
            assert!(parked(&app).is_some());
            assert_eq!(saved(&app), stopping);
        }
        assert!(app.durable.pending_chat_close_acknowledgements.is_empty());

        // Reopened from History meanwhile, it waits for the stop rather than
        // attaching to the conversation the stop is still to end.
        let entry = SavedConversation {
            card,
            title: stopping.title.clone(),
            session: session.clone(),
            open: false,
            updated_at_unix_ms: 1,
        };
        drop(
            app.reopen_while_closing(&entry, false)
                .expect("the reopen waits"),
        );
        let reopened = app.workspace.focused().expect("the reopened pane");
        assert!(app.holds_reopen(reopened));
        assert!(app.chat_ui.attempt(reopened).is_none());
        // Closing that pane again leaves the one stop waiting.
        drop(app.update(Message::CloseCard(reopened)));
        assert!(parked(&app).is_some(), "the stop still waits");
        assert_eq!(app.chat_ui.background_closes.len(), 1);
        assert_eq!(saved(&app), stopping);

        // Keeping it running gives up the stop, leaving nothing to resume
        // or report, and a pane reopened meanwhile attaches to the
        // conversation that still runs rather than start another.
        drop(
            app.reopen_while_closing(&entry, false)
                .expect("the reopen waits"),
        );
        let reopened = app.workspace.focused().expect("the reopened pane");
        assert!(app.holds_reopen(reopened));
        drop(app.handle_chat_ui(Action::KeepRunningParkedStop(session.id)));
        assert!(app.chat_ui.background_closes.is_empty());
        assert!(!app.holds_reopen(reopened));
        assert!(!app.has_parked_stop_notices());
        assert!(!app.has_close_failure_notices());
        assert!(app.stop_notices().is_empty());
        // The reopen took the record kept for it.
        assert!(
            app.durable
                .stopping_chats
                .iter()
                .all(|stopping| stopping.session.id != session.id)
        );
        assert!(!app.chat_ui.close_refused.contains(&session.id));
        assert!(!app.reopen_pending(reopened));
        assert_eq!(app.chat_return_session(reopened), Some(session.clone()));
        let attempt = app.chat_ui.attempt(reopened).expect("it attaches");
        assert_eq!(attempt.intent, chat::Intent::Restore);
        assert_eq!(attempt.session, session);
        // No refusal waits to be shown on it once it attaches.
        assert!(!app.chat_refusal_to_show(session.id));
        assert_eq!(app.chat_ui.refusals_to_show.get(&session.id), Some(&None));
        // Closed before it attaches, it no longer goes back to what ran: a
        // later reopen doesn't take the conversation to be running.
        drop(app.update(Message::CloseCard(reopened)));
        assert!(!app.chat_ui.refusals_to_show.contains_key(&session.id));
        assert!(!app.reopens_refused_close(&session));

        // A save from before the field reads as the primary's, and the
        // device survives a save.
        let mut legacy = serde_json::to_value(&stopping).unwrap();
        let reloaded: StoppingChat = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(reloaded, stopping);
        legacy.as_object_mut().unwrap().remove("device");
        let legacy: StoppingChat = serde_json::from_value(legacy).unwrap();
        assert_eq!(legacy.device_key(), DeviceKey::Primary);
    }

    /// A conversation kept running with no pane waiting on it is kept as a
    /// refusal nothing reports, so a later reopen from History attaches to
    /// the provider that still runs rather than start another, and shows no
    /// refusal; across a relaunch too.
    #[test]
    fn a_conversation_kept_running_reopens_on_what_runs() {
        use crate::app::device_keys::{away, place_card_on};
        const THREAD: &str = "7c50b3a3-6f7c-4a41-b4f9-cab5307e692a";
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let card = super::super::tests::live_chat_in(
            &mut app,
            Provider::Codex,
            directory.path(),
            Some(THREAD),
        );
        place_card_on(&mut app, card, away());
        let session = app.chat_return_session(card).unwrap();
        assert!(!session.native_continuity.retains_provider());
        drop(app.update(Message::CloseCard(card)));
        assert!(app.has_parked_stop_notices());

        drop(app.handle_chat_ui(Action::KeepRunningParkedStop(session.id)));
        assert!(app.chat_ui.background_closes.is_empty());
        let kept = app
            .durable
            .stopping_chats
            .iter()
            .find(|stopping| stopping.session.id == session.id)
            .cloned()
            .expect("kept for a reopen");
        assert!(kept.kept_running && kept.dismissed && kept.refused.is_some());
        assert!(!app.has_parked_stop_notices());
        assert!(!app.has_close_failure_notices());
        assert!(app.stop_notices().is_empty());
        assert!(!app.chat_ui.close_refused.contains(&session.id));

        // A relaunch resumes nothing for it and reports nothing.
        app.chat_ui.stops_resumed = false;
        drop(app.resume_stopping_chats());
        assert!(app.chat_ui.background_closes.is_empty());
        assert!(!app.chat_ui.close_refused.contains(&session.id));
        assert!(!app.has_close_failure_notices());

        // History routes it to what still runs.
        assert_eq!(app.refused_close_of(&session), Some(session.id));
        drop(app.reopen_refused_close(session.id));
        let reopened = app.workspace.focused().expect("the reopened pane");
        assert_ne!(reopened, card);
        assert_eq!(app.chat_return_session(reopened), Some(session.clone()));
        let attempt = app.chat_ui.attempt(reopened).expect("it attaches");
        assert_eq!(attempt.intent, chat::Intent::Restore);
        assert!(
            app.durable
                .stopping_chats
                .iter()
                .all(|stopping| stopping.session.id != session.id)
        );
        assert!(!app.chat_ui.close_refused.contains(&session.id));
        super::super::tests::attach_start(&mut app, reopened, Some(THREAD));
        assert!(
            super::super::tests::chat_runtime(&app, reopened)
                .close_refusal
                .is_none(),
            "no refusal is shown"
        );
        assert!(!app.chat_ui.refusals_to_show.contains_key(&session.id));
        assert!(app.status.is_none(), "{:?}", app.status);

        // Closing it again is an ordinary close, a stop in the background
        // with its receipt, not the held close of a refused one.
        assert!(!app.chat_ui.close_refused.contains(&session.id));
        drop(app.update(Message::CloseCard(reopened)));
        assert!(!app.chat_ui.phases.contains_key(&reopened));
        let target = app
            .background_close_for_test(reopened)
            .expect("an ordinary background close");
        assert!(app.chat_ui.background_closes[&target].receipt.is_some());
        assert!(!app.has_close_failure_notices());

        // The record survives a save, flag and all. Without the flag, as
        // saves from before it are, it reads as an ordinary dismissed
        // refusal, and the flag is left out of a save while false.
        let saved = serde_json::to_value(&kept).unwrap();
        assert_eq!(saved["kept_running"], serde_json::Value::Bool(true));
        assert_eq!(
            serde_json::from_value::<StoppingChat>(saved.clone()).unwrap(),
            kept
        );
        let mut unflagged = saved;
        unflagged.as_object_mut().unwrap().remove("kept_running");
        let unflagged: StoppingChat = serde_json::from_value(unflagged).unwrap();
        assert!(!unflagged.kept_running);
        assert!(unflagged.refused.is_some() && unflagged.dismissed);
        let resaved = serde_json::to_value(&unflagged).unwrap();
        assert!(resaved.get("kept_running").is_none(), "{resaved}");
    }

    /// A parked stop's notice names the computer it waits for, and says
    /// whether the stop is still to be sent or only to be confirmed.
    #[test]
    fn a_parked_stop_says_which_computer_it_waits_for() {
        assert_eq!(
            stops_when_connected(" Fix the build ", "Studio", false, false),
            "“Fix the build” runs on Studio, which isn't connected. It will stop once that computer is connected again."
        );
        assert_eq!(
            stops_when_connected("", "another computer", true, false),
            "This chat is stopping on another computer, which isn't connected. Cagents will confirm it stopped once that computer is connected again."
        );
        // This computer is never away: what runs on it may be at work.
        assert_eq!(
            stops_when_connected("Fix the build", THIS_COMPUTER, false, true),
            "“Fix the build” hasn't stopped yet and may still be working. Cagents keeps trying to stop it."
        );
        // Connected and answering by its health, but not reached: the
        // window keeps trying.
        assert_eq!(
            stops_when_connected("Fix the build", "Studio", false, true),
            "“Fix the build” runs on Studio, which didn't answer. Cagents keeps trying, and it will stop once that computer answers."
        );
    }

    /// A close that has lost its pane, or whose device isn't connected, is
    /// refused with why rather than sent to the primary's daemon.
    #[test]
    fn a_close_without_its_device_is_refused_not_sent_elsewhere() {
        use crate::app::device_keys::{CLOSE_ELSEWHERE, away, place_card_on};
        fn unreachable(_: crate::device::DeviceEndpoint, _: Vec<CardKind>) -> Result<(), String> {
            panic!("no daemon is asked")
        }
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let card = super::super::tests::live_chat_in(
            &mut app,
            Provider::Codex,
            directory.path(),
            Some("7c50b3a3-6f7c-4a41-b4f9-cab5307e692a"),
        );
        let session = app.chat_return_session(card).unwrap();
        // One device: a pane, even one gone, closes on the primary.
        for card in [card, CardId::new()] {
            assert_eq!(
                app.card_close_endpoint(card),
                Ok(crate::device::registry().primary())
            );
        }
        place_card_on(&mut app, card, away());
        let away_reason = crate::device::DeviceUnavailable(away()).to_string();
        assert_eq!(app.card_close_endpoint(card), Err(away_reason.clone()));
        // Once other devices are shown, a pane nothing places any more has
        // no device to close on.
        assert_eq!(
            app.card_close_endpoint(CardId::new()),
            Err(CLOSE_ELSEWHERE.to_owned())
        );
        for endpoint in [Err(away_reason), Err(CLOSE_ELSEWHERE.to_owned())] {
            let refusal = endpoint.clone().unwrap_err();
            assert_eq!(
                super::super::end_conversation(endpoint, None, Some(session.clone()), unreachable),
                Err(refusal)
            );
        }
    }

    /// Runs `task` to its end, returning the messages it produced.
    fn run_task(task: Task<Message>) -> Vec<Message> {
        use cosmic::iced::futures::StreamExt;
        let mut messages = Vec::new();
        crate::app::tests::current_thread_runtime().block_on(async {
            if let Some(mut stream) = iced::runtime::task::into_stream(task) {
                while let Some(action) = stream.next().await {
                    if let iced::runtime::Action::Output(cosmic::Action::App(message)) = action {
                        messages.push(message);
                    }
                }
            }
        });
        messages
    }

    /// A closed pane has left its channel, which named its device: what its
    /// conversation left, such as an abandoned start, is still given up on
    /// that device, or refused, never sent to the primary. The window keeps
    /// only other devices than the primary, and only while it holds the
    /// pane; a window that shows one device keeps none.
    #[test]
    fn a_closed_pane_still_closes_on_its_own_device() {
        use crate::app::device_keys::{CLOSE_ELSEWHERE, away, place_card_on};
        let close = |app: &mut Cagents, card: CardId| {
            app.card_state_mut(card).unwrap().existence = Existence::Closed {
                tombstone: crate::model::Tombstone {
                    operation_id: None,
                    closed_at_unix_ms: 1,
                    reason: None,
                },
            };
            app.active_workspace = Some(PathBuf::from("/workspace"));
            app.snapshot_workspace_scope();
        };
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let card = super::super::tests::live_chat_in(
            &mut app,
            Provider::Codex,
            directory.path(),
            Some("7c50b3a3-6f7c-4a41-b4f9-cab5307e692a"),
        );
        let unfiled = super::super::tests::live_chat_in(
            &mut app,
            Provider::Codex,
            directory.path(),
            Some("1d4c8a0e-52a7-4f3b-8e61-0b9d3c7a2f45"),
        );
        let discarded = super::super::tests::live_chat_in(
            &mut app,
            Provider::Codex,
            directory.path(),
            Some("5b7e2c19-8d4a-4e06-a3f1-62c9d0b84e7a"),
        );
        let session = app.chat_return_session(card).unwrap();
        // One device: closing records nothing.
        app.chat_discard(discarded);
        assert!(app.durable.closed_card_devices.is_empty());
        place_card_on(&mut app, card, away());
        Arc::make_mut(&mut app.durable)
            .channels
            .iter_mut()
            .for_each(|channel| {
                channel
                    .cards
                    .retain(|id| ![unfiled, discarded].contains(id))
            });
        // An open pane in no channel is the primary's.
        assert_eq!(
            app.card_close_endpoint(unfiled),
            Ok(crate::device::registry().primary())
        );
        close(&mut app, card);
        close(&mut app, unfiled);
        app.chat_discard(discarded);
        close(&mut app, discarded);
        let DeviceKey::Device(away_id) = away() else {
            unreachable!()
        };
        assert_eq!(
            app.durable.closed_card_devices,
            [(card, away_id)].into(),
            "only the pane on another device has an entry"
        );
        // A closed pane in no channel was the primary's.
        for card in [unfiled, discarded] {
            assert_eq!(
                app.card_close_endpoint(card),
                Ok(crate::device::registry().primary())
            );
        }
        assert!(
            app.durable
                .channels
                .iter()
                .all(|channel| !channel.cards.contains(&card)),
            "the closed pane left its channel"
        );
        let away_reason = crate::device::DeviceUnavailable(away()).to_string();
        assert_eq!(app.card_close_endpoint(card), Err(away_reason.clone()));
        // A pane the window no longer holds has no device to close on.
        assert_eq!(
            app.card_close_endpoint(CardId::new()),
            Err(CLOSE_ELSEWHERE.to_owned())
        );

        // The start abandoned as it closed is given up on its own device,
        // which refuses it while away, rather than on the primary.
        let retired = run_task(app.retire_chat(card, None, Some(session)));
        assert!(
            matches!(
                retired.as_slice(),
                [Message::ChatUi(Action::Retired(target, Err(reason)))]
                    if target.card == card && *reason == away_reason
            ),
            "{retired:?}"
        );

        // Once the window no longer holds the pane, its entry goes with the
        // next one recorded.
        Arc::make_mut(&mut app.durable)
            .cards
            .retain(|state| state.id != card);
        let next = super::super::tests::live_chat_in(
            &mut app,
            Provider::Codex,
            directory.path(),
            Some("0f3d2b6a-9c41-4e8d-b7a2-5e1c3d9f8a60"),
        );
        place_card_on(&mut app, next, away());
        app.chat_discard(next);
        assert_eq!(app.durable.closed_card_devices, [(next, away_id)].into());
    }

    /// A stop whose receipt can't be read because its device went away keeps
    /// waiting, holding the panes that reopened it.
    #[test]
    fn a_receipt_waits_for_its_device_and_keeps_its_reopens() {
        use crate::app::device_keys::away;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let (card, target, source) = closing_chat(&mut app, directory.path());
        drop(app.reopen_closed_pane(card));
        let reopened = app.workspace.focused().expect("a waiting pane");
        assert!(app.holds_reopen(reopened));
        let receipt = app.chat_ui.background_closes[&target].receipt;
        assert!(receipt.is_some());

        // Its device stops answering before the receipt is read.
        app.chat_ui
            .background_closes
            .get_mut(&target)
            .unwrap()
            .device = away();
        drop(app.background_close_accepted(target, CloseHandoff::Accepted));
        let closing = &app.chat_ui.background_closes[&target];
        assert!(closing.parked);
        assert!(closing.reopens.contains(&reopened));
        assert!(app.holds_reopen(reopened));
        assert!(app.has_background_close(&source));
        let saved = |app: &Cagents| {
            app.durable
                .stopping_chats
                .iter()
                .find(|stopping| stopping.session.id == source.id)
                .and_then(|stopping| stopping.close_receipt)
        };
        assert_eq!(saved(&app), receipt);
        drop(app.resume_stopping_chats_on(away()));
        assert!(app.chat_ui.background_closes[&target].parked);

        // The warning says the stop may be sent and will be confirmed. It
        // can't be taken back, so it can only be dismissed, and it still
        // settles when its device answers.
        assert!(app.has_parked_stop_notices());
        assert_eq!(
            app.notice_control_severity(),
            Some(crate::app::NoticeSeverity::Warning)
        );
        assert_eq!(app.stop_notices().len(), 1);
        drop(app.handle_chat_ui(Action::KeepRunningParkedStop(source.id)));
        assert!(app.chat_ui.background_closes[&target].parked);
        let told = app.status.take().expect("the person hears why");
        assert!(
            told.message.ends_with("is already being stopped."),
            "{}",
            told.message
        );
        drop(app.handle_chat_ui(Action::DismissParkedStop(source.id)));
        assert!(app.chat_ui.background_closes[&target].parked);
        assert_eq!(saved(&app), receipt);
        // While a pane waits on it, its notice stays to say why.
        let waits = |app: &Cagents| {
            app.noticed_parked_stops()
                .map(|(_, _, waiting)| waiting)
                .collect::<Vec<_>>()
        };
        assert_eq!(waits(&app), [true]);
        assert_eq!(app.stop_notices().len(), 1);
        // Closing that pane leaves the dismissed stop out of sight.
        drop(app.update(Message::CloseCard(reopened)));
        assert!(app.chat_ui.background_closes[&target].parked);
        assert!(!app.has_parked_stop_notices());
        assert!(app.stop_notices().is_empty());
        assert_eq!(app.notice_control_severity(), None);

        // It is read there once that device answers again, which only a
        // device other than the primary does: see
        // `a_stop_is_sent_once_when_its_device_answers_again`.
        assert_eq!(app.chat_ui.background_closes.len(), 1);
        // A refusal heard then is reported, dismissed wait or not.
        drop(app.background_close_finished(target, Err("still busy".to_owned())));
        assert!(app.has_close_failure_notices());
        assert_eq!(app.stop_notices().len(), 1);
    }

    /// Every finished receipt is recorded with its own device, and a receipt
    /// for a device that is away stays pending without scheduling an
    /// acknowledgement or blocking the primary's.
    #[test]
    fn close_receipt_acknowledgements_record_each_device_and_wait_while_away() {
        use crate::app::device_keys::away;
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("window.sqlite3");
        let (writer, _) =
            crate::session::SessionRuntime::open(&database, crate::model::BootId::new("ack-away"))
                .unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.session = Some(writer);
        let away_device = away();

        // Finish a receipt on an away device: recorded with that device, no
        // task is spawned while it is away.
        let (away_card, away_target, _) = closing_chat(&mut app, directory.path());
        let away_receipt = {
            let closing = app.chat_ui.background_closes.get_mut(&away_target).unwrap();
            closing.device = away_device;
            closing.awaiting_acceptance = false;
            closing.receipt.unwrap()
        };
        let away_task = app.background_close_outcome(
            away_target,
            away_receipt,
            Ok(ChatCloseOutcome::Finished(Ok(()))),
        );
        assert!(app.background_close_for_test(away_card).is_none());
        assert_eq!(
            app.durable
                .pending_chat_close_acknowledgements
                .device(&away_receipt),
            Some(away_device)
        );
        assert!(
            !app.chat_ui
                .chat_close_acknowledgements_pending
                .contains_key(&away_device)
        );
        drop(away_task);
        assert_eq!(app.acknowledge_saved_chat_closes().units(), 0);

        // Finish a receipt on the primary alongside the away device's receipt:
        // primary gets its own acknowledgement task while the away receipt
        // remains untouched.
        let (primary_card, primary_target, _) = closing_chat(&mut app, directory.path());
        let primary_receipt = {
            let closing = app
                .chat_ui
                .background_closes
                .get_mut(&primary_target)
                .unwrap();
            closing.device = DeviceKey::Primary;
            closing.awaiting_acceptance = false;
            closing.receipt.unwrap()
        };
        let primary_task = app.background_close_outcome(
            primary_target,
            primary_receipt,
            Ok(ChatCloseOutcome::Finished(Ok(()))),
        );
        assert!(app.background_close_for_test(primary_card).is_none());
        assert_eq!(
            app.durable
                .pending_chat_close_acknowledgements
                .device(&primary_receipt),
            Some(DeviceKey::Primary)
        );
        assert!(
            app.chat_ui
                .chat_close_acknowledgements_pending
                .get(&DeviceKey::Primary)
                .is_some_and(|state| state.in_flight)
        );
        assert!(
            !app.chat_ui
                .chat_close_acknowledgements_pending
                .contains_key(&away_device)
        );
        drop(primary_task);

        // Confirming the primary receipt removes only the primary's receipt.
        drop(
            app.update(Message::ChatUi(Action::ChatCloseAcknowledgementsFinished {
                device: DeviceKey::Primary,
                attempted: [primary_receipt].into(),
                acknowledged: vec![primary_receipt],
                retry: false,
            })),
        );
        assert!(
            !app.durable
                .pending_chat_close_acknowledgements
                .contains(&primary_receipt)
        );
        assert_eq!(
            app.durable
                .pending_chat_close_acknowledgements
                .device(&away_receipt),
            Some(away_device)
        );
    }

    /// A receipt read on a device other than the primary stays pending while
    /// that device is away, never reaches the primary, and is acknowledged on
    /// its own device's daemon once that device connects and answers again.
    #[test]
    fn a_remote_devices_receipt_is_acknowledged_on_its_own_device_once_connected() {
        in_own_process(
            "app::chat_ui::background_close::tests::a_remote_devices_receipt_is_acknowledged_on_its_own_device_once_connected",
            |root| {
                use crate::{
                    daemon_health::State,
                    model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
                    terminal::ipc::{
                        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope,
                        ServerMessage, ServerResponse, read_frame, write_frame,
                    },
                };
                use std::os::unix::net::UnixListener;

                fn serve_acks(
                    listener: UnixListener,
                    expected_receipts: Vec<Uuid>,
                ) -> std::thread::JoinHandle<Vec<Uuid>> {
                    std::thread::spawn(move || {
                        let (mut stream, _) = listener.accept().unwrap();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .unwrap();
                        stream
                            .set_write_timeout(Some(Duration::from_secs(5)))
                            .unwrap();
                        let proof = HostSessionProof {
                            host_session_id: HostSessionId::new("ack-fixture"),
                            boot_id: BootId::new("ack-boot"),
                            host_incarnation: HostIncarnation::new("ack-host"),
                        };
                        let hello: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                        assert!(matches!(hello.request, ClientRequest::Connect { .. }));
                        write_frame(
                            &mut stream,
                            &ServerEnvelope {
                                version: PROTOCOL_VERSION,
                                request_id: Some(hello.request_id),
                                proof: proof.clone(),
                                message: ServerMessage::Response {
                                    response: ServerResponse::Connected {
                                        proof: proof.clone(),
                                        resumed: Vec::new(),
                                    },
                                },
                            },
                        )
                        .unwrap();
                        let mut received = Vec::new();
                        for _ in 0..expected_receipts.len() {
                            let frame: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                            match frame.request {
                                ClientRequest::AcknowledgeChatClose { receipt } => {
                                    received.push(receipt);
                                    write_frame(
                                        &mut stream,
                                        &ServerEnvelope {
                                            version: PROTOCOL_VERSION,
                                            request_id: Some(frame.request_id),
                                            proof: proof.clone(),
                                            message: ServerMessage::Response {
                                                response: ServerResponse::Accepted,
                                            },
                                        },
                                    )
                                    .unwrap();
                                }
                                other => panic!("unexpected request: {other:?}"),
                            }
                        }
                        assert!(read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none());
                        received
                    })
                }

                // Remote primary (bound listeners on both its ordinary and
                // existing sockets so we prove nothing ever connects to it for
                // the other device's receipt).
                let (remote_primary, primary_existing_listener) =
                    cagents::device::test_support::ExistingOnlyDevice::select(root).unwrap();
                std::mem::forget(remote_primary);
                primary_existing_listener.set_nonblocking(true).unwrap();
                let primary_socket = crate::device::registry().primary().socket_path().unwrap();
                let primary_ordinary_listener = UnixListener::bind(&primary_socket).unwrap();
                primary_ordinary_listener.set_nonblocking(true).unwrap();

                // Bind this computer's local daemon socket (our non-primary device).
                let local_id: crate::device::DeviceId =
                    "8e1d7f26-3c0a-4f59-b2d4-6a9b0c1e5f73".parse().unwrap();
                let local_device = DeviceKey::Device(local_id);
                let local_socket = crate::terminal::ipc::local_daemon_socket_path().unwrap();
                std::fs::create_dir_all(local_socket.parent().unwrap()).unwrap();
                let local_listener = UnixListener::bind(&local_socket).unwrap();

                let database = root.join("window.sqlite3");
                let (writer, _) =
                    crate::session::SessionRuntime::open(&database, BootId::new("ack-device"))
                        .unwrap();
                let mut app = crate::app::tests::context_inspector_test_app(false);
                app.session = Some(writer);
                let checkout = root.join("checkout");
                std::fs::create_dir_all(&checkout).unwrap();

                // Read a finished receipt on the non-primary device while it
                // is still unconnected (away).
                let (_, target, _) = closing_chat(&mut app, &checkout);
                let remote_receipt = {
                    let closing = app.chat_ui.background_closes.get_mut(&target).unwrap();
                    closing.device = local_device;
                    closing.awaiting_acceptance = false;
                    closing.receipt.unwrap()
                };
                let task = app.background_close_outcome(
                    target,
                    remote_receipt,
                    Ok(ChatCloseOutcome::Finished(Ok(()))),
                );
                assert!(run_task(task).is_empty());
                assert_eq!(
                    app.durable
                        .pending_chat_close_acknowledgements
                        .device(&remote_receipt),
                    Some(local_device)
                );

                // Launch while that device is still away: stays pending,
                // nothing connects to the primary.
                let launch = app.resume_stopping_chats();
                assert!(run_task(launch).is_empty());
                assert_eq!(
                    app.durable
                        .pending_chat_close_acknowledgements
                        .device(&remote_receipt),
                    Some(local_device)
                );
                assert_eq!(
                    primary_ordinary_listener.accept().unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
                assert_eq!(
                    primary_existing_listener.accept().unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );

                // Also verify that if the device is bound but health says it is
                // away, it still stays pending and touches neither daemon.
                cagents::device::test_support::record_local_device_id(local_id);
                let away_health = Arc::new(
                    [(
                        local_device,
                        State::Unreachable {
                            since: std::time::SystemTime::now(),
                        },
                    )]
                    .into_iter()
                    .collect(),
                );
                let task = app.device_health_changed(away_health);
                assert!(run_task(task).is_empty());
                assert_eq!(app.acknowledge_saved_chat_closes().units(), 0);
                assert_eq!(
                    app.durable
                        .pending_chat_close_acknowledgements
                        .device(&remote_receipt),
                    Some(local_device)
                );

                // Once the device answers again, `device_health_changed` ->
                // `resume_stopping_chats_on` sends the acknowledgement to THAT
                // device's daemon and clears it once confirmed.
                let server = serve_acks(local_listener, vec![remote_receipt]);
                let task = app.device_health_changed(Arc::new(
                    [(local_device, State::Responsive)].into_iter().collect(),
                ));
                let messages = run_task(task);
                assert_eq!(server.join().unwrap(), vec![remote_receipt]);
                assert_eq!(messages.len(), 1);
                for message in messages {
                    drop(app.update(message));
                }
                assert!(app.durable.pending_chat_close_acknowledgements.is_empty());

                // The primary never saw a single connection.
                assert_eq!(
                    primary_ordinary_listener.accept().unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
                assert_eq!(
                    primary_existing_listener.accept().unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );

                // Primary receipts still go to the primary in ascending UUID
                // order even while another device's receipt stays pending.
                let primary_a = Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
                let primary_b = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
                let still_away = crate::app::device_keys::away();
                let away_receipt = Uuid::new_v4();
                let pending =
                    &mut Arc::make_mut(&mut app.durable).pending_chat_close_acknowledgements;
                pending.insert(primary_b, DeviceKey::Primary);
                pending.insert(primary_a, DeviceKey::Primary);
                pending.insert(away_receipt, still_away);
                app.save_snapshot();

                primary_ordinary_listener.set_nonblocking(false).unwrap();
                let primary_server =
                    serve_acks(primary_ordinary_listener, vec![primary_a, primary_b]);
                let task = app.acknowledge_saved_chat_closes();
                let messages = run_task(task);
                assert_eq!(primary_server.join().unwrap(), vec![primary_a, primary_b]);
                for message in messages {
                    drop(app.update(message));
                }
                assert_eq!(
                    app.durable.pending_chat_close_acknowledgements,
                    [(away_receipt, still_away)].into_iter().collect()
                );

                // Two connected devices acknowledged in the same batch both
                // succeed concurrently without contending on the window
                // snapshot lock, each receiving only its own receipts.
                let primary_c = Uuid::new_v4();
                let local_c = Uuid::new_v4();
                let _ = std::fs::remove_file(&primary_socket);
                let _ = std::fs::remove_file(&local_socket);
                let both_primary = serve_acks(
                    UnixListener::bind(&primary_socket).unwrap(),
                    vec![primary_c],
                );
                let both_local =
                    serve_acks(UnixListener::bind(&local_socket).unwrap(), vec![local_c]);
                let pending =
                    &mut Arc::make_mut(&mut app.durable).pending_chat_close_acknowledgements;
                pending.insert(primary_c, DeviceKey::Primary);
                pending.insert(local_c, local_device);
                app.save_snapshot();

                let task = app.acknowledge_saved_chat_closes();
                let messages = run_task(task);
                assert_eq!(both_primary.join().unwrap(), vec![primary_c]);
                assert_eq!(both_local.join().unwrap(), vec![local_c]);
                assert_eq!(messages.len(), 2);
                for message in messages {
                    drop(app.update(message));
                }
                assert_eq!(
                    app.durable.pending_chat_close_acknowledgements,
                    [(away_receipt, still_away)].into_iter().collect()
                );
            },
        );
    }

    /// A non-primary device whose acknowledgement fails while health still says
    /// it answers backs off with a live retry generation, overtakes stale
    /// retries when health reports it back, and stops retrying while health
    /// knows it is away without losing the pending receipt.
    #[test]
    fn a_remote_devices_failed_acknowledgement_retries_and_waits_while_away() {
        in_own_process(
            "app::chat_ui::background_close::tests::a_remote_devices_failed_acknowledgement_retries_and_waits_while_away",
            |root| {
                use crate::daemon_health::State;
                let health = |state: State, device: DeviceKey| {
                    Arc::new([(device, state)].into_iter().collect())
                };
                let away_state = || State::Unreachable {
                    since: std::time::SystemTime::now(),
                };
                let (remote_primary, listener) =
                    cagents::device::test_support::ExistingOnlyDevice::select(root).unwrap();
                std::mem::forget(remote_primary);
                drop(listener);
                let local_id: crate::device::DeviceId =
                    "9f2e8a37-4d1b-4c6a-8e3f-7b0c1d2e3f4a".parse().unwrap();
                let device = DeviceKey::Device(local_id);
                cagents::device::test_support::record_local_device_id(local_id);

                let database = root.join("window.sqlite3");
                let (writer, _) = crate::session::SessionRuntime::open(
                    &database,
                    crate::model::BootId::new("ack-retry"),
                )
                .unwrap();
                let mut app = crate::app::tests::context_inspector_test_app(false);
                app.session = Some(writer);
                let receipt = Uuid::new_v4();
                Arc::make_mut(&mut app.durable)
                    .pending_chat_close_acknowledgements
                    .insert(receipt, device);

                // Before launch, health answering leaves acknowledgements to launch.
                assert_eq!(
                    app.device_health_changed(health(State::Responsive, device))
                        .units(),
                    0
                );
                assert!(
                    !app.chat_ui
                        .chat_close_acknowledgements_pending
                        .contains_key(&device)
                );

                // Launch sends the acknowledgement for the connected device.
                let launch = app.resume_stopping_chats();
                assert!(launch.units() > 0);
                assert!(
                    app.chat_ui
                        .chat_close_acknowledgements_pending
                        .get(&device)
                        .is_some_and(|state| state.in_flight)
                );
                drop(launch);

                // Failing while health still says answering schedules a retry.
                let retry_timer =
                    app.update(Message::ChatUi(Action::ChatCloseAcknowledgementsFinished {
                        device,
                        attempted: [receipt].into(),
                        acknowledged: Vec::new(),
                        retry: true,
                    }));
                assert!(retry_timer.units() > 0);
                drop(retry_timer);
                let first_gen = app
                    .chat_ui
                    .chat_close_acknowledgements_pending
                    .get(&device)
                    .filter(|state| !state.in_flight)
                    .and_then(|state| state.retry_generation)
                    .expect("a retry is due");

                // Health notices it went away and comes back: sends immediately
                // and makes the earlier retry generation stale.
                drop(app.device_health_changed(health(away_state(), device)));
                let resumed = app.device_health_changed(health(State::Responsive, device));
                assert!(resumed.units() > 0);
                assert!(
                    app.chat_ui
                        .chat_close_acknowledgements_pending
                        .get(&device)
                        .is_some_and(|state| state.in_flight && state.retry_generation.is_none())
                );
                drop(resumed);

                // Stale timer does nothing.
                assert_eq!(
                    app.update(Message::ChatUi(Action::RetryChatCloseAcknowledgements(
                        device, first_gen
                    )))
                    .units(),
                    0
                );

                // If health reports it went away before the in-flight attempt
                // finishes with failure, no timer is scheduled and the receipt
                // stays pending until it answers again.
                drop(app.device_health_changed(health(away_state(), device)));
                let after_away =
                    app.update(Message::ChatUi(Action::ChatCloseAcknowledgementsFinished {
                        device,
                        attempted: [receipt].into(),
                        acknowledged: Vec::new(),
                        retry: true,
                    }));
                assert_eq!(after_away.units(), 0);
                assert!(
                    !app.chat_ui
                        .chat_close_acknowledgements_pending
                        .contains_key(&device)
                );
                assert_eq!(
                    app.durable
                        .pending_chat_close_acknowledgements
                        .device(&receipt),
                    Some(device)
                );

                // After entry removal and a fresh failure cycle, the new retry
                // gets a strictly newer generation so `first_gen` stays stale.
                let resumed = app.device_health_changed(health(State::Responsive, device));
                assert!(resumed.units() > 0);
                drop(resumed);
                let second_timer =
                    app.update(Message::ChatUi(Action::ChatCloseAcknowledgementsFinished {
                        device,
                        attempted: [receipt].into(),
                        acknowledged: Vec::new(),
                        retry: true,
                    }));
                assert!(second_timer.units() > 0);
                drop(second_timer);
                let second_gen = app
                    .chat_ui
                    .chat_close_acknowledgements_pending
                    .get(&device)
                    .and_then(|state| state.retry_generation)
                    .expect("a second retry is due");
                assert_ne!(second_gen, first_gen);
                assert_eq!(
                    app.update(Message::ChatUi(Action::RetryChatCloseAcknowledgements(
                        device, first_gen
                    )))
                    .units(),
                    0
                );

                // If the device goes away before `second_gen` fires, firing it
                // sends nothing and prunes the idle map entry.
                drop(app.device_health_changed(health(away_state(), device)));
                assert_eq!(
                    app.update(Message::ChatUi(Action::RetryChatCloseAcknowledgements(
                        device, second_gen
                    )))
                    .units(),
                    0
                );
                assert!(
                    !app.chat_ui
                        .chat_close_acknowledgements_pending
                        .contains_key(&device)
                );

                // Answering again sends it; if it answers a second time while
                // in flight and that attempt fails, it retries immediately.
                let resumed = app.device_health_changed(health(State::Responsive, device));
                assert!(resumed.units() > 0);
                drop(resumed);
                drop(app.device_health_changed(health(away_state(), device)));
                let while_in_flight = app.device_health_changed(health(State::Responsive, device));
                assert_eq!(while_in_flight.units(), 0);
                let immediate_retry =
                    app.update(Message::ChatUi(Action::ChatCloseAcknowledgementsFinished {
                        device,
                        attempted: [receipt].into(),
                        acknowledged: Vec::new(),
                        retry: true,
                    }));
                assert!(immediate_retry.units() > 0);
                assert!(
                    app.chat_ui
                        .chat_close_acknowledgements_pending
                        .get(&device)
                        .is_some_and(|state| state.in_flight)
                );
                drop(immediate_retry);

                // Confirming clears the receipt and state.
                drop(
                    app.update(Message::ChatUi(Action::ChatCloseAcknowledgementsFinished {
                        device,
                        attempted: [receipt].into(),
                        acknowledged: vec![receipt],
                        retry: false,
                    })),
                );
                assert!(app.durable.pending_chat_close_acknowledgements.is_empty());
                assert!(
                    !app.chat_ui
                        .chat_close_acknowledgements_pending
                        .contains_key(&device)
                );
            },
        );
    }

    /// Runs `test` in a process of its own, which may record this computer's
    /// daemon's device ID or select another primary: both are process-wide.
    fn in_own_process(name: &str, test: impl FnOnce(&Path)) {
        const MARKER: &str = "CAGENTS_TEST_CLOSE_DEVICE";
        let Some(root) = std::env::var_os(MARKER).map(PathBuf::from) else {
            let root = cagents::test_fixture::tempdir().unwrap();
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env_clear()
                .env(MARKER, root.path())
                .env("HOME", root.path())
                .env("XDG_RUNTIME_DIR", root.path())
                .output()
                .unwrap();
            assert!(
                child.status.success()
                    && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
                "{}{}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr),
            );
            return;
        };
        test(&root);
    }

    /// In a process of its own, a window whose primary is another device,
    /// with a chat on this computer, whose daemon hasn't reported its ID
    /// yet, closed: its stop is parked, waiting for this computer.
    fn parked_on_this_computer(root: &Path) -> (Cagents, CardId, chat::Session, DeviceKey) {
        use crate::app::device_keys::place_card_on;
        let (device, listener) =
            cagents::device::test_support::ExistingOnlyDevice::select(root).unwrap();
        std::mem::forget(device);
        drop(listener);
        let id: crate::device::DeviceId = "8e1d7f26-3c0a-4f59-b2d4-6a9b0c1e5f73".parse().unwrap();
        let device = DeviceKey::Device(id);
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = root.join("checkout");
        std::fs::create_dir_all(&directory).unwrap();
        let card = super::super::tests::live_chat_in(
            &mut app,
            Provider::Codex,
            &directory,
            Some("7c50b3a3-6f7c-4a41-b4f9-cab5307e692a"),
        );
        let session = app.chat_return_session(card).unwrap();
        place_card_on(&mut app, card, device);
        drop(app.update(Message::CloseCard(card)));
        let target = app.background_close_for_test(card).expect("the stop waits");
        assert!(app.chat_ui.background_closes[&target].parked);
        (app, card, session, device)
    }

    fn saved_receipt(app: &Cagents, session: &chat::Session) -> Option<Uuid> {
        app.durable
            .stopping_chats
            .iter()
            .find(|stopping| stopping.session.id == session.id)
            .and_then(|stopping| stopping.close_receipt)
    }

    /// A stop parked while its device was away is submitted there once,
    /// when that device answers again after the window opened, and the pane
    /// that reopened it meanwhile waits for it throughout: here, this
    /// computer while the window's primary is another.
    #[test]
    fn a_stop_is_sent_once_when_its_device_answers_again() {
        in_own_process(
            "app::chat_ui::background_close::tests::a_stop_is_sent_once_when_its_device_answers_again",
            |root| {
                use crate::daemon_health::State;
                let (mut app, card, session, device) = parked_on_this_computer(root);
                drop(app.reopen_closed_pane(card));
                let reopened = app.workspace.focused().expect("a waiting pane");
                assert!(app.holds_reopen(reopened));
                // The window opens while the device is still away.
                drop(app.resume_stopping_chats());
                let target = app.background_close_for_test(card).unwrap();
                assert!(app.chat_ui.background_closes[&target].parked);
                assert_eq!(saved_receipt(&app, &session), None);

                // This computer reports its ID, and answers: its stop is
                // submitted there, with its receipt saved first.
                cagents::device::test_support::record_local_device_id(device_id(device));
                assert_eq!(
                    crate::device::registry().resolve(device),
                    Ok(crate::device::DeviceEndpoint::LOCAL)
                );
                drop(app.device_health_changed(Arc::new(
                    [(device, State::Responsive)].into_iter().collect(),
                )));
                let closing = &app.chat_ui.background_closes[&target];
                assert!(!closing.parked);
                assert!(closing.awaiting_acceptance);
                let receipt = saved_receipt(&app, &session).expect("its receipt is saved");
                assert_eq!(closing.receipt, Some(receipt));
                assert!(app.holds_reopen(reopened));
                assert!(!app.has_close_failure_notices());

                // Hearing from it again, or launch, sends nothing more.
                drop(app.resume_stopping_chats_on(device));
                drop(app.resume_stopping_chats());
                assert_eq!(app.chat_ui.background_closes.len(), 1);
                assert_eq!(
                    app.chat_ui.background_closes[&target].receipt,
                    Some(receipt)
                );
                assert_eq!(saved_receipt(&app, &session), Some(receipt));
            },
        );
    }

    /// A device that answers before the window has opened asks for nothing:
    /// the window's launch resumes every saved stop, once.
    #[test]
    fn a_device_answering_before_the_window_opens_leaves_its_stops_to_launch() {
        in_own_process(
            "app::chat_ui::background_close::tests::a_device_answering_before_the_window_opens_leaves_its_stops_to_launch",
            |root| {
                use crate::daemon_health::State;
                let (mut app, card, session, device) = parked_on_this_computer(root);
                let target = app.background_close_for_test(card).unwrap();
                cagents::device::test_support::record_local_device_id(device_id(device));
                drop(app.device_health_changed(Arc::new(
                    [(device, State::Responsive)].into_iter().collect(),
                )));
                assert!(app.chat_ui.background_closes[&target].parked);
                assert_eq!(saved_receipt(&app, &session), None);

                drop(app.resume_stopping_chats());
                let receipt = saved_receipt(&app, &session).expect("launch submits it");
                let closing = &app.chat_ui.background_closes[&target];
                assert!(!closing.parked);
                assert_eq!(closing.receipt, Some(receipt));
                drop(app.resume_stopping_chats_on(device));
                assert_eq!(app.chat_ui.background_closes.len(), 1);
                assert_eq!(saved_receipt(&app, &session), Some(receipt));
            },
        );
    }

    /// A closed pane its view kept, whose chat stopped on another computer,
    /// waits out of sight at launch until that computer is connected and says
    /// whether the chat runs again. A try that can't reach it settles nothing
    /// either, and no stop is sent again. This one doesn't run, so the pane
    /// goes.
    #[test]
    fn a_kept_closed_pane_goes_once_its_computer_says_it_stopped() {
        kept_closed_pane_waits_for(
            "app::chat_ui::background_close::tests::a_kept_closed_pane_goes_once_its_computer_says_it_stopped",
            |_| RunsAgain::No,
            false,
        );
    }

    /// As above, but the chat runs again, so the pane comes back.
    #[test]
    fn a_kept_closed_pane_returns_once_its_computer_says_it_runs() {
        kept_closed_pane_waits_for(
            "app::chat_ui::background_close::tests::a_kept_closed_pane_returns_once_its_computer_says_it_runs",
            |session| RunsAgain::Yes(Some(Box::new(session))),
            true,
        );
    }

    /// As above, where what runs can't be shown as a chat.
    #[test]
    fn a_kept_closed_pane_returns_for_a_chat_without_a_console() {
        kept_closed_pane_waits_for(
            "app::chat_ui::background_close::tests::a_kept_closed_pane_returns_for_a_chat_without_a_console",
            |_| RunsAgain::Yes(None),
            true,
        );
    }

    /// One answer per process: a window is large, and a test's stack holds
    /// few of them.
    fn kept_closed_pane_waits_for(name: &str, answer: fn(chat::Session) -> RunsAgain, stays: bool) {
        in_own_process(name, |root| {
            use crate::daemon_health::State;
            let (session, device, mut stopping) = stop_parked_on_this_computer(root);
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = CardId::new();
            let durable = Arc::make_mut(&mut app.durable);
            durable.cards.push(CardState {
                id: card,
                generation: 0,
                title: "Fix sign-in".into(),
                kind: CardKind::Chat(session.clone()),
                width_fraction: 0.5,
                existence: Existence::Open,
            });
            assert_eq!(stopping.device_key(), device);
            stopping.card = card;
            stopping.stopped = true;
            durable.stopping_chats.push(stopping);
            app.workspace = Cagents::rebuild_workspace(&app.durable);
            drop(app.resume_stopping_chats());
            let target = app.background_close_for_test(card).expect("it waits");
            let open = |app: &Cagents| {
                app.card_state(card)
                    .is_some_and(|state| state.existence.is_open())
            };
            let waits = |app: &Cagents| {
                assert!(app.chat_ui.background_closes[&target].parked);
                assert!(open(app) && app.returned_close_is_hidden(card));
                assert!(app.durable.stopping_chats[0].stopped, "saved for the next");
                assert_eq!(saved_receipt(app, &session), None);
                assert!(app.stop_notices().is_empty());
            };
            waits(&app);

            // Its computer connects, and is asked then.
            cagents::device::test_support::record_local_device_id(device_id(device));
            drop(app.device_health_changed(Arc::new(
                [(device, State::Responsive)].into_iter().collect(),
            )));
            let closing = &app.chat_ui.background_closes[&target];
            assert!(!closing.parked && closing.checking, "it is asked");
            assert_eq!(closing.receipt, None, "no stop is sent");
            assert!(open(&app));

            // It couldn't be reached after all, and is asked again.
            let unanswered = RunsAgain::Unanswered("connection refused".into());
            drop(app.earlier_stop_checked(target, unanswered));
            waits(&app);
            let due = app.chat_ui.background_closes[&target].retry.generation;
            drop(app.retry_parked_stop(target, due));
            let closing = &app.chat_ui.background_closes[&target];
            assert!(!closing.parked && closing.receipt.is_none());

            drop(app.earlier_stop_checked(target, answer(session.clone())));
            assert!(app.background_close_for_test(card).is_none());
            let in_sight = open(&app) && !app.returned_close_is_hidden(card);
            assert_eq!(in_sight, stays);
            if stays {
                assert!(app.durable.stopping_chats.is_empty());
            }
        });
    }

    /// What `parked_on_this_computer` leaves saved. Its window is gone when
    /// this returns.
    #[inline(never)]
    fn stop_parked_on_this_computer(root: &Path) -> (chat::Session, DeviceKey, StoppingChat) {
        let (app, _, session, device) = parked_on_this_computer(root);
        (session, device, app.durable.stopping_chats[0].clone())
    }

    /// A device already connected that stops answering is waited for like
    /// one never connected: a stop its health knows it can't take is
    /// parked, a hand-off that can't reach it parks unsent rather than
    /// fail, and a receipt it can't be asked for waits for it rather than
    /// be read every few seconds. Each goes on when it answers again.
    #[test]
    fn a_connected_device_that_stops_answering_is_waited_for() {
        in_own_process(
            "app::chat_ui::background_close::tests::a_connected_device_that_stops_answering_is_waited_for",
            |root| {
                use crate::daemon_health::State;
                let health = |state: State, device: DeviceKey| {
                    Arc::new([(device, state)].into_iter().collect())
                };
                let away = || State::Unreachable {
                    since: std::time::SystemTime::now(),
                };
                let (mut app, card, session, device) = parked_on_this_computer(root);
                cagents::device::test_support::record_local_device_id(device_id(device));
                let target = app.background_close_for_test(card).unwrap();
                // Connected, but its health says it doesn't answer: launch
                // leaves the stop parked, unsent.
                drop(app.device_health_changed(health(away(), device)));
                drop(app.resume_stopping_chats());
                assert!(app.chat_ui.background_closes[&target].parked);
                assert_eq!(saved_receipt(&app, &session), None);
                assert!(app.close_endpoint_now(device).is_none());

                // It answers: the stop is sent.
                drop(app.device_health_changed(health(State::Responsive, device)));
                let closing = &app.chat_ui.background_closes[&target];
                assert!(!closing.parked && closing.awaiting_acceptance);
                assert!(saved_receipt(&app, &session).is_some());

                // The hand-off can't reach it: never asked, the stop parks
                // without its receipt, offering to keep it running, and
                // nothing is refused.
                let unreachable = |app: &mut Cagents| {
                    drop(app.background_close_accepted(
                        target,
                        CloseHandoff::Unreachable("connection refused".into()),
                    ));
                };
                let retry = |app: &Cagents| {
                    let retry = &app.chat_ui.background_closes[&target].retry;
                    (retry.generation, retry.failures)
                };
                let sent = |app: &Cagents| {
                    let closing = &app.chat_ui.background_closes[&target];
                    !closing.parked && closing.awaiting_acceptance
                };
                let (before, _) = retry(&app);
                unreachable(&mut app);
                let closing = &app.chat_ui.background_closes[&target];
                assert!(closing.parked && !closing.awaiting_acceptance);
                assert_eq!(closing.receipt, None);
                assert_eq!(saved_receipt(&app, &session), None);
                assert!(app.has_parked_stop_notices());
                assert!(!app.has_close_failure_notices());
                assert!(app.refused_close_of(&session).is_none());
                // Its health still says it answers, so a retry is due.
                let (first, failures) = retry(&app);
                assert_eq!((first, failures), (before + 1, 1));

                // Its health notices it went away and it comes back: that
                // resume sends the stop and overtakes the retry, which does
                // nothing when it comes due, so one chain runs.
                drop(app.device_health_changed(health(away(), device)));
                drop(app.device_health_changed(health(State::Responsive, device)));
                assert!(sent(&app));
                let receipt = saved_receipt(&app, &session).expect("sent");
                drop(app.update(Message::ChatUi(Action::RetryParkedStop(target, first))));
                assert!(sent(&app));
                assert_eq!(saved_receipt(&app, &session), Some(receipt));
                // Failing again, the next retry waits longer, and only it
                // is live.
                unreachable(&mut app);
                let (second, failures) = retry(&app);
                assert_eq!(failures, 2);
                assert_ne!(second, first);
                drop(app.update(Message::ChatUi(Action::RetryParkedStop(target, first))));
                assert!(app.chat_ui.background_closes[&target].parked);
                drop(app.update(Message::ChatUi(Action::RetryParkedStop(target, second))));
                assert!(sent(&app));

                // Once its health knows it's away, a failure schedules no
                // retry: its return resumes the stop.
                drop(app.device_health_changed(health(away(), device)));
                let (pending, _) = retry(&app);
                unreachable(&mut app);
                assert!(app.chat_ui.background_closes[&target].parked);
                assert_eq!(retry(&app).0, pending, "no retry is scheduled");
                drop(app.device_health_changed(health(State::Responsive, device)));
                assert!(sent(&app));
                let receipt = saved_receipt(&app, &session).expect("sent again");
                assert_eq!(
                    app.chat_ui.background_closes[&target].receipt,
                    Some(receipt)
                );

                // Accepted, then its receipt can't be read once its health
                // says it went away: the receipt waits for it.
                drop(app.background_close_accepted(target, CloseHandoff::Accepted));
                drop(app.device_health_changed(health(away(), device)));
                drop(app.background_close_outcome(target, receipt, unread()));
                let closing = &app.chat_ui.background_closes[&target];
                assert!(closing.parked);
                assert_eq!(closing.receipt, Some(receipt));
                assert_eq!(saved_receipt(&app, &session), Some(receipt));
                assert!(!app.has_close_failure_notices());
                // It answers again: the receipt is read there.
                drop(app.device_health_changed(health(State::Responsive, device)));
                assert!(!app.chat_ui.background_closes[&target].parked);
            },
        );
    }

    /// A device that answers by its health but can't be reached is tried
    /// again after 5 s, doubling with each failure in a row up to a minute,
    /// and each retry scheduled makes the one before it stale.
    #[test]
    fn retries_back_off_and_only_the_latest_is_live() {
        let mut retry = ParkedRetry::default();
        let scheduled: Vec<_> = (0..7).map(|_| retry.next()).collect();
        assert_eq!(
            scheduled
                .iter()
                .map(|(_, delay)| delay.as_secs())
                .collect::<Vec<_>>(),
            [5, 10, 20, 40, 60, 60, 60]
        );
        let generations: std::collections::HashSet<_> = scheduled
            .iter()
            .map(|(generation, _)| *generation)
            .collect();
        assert_eq!(generations.len(), scheduled.len());
        assert_eq!(retry.generation, scheduled.last().unwrap().0);
        retry.overtake();
        assert_ne!(retry.generation, scheduled.last().unwrap().0);
    }

    /// An outcome that couldn't be read yet.
    fn unread() -> Result<ChatCloseOutcome, ChatCloseConnectError> {
        Err(ChatCloseConnectError::Unanswered("gone".into()))
    }

    /// A stop whose outcome can never be read was still accepted: the person
    /// hears that nobody can tell, not that it failed, and can stop it again
    /// or look. Its receipt stays, and the next window reads it again.
    #[test]
    fn an_outcome_that_can_never_be_read_is_reported() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let (card, target, source) = closing_chat(&mut app, directory.path());
        let receipt = saved_receipt(&app, &source).expect("saved as it was sent");
        drop(app.background_close_accepted(target, CloseHandoff::Accepted));
        drop(app.background_close_outcome(target, receipt, unread()));
        assert!(app.chat_ui.background_closes.contains_key(&target));
        assert!(!app.has_close_failure_notices());

        let reason = "Cagents and its background service are different versions.";
        let refused = || Err(ChatCloseConnectError::Refused(reason.into()));
        drop(app.background_close_outcome(target, receipt, refused()));
        assert!(app.chat_ui.background_closes.is_empty());
        assert_eq!(saved_receipt(&app, &source), Some(receipt));
        assert!(app.durable.pending_chat_close_acknowledgements.is_empty());
        assert_eq!(said(&mut app), None);
        let notice = app.stop_notice(source.id).expect("the person is told");
        assert_eq!(notice.severity, NoticeSeverity::Error);
        assert!(
            notice.message.starts_with("Cagents can't tell whether"),
            "{}",
            notice.message
        );
        assert_eq!(notice.details.as_deref(), Some(reason));
        assert_eq!(offered(&app, source.id), ["Stop it", "Open"]);

        // The next window reads it again. One the person had dismissed stays
        // so while nothing changed.
        Arc::make_mut(&mut app.durable).stopping_chats[0].dismissed = true;
        drop(app.resume_stopping_chats());
        let target = app.background_close_for_test(card).expect("read again");
        assert_eq!(app.durable.stopping_chats[0].refused, None);
        assert_eq!(
            app.chat_ui.background_closes[&target].receipt,
            Some(receipt)
        );
        drop(app.background_close_outcome(target, receipt, refused()));
        assert!(app.durable.stopping_chats[0].dismissed);
        assert_eq!(saved_receipt(&app, &source), Some(receipt));

        // A definite answer is news all the same.
        for (answer, told) in [
            (ChatCloseOutcome::Missing, "no record"),
            (
                ChatCloseOutcome::Finished(Err("still busy".into())),
                "still busy",
            ),
        ] {
            let saved = Arc::clone(&app.durable);
            drop(app.resume_stopping_chats());
            let target = app.background_close_for_test(card).expect("read again");
            drop(app.background_close_outcome(target, receipt, Ok(answer)));
            let notice = app.stop_notice(source.id).expect("the person is told");
            let details = notice.details.as_deref().unwrap_or_default();
            assert!(details.contains(told), "{details}");
            app.durable = saved;
        }

        // Stop it and Open give up on reading it, so the daemon needn't keep
        // the outcome.
        for again in [true, false] {
            let saved = Arc::clone(&app.durable);
            if again {
                drop(app.stop_refused_chat(source.id));
                let receipt_now = saved_receipt(&app, &source);
                assert!(receipt_now.is_some() && receipt_now != Some(receipt));
                app.chat_ui.background_closes.clear();
            } else {
                assert!(app.take_close_failure(source.id).is_some());
            }
            assert!(
                app.durable
                    .pending_chat_close_acknowledgements
                    .contains(&receipt)
            );
            app.durable = saved;
        }

        // Once it can be read, it settles as any other.
        drop(app.resume_stopping_chats());
        let target = app.background_close_for_test(card).expect("read again");
        drop(app.background_close_outcome(target, receipt, Ok(ChatCloseOutcome::Finished(Ok(())))));
        assert!(
            app.durable
                .pending_chat_close_acknowledgements
                .contains(&receipt)
        );
        // An earlier window asked for it, so whether it runs again is asked
        // too, and that only by a window that closes meanwhile.
        let saved = &app.durable.stopping_chats[0];
        assert!(saved.stopped && saved.close_receipt.is_none());
        drop(app.update(Message::ChatUi(Action::EarlierStopChecked(
            target,
            RunsAgain::No,
        ))));
        assert!(app.durable.stopping_chats.is_empty());
    }

    /// A stop whose outcome couldn't be read, dismissed, stays dismissed when
    /// the window that reads it again closes before the answer.
    #[test]
    fn an_unread_stop_stays_dismissed_over_a_window_closed_before_the_answer() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let (card, target, source) = closing_chat(&mut app, directory.path());
        let receipt = saved_receipt(&app, &source).unwrap();
        drop(app.background_close_accepted(target, CloseHandoff::Accepted));
        let refused = || Err(ChatCloseConnectError::Refused("another version".into()));
        drop(app.background_close_outcome(target, receipt, refused()));
        assert!(app.has_close_failure_notices());
        drop(app.update(Message::ChatUi(Action::DismissCloseFailure(source.id))));
        assert!(!app.has_close_failure_notices());

        let mut saved = Arc::clone(&app.durable);
        for _ in 0..2 {
            // Closes before the receipt is read.
            let mut next = crate::app::tests::context_inspector_test_app(false);
            next.durable = saved;
            drop(next.resume_stopping_chats());
            saved = Arc::clone(&next.durable);
        }
        let mut last = crate::app::tests::context_inspector_test_app(false);
        last.durable = saved;
        drop(last.resume_stopping_chats());
        let target = last.background_close_for_test(card).expect("read again");
        drop(last.background_close_outcome(target, receipt, refused()));
        assert!(!last.has_close_failure_notices(), "the person was told");

        // Asked for again, it is a stop of its own, whose failure is news.
        drop(last.stop_refused_chat(source.id));
        assert!(!last.durable.stopping_chats[0].told_unread);
    }

    /// The service can also answer that it doesn't know how a stop went. That
    /// isn't said to be a failed stop either.
    #[test]
    fn a_stop_the_service_lost_track_of_is_not_said_to_have_failed() {
        let unrecorded =
            "The background service has no usable record of whether this chat stopped.";
        for (reason, unknown, details) in [
            (ChatCloseOutcome::UNRECORDED, true, unrecorded),
            // As older services say it.
            (
                "The daemon stopped before it recorded whether this chat closed.",
                true,
                unrecorded,
            ),
            (
                "The provider refused to stop",
                false,
                "The provider refused to stop",
            ),
        ] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let directory = tempfile::tempdir().unwrap();
            let (_, target, source) = closing_chat(&mut app, directory.path());
            let receipt = saved_receipt(&app, &source).unwrap();
            drop(app.background_close_accepted(target, CloseHandoff::Accepted));
            drop(app.background_close_outcome(
                target,
                receipt,
                Ok(ChatCloseOutcome::Finished(Err(reason.into()))),
            ));
            assert_eq!(saved_receipt(&app, &source), None);
            let notice = app.stop_notice(source.id).expect("the person is told");
            assert_eq!(
                notice.message.starts_with("Cagents can't tell whether"),
                unknown,
                "{}",
                notice.message
            );
            assert_eq!(notice.details.as_deref(), Some(details));
        }
    }

    /// A stop that keeps failing says why, once it is more than a restart,
    /// while it waits and while it is tried.
    #[test]
    fn a_stop_that_keeps_failing_says_why() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let (_, target, source) = closing_chat(&mut app, directory.path());
        let details = |app: &Cagents| {
            app.stop_notice(source.id)
                .expect("the person is told")
                .details
                .map(|details| details.into_owned())
        };
        for failures in 1..=PARKED_RETRY_EXPLAINED {
            drop(app.background_close_accepted(
                target,
                CloseHandoff::Unreachable("another version".into()),
            ));
            let retry = &app.chat_ui.background_closes[&target].retry;
            assert_eq!(retry.failures, failures);
            let due = retry.generation;
            let why = (failures == PARKED_RETRY_EXPLAINED).then(|| "another version".to_owned());
            assert_eq!(details(&app), why, "waiting, after {failures}");
            drop(app.update(Message::ChatUi(Action::RetryParkedStop(target, due))));
            assert!(app.chat_ui.background_closes[&target].awaiting_acceptance);
            assert_eq!(details(&app), why, "trying, after {failures}");
        }
    }

    /// The primary is never waited for: a close it can't take settles as
    /// it always has.
    #[test]
    fn the_primary_is_asked_as_it_always_was() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let (_, target, source) = closing_chat(&mut app, directory.path());
        assert!(!Cagents::waits_for_device(DeviceKey::Primary));
        assert_eq!(
            app.close_endpoint_now(DeviceKey::Primary),
            Some(crate::device::registry().primary())
        );
        let receipt = app.chat_ui.background_closes[&target].receipt.unwrap();
        drop(app.background_close_accepted(target, CloseHandoff::Accepted));
        drop(app.background_close_outcome(target, receipt, unread()));
        assert!(!app.chat_ui.background_closes[&target].parked);
        assert_eq!(saved_receipt(&app, &source), Some(receipt));
    }

    fn said(app: &mut Cagents) -> Option<(NoticeSeverity, String)> {
        app.report_status_notice();
        let entry = app.notices.recent().next()?;
        Some((entry.notice.severity, entry.notice.message.clone()))
    }

    /// This computer's daemon being slow to take a stop refuses nothing: the
    /// stop is tried again, the person is told it hasn't stopped, through
    /// each try, and hears when it has.
    #[test]
    fn a_stop_this_computer_was_too_slow_to_take_is_sent_again() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let (_, target, source) = closing_chat(&mut app, directory.path());
        let first = saved_receipt(&app, &source).expect("saved as it was sent");
        assert_eq!(
            app.unsettled_stop_severity(),
            None,
            "an ordinary close is quiet"
        );
        for _ in 0..2 {
            drop(app.background_close_accepted(
                target,
                CloseHandoff::Unreachable("did not answer".into()),
            ));
            let closing = &app.chat_ui.background_closes[&target];
            assert!(closing.parked);
            assert_eq!(saved_receipt(&app, &source), None);
            assert!(!app.has_close_failure_notices());
            assert_eq!(app.unsettled_stop_severity(), Some(NoticeSeverity::Warning));
            assert_eq!(app.stop_notices().len(), 1);

            let due = closing.retry.generation;
            drop(app.update(Message::ChatUi(Action::RetryParkedStop(target, due))));
            assert!(app.chat_ui.background_closes[&target].awaiting_acceptance);
            assert!(saved_receipt(&app, &source).is_some_and(|sent| sent != first));
            assert_eq!(app.unsettled_stop_severity(), Some(NoticeSeverity::Warning));
            assert_eq!(app.stop_notices().len(), 1);
        }
        assert_eq!(said(&mut app), None);
        drop(app.background_close_accepted(target, CloseHandoff::AlreadyStopped));
        assert_eq!(app.unsettled_stop_severity(), None);
        let (severity, message) = said(&mut app).expect("the person hears it stopped");
        assert_eq!(severity, NoticeSeverity::Success);
        assert!(message.starts_with("Stopped "), "{message}");
    }

    /// A chat closed as `closing_chat` does while nothing answers for this
    /// computer: its stop is kept, unsent.
    fn unsent_stop(app: &mut Cagents, path: &Path) -> (CardId, Target, chat::Session) {
        let (card, target, source) = closing_chat(app, path);
        app.chat_ui.stops_resumed = true;
        drop(app.background_close_accepted(target, CloseHandoff::Unreachable("away".into())));
        assert!(app.chat_ui.background_closes[&target].parked);
        (card, target, source)
    }

    /// A stop this computer's daemon couldn't be asked for goes as soon as
    /// it answers again, rather than at the next try.
    #[test]
    fn a_kept_stop_goes_when_the_primary_answers_again() {
        use crate::daemon_health::State;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let (_, target, source) = unsent_stop(&mut app, directory.path());
        drop(app.update(Message::DaemonHealth(State::Unreachable {
            since: SystemTime::now(),
        })));
        assert_eq!(saved_receipt(&app, &source), None);
        assert_eq!(app.stop_notices().len(), 1, "the person sees it waits");

        drop(app.update(Message::DaemonHealth(State::Responsive)));
        assert!(app.chat_ui.background_closes[&target].awaiting_acceptance);
        assert!(saved_receipt(&app, &source).is_some());
    }

    /// Reopening a chat whose stop this computer's daemon was never asked
    /// for takes the stop back, whether the reopen comes while it waits or
    /// while it is being tried: the pane goes to what still runs, and
    /// nothing is left to stop it later or to report.
    #[test]
    fn reopening_a_chat_takes_back_its_unsent_stop() {
        for being_tried in [false, true] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let directory = tempfile::tempdir().unwrap();
            let card = if being_tried {
                let (card, target, _) = closing_chat(&mut app, directory.path());
                drop(app.reopen_closed_pane(card));
                assert!(app.holds_reopen(app.workspace.focused().unwrap()));
                drop(
                    app.background_close_accepted(target, CloseHandoff::Unreachable("away".into())),
                );
                card
            } else {
                let (card, ..) = unsent_stop(&mut app, directory.path());
                drop(app.reopen_closed_pane(card));
                card
            };
            let reopened = app.workspace.focused().expect("the reopened pane");
            assert_ne!(reopened, card);
            assert!(app.chat_ui.background_closes.is_empty(), "{being_tried}");
            assert!(app.durable.stopping_chats.is_empty(), "{being_tried}");
            assert!(app.stop_notices().is_empty(), "{being_tried}");
            assert!(!app.holds_reopen(reopened), "{being_tried}");
            let attempt = app.chat_ui.attempt(reopened).expect("it attaches");
            assert_eq!(attempt.intent, chat::Intent::Restore, "{being_tried}");
        }
    }

    /// The next window doesn't end a chat by itself for a stop the last one
    /// never got to send, to this computer or another: it says so, and
    /// offers to stop it or open it.
    #[test]
    fn a_kept_stop_does_not_outlive_its_window() {
        use crate::app::device_keys::{away, place_card_on};
        for device in [DeviceKey::Primary, away()] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let directory = tempfile::tempdir().unwrap();
            let source = if device == DeviceKey::Primary {
                unsent_stop(&mut app, directory.path()).2
            } else {
                let card = super::super::tests::live_chat_in(
                    &mut app,
                    Provider::Codex,
                    directory.path(),
                    Some("7c50b3a3-6f7c-4a41-b4f9-cab5307e692a"),
                );
                place_card_on(&mut app, card, device);
                let source = app.chat_return_session(card).unwrap();
                drop(app.update(Message::CloseCard(card)));
                source
            };
            assert!(app.has_parked_stop_notices(), "{device:?}");

            let mut next = crate::app::tests::context_inspector_test_app(false);
            next.durable = Arc::clone(&app.durable);
            drop(next.resume_stopping_chats());
            drop(next.resume_stopping_chats_on(device));
            assert!(next.chat_ui.background_closes.is_empty(), "{device:?}");
            assert_eq!(saved_receipt(&next, &source), None);
            assert_eq!(next.refused_close_of(&source), Some(source.id));
            assert!(next.has_close_failure_notices());
            assert_eq!(offered(&next, source.id), ["Stop it", "Open"]);
        }
    }

    /// What the notice of the stop of `id` offers.
    fn offered(app: &Cagents, id: TerminalId) -> Vec<String> {
        app.stop_notice(id)
            .expect("the person is told")
            .actions
            .into_iter()
            .map(|action| action.label.into_owned())
            .collect()
    }

    /// A stop being tried again as the daemon starts: what its thread holds
    /// of it.
    fn retried(app: &mut Cagents, target: Target) -> (Uuid, chat::Session, Sending, Claim) {
        let due = app.chat_ui.background_closes[&target].retry.generation;
        drop(app.update(Message::ChatUi(Action::RetryParkedStop(target, due))));
        let closing = &app.chat_ui.background_closes[&target];
        assert!(!closing.parked && closing.awaiting_acceptance);
        (
            closing.receipt.unwrap(),
            closing.session.clone(),
            Sending::Kept(closing.asked_at),
            closing.claim.clone(),
        )
    }

    /// Reopening a chat, or keeping it running, while its stop is being
    /// tried again takes the stop back at once: the daemon that then answers
    /// is asked to stop nothing, and what the try reports changes nothing.
    #[test]
    fn a_stop_taken_back_while_it_is_tried_is_never_sent() {
        use crate::app::channel_ui::close_tests::{reads_chat, scripted_daemon};
        for reopens in [true, false] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let directory = tempfile::tempdir().unwrap();
            let (card, target, source) = unsent_stop(&mut app, directory.path());
            let (receipt, session, sending, claim) = retried(&mut app, target);
            assert_eq!(offered(&app, source.id), ["Keep it running"]);

            if reopens {
                drop(app.reopen_closed_pane(card));
            } else {
                drop(app.update(Message::ChatUi(Action::KeepRunningParkedStop(source.id))));
            }
            assert!(app.chat_ui.background_closes.is_empty(), "{reopens}");
            assert!(app.stop_notices().is_empty(), "{reopens}");

            // Only now does the daemon answer. It fails on any request but
            // those that read the chat.
            let (mut client, daemon) =
                scripted_daemon(&source, reads_chat(&source, chat::Snapshot::default()));
            let handoff = send_stop(&mut client, receipt, session, sending, &claim);
            drop(client);
            daemon.join().unwrap();
            assert!(
                matches!(handoff, CloseHandoff::Unreachable(_)),
                "{handoff:?}"
            );
            drop(app.background_close_accepted(target, handoff));
            assert!(app.chat_ui.background_closes.is_empty(), "{reopens}");
            assert!(app.stop_notices().is_empty(), "{reopens}");
            if reopens {
                let reopened = app.workspace.focused().expect("the reopened pane");
                let attempt = app.chat_ui.attempt(reopened).expect("it attaches");
                assert_eq!(attempt.intent, chat::Intent::Restore);
                assert_eq!(attempt.session, source);
            }
        }
    }

    /// The first try is taken back by a reopen too, which waits for that try
    /// to end and then goes to what still runs.
    #[test]
    fn a_reopen_during_the_first_try_sends_nothing() {
        use crate::app::channel_ui::close_tests::scripted_daemon;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let (card, target, source) = closing_chat(&mut app, directory.path());
        let closing = &app.chat_ui.background_closes[&target];
        let (receipt, claim) = (closing.receipt.unwrap(), closing.claim.clone());
        drop(app.reopen_closed_pane(card));
        let reopened = app.workspace.focused().expect("the reopened pane");
        assert!(app.holds_reopen(reopened));

        let (mut client, daemon) = scripted_daemon(&source, Vec::new());
        let handoff = send_stop(
            &mut client,
            receipt,
            source.clone(),
            Sending::AsItCloses,
            &claim,
        );
        drop(client);
        daemon.join().unwrap();
        drop(app.background_close_accepted(target, handoff));
        assert!(app.chat_ui.background_closes.is_empty());
        assert!(!app.holds_reopen(reopened));
        let attempt = app.chat_ui.attempt(reopened).expect("it attaches");
        assert_eq!(attempt.intent, chat::Intent::Restore);
    }

    /// Once its request has gone out a stop can't be taken back: the person
    /// hears that the chat is being stopped, and a reopen waits for that.
    #[test]
    fn a_stop_already_sent_is_not_said_to_be_kept() {
        use crate::app::channel_ui::close_tests::{reads_chat, scripted_daemon};
        use crate::terminal::ipc::{ClientRequest, ServerResponse};
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let (card, target, source) = unsent_stop(&mut app, directory.path());
        let (receipt, session, sending, claim) = retried(&mut app, target);
        let mut steps = reads_chat(&source, chat::Snapshot::default());
        steps.push((
            ClientRequest::BeginChatClose {
                receipt,
                session: source.clone(),
            },
            ServerResponse::Accepted,
        ));
        let (mut client, daemon) = scripted_daemon(&source, steps);
        let handoff = send_stop(&mut client, receipt, session, sending, &claim);
        drop(client);
        daemon.join().unwrap();
        assert!(matches!(handoff, CloseHandoff::Accepted), "{handoff:?}");

        // The window hasn't heard that it was accepted yet.
        drop(app.update(Message::ChatUi(Action::KeepRunningParkedStop(source.id))));
        assert!(app.chat_ui.background_closes.contains_key(&target));
        let (_, message) = said(&mut app).expect("the person hears why");
        assert!(message.ends_with("is already being stopped."), "{message}");
        drop(app.reopen_closed_pane(card));
        let reopened = app.workspace.focused().expect("the reopened pane");
        assert!(app.holds_reopen(reopened), "it waits for the stop");

        drop(app.background_close_accepted(target, handoff));
        assert!(app.chat_ui.background_closes.contains_key(&target));
        assert!(offered(&app, source.id).is_empty(), "nothing to take back");
    }

    /// A daemon too busy to take the stop hasn't refused it, so it is tried
    /// again.
    #[test]
    fn a_busy_daemon_is_asked_to_stop_it_again() {
        use crate::app::channel_ui::close_tests::scripted_replies;
        use crate::terminal::ipc::{
            ClientRequest, ProtocolError, ProtocolErrorCode, ServerMessage,
        };
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let (_, target, source) = closing_chat(&mut app, directory.path());
        for (retryable, kept) in [(true, true), (false, false)] {
            let receipt = Uuid::new_v4();
            let (mut client, daemon) = scripted_replies(
                &source,
                vec![(
                    ClientRequest::BeginChatClose {
                        receipt,
                        session: source.clone(),
                    },
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::TerminalUnavailable,
                        "A chat close is already in progress. Wait for it to finish.",
                        retryable,
                    )),
                )],
            );
            let handoff = send_stop(
                &mut client,
                receipt,
                source.clone(),
                Sending::AsItCloses,
                &Claim::default(),
            );
            drop(client);
            daemon.join().unwrap();
            assert_eq!(
                matches!(handoff, CloseHandoff::Unreachable(_)),
                kept,
                "{handoff:?}"
            );
            if kept {
                drop(app.background_close_accepted(target, handoff));
                assert!(app.chat_ui.background_closes[&target].parked);
                assert!(app.has_parked_stop_notices());
            }
        }
    }

    /// The first try can reach a daemon that is stopping or updating, whose
    /// refusal says not to ask again. It stopped nothing, so the stop goes to
    /// the next daemon, which would otherwise bring the chat back working.
    #[test]
    fn a_daemon_that_leaves_passes_the_first_try_on_to_the_next() {
        use crate::app::channel_ui::close_tests::scripted_replies;
        use crate::daemon_health::State;
        use crate::terminal::ipc::{
            ClientRequest, DAEMON_DRAINING, ProtocolError, ProtocolErrorCode, ServerMessage,
        };
        for refusal in [
            ProtocolError::daemon_shutdown_committed(),
            ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                DAEMON_DRAINING,
                false,
            ),
        ] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let directory = tempfile::tempdir().unwrap();
            let (_, target, source) = closing_chat(&mut app, directory.path());
            app.chat_ui.stops_resumed = true;
            let closing = &app.chat_ui.background_closes[&target];
            let (receipt, claim) = (closing.receipt.unwrap(), closing.claim.clone());
            let (mut client, daemon) = scripted_replies(
                &source,
                vec![(
                    ClientRequest::BeginChatClose {
                        receipt,
                        session: source.clone(),
                    },
                    ServerMessage::Error(refusal),
                )],
            );
            let handoff = send_stop(
                &mut client,
                receipt,
                source.clone(),
                Sending::AsItCloses,
                &claim,
            );
            drop(client);
            daemon.join().unwrap();
            assert!(
                matches!(handoff, CloseHandoff::Unreachable(_)),
                "{handoff:?}"
            );

            drop(app.background_close_accepted(target, handoff));
            assert!(app.chat_ui.background_closes[&target].parked);
            drop(app.update(Message::DaemonHealth(State::Unreachable {
                since: SystemTime::now(),
            })));
            drop(app.update(Message::DaemonHealth(State::Responsive)));
            assert!(app.chat_ui.background_closes[&target].awaiting_acceptance);
        }
    }

    /// Asked again to stop a chat that runs as another process by now, as
    /// after a restart of the computer, the window doesn't say it stopped:
    /// the chat goes on elsewhere, and Open goes to what runs.
    #[test]
    fn a_chat_that_goes_on_elsewhere_is_not_said_to_have_stopped() {
        use crate::app::channel_ui::close_tests::{listed, scripted_daemon};
        use crate::terminal::ipc::ClientRequest;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let (_, target, source) = closing_chat(&mut app, directory.path());
        drop(app.background_close_finished(target, Err("still running".into())));
        drop(app.update(Message::ChatUi(Action::StopRefusedChat(source.id))));
        let (&again, closing) = app.chat_ui.background_closes.iter().next().unwrap();
        let (receipt, claim) = (closing.receipt.unwrap(), closing.claim.clone());
        let mut running = source.clone();
        running.id = TerminalId::new();

        let (mut client, daemon) = scripted_daemon(
            &source,
            vec![(ClientRequest::ChatList, listed(vec![running.clone()]))],
        );
        let handoff = send_stop(
            &mut client,
            receipt,
            source.clone(),
            Sending::AskedAgain,
            &claim,
        );
        drop(client);
        daemon.join().unwrap();
        drop(app.background_close_accepted(again, handoff));

        assert_eq!(said(&mut app), None, "nothing stopped");
        assert!(app.stop_notice(source.id).is_none());
        let notice = app.stop_notice(running.id).expect("the person is told");
        assert!(notice.message.contains("runs there now"));
        assert_eq!(offered(&app, running.id), ["Open"]);

        drop(app.reopen_refused_close(running.id));
        let opened = app.workspace.focused().expect("the opened pane");
        let attempt = app.chat_ui.attempt(opened).expect("it attaches");
        assert_eq!(attempt.intent, chat::Intent::Restore);
        assert_eq!(attempt.session.id, running.id);
        assert!(app.stop_notices().is_empty());
    }

    /// A close that waits on its pane, since the chat's first was refused,
    /// finds no daemon to ask: it goes on as an ordinary close, its stop
    /// kept, rather than leave the pane saying to try again.
    #[test]
    fn a_close_with_no_daemon_to_ask_does_not_stay_on_its_pane() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let card = super::super::tests::live_chat_in(
            &mut app,
            Provider::Codex,
            directory.path(),
            Some("7c50b3a3-6f7c-4a41-b4f9-cab5307e692a"),
        );
        let source = app.chat_return_session(card).unwrap();
        app.chat_ui.close_refused.insert(source.id);
        drop(app.begin_chat_close(card));
        let held = app.chat_ui.phases[&card].target();
        drop(app.update(Message::ChatUi(Action::HeldCloseFinished(
            held,
            Box::new(source.clone()),
            Err(crate::app::channel_ui::STOP_UNCONFIRMED.into()),
        ))));
        assert!(!app.card_state(card).unwrap().existence.is_open());
        assert!(app.background_close_for_test(card).is_some());
        assert!(!app.chat_ui.close_refused.contains(&source.id));
    }

    /// Stop it sends a new stop for a conversation whose first was refused,
    /// under its own receipt. A second refusal is reported like the first,
    /// and a stop that goes through is confirmed.
    #[test]
    fn stop_it_asks_again_and_says_how_it_went() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let (_, target, source) = closing_chat(&mut app, directory.path());
        let first = saved_receipt(&app, &source).unwrap();
        drop(app.background_close_finished(target, Err("still running".into())));
        assert!(app.has_close_failure_notices());
        app.settle_notice_row();
        let (message, actions, more) = app.notice_row_says().expect("told as it happens");
        assert_eq!(
            message,
            close_failure_message(&app.durable.stopping_chats[0].title)
        );
        assert_eq!(
            (actions, more),
            (vec!["Stop it".to_owned(), "Open".to_owned()], 0)
        );

        let stop = |app: &mut Cagents| {
            drop(app.update(Message::ChatUi(Action::StopRefusedChat(source.id))));
            assert!(!app.has_close_failure_notices(), "it is being stopped");
            assert_eq!(
                app.unsettled_stop_severity(),
                Some(NoticeSeverity::Progress)
            );
            assert_eq!(app.stop_notices().len(), 1);
            assert_eq!(app.durable.stopping_chats.len(), 1);
            *app.chat_ui.background_closes.keys().next().unwrap()
        };
        let again = stop(&mut app);
        let second = saved_receipt(&app, &source).expect("a stop of its own");
        assert_ne!(second, first);
        // Pressed twice, it is sent once.
        drop(app.update(Message::ChatUi(Action::StopRefusedChat(source.id))));
        assert_eq!(app.chat_ui.background_closes.len(), 1);
        assert_eq!(saved_receipt(&app, &source), Some(second));

        drop(app.background_close_finished(again, Err("still running".into())));
        assert!(app.has_close_failure_notices());
        assert_eq!(app.unsettled_stop_severity(), None);
        assert_eq!(said(&mut app), None);

        let last = stop(&mut app);
        drop(app.background_close_finished(last, Ok(())));
        assert!(!app.has_close_failure_notices());
        assert_eq!(app.unsettled_stop_severity(), None);
        assert!(app.durable.stopping_chats.is_empty());
        let (severity, message) = said(&mut app).expect("the person hears it stopped");
        assert_eq!(severity, NoticeSeverity::Success);
        assert!(message.starts_with("Stopped "), "{message}");
    }

    fn device_id(device: DeviceKey) -> crate::device::DeviceId {
        match device {
            DeviceKey::Device(id) => id,
            DeviceKey::Primary => unreachable!("a device other than the primary"),
        }
    }

    #[test]
    fn background_close_settles_immediately_and_reopens_once_writable() {
        for refused in [false, true] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let directory = tempfile::tempdir().unwrap();
            let (card, target, source) = closing_chat(&mut app, directory.path());
            drop(app.reopen_closed_pane(card));
            let reopened = app.workspace.focused().expect("a waiting pane");
            assert_ne!(reopened, card);
            let original = app.chat_return_session(reopened).unwrap();
            assert!(app.reopen_awaits_stop(reopened));

            app.set_workspace_reopening(Some(WorkspaceReopening::Unverified));
            let result = if refused {
                Err("Stop was refused in the fixture.".into())
            } else {
                Ok(())
            };
            drop(app.update(Message::ChatUi(Action::Retired(target, result))));
            assert!(app.background_close_for_test(card).is_none());
            assert_eq!(app.refused_close_of(&source).is_some(), refused);
            assert_eq!(app.chat_return_session(reopened), Some(original));
            assert!(app.reopen_awaits_stop(reopened));
            assert!(app.chat_ui.attempt(reopened).is_none());
            assert_eq!(app.chat_ui.held_background_reopens.len(), 1);
            drop(app.resume_workspace_background_reopens());
            assert_eq!(app.chat_ui.held_background_reopens.len(), 1);

            app.set_workspace_reopening(None);
            drop(app.resume_workspace_background_reopens());
            let attempt = app
                .chat_ui
                .attempt(reopened)
                .expect("only the reopen waits");
            let attempt_target = attempt.target;
            assert_eq!(
                attempt.intent,
                if refused {
                    chat::Intent::Restore
                } else {
                    chat::Intent::Start
                }
            );
            assert!(!app.reopen_awaits_stop(reopened));
            assert!(app.refused_close_of(&source).is_none());
            drop(app.resume_workspace_background_reopens());
            assert_eq!(
                app.chat_ui.attempt(reopened).unwrap().target,
                attempt_target
            );
        }
    }

    #[test]
    fn a_history_waiter_keeps_its_reader_when_stop_is_refused() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let runtime = root.join("runtime");
        let checkout = root.join("checkout");
        std::fs::create_dir(&runtime).unwrap();
        std::fs::create_dir(&checkout).unwrap();
        app.worktree_protections.use_fixture_runtime(runtime);
        let original = super::super::tests::live_chat_in(
            &mut app,
            Provider::Claude,
            &checkout,
            Some("7c50b3a3-6f7c-4a41-b4f9-cab5307e692a"),
        );
        let source = app.chat_return_session(original).unwrap();
        drop(app.update(Message::CloseCard(original)));
        let stop = app.background_close_for_test(original).unwrap();
        std::fs::remove_dir(&checkout).unwrap();
        let entry = SavedConversation {
            card: original,
            title: "Saved chat".into(),
            session: source.clone(),
            open: false,
            updated_at_unix_ms: 1,
        };

        // Claude can have the same UUID in two account homes.
        let mut different_account = entry.clone();
        different_account.session.launch.recipe.environment.insert(
            "CLAUDE_CONFIG_DIR".into(),
            root.join("other-account").to_string_lossy().into_owned(),
        );
        assert!(app.reopen_while_closing(&different_account, true).is_none());
        drop(app.reopen_while_closing(&entry, true).unwrap());
        let history = app
            .workspace
            .focused()
            .expect("the History pane is in place");
        let reader = app.chat_return_session(history).unwrap();
        assert_ne!(reader.id, source.id);
        assert!(app.reopen_awaits_stop_for_history(history));

        drop(app.update(Message::ChatUi(Action::Retired(
            stop,
            Err("The conversation is still running.".into()),
        ))));
        assert!(!app.reopen_pending(history));
        assert_eq!(app.refused_close_of(&source), Some(source.id));
        assert_eq!(app.chat_return_session(history), Some(reader.clone()));
        assert_eq!(
            app.chat_ui.attempt(history).unwrap().intent,
            chat::Intent::OpenHistory
        );
        assert!(app.durable.local_only_cards.contains(&history));

        let alternate = root.join("alternate");
        std::fs::create_dir(&alternate).unwrap();
        assert!(app.select_worktree_checked(alternate, false).0);
        let (revealed, task) = app.reveal_conversation_card(history, &source);
        drop(task);
        assert!(revealed);
        assert_eq!(app.history_workspace(), Some(checkout.as_path()));
        assert_eq!(app.chat_return_session(history), Some(reader));
    }

    #[test]
    fn a_held_refused_close_reopen_keeps_its_failure_record() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let (_, target, source) = closing_chat(&mut app, directory.path());
        let reason = "Stop was refused in the fixture.";
        drop(app.update(Message::ChatUi(Action::Retired(target, Err(reason.into())))));
        assert_eq!(app.refused_close_of(&source), Some(source.id));
        let before = app.workspace.order().count();
        app.set_workspace_reopening(Some(WorkspaceReopening::Unverified));

        drop(app.reopen_refused_close(source.id));
        assert_eq!(app.workspace.order().count(), before);
        assert!(app.has_close_failure_notices());
        assert_eq!(
            app.durable.stopping_chats[0].refused.as_deref(),
            Some(reason)
        );
        assert!(app.chat_ui.refusals_to_show.is_empty());
    }

    #[test]
    fn a_refused_close_reveals_the_existing_conversation_before_clearing_its_notice() {
        let instance = tempfile::tempdir().unwrap();
        let root = instance.path().canonicalize().unwrap();
        let checkout = root.join("conversation");
        let other = root.join("other-workspace");
        let runtime = root.join("runtime");
        std::fs::create_dir(&checkout).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::fs::create_dir(&runtime).unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.worktree_protections.use_fixture_runtime(runtime);
        drop(app.select_worktree(checkout.clone(), false));
        let (_, target, source) = closing_chat(&mut app, &checkout);
        drop(app.update(Message::ChatUi(Action::Retired(
            target,
            Err("Stop was refused in the fixture.".into()),
        ))));
        let existing = CardState {
            id: CardId::new(),
            generation: 0,
            title: "A returned pane for the same conversation".into(),
            kind: CardKind::Chat(source.clone()),
            width_fraction: 0.5,
            existence: Existence::Open,
        };
        Arc::make_mut(&mut app.durable).cards.push(existing.clone());
        drop(app.select_worktree(other, false));
        assert!(app.workspace.order().all(|id| id != existing.id));
        assert!(app.has_close_failure_notices());
        app.resume_ui.open = true;

        drop(app.reopen_refused_close(source.id));

        assert_eq!(app.active_workspace.as_deref(), Some(checkout.as_path()));
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), [existing.id]);
        assert!(!app.resume_ui.open);
        assert!(!app.has_close_failure_notices());
        assert!(app.refused_close_of(&source).is_none());
        assert!(app.chat_ui.refusals_to_show.is_empty());
    }
}
