//! What a chat has asked of its provider and not yet heard back about.
//!
//! The provider takes this window's commands one at a time, in the order they
//! were given: a model chosen and then a message sent must reach it in that
//! order, and two requests on their way at once could overtake each other.
//! So one command is in flight and the rest wait behind it here.
//!
//! Stop, and an answer to what the agent asks, are the exception. A provider
//! can take seconds to say whether it took a message for its running turn,
//! which is just when the reader may have to stop it. So they go ahead of
//! that answer, which settles its message whenever it comes.
//!
//! None of that holds the reader up. What a command changes is shown the
//! moment it is given: a message leaves the composer and appears where it is
//! going, a model or permission mode reads as chosen. The provider's answer
//! then settles it. One it accepts stays shown until the conversation itself
//! shows the change; one it refuses is undone, and a message it refused goes
//! back to the composer with the reason, so nothing written is lost.
//!
//! A message whose outcome the provider never confirmed may still arrive, so
//! it does not go back to the composer, where sending it again would deliver
//! it twice. It stays where it was going, as not confirmed, and the daemon it
//! was sent to is asked what became of it by its key. One that never arrived,
//! and now never can, is the reader's again; one that did is let go of. Where
//! nobody can say, the row says so until the conversation shows the message
//! or the reader sends a copy, knowing it could arrive twice, or lets it go.
//!
//! Only what is caught between two runs of the service goes again by itself,
//! and only where that can't carry it out twice: see [`again`].
//!
//! One the provider took can wait there for as long as a step runs, with
//! nothing in the conversation to show for it. Should the computer go down
//! first it is gone, though the daemon still knows that it was taken. So it is
//! saved until the conversation shows it, and reads as not confirmed after a
//! restart of the computer.
//!
//! A message sent starts a turn, but only once the provider says so. What
//! acts on that turn - steering it, queueing behind it, stopping it - waits
//! here until it has begun, since a provider asked about a turn it has not
//! started yet refuses. Should the turn end or never begin meanwhile, a
//! message waiting for it is sent as a message of its own.
use super::*;
use crate::model::{DaemonRun, MessageSending, UnconfirmedMessage};
use std::collections::VecDeque;
use unsent_answers::AskedField;

mod again;

/// How long a model or permission mode the provider took reads as chosen
/// while the conversation still reports the one before it. A provider
/// confirms a choice in a later report than its answer to the command. One
/// not confirmed by then may still wait for the next turn, or was never made;
/// the conversation's own mode or model shows from there.
pub(super) const CHOICE_PATIENCE: Duration = Duration::from_secs(5);

/// How long a message the provider took may go without its turn beginning
/// before what the conversation shows is taken as final: a conversation
/// idle with an error refused it, one idle without has nothing more to
/// show of it. Until then a report of the conversation working may still
/// be on its way.
pub(super) const TURN_PATIENCE: Duration = Duration::from_secs(5);

/// How long a message has to be to be told by its words alone in a
/// conversation that isn't all at hand.
const TELLING_BYTES: usize = 24;

/// How often the daemon is asked again about a message the provider was
/// given and has yet to answer for.
pub(super) const ASK_DELIVERING_EVERY: Duration = Duration::from_secs(5);

/// One command to the provider, with what this window shows of it until the
/// provider answers.
pub(super) struct PendingCommand {
    /// The held follow-ups this command carries, by ID. Any written while
    /// it is on its way are not among them, and wait for the next.
    pub(super) followups: Vec<u64>,
    /// The provider's queued message this command asks back or removes,
    /// which stops being waited for if the request never reaches the
    /// provider.
    pub(super) recall: Option<String>,
    pub(super) id: u64,
    pub(super) request: Option<String>,
    /// What that request asked as this command answered it. Another can have
    /// its ID by the time the outcome is known.
    pub(super) asked: Vec<AskedField>,
    /// That request as the reader answered it, which has to be the one open
    /// when this command goes.
    pub(super) answered: Option<Box<chat::Request>>,
    /// The first user prompt, used to name a new channel once locally queued.
    pub(super) first_prompt: Option<(String, bool)>,
    /// The provider conversation and storage selected for the prompt.
    pub(super) prompt_source: Option<cagents_ui_composer::history::RecoverySource>,
    /// The model or permission mode this command chooses.
    pub(super) choice: Option<Choice>,
    /// The error the conversation reported as this command went. A new one
    /// since is how a provider says it did not make a change it took the
    /// command for. It can come before the answer to the command does.
    error: Option<String>,
    /// The message this command sends, kept for the composer's history once
    /// the provider has accepted it. A rejected send is not history: it goes
    /// back to the composer.
    pub(super) sent: Option<String>,
    /// What the reader had said last as `sent` went out, which tells it apart
    /// from an earlier message reading the same.
    pub(super) sent_after: SentAfter,
    pub(super) sent_attachments: Vec<Attachment>,
    /// Which end of the history this command is extending, where it is a
    /// page request at all. The transcript says so at the edge the rows will
    /// appear at, so it has to know which edge is waiting.
    pub(super) page: Option<view::Page>,
    /// Whether this moves the loaded window, and so is awaited there.
    pub(super) moves_window: bool,
    /// The step of a queued first message this command takes, if it is one.
    pub(super) queued: Option<QueuedStep>,
    /// The reader's message this command carries out of the composer.
    pub(super) outgoing: Option<Outgoing>,
    /// The held follow-ups this command carries, as the one message they
    /// make. Their own rows show them on their way; accepted, they show as
    /// this message until the conversation does. Or the draft's first
    /// message, which `Queued` shows.
    carried: Option<Outgoing>,
    /// The command as it went, so that it can be sent again as it was.
    went: Option<Command>,
    attempts: again::Attempts,
    /// Any other command, kept so that the same request given again while
    /// this one is still on its way is not sent twice.
    repeat: Option<Command>,
    /// Whether this command waited for a turn a message on its way was to
    /// start, so that it was given for that turn.
    held: bool,
    /// Whether this is a stop given while the conversation waited for that
    /// turn to begin, which goes at once: the provider holds it until the
    /// turn has begun, and it is how the reader gets out of one slow to.
    at_once: bool,
    /// The publication on screen as the reader pressed Stop, where the turn
    /// it showed is all there was to stop; see [`Runtime::name_seen_turn`].
    pub(super) saw: Option<u64>,
    /// The turns the provider had started when this was given, and then when
    /// it went.
    turns: u64,
}

impl PendingCommand {
    /// Whether this is a change the person made to the conversation's
    /// permissions.
    fn changes_permissions(&self) -> bool {
        matches!(self.choice, Some(Choice::PermissionMode(_)))
            || matches!(
                self.repeat,
                Some(
                    Command::UpdatePermissionSettings { .. }
                        | Command::DismissPermissionDenial { .. }
                )
            )
    }

    pub(super) fn new(id: u64, command: &Command) -> Self {
        let text = match command {
            Command::Prompt { text, .. } if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        };
        let sent_attachments = match command {
            Command::Prompt { attachments, .. } => attachments.clone(),
            _ => Vec::new(),
        };
        let first_prompt = text.clone().map(|text| {
            let has_image = sent_attachments
                .iter()
                .any(|file| chat::is_image_path(&file.path));
            (text, has_image)
        });
        Self {
            followups: Vec::new(),
            recall: None,
            id,
            request: command.answered_request().map(str::to_owned),
            asked: Vec::new(),
            answered: None,
            first_prompt,
            prompt_source: None,
            choice: Choice::of(command),
            error: None,
            sent: match command {
                Command::Slash { command } => Some(command.clone()),
                _ => text,
            },
            sent_after: SentAfter::default(),
            sent_attachments,
            page: match command {
                Command::LoadEarlier => Some(view::Page::Earlier),
                Command::Refresh => Some(view::Page::Latest),
                Command::LoadLater => Some(view::Page::Newer),
                _ => None,
            },
            moves_window: false,
            queued: None,
            outgoing: None,
            carried: None,
            went: None,
            attempts: again::Attempts::default(),
            repeat: (!matches!(
                command,
                Command::Prompt { .. } | Command::Slash { .. } | Command::Compact
            ))
            .then(|| command.clone()),
            held: false,
            at_once: false,
            saw: None,
            turns: 0,
        }
    }

    /// Has this command carry a draft's first message, which `Queued` shows
    /// until the provider answers for it.
    pub(super) fn carry_first_prompt(&mut self, message: Outgoing) {
        self.carried = Some(message);
    }

    /// The answer to a request this command gives.
    #[cfg(test)]
    pub(super) fn answer(&self) -> Option<&Command> {
        self.repeat
            .as_ref()
            .filter(|command| command.answered_request().is_some())
    }

    /// Whether this command stops something scheduled.
    pub(super) fn stops_scheduled(&self) -> bool {
        matches!(self.repeat, Some(Command::StopScheduled(_)))
    }

    /// Whether this command stops the turn.
    pub(super) fn stops_turn(&self) -> bool {
        matches!(self.repeat, Some(Command::Interrupt))
    }

    /// Whether this command moves the transcript window to an item.
    pub(super) fn seeks(&self) -> bool {
        self.sought().is_some()
    }

    /// The item this command moves the transcript window to, by its place in
    /// the conversation.
    pub(super) fn sought(&self) -> Option<u64> {
        match self.repeat {
            Some(Command::Seek { index }) => Some(index),
            _ => None,
        }
    }

    /// Marks this command as carrying the held follow-ups `ids`, which
    /// together make `message`.
    pub(super) fn carry_followups(&mut self, ids: Vec<u64>, message: Outgoing) {
        self.followups = ids;
        self.carried = Some(message);
    }

    /// Takes the reader's message this command carried, unless the
    /// conversation already shows it: one it has is not the reader's to
    /// write again.
    pub(super) fn take_unsent(&mut self) -> Option<Outgoing> {
        self.outgoing.take().filter(|outgoing| !outgoing.arrived)
    }

    /// This command as it last went.
    #[cfg(test)]
    pub(super) fn went(&self) -> Option<&Command> {
        self.went.as_ref()
    }

    /// Takes the message this command carried, with the command that sent
    /// it, unless the conversation already shows it.
    pub(super) fn take_message(&mut self) -> Option<(Outgoing, Command)> {
        self.message()?;
        let command = self.went.take()?;
        let outgoing = self.take_unsent().or_else(|| self.carried.take())?;
        Some((outgoing, command))
    }

    /// Whether the message this command carries is one sent again from
    /// not confirmed, as [`Outgoing::again`] says.
    pub(super) fn sent_again(&self) -> bool {
        self.outgoing
            .as_ref()
            .is_some_and(|outgoing| !outgoing.again.is_empty())
    }

    /// The message this command carries. The changes to a plan are none of
    /// their own: they go with its answer, and a request takes one answer, so
    /// they can't arrive twice.
    fn message(&self) -> Option<&Outgoing> {
        if self.request.is_some() {
            return None;
        }
        self.outgoing.as_ref().or(self.carried.as_ref())
    }

    /// The message this command carries, where `leaving` saves it as not
    /// confirmed: the reader's own, or the one held follow-ups make. A
    /// draft's first message is saved with its draft.
    fn left_unconfirmed(&self, leaving: Leaving) -> Option<&Outgoing> {
        self.outgoing
            .as_ref()
            .or(self.carried.as_ref().filter(|_| !self.followups.is_empty()))
            .filter(|outgoing| outgoing.leaves_unconfirmed(leaving))
    }

    pub(super) fn has_fresh_unsent_prompt(&self) -> bool {
        self.request.is_none()
            && self
                .outgoing
                .as_ref()
                .is_some_and(|outgoing| !outgoing.arrived && outgoing.again.is_empty())
    }

    /// The key the message this command carries is sent under.
    fn delivery(&self) -> Option<chat::DeliveryKey> {
        self.message().map(|outgoing| outgoing.delivery)
    }

    /// The same kind of request as `command`, for telling whether `command`
    /// repeats this one.
    fn same_kind(&self, command: &Command) -> bool {
        self.repeat
            .as_ref()
            .is_some_and(|repeat| std::mem::discriminant(repeat) == std::mem::discriminant(command))
    }
}

/// Whether `command` acts on the turn under way, which the provider has to
/// have begun before it can take it.
fn acts_on_turn(command: &Command) -> bool {
    matches!(
        command,
        Command::Prompt {
            mode: PromptMode::Steer | PromptMode::Queue,
            ..
        } | Command::Interrupt
    )
}

/// Whether `command` has the agent work, which it does on the model and in the
/// mode it has then.
pub(super) fn works(command: &Command) -> bool {
    match command {
        Command::Prompt { .. }
        | Command::Slash { .. }
        | Command::Compact
        | Command::StartQueued { .. }
        | Command::SendQueuedNow
        | Command::RunScheduled { .. }
        | Command::RunMissed(_)
        | Command::ResumeAfterLogin { .. }
        | Command::Branch { .. }
        | Command::RevisePlan { .. }
        | Command::SideQuestion(_) => true,
        // An answer goes to work that is under way already.
        Command::Answer { .. }
        | Command::Interrupt
        | Command::StopSubagent { .. }
        | Command::StopScheduled(_)
        | Command::ShowSchedule(_)
        | Command::LoadEarlier
        | Command::LoadLater
        | Command::Refresh
        | Command::Seek { .. }
        | Command::LoadFileChanges { .. }
        | Command::LoadFileChangePatches { .. }
        | Command::ReadTextCopy { .. }
        | Command::ListBranches
        | Command::SetModel { .. }
        | Command::SetFastMode { .. }
        | Command::SetPermissionMode { .. }
        | Command::RefreshPermissions
        | Command::UpdatePermissionSettings { .. }
        | Command::DismissPermissionDenial { .. }
        | Command::SetInterruptMode { .. }
        | Command::RemoveQueued { .. } => false,
    }
}

/// A setting a command chooses, shown as chosen while the provider takes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Choice {
    Model {
        model: String,
        reasoning: Option<String>,
    },
    PermissionMode(String),
}

impl Choice {
    fn of(command: &Command) -> Option<Self> {
        match command {
            Command::SetModel { model, reasoning } => Some(Self::Model {
                model: model.clone(),
                reasoning: reasoning.clone(),
            }),
            Command::SetPermissionMode { mode } => Some(Self::PermissionMode(mode.clone())),
            _ => None,
        }
    }

    /// Whether `snapshot` already reports this choice.
    fn shown_by(&self, snapshot: &Snapshot) -> bool {
        match self {
            Self::Model { model, reasoning } => {
                snapshot.selected_model.as_ref() == Some(model) && &snapshot.reasoning == reasoning
            }
            // The conversation can report it as the next turn's.
            Self::PermissionMode(mode) => snapshot.permission_mode_ahead() == Some(mode.as_str()),
        }
    }
}

/// Whether the provider answers `command` with its permission settings, in a
/// later report than its answer to the command.
pub(super) fn reports_permission_settings(command: &Command) -> bool {
    matches!(
        command,
        Command::RefreshPermissions | Command::UpdatePermissionSettings { .. }
    )
}

/// The model and reasoning effort a conversation is set to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ChosenModel<'a> {
    pub(super) id: Option<&'a str>,
    pub(super) reasoning: Option<&'a str>,
}

impl<'a> ChosenModel<'a> {
    /// What `snapshot` reports the conversation set to.
    pub(super) fn reported(snapshot: &'a Snapshot) -> Self {
        Self {
            id: snapshot.selected_model.as_deref(),
            reasoning: snapshot.reasoning.as_deref(),
        }
    }

    /// The listed model chosen, or the listed default where none has been.
    /// A stale explicit choice does not select another model.
    pub(super) fn model(self, snapshot: &'a Snapshot) -> Option<&'a chat::Model> {
        let id = self.id.unwrap_or("default");
        snapshot.models.iter().find(|model| model.id == id)
    }
}

/// A message of the reader's on its way to the provider.
pub(super) struct Outgoing {
    /// What the composer held, which returns there if the provider does not
    /// take it.
    pub(super) prompt: prompt::LocalPrompt,
    /// The glance a queue row shows of it, made once.
    pub(super) preview: String,
    pub(super) mode: PromptMode,
    /// The reader's newest message the transcript held when this went to
    /// the provider. Another in its place is this one arriving.
    newest_user: Option<String>,
    /// Whether `newest_user` was the newest of the reader's messages there
    /// was, rather than the newest at hand: as it is amid earlier history, on
    /// a page that shows none of them, or in a chat hidden without its items.
    from_end: bool,
    /// The messages the provider held for later when this went. A new one
    /// is this one arriving there.
    held: Vec<String>,
    /// The turns the provider had started when this went.
    turns: u64,
    /// The error the conversation reported when this went. A new one, with
    /// no turn begun, is the turn this was to start failing.
    error: Option<String>,
    /// The publication this went after.
    generation: u64,
    /// Whether a publication since showed the conversation working.
    busy_seen: bool,
    /// Whether the conversation shows it already, though the provider has
    /// yet to answer for it.
    arrived: bool,
    /// Whether the conversation, back after its connection was lost, shows a
    /// message that reads the same and is as a rule this one, so that a row
    /// here would show it twice.
    echoed: bool,
    /// Its place among what the reader wrote, which orders it with the held
    /// follow-ups when both come back to the composer.
    pub(super) written: u64,
    /// Whether the reader stopped the turn it was to start before that turn
    /// began, so that a turn which never comes gives it back rather than
    /// letting it go.
    stopped: bool,
    /// What this message is called, so that the daemon delivers it at most
    /// once and can say what became of it.
    pub(super) delivery: chat::DeliveryKey,
    /// The run of the daemon it was sent to, once it was: only that one can
    /// say that it never arrived.
    service: Option<DaemonRun>,
    /// See [`UnconfirmedMessage::distinct`].
    distinct: bool,
    /// See [`MessageSending::lost`].
    pub(super) lost: bool,
    /// The earlier times this was sent, oldest first, where the reader sent
    /// it again from not confirmed. It goes back there, not to the composer,
    /// unless the copy is taken: any of them may still have arrived.
    again: Vec<MessageSending>,
    /// Where it was sent from, as seen from here.
    sent: SentFrom,
}

/// What is about to let go of a chat's messages, which are saved first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Leaving {
    /// The whole window. The next one starts from what is saved, with nothing
    /// to say whether a message on its way arrived.
    Window,
    /// The chat, or its pane. Its draft is saved with what the conversation
    /// said last, which tells once it is shown again whether a message on its
    /// way arrived: see [`SentAfter`].
    Chat,
}

/// Where a message was sent from. Only over the connection it went can the
/// transcript say that it arrived: a provider can number its messages anew
/// when it reopens a conversation, and an older one may read the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SentFrom {
    /// Over the connection this window has.
    ThisConnection,
    /// By this window, over a connection since lost.
    EarlierConnection,
    /// By an earlier window or runtime, which saved it.
    EarlierRuntime,
}

impl Outgoing {
    pub(super) fn new(
        text: String,
        attachments: Vec<Attachment>,
        mode: PromptMode,
        snapshot: &Snapshot,
    ) -> Self {
        let mut outgoing = Self {
            preview: prompt::queue_preview(&text),
            prompt: prompt::LocalPrompt::new(text, attachments),
            mode,
            newest_user: None,
            from_end: false,
            held: Vec::new(),
            turns: 0,
            error: None,
            generation: 0,
            busy_seen: false,
            arrived: false,
            echoed: false,
            written: 0,
            stopped: false,
            delivery: chat::DeliveryKey::new_v4(),
            service: None,
            distinct: false,
            lost: false,
            again: Vec::new(),
            sent: SentFrom::ThisConnection,
        };
        // Taken again as it goes, by [`Commands::next`], which knows whether
        // the transcript is at hand.
        outgoing.leaves_after(snapshot, false);
        outgoing
    }

    /// All of [`Self::to_save`] that can change, and whether it is saved.
    fn standing(&self) -> impl std::hash::Hash + use<> {
        (
            self.delivery,
            self.service.is_some(),
            self.arrived,
            self.again.len(),
            self.lost,
            self.distinct,
        )
    }

    /// This message as a window saves it once its outcome is in doubt.
    fn to_save(&self) -> UnconfirmedMessage {
        // A copy that has yet to go cannot have arrived: only what it is a
        // copy of may have.
        let mut earlier = self.again.clone();
        let sending = match &self.service {
            None => earlier.pop(),
            Some(_) => None,
        }
        .unwrap_or_else(|| MessageSending {
            key: self.delivery,
            service: self.service.clone(),
            lost: self.lost,
        });
        UnconfirmedMessage {
            text: self.prompt.text().to_owned(),
            attachments: self.prompt.attachments.clone(),
            mode: self.mode,
            distinct: self.distinct && sending.key == self.delivery,
            sending,
            earlier,
        }
    }

    /// The message `saved` by an earlier window or runtime. What that one
    /// had seen of the provider's turns says nothing here.
    fn saved(saved: UnconfirmedMessage) -> Self {
        Self {
            preview: prompt::queue_preview(&saved.text),
            prompt: prompt::LocalPrompt::new(saved.text, saved.attachments),
            mode: saved.mode,
            newest_user: None,
            from_end: false,
            held: Vec::new(),
            turns: u64::MAX,
            error: None,
            generation: 0,
            busy_seen: false,
            arrived: false,
            echoed: false,
            written: 0,
            stopped: false,
            delivery: saved.sending.key,
            service: saved.sending.service,
            distinct: saved.distinct,
            lost: saved.sending.lost,
            again: saved.earlier,
            sent: SentFrom::EarlierRuntime,
        }
    }

    /// Notes what `snapshot` holds as this message goes to the provider, so
    /// that what changes afterwards can be told apart as its doing. `items`
    /// says whether `snapshot` carries its transcript.
    fn leaves_after(&mut self, snapshot: &Snapshot, items: bool) {
        self.newest_user = newest_user_message(snapshot).map(|(id, _)| id.to_owned());
        self.from_end =
            items && ends_there(snapshot) && (self.newest_user.is_some() || !snapshot.has_earlier);
        self.held = held_messages(snapshot).map(str::to_owned).collect();
        self.turns = snapshot.turn_generation;
        self.error = reported_error(snapshot).map(str::to_owned);
        self.generation = snapshot.generation;
        self.busy_seen = false;
        self.sent = SentFrom::ThisConnection;
        self.lost = false;
        let text = self.prompt.text().trim();
        self.distinct = items
            && ends_there(snapshot)
            && !text.is_empty()
            // A few words may well stand in what isn't at hand.
            && (!snapshot.has_earlier || text.len() >= TELLING_BYTES)
            && !self.reads_as_one_in(snapshot);
    }

    /// Whether one of the reader's messages in `snapshot`'s transcript reads
    /// as this one does.
    fn reads_as_one_in(&self, snapshot: &Snapshot) -> bool {
        let text = self.prompt.text().trim();
        snapshot.items.iter().rev().any(|item| {
            item.role == chat::Role::User
                && matches!(&item.content, ItemContent::Text { text: shown, .. }
                    if shown.trim() == text)
        })
    }

    /// Whether `snapshot` shows this message, sent over a connection since
    /// lost, as only a [`Self::distinct`] one can be told.
    fn found_in(&self, snapshot: &Snapshot, items: bool) -> bool {
        self.distinct
            && self.sent != SentFrom::ThisConnection
            && items
            && ends_there(snapshot)
            && self.reads_as_one_in(snapshot)
    }

    /// Whether the provider that took this message could not have outlived
    /// the change to `current`: a computer restart ends every provider, and a
    /// new run of the daemon ends one that does not outlive its daemon.
    fn provider_lost_in(&self, current: Option<&DaemonRun>, retains_provider: bool) -> bool {
        let Some((service, current)) = self.service.as_ref().zip(current) else {
            return false;
        };
        service.proof.boot_id != current.proof.boot_id
            || (!retains_provider && !same_daemon_run(service, current))
    }

    /// Whether this message, not yet answered for, is saved as not confirmed:
    /// it is a copy of one that may have arrived, or it is with the daemon
    /// and nothing else will tell.
    fn leaves_unconfirmed(&self, leaving: Leaving) -> bool {
        !self.arrived
            && (!self.again.is_empty() || (leaving == Leaving::Window && self.service.is_some()))
    }

    /// Whether the transcript shows this message as its own: a message sent
    /// now, rather than one the provider holds for later.
    pub(super) fn in_transcript(&self) -> bool {
        self.mode == PromptMode::Send
    }

    /// Whether `snapshot` has nothing left to wait for: it shows the message, in the transcript
    /// or among those held for later, or it never will. A turn started and
    /// finished since has had this message's place in it; a reader looking
    /// at earlier history sees it arrive out of view; an exited conversation
    /// shows nothing more, and is asked [`Self::went_down_in`] first. A
    /// message steered into a turn has had its place once that turn is over.
    /// A snapshot without its items, as a hidden chat's is, can only show
    /// where the message is held.
    fn settled_by(&self, snapshot: &Snapshot, items: bool) -> bool {
        self.reached(snapshot, items)
            || (snapshot.turn_generation > self.turns && !snapshot.busy)
            || (self.mode == PromptMode::Steer
                && snapshot.generation > self.generation
                && !snapshot.busy)
            || (items && snapshot.has_later && snapshot.turn_generation > self.turns)
            || snapshot.exited
    }

    /// Whether `snapshot` shows a message that arrived since this one went,
    /// in the transcript or among those held for later. Codex and Oh My Pi
    /// don't list one steered into their turn, so another queued behind it
    /// says nothing of it: only a steered one does, or this very message, put
    /// off to a turn of its own.
    fn reached(&self, snapshot: &Snapshot, items: bool) -> bool {
        (items && self.newer_user_message_in(snapshot))
            || snapshot.queued_messages.iter().any(|message| {
                !self.held.contains(&message.id)
                    && (self.mode != PromptMode::Steer
                        || message.delivery != chat::QueueDelivery::NextTurn
                        || self.is_held_as(message, snapshot))
            })
    }

    /// Whether `message`, held for later, reads as this one does: as it was
    /// written, or with its skills spelled as they were sent.
    fn is_held_as(&self, message: &chat::QueuedMessage, snapshot: &Snapshot) -> bool {
        let text = self.prompt.text().trim();
        let reads = |text: &str| match message.cut_text() {
            Some(beginning) => text.starts_with(beginning.trim()),
            None => message.text.trim() == text,
        };
        reads(text) || reads(&completion::invocations(text, &snapshot.skills))
    }

    /// Whether `snapshot` shows the provider gone before this message had its
    /// place in the conversation, or the turn it was steered into failed. A
    /// provider can take a message, and even begin its turn, before it keeps
    /// it: Codex does. One held for later comes back with the others held.
    fn went_down_in(&self, snapshot: &Snapshot, items: bool) -> bool {
        if self.reached(snapshot, items) {
            return false;
        }
        match self.mode {
            PromptMode::Steer => {
                snapshot.exited
                    || (snapshot.generation > self.generation
                        && !snapshot.busy
                        && reported_error(snapshot).is_some()
                        && reported_error(snapshot) != self.error.as_deref())
            }
            PromptMode::Send => {
                snapshot.exited
                    && snapshot.generation > self.generation
                    && !self.turn_over_in(snapshot)
            }
            PromptMode::Queue => false,
        }
    }

    /// Whether `snapshot`, of a provider that is gone, shows that the turn
    /// this message started was over by then. A long turn leaves the message
    /// before the window, so the items alone can't tell. A provider is parked
    /// only with nothing in hand, and a turn cut off has no finish.
    fn turn_over_in(&self, snapshot: &Snapshot) -> bool {
        snapshot.provider_parked
            || (snapshot.turn_generation > self.turns && snapshot.finished_at.is_some())
    }

    /// The command that sends this message.
    fn command(&self) -> Command {
        Command::Prompt {
            text: self.prompt.text().to_owned(),
            attachments: self.prompt.attachments.clone(),
            mode: self.mode,
        }
    }

    /// Whether the reader's newest message in `snapshot` arrived since this
    /// went. As the window moves through history, or a hidden chat is shown,
    /// another can be the newest there without having arrived. Only a turn
    /// begun since then tells of a message that starts one; its text doesn't,
    /// which the reader may have sent before. One that joins the turn under
    /// way has only its text to tell it by.
    fn newer_user_message_in(&self, snapshot: &Snapshot) -> bool {
        let newest = newest_user_message(snapshot).map(|(id, _)| id);
        if newest.is_none() || newest == self.newest_user.as_deref() {
            return false;
        }
        (self.from_end && ends_there(snapshot))
            || snapshot.turn_generation > self.turns
            || (!self.in_transcript() && self.seen_in(snapshot, true))
    }

    /// Whether `snapshot`, `waited` out [`TURN_PATIENCE`] since the provider
    /// took this message, shows a conversation that is not starting its
    /// turn and reports nothing wrong: there is nothing more to wait for.
    fn quiet_in(&self, snapshot: &Snapshot, waited: bool) -> bool {
        waited && self.never_began(snapshot) && reported_error(snapshot).is_none()
    }

    /// Whether `snapshot` shows the conversation idle since this message
    /// went, with its turn not begun.
    fn never_began(&self, snapshot: &Snapshot) -> bool {
        self.in_transcript()
            && snapshot.generation > self.generation
            && !snapshot.busy
            && !snapshot.exited
            && snapshot.turn_generation == self.turns
    }

    /// Whether `snapshot` shows the turn this message was to start failing
    /// before it began: the provider took the message, then stopped working
    /// with an error of its own and no turn begun. Nothing of it reached the
    /// conversation, as a message shown there begins a turn. The error tells
    /// only once it differs from the one shown when this went, or the
    /// conversation was seen working first, or [`TURN_PATIENCE`] is `waited`
    /// out: the same error again is this message failing the same way.
    fn failed_in(&self, snapshot: &Snapshot, waited: bool) -> bool {
        self.never_began(snapshot)
            && reported_error(snapshot).is_some()
            && (reported_error(snapshot) != self.error.as_deref() || self.busy_seen || waited)
    }

    /// Whether `snapshot` shows this very message anywhere since it went:
    /// among the reader's messages after the newest it had then, or among
    /// those held for later. A message whose outcome is unknown may arrive
    /// behind others sent since. Where the window doesn't show which of the
    /// reader's messages came after that one, an older message can read the
    /// same, so one that starts a turn is not looked for until a turn has.
    /// One sent over another connection is never looked for: see [`SentFrom`].
    fn seen_in(&self, snapshot: &Snapshot, items: bool) -> bool {
        let text = self.prompt.text().trim();
        if text.is_empty() || self.sent != SentFrom::ThisConnection {
            return false;
        }
        let held = snapshot
            .queued_messages
            .iter()
            .any(|message| !self.held.contains(&message.id) && self.is_held_as(message, snapshot));
        let told = !self.in_transcript()
            || snapshot.turn_generation > self.turns
            || (self.from_end
                && (ends_there(snapshot)
                    || snapshot
                        .items
                        .iter()
                        .any(|item| Some(item.id.as_str()) == self.newest_user.as_deref())));
        held || (items
            && told
            && snapshot
                .items
                .iter()
                .rev()
                .take_while(|item| Some(item.id.as_str()) != self.newest_user.as_deref())
                .any(|item| {
                    item.role == chat::Role::User
                        && matches!(&item.content, ItemContent::Text { text: shown, .. }
                            if shown.trim() == text)
                }))
    }

    /// Whether `snapshot` shows this very message, where it is going.
    fn shown_in(&self, snapshot: &Snapshot, items: bool) -> bool {
        let text = self.prompt.text().trim();
        if text.is_empty() {
            return false;
        }
        if self.in_transcript() {
            items
                && self.newer_user_message_in(snapshot)
                && newest_user_message(snapshot).is_some_and(|(_, shown)| shown.trim() == text)
        } else {
            snapshot.queued_messages.iter().any(|message| {
                !self.held.contains(&message.id) && self.is_held_as(message, snapshot)
            })
        }
    }
}

fn held_messages(snapshot: &Snapshot) -> impl Iterator<Item = &str> {
    snapshot
        .queued_messages
        .iter()
        .map(|message| message.id.as_str())
}

/// Whether `service` and `current` name the same running daemon process.
/// Daemons without a turn take a fresh proof on every start, so matching
/// proof names the same run when either side carries no turn.
fn same_daemon_run(service: &DaemonRun, current: &DaemonRun) -> bool {
    service.proof == current.proof
        && match (service.turn, current.turn) {
            (Some(sent), Some(now)) => sent == now,
            (None, _) | (_, None) => true,
        }
}

/// Whether `snapshot`'s items reach the end of the conversation.
fn ends_there(snapshot: &Snapshot) -> bool {
    !snapshot.has_later && !snapshot.history_loading
}

/// The reader's newest message in `snapshot`'s transcript, by ID, with its
/// text where it has any.
fn newest_user_message(snapshot: &Snapshot) -> Option<(&str, &str)> {
    snapshot.items.iter().rev().find_map(|item| {
        if item.role != chat::Role::User {
            return None;
        }
        match &item.content {
            ItemContent::Text { text, .. } => Some((item.id.as_str(), text.as_str())),
            ItemContent::Image { .. } => Some((item.id.as_str(), "")),
            _ => None,
        }
    })
}

/// What a command the provider accepted changed, shown until the
/// conversation shows it too.
#[allow(clippy::large_enum_variant)] // Only a few exist at a time.
enum Effect {
    Outgoing(Outgoing),
    Choice(Choice),
    /// The permission settings of a conversation that reported none yet.
    PermissionSettings,
}

/// The error `snapshot` has from the provider, which can be about a command
/// it took. That the chat has yet to get its permission mode never is.
fn reported_error(snapshot: &Snapshot) -> Option<&str> {
    snapshot
        .error
        .as_deref()
        .and_then(chat::failure::without_mode_notice)
}

struct Settling {
    effect: Effect,
    /// The error reported as the command went, as [`PendingCommand::error`]
    /// says.
    error: Option<String>,
    accepted: Instant,
}

impl Settling {
    /// Whether a choice the provider took no longer needs showing ahead of
    /// what `snapshot` reports: it reports the choice, or that it could not
    /// be made, or has had its time to report it. An idle conversation may
    /// report nothing more, so none of this waits for another report. One
    /// that has had its time isn't refused: it may count only from the next
    /// turn, which the conversation says itself.
    fn choice_settled_by(&self, choice: &Choice, snapshot: &Snapshot) -> bool {
        // A mode that is set, though not all of it, is told as an error too,
        // ahead of the report of the mode itself.
        let refusal = reported_error(snapshot).filter(|error| !chat::failure::says_mode_set(error));
        choice.shown_by(snapshot)
            || snapshot.exited
            || (refusal.is_some() && refusal != self.error.as_deref())
            || self.accepted.elapsed() >= CHOICE_PATIENCE
    }

    /// Whether permission settings the provider was asked for are no longer
    /// to be waited for: `snapshot` reports them, or an error since, or they
    /// have had their time to come.
    fn permission_settings_settled_by(&self, snapshot: &Snapshot) -> bool {
        snapshot.permissions.is_some()
            || snapshot.exited
            || (snapshot.error.is_some() && snapshot.error != self.error)
            || self.accepted.elapsed() >= CHOICE_PATIENCE
    }
}

/// What one publication settled of a chat's commands.
#[derive(Default)]
pub(super) struct Settled {
    /// Whether anything shown of them changed.
    pub(super) changed: bool,
    /// Messages the provider took whose turn failed before it began, in the
    /// order they were sent.
    pub(super) failed: Vec<Outgoing>,
}

/// A chat's commands: the one in flight, those waiting behind it, and those
/// accepted but not yet shown by the conversation.
#[derive(Default)]
pub(super) struct Commands {
    in_flight: Option<PendingCommand>,
    /// A Stop or an answer sent while the message in flight is unanswered,
    /// as [`Self::overtaking`] allows.
    ahead: Option<PendingCommand>,
    waiting: VecDeque<(PendingCommand, Command)>,
    settling: Vec<Settling>,
    /// Messages whose outcome the provider never confirmed, with the
    /// command that sent each, until the conversation shows them or the
    /// reader lets them go. They hold nothing else up.
    unconfirmed: Vec<Unconfirmed>,
    /// Whether a look back at those still being delivered is on its way.
    asks_delivering: bool,
    /// The turn that what is held waits for, until it is shown.
    turn_after: Option<TurnAfter>,
    /// Whether the messages [`Self::accepted`], which are saved, changed
    /// since [`Self::take_accepted_changed`].
    accepted_changed: bool,
    /// See [`Self::permission_error`].
    permission_error: Option<String>,
    /// Set while everything here waits for the provider of the chat, attached
    /// again, to take commands.
    back: Option<again::Back>,
}

/// A turn yet to be shown here: one that a held provider command may start, as
/// Codex answers `/goal resume`, and shows it, before it starts the goal's turn,
/// or one that a held message met.
struct TurnAfter {
    /// The turns there were when the command or message went.
    turns: u64,
    went: Instant,
    /// The chat that looks again once [`TURN_PATIENCE`] is over.
    looking: Option<Target>,
}

/// Where a message not confirmed stands, as its row says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Standing {
    /// The daemon is being asked what became of it.
    Checking,
    /// The provider was given it, and has yet to answer.
    Delivering,
    /// It may have arrived, and whether it can be sent again.
    Unknown(bool),
}

/// A message the provider may or may not have taken.
pub(super) struct Unconfirmed {
    pub(super) outgoing: Outgoing,
    pub(super) command: Command,
    doubt: Doubt,
}

/// What this window knows of a message whose outcome was never confirmed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Doubt {
    /// The daemon is to be asked what became of it.
    ToAsk,
    /// It has been asked.
    Asked,
    /// The provider was given it, and has yet to answer.
    Delivering,
    /// Nobody can say: only the reader can tell, from the conversation.
    Unknown,
}

/// What withdrawing blocked waiting prompts returned or left in place.
#[derive(Default)]
pub(super) struct WithdrawnPrompts {
    pub(super) outgoing: Vec<Outgoing>,
    pub(super) unconfirmed: bool,
    pub(super) followups: bool,
    /// Whether a request that the agent cancel something it scheduled went
    /// with them, which leaves that scheduled.
    pub(super) schedule_stop: bool,
}

/// A command to send now, and the key its message goes under.
pub(super) struct Dispatch {
    pub(super) id: u64,
    pub(super) command: Command,
    pub(super) delivery: Option<chat::DeliveryKey>,
    /// What a Stop that goes ahead takes back, as
    /// [`Commands::withdraw_overtaken`] says.
    pub(super) withdrawn: WithdrawnPrompts,
    /// See [`PendingCommand::saw`].
    pub(super) saw: Option<u64>,
}

impl Commands {
    /// Whether nothing is on its way to the provider, nor waiting to go.
    pub(super) fn is_idle(&self) -> bool {
        self.in_flight.is_none() && self.ahead.is_none() && self.waiting.is_empty()
    }

    /// Whether all that is on its way, if anything, moves the reader through
    /// the conversation. Nothing is lost by connecting without its answer.
    pub(super) fn only_reads_history(&self) -> bool {
        self.pending_change().is_none()
    }

    /// The first request we must hear back about before replacing this connection.
    pub(super) fn pending_change(&self) -> Option<&PendingCommand> {
        self.iter()
            .find(|pending| pending.page.is_none() && !pending.seeks())
    }

    /// The first live request already sent to the actor that must settle
    /// before resuming it, ignoring history reads and put-off commands.
    pub(super) fn live_pending_change(&self) -> Option<&PendingCommand> {
        self.in_flight
            .iter()
            .chain(&self.ahead)
            .find(|pending| !pending.is_put_off() && pending.page.is_none() && !pending.seeks())
    }

    /// Whether a draft's first message is with the daemon, which has yet to
    /// answer for it.
    pub(super) fn first_prompt_awaits_receipt(&self) -> bool {
        self.in_flight.as_ref().is_some_and(|pending| {
            pending.queued == Some(QueuedStep::Prompt)
                && !pending.is_not_taken()
                && pending
                    .message()
                    .is_some_and(|message| message.service.is_some())
        })
    }

    /// Notes that the message in flight as `id` goes to the daemon at
    /// `service`.
    pub(super) fn goes_to(&mut self, id: u64, service: DaemonRun) {
        if let Some(pending) = self.in_flight.as_mut().filter(|pending| pending.id == id)
            && pending.request.is_none()
            && let Some(message) = pending.outgoing.as_mut().or(pending.carried.as_mut())
        {
            message.service = Some(service);
        }
    }

    /// Keeps the message in flight as not confirmed, now that the connection
    /// it went over is gone, which leaves nobody to answer for it. Returns
    /// its command. `None` where none went, or was taken, or the conversation
    /// shows it.
    pub(super) fn doubt_in_flight(&mut self) -> Option<PendingCommand> {
        let pending = self
            .in_flight
            .as_mut()
            .filter(|pending| !pending.is_not_taken())?;
        pending
            .message()
            .filter(|message| message.service.is_some())?;
        let (outgoing, command) = pending.take_message()?;
        let pending = self.in_flight.take();
        self.hold_unconfirmed(outgoing, command);
        pending
    }

    pub(super) fn in_flight(&self) -> Option<&PendingCommand> {
        self.in_flight.as_ref()
    }

    #[cfg(test)]
    pub(super) fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// Takes `by` off the time since each accepted command was accepted.
    #[cfg(test)]
    pub(super) fn age(&mut self, by: Duration) {
        for settling in &mut self.settling {
            settling.accepted = settling.accepted.checked_sub(by).unwrap();
        }
        if let Some(after) = &mut self.turn_after {
            after.went = after.went.checked_sub(by).unwrap();
        }
    }

    /// Tells `mark` where each message stands that
    /// [`Self::unconfirmed_to_save`] or [`Self::unsent_to_save`] may save.
    pub(super) fn mark_unsent(&self, mark: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        for pending in self.iter() {
            (pending.id, &pending.followups, pending.request.is_some()).hash(mark);
            pending.queued.is_some().hash(mark);
            for outgoing in [&pending.outgoing, &pending.carried] {
                outgoing.as_ref().map(Outgoing::standing).hash(mark);
            }
        }
        self.in_flight.as_ref().map(|pending| pending.id).hash(mark);
        for outgoing in self.accepted() {
            outgoing.standing().hash(mark);
        }
        self.unconfirmed.len().hash(mark);
        for unconfirmed in &self.unconfirmed {
            unconfirmed.outgoing.standing().hash(mark);
        }
    }

    /// Every command not yet answered, in the order it goes.
    pub(super) fn iter(&self) -> impl Iterator<Item = &PendingCommand> {
        self.in_flight
            .iter()
            .chain(&self.ahead)
            .chain(self.waiting.iter().map(|(pending, _)| pending))
    }

    /// Whether nothing of the reader's is on its way, nor accepted or in
    /// doubt without the conversation showing what became of it.
    fn all_shown(&self) -> bool {
        self.is_idle() && self.accepted().next().is_none() && self.unconfirmed.is_empty()
    }

    /// The command given last.
    pub(super) fn newest_mut(&mut self) -> Option<&mut PendingCommand> {
        self.in_flight
            .iter_mut()
            .chain(&mut self.ahead)
            .chain(self.waiting.back_mut().map(|(pending, _)| pending))
            .max_by_key(|pending| pending.id)
    }

    /// Whether a Stop is on its way, which another Stop would only repeat.
    pub(super) fn stopping(&self) -> bool {
        self.repeats(&Command::Interrupt)
    }

    /// Whether `command` would only repeat one still on its way: the newest
    /// of its kind asks the same. A model chosen, another, then the first
    /// again is a change of mind, and the last of them goes.
    pub(super) fn repeats(&self, command: &Command) -> bool {
        if let Some(request) = command.answered_request() {
            // A request takes one answer; a second click, whichever choice it
            // was on, comes too late.
            return self.answering(request);
        }
        self.iter()
            .filter(|pending| pending.same_kind(command))
            .last()
            .is_some_and(|pending| pending.repeat.as_ref() == Some(command))
    }

    /// Whether an answer to `request` is on its way.
    pub(super) fn answering(&self, request: &str) -> bool {
        self.iter()
            .any(|pending| pending.request.as_deref() == Some(request))
    }

    /// Whether an answer to `question` is on its way.
    pub(super) fn answering_field(&self, question: &AskedField) -> bool {
        self.iter().any(|pending| pending.asked.contains(question))
    }

    /// The questions whose answer has left for the provider.
    pub(super) fn sent_answers(&self) -> impl Iterator<Item = &AskedField> {
        self.in_flight
            .iter()
            .chain(&self.ahead)
            .flat_map(|pending| &pending.asked)
    }

    /// Whether a command is carrying held follow-ups to the provider.
    pub(super) fn carrying_followups(&self) -> bool {
        self.iter().any(|pending| !pending.followups.is_empty())
    }

    /// Whether the held follow-up `id` is on its way to the provider.
    pub(super) fn sends_followup(&self, id: u64) -> bool {
        self.in_flight
            .as_ref()
            .is_some_and(|pending| pending.followups.contains(&id))
    }

    /// Whether a change the person made to this conversation's permissions
    /// is still on its way, which the permissions panel says it is waiting
    /// on. Reading the settings again is the app's own doing, not theirs.
    pub(super) fn awaiting_permissions(&self) -> bool {
        self.iter().any(PendingCommand::changes_permissions)
    }

    /// The error a change of this conversation's permissions, or a read of its
    /// permission settings, last came to. It stands for as long as the
    /// conversation reports it.
    pub(super) fn permission_error(&self) -> Option<&str> {
        self.permission_error.as_deref()
    }

    /// Keeps `error`, which `pending` came to, where that was a change of
    /// permissions or a read of their settings, as Load settings asks for. The
    /// same words said of anything else are no longer of them.
    pub(super) fn failed_with(&mut self, pending: &PendingCommand, error: &str) {
        let reads = pending
            .repeat
            .as_ref()
            .is_some_and(reports_permission_settings);
        if reads || pending.changes_permissions() {
            self.permission_error = Some(error.to_owned());
        } else {
            self.permission_error.take_if(|known| known == error);
        }
    }

    /// Adds a command to the end of the line without dispatching yet. Callers
    /// dispatch through `next_chat_command` so every waiting command passes the
    /// same device and ordering gates.
    pub(super) fn enqueue(
        &mut self,
        mut pending: PendingCommand,
        command: Command,
        snapshot: &Snapshot,
    ) {
        pending.held = command == Command::Interrupt && self.turn_coming(snapshot);
        pending.at_once = pending.held && snapshot.busy;
        pending.turns = snapshot.turn_generation;
        self.waiting.push_back((pending, command));
    }

    /// Whether something waiting has the agent work once it goes.
    pub(super) fn works_next(&self) -> bool {
        self.waiting.iter().any(|(_, command)| works(command))
    }

    /// Moves the command `id`, where it waits, before what has the agent work.
    pub(super) fn put_before_work(&mut self, id: u64) {
        let Some(work) = self.waiting.iter().position(|(_, command)| works(command)) else {
            return;
        };
        let mut waiting = self.waiting.iter();
        let at = waiting.position(|(pending, _)| pending.id == id);
        if let Some(at) = at.filter(|at| *at > work)
            && let Some(command) = self.waiting.remove(at)
        {
            self.waiting.insert(work, command);
        }
    }

    /// Whether a command here changes the setting that `command` does.
    pub(super) fn sets_as(&self, command: &Command) -> bool {
        self.iter()
            .filter_map(|pending| pending.repeat.as_ref())
            .any(|given| std::mem::discriminant(given) == std::mem::discriminant(command))
    }

    /// Drops what waits to change the setting that `command`, chosen since,
    /// changes.
    pub(super) fn supersede(&mut self, command: &Command) {
        self.waiting.retain(|(_, waiting)| {
            std::mem::discriminant(waiting) != std::mem::discriminant(command)
        });
    }

    /// Adds a command to the end of the line. Returns it to be sent now when
    /// nothing is ahead of it and it can go, as [`Self::next`] says.
    #[cfg(test)]
    pub(super) fn push(
        &mut self,
        pending: PendingCommand,
        command: Command,
        snapshot: &Snapshot,
    ) -> Option<Dispatch> {
        self.enqueue(pending, command, snapshot);
        self.next(snapshot, true)
    }

    /// Takes the command sent as `id` once its answer has come.
    pub(super) fn finish(&mut self, id: u64) -> Option<PendingCommand> {
        [&mut self.in_flight, &mut self.ahead]
            .into_iter()
            .find_map(|sent| sent.take_if(|pending| pending.id == id))
            .or_else(|| {
                // The conversation answered for one in line to go again.
                let mut waiting = self.waiting.iter();
                let at = waiting.position(|(pending, _)| pending.id == id)?;
                Some(self.waiting.remove(at)?.0)
            })
    }

    /// The window could not anchor the dispatch `id` to the live transcript.
    pub(super) fn forget_draft_position(&mut self, id: u64) {
        if let Some(pending) = self.in_flight.as_mut().filter(|pending| pending.id == id) {
            pending.sent_after = SentAfter::Unseen;
        }
    }

    /// Whether the command in flight carries the held follow-up `id`.
    fn sending_followup(&self, id: u64) -> bool {
        self.in_flight
            .as_ref()
            .is_some_and(|pending| pending.followups.contains(&id))
    }

    /// Whether a message the provider took has yet to start the turn it
    /// asks for.
    pub(super) fn turn_coming(&self, snapshot: &Snapshot) -> bool {
        !snapshot.exited
            && self.settling.iter().any(|settling| {
                matches!(&settling.effect, Effect::Outgoing(outgoing)
                    if outgoing.in_transcript() && snapshot.turn_generation == outgoing.turns)
            })
    }

    /// Holds what the window keeps until a turn begun since `pending` went is
    /// shown.
    pub(super) fn expect_turn(&mut self, pending: &PendingCommand) {
        self.turn_after = Some(TurnAfter {
            turns: pending.turns,
            went: Instant::now(),
            looking: None,
        });
    }

    /// What waits for the turn that the held command before it may start, or
    /// that it met, where `snapshot` doesn't show that turn yet.
    pub(super) fn wait_for_command_turn(
        &mut self,
        target: Target,
        snapshot: &Snapshot,
    ) -> Option<Task<Message>> {
        let after = self.turn_after.as_mut()?;
        let left = TURN_PATIENCE.saturating_sub(after.went.elapsed());
        if snapshot.turn_generation != after.turns || left.is_zero() {
            self.turn_after = None;
            return None;
        }
        if after.looking.replace(target) == Some(target) {
            return Some(Task::none());
        }
        Some(cosmic::task::future(async move {
            tokio::time::sleep(left).await;
            Message::ChatUi(Action::DispatchQueued(target))
        }))
    }

    /// Whether a permission mode chosen here has yet to reach the provider,
    /// or was taken so lately that its report may still be on its way.
    pub(super) fn permission_mode_coming(&self) -> bool {
        self.iter()
            .any(|pending| matches!(pending.choice, Some(Choice::PermissionMode(_))))
            || self.settling.iter().any(|settling| {
                matches!(settling.effect, Effect::Choice(Choice::PermissionMode(_)))
                    && settling.accepted.elapsed() < CHOICE_PATIENCE
            })
    }

    /// Whether the provider's permission settings were asked for, or a change
    /// to them, and a conversation that shows none has yet to report them.
    pub(super) fn permission_settings_coming(&self) -> bool {
        self.iter().any(|pending| {
            pending
                .repeat
                .as_ref()
                .is_some_and(reports_permission_settings)
        }) || self
            .settling
            .iter()
            .any(|settling| matches!(settling.effect, Effect::PermissionSettings))
    }

    /// Whether the message in flight is one the provider answers from
    /// within a turn: one for the running turn or its queue, or one whose
    /// turn has begun. Stop and an answer need not wait for that. They wait
    /// for a message whose turn has yet to begin, which they could overtake.
    fn unanswered_in_turn(&self, snapshot: &Snapshot) -> bool {
        self.in_flight
            .as_ref()
            .and_then(|pending| pending.outgoing.as_ref().or(pending.carried.as_ref()))
            .is_some_and(|message| {
                !message.in_transcript()
                    || (snapshot.busy && snapshot.turn_generation > message.turns)
            })
    }

    /// Whether the command in flight is a read, navigation, settings, or
    /// housekeeping command rather than a turn-starting, stopping, branching,
    /// auth-resuming, or request-answering command, so Stop or StopSubagent
    /// can overtake it safely.
    fn non_prompt_in_flight(&self) -> bool {
        self.in_flight.as_ref().is_some_and(|pending| {
            pending.outgoing.is_none()
                && pending.carried.is_none()
                && pending.queued.is_none()
                && match pending.repeat.as_ref() {
                    Some(
                        Command::LoadEarlier
                        | Command::LoadLater
                        | Command::Refresh
                        | Command::Seek { .. }
                        | Command::LoadFileChanges { .. }
                        | Command::LoadFileChangePatches { .. }
                        | Command::ReadTextCopy { .. }
                        | Command::ListBranches
                        | Command::SetModel { .. }
                        | Command::SetFastMode { .. }
                        | Command::SetPermissionMode { .. }
                        | Command::RefreshPermissions
                        | Command::UpdatePermissionSettings { .. }
                        | Command::DismissPermissionDenial { .. }
                        | Command::SetInterruptMode { .. }
                        | Command::RemoveQueued { .. }
                        | Command::SideQuestion(_)
                        | Command::StopScheduled(_)
                        | Command::ShowSchedule(_),
                    ) => true,
                    Some(
                        Command::Prompt { .. }
                        | Command::Slash { .. }
                        | Command::Compact
                        | Command::Interrupt
                        | Command::StopSubagent { .. }
                        | Command::StartQueued { .. }
                        | Command::SendQueuedNow
                        | Command::RunScheduled { .. }
                        | Command::RunMissed(_)
                        | Command::Branch { .. }
                        | Command::ResumeAfterLogin { .. }
                        | Command::Answer { .. }
                        | Command::RevisePlan { .. },
                    )
                    | None => false,
                }
        })
    }

    /// The waiting Stop or answer that goes now, ahead of the answer to the
    /// command in flight. One goes at a time, in the order given.
    fn overtaking(&self, snapshot: &Snapshot) -> Option<usize> {
        if self.ahead.is_some() {
            return None;
        }
        let in_turn = self.unanswered_in_turn(snapshot);
        let non_prompt = !in_turn && self.non_prompt_in_flight();
        if !in_turn && !non_prompt {
            return None;
        }
        let coming = self.turn_coming(snapshot);
        self.waiting
            .iter()
            .position(|(pending, command)| match command {
                command if in_turn && command.answered_request().is_some() => true,
                Command::Interrupt => snapshot.busy && (pending.at_once || !coming),
                Command::StopSubagent { .. } => true,
                _ => false,
            })
    }

    /// Withdraws what waits before `index`, where a Stop that goes ahead was,
    /// and would set the agent working again once sent: messages, and
    /// requests to send what is queued or to compact.
    fn withdraw_overtaken(&mut self, index: usize) -> WithdrawnPrompts {
        let later = self.waiting.split_off(index);
        let mut withdrawn = self.withdraw_blocked_prompts();
        self.waiting.retain(|(_, command)| {
            // With every message gone, a prompt still here is a request to
            // cancel something scheduled.
            withdrawn.schedule_stop |= matches!(command, Command::Prompt { .. });
            !matches!(
                command,
                Command::Prompt { .. }
                    | Command::Compact
                    | Command::StartQueued { .. }
                    | Command::SendQueuedNow
            )
        });
        self.waiting.extend(later);
        withdrawn
    }

    /// Withdraws the waiting answers whose request's ID is another's among
    /// `requests`, those open now. One whose request is gone still goes, and
    /// the provider says so.
    pub(super) fn withdraw_misdirected(
        &mut self,
        requests: &[chat::Request],
    ) -> Vec<PendingCommand> {
        let mut withdrawn = Vec::new();
        for (pending, command) in std::mem::take(&mut self.waiting) {
            let misdirected = pending.answered.as_ref().is_some_and(|read| {
                requests
                    .iter()
                    .find(|open| open.id == read.id)
                    .is_some_and(|open| !unsent_answers::takes_answer(read, open, &command))
            });
            if misdirected {
                withdrawn.push(pending);
            } else {
                self.waiting.push_back((pending, command));
            }
        }
        withdrawn
    }

    /// Puts the next waiting command in flight, if none is, as `snapshot`
    /// allows. One that acts on the turn waits while a message sent ahead
    /// of it has yet to start that turn. A message for a turn that is over
    /// by the time it goes, or never came, goes as a message of its own, and
    /// a request that waited to stop it is dropped: there is nothing to stop.
    /// `items` says whether `snapshot` carries its transcript. Nothing goes
    /// ahead of what was put off.
    pub(super) fn next(&mut self, snapshot: &Snapshot, items: bool) -> Option<Dispatch> {
        if self.awaits_chat() || self.has_put_off() {
            return None;
        }
        if let Some(index) = self.overtaking(snapshot) {
            let (mut pending, command) = self.waiting.remove(index)?;
            let withdrawn = match command {
                Command::Interrupt => self.withdraw_overtaken(index),
                _ => WithdrawnPrompts::default(),
            };
            let (id, saw) = (pending.id, pending.saw);
            pending.turns = snapshot.turn_generation;
            pending.went = Some(command.clone());
            self.ahead = Some(pending);
            return Some(Dispatch {
                id,
                command,
                delivery: None,
                withdrawn,
                saw,
            });
        }
        if self.in_flight.is_some() || self.ahead.is_some() {
            return None;
        }
        let coming = self.turn_coming(snapshot);
        loop {
            let (pending, command) = self.waiting.front_mut()?;
            if acts_on_turn(command) && !pending.at_once {
                if coming {
                    pending.held = true;
                    return None;
                }
                if !snapshot.busy {
                    match command {
                        Command::Prompt { mode, .. } => {
                            *mode = PromptMode::Send;
                            if let Some(outgoing) = &mut pending.outgoing {
                                outgoing.mode = PromptMode::Send;
                            }
                        }
                        _ if pending.held => {
                            self.waiting.pop_front();
                            continue;
                        }
                        _ => {}
                    }
                }
            }
            let (mut pending, command) = self.waiting.pop_front()?;
            if let Some(sent) = &pending.sent {
                // Anchor the draft when it actually goes. A preceding send
                // with the same text may still arrive first.
                let repeat = self
                    .accepted()
                    .chain(self.unconfirmed.iter().map(|message| &message.outgoing))
                    .any(|outgoing| outgoing.prompt.text().trim() == sent.trim());
                pending.sent_after = if repeat {
                    SentAfter::Unseen
                } else {
                    super::sent_after(snapshot, sent)
                };
            }
            for outgoing in pending.outgoing.iter_mut().chain(&mut pending.carried) {
                outgoing.leaves_after(snapshot, items);
            }
            pending.error = reported_error(snapshot).map(str::to_owned);
            pending.turns = snapshot.turn_generation;
            let (id, saw) = (pending.id, pending.saw);
            let delivery = pending.delivery();
            pending.went = Some(command.clone());
            self.in_flight = Some(pending);
            return Some(Dispatch {
                id,
                command,
                delivery,
                withdrawn: WithdrawnPrompts::default(),
                saw,
            });
        }
    }

    /// Marks the messages the provider took whose turn has yet to begin as
    /// stopped by the reader, as [`Outgoing::stopped`] says.
    fn stop_before_turn(&mut self, snapshot: &Snapshot) {
        for settling in &mut self.settling {
            if let Effect::Outgoing(outgoing) = &mut settling.effect
                && outgoing.in_transcript()
                && snapshot.turn_generation == outgoing.turns
            {
                outgoing.stopped = true;
            }
        }
    }

    /// Withdraws the waiting messages, which must not reach the provider
    /// ahead of one it refused. Other waiting commands still go. A message
    /// being sent again goes back to those not confirmed, as
    /// [`Outgoing::again`] says.
    pub(super) fn withdraw_messages(&mut self) -> Vec<Outgoing> {
        self.withdraw_messages_matching(|_| true)
    }

    /// Whether the next waiting command that [`Self::next`] would dispatch
    /// carries attachments, without advancing the queue.
    pub(super) fn next_carries_attachments(&self, snapshot: &Snapshot) -> bool {
        if self.in_flight.is_some() || self.ahead.is_some() {
            return false;
        }
        let coming = self.turn_coming(snapshot);
        for (pending, command) in &self.waiting {
            if acts_on_turn(command) && !pending.at_once {
                if coming {
                    return false;
                }
                if !snapshot.busy && !matches!(command, Command::Prompt { .. }) && pending.held {
                    continue;
                }
            }
            return command.carries_attachments();
        }
        false
    }

    /// Withdraws every waiting prompt when the next one to go can't be sent
    /// (such as one carrying attachments after the pane moved off the
    /// primary). Other waiting commands still go. Messages sent again return
    /// to unconfirmed; held follow-ups stay in `Runtime::followups`.
    pub(super) fn withdraw_blocked_prompts(&mut self) -> WithdrawnPrompts {
        let mut outgoing = Vec::new();
        let mut again = Vec::new();
        let mut followups = false;
        self.waiting.retain_mut(|(pending, command)| {
            if let Some(message) = pending.outgoing.take() {
                if !message.again.is_empty() {
                    again.push((message, command.clone()));
                } else {
                    outgoing.push(message);
                }
                return false;
            }
            if !pending.followups.is_empty() {
                followups = true;
                return false;
            }
            !command.carries_attachments()
        });
        let unconfirmed = !again.is_empty();
        for (message, command) in again {
            self.return_unconfirmed(message, command);
        }
        WithdrawnPrompts {
            outgoing,
            unconfirmed,
            followups,
            schedule_stop: false,
        }
    }

    /// Takes out the waiting messages that may have arrived when they went
    /// before.
    fn withdraw_doubted(&mut self) -> Vec<(PendingCommand, Command)> {
        let (doubted, waiting) = std::mem::take(&mut self.waiting)
            .into_iter()
            .partition(|(pending, _)| pending.is_doubted() && pending.message().is_some());
        self.waiting = waiting;
        Vec::from(doubted)
    }

    pub(super) fn withdraw_messages_for_source(
        &mut self,
        source: &cagents_ui_composer::history::RecoverySource,
    ) -> Vec<Outgoing> {
        self.withdraw_messages_matching(|pending| pending.prompt_source.as_ref() == Some(source))
    }

    fn withdraw_messages_matching(
        &mut self,
        matches: impl Fn(&PendingCommand) -> bool,
    ) -> Vec<Outgoing> {
        let mut withdrawn = Vec::new();
        let mut again = Vec::new();
        self.waiting.retain_mut(|(pending, command)| {
            if !matches(pending) {
                return true;
            }
            match pending.outgoing.take() {
                Some(outgoing) if !outgoing.again.is_empty() => {
                    again.push((outgoing, command.clone()));
                    false
                }
                Some(outgoing) => {
                    withdrawn.push(outgoing);
                    false
                }
                None => true,
            }
        });
        for (outgoing, command) in again {
            self.return_unconfirmed(outgoing, command);
        }
        withdrawn
    }

    /// Puts `outgoing`, sent again by `command`, back among the messages
    /// not confirmed, as it was before it was sent again.
    pub(super) fn return_unconfirmed(&mut self, mut outgoing: Outgoing, command: Command) {
        if let Some(before) = outgoing.again.pop() {
            outgoing.delivery = before.key;
            outgoing.service = before.service;
            outgoing.distinct = false;
            outgoing.lost = before.lost;
        }
        self.keep_unconfirmed(outgoing, command, Doubt::Unknown);
    }

    fn keep_unconfirmed(&mut self, outgoing: Outgoing, command: Command, doubt: Doubt) {
        let at = self
            .unconfirmed
            .partition_point(|kept| kept.outgoing.written <= outgoing.written);
        self.unconfirmed.insert(
            at,
            Unconfirmed {
                outgoing,
                command,
                doubt,
            },
        );
    }

    /// Takes every command still waiting locally behind an in-flight command
    /// or a settling turn, as when the connection they waited for drops.
    fn drain_waiting(&mut self) -> Vec<(PendingCommand, Command)> {
        std::mem::take(&mut self.waiting).into_iter().collect()
    }

    /// Forgets every command, as when the connection they went over is
    /// gone. Returns the messages that had not been accepted, in order, with
    /// the changes to a plan an answer carried.
    ///
    /// A message never confirmed stays as it is: returned to the composer,
    /// it could be sent twice, and forgotten, one that never arrived would
    /// be lost. The conversation lets go of it once it shows it.
    pub(super) fn abandon(&mut self) -> Vec<Outgoing> {
        self.settling.clear();
        self.back = None;
        let pending = self
            .in_flight
            .take()
            .into_iter()
            .chain(self.ahead.take())
            .map(|mut pending| {
                let command = pending.went.take();
                (pending, command)
            })
            .chain(
                std::mem::take(&mut self.waiting)
                    .into_iter()
                    .map(|(pending, command)| (pending, Some(command))),
            );
        let mut unsent = Vec::new();
        for (mut pending, command) in pending.collect::<Vec<_>>() {
            let Some(outgoing) = pending.take_unsent() else {
                continue;
            };
            match command {
                Some(command) if !outgoing.again.is_empty() => {
                    self.return_unconfirmed(outgoing, command)
                }
                _ => unsent.push(outgoing),
            }
        }
        unsent
    }

    /// Keeps what an accepted command changed shown until the conversation
    /// shows it, as [`Self::settle`] says. A message it already shows needs
    /// nothing more.
    pub(super) fn accept(&mut self, pending: &mut PendingCommand, snapshot: &Snapshot) {
        let error = pending.error.take();
        let settling = |effect| Settling {
            effect,
            error: error.clone(),
            accepted: Instant::now(),
        };
        let message = match pending.outgoing.take() {
            // Changes to a plan went with its answer, and the plan leaving is
            // all the conversation shows of them.
            Some(outgoing) => {
                Some(outgoing).filter(|outgoing| !outgoing.arrived && pending.request.is_none())
            }
            None => pending.carried.take(),
        };
        if let Some(outgoing) = message.filter(|outgoing| !outgoing.echoed) {
            self.accepted_changed = true;
            self.settling.push(settling(Effect::Outgoing(outgoing)));
        }
        if let Some(choice) = pending.choice.clone() {
            self.settling.push(settling(Effect::Choice(choice)));
        }
        if snapshot.permissions.is_none()
            && pending
                .repeat
                .as_ref()
                .is_some_and(reports_permission_settings)
        {
            self.settling.push(settling(Effect::PermissionSettings));
        }
    }

    /// Lets go of what `snapshot` now shows. A choice the provider took
    /// waits for the conversation to report it, as
    /// [`Settling::choice_settled_by`] says; a message for its own arrival,
    /// as [`Outgoing::settled_by`] does, unless its turn fails first. The
    /// message in flight stops being drawn once the conversation shows it.
    /// `items` says whether `snapshot` carries its transcript.
    pub(super) fn settle(&mut self, snapshot: &Snapshot, items: bool) -> Settled {
        let mut settled = Settled::default();
        let before = self.settling.len();
        let accepted = self.accepted().count();
        for settling in std::mem::take(&mut self.settling) {
            match settling.effect {
                Effect::Choice(ref choice) => {
                    if !settling.choice_settled_by(choice, snapshot) {
                        self.settling.push(settling);
                    } else if matches!(choice, Choice::PermissionMode(_))
                        && !choice.shown_by(snapshot)
                        && !snapshot.exited
                        && reported_error(snapshot) != settling.error.as_deref()
                    {
                        // What undid the choice is what went wrong with it.
                        self.permission_error = reported_error(snapshot).map(str::to_owned);
                    }
                }
                Effect::PermissionSettings => {
                    if !settling.permission_settings_settled_by(snapshot) {
                        self.settling.push(settling);
                    }
                }
                Effect::Outgoing(mut outgoing) => {
                    let waited = settling.accepted.elapsed() >= TURN_PATIENCE;
                    let quiet = outgoing.quiet_in(snapshot, waited);
                    if outgoing.went_down_in(snapshot, items) {
                        self.keep_lost(outgoing);
                    } else if outgoing.settled_by(snapshot, items) || (quiet && !outgoing.stopped) {
                    } else if outgoing.failed_in(snapshot, waited) || quiet {
                        settled.failed.push(outgoing);
                    } else {
                        outgoing.busy_seen |= snapshot.busy;
                        self.settling.push(Settling {
                            effect: Effect::Outgoing(outgoing),
                            ..settling
                        });
                    }
                }
            }
        }
        let unconfirmed = self.unconfirmed.len();
        self.unconfirmed.retain(|Unconfirmed { outgoing, .. }| {
            !outgoing.seen_in(snapshot, items) && !outgoing.found_in(snapshot, items)
        });
        self.accepted_changed |=
            self.accepted().count() != accepted || self.unconfirmed.len() != unconfirmed;
        settled.changed = self.settling.len() != before || self.unconfirmed.len() != unconfirmed;
        // One put off is looked for once its chat is back: until then its row
        // stays, and another connection can number the messages anew.
        if let Some(outgoing) = self
            .in_flight
            .as_mut()
            .filter(|pending| !pending.is_put_off())
            .and_then(|pending| pending.outgoing.as_mut())
            && !outgoing.arrived
            && outgoing.shown_in(snapshot, items)
        {
            outgoing.arrived = true;
            settled.changed = true;
        }
        settled
    }

    /// Keeps the messages the provider took that the conversation has yet to
    /// show, where the provider could not have outlived the change to
    /// `current`: any provider after a computer restart, or a non-retained
    /// provider after a same-boot daemon restart.
    pub(super) fn keep_accepted_before_restart(
        &mut self,
        current: Option<&DaemonRun>,
        retains_provider: bool,
    ) {
        for settling in std::mem::take(&mut self.settling) {
            match settling.effect {
                Effect::Outgoing(outgoing)
                    if outgoing.provider_lost_in(current, retains_provider) =>
                {
                    self.keep_lost(outgoing);
                }
                _ => self.settling.push(settling),
            }
        }
    }

    /// Marks unconfirmed messages whose provider could not have outlived the
    /// change to `current` as lost so a later `Became::Taken` on a successor
    /// (such as a replacement retained actor after its helper died, or a
    /// non-retained chat after a same-boot daemon restart) cannot silently
    /// discard them.
    pub(super) fn mark_unconfirmed_lost_before_restart(
        &mut self,
        current: Option<&DaemonRun>,
        retains_provider: bool,
    ) {
        for unconfirmed in &mut self.unconfirmed {
            if !unconfirmed.outgoing.lost
                && unconfirmed
                    .outgoing
                    .provider_lost_in(current, retains_provider)
            {
                unconfirmed.outgoing.lost = true;
                unconfirmed.doubt = Doubt::Unknown;
                self.accepted_changed = true;
            }
        }
    }

    /// Keeps `outgoing`, whose provider took it and went down before the
    /// conversation showed it, as not confirmed. The daemon isn't asked: it
    /// only knows that it was taken.
    fn keep_lost(&mut self, mut outgoing: Outgoing) {
        outgoing.lost = true;
        let command = outgoing.command();
        self.accepted_changed = true;
        self.keep_unconfirmed(outgoing, command, Doubt::Unknown);
    }

    /// Whether the messages the provider took, which are saved until the
    /// conversation shows them, changed since this was last asked.
    pub(super) fn take_accepted_changed(&mut self) -> bool {
        std::mem::take(&mut self.accepted_changed)
    }

    /// Keeps `outgoing`, sent by `command`, shown as not confirmed until the
    /// conversation shows it, as [`Self::unconfirmed`] says, or the daemon
    /// says what became of it.
    pub(super) fn hold_unconfirmed(&mut self, outgoing: Outgoing, command: Command) {
        self.keep_unconfirmed(outgoing, command, Doubt::ToAsk);
    }

    /// The questions to ask the daemon about the messages not confirmed that
    /// it has yet to be asked about, now taken as asked.
    pub(super) fn ask_unconfirmed(&mut self) -> Vec<chat::sent::Question> {
        self.unconfirmed
            .iter_mut()
            .filter(|unconfirmed| unconfirmed.doubt == Doubt::ToAsk)
            .filter_map(|unconfirmed| {
                let outgoing = &unconfirmed.outgoing;
                let Some(service) = outgoing.service.clone() else {
                    unconfirmed.doubt = Doubt::Unknown;
                    return None;
                };
                unconfirmed.doubt = Doubt::Asked;
                Some(chat::sent::Question {
                    key: outgoing.delivery,
                    service,
                })
            })
            .collect()
    }

    /// Has the daemon asked anew about every message not confirmed, as when
    /// this window reaches it again. Only it can say now: see [`SentFrom`].
    pub(super) fn ask_all_unconfirmed_again(&mut self) {
        for unconfirmed in &mut self.unconfirmed {
            if !unconfirmed.outgoing.lost {
                unconfirmed.doubt = Doubt::ToAsk;
            }
            if unconfirmed.outgoing.sent == SentFrom::ThisConnection {
                unconfirmed.outgoing.sent = SentFrom::EarlierConnection;
            }
        }
    }

    /// Has the questions still out asked again: what answers them no longer
    /// reaches this chat, which goes by another target.
    pub(super) fn retarget(&mut self) {
        self.asks_delivering = false;
        for unconfirmed in &mut self.unconfirmed {
            if matches!(unconfirmed.doubt, Doubt::Asked | Doubt::Delivering) {
                unconfirmed.doubt = Doubt::ToAsk;
            }
        }
    }

    /// Whether to schedule [`Self::ask_delivering_again`]: a message is still
    /// being delivered, and nothing is to ask about it yet.
    pub(super) fn schedule_delivering(&mut self) -> bool {
        self.unconfirmed
            .iter()
            .any(|unconfirmed| unconfirmed.doubt == Doubt::Delivering)
            && !std::mem::replace(&mut self.asks_delivering, true)
    }

    /// Has the daemon asked again about the messages still being delivered.
    pub(super) fn ask_delivering_again(&mut self) {
        self.asks_delivering = false;
        for unconfirmed in &mut self.unconfirmed {
            if unconfirmed.doubt == Doubt::Delivering {
                unconfirmed.doubt = Doubt::ToAsk;
            }
        }
    }

    /// Takes the daemon's answer about the message sent under `key`. Returns
    /// it where it never arrived, and never can: it is the reader's again.
    /// A copy of one that may have arrived gives way to that one instead.
    /// One sent to a provider that could not have outlived `current` went
    /// down with what took it, unless the conversation shows it: the daemon
    /// knows no more, even where its own record says it was taken.
    pub(super) fn became(
        &mut self,
        key: chat::DeliveryKey,
        became: chat::sent::Became,
        current: Option<&DaemonRun>,
        retains_provider: bool,
    ) -> Option<Outgoing> {
        use chat::sent::Became;
        let index = self
            .unconfirmed
            .iter()
            .position(|unconfirmed| unconfirmed.outgoing.delivery == key)?;
        match became {
            Became::Taken | Became::Unknown | Became::Pending
                if self.unconfirmed[index].outgoing.lost
                    || self.unconfirmed[index]
                        .outgoing
                        .provider_lost_in(current, retains_provider) =>
            {
                self.unconfirmed[index].doubt = Doubt::Unknown;
                self.unconfirmed[index].outgoing.lost = true;
            }
            Became::Pending => self.unconfirmed[index].doubt = Doubt::Delivering,
            // An earlier question can fail after a later one was answered.
            Became::Unknown if self.unconfirmed[index].doubt == Doubt::Delivering => {}
            Became::Unknown => self.unconfirmed[index].doubt = Doubt::Unknown,
            Became::Taken => {
                self.unconfirmed.remove(index);
            }
            Became::NotSent => {
                let Unconfirmed {
                    outgoing, command, ..
                } = self.unconfirmed.remove(index);
                if outgoing.again.is_empty() {
                    return Some(outgoing);
                }
                self.return_unconfirmed(outgoing, command);
            }
        }
        None
    }

    /// Handles a delivery-check answer that arrived while no live connection
    /// is attached: `Became::NotSent` can only come from the original daemon
    /// run and is safe to apply immediately, while other answers stay
    /// `Doubt::ToAsk` until the chat reconnects with its new daemon run.
    pub(super) fn defer_unconfirmed(
        &mut self,
        key: chat::DeliveryKey,
        became: chat::sent::Became,
    ) -> Option<Outgoing> {
        if became == chat::sent::Became::NotSent {
            return self.became(key, became, None, false);
        }
        if let Some(unconfirmed) = self
            .unconfirmed
            .iter_mut()
            .find(|unconfirmed| unconfirmed.outgoing.delivery == key)
            && !unconfirmed.outgoing.lost
        {
            unconfirmed.doubt = Doubt::ToAsk;
        }
        None
    }

    /// Forgets the messages never confirmed, as when the conversation they
    /// were sent to is gone.
    pub(super) fn forget_unconfirmed(&mut self) {
        self.unconfirmed.clear();
    }

    /// Forgets the messages never confirmed that were sent to a conversation
    /// that never came to be. Those carried here from another may still have
    /// arrived there.
    pub(super) fn forget_unconfirmed_of_failed_start(&mut self) {
        self.unconfirmed.retain(|unconfirmed| {
            unconfirmed.outgoing.sent == SentFrom::EarlierRuntime
                || !unconfirmed.outgoing.again.is_empty()
        });
    }

    /// The messages whose outcome the provider never confirmed, in the
    /// order they were sent.
    pub(super) fn unconfirmed(&self) -> &[Unconfirmed] {
        &self.unconfirmed
    }

    pub(super) fn unconfirmed_mut(&mut self) -> &mut [Unconfirmed] {
        &mut self.unconfirmed
    }

    /// The messages the conversation may already have, to save as `leaving`
    /// lets go of them: those not confirmed, those on their way that
    /// [`Outgoing::leaves_unconfirmed`] says, and, as the window goes, those
    /// the provider took that the conversation has yet to show. Held
    /// follow-ups on their way are saved here as the one message they make,
    /// and not where they wait, as [`Self::followup_left_unconfirmed`] says.
    pub(super) fn unconfirmed_to_save(&self, leaving: Leaving) -> Vec<UnconfirmedMessage> {
        let mut messages: Vec<_> = self
            .unconfirmed
            .iter()
            .map(|unconfirmed| &unconfirmed.outgoing)
            .chain(
                self.iter()
                    .filter_map(|pending| pending.left_unconfirmed(leaving)),
            )
            .chain(
                self.accepted()
                    .filter(|outgoing| leaving == Leaving::Window && outgoing.service.is_some()),
            )
            .collect();
        messages.sort_by_key(|outgoing| outgoing.written);
        messages.into_iter().map(Outgoing::to_save).collect()
    }

    /// Whether [`Self::unconfirmed_to_save`] saves the held follow-up `id`, in
    /// the message it went as.
    pub(super) fn followup_left_unconfirmed(&self, id: u64, leaving: Leaving) -> bool {
        self.iter().any(|pending| {
            pending.followups.contains(&id) && pending.left_unconfirmed(leaving).is_some()
        })
    }

    /// Takes messages an earlier window or runtime saved with
    /// [`Self::unconfirmed_to_save`], which the daemon is to be asked about.
    pub(super) fn restore_unconfirmed(&mut self, messages: Vec<UnconfirmedMessage>) {
        for message in messages {
            let outgoing = Outgoing::saved(message);
            let command = outgoing.command();
            if outgoing.lost {
                self.keep_unconfirmed(outgoing, command, Doubt::Unknown);
            } else {
                self.hold_unconfirmed(outgoing, command);
            }
        }
    }

    /// The unconfirmed message sent under `key`.
    pub(super) fn find_unconfirmed(&self, key: chat::DeliveryKey) -> Option<&Unconfirmed> {
        self.unconfirmed
            .iter()
            .find(|unconfirmed| unconfirmed.outgoing.delivery == key)
    }

    /// Takes the unconfirmed message sent under `key`, with its command, as
    /// a copy to send under a key of its own. It remembers what it is a copy
    /// of, as [`Outgoing::again`] says.
    pub(super) fn take_unconfirmed(
        &mut self,
        key: chat::DeliveryKey,
    ) -> Option<(Outgoing, Command)> {
        let index = self
            .unconfirmed
            .iter()
            .position(|unconfirmed| unconfirmed.outgoing.delivery == key)?;
        let Unconfirmed {
            mut outgoing,
            command,
            ..
        } = self.unconfirmed.remove(index);
        let key = std::mem::replace(&mut outgoing.delivery, chat::DeliveryKey::new_v4());
        let service = outgoing.service.take();
        let lost = std::mem::take(&mut outgoing.lost);
        outgoing.again.push(MessageSending { key, service, lost });
        Some((outgoing, command))
    }

    /// The messages the provider took that the conversation has yet to
    /// show, in the order they were sent.
    pub(super) fn accepted(&self) -> impl Iterator<Item = &Outgoing> {
        self.settling
            .iter()
            .filter_map(|settling| match &settling.effect {
                Effect::Outgoing(outgoing) => Some(outgoing),
                Effect::Choice(_) | Effect::PermissionSettings => None,
            })
    }

    /// The reader's messages this window still shows as on their way, in
    /// the order they were sent.
    pub(super) fn outgoing(&self) -> impl Iterator<Item = &Outgoing> {
        self.accepted().chain(self.unsent())
    }

    pub(super) fn outgoing_mut(&mut self) -> impl Iterator<Item = &mut Outgoing> {
        self.settling
            .iter_mut()
            .filter_map(|settling| match &mut settling.effect {
                Effect::Outgoing(outgoing) => Some(outgoing),
                Effect::Choice(_) | Effect::PermissionSettings => None,
            })
            .chain(
                self.in_flight
                    .iter_mut()
                    .chain(self.waiting.iter_mut().map(|(pending, _)| pending))
                    .filter_map(|pending| pending.outgoing.as_mut())
                    .filter(|outgoing| !outgoing.arrived && !outgoing.echoed),
            )
    }

    /// The messages to put back in the composer where nobody can wait for
    /// them any longer: [`Self::unsent`] without those
    /// [`Self::unconfirmed_to_save`] saves.
    pub(super) fn unsent_to_save(&self, leaving: Leaving) -> impl Iterator<Item = &Outgoing> {
        self.unsent()
            .filter(move |outgoing| !outgoing.leaves_unconfirmed(leaving))
    }

    /// The messages the provider has not accepted yet, nor the conversation
    /// shown, which closing the chat now would leave unsent.
    pub(super) fn unsent(&self) -> impl Iterator<Item = &Outgoing> {
        self.iter()
            .filter_map(|pending| pending.outgoing.as_ref())
            .filter(|outgoing| !outgoing.arrived && !outgoing.echoed)
    }

    /// The restored draft's leading message whose delivery is uncertain.
    /// Commands still waiting locally cannot have reached the provider.
    pub(super) fn sending_draft(&self, include_first: bool) -> Option<(&str, &SentAfter)> {
        let pending = self.in_flight.as_ref()?;
        if pending
            .outgoing
            .as_ref()
            .is_some_and(|outgoing| !outgoing.arrived)
            || (include_first && pending.queued == Some(QueuedStep::Prompt))
        {
            Some((pending.sent.as_deref()?, &pending.sent_after))
        } else {
            None
        }
    }

    /// Whether a draft's first message is on its way.
    pub(super) fn first_prompt_going(&self) -> bool {
        self.in_flight
            .as_ref()
            .is_some_and(|pending| pending.queued == Some(QueuedStep::Prompt))
    }

    /// Whether a message on its way goes back to the draft as the chat is
    /// left, a draft's first one only to `include_first`. Unlike
    /// [`Self::sending_draft`], it may have no words, or be held follow-ups.
    pub(super) fn draft_may_have_gone(&self, include_first: bool) -> bool {
        (include_first && self.first_prompt_going())
            || self.in_flight.as_ref().is_some_and(|pending| {
                (!pending.followups.is_empty()
                    || pending
                        .outgoing
                        .as_ref()
                        .is_some_and(|outgoing| !outgoing.arrived))
                    && pending.left_unconfirmed(Leaving::Chat).is_none()
            })
    }

    /// The anchor for a send `abandon` puts back in the composer. A retry
    /// instead goes back to the unconfirmed messages.
    pub(super) fn reconnecting_draft_position(&self) -> Option<SentAfter> {
        if self.in_flight.as_ref()?.sent_again() {
            return None;
        }
        self.sending_draft(false).map(|(_, after)| after.clone())
    }

    /// The choice of a model, or else of a permission mode, given last,
    /// accepted or not.
    fn chosen(&self, model: bool) -> Option<&Choice> {
        self.waiting
            .iter()
            .rev()
            .map(|(pending, _)| pending)
            .chain(self.in_flight.iter())
            .filter_map(|pending| pending.choice.as_ref())
            .chain(
                self.settling
                    .iter()
                    .rev()
                    .filter_map(|settling| match &settling.effect {
                        Effect::Choice(choice) => Some(choice),
                        Effect::Outgoing(_) | Effect::PermissionSettings => None,
                    }),
            )
            .find(|choice| matches!(choice, Choice::Model { .. }) == model)
    }

    pub(super) fn chosen_model(&self) -> Option<(&str, Option<&str>)> {
        match self.chosen(true)? {
            Choice::Model { model, reasoning } => Some((model.as_str(), reasoning.as_deref())),
            Choice::PermissionMode(_) => None,
        }
    }

    pub(super) fn chosen_permission_mode(&self) -> Option<&str> {
        match self.chosen(false)? {
            Choice::PermissionMode(mode) => Some(mode.as_str()),
            Choice::Model { .. } => None,
        }
    }
}

impl Runtime {
    /// Which run of the daemon this chat is connected to, or its saved proof
    /// when no live handle is attached.
    pub(super) fn current_daemon_run(&self) -> Option<DaemonRun> {
        self.handle()
            .map(|handle| handle.run())
            .or_else(|| self.session.proof.clone().map(DaemonRun::from))
    }

    /// Releases runtime state held by a failed or abandoned command (stop
    /// flags, permission-mode choice, page/seek scroll guards, and any unsent
    /// prompt or plan-change draft).
    ///
    /// When `collect_unsent` is `Some`, fresh unsent prompts are appended there
    /// so the caller can return a batch to the composer in order; otherwise the
    /// prompt and any messages lined up behind it return to the composer
    /// immediately. Returns whether any draft or unconfirmed state changed.
    pub(super) fn unwind_failed_command(
        &mut self,
        pending: &mut PendingCommand,
        command: Option<Command>,
        collect_unsent: Option<&mut Vec<Outgoing>>,
    ) -> bool {
        // A stop cagents could not carry out leaves what it named scheduled,
        // and Stop offered again.
        if pending.stops_scheduled() {
            self.schedule_stops.clear();
        }
        // A Stop made here that came to nothing says nothing of how the turn
        // ends: someone else may still stop it.
        if pending.stops_turn() {
            self.followups_go = None;
            self.stopped_turn = None;
        }
        if let Some(Choice::PermissionMode(mode)) = &pending.choice
            && self.mode_to_remember.as_ref() == Some(mode)
        {
            self.mode_to_remember = None;
        }
        if pending.page == Some(view::Page::Latest) {
            self.scroll_memory.release(scroll::Edge::Latest);
            self.scroll_memory.cancel_preserve(pending.id);
        }
        if pending.page.is_some() || pending.seeks() {
            self.history_request_failed();
        }
        let Some(outgoing) = pending.take_unsent() else {
            return false;
        };
        if let Some(plan) = &pending.request {
            self.return_plan_changes(plan, outgoing);
            if collect_unsent.is_none() {
                self.prepare_local_prompt();
            }
            return true;
        }
        if !outgoing.again.is_empty()
            && let Some(command) = command
        {
            self.commands.return_unconfirmed(outgoing, command);
            return true;
        }
        if let Some(unsent) = collect_unsent {
            unsent.push(outgoing);
            return false;
        }
        // A message the provider did not take goes back to the composer, and
        // so does any written after it: sent without it, they would arrive out
        // of order. Held follow-ups were written after it too, or are what it
        // carried.
        let mut messages = vec![outgoing];
        messages.extend(self.commands.withdraw_messages());
        self.take_back_lined_up(messages);
        self.prepare_local_prompt();
        true
    }

    /// Drops commands still waiting locally once their connection is given up,
    /// returning unsent messages to the composer or back to unconfirmed
    /// so a settling turn that will never report on the dead connection cannot
    /// block reconnect or automatic reattach.
    ///
    /// Returns whether any draft or unconfirmed state changed.
    pub(super) fn abandon_waiting_commands(&mut self) -> bool {
        let waiting = self.commands.drain_waiting();
        if waiting.is_empty() {
            return false;
        }
        let mut unsent = Vec::new();
        let mut changed = false;
        for (mut pending, command) in waiting {
            if let Some(id) = &pending.recall {
                self.recalling.retain(|recall| &recall.message.id != id);
                self.end_answered_batch();
            }
            if !pending.asked.is_empty() {
                self.answer_failed(&pending.asked, false);
                changed |= std::mem::take(&mut self.draft_echo_settled);
            }
            changed |= self.unwind_failed_command(&mut pending, Some(command), Some(&mut unsent));
        }
        if !unsent.is_empty() {
            self.take_back_lined_up(unsent);
            changed = true;
        }
        self.prepare_local_prompt();
        changed
    }

    /// Whether the conversation is running a turn, or a message on its way
    /// is about to start one. Either way a message written now does not
    /// start a turn of its own: it steers or waits for the next.
    pub(super) fn turn_under_way(&self) -> bool {
        self.snapshot.busy
            || self.commands.outgoing().next().is_some()
            || self.commands.carrying_followups()
    }

    /// What the row of `unconfirmed` says of it.
    pub(super) fn standing(&self, unconfirmed: &Unconfirmed) -> Standing {
        match unconfirmed.doubt {
            // Asked once the conversation is reached, which may take long.
            Doubt::ToAsk if self.disconnected || self.handle().is_none() => {
                Standing::Unknown(false)
            }
            Doubt::ToAsk | Doubt::Asked => Standing::Checking,
            Doubt::Delivering => Standing::Delivering,
            Doubt::Unknown => Standing::Unknown(self.can_retry(unconfirmed)),
        }
    }

    /// Keeps a message that went with `pending`, and is now among those not
    /// confirmed, from being sent by itself: the follow-ups it carried are
    /// in it, and so is a draft's first message. The reader can still recall
    /// it to write again, whatever becomes of it here. Returns whether
    /// follow-ups went.
    pub(super) fn let_go_as_unconfirmed(&mut self, pending: &mut PendingCommand) -> bool {
        let went = self.followups_went(pending);
        let first = match pending.queued {
            Some(QueuedStep::Prompt) => self.queued.take(),
            _ => None,
        };
        if went || first.is_some() {
            let _ = self.present();
        }
        if let Some(first) = first {
            self.remember_with_attachments(
                first.prompt.text().to_owned(),
                first.prompt.attachments,
            );
        }
        if let Some(sent) = pending.sent.take() {
            self.remember_with_attachments(sent, std::mem::take(&mut pending.sent_attachments));
        }
        self.prepare_local_prompt();
        went
    }

    /// Lets go of the held follow-ups `pending` carried, which the provider
    /// took or may have taken. Returns whether there were any.
    pub(super) fn followups_went(&mut self, pending: &PendingCommand) -> bool {
        let (went, left): (Vec<_>, Vec<_>) = std::mem::take(&mut self.followups)
            .into_iter()
            .partition(|followup| pending.followups.contains(&followup.id));
        self.followups = left;
        if went.is_empty() {
            return false;
        }
        self.commands.turn_after = None;
        if went
            .iter()
            .any(|followup| is_command(&followup.text, &self.snapshot))
        {
            self.commands.expect_turn(pending);
        }
        // The update stopped the turn before these. One stopped from here on
        // is stopped by someone.
        let mut held_for_update = false;
        for followup in &mut self.followups {
            held_for_update |= std::mem::take(&mut followup.held_for_update);
        }
        if held_for_update {
            self.followups_go = Some(pending.turns);
        }
        true
    }
    /// Whether `unconfirmed` can be sent again now: nobody can say what
    /// became of it, and the conversation takes messages.
    pub(super) fn can_retry(&self, unconfirmed: &Unconfirmed) -> bool {
        unconfirmed.doubt == Doubt::Unknown
            && !self.disconnected
            && self.queued.is_none()
            && !self.provider_stopped()
            && self.snapshot.read_only_reason.is_none()
            && self.handle().is_some()
    }

    /// Whether the conversation runs a turn that a message could steer or
    /// Stop could end: working, and not only waiting for the turn a message
    /// on its way is to start, as a conversation reads once it takes one.
    pub(super) fn turn_running(&self) -> bool {
        self.snapshot.busy && !self.commands.turn_coming(&self.snapshot)
    }

    /// The publication on screen, where a Stop given now is for nothing but
    /// the turn it shows: should that turn be over by the time the daemon has
    /// the Stop, the agent's next one runs on. `None` once the reader has
    /// anything of their own lined up, such as a message sent now, whose turn
    /// they want stopped as well.
    pub(super) fn stops_only_seen(&self) -> Option<u64> {
        let snapshot = &self.snapshot;
        (snapshot.busy
            && snapshot.finished_at.is_none()
            && snapshot.queued_messages.is_empty()
            && snapshot.send_now.is_none()
            && self.queued.is_none()
            && self.followups.is_empty()
            && self.commands.all_shown())
        .then_some(snapshot.generation)
    }

    /// What a Stop given now says was on screen, as [`Self::stops_only_seen`]
    /// has it. Once one came late for a turn, another given while that turn
    /// is still shown is for whatever runs, however far behind the screen has
    /// fallen.
    pub(super) fn name_seen_turn(&mut self) -> Option<u64> {
        let turn = self.snapshot.turn_generation;
        let seen = self
            .stops_only_seen()
            .filter(|_| self.stop_named != Some((turn, true)))?;
        self.stop_named = Some((turn, false));
        Some(seen)
    }

    /// Takes back into the composer what was lined up behind a turn the
    /// provider has yet to begin, as Stop does while the conversation waits
    /// for it: the messages not yet sent, and the held follow-ups, in the
    /// order written. A message the provider has, or is being given, stays:
    /// the turn it begins shows it, stopped. Whether Stop came before the
    /// turn.
    pub(super) fn withdraw_before_turn(&mut self) -> bool {
        if !self.snapshot.busy || !self.commands.turn_coming(&self.snapshot) {
            return false;
        }
        let snapshot = self.snapshot.clone();
        self.commands.stop_before_turn(&snapshot);
        let messages = self.commands.withdraw_messages();
        self.take_back_lined_up(messages);
        self.prepare_local_prompt();
        true
    }

    /// Lets go of what `snapshot` shows of this chat's commands, as
    /// [`Commands::settle`] does. A message whose turn failed before it began
    /// comes back to the composer, with the reason the conversation gives
    /// and everything written after it, which cannot be sent ahead of it.
    /// Whether anything shown changed.
    pub(super) fn settle_commands(&mut self, snapshot: &Snapshot, items: bool) -> bool {
        // A saved conversation can't say what became of a message the lost
        // connection carried. The chat itself does once it is back.
        if self.reads_saved_view() {
            return false;
        }
        let settled = self.commands.settle(snapshot, items);
        if settled.failed.is_empty() {
            return settled.changed;
        }
        let mut messages = settled.failed;
        messages.extend(self.commands.withdraw_messages());
        self.take_back_lined_up(messages);
        true
    }

    /// Returns every message still in line to the composer, to go when the
    /// reader sends it. One that may have arrived before stays where it was
    /// going, as not confirmed. Whether there was any.
    pub(super) fn take_back_waiting(&mut self) -> bool {
        let doubted = self.commands.withdraw_doubted();
        let mut any = !doubted.is_empty();
        for (mut pending, command) in doubted {
            pending.went = Some(command);
            if let Some((outgoing, command)) = pending.take_message() {
                self.commands.hold_unconfirmed(outgoing, command);
            }
            self.let_go_as_unconfirmed(&mut pending);
        }
        let withdrawn = self.commands.withdraw_blocked_prompts();
        any |= withdrawn.unconfirmed || !withdrawn.outgoing.is_empty();
        if !withdrawn.outgoing.is_empty() {
            self.take_back_lined_up(withdrawn.outgoing);
        }
        if any {
            self.prepare_local_prompt();
        }
        any
    }

    /// Returns `messages` the provider did not take to the composer with the
    /// held follow-ups, all in the order they were written, ahead of
    /// whatever has been written since. Neither goes on without the other:
    /// sent apart, they would arrive out of order. Follow-ups on their way
    /// to the provider stay held until it answers for them.
    pub(super) fn take_back_lined_up(&mut self, messages: Vec<Outgoing>) {
        let (sending, followups): (Vec<_>, Vec<_>) = std::mem::take(&mut self.followups)
            .into_iter()
            .partition(|followup| self.commands.sending_followup(followup.id));
        self.followups = sending;
        let returned = !followups.is_empty();
        let mut parts: Vec<_> = followups
            .into_iter()
            .map(|followup| (followup.id, followup.text, followup.attachments))
            .chain(messages.into_iter().map(|outgoing| {
                let text = outgoing.prompt.text().to_owned();
                (outgoing.written, text, outgoing.prompt.attachments)
            }))
            .collect();
        parts.sort_by_key(|(written, ..)| *written);
        self.prepend_parts(
            parts
                .into_iter()
                .map(|(_, text, attachments)| (text, attachments)),
        );
        if returned {
            let _ = self.present();
        }
    }

    /// Returns messages the provider did not take to the composer, in the
    /// order they were written, ahead of whatever has been written since.
    pub(super) fn restore_outgoing(&mut self, messages: Vec<Outgoing>) {
        self.prepend_parts(messages.into_iter().map(|outgoing| {
            let text = outgoing.prompt.text().to_owned();
            (text, outgoing.prompt.attachments)
        }));
    }

    /// Puts `parts`, each a message's text and files, in the composer in
    /// order, ahead of whatever is written there, each file once.
    fn prepend_parts(&mut self, parts: impl IntoIterator<Item = (String, Vec<Attachment>)>) {
        let mut text = String::new();
        let mut attachments: Vec<Attachment> = Vec::new();
        let mut any = false;
        for (part, files) in parts {
            any = true;
            let part = part.trim_end();
            if !part.is_empty() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(part);
            }
            for attachment in files {
                if !attachments.contains(&attachment) {
                    attachments.push(attachment);
                }
            }
        }
        if any {
            self.prepend_to_draft(&text, attachments);
        }
    }

    /// The model and effort the reader last chose for this conversation,
    /// whether or not the provider has confirmed them yet.
    pub(super) fn chosen_model(&self) -> ChosenModel<'_> {
        match self.held_model().or_else(|| self.commands.chosen_model()) {
            Some((id, reasoning)) => ChosenModel {
                id: Some(id),
                reasoning,
            },
            None => ChosenModel::reported(&self.snapshot),
        }
    }

    /// [`Self::chosen_model`], or for a draft nobody chose one for, the
    /// model its provider's settings start it on: what the composer shows.
    /// What is sent still names only a choice.
    pub(super) fn shown_model(&self) -> ChosenModel<'_> {
        let chosen = self.chosen_model();
        if chosen.id.is_some() || !self.is_draft() {
            return chosen;
        }
        let configured = self.configured_model.of(self.session.launch.provider);
        ChosenModel {
            id: configured.map(|configured| {
                chat::draft_model::listed(&self.snapshot.models, configured)
                    .map_or(configured, |model| model.id.as_str())
            }),
            ..chosen
        }
    }

    /// The model whose efforts the effort control offers: the one shown, or
    /// where a draft's settings name one the list lacks, such as `opusplan`,
    /// the default. There is none while nothing tells which model the chat has,
    /// since an effort is set along with its model.
    pub(super) fn effort_model(&self) -> Option<&chat::Model> {
        if self.model_unheard() {
            return None;
        }
        self.shown_model()
            .model(&self.snapshot)
            .or_else(|| self.chosen_model().model(&self.snapshot))
    }

    /// Whether a draft's model is left to its provider's settings, which
    /// spell it their way: `opus[1m]` is listed as `opus`, which would lose
    /// its context size if chosen in its place. So is one whose settings are
    /// still being read, or couldn't be.
    pub(super) fn keeps_configured_model(&self) -> bool {
        let provider = self.session.launch.provider;
        self.is_draft()
            && self.chosen_model().id.is_none()
            && (self.configured_model.of(provider).is_some()
                || self.configured_model.awaited(provider))
    }

    /// The permission mode the reader last chose, as [`Self::chosen_model`].
    pub(super) fn chosen_permission_mode(&self) -> Option<&str> {
        self.held_permission_mode()
            .or_else(|| self.commands.chosen_permission_mode())
            .or(self.snapshot.permission_mode_ahead())
    }

    /// [`Self::chosen_permission_mode`] where the turn that runs keeps another,
    /// so that it counts only from the next. The conversation says so once it
    /// has the choice.
    pub(super) fn permission_mode_from_next_turn(&self) -> Option<&str> {
        let next = self.chosen_permission_mode()?;
        let snapshot = &self.snapshot;
        if snapshot.permission_mode.as_deref() == Some(next) {
            return None;
        }
        // A new local choice or outgoing message doesn't revoke the
        // existing grant, even while the provider is taking that choice.
        if snapshot.granted_access.is_some()
            && (snapshot.busy || snapshot.waiting_on_subagent_access())
        {
            return Some(next);
        }
        if !snapshot.busy {
            // With an older host, wait for the reported choice and child.
            return (snapshot.next_permission_mode.as_deref() == Some(next)
                && snapshot.work_keeps_earlier_mode(self.session.launch.provider))
            .then_some(next);
        }
        // A turn that a message sent after the choice begins has it already.
        let chosen_in_turn = || {
            chat::permission_mode::changes_between_turns(self.session.launch.provider)
                && self.commands.chosen_permission_mode().is_some()
                && self.commands.outgoing().next().is_none()
        };
        (snapshot.next_permission_mode.as_deref() == Some(next) || chosen_in_turn()).then_some(next)
    }

    /// What still differs until the turn under way ends, where a mode was
    /// chosen during it; see [`chat::permission_mode::turn_keeps`].
    pub(super) fn turn_keeps_mode(&self) -> Option<String> {
        chat::permission_mode::turn_keeps(
            self.session.launch.provider,
            self.snapshot.permission_mode.as_deref(),
            self.permission_mode_from_next_turn()?,
            self.snapshot.granted_access.as_ref(),
        )
    }

    /// Whether the turn under way can be stopped to have the mode chosen at once.
    pub(super) fn stop_brings_mode(&self) -> bool {
        let snapshot = &self.snapshot;
        let next_skips = snapshot
            .next_permission_mode
            .as_deref()
            .is_some_and(chat::permission_mode::skips_approvals);
        // A busy turn can be newer than a subagent's grant. An older host
        // cannot tell us whose grant it is, so don't promise to end it.
        snapshot.busy
            && snapshot.granted_access.as_ref().map_or_else(
                || snapshot.permission_mode.is_some(),
                |access| {
                    access.holder == chat::permission_mode::GrantHolder::Turn
                        || (next_skips
                            && access.turn_mode.as_deref().is_some_and(|mode| {
                                chat::permission_mode::never_asks(
                                    self.session.launch.provider,
                                    mode,
                                )
                            }))
                },
            )
            && self.turn_keeps_mode().is_some()
    }

    /// The reader's own message this window draws in the transcript ahead of
    /// the conversation: a first message while its conversation starts, or
    /// one sent and not yet shown. Only one is prepared at a time.
    pub(super) fn local_prompt(&self) -> Option<&prompt::LocalPrompt> {
        self.queued
            .as_ref()
            .map(|queued| &queued.prompt)
            .or_else(|| {
                self.commands
                    .outgoing()
                    .find(|outgoing| outgoing.in_transcript())
                    .map(|outgoing| &outgoing.prompt)
            })
            .or_else(|| self.sent_ahead().next().map(|(_, prompt)| prompt))
    }

    pub(super) fn local_prompt_mut(&mut self) -> Option<&mut prompt::LocalPrompt> {
        let ahead = self.sent_ahead().next().map(|(id, _)| id);
        if let Some(queued) = &mut self.queued {
            return Some(&mut queued.prompt);
        }
        self.commands
            .outgoing_mut()
            .find(|outgoing| outgoing.in_transcript())
            .map(|outgoing| &mut outgoing.prompt)
            .or_else(|| {
                self.followups
                    .iter_mut()
                    .find(|followup| Some(followup.id) == ahead)?
                    .sent
                    .as_mut()
            })
    }

    /// Lets go of how the reader's local messages are drawn, which a hidden
    /// chat does not need.
    pub(super) fn forget_local_presentations(&mut self) {
        if let Some(queued) = &mut self.queued {
            queued.prompt.presentation = prompt::LocalPresentation::default();
        }
        for outgoing in self.commands.outgoing_mut() {
            outgoing.prompt.presentation = prompt::LocalPresentation::default();
        }
        for unconfirmed in &mut self.commands.unconfirmed {
            unconfirmed.outgoing.prompt.presentation = prompt::LocalPresentation::default();
        }
        for sent in self
            .followups
            .iter_mut()
            .filter_map(|held| held.sent.as_mut())
        {
            sent.presentation = prompt::LocalPresentation::default();
        }
    }

    /// The message of the reader's on its way whose text is `source`, for
    /// copying it.
    pub(super) fn local_prompt_by_source(
        &self,
        source: &std::sync::Weak<prompt::LocalSource>,
    ) -> Option<&prompt::LocalPrompt> {
        self.queued
            .as_ref()
            .map(|queued| &queued.prompt)
            .into_iter()
            .chain(self.commands.outgoing().map(|outgoing| &outgoing.prompt))
            .chain(
                self.commands
                    .unconfirmed()
                    .iter()
                    .map(|unconfirmed| &unconfirmed.outgoing.prompt),
            )
            .chain(self.followups.iter().filter_map(|held| held.sent.as_ref()))
            .find(|prompt| source.as_ptr() == Arc::as_ptr(&prompt.source))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        KNOWN_THREAD, answer_start, chat_runtime, chat_runtime_mut, composer_key_messages,
        history_app_for, live_app_for, live_chat, live_chat_for_provider, permission_key, settle,
        subagent, texts, visible_text,
    };
    use super::*;

    /// A shown conversation, given room to lay out, sending `text`.
    fn sending(app: &mut Cagents, card: CardId, text: &str) -> Target {
        let _ = app.workspace.resize_viewport(1200.0);
        let target = chat_runtime(app, card).target;
        app.chat_runtime_mut(target).unwrap().show(true);
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text(text));
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
        target
    }

    fn user_text(id: &str, text: &str) -> Arc<chat::Item> {
        Arc::new(chat::Item {
            id: id.into(),
            role: chat::Role::User,
            content: ItemContent::Text {
                text: text.into(),
                thinking: false,
                phase: Default::default(),
            },
            started_at: None,
            at: None,
        })
    }

    mod history_ack {
        use super::*;

        #[test]
        fn a_confirmed_omp_refusal_keeps_its_attachments_and_the_newer_draft() {
            chat::attachment_assets::with_test_image(|image| {
                for has_newer_draft in [false, true] {
                    let mut app = crate::app::tests::context_inspector_test_app(false);
                    let card = live_chat_for_provider(
                        &mut app,
                        crate::agent::Provider::Omp,
                        Some(KNOWN_THREAD),
                    );
                    let target = chat_runtime(&app, card).target;
                    app.chat_runtime_mut(target)
                        .unwrap()
                        .replace_attachments(vec![image.clone()]);
                    sending(&mut app, card, "keep this refused message");
                    let id = chat_runtime(&app, card).commands.in_flight().unwrap().id;
                    let runtime = app.chat_runtime_mut(target).unwrap();
                    let newer_attachment = Attachment::file("/fixture/newer.txt");
                    if has_newer_draft {
                        runtime.replace_draft(text_editor::Content::with_text("newer draft"));
                        runtime.replace_attachments(vec![newer_attachment.clone()]);
                    }
                    let mut snapshot = (*runtime.snapshot).clone();
                    snapshot.generation += 1;
                    snapshot.busy = true;
                    snapshot
                        .items
                        .push(user_text("extension", "Run the extension's check."));
                    show_chat_snapshot_for_test(&mut app, card, snapshot);
                    let error = format!(
                        "{} Another turn is running.",
                        chat::failure::OMP_PROMPT_REFUSED
                    );
                    settle(&mut app, card, Err(error.clone()));
                    drop(app.update(Message::ChatUi(Action::CommandFinished(
                        target,
                        id,
                        Err(error.into()),
                    ))));

                    if has_newer_draft {
                        let runtime = app.chat_runtime_mut(target).unwrap();
                        assert_eq!(runtime.unsent_text(), "newer draft");
                        runtime.history.release_if_idle();
                        drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
                    }
                    let runtime = chat_runtime(&app, card);
                    assert!(runtime.snapshot.busy, "the extension turn remains active");
                    assert_eq!(runtime.composer.text(), "keep this refused message");
                    assert_eq!(runtime.attachments, [image.clone()]);
                    if has_newer_draft {
                        let runtime = app.chat_runtime_mut(target).unwrap();
                        runtime.composer_action(text_editor::Action::Move(
                            text_editor::Motion::DocumentEnd,
                        ));
                        runtime.composer_action(text_editor::Action::Edit(
                            text_editor::Edit::Insert('!'),
                        ));
                        assert_eq!(runtime.unsent_text(), "newer draft");
                        drop(app.update(Message::ChatUi(Action::HistoryNewer(target))));
                        let runtime = chat_runtime(&app, card);
                        assert_eq!(runtime.composer.text(), "newer draft");
                        assert_eq!(runtime.attachments, [newer_attachment.clone()]);
                        drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
                        assert_eq!(
                            chat_runtime(&app, card).composer.text(),
                            "keep this refused message!"
                        );

                        let runtime = app.chat_runtime_mut(target).unwrap();
                        let sent = runtime.take_attachments();
                        runtime.finish_history_walk_after_send(&sent);
                        assert_eq!(sent, [image.clone()]);
                        assert_eq!(runtime.composer.text(), "newer draft");
                        assert_eq!(runtime.attachments, [newer_attachment]);
                    }
                    assert!(chat_runtime(&app, card).commands.in_flight().is_none());
                }
            });
        }

        #[test]
        fn a_message_a_stop_kept_from_oh_my_pi_returns_without_a_chat_error() {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card =
                live_chat_for_provider(&mut app, crate::agent::Provider::Omp, Some(KNOWN_THREAD));
            sending(&mut app, card, "Check the docs");
            let stopped = chat::failure::OMP_PROMPT_STOPPED;
            settle(&mut app, card, Err(stopped.into()));
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.composer.text(), "Check the docs");
            assert!(runtime.commands.in_flight().is_none());
            assert_eq!(runtime.composer_note(), Some(stopped));
            assert_eq!(runtime.error, None);
            assert!(runtime.failures.is_empty());
        }

        #[test]
        fn returning_the_provider_queue_keeps_edits_to_the_refused_prompt() {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card =
                live_chat_for_provider(&mut app, crate::agent::Provider::Omp, Some(KNOWN_THREAD));
            let target = sending(&mut app, card, "Refused prompt");
            settle(
                &mut app,
                card,
                Err(format!("{} Busy turn.", chat::failure::OMP_PROMPT_REFUSED)),
            );
            let runtime = app.chat_runtime_mut(target).unwrap();
            assert!(runtime.history.recalling_recoverable());

            for (id, file, expected) in [
                ("First", "/fixture/first.txt", "First"),
                ("Second", "/fixture/second.txt", "First\nSecond"),
            ] {
                let amended = format!("Amended refusal after {id}");
                let added = Attachment::file(file);
                runtime.replace_edited_draft(text_editor::Content::with_text(&amended));
                runtime.replace_attachments(vec![added.clone()]);
                let queue = [chat::QueuedMessage {
                    id: id.into(),
                    text: id.into(),
                    editable: true,
                    delivery: Default::default(),
                    attachments: Vec::new(),
                }];
                assert!(runtime.restore_confirmed_queue(
                    &Snapshot::default(),
                    &[QueueForDraft::unnamed(&queue)],
                    RecoveredDelivery::for_provider_exit(crate::agent::Provider::Omp),
                    &mut Default::default(),
                ));
                assert_eq!(runtime.composer.text(), expected);
                assert!(runtime.attachments.is_empty());

                runtime.history.release_if_idle();
                runtime.recall(true);
                assert_eq!(runtime.composer.text(), amended);
                assert_eq!(runtime.attachments, [added]);
                assert_eq!(runtime.unsent_text(), expected);
            }
        }

        #[test]
        fn a_late_omp_refusal_stays_with_the_conversation_that_sent_it() {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card =
                live_chat_for_provider(&mut app, crate::agent::Provider::Omp, Some(KNOWN_THREAD));
            let target = sending(&mut app, card, "the previous conversation's prompt");
            let handle = chat_runtime(&app, card).handle().unwrap().clone();
            let mut snapshot = (*handle.snapshot()).clone();
            snapshot.generation += 1;
            snapshot.session_id = Some("newer-omp-thread".into());
            handle.replace_snapshot_for_test(snapshot.clone());
            app.chat_runtime_mut(target)
                .unwrap()
                .replace_draft(text_editor::Content::with_text("new conversation draft"));

            settle(
                &mut app,
                card,
                Err(format!(
                    "{} Earlier prompt was refused.",
                    chat::failure::OMP_PROMPT_REFUSED,
                )),
            );
            drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
            assert_ne!(
                chat_runtime(&app, card).composer.text(),
                "the previous conversation's prompt",
            );
            drop(app.update(Message::ChatUi(Action::HistoryNewer(target))));
            assert_eq!(
                chat_runtime(&app, card).composer.text(),
                "new conversation draft"
            );

            snapshot.generation += 1;
            snapshot.session_id = Some(KNOWN_THREAD.into());
            show_chat_snapshot_for_test(&mut app, card, snapshot);
            drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
            let runtime = chat_runtime(&app, card);
            assert_eq!(
                runtime.composer.text(),
                "the previous conversation's prompt"
            );
            assert_eq!(runtime.unsent_text(), "new conversation draft");
        }

        #[test]
        fn an_omp_refusal_already_in_the_composer_cannot_send_after_a_thread_change() {
            chat::attachment_assets::with_test_image(|image| {
                for wake_first in [false, true] {
                    let mut app = crate::app::tests::context_inspector_test_app(false);
                    let card = live_chat_for_provider(
                        &mut app,
                        crate::agent::Provider::Omp,
                        Some(KNOWN_THREAD),
                    );
                    let target = chat_runtime(&app, card).target;
                    app.chat_runtime_mut(target)
                        .unwrap()
                        .replace_attachments(vec![image.clone()]);
                    sending(&mut app, card, "Keep this with the original thread.");
                    settle(
                        &mut app,
                        card,
                        Err(format!(
                            "{} An extension is running.",
                            chat::failure::OMP_PROMPT_REFUSED,
                        )),
                    );
                    let runtime = chat_runtime(&app, card);
                    assert_eq!(
                        runtime.composer.text(),
                        "Keep this with the original thread."
                    );
                    assert_eq!(runtime.attachments, [image.clone()]);
                    let handle = runtime.handle().unwrap().clone();
                    let mut snapshot = (*handle.snapshot()).clone();
                    snapshot.generation += 1;
                    snapshot.session_id = Some("new-omp-thread".into());
                    if wake_first {
                        show_chat_snapshot_for_test(&mut app, card, snapshot.clone());
                    } else {
                        handle.replace_snapshot_for_test(snapshot.clone());
                    }

                    drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
                    let runtime = chat_runtime(&app, card);
                    assert!(runtime.commands.in_flight().is_none());
                    assert!(runtime.composer.is_empty());
                    assert!(runtime.attachments.is_empty());

                    snapshot.generation += 1;
                    snapshot.session_id = Some(KNOWN_THREAD.into());
                    show_chat_snapshot_for_test(&mut app, card, snapshot);
                    drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
                    let runtime = chat_runtime(&app, card);
                    assert_eq!(
                        runtime.composer.text(),
                        "Keep this with the original thread."
                    );
                    assert_eq!(runtime.attachments, [image.clone()]);
                }
            });
        }

        #[test]
        fn accepted_prompt_keeps_the_newer_draft_while_browsing_history() {
            for echoed in [false, true] {
                let mut app = crate::app::tests::context_inspector_test_app(false);
                let card = live_chat(&mut app, Some(KNOWN_THREAD));
                let target = sending(&mut app, card, "outgoing message");
                let runtime = app.chat_runtime_mut(target).unwrap();
                runtime.history.seed_texts(&["earlier prompt"]);
                runtime.replace_draft(text_editor::Content::with_text("newer unsent draft"));
                if echoed {
                    let mut snapshot = (*runtime.snapshot).clone();
                    snapshot.generation += 1;
                    snapshot.turn_generation += 1;
                    snapshot.items = vec![
                        user_text("earlier", "earlier prompt"),
                        user_text("outgoing", "outgoing message"),
                    ];
                    show_chat_snapshot_for_test(&mut app, card, snapshot);
                }
                drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
                let recalled = if echoed {
                    "outgoing message"
                } else {
                    "earlier prompt"
                };
                let runtime = chat_runtime(&app, card);
                assert_eq!(runtime.composer.text(), recalled);
                assert_eq!(runtime.unsent_text(), "newer unsent draft");
                assert!(runtime.composer_available(false));
                assert!(runtime.commands.in_flight().is_some());

                settle(&mut app, card, Ok(()));
                let runtime = chat_runtime(&app, card);
                assert_eq!(runtime.unsent_text(), "newer unsent draft");
                assert_eq!(runtime.composer.text(), recalled);
                assert_eq!(
                    app.persistent_workspace().chat_drafts[&card],
                    "newer unsent draft"
                );
                if !echoed {
                    drop(app.update(Message::ChatUi(Action::HistoryNewer(target))));
                    assert_eq!(chat_runtime(&app, card).composer.text(), "outgoing message");
                }
                drop(app.update(Message::ChatUi(Action::HistoryNewer(target))));
                assert_eq!(
                    chat_runtime(&app, card).composer.text(),
                    "newer unsent draft"
                );
            }
        }

        #[test]
        fn duplicate_acceptance_keeps_the_history_draft() {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat(&mut app, Some(KNOWN_THREAD));
            let target = sending(&mut app, card, "earlier prompt");
            let runtime = app.chat_runtime_mut(target).unwrap();
            runtime.history.seed_texts(&["earlier prompt"]);
            runtime.replace_draft(text_editor::Content::with_text("newer unsent draft"));
            drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
            settle(&mut app, card, Ok(()));
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.unsent_text(), "newer unsent draft");
            assert_eq!(runtime.history.texts(), ["earlier prompt"]);
            drop(app.update(Message::ChatUi(Action::HistoryNewer(target))));
            assert_eq!(
                chat_runtime(&app, card).composer.text(),
                "newer unsent draft"
            );
        }

        #[test]
        fn accepted_prompt_and_held_followup_keep_the_stashed_image_draft() {
            chat::attachment_assets::with_test_image(|image| {
                for held in [false, true] {
                    let mut app = crate::app::tests::context_inspector_test_app(false);
                    let card = live_chat(&mut app, Some(KNOWN_THREAD));
                    let target = chat_runtime(&app, card).target;
                    if held {
                        let runtime = app.chat_runtime_mut(target).unwrap();
                        runtime.hold_followup("outgoing message".into());
                        drop(app.dispatch_queued(target));
                        assert!(
                            !chat_runtime(&app, card)
                                .commands
                                .in_flight()
                                .unwrap()
                                .followups
                                .is_empty()
                        );
                    } else {
                        sending(&mut app, card, "outgoing message");
                    }
                    let draft = format!(
                        "newer unsent draft {}",
                        image.reference.as_ref().unwrap().token()
                    );
                    let runtime = app.chat_runtime_mut(target).unwrap();
                    runtime.history.seed_texts(&["earlier prompt"]);
                    runtime.replace_draft(text_editor::Content::with_text(&draft));
                    runtime.replace_attachments(vec![image.clone()]);
                    let cursor = runtime.composer.cursor();
                    drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
                    assert!(chat_runtime(&app, card).attachments.is_empty());
                    assert_eq!(
                        chat_runtime(&app, card).unsent_attachments(),
                        [image.clone()]
                    );

                    settle(&mut app, card, Ok(()));
                    let runtime = chat_runtime(&app, card);
                    assert_eq!(runtime.unsent_attachments(), [image.clone()]);
                    assert_eq!(runtime.unsent_text(), draft);
                    assert!(runtime.followups.is_empty());
                    let saved = app.persistent_workspace();
                    assert_eq!(saved.chat_drafts[&card], draft);
                    assert_eq!(saved.chat_draft_attachments[&card], [image.clone()]);
                    drop(app.update(Message::ChatUi(Action::HistoryNewer(target))));
                    assert_eq!(chat_runtime(&app, card).composer.text(), "outgoing message");
                    drop(app.update(Message::ChatUi(Action::HistoryNewer(target))));
                    let runtime = chat_runtime(&app, card);
                    assert_eq!(runtime.composer.text(), draft);
                    assert_eq!(runtime.composer.cursor(), cursor);
                    assert_eq!(runtime.attachments, [image.clone()]);
                }
            });
        }
    }

    mod history_consumed {
        use super::*;

        fn recall_prompt(
            app: &mut Cagents,
            card: CardId,
            draft: &str,
            attachments: Vec<Attachment>,
        ) -> Target {
            let _ = app.workspace.resize_viewport(1200.0);
            let target = chat_runtime(app, card).target;
            let runtime = app.chat_runtime_mut(target).unwrap();
            runtime.show(true);
            runtime.history.seed_texts(&["earlier prompt"]);
            runtime.replace_draft(text_editor::Content::with_text(draft));
            runtime.replace_attachments(attachments);
            drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
            let runtime = chat_runtime(app, card);
            assert_eq!(runtime.composer.text(), "earlier prompt");
            assert_eq!(runtime.unsent_text(), draft);
            assert_eq!(runtime.history.index(), Some(0));
            target
        }

        fn assert_restored_draft(runtime: &Runtime, draft: &str, attachments: &[Attachment]) {
            assert_eq!(runtime.attachments.as_slice(), attachments);
            assert_eq!(runtime.composer.text(), draft);
            assert!(!runtime.history.is_browsing());
        }

        fn send_recalled_prompt(draft: &str, attachments: Vec<Attachment>) {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat(&mut app, Some(KNOWN_THREAD));
            let target = recall_prompt(&mut app, card, draft, attachments.clone());
            let cursor = chat_runtime(&app, card).unsent_composer().cursor();

            drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
            let runtime = chat_runtime(&app, card);
            assert_restored_draft(runtime, draft, &attachments);
            assert_eq!(runtime.composer.cursor(), cursor);
            let outgoing = runtime
                .commands
                .in_flight()
                .unwrap()
                .outgoing
                .as_ref()
                .unwrap();
            assert_eq!(outgoing.prompt.text(), "earlier prompt");
            assert!(outgoing.prompt.attachments.is_empty());
            settle(&mut app, card, Ok(()));
            let runtime = chat_runtime(&app, card);
            assert_restored_draft(runtime, draft, &attachments);
            assert_eq!(runtime.history.texts(), ["earlier prompt"]);
            assert_eq!(app.persistent_workspace().chat_drafts[&card], draft);

            drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
            assert_eq!(chat_runtime(&app, card).composer.text(), "earlier prompt");
            assert_eq!(chat_runtime(&app, card).history.index(), Some(0));
            drop(app.update(Message::ChatUi(Action::HistoryNewer(target))));
            let runtime = chat_runtime(&app, card);
            assert_restored_draft(runtime, draft, &attachments);
            assert_eq!(runtime.composer.cursor(), cursor);
        }

        #[test]
        fn sending_recalled_prompt_restores_the_stashed_draft() {
            send_recalled_prompt("draft before recall", Vec::new());
        }

        #[test]
        fn sending_recalled_prompt_restores_the_stashed_image_draft() {
            chat::attachment_assets::with_test_image(|image| {
                let draft = format!(
                    "draft before recall {}",
                    image.reference.as_ref().unwrap().token()
                );
                send_recalled_prompt(&draft, vec![image]);
            });
        }

        /// The walk shows the draft's chosen files with the recalled prompt,
        /// so they leave with it and do not return to go out a second time.
        #[test]
        fn chosen_files_leave_with_the_recalled_prompt() {
            chat::attachment_assets::with_test_image(|image| {
                let file = Attachment::file("/tmp/notes.rs");
                let draft = format!(
                    "draft before recall {}",
                    image.reference.as_ref().unwrap().token()
                );
                let mut app = crate::app::tests::context_inspector_test_app(false);
                let card = live_chat(&mut app, Some(KNOWN_THREAD));
                let target =
                    recall_prompt(&mut app, card, &draft, vec![file.clone(), image.clone()]);
                assert_eq!(chat_runtime(&app, card).attachments, [file.clone()]);

                drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
                let runtime = chat_runtime(&app, card);
                assert_restored_draft(runtime, &draft, &[image.clone()]);
                let outgoing = runtime
                    .commands
                    .in_flight()
                    .unwrap()
                    .outgoing
                    .as_ref()
                    .unwrap();
                assert_eq!(outgoing.prompt.attachments, [file]);
            });
        }

        /// A recalled prompt the provider refuses comes back ahead of the
        /// restored draft, and nothing is lost or doubled.
        #[test]
        fn refused_recalled_prompt_returns_ahead_of_the_restored_draft() {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat(&mut app, Some(KNOWN_THREAD));
            let file = Attachment::file("/tmp/notes.rs");
            let target = recall_prompt(&mut app, card, "draft before recall", vec![file.clone()]);
            drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
            assert_restored_draft(chat_runtime(&app, card), "draft before recall", &[]);

            settle(&mut app, card, Err("Codex is not answering".into()));
            let runtime = chat_runtime(&app, card);
            assert_eq!(
                runtime.composer.text().trim_end(),
                "earlier prompt\ndraft before recall"
            );
            assert_eq!(runtime.attachments, [file]);
            assert!(!runtime.history.is_browsing());
            assert_eq!(runtime.error.as_deref(), Some("Codex is not answering"));
        }

        /// A message refused while the reader browses sent prompts comes
        /// back ahead of the draft the walk set aside, with that draft's
        /// image rather than the recalled prompt's.
        #[test]
        fn refusal_during_a_walk_keeps_the_stashed_image_draft() {
            chat::attachment_assets::with_test_image(|image| {
                let mut app = crate::app::tests::context_inspector_test_app(false);
                let card = live_chat(&mut app, Some(KNOWN_THREAD));
                let target = sending(&mut app, card, "outgoing message");
                let draft = format!(
                    "draft before recall {}",
                    image.reference.as_ref().unwrap().token()
                );
                let recalled = Attachment::file("/tmp/recalled.rs");
                let runtime = app.chat_runtime_mut(target).unwrap();
                runtime.history = Default::default();
                runtime.remember_with_attachments("earlier prompt".into(), vec![recalled.clone()]);
                runtime.replace_draft(text_editor::Content::with_text(&draft));
                runtime.replace_attachments(vec![image.clone()]);
                drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
                assert_eq!(chat_runtime(&app, card).attachments, [recalled]);

                settle(&mut app, card, Err("Codex is not answering".into()));
                let runtime = chat_runtime(&app, card);
                assert_eq!(
                    runtime.composer.text().trim_end(),
                    format!("outgoing message\n{draft}")
                );
                assert_eq!(runtime.attachments, [image.clone()]);
                assert!(!runtime.history.is_browsing());
            });
        }

        #[test]
        fn queuing_recalled_prompt_restores_the_stashed_draft() {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat(&mut app, Some(KNOWN_THREAD));
            publish(&mut app, card, |snapshot| {
                snapshot.capabilities.queue = false;
                snapshot.busy = true;
            });
            let draft = "draft before recall";
            let target = recall_prompt(&mut app, card, draft, Vec::new());

            drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Queue))));
            let runtime = chat_runtime(&app, card);
            assert_restored_draft(runtime, draft, &[]);
            assert_eq!(runtime.followups.len(), 1);
            assert_eq!(runtime.followups[0].text, "earlier prompt");
            assert!(runtime.commands.in_flight().is_none());
            publish(&mut app, card, |snapshot| snapshot.busy = false);
            assert_eq!(
                chat_runtime(&app, card)
                    .commands
                    .in_flight()
                    .unwrap()
                    .followups
                    .len(),
                1
            );
            settle(&mut app, card, Ok(()));
            let runtime = chat_runtime(&app, card);
            assert_restored_draft(runtime, draft, &[]);
            assert!(runtime.followups.is_empty());
            assert_eq!(runtime.history.texts(), ["earlier prompt"]);
            assert_eq!(app.persistent_workspace().chat_drafts[&card], draft);

            drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
            assert_eq!(chat_runtime(&app, card).composer.text(), "earlier prompt");
            assert_eq!(chat_runtime(&app, card).history.index(), Some(0));
            drop(app.update(Message::ChatUi(Action::HistoryNewer(target))));
            let runtime = chat_runtime(&app, card);
            assert_restored_draft(runtime, draft, &[]);
        }
    }

    /// The message leaves the composer and shows in the transcript the
    /// moment it is sent, while the provider has yet to answer, and the
    /// composer stays open for the next one.
    #[test]
    fn a_sent_message_shows_before_the_provider_answers() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        let target = sending(&mut app, card, "Summarise the failing tests");
        let runtime = chat_runtime(&app, card);
        assert!(
            runtime.commands.in_flight().is_some(),
            "nothing answered yet"
        );
        assert!(runtime.composer.text().trim().is_empty());
        assert!(runtime.composer_available(false));
        assert!(runtime.turn_under_way());
        let text = visible_text(&app, card);
        assert!(
            text.iter()
                .any(|line| line.contains("Summarise the failing tests")),
            "{text:?}"
        );
        assert!(text.iter().any(|line| line == "Sending…"), "{text:?}");

        // Accepted, it stays shown until the conversation shows it itself,
        // so it never blinks out between the two.
        settle(&mut app, card, Ok(()));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.is_idle());
        assert_eq!(runtime.commands.outgoing().count(), 1);
        // Taken, it is sent: however long the conversation takes to show
        // it, it no longer reads as on its way.
        let text = visible_text(&app, card);
        assert!(text.iter().any(|line| line == "Sent"), "{text:?}");
        assert!(!text.iter().any(|line| line == "Sending…"), "{text:?}");
        let runtime = chat_runtime(&app, card);
        let mut published = (*runtime.snapshot).clone();
        published.generation += 1;
        published.turn_generation += 1;
        published
            .items
            .push(user_text("sent", "Summarise the failing tests"));
        show_chat_snapshot_for_test(&mut app, card, published);
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert_eq!(runtime.commands.outgoing().count(), 0);
        assert!(runtime.local_prompt().is_none());
    }

    /// A chip in a sent message shows the lines of its quote, one quote at a
    /// time, and leaves the question as it is. Copied, the message is the
    /// text the agent got.
    #[test]
    fn a_sent_messages_chip_opens_its_own_lines() {
        const ONE: &str = "About src/a.rs:3, in the staged changes:\n\n```rs\nlet a = 1;\n```\n\n";
        const TWO: &str = "About src/b.rs:5, in the staged changes:\n\n```rs\nlet b = 2;\n```\n\n";
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        let target = chat_runtime(&app, card).target;
        let asked = format!("{ONE}{TWO}Why not three?");
        show_chat_snapshot_for_test(
            &mut app,
            card,
            Snapshot {
                items: vec![user_text("sent", &asked)],
                ..Snapshot::default()
            },
        );
        let open = |app: &Cagents| {
            let runtime = chat_runtime(app, card);
            runtime.open_quote(&runtime.snapshot.items[0])
        };
        let press = |app: &mut Cagents, index| {
            let part = prompt::quote_part(index);
            drop(app.handle_chat_ui(Action::Unfold(target, "sent".into(), part)));
            let text = visible_text(app, card);
            for chip in ["src/a.rs", "src/b.rs"] {
                assert!(text.iter().any(|line| line == chip), "{text:?}");
            }
        };
        assert_eq!(open(&app), None);
        press(&mut app, 0);
        assert_eq!(open(&app), Some(0));
        press(&mut app, 1);
        assert_eq!(open(&app), Some(1), "the other's lines give way");
        press(&mut app, 1);
        assert_eq!(open(&app), None);
        assert_eq!(
            chat_runtime(&app, card).snapshot.items[0].logical_copy_body(),
            Some(asked.as_str())
        );
    }

    /// A message the provider refuses goes back to the composer, ahead of
    /// whatever was written since, with the reason it was not sent.
    #[test]
    fn a_refused_message_returns_to_the_composer_with_the_reason() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        let target = sending(&mut app, card, "First thought");
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text("Second thought"));
        settle(&mut app, card, Err("Codex is not answering".into()));
        let runtime = chat_runtime(&app, card);
        assert_eq!(
            runtime.composer.text().trim_end(),
            "First thought\nSecond thought"
        );
        assert_eq!(runtime.error.as_deref(), Some("Codex is not answering"));
        assert!(runtime.commands.is_idle());
        assert_eq!(runtime.commands.outgoing().count(), 0);
        assert!(!runtime.turn_under_way());
        let text = visible_text(&app, card);
        assert!(!text.iter().any(|line| line == "Sending…"), "{text:?}");
    }

    /// A message whose outcome the provider never confirmed may still
    /// arrive, so it stays where it was going rather than returning to the
    /// composer to be sent twice, and holds nothing written after it up.
    /// Sent again by the reader, it goes as a copy under a key of its own;
    /// once the conversation shows it, even behind a later message, it is
    /// let go.
    #[test]
    fn an_unconfirmed_message_stays_out_of_the_composer_and_goes_again_as_a_copy() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        publish(&mut app, card, |snapshot| {
            snapshot.capabilities.queue = true
        });
        let target = sending(&mut app, card, "First thought");
        let key = chat_runtime(&app, card)
            .commands
            .in_flight()
            .unwrap()
            .delivery()
            .expect("a message goes under a key");
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text("Second thought"));
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Queue))));
        assert_eq!(chat_runtime(&app, card).commands.waiting(), 1);
        settle(
            &mut app,
            card,
            Err(chat::failure::delivery::UNACKNOWLEDGED_INPUT.into()),
        );
        let runtime = chat_runtime(&app, card);
        assert!(runtime.composer.text().trim().is_empty());
        assert!(runtime.error.is_none());
        assert_eq!(runtime.commands.unconfirmed().len(), 1);
        let second = runtime.commands.in_flight().expect("the next one goes");
        assert_eq!(
            second.outgoing.as_ref().unwrap().prompt.text(),
            "Second thought"
        );
        assert_ne!(second.delivery(), Some(key));
        let text = visible_text(&app, card);
        assert!(text.iter().any(|line| line == "First thought"), "{text:?}");
        assert!(text.iter().any(|line| line == "Checking…"), "{text:?}");
        assert!(
            !text.iter().any(|line| line == view::UNCONFIRMED_LABEL),
            "{text:?}"
        );
        // Not offered again while the daemon is asked.
        drop(app.update(Message::ChatUi(Action::RetryUnconfirmed(target, key))));
        assert_eq!(chat_runtime(&app, card).commands.unconfirmed().len(), 1);
        nobody_knows(&mut app, card);
        let text = visible_text(&app, card);
        assert!(
            text.iter().any(|line| line == view::UNCONFIRMED_LABEL),
            "{text:?}"
        );

        settle(&mut app, card, Ok(()));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert!(!runtime.snapshot.exited);
        runtime.resume_failed = true;
        drop(app.update(Message::ChatUi(Action::RetryUnconfirmed(target, key))));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert!(runtime.commands.find_unconfirmed(key).is_some());
        assert!(runtime.commands.in_flight().is_none());
        runtime.resume_failed = false;

        drop(app.update(Message::ChatUi(Action::RetryUnconfirmed(target, key))));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.unconfirmed().is_empty());
        let again = runtime.commands.in_flight().expect("sent again");
        let copy = again.delivery().expect("the copy goes under a key");
        assert_ne!(copy, key);
        assert!(matches!(
            &again.went,
            Some(Command::Prompt { text, .. }) if text == "First thought"
        ));
        settle(
            &mut app,
            card,
            Err(chat::failure::delivery::UNACKNOWLEDGED_INPUT.into()),
        );
        assert_eq!(chat_runtime(&app, card).commands.unconfirmed().len(), 1);

        // The copy never arrived, which says nothing of the first one: it
        // is still not confirmed, not back in the composer.
        drop(app.update(Message::ChatUi(Action::UnconfirmedBecame(
            target,
            vec![(copy, chat::sent::Became::NotSent)],
        ))));
        assert!(
            chat_runtime(&app, card)
                .commands
                .find_unconfirmed(key)
                .is_some()
        );
        // Nor does a copy that was refused.
        drop(app.update(Message::ChatUi(Action::RetryUnconfirmed(target, key))));
        assert!(chat_runtime(&app, card).commands.in_flight().is_some());
        settle(&mut app, card, Err("Codex RPC error: not now".into()));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.composer.text().trim().is_empty());
        let [unconfirmed] = runtime.commands.unconfirmed() else {
            panic!("still not confirmed");
        };
        assert_eq!(unconfirmed.outgoing.delivery, key);
        assert!(runtime.can_retry(unconfirmed));

        let mut published = (*chat_runtime(&app, card).snapshot).clone();
        published.generation += 1;
        published.turn_generation += 1;
        published.items.push(user_text("first", "First thought"));
        published.items.push(user_text("second", "Second thought"));
        show_chat_snapshot_for_test(&mut app, card, published);
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.unconfirmed().is_empty());
        assert!(runtime.composer.text().trim().is_empty());
    }

    /// Send again pressed as the connection ends, before the chat has heard
    /// that it did, sends nothing: the message stays where it was and the
    /// chat says so.
    #[test]
    fn a_message_that_cannot_go_again_stays_not_confirmed() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        let target = sending(&mut app, card, "Only once");
        settle(
            &mut app,
            card,
            Err(chat::failure::delivery::UNACKNOWLEDGED_INPUT.into()),
        );
        nobody_knows(&mut app, card);
        let runtime = chat_runtime(&app, card);
        let [unconfirmed] = runtime.commands.unconfirmed() else {
            panic!("it is not confirmed");
        };
        assert!(runtime.can_retry(unconfirmed));
        let key = unconfirmed.outgoing.delivery;
        runtime.handle().unwrap().disconnect_for_test();
        drop(app.update(Message::ChatUi(Action::RetryUnconfirmed(target, key))));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.is_idle());
        assert!(runtime.commands.find_unconfirmed(key).is_some());
        assert!(
            runtime
                .composer_note()
                .is_some_and(|note| note.contains("nothing was sent")),
            "{:?}",
            runtime.composer_note()
        );
    }

    /// Answers for the daemon, asked about `card`'s messages not confirmed,
    /// that it can't say what became of them.
    fn nobody_knows(app: &mut Cagents, card: CardId) {
        let runtime = chat_runtime(app, card);
        let target = runtime.target;
        let answers = runtime
            .commands
            .unconfirmed()
            .iter()
            .map(|message| (message.outgoing.delivery, chat::sent::Became::Unknown))
            .collect();
        drop(app.update(Message::ChatUi(Action::UnconfirmedBecame(target, answers))));
    }

    /// Another window can put the conversation in a new pane, which is
    /// connected here already. A message of the old pane's that is still not
    /// confirmed moves there, and the daemon is asked about it once from
    /// there: the answer to the old pane's question finds no pane.
    #[test]
    fn a_message_moved_to_a_connected_pane_is_asked_about_from_there() {
        use crate::workspace_model::views::{Pane, Scope, View};

        let mut app = crate::app::tests::context_inspector_test_app(false);
        let old = live_chat(&mut app, Some(KNOWN_THREAD));
        sending(&mut app, old, "Only once");
        settle(
            &mut app,
            old,
            Err(chat::failure::delivery::LOST_DELIVERY_OUTCOME.into()),
        );
        let runtime = chat_runtime(&app, old);
        let [asked] = runtime.commands.unconfirmed() else {
            panic!("it is not confirmed");
        };
        let key = asked.outgoing.delivery;

        // The new pane shows the same conversation, connected and idle.
        let snapshot = runtime.snapshot.as_ref().clone();
        let mut state = app.card_state(old).unwrap().clone();
        state.id = CardId::new();
        let new = state.id;
        let CardKind::Chat(session) = &state.kind else {
            panic!("the card holds a chat");
        };
        let target = Target {
            card: new,
            generation: 1,
        };
        let handle = Arc::new(ClientHandle::fixture(session.clone(), snapshot));
        let runtime = Runtime::live_for_test(target, session.clone(), handle);
        assert!(runtime.is_connected_live());
        app.cards.insert(new, CardRuntime::Chat(Box::new(runtime)));
        let pane = Pane::from_card(&state, None).unwrap();
        let channel = crate::model::ChannelId::new();
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.push(state);
        durable.channels.push(crate::model::ProjectChannel {
            id: channel,
            project_id: crate::model::ProjectId::new(),
            title: "Shared chat".into(),
            title_source: Default::default(),
            ordinal: 1,
            shared: true,
            cards: vec![old, new],
            focused: None,
            checkout: None,
        });
        let mut view = View::empty(channel);
        view.revision = 1;
        view.panes.push(pane.clone());
        app.workspace_model.identity = uuid::Uuid::new_v4();
        app.workspace_model.views = vec![view];
        app.shared_views
            .initialize(Scope::Channel(channel), vec![pane]);
        // The old pane was shared before the new one took its place. One that
        // wasn't would be published as a pane of its own instead.
        app.shared_views.attached.insert(old);

        drop(app.reconcile_shared_views());
        assert!(!app.cards.contains_key(&old), "the new pane took its place");
        let moved = |app: &Cagents| {
            let runtime = chat_runtime(app, new);
            assert!(runtime.commands.is_idle(), "nothing is sent again");
            let [kept] = runtime.commands.unconfirmed() else {
                panic!("it moved once");
            };
            assert_eq!(kept.outgoing.delivery, key);
            (kept.doubt, runtime.standing(kept))
        };
        assert_eq!(moved(&app), (Doubt::Asked, Standing::Checking));

        // Not asked again while that question is out.
        drop(app.reconcile_shared_views());
        assert_eq!(moved(&app).0, Doubt::Asked);
        let runtime = chat_runtime_mut(&mut app, new);
        assert!(runtime.commands.ask_unconfirmed().is_empty());

        nobody_knows(&mut app, new);
        assert!(matches!(moved(&app).1, Standing::Unknown(_)));
        drop(app.reconcile_shared_views());
        assert!(matches!(moved(&app).1, Standing::Unknown(_)));
    }

    /// The daemon that was sent a message is asked what became of it, and
    /// each answer ends it where the reader can act on it. Nothing here
    /// sends it again.
    #[test]
    fn the_daemon_says_what_became_of_an_unanswered_message() {
        use chat::sent::Became;
        for became in [
            Became::Taken,
            Became::NotSent,
            Became::Pending,
            Became::Unknown,
        ] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat(&mut app, Some(KNOWN_THREAD));
            let target = sending(&mut app, card, "Only once");
            let service = Some(chat_runtime(&app, card).handle().unwrap().run());
            settle(
                &mut app,
                card,
                Err(chat::failure::delivery::LOST_DELIVERY_OUTCOME.into()),
            );
            let [asked] = chat_runtime(&app, card).commands.unconfirmed() else {
                panic!("it is not confirmed");
            };
            assert_eq!(asked.doubt, Doubt::Asked);
            assert_eq!(asked.outgoing.service, service);
            let key = asked.outgoing.delivery;
            app.chat_runtime_mut(target)
                .unwrap()
                .replace_draft(text_editor::Content::with_text("Written since"));
            drop(app.update(Message::ChatUi(Action::UnconfirmedBecame(
                target,
                vec![(key, became)],
            ))));
            let runtime = chat_runtime(&app, card);
            assert!(runtime.commands.is_idle(), "{became:?}");
            let composer = runtime.composer.text();
            match became {
                Became::Taken => {
                    assert!(runtime.commands.unconfirmed().is_empty());
                    assert_eq!(composer.trim_end(), "Written since");
                }
                Became::NotSent => {
                    assert!(runtime.commands.unconfirmed().is_empty());
                    assert!(composer.starts_with("Only once"), "{composer:?}");
                    assert!(composer.trim_end().ends_with("Written since"));
                    assert!(runtime.composer_note().is_some());
                }
                Became::Pending | Became::Unknown => {
                    let [kept] = runtime.commands.unconfirmed() else {
                        panic!("it is kept");
                    };
                    assert_eq!(runtime.can_retry(kept), became == Became::Unknown);
                    assert_eq!(composer.trim_end(), "Written since");
                }
            }
        }
    }

    /// A connection lost with a message on its way leaves the message not
    /// confirmed, with what waited behind it the reader's again. Held
    /// follow-ups it carried are in it, not held to be sent once more.
    #[test]
    fn a_message_on_its_way_when_the_connection_goes_is_not_confirmed() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some("followup"));
        let target = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        Arc::make_mut(&mut runtime.snapshot).busy = true;
        Arc::make_mut(&mut runtime.snapshot).capabilities.queue = false;
        runtime.replace_draft(text_editor::Content::with_text("Held"));
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Queue)));
        drop(app.dispatch_queued(target));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert!(!runtime.commands.in_flight().unwrap().followups.is_empty());

        let mut pending = runtime.commands.doubt_in_flight().expect("it went");
        assert!(runtime.let_go_as_unconfirmed(&mut pending));
        assert!(runtime.followups.is_empty());
        assert!(runtime.commands.abandon().is_empty());
        let [kept] = runtime.commands.unconfirmed() else {
            panic!("it is not confirmed");
        };
        assert_eq!(kept.outgoing.prompt.text(), "Held");
        assert_eq!(kept.doubt, Doubt::ToAsk);
        assert!(runtime.composer.text().trim().is_empty());
    }

    /// A message not confirmed is not taken for an older one that reads the
    /// same, which the window comes to show as it moves through history.
    #[test]
    fn an_unconfirmed_message_is_not_taken_for_an_older_one() {
        let end = |snapshot: &mut Snapshot| {
            snapshot.has_later = false;
            snapshot.items = vec![user_text("recent", "continue")];
        };
        let earlier = |snapshot: &mut Snapshot| {
            snapshot.has_later = true;
            snapshot.items = vec![user_text("old", "continue")];
        };
        for from_end in [false, true] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat(&mut app, Some(KNOWN_THREAD));
            publish(&mut app, card, |snapshot| {
                if from_end {
                    end(snapshot);
                } else {
                    earlier(snapshot);
                }
            });
            sending(&mut app, card, "continue");
            settle(
                &mut app,
                card,
                Err(chat::failure::delivery::UNACKNOWLEDGED_INPUT.into()),
            );
            publish(&mut app, card, |snapshot| {
                if from_end {
                    earlier(snapshot);
                } else {
                    end(snapshot);
                }
            });
            assert_eq!(
                chat_runtime(&app, card).commands.unconfirmed().len(),
                1,
                "from the end: {from_end}"
            );
            publish(&mut app, card, |snapshot| {
                end(snapshot);
                snapshot.turn_generation += 1;
                snapshot.items.push(user_text("sent", "continue"));
            });
            assert!(
                chat_runtime(&app, card).commands.unconfirmed().is_empty(),
                "from the end: {from_end}"
            );
        }
    }

    /// A message never confirmed outlives the connection it went over, as
    /// it may still arrive or never have: it is neither returned to the
    /// composer nor lost. The daemon is asked anew once it is reached
    /// again, and it is forgotten with the conversation.
    #[test]
    fn an_unconfirmed_message_outlives_its_connection() {
        let mut commands = Commands::default();
        let snapshot = Snapshot::default();
        let outgoing = Outgoing::new("Only once".into(), Vec::new(), PromptMode::Send, &snapshot);
        let command = Command::Prompt {
            text: "Only once".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        };
        commands.hold_unconfirmed(outgoing, command);
        assert!(commands.abandon().is_empty());
        let key = commands.unconfirmed()[0].outgoing.delivery;
        assert!(commands.ask_unconfirmed().is_empty(), "it went nowhere");
        assert_eq!(commands.unconfirmed()[0].doubt, Doubt::Unknown);
        commands.unconfirmed[0].outgoing.service = Some(
            HostSessionProof {
                host_session_id: crate::model::HostSessionId::new("host"),
                boot_id: crate::model::BootId::new("boot"),
                host_incarnation: crate::model::HostIncarnation::new("incarnation"),
            }
            .into(),
        );
        commands.ask_all_unconfirmed_again();
        let questions = commands.ask_unconfirmed();
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].key, key);
        assert!(commands.ask_unconfirmed().is_empty(), "asked once");
        // A chat that goes by another target hears no answer to that one.
        commands.retarget();
        assert_eq!(commands.ask_unconfirmed().len(), 1);
        commands.forget_unconfirmed();
        assert!(commands.unconfirmed().is_empty());
    }

    /// A message still being delivered is asked about by one timer, and an
    /// earlier question that failed late doesn't undo a later answer.
    #[test]
    fn a_message_being_delivered_is_asked_about_once_at_a_time() {
        use chat::sent::Became;
        let mut commands = Commands::default();
        let key = chat::DeliveryKey::new_v4();
        commands.restore_unconfirmed(vec![UnconfirmedMessage {
            text: "continue".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
            sending: MessageSending {
                key,
                service: None,
                lost: false,
            },
            distinct: false,
            earlier: Vec::new(),
        }]);
        assert!(!commands.schedule_delivering());
        assert!(commands.became(key, Became::Pending, None, false).is_none());
        assert!(commands.schedule_delivering());
        assert!(!commands.schedule_delivering(), "one is on its way");
        assert!(commands.became(key, Became::Unknown, None, false).is_none());
        assert_eq!(commands.unconfirmed()[0].doubt, Doubt::Delivering);
        commands.ask_delivering_again();
        assert_eq!(commands.unconfirmed()[0].doubt, Doubt::ToAsk);
        assert!(commands.became(key, Became::Pending, None, false).is_none());
        assert!(commands.schedule_delivering());
        commands.retarget();
        assert!(commands.became(key, Became::Pending, None, false).is_none());
        assert!(
            commands.schedule_delivering(),
            "the other timer went to the old target"
        );
    }

    /// Each time a message was sent may have arrived, so one sent three times
    /// goes back through every one of them before it is the reader's again.
    #[test]
    fn a_message_sent_again_remembers_every_earlier_sending() {
        let mut commands = Commands::default();
        let snapshot = Snapshot::default();
        let first = Outgoing::new("Only once".into(), Vec::new(), PromptMode::Send, &snapshot);
        let command = Command::Prompt {
            text: "Only once".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        };
        let mut keys = vec![first.delivery];
        commands.hold_unconfirmed(first, command);
        for _ in 0..2 {
            let (copy, command) = commands.take_unconfirmed(*keys.last().unwrap()).unwrap();
            keys.push(copy.delivery);
            commands.hold_unconfirmed(copy, command);
        }
        while let Some(key) = keys.pop() {
            let returned = commands.became(key, chat::sent::Became::NotSent, None, false);
            assert_eq!(returned.is_some(), keys.is_empty());
        }
        assert!(commands.unconfirmed().is_empty());
    }

    /// A message with the daemon may arrive after this window is gone, so the
    /// window saves it as not confirmed. Closing its chat keeps it as a draft
    /// to check against the conversation. One still waiting here is unsent.
    #[test]
    fn a_message_with_the_daemon_is_saved_as_not_confirmed() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        let target = sending(&mut app, card, "Only once");
        let commands = &mut app.chat_runtime_mut(target).unwrap().commands;
        assert!(commands.unconfirmed_to_save(Leaving::Chat).is_empty());
        assert_eq!(commands.unsent_to_save(Leaving::Chat).count(), 1);
        assert_eq!(commands.unconfirmed_to_save(Leaving::Window).len(), 1);
        assert_eq!(commands.unsent_to_save(Leaving::Window).count(), 0);
        let sent = commands.in_flight.as_mut().unwrap();
        let service = sent.outgoing.as_mut().unwrap().service.take();
        assert!(commands.unconfirmed_to_save(Leaving::Window).is_empty());
        assert_eq!(commands.unsent_to_save(Leaving::Window).count(), 1);
        let sent = commands.in_flight.as_mut().unwrap();
        sent.outgoing.as_mut().unwrap().service = service;
        let saved = app.persistent_workspace();
        assert_eq!(saved.chat_unconfirmed[&card][0].text, "Only once");
        assert!(!saved.chat_drafts.contains_key(&card));

        // The provider took it, but may go down before it shows.
        settle(&mut app, card, Ok(()));
        assert_eq!(chat_runtime(&app, card).commands.accepted().count(), 1);
        let saved = app.persistent_workspace();
        assert_eq!(saved.chat_unconfirmed[&card][0].text, "Only once");
        assert!(!saved.chat_drafts.contains_key(&card));
    }

    /// A message the conversation comes to show is no longer saved as not
    /// confirmed, also where the answer to a request for the latest page is
    /// what brings it.
    #[test]
    fn a_message_that_settles_with_the_latest_page_is_saved_so() {
        for changed in [false, true] {
            let (mut app, card, target, handle) = history_app_for(Provider::Codex);
            super::super::tests::publish(&mut app, target, &handle, |snapshot| {
                snapshot.has_later = true;
            });
            drop(app.handle_chat_ui(Action::Latest(target)));
            let commands = &mut app.chat_runtime_mut(target).unwrap().commands;
            commands.accepted_changed = changed;
            let sent = commands.in_flight.as_ref().unwrap();
            assert_eq!(sent.page, Some(view::Page::Latest));
            let id = sent.id;
            app.navigation_save = None;
            drop(app.handle_chat_ui(Action::CommandFinished(target, id, Ok(()))));
            assert_eq!(app.navigation_save.is_some(), changed);
            assert!(!chat_runtime(&app, card).commands.accepted_changed);
        }
    }

    /// A conversation in its third turn, with `texts` as the reader's
    /// messages.
    fn third_turn(texts: &[&str]) -> Snapshot {
        Snapshot {
            generation: 9,
            turn_generation: 3,
            ready: true,
            busy: true,
            items: texts
                .iter()
                .enumerate()
                .map(|(index, text)| user_text(&format!("u-{index}"), text))
                .collect(),
            ..Snapshot::default()
        }
    }

    /// The daemon of the computer's run `boot`.
    fn daemon_of(boot: &str) -> HostSessionProof {
        HostSessionProof {
            host_session_id: format!("{boot}-host").into(),
            boot_id: boot.into(),
            host_incarnation: format!("{boot}-incarnation").into(),
        }
    }

    /// Steers `text` into the turn `snapshot` shows, which the provider takes
    /// in the computer's run "first".
    fn steered(text: &str, snapshot: &Snapshot) -> Commands {
        taken(text, PromptMode::Steer, snapshot)
    }

    /// The same for a message that goes by `mode`.
    fn taken(text: &str, mode: PromptMode, snapshot: &Snapshot) -> Commands {
        let mut commands = Commands::default();
        let mut outgoing = Outgoing::new(text.into(), Vec::new(), mode, snapshot);
        outgoing.leaves_after(snapshot, true);
        outgoing.service = Some(daemon_of("first").into());
        let command = Command::Prompt {
            text: text.into(),
            attachments: Vec::new(),
            mode,
        };
        let mut pending = PendingCommand::new(1, &command);
        pending.outgoing = Some(outgoing);
        commands.accept(&mut pending, snapshot);
        assert!(commands.take_accepted_changed());
        commands
    }

    /// What the next window has of `commands` once this one is gone.
    fn next_window(commands: &Commands) -> Commands {
        let saved = commands.unconfirmed_to_save(Leaving::Window);
        let json = serde_json::to_string(&saved).unwrap();
        let mut next = Commands::default();
        next.restore_unconfirmed(serde_json::from_str(&json).unwrap());
        next
    }

    /// A message steered into a long step is with its provider alone until
    /// the step ends. The computer going down takes both, and the message
    /// reads as not confirmed rather than being gone, in every window until
    /// the reader sends it again or lets it go.
    #[test]
    fn a_message_taken_before_the_computer_restarted_is_not_confirmed() {
        use chat::sent::Became;
        let first = DaemonRun::from(daemon_of("first"));
        let second = DaemonRun::from(daemon_of("second"));
        let commands = steered("Leave the docs alone", &third_turn(&["Fix the tests"]));
        assert!(commands.unconfirmed_to_save(Leaving::Chat).is_empty());

        // Only the window went: the provider still has it.
        let mut same = next_window(&commands);
        let asked = same.ask_unconfirmed();
        assert!(
            same.became(asked[0].key, Became::Taken, Some(&first), true)
                .is_none()
        );
        assert!(same.unconfirmed().is_empty());

        // A power cut can take the daemon's last records with it.
        for became in [Became::Taken, Became::Unknown] {
            let mut next = next_window(&commands);
            let asked = next.ask_unconfirmed();
            assert!(
                next.became(asked[0].key, became, Some(&second), true)
                    .is_none()
            );
            let mut later = next_window(&next);
            assert!(later.ask_unconfirmed().is_empty());
            later.ask_all_unconfirmed_again();
            assert!(later.ask_unconfirmed().is_empty());
            for commands in [&mut next, &mut later] {
                let _ = commands.settle(&third_turn(&["Fix the tests"]), true);
                assert_eq!(commands.unconfirmed()[0].doubt, Doubt::Unknown);
                assert!(commands.unconfirmed()[0].outgoing.lost);
            }
            // A copy is a message like any other. Refused, it leaves the
            // one it is a copy of as it was, also in the next window.
            let (copy, command) = later.take_unconfirmed(asked[0].key).unwrap();
            assert!(!copy.lost);
            assert!(copy.to_save().sending.lost);
            later.return_unconfirmed(copy, command);
            let mut last = next_window(&later);
            assert!(later.unconfirmed()[0].outgoing.lost);
            assert!(last.ask_unconfirmed().is_empty());
        }
    }

    /// A provider that goes down, as in an orderly restart of the computer,
    /// takes a message steered into its turn with it.
    #[test]
    fn a_steered_message_outlives_the_provider_that_took_it() {
        let before = third_turn(&["Fix the tests"]);
        let mut exited = before.clone();
        exited.generation += 1;
        exited.busy = false;
        let mut failed = exited.clone();
        failed.error = Some("The provider went away".into());
        let ended = exited.clone();
        exited.exited = true;
        for (down, kept) in [(exited, true), (failed, true), (ended, false)] {
            for items in [true, false] {
                let mut commands = steered("Leave the docs alone", &before);
                assert!(commands.settle(&down, items).changed);
                assert!(commands.take_accepted_changed());
                assert_eq!(commands.accepted().count(), 0);
                assert_eq!(commands.unconfirmed().len(), usize::from(kept));
                let saved = commands.unconfirmed_to_save(Leaving::Window);
                assert_eq!(
                    saved.iter().filter(|saved| saved.sending.lost).count(),
                    saved.len()
                );
                assert_eq!(saved.len(), usize::from(kept));

                // A hidden chat finds it once it is shown.
                let mut shown = down.clone();
                shown.items.push(user_text("u-1", "Leave the docs alone"));
                let _ = commands.settle(&shown, true);
                assert!(commands.unconfirmed().is_empty());
            }
        }
    }

    /// That the chat has yet to get its permission mode says nothing of a
    /// message steered into the turn that ended, nor of another choice.
    #[test]
    fn a_permission_mode_still_to_come_is_not_the_turn_failing() {
        let waits = format!(
            "This chat's permission mode should be Plan, and isn't yet. {}",
            chat::failure::MODE_UNTAKEN
        );
        for (reported, kept) in [(None, false), (Some("The provider went away"), true)] {
            let before = third_turn(&["Fix the tests"]);
            let mut ended = before.clone();
            ended.generation += 1;
            ended.busy = false;
            ended.error = Some(match reported {
                Some(reported) => format!("{reported}\n{waits}"),
                None => waits.clone(),
            });
            let mut commands = steered("Leave the docs alone", &before);
            assert!(commands.settle(&ended, true).changed);
            assert_eq!(commands.accepted().count(), 0);
            assert_eq!(
                commands.unconfirmed().len(),
                usize::from(kept),
                "{reported:?}"
            );
        }
    }

    /// Its note goes with it, and leaves what the provider reported.
    #[test]
    fn the_note_of_a_permission_mode_still_to_come_goes_once_it_is_there() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        let target = chat_runtime(&app, card).target;
        app.chat_runtime_mut(target).unwrap().show(true);
        let waits = format!(
            "This chat's permission mode should be Plan, and isn't yet. {}",
            chat::failure::MODE_UNTAKEN
        );
        let refusal = "This mode can't be used now";
        let both = format!("{refusal}\n{waits}");
        for (error, noted) in [
            (Some(waits.as_str()), vec![waits.as_str()]),
            (None, vec![]),
            (Some(refusal), vec![refusal]),
            (Some(both.as_str()), vec![both.as_str()]),
            (Some(refusal), vec![refusal]),
            (Some(both.as_str()), vec![both.as_str()]),
            (None, vec![refusal]),
        ] {
            publish(&mut app, card, |snapshot| {
                snapshot.error = error.map(str::to_owned);
            });
            let notes: Vec<_> = chat_runtime(&app, card)
                .failures
                .iter()
                .map(|note| note.text.as_str())
                .collect();
            assert_eq!(notes, noted, "{error:?}");
        }
    }

    /// Codex takes a message, and may begin its turn, before it keeps it: a
    /// Codex that goes down in between takes the message with it.
    #[test]
    fn a_sent_message_outlives_the_provider_that_took_it() {
        let mut before = third_turn(&["Fix the tests"]);
        before.busy = false;
        for began in [false, true] {
            for items in [true, false] {
                let mut commands = taken("Now the docs", PromptMode::Send, &before);
                let mut exited = before.clone();
                exited.generation += 1;
                exited.turn_generation += u64::from(began);
                exited.exited = true;
                assert!(commands.settle(&exited, items).failed.is_empty());
                assert!(commands.take_accepted_changed());
                assert_eq!(commands.accepted().count(), 0);
                assert_eq!(commands.unconfirmed().len(), 1);
                assert!(commands.unconfirmed()[0].outgoing.lost);
                assert!(commands.ask_unconfirmed().is_empty());

                // Let go of once the conversation shows it after all.
                let mut shown = exited.clone();
                shown.turn_generation = before.turn_generation + 1;
                shown.items.push(user_text("u-1", "Now the docs"));
                let _ = commands.settle(&shown, true);
                assert!(commands.unconfirmed().is_empty());
            }
        }

        // The turn it started was over before the provider went, and too long
        // for the window to reach back to it.
        let mut finished = before.clone();
        finished.generation += 1;
        finished.turn_generation += 1;
        finished.exited = true;
        finished.has_earlier = true;
        finished.items.clear();
        let mut parked = finished.clone();
        parked.provider_parked = true;
        finished.finished_at = Some(1);
        for over in [parked, finished] {
            for items in [true, false] {
                let mut commands = taken("Now the docs", PromptMode::Send, &before);
                assert!(commands.settle(&over, items).failed.is_empty());
                assert_eq!(commands.accepted().count(), 0);
                assert!(commands.unconfirmed().is_empty());
            }
        }

        // Shown before the provider went, it is where it belongs.
        let mut commands = taken("Now the docs", PromptMode::Send, &before);
        let mut exited = before.clone();
        exited.generation += 1;
        exited.turn_generation += 1;
        exited.exited = true;
        exited.items.push(user_text("u-1", "Now the docs"));
        let _ = commands.settle(&exited, true);
        assert_eq!(commands.accepted().count(), 0);
        assert!(commands.unconfirmed().is_empty());
    }

    /// Another message queued behind a steered one says nothing of whether the
    /// agent read it: some providers list only what is queued.
    #[test]
    fn a_message_queued_behind_a_steered_one_does_not_stand_for_it() {
        let mut before = third_turn(&["Fix the tests"]);
        before.skills = vec![chat::Skill {
            name: "commits".into(),
            description: String::new(),
            invocation: "$commits".into(),
        }];
        let long = "Leave the docs alone. ".repeat(1_000);
        let listed = |text: &str, delivery| chat::QueuedMessage {
            delivery,
            ..chat::QueuedMessage::new("held-1".into(), text.into())
        };
        let next_turn = chat::QueueDelivery::NextTurn;
        for (text, message, its_own) in [
            ("Look here", listed("Then commit", next_turn), false),
            // One that holds only files.
            ("", listed("Then commit", next_turn), false),
            // Put off to a turn of its own, whole or by its beginning.
            ("Look here", listed("Look here", next_turn), true),
            (long.as_str(), listed(&long, next_turn), true),
            (
                "/commits, then push",
                listed("$commits, then push", next_turn),
                true,
            ),
            // Listed as steered, however the provider words it.
            (
                "Look here",
                listed("Look here now", chat::QueueDelivery::WithAgent),
                true,
            ),
        ] {
            let mut commands = steered(text, &before);
            let mut queued = before.clone();
            queued.generation += 1;
            queued.queued_messages = vec![message];
            let _ = commands.settle(&queued, true);
            assert_eq!(commands.accepted().count(), usize::from(!its_own));

            let mut exited = queued.clone();
            exited.generation += 1;
            exited.busy = false;
            exited.exited = true;
            let _ = commands.settle(&exited, true);
            assert_eq!(commands.accepted().count(), 0);
            assert_eq!(commands.unconfirmed().len(), usize::from(!its_own));
        }
    }

    /// The conversation can have shown the message after the last save. It is
    /// told by its words where none of the reader's read the same before.
    #[test]
    fn a_taken_message_the_conversation_shows_is_let_go() {
        let mut partly = third_turn(&["Fix the tests"]);
        partly.has_earlier = true;
        for (before, told_apart) in [
            (third_turn(&["Fix the tests"]), true),
            (third_turn(&["Fix the tests", "continue"]), false),
            (partly, false),
        ] {
            let mut commands = next_window(&steered("continue", &before));
            let shown = third_turn(&["Fix the tests", "continue"]);
            let mut loading = shown.clone();
            loading.history_loading = true;
            let _ = commands.settle(&loading, true);
            assert_eq!(commands.unconfirmed().len(), 1);
            let _ = commands.settle(&shown, true);
            assert_eq!(commands.unconfirmed().is_empty(), told_apart);
            assert_eq!(commands.take_accepted_changed(), told_apart);
        }
    }

    /// A window that lives through its connection keeps what the provider
    /// took, and doubts it only where the computer restarted meanwhile.
    #[test]
    fn a_taken_message_is_doubted_only_after_a_restart_of_the_computer() {
        let before = third_turn(&["Fix the tests"]);
        for (boot, doubted) in [("first", false), ("second", true)] {
            let mut commands = steered("Leave the docs alone", &before);
            let current = DaemonRun::from(daemon_of(boot));
            commands.keep_accepted_before_restart(Some(&current), true);
            assert_eq!(commands.unconfirmed().len(), usize::from(doubted));
            assert_eq!(commands.accepted().count(), usize::from(!doubted));
            assert_eq!(commands.unconfirmed_to_save(Leaving::Window).len(), 1);
        }

        let mut commands = steered("Leave the docs alone", &before);
        let mut shown = third_turn(&["Fix the tests", "Leave the docs alone"]);
        shown.generation += 1;
        let _ = commands.settle(&shown, true);
        assert!(commands.take_accepted_changed());
        assert!(commands.unconfirmed_to_save(Leaving::Window).is_empty());
    }

    /// A message saved by an earlier window isn't taken for an older one that
    /// reads the same, nor forgotten with a start that failed.
    #[test]
    fn a_saved_unconfirmed_message_is_settled_only_by_the_daemon() {
        let mut commands = Commands::default();
        let key = chat::DeliveryKey::new_v4();
        commands.restore_unconfirmed(vec![UnconfirmedMessage {
            text: "continue".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
            sending: MessageSending {
                key,
                service: None,
                lost: false,
            },
            distinct: false,
            earlier: Vec::new(),
        }]);
        let snapshot = Snapshot {
            items: vec![user_text("renumbered", "continue")],
            turn_generation: 4,
            ..Snapshot::default()
        };
        let _ = commands.settle(&snapshot, true);
        commands.forget_unconfirmed_of_failed_start();
        assert_eq!(commands.unconfirmed().len(), 1);
        assert!(
            commands
                .became(key, chat::sent::Became::Taken, None, false)
                .is_none()
        );
        assert!(commands.unconfirmed().is_empty());
    }

    /// A message sent again from not confirmed goes back there, rather than
    /// to the composer, when it is withdrawn behind a refused message or
    /// its connection is lost before the provider answers: its first
    /// sending may still arrive, and written again it could arrive twice.
    #[test]
    fn a_message_sent_again_goes_back_to_unconfirmed_not_the_composer() {
        let snapshot = Snapshot::default();
        let prompt = |text: &str| Command::Prompt {
            text: text.into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        };
        let outgoing =
            |text: &str| Outgoing::new(text.into(), Vec::new(), PromptMode::Send, &snapshot);
        let send = |commands: &mut Commands, id, outgoing, command: Command| {
            let mut pending = PendingCommand::new(id, &command);
            pending.outgoing = Some(outgoing);
            commands.push(pending, command, &snapshot)
        };
        let unconfirmed = |commands: &mut Commands| {
            let first = outgoing("Only once");
            let key = first.delivery;
            commands.hold_unconfirmed(first, prompt("Only once"));
            let (copy, command) = commands.take_unconfirmed(key).unwrap();
            assert_ne!(copy.delivery, key);
            (key, copy, command)
        };

        // Waiting behind another message the provider then refuses.
        let mut commands = Commands::default();
        let (key, again, command) = unconfirmed(&mut commands);
        assert!(send(&mut commands, 1, outgoing("Later"), prompt("Later")).is_some());
        assert!(send(&mut commands, 2, again, command).is_none());
        let withdrawn = commands.withdraw_messages();
        assert!(
            withdrawn.is_empty(),
            "nothing waiting but the one sent again"
        );
        let [back] = commands.unconfirmed() else {
            panic!("it is not confirmed again");
        };
        assert_eq!(back.outgoing.delivery, key);
        assert!(back.outgoing.again.is_empty());

        // In flight, or waiting, when the connection is lost.
        for waiting in [false, true] {
            let mut commands = Commands::default();
            let (key, again, command) = unconfirmed(&mut commands);
            if waiting {
                assert!(send(&mut commands, 1, outgoing("Later"), prompt("Later")).is_some());
            }
            let _ = send(&mut commands, 2, again, command);
            if !waiting {
                // Closing keeps this retry with the draft. Reconnecting
                // leaves it with the unconfirmed messages instead.
                assert_eq!(
                    commands.sending_draft(false),
                    Some(("Only once", &SentAfter::Different))
                );
                assert!(commands.reconnecting_draft_position().is_none());
            }
            let unsent = commands.abandon();
            assert_eq!(
                unsent
                    .iter()
                    .map(|outgoing| outgoing.prompt.text())
                    .collect::<Vec<_>>(),
                if waiting { vec!["Later"] } else { vec![] },
            );
            let [back] = commands.unconfirmed() else {
                panic!("it is not confirmed again");
            };
            assert!(matches!(
                &back.command,
                Command::Prompt { text, .. } if text == "Only once"
            ));
            assert_eq!(back.outgoing.delivery, key);
        }
    }

    /// The reader may let go of a message the provider never confirmed; it
    /// is not put back in the composer.
    #[test]
    fn an_unconfirmed_message_can_be_dismissed() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        let target = sending(&mut app, card, "Only once");
        settle(
            &mut app,
            card,
            Err(chat::failure::delivery::UNACKNOWLEDGED_INPUT.into()),
        );
        let key = chat_runtime(&app, card).commands.unconfirmed()[0]
            .outgoing
            .delivery;
        drop(app.update(Message::ChatUi(Action::DismissUnconfirmed(target, key))));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.unconfirmed().is_empty());
        assert!(runtime.commands.is_idle());
        assert!(runtime.composer.text().trim().is_empty());
        let text = visible_text(&app, card);
        assert!(
            !text.iter().any(|line| line == view::UNCONFIRMED_LABEL),
            "{text:?}"
        );
    }

    /// Held follow-ups sent as one message go under that message's key, and
    /// left unconfirmed, they are in it rather than held to send again.
    #[test]
    fn followups_left_unconfirmed_are_not_held_to_send_again() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some("followup"));
        let target = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        Arc::make_mut(&mut runtime.snapshot).busy = true;
        Arc::make_mut(&mut runtime.snapshot).capabilities.queue = false;
        runtime.replace_draft(text_editor::Content::with_text("Later"));
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Queue)));
        assert_eq!(chat_runtime(&app, card).followups.len(), 1);
        drop(app.dispatch_queued(target));
        let runtime = chat_runtime(&app, card);
        let pending = runtime
            .commands
            .in_flight()
            .expect("the follow-ups go once the conversation is idle");
        assert!(!pending.followups.is_empty());
        assert!(pending.delivery().is_some());
        settle(
            &mut app,
            card,
            Err(chat::failure::delivery::UNACKNOWLEDGED_INPUT.into()),
        );
        let runtime = chat_runtime(&app, card);
        assert!(runtime.followups.is_empty());
        assert_eq!(runtime.commands.unconfirmed().len(), 1);
        assert!(runtime.composer.text().trim().is_empty());
    }

    /// A copy kept beside a pane that moved to another conversation shows the
    /// message its own may have, which nothing else shows.
    #[test]
    fn a_kept_copy_shows_the_message_not_confirmed() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        sending(&mut app, card, "Only once");
        settle(
            &mut app,
            card,
            Err(chat::failure::delivery::UNACKNOWLEDGED_INPUT.into()),
        );
        let runtime = chat_runtime(&app, card);
        let said = texts(
            runtime.pending_admission_view(0.0, pending_admission::PendingPane::Copy),
            iced::Size::new(900.0, 980.0),
        );
        for words in [view::UNCONFIRMED_LABEL, "Only once"] {
            assert!(said.iter().any(|line| line == words), "{said:?}");
        }
        assert!(!said.iter().any(|line| line == "Saved draft"), "{said:?}");
    }

    /// A message the provider took for its queue, or to steer the turn,
    /// reads as going when it said rather than as still sending, until the
    /// provider's own listing has it.
    #[test]
    fn a_queued_message_the_provider_took_says_when_it_goes() {
        for mode in [PromptMode::Steer, PromptMode::Queue] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat(&mut app, Some(KNOWN_THREAD));
            let target = chat_runtime(&app, card).target;
            let runtime = app.chat_runtime_mut(target).unwrap();
            let snapshot = Arc::make_mut(&mut runtime.snapshot);
            snapshot.busy = true;
            snapshot.capabilities.steer = true;
            snapshot.capabilities.queue = true;
            runtime.replace_draft(text_editor::Content::with_text("And the docs"));
            drop(app.handle_chat_ui(Action::Submit(target, mode)));
            let runtime = chat_runtime(&app, card);
            assert!(runtime.commands.in_flight().is_some(), "{mode:?}");
            assert!(runtime.queue_sending(), "{mode:?}");
            settle(&mut app, card, Ok(()));
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.commands.accepted().count(), 1, "{mode:?}");
            assert!(!runtime.queue_sending(), "{mode:?}");
        }
    }

    /// A live Codex chat whose turn runs, with `text` on its way into that
    /// turn or its queue as `mode` says.
    fn sending_mid_turn(mode: PromptMode, text: &str) -> (Cagents, CardId, Target) {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        let _ = app.workspace.resize_viewport(1200.0);
        let target = chat_runtime(&app, card).target;
        app.chat_runtime_mut(target).unwrap().show(true);
        publish(&mut app, card, |snapshot| {
            snapshot.busy = true;
            snapshot.turn_generation += 1;
            snapshot.capabilities.steer = true;
            snapshot.capabilities.queue = true;
        });
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text(text));
        drop(app.update(Message::ChatUi(Action::Submit(target, mode))));
        (app, card, target)
    }

    fn in_flight_prompt(app: &Cagents, card: CardId) -> (&str, PromptMode) {
        let pending = chat_runtime(app, card).commands.in_flight();
        match pending.and_then(|pending| pending.went.as_ref()) {
            Some(Command::Prompt { text, mode, .. }) => (text, *mode),
            other => panic!("expected a message on its way, not {other:?}"),
        }
    }

    /// Whether the queue's row says its message is on its way.
    fn queue_says_sending(app: &Cagents, card: CardId) -> bool {
        let (_, names) = view::tests::queue_shown(chat_runtime(app, card), 900.0);
        names
            .iter()
            .any(|name| name == "Sending…. On its way to the agent")
    }

    /// A message for the running turn or the queue shows as on its way at
    /// once. Refused, it goes back to the composer with the reason, and
    /// leaves nothing behind: once the turn is over, an ordinary message
    /// goes.
    #[test]
    fn a_refused_steer_or_queued_message_returns_and_holds_nothing_up() {
        for mode in [PromptMode::Steer, PromptMode::Queue] {
            let (mut app, card, target) = sending_mid_turn(mode, "And the docs");
            assert_eq!(in_flight_prompt(&app, card), ("And the docs", mode));
            assert!(chat_runtime(&app, card).composer.text().trim().is_empty());
            let text = visible_text(&app, card);
            assert!(text.iter().any(|line| line == "And the docs"), "{text:?}");
            assert!(queue_says_sending(&app, card));

            let id = chat_runtime(&app, card).commands.in_flight().unwrap().id;
            let error = "Codex RPC error: not now";
            drop(app.update(Message::ChatUi(Action::CommandFinished(
                target,
                id,
                Err(error.into()),
            ))));
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.composer.text().trim_end(), "And the docs");
            assert_eq!(runtime.error.as_deref(), Some(error));
            assert_eq!(runtime.commands.outgoing().count(), 0, "{mode:?}");
            assert!(runtime.commands.unconfirmed().is_empty(), "{mode:?}");

            publish(&mut app, card, |snapshot| snapshot.busy = false);
            let runtime = chat_runtime(&app, card);
            assert!(!runtime.turn_under_way(), "{mode:?}");
            assert_eq!(runtime.composer.text().trim_end(), "And the docs");
            drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
            assert_eq!(
                in_flight_prompt(&app, card),
                ("And the docs", PromptMode::Send)
            );
        }
    }

    /// One the provider never answered may still arrive, so it stays where
    /// it was going, not confirmed, and holds nothing else up. Sent again
    /// after its turn it goes as a message of its own, and refused then, it
    /// is not confirmed as before: the first may have arrived.
    #[test]
    fn an_unanswered_steer_or_queued_message_ends_sent_or_not_confirmed() {
        for (mode, sent) in [
            (PromptMode::Steer, true),
            (PromptMode::Steer, false),
            (PromptMode::Queue, true),
            (PromptMode::Queue, false),
        ] {
            let (mut app, card, target) = sending_mid_turn(mode, "And the docs");
            let key = chat_runtime(&app, card)
                .commands
                .in_flight()
                .unwrap()
                .delivery()
                .unwrap();
            settle(
                &mut app,
                card,
                Err(chat::failure::delivery::LOST_DELIVERY_OUTCOME.into()),
            );
            let runtime = chat_runtime(&app, card);
            assert!(runtime.composer.text().trim().is_empty(), "{mode:?}");
            assert_eq!(runtime.commands.unconfirmed().len(), 1, "{mode:?}");
            nobody_knows(&mut app, card);
            let text = visible_text(&app, card);
            assert!(
                text.iter().any(|line| line == view::UNCONFIRMED_LABEL),
                "{text:?}"
            );

            // The turn ends, and an ordinary message goes meanwhile.
            publish(&mut app, card, |snapshot| snapshot.busy = false);
            assert!(!chat_runtime(&app, card).turn_under_way(), "{mode:?}");
            app.chat_runtime_mut(target)
                .unwrap()
                .replace_draft(text_editor::Content::with_text("Something else"));
            drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
            assert_eq!(
                in_flight_prompt(&app, card),
                ("Something else", PromptMode::Send)
            );
            settle(&mut app, card, Ok(()));
            publish(&mut app, card, |snapshot| {
                snapshot.turn_generation += 1;
                snapshot.items.push(user_text("else", "Something else"));
            });
            assert_eq!(chat_runtime(&app, card).commands.unconfirmed().len(), 1);

            drop(app.update(Message::ChatUi(Action::RetryUnconfirmed(target, key))));
            assert_eq!(
                in_flight_prompt(&app, card),
                ("And the docs", PromptMode::Send)
            );
            let again = chat_runtime(&app, card).commands.in_flight().unwrap();
            let id = again.id;
            let answer = if sent {
                Ok(())
            } else {
                Err("Codex RPC error: not now".into())
            };
            drop(app.update(Message::ChatUi(Action::CommandFinished(target, id, answer))));
            let runtime = chat_runtime(&app, card);
            assert_eq!(
                runtime.commands.find_unconfirmed(key).is_some(),
                !sent,
                "{mode:?} {sent}"
            );
            assert!(runtime.commands.is_idle(), "{mode:?} {sent}");
            assert!(runtime.composer.text().trim().is_empty());
        }
    }

    /// An answer with changes to a plan goes ahead of a message not yet
    /// answered for, with files or without. The connection lost then, what
    /// was written comes back.
    #[test]
    fn plan_changes_that_went_ahead_come_back_when_the_connection_is_lost() {
        let changes = "Smaller steps";
        for command in [
            Command::Answer {
                request_id: "plan".into(),
                action: "deny".into(),
                answers: Vec::new(),
            },
            Command::RevisePlan {
                request_id: "plan".into(),
                text: changes.into(),
                attachments: vec![Attachment::file("sketch.png")],
            },
        ] {
            let (mut app, card, target) = sending_mid_turn(PromptMode::Steer, "And the docs");
            let runtime = app.chat_runtime_mut(target).unwrap();
            let snapshot = runtime.snapshot.clone();
            let mut pending = PendingCommand::new(u64::MAX, &command);
            pending.outgoing = Some(Outgoing::new(
                changes.to_owned(),
                Vec::new(),
                PromptMode::Send,
                &snapshot,
            ));
            runtime.commands.waiting.push_back((pending, command));
            assert!(runtime.commands.next(&snapshot, true).is_some());
            assert!(runtime.commands.ahead.is_some());
            let unsent = runtime.commands.abandon();
            assert!(
                unsent
                    .iter()
                    .any(|outgoing| outgoing.prompt.text() == changes),
                "{:?}",
                unsent
                    .iter()
                    .map(|outgoing| outgoing.prompt.text())
                    .collect::<Vec<_>>()
            );
            assert!(chat_runtime(&app, card).commands.is_idle());
        }
    }

    /// Stop goes at once while the provider has yet to say whether it took a
    /// message for its turn, and the conversation goes on updating. The late
    /// answer still settles the message: taken, it is let go of, and
    /// refused, it goes back to the composer.
    #[test]
    fn stop_goes_ahead_of_an_unanswered_message_for_its_turn() {
        for mode in [PromptMode::Steer, PromptMode::Queue] {
            for taken in [true, false] {
                let (mut app, card, target) = sending_mid_turn(mode, "And the docs");
                let message = chat_runtime(&app, card).commands.in_flight().unwrap().id;
                drop(app.update(Message::ChatUi(Action::Interrupt(target))));
                let commands = &chat_runtime(&app, card).commands;
                let stop = commands.ahead.as_ref().expect("the provider is told");
                assert_eq!(stop.repeat, Some(Command::Interrupt));
                assert!(commands.stopping());
                assert_eq!(commands.waiting(), 0);
                assert_eq!(in_flight_prompt(&app, card), ("And the docs", mode));
                let stop = stop.id;

                drop(app.update(Message::ChatUi(Action::CommandFinished(
                    target,
                    stop,
                    Ok(()),
                ))));
                publish(&mut app, card, |snapshot| {
                    snapshot.busy = false;
                    snapshot.items.push(user_text("u-0", "Fix the build"));
                });
                let runtime = chat_runtime(&app, card);
                assert!(!runtime.commands.stopping());
                assert!(runtime.snapshot.items.iter().any(|item| item.id == "u-0"));
                assert_eq!(in_flight_prompt(&app, card), ("And the docs", mode));
                assert!(queue_says_sending(&app, card));

                let (answer, back) = if taken {
                    (Action::CommandFinished(target, message, Ok(())), "")
                } else {
                    let error = "Codex RPC error: no active turn".into();
                    let refused = Action::CommandFinished(target, message, Err(error));
                    (refused, "And the docs")
                };
                drop(app.update(Message::ChatUi(answer)));
                let runtime = chat_runtime(&app, card);
                assert!(runtime.commands.is_idle(), "{mode:?} {taken}");
                assert!(runtime.commands.unconfirmed().is_empty());
                assert_eq!(runtime.composer.text().trim_end(), back);
            }
        }
    }

    /// What waits behind an unanswered message returns to the composer as
    /// Stop goes ahead of it: sent after Stop, it would set the agent
    /// working again. Only the answered Stop lets later messages go.
    #[test]
    fn stop_takes_back_what_waits_behind_an_unanswered_message() {
        let (mut app, card, target) = sending_mid_turn(PromptMode::Steer, "And the docs");
        let write = |app: &mut Cagents, text: &str| {
            app.chat_runtime_mut(target)
                .unwrap()
                .replace_draft(text_editor::Content::with_text(text));
            drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Steer))));
        };
        write(&mut app, "Then the tests");
        assert_eq!(chat_runtime(&app, card).commands.waiting(), 1);
        drop(app.update(Message::ChatUi(Action::Interrupt(target))));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.commands.waiting(), 0);
        assert_eq!(runtime.composer.text().trim_end(), "Then the tests");
        assert_eq!(
            in_flight_prompt(&app, card),
            ("And the docs", PromptMode::Steer)
        );

        write(&mut app, "Start over");
        settle(&mut app, card, Ok(()));
        let commands = &chat_runtime(&app, card).commands;
        assert!(commands.in_flight().is_none(), "Stop is still on its way");
        let stop = commands.ahead.as_ref().unwrap().id;
        publish(&mut app, card, |snapshot| snapshot.busy = false);
        drop(app.update(Message::ChatUi(Action::CommandFinished(
            target,
            stop,
            Ok(()),
        ))));
        assert_eq!(
            in_flight_prompt(&app, card),
            ("Start over", PromptMode::Send)
        );
    }

    /// Stop pressed before an unanswered message has its turn waits for that
    /// turn, and takes back what waits before it only as it goes: left there,
    /// it would set the agent working again once the turn was over.
    #[test]
    fn stop_that_had_to_wait_takes_back_what_it_then_goes_ahead_of() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        let target = sending(&mut app, card, "Fix the build");
        let message = chat_runtime(&app, card).commands.in_flight().unwrap().id;
        publish(&mut app, card, |snapshot| {
            snapshot.busy = true;
            snapshot.capabilities.steer = true;
        });
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text("And the docs"));
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Steer))));
        drop(app.update(Message::ChatUi(Action::Interrupt(target))));
        let commands = &chat_runtime(&app, card).commands;
        assert!(commands.ahead.is_none(), "there is no turn to stop yet");
        assert_eq!(commands.waiting(), 2);

        publish(&mut app, card, |snapshot| snapshot.turn_generation += 1);
        let runtime = chat_runtime(&app, card);
        let stop = runtime.commands.ahead.as_ref().expect("Stop goes").id;
        assert_eq!(runtime.commands.waiting(), 0);
        assert_eq!(runtime.composer.text().trim_end(), "And the docs");

        for id in [message, stop] {
            drop(app.update(Message::ChatUi(Action::CommandFinished(target, id, Ok(())))));
        }
        publish(&mut app, card, |snapshot| snapshot.busy = false);
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.is_idle(), "nothing starts the agent again");
        assert_eq!(runtime.composer.text().trim_end(), "And the docs");
    }

    /// The threads that send a message and the Stop right after it can run in
    /// either order. Stop still reaches the daemon second, and as soon as the
    /// message has: neither is ever answered here.
    #[test]
    fn stop_reaches_the_daemon_after_the_message_it_does_not_wait_for() {
        use crate::terminal_ipc::{ClientEnvelope, ClientRequest, FrameCodec, MAX_FRAME_BYTES};
        use iced::futures::StreamExt as _;

        for mode in [PromptMode::Steer, PromptMode::Queue] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat(&mut app, Some(KNOWN_THREAD));
            let _ = app.workspace.resize_viewport(1200.0);
            let target = chat_runtime(&app, card).target;
            publish(&mut app, card, |snapshot| {
                snapshot.busy = true;
                snapshot.turn_generation += 1;
                snapshot.capabilities.steer = true;
                snapshot.capabilities.queue = true;
            });
            let runtime = app.chat_runtime_mut(target).unwrap();
            runtime.show(true);
            let (handle, mut daemon) = ClientHandle::fixture_with_peer(
                runtime.session.clone(),
                runtime.snapshot.as_ref().clone(),
            );
            runtime.connection = Connection::Live(Arc::new(handle));
            runtime.replace_draft(text_editor::Content::with_text("And the docs"));
            let message = app.update(Message::ChatUi(Action::Submit(target, mode)));
            let stop = app.update(Message::ChatUi(Action::Interrupt(target)));

            let threads = tokio::runtime::Runtime::new().unwrap();
            let run = |task: Task<Message>| {
                let mut actions = iced::runtime::task::into_stream(task).expect("a task to send");
                threads.block_on(async {
                    let sent = async { while actions.next().await.is_some() {} };
                    let _ = tokio::time::timeout(Duration::from_millis(200), sent).await;
                });
            };
            let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
            let mut read = |wait| {
                daemon.set_read_timeout(Some(wait)).unwrap();
                match codec.read::<ClientEnvelope>(&mut daemon) {
                    Ok(Some(ClientEnvelope {
                        request:
                            ClientRequest::ChatCommand { command, .. }
                            | ClientRequest::ChatDeliver { command, .. },
                        ..
                    })) => Some(command),
                    _ => None,
                }
            };

            run(stop);
            assert_eq!(read(Duration::from_millis(1)), None, "{mode:?}");
            run(message);
            let given = read(Duration::from_secs(10));
            assert!(
                matches!(&given, Some(Command::Prompt { mode: sent, .. }) if *sent == mode),
                "{given:?}"
            );
            assert_eq!(read(Duration::from_secs(10)), Some(Command::Interrupt));
            // Neither thread is left to wait for its answer.
            threads.shutdown_background();
        }
    }

    /// A request that the agent cancel a run it scheduled is taken back with
    /// everything else Stop goes ahead of. The run's row offers Stop again
    /// rather than say it is stopping, and the composer says what happened.
    #[test]
    fn stop_says_a_scheduled_run_it_kept_from_being_cancelled_is_still_on() {
        let (mut app, card, target) = sending_mid_turn(PromptMode::Steer, "And the docs");
        publish(&mut app, card, |snapshot| {
            snapshot.schedule.jobs = vec![chat::ScheduledJob {
                id: "4cdd16d5".into(),
                cron: "*/10 * * * *".into(),
                recurring: true,
                ..Default::default()
            }];
        });
        drop(app.update(Message::ChatUi(Action::StopScheduled(
            target,
            view::ScheduleStop::All,
        ))));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.schedule_stops.len(), 1);
        assert_eq!(runtime.commands.waiting(), 1);

        drop(app.update(Message::ChatUi(Action::Interrupt(target))));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.stopping());
        assert_eq!(runtime.commands.waiting(), 0);
        assert!(runtime.schedule_stops.is_empty());
        let note = runtime.composer_note().expect("it says so");
        assert!(note.ends_with("It's still scheduled."), "{note}");
    }

    /// Held follow-ups on their way to the provider are not the reader's to
    /// write again while it may be taking them.
    #[test]
    fn followups_being_sent_are_not_taken_back() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        let target = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        for (id, text) in [(1, "Sent already"), (2, "Still held")] {
            runtime
                .followups
                .push(Followup::new(id, text.into(), Vec::new(), None));
        }
        let command = Command::Prompt {
            text: "Sent already".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        };
        let snapshot = runtime.snapshot.clone();
        let message = Outgoing::new(
            "Sent already".into(),
            Vec::new(),
            PromptMode::Send,
            &snapshot,
        );
        let mut pending = PendingCommand::new(7, &command);
        pending.carry_followups(vec![1], message);
        assert!(runtime.commands.push(pending, command, &snapshot).is_some());

        runtime.take_back_lined_up(Vec::new());
        assert_eq!(runtime.composer.text().trim_end(), "Still held");
        let held: Vec<_> = runtime.followups.iter().map(|held| held.id).collect();
        assert_eq!(held, [1]);
    }

    /// A message that starts a turn can be unanswered well into it, as Oh My
    /// Pi's can. An approval and Stop wait only until that turn has begun,
    /// and go one after the other, in the order given. What Stop goes ahead of
    /// and would set the agent working again doesn't go after it.
    #[test]
    fn an_answer_and_stop_go_once_the_unanswered_message_has_its_turn() {
        let mut commands = Commands::default();
        let mut snapshot = Snapshot::default();
        let send = Command::Prompt {
            text: "Fix the build".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        };
        let mut pending = PendingCommand::new(1, &send);
        pending.outgoing = Some(Outgoing::new(
            "Fix the build".into(),
            Vec::new(),
            PromptMode::Send,
            &snapshot,
        ));
        assert_eq!(commands.push(pending, send, &snapshot).unwrap().id, 1);
        let model = Command::SetModel {
            model: "other".into(),
            reasoning: None,
        };
        let answer = Command::Answer {
            request_id: "run-tests".into(),
            action: "allow".into(),
            answers: Vec::new(),
        };
        for (id, command) in [
            (2, model),
            (3, answer),
            (4, Command::SendQueuedNow),
            (5, Command::Interrupt),
        ] {
            let pending = PendingCommand::new(id, &command);
            assert!(commands.push(pending, command, &snapshot).is_none());
        }

        snapshot.generation += 1;
        snapshot.busy = true;
        assert!(commands.next(&snapshot, true).is_none(), "no turn yet");
        snapshot.turn_generation += 1;
        for id in [3, 5] {
            assert_eq!(commands.next(&snapshot, true).unwrap().id, id);
            assert!(commands.next(&snapshot, true).is_none());
            assert_eq!(commands.in_flight().unwrap().id, 1);
            assert_eq!(commands.finish(id).unwrap().id, id);
        }
        assert!(commands.next(&snapshot, true).is_none(), "the model waits");
        assert_eq!(commands.newest_mut().unwrap().id, 2);
        assert_eq!(commands.finish(1).unwrap().id, 1);
        assert_eq!(commands.next(&snapshot, true).unwrap().id, 2);
        assert_eq!(commands.waiting(), 0);
    }

    /// An ACP agent's adapter holds a message written mid-turn itself, so
    /// it goes to the provider rather than waiting in the window, where the
    /// courier and every other window can see it.
    #[test]
    fn an_acp_agent_takes_a_message_written_mid_turn_into_its_own_queue() {
        for provider in [Provider::Antigravity, Provider::Muse] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat(&mut app, Some(KNOWN_THREAD));
            let target = chat_runtime(&app, card).target;
            let runtime = app.chat_runtime_mut(target).unwrap();
            runtime.session.launch.provider = provider;
            let snapshot = Arc::make_mut(&mut runtime.snapshot);
            snapshot.busy = true;
            snapshot.capabilities.queue = true;
            snapshot.capabilities.queue_remove = true;
            runtime.replace_draft(text_editor::Content::with_text("Then run the tests"));
            drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Queue)));
            let runtime = chat_runtime(&app, card);
            assert!(runtime.followups.is_empty(), "{provider:?}");
            let sent = runtime.commands.in_flight().expect("sent to the provider");
            assert!(
                matches!(
                    &sent.went,
                    Some(Command::Prompt { text, mode: PromptMode::Queue, .. })
                        if text == "Then run the tests"
                ),
                "{provider:?}: {:?}",
                sent.went
            );
        }
    }

    /// Commands given while one is on its way wait behind it in order and
    /// go one at a time; a repeat of one still waiting is not sent twice.
    #[test]
    fn commands_wait_their_turn_in_order() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        let target = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        let mut snapshot = (*runtime.snapshot).clone();
        snapshot.generation += 1;
        snapshot.models = vec![
            chat::Model {
                id: "gpt-a".into(),
                label: "gpt-a".into(),
                reasoning: vec!["low".into(), "high".into()],
            },
            chat::Model {
                id: "gpt-b".into(),
                label: "gpt-b".into(),
                reasoning: vec!["low".into(), "high".into()],
            },
        ];
        snapshot.selected_model = Some("gpt-a".into());
        snapshot.reasoning = Some("low".into());
        show_chat_snapshot_for_test(&mut app, card, snapshot);
        sending(&mut app, card, "Start here");
        drop(app.update(Message::ChatUi(Action::Model(target, "gpt-b".into()))));
        drop(app.update(Message::ChatUi(Action::Model(target, "gpt-b".into()))));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.commands.waiting(), 1, "the repeat is dropped");
        // The choice reads as made at once, keeping the effort it had.
        assert_eq!(
            runtime.chosen_model(),
            ChosenModel {
                id: Some("gpt-b"),
                reasoning: Some("low"),
            }
        );
        let first = runtime.commands.in_flight().unwrap().id;
        settle(&mut app, card, Ok(()));
        let runtime = chat_runtime(&app, card);
        let second = runtime.commands.in_flight().unwrap();
        assert_ne!(second.id, first);
        assert!(matches!(second.choice, Some(Choice::Model { .. })));
        assert_eq!(runtime.commands.waiting(), 0);

        // Refused, the choice is undone: the conversation's own model reads
        // as chosen again.
        settle(&mut app, card, Err("Model is not advertised".into()));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.is_idle());
        assert_eq!(runtime.chosen_model().id, Some("gpt-a"));
    }

    /// A message refused withdraws those waiting behind it, which would
    /// otherwise reach the provider out of order; they come back together.
    #[test]
    fn a_refused_message_brings_back_those_behind_it() {
        let mut commands = Commands::default();
        let snapshot = Snapshot::default();
        let message = |id, text: &str| {
            let command = Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode: PromptMode::Queue,
            };
            let mut pending = PendingCommand::new(id, &command);
            pending.outgoing = Some(Outgoing::new(
                text.into(),
                Vec::new(),
                PromptMode::Queue,
                &snapshot,
            ));
            (pending, command)
        };
        let (pending, command) = message(1, "one");
        assert!(commands.push(pending, command, &snapshot).is_some());
        let refresh = Command::RefreshPermissions;
        assert!(
            commands
                .push(PendingCommand::new(2, &refresh), refresh.clone(), &snapshot)
                .is_none()
        );
        let (pending, command) = message(3, "three");
        assert!(commands.push(pending, command, &snapshot).is_none());
        assert!(commands.repeats(&refresh));
        let refused = commands.finish(1).unwrap();
        let withdrawn = commands.withdraw_messages();
        assert_eq!(refused.outgoing.unwrap().prompt.text(), "one");
        assert_eq!(
            withdrawn
                .iter()
                .map(|outgoing| outgoing.prompt.text())
                .collect::<Vec<_>>(),
            ["three"]
        );
        assert_eq!(
            commands.next(&snapshot, true).map(|dispatch| dispatch.id),
            Some(2)
        );
    }

    /// Enter, where it sends, still sends while a command is on its way: a
    /// message waits behind it rather than breaking the draft's line.
    #[test]
    fn enter_sends_rather_than_breaking_the_line_while_a_command_is_on_its_way() {
        use keyboard::key::Named;
        let renderer = crate::app::tests::headless_renderer();
        for (enter_sends, modifiers) in [
            (true, keyboard::Modifiers::empty()),
            (false, keyboard::Modifiers::COMMAND),
        ] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            app.settings.chat_enter_sends = enter_sends;
            let card = live_chat(&mut app, Some(KNOWN_THREAD));
            let target = sending(&mut app, card, "Look at the logs");
            app.chat_runtime_mut(target)
                .unwrap()
                .replace_draft(text_editor::Content::with_text("Then fix them"));
            assert!(!chat_runtime(&app, card).commands.is_idle());
            let messages = composer_key_messages(
                &app,
                card,
                760.0,
                permission_key(Named::Enter, modifiers),
                &renderer,
            );
            assert!(
                matches!(
                    messages.as_slice(),
                    [Message::ChatUi(Action::Submit(
                        _,
                        PromptMode::Steer | PromptMode::Queue
                    ))]
                ),
                "enter_sends {enter_sends}: {messages:?}"
            );
            for message in messages {
                drop(app.update(message));
            }
            let runtime = chat_runtime(&app, card);
            assert!(
                !runtime.composer.text().contains("Then fix them\n"),
                "{:?}",
                runtime.composer.text()
            );
        }
    }

    /// Publishes the conversation's next report, as `change` has it, and
    /// lets the window hear of it.
    fn publish(app: &mut Cagents, card: CardId, change: impl FnOnce(&mut Snapshot)) {
        let runtime = chat_runtime(app, card);
        let target = runtime.target;
        let mut snapshot = (*runtime.snapshot).clone();
        snapshot.generation += 1;
        change(&mut snapshot);
        show_chat_snapshot_for_test(app, card, snapshot);
        drop(app.update(Message::ChatUi(Action::Wake(target, Wake::Changed))));
        if let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) {
            preparation::drain_fixture(runtime);
        }
    }

    /// The provider takes a message, then fails to start its turn: Codex
    /// refusing `turn/start` goes idle with an error and nothing more. The
    /// message comes back to the composer ahead of what was written since,
    /// rather than reading as sending for good with the composer steering a
    /// turn that never began.
    #[test]
    fn a_message_whose_turn_fails_to_begin_returns_to_the_composer() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        let target = sending(&mut app, card, "Fix the build");
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text("and the tests"));
        settle(&mut app, card, Ok(()));
        publish(&mut app, card, |snapshot| {
            snapshot.busy = true;
            snapshot.detail = "Waiting for provider turn".into();
        });
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.commands.outgoing().count(), 1, "still on its way");
        assert!(runtime.composer.text().trim_end() == "and the tests");
        publish(&mut app, card, |snapshot| {
            snapshot.busy = false;
            snapshot.detail = "Turn failed".into();
            snapshot.error = Some("Codex RPC error: the thread is closed".into());
        });
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.commands.outgoing().count(), 0);
        assert!(!runtime.turn_under_way());
        assert_eq!(
            runtime.composer.text().trim_end(),
            "Fix the build\nand the tests"
        );
        assert!(
            runtime
                .reported_errors()
                .any(|error| error.contains("the thread is closed"))
        );
        let text = visible_text(&app, card);
        assert!(!text.iter().any(|line| line == "Sending…"), "{text:?}");

        // A provider that only goes idle, having started the turn, has
        // taken the message.
        let target = sending(&mut app, card, "Fix the build");
        settle(&mut app, card, Ok(()));
        publish(&mut app, card, |snapshot| {
            snapshot.busy = true;
            snapshot.turn_generation += 1;
        });
        publish(&mut app, card, |snapshot| {
            snapshot.busy = false;
            snapshot.error = Some("Codex RPC error: rate limited".into());
        });
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert_eq!(runtime.commands.outgoing().count(), 0);
        assert!(
            runtime.composer.text().trim_end().is_empty(),
            "{:?}",
            runtime.composer.text()
        );
    }

    /// The newest message at hand can change with none arriving: as sending
    /// takes a reader amid earlier history to the end, as one at the end
    /// goes to earlier history, or as a chat that sent what it held while
    /// hidden is shown. The provider can still fail to begin the turn, and
    /// the message comes back then too, even one that repeats the message
    /// brought to hand.
    #[test]
    fn a_message_whose_turn_fails_to_begin_returns_wherever_the_reader_was() {
        #[derive(Debug)]
        enum Way {
            ToTheEnd,
            ToEarlierHistory,
            ToEarlierMessages,
            Shown,
        }
        let end = |snapshot: &mut Snapshot| {
            snapshot.has_later = false;
            snapshot.items = vec![user_text("recent", "Fix the build")];
        };
        let earlier = |snapshot: &mut Snapshot| {
            snapshot.has_later = true;
            snapshot.items = vec![user_text("old", "Fix the build")];
        };
        for way in [
            Way::ToTheEnd,
            Way::ToEarlierHistory,
            Way::ToEarlierMessages,
            Way::Shown,
        ] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat(&mut app, Some(KNOWN_THREAD));
            publish(&mut app, card, |snapshot| match way {
                Way::ToTheEnd => earlier(snapshot),
                Way::ToEarlierHistory => end(snapshot),
                Way::ToEarlierMessages => snapshot.has_earlier = true,
                Way::Shown => {
                    end(snapshot);
                    snapshot.busy = true;
                    snapshot.turn_generation += 1;
                    snapshot.capabilities.queue = false;
                }
            });
            if matches!(way, Way::Shown) {
                let runtime = chat_runtime_mut(&mut app, card);
                let (target, handle) = (runtime.target, runtime.handle().unwrap().clone());
                runtime.replace_draft(text_editor::Content::with_text("Fix the build"));
                drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Queue))));
                let runtime = chat_runtime_mut(&mut app, card);
                assert_eq!(runtime.followups.len(), 1);
                runtime.set_visible(false).unwrap();
                super::super::tests::publish(&mut app, target, &handle, |snapshot| {
                    snapshot.busy = false;
                });
                assert!(chat_runtime(&app, card).presentation_evicted);
                drop(app.dispatch_queued(target));
            } else {
                sending(&mut app, card, "Fix the build");
            }
            settle(&mut app, card, Ok(()));
            publish(&mut app, card, |snapshot| {
                snapshot.busy = true;
                match way {
                    Way::ToEarlierHistory => earlier(snapshot),
                    _ => end(snapshot),
                }
            });
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.commands.outgoing().count(), 1, "{way:?}");
            assert!(runtime.composer.text().trim().is_empty(), "{way:?}");
            publish(&mut app, card, |snapshot| {
                snapshot.busy = false;
                snapshot.error = Some("Codex RPC error: the thread is closed".into());
            });
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.commands.outgoing().count(), 0, "{way:?}");
            assert_eq!(
                runtime.composer.text().trim_end(),
                "Fix the build",
                "{way:?}"
            );
        }
    }

    /// A message steered in from amid earlier history joins the turn under
    /// way, so none begins to tell it by. The end shows it by its text, also
    /// with a picture listed after it, and not by another message there.
    #[test]
    fn a_message_steered_from_earlier_history_is_told_by_its_text() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        publish(&mut app, card, |snapshot| {
            snapshot.busy = true;
            snapshot.turn_generation += 1;
            snapshot.capabilities.steer = true;
            snapshot.has_later = true;
            snapshot.items = vec![user_text("old", "Look at the logs")];
        });
        let runtime = chat_runtime_mut(&mut app, card);
        let target = runtime.target;
        runtime.replace_draft(text_editor::Content::with_text("Then fix them"));
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Steer))));
        settle(&mut app, card, Ok(()));
        publish(&mut app, card, |snapshot| {
            snapshot.has_later = false;
            snapshot.items = vec![user_text("recent", "And the tests")];
        });
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.commands.outgoing().count(), 1, "still on its way");
        publish(&mut app, card, |snapshot| {
            let mut picture = (*user_text("steer-picture", "")).clone();
            picture.content = ItemContent::Image {
                path: "shots/logs.png".into(),
                description: String::new(),
                reference: None,
                steered: true,
            };
            snapshot
                .items
                .extend([user_text("steer", "Then fix them"), Arc::new(picture)]);
        });
        assert_eq!(chat_runtime(&app, card).commands.outgoing().count(), 0);
    }

    /// Sent again after failing, a message can fail the same way, with the
    /// error it failed with before and no report of the conversation working
    /// in between. Once its turn has had time to begin, that error is its
    /// own. A conversation idle with no error and no turn has nothing more
    /// to show, and what waited for the turn goes on.
    #[test]
    fn a_message_whose_turn_never_comes_is_not_waited_for_for_good() {
        const CLOSED: &str = "Codex RPC error: the thread is closed";
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        publish(&mut app, card, |snapshot| {
            snapshot.capabilities.steer = true;
            snapshot.error = Some(CLOSED.into());
        });
        let target = sending(&mut app, card, "Fix the build");
        settle(&mut app, card, Ok(()));
        publish(&mut app, card, |snapshot| snapshot.busy = false);
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.commands.outgoing().count(), 1, "a report may lag");
        assert!(!runtime.turn_running(), "no turn to steer or stop yet");
        app.chat_runtime_mut(target)
            .unwrap()
            .commands
            .age(TURN_PATIENCE);
        drop(app.update(Message::ChatUi(Action::CommandsDue(target))));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.commands.outgoing().count(), 0);
        assert_eq!(runtime.composer.text().trim_end(), "Fix the build");

        publish(&mut app, card, |snapshot| snapshot.error = None);
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text(""));
        sending(&mut app, card, "Fix the build");
        settle(&mut app, card, Ok(()));
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text("and the tests"));
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Steer))));
        publish(&mut app, card, |snapshot| snapshot.busy = false);
        assert_eq!(chat_runtime(&app, card).commands.waiting(), 1, "held");
        app.chat_runtime_mut(target)
            .unwrap()
            .commands
            .age(TURN_PATIENCE);
        drop(app.update(Message::ChatUi(Action::CommandsDue(target))));
        let runtime = chat_runtime(&app, card);
        let in_flight = runtime.commands.in_flight().expect("released");
        let outgoing = in_flight.outgoing.as_ref().unwrap();
        assert_eq!(outgoing.prompt.text(), "and the tests");
        assert_eq!(outgoing.mode, PromptMode::Send);
        assert!(runtime.composer.text().trim().is_empty());
    }

    /// A message written while the one before it is still on its way acts
    /// on the turn that one starts. It waits until the provider shows the
    /// turn has begun, since Codex refuses to steer a turn it has not
    /// started; once it has, the message steers it. Should the turn come and
    /// go first, the message is sent as one of its own.
    #[test]
    fn a_message_written_while_one_is_sending_waits_for_its_turn() {
        for turn_over in [false, true] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat(&mut app, Some(KNOWN_THREAD));
            let target = chat_runtime(&app, card).target;
            publish(&mut app, card, |snapshot| {
                snapshot.capabilities.steer = true;
            });
            sending(&mut app, card, "Look at the logs");
            app.chat_runtime_mut(target)
                .unwrap()
                .replace_draft(text_editor::Content::with_text("Then fix them"));
            drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Steer))));
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.commands.waiting(), 1);
            assert!(runtime.composer.text().trim().is_empty());

            settle(&mut app, card, Ok(()));
            // Accepted, the first has yet to start its turn: the daemon
            // reads as working, but the provider has no turn to steer.
            publish(&mut app, card, |snapshot| snapshot.busy = true);
            let runtime = chat_runtime(&app, card);
            assert!(runtime.commands.in_flight().is_none(), "held for the turn");
            assert_eq!(runtime.commands.waiting(), 1);
            assert!(!runtime.commands.is_idle());

            publish(&mut app, card, |snapshot| {
                snapshot.turn_generation += 1;
                snapshot.busy = !turn_over;
                snapshot.items.push(user_text("u-logs", "Look at the logs"));
            });
            let runtime = chat_runtime(&app, card);
            let in_flight = runtime.commands.in_flight().expect("released");
            let outgoing = in_flight.outgoing.as_ref().unwrap();
            assert_eq!(outgoing.prompt.text(), "Then fix them");
            assert_eq!(
                outgoing.mode,
                if turn_over {
                    PromptMode::Send
                } else {
                    PromptMode::Steer
                },
                "turn over {turn_over}"
            );
            assert_eq!(runtime.commands.waiting(), 0);
            if turn_over {
                continue;
            }
            // Steered in, it has had its place once that turn is over, even
            // from a provider that never shows it.
            settle(&mut app, card, Ok(()));
            assert_eq!(chat_runtime(&app, card).commands.outgoing().count(), 1);
            publish(&mut app, card, |snapshot| snapshot.busy = false);
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.commands.outgoing().count(), 0);
            assert!(runtime.commands.is_idle());
        }
    }

    /// A conversation working while the provider has a message whose turn
    /// has yet to begin, with `lined_up` written behind it in order: a
    /// message to steer that turn, which waits for it, and one to queue,
    /// held here since the provider keeps no queue.
    fn waiting_for_its_turn(lined_up: [(&str, PromptMode); 2]) -> (Cagents, CardId, Target) {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        let target = chat_runtime(&app, card).target;
        publish(&mut app, card, |snapshot| {
            snapshot.capabilities.steer = true;
            snapshot.capabilities.queue = false;
        });
        sending(&mut app, card, "Look at the logs");
        settle(&mut app, card, Ok(()));
        publish(&mut app, card, |snapshot| snapshot.busy = true);
        for (text, mode) in lined_up {
            app.chat_runtime_mut(target)
                .unwrap()
                .replace_draft(text_editor::Content::with_text(text));
            drop(app.update(Message::ChatUi(Action::Submit(target, mode))));
        }
        let runtime = chat_runtime(&app, card);
        assert!(!runtime.turn_running(), "no turn to steer yet");
        assert_eq!(runtime.commands.waiting(), 1);
        assert_eq!(runtime.followups.len(), 1, "held for the next turn");
        (app, card, target)
    }

    /// Stop is offered whenever the conversation works, also while it waits
    /// for a message's turn to begin, which can be slow or never come.
    /// Pressed then, it goes to the provider at once, which holds it until
    /// the turn has begun, and takes back into the composer what was lined
    /// up behind that turn, in the order written: a message not yet sent,
    /// and the held follow-up, which would otherwise go as a turn of its
    /// own. The message the provider has stays where it is: the turn it
    /// begins shows it, stopped, so it is neither written twice nor sent
    /// again by accident. Nothing reads as refused.
    #[test]
    fn stop_before_the_turn_begins_takes_back_what_was_lined_up_behind_it() {
        let steer = ("Then fix them", PromptMode::Steer);
        let queue = ("And add a test", PromptMode::Queue);
        for (lined_up, returned) in [
            ([steer, queue], "Then fix them\nAnd add a test"),
            ([queue, steer], "And add a test\nThen fix them"),
        ] {
            let (mut app, card, target) = waiting_for_its_turn(lined_up);
            drop(app.update(Message::ChatUi(Action::Interrupt(target))));
            let runtime = chat_runtime(&app, card);
            let stop = runtime.commands.in_flight().expect("the provider is told");
            assert_eq!(stop.repeat, Some(Command::Interrupt));
            assert_eq!(runtime.commands.waiting(), 0);
            let shown: Vec<_> = runtime
                .commands
                .outgoing()
                .map(|outgoing| outgoing.prompt.text().to_owned())
                .collect();
            assert_eq!(shown, ["Look at the logs"], "the provider has it");
            assert_eq!(runtime.composer.text().trim_end(), returned);
            assert!(runtime.followups.is_empty());
            assert!(runtime.error.is_none());

            // The turn begins and is stopped, showing the message; nothing
            // lined up behind it goes in its place.
            settle(&mut app, card, Ok(()));
            publish(&mut app, card, |snapshot| {
                snapshot.turn_generation += 1;
                snapshot.items.push(user_text("u-logs", "Look at the logs"));
            });
            publish(&mut app, card, |snapshot| snapshot.busy = false);
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.commands.outgoing().count(), 0);
            assert!(runtime.commands.is_idle());
            assert!(runtime.followups.is_empty());
            assert_eq!(runtime.composer.text().trim_end(), returned);
        }
    }

    /// A conversation at work, whose provider keeps no queue, with `held`
    /// written here for its next turn.
    fn holding_for_the_next_turn(held: &[&str]) -> (Cagents, CardId, Target) {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        let target = chat_runtime(&app, card).target;
        publish(&mut app, card, |snapshot| {
            snapshot.capabilities.queue = false;
            snapshot.busy = true;
            snapshot.turn_generation += 1;
        });
        for text in held {
            write_for_the_next_turn(&mut app, target, text);
        }
        assert_eq!(chat_runtime(&app, card).followups.len(), held.len());
        assert!(chat_runtime(&app, card).turn_running());
        (app, card, target)
    }

    fn write_for_the_next_turn(app: &mut Cagents, target: Target, text: &str) {
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text(text));
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Queue))));
    }

    /// The turn comes to rest, stopped by someone or on its own.
    fn end_turn(app: &mut Cagents, card: CardId, detail: &str) {
        publish(app, card, |snapshot| {
            snapshot.busy = false;
            snapshot.detail = detail.into();
        });
    }

    /// The prompt on its way to the provider, if one is.
    fn going(runtime: &Runtime) -> Option<&str> {
        match &runtime.commands.in_flight()?.went {
            Some(Command::Prompt { text, .. }) => Some(text),
            _ => None,
        }
    }

    const GOAL: &str = "/goal resume";

    /// [`holding_for_the_next_turn`] with a provider that has `/goal`.
    fn holding_a_goal(held: &[&str]) -> (Cagents, CardId) {
        let (mut app, card, _) = holding_for_the_next_turn(held);
        publish(&mut app, card, |snapshot| {
            snapshot.commands = vec![chat::SlashCommand {
                name: "goal".into(),
                description: String::new(),
            }];
        });
        (app, card)
    }

    fn held_texts(app: &Cagents, card: CardId) -> Vec<&str> {
        chat_runtime(app, card)
            .followups
            .iter()
            .map(|followup| followup.text.as_str())
            .collect()
    }

    /// Joined with what was written around it, a command would take that for
    /// its arguments or be read as words.
    #[test]
    fn a_held_command_goes_by_itself_in_its_turn() {
        let (mut app, card) = holding_a_goal(&[
            "Check the logs",
            "and the build",
            GOAL,
            "also run the tests",
        ]);
        end_turn(&mut app, card, "Ready");
        let turns = [
            ("Check the logs\nand the build", 2),
            (GOAL, 1),
            ("also run the tests", 0),
        ];
        for (sent, left) in turns {
            assert_eq!(going(chat_runtime(&app, card)), Some(sent));
            settle(&mut app, card, Ok(()));
            assert_eq!(held_texts(&app, card).len(), left);
            let row = user_text(&format!("u-{left}"), sent);
            // Codex shows a command it took before it starts the turn.
            if sent == GOAL {
                let row = row.clone();
                publish(&mut app, card, |snapshot| snapshot.items.push(row));
                let runtime = chat_runtime(&app, card);
                assert_eq!(runtime.commands.outgoing().count(), 0, "it is shown");
                assert!(runtime.commands.in_flight().is_none(), "its turn is next");
            }
            publish(&mut app, card, |snapshot| {
                snapshot.busy = true;
                snapshot.turn_generation += 1;
                if sent != GOAL {
                    snapshot.items.push(row);
                }
            });
            assert!(chat_runtime(&app, card).commands.in_flight().is_none());
            end_turn(&mut app, card, "Ready");
        }
        assert!(chat_runtime(&app, card).commands.is_idle());
        assert!(chat_runtime(&app, card).composer.text().trim().is_empty());
    }

    /// `/goal pause` starts no turn. What waits behind it goes all the same.
    #[test]
    fn what_waits_behind_a_command_without_a_turn_goes_in_the_end() {
        let (mut app, card) = holding_a_goal(&["/goal pause", "also run the tests"]);
        let target = chat_runtime(&app, card).target;
        end_turn(&mut app, card, "Ready");
        assert_eq!(going(chat_runtime(&app, card)), Some("/goal pause"));
        settle(&mut app, card, Ok(()));
        publish(&mut app, card, |snapshot| {
            snapshot.items.push(user_text("u-goal", "/goal pause"));
        });
        assert!(chat_runtime(&app, card).commands.in_flight().is_none());
        app.chat_runtime_mut(target)
            .unwrap()
            .commands
            .age(TURN_PATIENCE);
        drop(app.update(Message::ChatUi(Action::DispatchQueued(target))));
        assert_eq!(going(chat_runtime(&app, card)), Some("also run the tests"));
    }

    /// A goal can begin its next turn as what was held goes, which the provider
    /// then refuses. It waits that turn out, also while this window has yet to
    /// see it, and goes once.
    #[test]
    fn what_is_held_waits_out_a_turn_it_met_and_goes_once() {
        const SENT: &str = "Check the logs\nand the build";
        let held = ["Check the logs", "and the build"];
        let (mut app, card) = holding_a_goal(&held);
        end_turn(&mut app, card, "Ready");
        assert_eq!(going(chat_runtime(&app, card)), Some(SENT));
        settle(
            &mut app,
            card,
            Err(chat::failure::delivery::TURN_BEGAN.into()),
        );
        publish(&mut app, card, |_| {});
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.is_idle(), "it doesn't ask again at once");
        assert!(!runtime.followups_wait_for_reader());
        assert!(runtime.composer.text().trim().is_empty());
        assert!(runtime.error.is_none() && runtime.failures.is_empty());
        assert_eq!(held_texts(&app, card), held);

        publish(&mut app, card, |snapshot| {
            snapshot.busy = true;
            snapshot.turn_generation += 1;
        });
        assert!(chat_runtime(&app, card).commands.is_idle());
        end_turn(&mut app, card, "Ready");
        assert_eq!(going(chat_runtime(&app, card)), Some(SENT));
        settle(&mut app, card, Ok(()));
        assert!(held_texts(&app, card).is_empty());
        publish(&mut app, card, |snapshot| {
            snapshot.busy = true;
            snapshot.turn_generation += 1;
            snapshot.items.push(user_text("u-logs", SENT));
        });
        end_turn(&mut app, card, "Ready");
        assert!(chat_runtime(&app, card).commands.is_idle(), "it went once");
    }

    /// The update stopped the turn before what it held, which goes on. The
    /// turn that the first of it starts is the reader's to stop, wherever.
    #[test]
    fn a_stop_elsewhere_after_an_update_leaves_the_rest_to_the_reader() {
        let (mut app, card) = holding_a_goal(&[GOAL, "also run the tests"]);
        let target = chat_runtime(&app, card).target;
        for followup in &mut app.chat_runtime_mut(target).unwrap().followups {
            followup.held_for_update = true;
        }
        end_turn(&mut app, card, chat::TURN_INTERRUPTED);
        assert_eq!(going(chat_runtime(&app, card)), Some(GOAL));
        settle(&mut app, card, Ok(()));
        publish(&mut app, card, |snapshot| {
            snapshot.items.push(user_text("u-goal", GOAL));
        });
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.is_idle());
        assert!(!runtime.followups_wait_for_reader(), "nobody stopped it");

        publish(&mut app, card, |snapshot| {
            snapshot.busy = true;
            snapshot.turn_generation += 1;
            snapshot.detail = "Working".into();
        });
        end_turn(&mut app, card, chat::TURN_INTERRUPTED);
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.is_idle(), "nothing goes by itself");
        assert!(runtime.followups_wait_for_reader());
        assert_eq!(held_texts(&app, card), ["also run the tests"]);
    }

    /// The composer would make one message of a refused command and what
    /// waits behind it, and so another command.
    #[test]
    fn a_refused_held_command_keeps_what_waits_behind_it_apart() {
        let (mut app, card) = holding_a_goal(&[GOAL, "also run the tests"]);
        end_turn(&mut app, card, "Ready");
        assert_eq!(going(chat_runtime(&app, card)), Some(GOAL));
        settle(&mut app, card, Err("No goal is set.".into()));
        // Nothing goes until the reader says so.
        publish(&mut app, card, |_| {});
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.is_idle());
        assert!(runtime.followups_wait_for_reader());
        assert!(runtime.composer.text().trim().is_empty());
        assert_eq!(held_texts(&app, card), [GOAL, "also run the tests"]);
    }
    /// Stop means nothing written before it starts work: what the window
    /// held for the next turn comes back above the draft, with its files, in
    /// the order written, and the end of the turn sends none of it.
    #[test]
    fn stop_returns_what_the_window_holds_and_sends_none_of_it() {
        let (mut app, card, target) = holding_for_the_next_turn(&["Then fix them"]);
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.attach([PathBuf::from("trace.png")]);
        write_for_the_next_turn(&mut app, target, "And add a test");
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.replace_draft(text_editor::Content::with_text("typed since"));
        drop(app.update(Message::ChatUi(Action::Interrupt(target))));
        let returned = "Then fix them\n\nAnd add a test\n\ntyped since";
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.composer.text().trim_end(), returned);
        assert_eq!(runtime.attachments.len(), 1);
        assert!(runtime.followups.is_empty());
        settle(&mut app, card, Ok(()));
        end_turn(&mut app, card, chat::TURN_INTERRUPTED);
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.is_idle(), "nothing goes by itself");
        assert_eq!(runtime.composer.text().trim_end(), returned);
    }

    /// Stop says what was on screen only where the turn shown there is all
    /// there is to stop. After a message of the reader's, such as one sent
    /// now, it stops the turn that message starts as well.
    #[test]
    fn stop_names_the_turn_on_screen_unless_a_message_follows_it() {
        let saw = |app: &mut Cagents, card, target| {
            drop(app.update(Message::ChatUi(Action::Interrupt(target))));
            let commands = &chat_runtime(app, card).commands;
            commands
                .iter()
                .find(|pending| pending.stops_turn())
                .expect("the provider is told")
                .saw
        };

        let (mut app, card, target) = holding_for_the_next_turn(&[]);
        let shown = chat_runtime(&app, card).snapshot.generation;
        assert_eq!(saw(&mut app, card, target), Some(shown));

        let (mut app, card, target) = holding_for_the_next_turn(&["Then fix them"]);
        assert_eq!(saw(&mut app, card, target), None, "held for the next turn");

        let (mut app, card, target) = sending_mid_turn(PromptMode::Queue, "Then fix them");
        assert_eq!(saw(&mut app, card, target), None, "on its way");

        let queued: [fn(&mut Snapshot); 2] = [
            |snapshot| {
                snapshot.queued_messages =
                    vec![chat::QueuedMessage::new("a".into(), "Then fix them".into())];
            },
            |snapshot| snapshot.send_now = Some(chat::SendNow::Requested),
        ];
        for change in queued {
            let (mut app, card, target) = holding_for_the_next_turn(&[]);
            publish(&mut app, card, change);
            assert_eq!(saw(&mut app, card, target), None);
        }
    }

    /// A window whose screen has fallen behind can still stop the agent: its
    /// first Stop comes late and says so, and the next is for whatever runs.
    #[test]
    fn a_stop_that_came_late_says_so_and_the_next_stops_whatever_runs() {
        let press = |app: &mut Cagents, card, target| {
            drop(app.update(Message::ChatUi(Action::Interrupt(target))));
            let commands = &chat_runtime(app, card).commands;
            let stop = commands.iter().find(|pending| pending.stops_turn());
            stop.map(|pending| (pending.id, pending.saw))
                .expect("the provider is told")
        };
        let (mut app, card, target) = holding_for_the_next_turn(&[]);
        let shown = chat_runtime(&app, card).snapshot.generation;
        let (taken, saw) = press(&mut app, card, target);
        assert_eq!(saw, Some(shown));
        drop(app.update(Message::ChatUi(Action::CommandFinished(
            target,
            taken,
            Ok(()),
        ))));
        let (late, saw) = press(&mut app, card, target);
        assert_eq!(saw, Some(shown), "no Stop has come late yet");

        drop(app.update(Message::ChatUi(Action::StopCameLate(target, late))));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.composer_note(), Some(composer_note::STOP_CAME_LATE));
        assert!(!runtime.commands.stopping());
        assert_eq!(runtime.followups_go, None, "the reader stopped no turn");

        publish(&mut app, card, |_| {});
        let (again, saw) = press(&mut app, card, target);
        assert_eq!(saw, None, "the screen still shows what ended");
        assert_eq!(chat_runtime(&app, card).composer_note(), None);
        drop(app.update(Message::ChatUi(Action::CommandFinished(
            target,
            again,
            Ok(()),
        ))));

        publish(&mut app, card, |snapshot| snapshot.turn_generation += 1);
        let (_, saw) = press(&mut app, card, target);
        assert_eq!(saw, Some(shown + 2), "the screen has caught up");
    }

    /// Stop moves the keyboard to the composer when it puts text there, and
    /// only for the pane in use.
    #[test]
    fn stop_puts_the_keyboard_where_the_messages_went() {
        let cases: [(&[&str], bool, bool); 3] = [
            (&["Then fix them"], false, true),
            (&[], false, false),
            (&["Then fix them"], true, false),
        ];
        for (held, elsewhere, focused) in cases {
            let (mut app, card, target) = holding_for_the_next_turn(held);
            if elsewhere {
                live_chat(&mut app, Some("another-thread"));
            }
            assert_eq!(app.workspace.focused() == Some(card), !elsewhere);
            let stop = app.handle_chat_ui(Action::Interrupt(target));
            assert_eq!(
                crate::app::tests::task_focuses(stop, &card_control_id(card, "chat-composer")),
                (focused, !focused),
                "{held:?}, elsewhere: {elsewhere}"
            );
        }
    }

    /// The provider hears of the Stop before it is asked for its queue, so
    /// that nothing of it starts meanwhile.
    #[test]
    fn stop_takes_back_the_providers_queue_once_the_provider_has_heard_of_it() {
        let (mut app, card, target) = holding_for_the_next_turn(&[]);
        publish(&mut app, card, |snapshot| {
            snapshot.capabilities.queue = true;
            snapshot.capabilities.queue_remove = true;
            snapshot.queued_messages = vec![
                chat::QueuedMessage::new("a".into(), "Then fix them".into()),
                chat::QueuedMessage::new("b".into(), "And add a test".into()),
            ];
        });
        drop(app.update(Message::ChatUi(Action::Interrupt(target))));
        let runtime = chat_runtime(&app, card);
        let stop = runtime.commands.in_flight().expect("the provider is told");
        assert_eq!(stop.repeat, Some(Command::Interrupt));
        assert!(runtime.is_recalling("a") && runtime.is_recalling("b"));
        for _ in 0..3 {
            settle(&mut app, card, Ok(()));
        }
        assert!(chat_runtime(&app, card).commands.is_idle());
        // It lets go of them in either order.
        for id in ["b", "a"] {
            publish(&mut app, card, |snapshot| {
                snapshot.queued_messages.retain(|message| message.id != id);
                snapshot.queue_removals.push(chat::QueueRemoval {
                    id: id.into(),
                    removed: true,
                });
            });
        }
        assert_eq!(
            chat_runtime(&app, card).composer.text().trim_end(),
            "Then fix them\n\nAnd add a test"
        );
    }

    /// What is written once Stop is pressed is meant for after it.
    #[test]
    fn a_message_written_after_stop_goes_when_the_turn_has_stopped() {
        let (mut app, card, target) = holding_for_the_next_turn(&["Then fix them"]);
        drop(app.update(Message::ChatUi(Action::Interrupt(target))));
        settle(&mut app, card, Ok(()));
        publish(&mut app, card, |snapshot| {
            snapshot.detail = chat::TURN_STOPPING.into();
        });
        write_for_the_next_turn(&mut app, target, "Do this instead");
        end_turn(&mut app, card, chat::TURN_INTERRUPTED);
        assert_eq!(going(chat_runtime(&app, card)), Some("Do this instead"));
    }

    #[test]
    fn a_turn_that_ends_by_itself_sends_what_the_window_holds() {
        let (mut app, card, _) = holding_for_the_next_turn(&["Then fix them"]);
        end_turn(&mut app, card, "Ready");
        assert_eq!(going(chat_runtime(&app, card)), Some("Then fix them"));
    }

    /// Stopped from another window, a phone or the command line, the turn
    /// leaves what this window holds in its queue, waiting for the reader,
    /// whatever the conversation says of itself later. Send now sends it,
    /// and so does the next message, after it.
    #[test]
    fn a_turn_stopped_elsewhere_leaves_what_the_window_holds_to_the_reader() {
        for next in [None, Some("Now this")] {
            let (mut app, card, target) = holding_for_the_next_turn(&["Then fix them"]);
            assert!(chat_runtime(&app, card).holds_messages());
            end_turn(&mut app, card, chat::TURN_INTERRUPTED);
            publish(&mut app, card, |snapshot| {
                snapshot.detail = "Ready".into();
            });
            let runtime = chat_runtime(&app, card);
            assert!(runtime.commands.is_idle(), "nothing goes by itself");
            assert_eq!(runtime.followups.len(), 1);
            assert_eq!(runtime.queue_title(1), "Queued · 1 · waiting for you");
            assert!(runtime.can_send_now());
            assert!(
                !runtime.holds_messages(),
                "the daemon waits for nothing that stays here"
            );
            let sent = match next {
                None => {
                    drop(app.update(Message::ChatUi(Action::SendQueuedNow(target))));
                    "Then fix them"
                }
                Some(text) => {
                    app.chat_runtime_mut(target)
                        .unwrap()
                        .replace_draft(text_editor::Content::with_text(text));
                    drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
                    "Then fix them\nNow this"
                }
            };
            assert_eq!(
                going(chat_runtime(&app, card)).map(|text| text.replace("\n\n", "\n")),
                Some(sent.to_owned())
            );
        }
    }

    /// Why something was refused goes once the conversation has gone on to
    /// another turn, wherever that began, rather than marking each later
    /// turn as ended with an error.
    #[test]
    fn a_refusal_goes_when_the_conversation_begins_another_turn() {
        use super::super::tests::publish;
        for shown in [true, false] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat(&mut app, Some(KNOWN_THREAD));
            let target = sending(&mut app, card, "Look at the logs");
            let refusal = "Codex is not answering";
            settle(&mut app, card, Err(refusal.into()));
            app.chat_runtime_mut(target).unwrap().show(shown);
            let handle = chat_runtime(&app, card).handle().unwrap().clone();
            publish(&mut app, target, &handle, |snapshot| {
                snapshot.detail = "Ready".into();
            });
            assert_eq!(chat_runtime(&app, card).error.as_deref(), Some(refusal));

            // Such as from a phone, or as a background command ends.
            publish(&mut app, target, &handle, |snapshot| {
                snapshot.busy = true;
                snapshot.turn_generation += 1;
            });
            publish(&mut app, target, &handle, |snapshot| {
                snapshot.busy = false;
                snapshot.finished_at = chat::now_ms();
            });
            app.chat_runtime_mut(target).unwrap().show(true);
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.error, None, "shown: {shown}");
            assert_eq!(runtime.failure_ui.local_error, None);
            assert_eq!(runtime.finished_outcome().label(), "Finished");
        }
    }

    /// A command sent while messages wait here stays one: it isn't joined to
    /// them as more words for the agent, and doesn't send them.
    #[test]
    fn a_command_does_not_join_the_messages_that_wait() {
        let (mut app, card, target) = holding_for_the_next_turn(&["Then fix them"]);
        end_turn(&mut app, card, chat::TURN_INTERRUPTED);
        publish(&mut app, card, |snapshot| {
            snapshot.capabilities.compact = true;
        });
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text("/compact"));
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.is_idle());
        assert_eq!(runtime.followups.len(), 1);
        assert_eq!(runtime.composer.text().trim_end(), "/compact");
        let note = runtime.composer_note().unwrap();
        assert!(note.contains("messages waiting here"), "{note}");
    }

    /// A refused steer and a follow-up held for the next turn come back
    /// together in the order they were written, whichever was first.
    #[test]
    fn a_refused_steer_comes_back_with_the_held_follow_up_in_written_order() {
        let steer = ("Then fix them", PromptMode::Steer);
        let queue = ("And add a test", PromptMode::Queue);
        for (lined_up, returned) in [
            ([steer, queue], "Then fix them\nAnd add a test"),
            ([queue, steer], "And add a test\nThen fix them"),
        ] {
            let (mut app, card, _) = waiting_for_its_turn(lined_up);
            publish(&mut app, card, |snapshot| {
                snapshot.turn_generation += 1;
                snapshot.items.push(user_text("u-logs", "Look at the logs"));
            });
            assert!(
                chat_runtime(&app, card).commands.in_flight().is_some(),
                "the steer goes once its turn has begun"
            );
            settle(&mut app, card, Err("Codex is not answering".into()));
            let runtime = chat_runtime(&app, card);
            assert!(runtime.followups.is_empty());
            assert!(runtime.commands.is_idle(), "nothing sent in its place");
            assert_eq!(runtime.composer.text().trim_end(), returned);
        }
    }

    /// A turn stopped before it began may never begin. The message the
    /// provider had then shows nowhere, so once its turn has had its time,
    /// it comes back to the composer ahead of what was written after it.
    #[test]
    fn a_message_whose_stopped_turn_never_begins_comes_back() {
        let (mut app, card, target) = waiting_for_its_turn([
            ("Then fix them", PromptMode::Steer),
            ("And add a test", PromptMode::Queue),
        ]);
        drop(app.update(Message::ChatUi(Action::Interrupt(target))));
        settle(&mut app, card, Ok(()));
        publish(&mut app, card, |snapshot| snapshot.busy = false);
        assert_eq!(
            chat_runtime(&app, card).commands.outgoing().count(),
            1,
            "a report may lag"
        );
        app.chat_runtime_mut(target)
            .unwrap()
            .commands
            .age(TURN_PATIENCE);
        drop(app.update(Message::ChatUi(Action::CommandsDue(target))));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.commands.outgoing().count(), 0);
        assert!(runtime.commands.is_idle());
        assert_eq!(
            runtime.composer.text().trim_end(),
            "Look at the logs\nThen fix them\nAnd add a test"
        );
    }

    /// A message written to steer the turn the one before it starts goes as
    /// a message of its own when that turn is over before it goes, as one
    /// can be by the time the provider answers for the first.
    #[test]
    fn a_message_for_a_turn_already_over_goes_as_its_own() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        let target = chat_runtime(&app, card).target;
        publish(&mut app, card, |snapshot| {
            snapshot.capabilities.steer = true
        });
        sending(&mut app, card, "Look at the logs");
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text("Then fix them"));
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Steer))));
        publish(&mut app, card, |snapshot| {
            snapshot.turn_generation += 1;
            snapshot.items.push(user_text("u-logs", "Look at the logs"));
        });
        settle(&mut app, card, Ok(()));
        let runtime = chat_runtime(&app, card);
        let in_flight = runtime.commands.in_flight().expect("sent");
        let outgoing = in_flight.outgoing.as_ref().unwrap();
        assert_eq!(outgoing.prompt.text(), "Then fix them");
        assert_eq!(outgoing.mode, PromptMode::Send);
    }

    /// Changing one's mind about a model while the first change is on its
    /// way sends each change; only a repeat of the latest is dropped.
    #[test]
    fn a_choice_changed_back_is_not_taken_for_a_repeat() {
        let mut commands = Commands::default();
        let snapshot = Snapshot::default();
        let model = |model: &str| Command::SetModel {
            model: model.into(),
            reasoning: None,
        };
        let mut id = 0;
        let mut give = |commands: &mut Commands, command: Command| {
            if commands.repeats(&command) {
                return false;
            }
            id += 1;
            let _ = commands.push(PendingCommand::new(id, &command), command, &snapshot);
            true
        };
        assert!(give(&mut commands, model("a")));
        assert!(give(&mut commands, model("b")));
        assert!(give(&mut commands, model("a")), "a change of mind");
        assert!(!give(&mut commands, model("a")), "a repeat");
        assert!(give(&mut commands, Command::RefreshPermissions));
        assert!(!give(&mut commands, Command::RefreshPermissions));
        assert_eq!(commands.iter().count(), 4);
        assert_eq!(commands.chosen_model(), Some(("a", None)));
    }

    /// A model the provider took reads as chosen until the conversation
    /// reports it, rather than flicking back to the old one for the reports
    /// in between; a provider that says it could not make the change undoes
    /// it.
    #[test]
    fn an_accepted_choice_holds_until_the_conversation_reports_it() {
        let mut commands = Commands::default();
        let mut snapshot = Snapshot {
            selected_model: Some("old".into()),
            ..Snapshot::default()
        };
        let choose = |commands: &mut Commands, snapshot: &Snapshot, model: &str| {
            let command = Command::SetModel {
                model: model.into(),
                reasoning: None,
            };
            let id = commands.iter().count() as u64 + 1;
            let id = commands
                .push(PendingCommand::new(id, &command), command, snapshot)
                .unwrap()
                .id;
            let mut pending = commands.finish(id).unwrap();
            commands.accept(&mut pending, snapshot);
        };
        choose(&mut commands, &snapshot, "new");
        for _ in 0..3 {
            snapshot.generation += 1;
            let _ = commands.settle(&snapshot, true);
            assert_eq!(commands.chosen_model(), Some(("new", None)));
        }
        snapshot.generation += 1;
        snapshot.selected_model = Some("new".into());
        let _ = commands.settle(&snapshot, true);
        assert_eq!(commands.chosen_model(), None, "the report says it now");

        choose(&mut commands, &snapshot, "other");
        snapshot.generation += 1;
        snapshot.error = Some("Claude set_model: unavailable".into());
        let _ = commands.settle(&snapshot, true);
        assert_eq!(commands.chosen_model(), None, "the provider refused it");
    }

    /// A permission mode the provider took the command for and then refused
    /// stops reading as chosen at once, also where the refusal comes before
    /// the answer to the command: an idle conversation reports nothing more
    /// that could settle it. What shows is the mode in force, which can be
    /// one the conversation has no name for.
    #[test]
    fn a_refused_permission_mode_never_reads_as_the_one_in_force() {
        const REFUSAL: &str = "Codex RPC error: not allowed by requirements";
        for in_force in [Some("yolo"), None] {
            for refusal_first in [true, false] {
                // What stood there before is no refusal of this choice.
                for before in [None, Some("Codex RPC error: an earlier one")] {
                    let (mut app, card) = choosing_read_only(in_force, before);
                    let refuse = |snapshot: &mut Snapshot| snapshot.error = Some(REFUSAL.into());
                    if refusal_first {
                        publish(&mut app, card, refuse);
                        settle(&mut app, card, Ok(()));
                    } else {
                        settle(&mut app, card, Ok(()));
                        assert_eq!(
                            chat_runtime(&app, card).chosen_permission_mode(),
                            Some("readOnly"),
                            "the provider has yet to report"
                        );
                        publish(&mut app, card, refuse);
                    }
                    let runtime = chat_runtime(&app, card);
                    assert_eq!(
                        runtime.chosen_permission_mode(),
                        in_force,
                        "refusal first: {refusal_first}, before: {before:?}"
                    );
                    assert!(!runtime.commands.permission_mode_coming());
                }
            }
        }
    }

    /// The same refusal as before can't be told from the one that stood
    /// there, and a mode that waits for the next turn isn't reported yet.
    /// Neither holds the choice for good, nor is the second told as refused.
    #[test]
    fn a_permission_mode_not_reported_in_time_gives_way_to_the_one_in_force() {
        const REFUSAL: &str = "Codex RPC error: not allowed by requirements";
        for error in [None, Some(REFUSAL)] {
            let (mut app, card) = choosing_read_only(Some("yolo"), error);
            publish(&mut app, card, |snapshot| snapshot.busy = error.is_none());
            settle(&mut app, card, Ok(()));
            let runtime = chat_runtime(&app, card);
            let told = runtime.failures.len();
            assert_eq!(runtime.chosen_permission_mode(), Some("readOnly"));
            let target = runtime.target;
            app.chat_runtime_mut(target)
                .unwrap()
                .commands
                .age(CHOICE_PATIENCE);
            drop(app.update(Message::ChatUi(Action::CommandsDue(target))));
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.chosen_permission_mode(), Some("yolo"), "{error:?}");
            assert_eq!(runtime.failures.len(), told, "nothing said of it");
            assert_eq!(runtime.snapshot.error.as_deref(), error);
        }
    }

    /// A mode taken during a turn counts from the next one, which can be
    /// minutes away. The conversation says so for as long as that lasts.
    #[test]
    fn a_permission_mode_for_the_next_turn_is_shown_until_it_is_in_force() {
        let (mut app, card) = choosing_read_only(Some("yolo"), None);
        settle(&mut app, card, Ok(()));
        publish(&mut app, card, |snapshot| {
            snapshot.busy = true;
            snapshot.next_permission_mode = Some("readOnly".into());
        });
        let runtime = chat_runtime(&app, card);
        let target = runtime.target;
        assert_eq!(runtime.handoff_blocker(), Some(PERMISSION_TURN_BLOCKER));
        app.chat_runtime_mut(target)
            .unwrap()
            .commands
            .age(CHOICE_PATIENCE + Duration::from_secs(1));
        drop(app.update(Message::ChatUi(Action::CommandsDue(target))));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.chosen_permission_mode(), Some("readOnly"));
        assert_eq!(runtime.permission_mode_from_next_turn(), Some("readOnly"));
        assert_eq!(runtime.snapshot.permission_mode.as_deref(), Some("yolo"));

        // No turn runs any more that could keep the other.
        publish(&mut app, card, |snapshot| snapshot.busy = false);
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.chosen_permission_mode(), Some("readOnly"));
        assert_eq!(runtime.permission_mode_from_next_turn(), None);

        publish(&mut app, card, |snapshot| {
            snapshot.busy = false;
            snapshot.permission_mode = snapshot.next_permission_mode.take();
        });
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.chosen_permission_mode(), Some("readOnly"));
        assert_eq!(runtime.permission_mode_from_next_turn(), None);
    }

    /// An agent that is started again for a mode goes on as before until
    /// nothing runs. Until then the picker shows the choice and says so, also
    /// for a subagent that outlasts the turn.
    #[test]
    fn a_mode_that_restarts_the_agent_is_shown_while_it_waits() {
        let (mut app, card, target) = live_app_for(Provider::Antigravity, Some("choices"));
        for (now, next, keeps) in [
            (
                "default",
                "bypassPermissions",
                "Ask before edits stays until the work under way ends.",
            ),
            (
                "bypassPermissions",
                "default",
                "Always proceed stays until the work under way ends.",
            ),
        ] {
            let chosen = |app: &mut Cagents, change: fn(&mut Snapshot)| {
                let runtime = app.chat_runtime_mut(target).unwrap();
                change(Arc::make_mut(&mut runtime.snapshot));
                let runtime = chat_runtime(app, card);
                assert_eq!(runtime.chosen_permission_mode(), Some(next));
                (runtime.turn_keeps_mode(), runtime.stop_brings_mode())
            };
            let snapshot = Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot);
            snapshot.ready = true;
            snapshot.permission_mode = Some(now.into());
            snapshot.next_permission_mode = Some(next.into());
            snapshot.subagents = vec![subagent("child", chat::ToolStatus::Running, Vec::new())];
            let keeps = Some(keeps.to_owned());
            let in_turn = chosen(&mut app, |snapshot| snapshot.busy = true);
            assert_eq!(in_turn, (keeps.clone(), true));
            let after = chosen(&mut app, |snapshot| snapshot.busy = false);
            assert_eq!(after, (keeps, false));
            let restarting = chosen(&mut app, |snapshot| snapshot.subagents.clear());
            assert_eq!(restarting, (None, false));
        }
    }

    /// Claude Code ends what runs in the background with its process, so such
    /// a command keeps the mode in force as well.
    #[test]
    fn a_command_left_running_keeps_claudes_mode_until_it_ends() {
        let (mut app, card, target) = live_app_for(Provider::Claude, Some("choices"));
        let snapshot = Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot);
        snapshot.ready = true;
        snapshot.busy = false;
        snapshot.subagents.clear();
        snapshot.permission_mode = Some("manual".into());
        snapshot.next_permission_mode = Some("bypassPermissions".into());
        snapshot.left_running =
            crate::agent::background::Tasks::new([crate::agent::background::Task::new(
                None,
                "Dev server",
                true,
            )]);
        let runtime = chat_runtime(&app, card);
        assert_eq!(
            runtime.permission_mode_from_next_turn(),
            Some("bypassPermissions")
        );
        assert!(runtime.turn_keeps_mode().is_some());
        let snapshot = Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot);
        snapshot.left_running = Default::default();
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.chosen_permission_mode(), Some("bypassPermissions"));
        assert_eq!(runtime.permission_mode_from_next_turn(), None);
    }

    /// An error that goes away as the provider takes a choice refuses
    /// nothing.
    #[test]
    fn an_earlier_error_that_clears_keeps_the_choice_shown() {
        let (mut app, card) = choosing_read_only(Some("yolo"), Some("Codex RPC error: earlier"));
        publish(&mut app, card, |snapshot| snapshot.error = None);
        settle(&mut app, card, Ok(()));
        let shown = |app: &Cagents| {
            chat_runtime(app, card)
                .chosen_permission_mode()
                .map(str::to_owned)
        };
        assert_eq!(shown(&app).as_deref(), Some("readOnly"));
        publish(&mut app, card, |_| {});
        assert_eq!(shown(&app).as_deref(), Some("readOnly"));
    }

    /// Codex can take a mode without all that goes with it, and says so as an
    /// error before it reports the mode. That refuses nothing, whichever of
    /// it and the answer to the command comes first.
    #[test]
    fn a_permission_mode_set_in_part_stays_chosen_until_it_is_reported() {
        let set = format!("{} a part of it isn't applied.", chat::failure::MODE_SET);
        for told_first in [true, false] {
            let (mut app, card) = choosing_read_only(Some("yolo"), None);
            let tell = |snapshot: &mut Snapshot| snapshot.error = Some(set.clone());
            if told_first {
                publish(&mut app, card, tell);
                settle(&mut app, card, Ok(()));
            } else {
                settle(&mut app, card, Ok(()));
                publish(&mut app, card, tell);
            }
            let runtime = chat_runtime(&app, card);
            assert_eq!(
                runtime.chosen_permission_mode(),
                Some("readOnly"),
                "told first: {told_first}"
            );
            assert!(runtime.commands.permission_mode_coming());
            publish(&mut app, card, |snapshot| {
                snapshot.permission_mode = Some("readOnly".into());
            });
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.chosen_permission_mode(), Some("readOnly"));
            assert!(!runtime.commands.permission_mode_coming(), "reported");
        }
    }

    /// A chat in `in_force`, showing `error`, as Read only is chosen for it
    /// and the provider has yet to answer.
    fn choosing_read_only(in_force: Option<&str>, error: Option<&str>) -> (Cagents, CardId) {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        publish(&mut app, card, |snapshot| {
            snapshot.permission_mode = in_force.map(str::to_owned);
            snapshot.error = error.map(str::to_owned);
        });
        let target = chat_runtime(&app, card).target;
        drop(app.chat_send(
            target,
            Command::SetPermissionMode {
                mode: "readOnly".into(),
            },
            false,
        ));
        assert!(chat_runtime(&app, card).commands.in_flight().is_some());
        (app, card)
    }

    /// A message refused while follow-ups wait behind it brings them back
    /// too, after it, rather than sending them on without it.
    #[test]
    fn a_refused_message_brings_back_the_follow_ups_held_behind_it() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        let target = chat_runtime(&app, card).target;
        publish(&mut app, card, |snapshot| {
            snapshot.capabilities.steer = false;
            snapshot.capabilities.queue = false;
        });
        sending(&mut app, card, "First thought");
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text("Second thought"));
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Queue))));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.followups.len(), 1, "held for the next turn");
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text("Third"));
        settle(&mut app, card, Err("Codex is not answering".into()));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.followups.is_empty());
        assert!(runtime.commands.is_idle(), "nothing sent in its place");
        assert_eq!(
            runtime.composer.text().trim_end(),
            "First thought\nSecond thought\nThird"
        );
    }

    /// Where the conversation shows a message before the provider's answer
    /// for it has come, as Claude's can, the message is drawn once: the
    /// conversation's own row replaces the one on its way.
    #[test]
    fn a_message_shown_before_its_answer_is_drawn_once() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        let target = sending(&mut app, card, "Summarise the failing tests");
        publish(&mut app, card, |snapshot| {
            snapshot.busy = true;
            snapshot.turn_generation += 1;
            snapshot
                .items
                .push(user_text("sent", "Summarise the failing tests"));
        });
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.in_flight().is_some(), "not answered yet");
        assert_eq!(runtime.commands.outgoing().count(), 0);
        assert!(
            runtime.local_prompt().is_none(),
            "the chat's row is the one drawn"
        );
        let text = visible_text(&app, card);
        assert!(!text.iter().any(|line| line == "Sending…"), "{text:?}");
        settle(&mut app, card, Ok(()));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert!(runtime.commands.is_idle());
        assert_eq!(runtime.commands.outgoing().count(), 0);
    }

    /// A connection lost while an accepted message is settling and a follow-up
    /// command waits for its turn keeps the command only while the chat
    /// reconnects quietly. It never leaves Reconnect disabled or automatic
    /// reattach spinning.
    #[test]
    fn disconnecting_while_a_turn_is_settling_does_not_deadlock_reconnect() {
        // Case 1: prompt 1 already moved to `settling`, prompt 2 waits behind
        // `turn_coming`, then the connection drops.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        publish(&mut app, card, |snapshot| {
            snapshot.capabilities.queue = true;
            snapshot.capabilities.steer = true;
        });
        let target = sending(&mut app, card, "First prompt");
        settle(&mut app, card, Ok(()));
        assert!(
            chat_runtime(&app, card)
                .commands
                .turn_coming(&chat_runtime(&app, card).snapshot)
        );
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
        let runtime = chat_runtime(&app, card);
        assert!(runtime.disconnected);
        assert_eq!(runtime.commands.waiting(), 1);
        assert_eq!(runtime.composer.text().trim_end(), "");
        assert!(app.chat_ui.reattach.waits(card));
        // The pane says nothing of the loss for its first moments.
        app.chat_loss_shows_for_test(card);
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.is_idle());
        assert_eq!(runtime.commands.accepted().count(), 1);
        assert_eq!(runtime.composer.text().trim_end(), "Second prompt");
        assert!(app.chat_ui.reattach.waits(card));

        // Case 2: prompt 1 is still in flight and prompt 2 waits behind it
        // when disconnect arrives, then prompt 1's late `Ok(())` lands.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        publish(&mut app, card, |snapshot| {
            snapshot.capabilities.steer = true;
        });
        let target = sending(&mut app, card, "First prompt");
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text("Second prompt"));
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Steer))));
        assert_eq!(chat_runtime(&app, card).commands.waiting(), 1);

        drop(app.update(Message::ChatUi(Action::Wake(
            target,
            Wake::Disconnected("fixture: daemon went away".into()),
        ))));
        settle(&mut app, card, Ok(()));
        assert_eq!(chat_runtime(&app, card).commands.waiting(), 1);
        app.chat_loss_shows_for_test(card);
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.is_idle());
        assert_eq!(runtime.commands.accepted().count(), 1);
        assert_eq!(runtime.composer.text().trim_end(), "Second prompt");
    }

    /// On a same-boot daemon restart, a non-retained provider died with the
    /// daemon even though `boot_id` did not change: neither `abandon()` nor
    /// `Became::Taken` may silently drop its accepted/unconfirmed prompt,
    /// while a retained provider still deduplicates cleanly.
    #[test]
    fn a_non_retained_message_is_doubted_after_same_boot_daemon_restart() {
        use crate::model::DaemonTurn;
        use chat::sent::Became;

        let before = third_turn(&["Fix the tests"]);
        let first_proof = daemon_of("same-boot");
        let first_run = DaemonRun {
            proof: first_proof.clone(),
            turn: Some(DaemonTurn::FIRST),
        };
        let same_boot_new_incarnation = DaemonRun {
            proof: HostSessionProof {
                host_session_id: "second-host".into(),
                boot_id: "same-boot".into(),
                host_incarnation: "second-incarnation".into(),
            },
            turn: Some(DaemonTurn::FIRST.next()),
        };
        let same_proof_new_turn = DaemonRun {
            proof: first_proof,
            turn: Some(DaemonTurn::FIRST.next()),
        };

        let make_taken = || {
            let mut commands = steered("Keep this prompt", &before);
            for outgoing in commands.outgoing_mut() {
                outgoing.service = Some(first_run.clone());
            }
            commands
        };

        // Non-retained: same run is not doubted; same-boot daemon restarts are.
        let mut same = make_taken();
        same.keep_accepted_before_restart(Some(&first_run), false);
        assert!(same.unconfirmed().is_empty());
        assert_eq!(same.accepted().count(), 1);

        let mut same_next = next_window(&make_taken());
        let asked = same_next.ask_unconfirmed();
        assert!(
            same_next
                .became(asked[0].key, Became::Taken, Some(&first_run), false)
                .is_none()
        );
        assert!(same_next.unconfirmed().is_empty());

        for restarted in [&same_boot_new_incarnation, &same_proof_new_turn] {
            // Live reconnect (`keep_accepted_before_restart` + `abandon()`).
            let mut non_retained = make_taken();
            non_retained.keep_accepted_before_restart(Some(restarted), false);
            assert!(non_retained.abandon().is_empty());
            assert_eq!(non_retained.unconfirmed().len(), 1);
            assert!(non_retained.unconfirmed()[0].outgoing.lost);
            assert_eq!(non_retained.unconfirmed()[0].doubt, Doubt::Unknown);

            // Restarted window / delivery check (`Became::Taken`).
            let mut restored = next_window(&make_taken());
            let asked = restored.ask_unconfirmed();
            assert!(
                restored
                    .became(asked[0].key, Became::Taken, Some(restarted), false)
                    .is_none()
            );
            assert_eq!(restored.unconfirmed().len(), 1);
            assert!(restored.unconfirmed()[0].outgoing.lost);
            assert_eq!(restored.unconfirmed()[0].doubt, Doubt::Unknown);

            // Retained provider survives same-boot daemon restart and
            // deduplicates cleanly.
            let mut retained = make_taken();
            retained.keep_accepted_before_restart(Some(restarted), true);
            assert!(retained.unconfirmed().is_empty());
            assert_eq!(retained.accepted().count(), 1);

            let mut retained_restored = next_window(&make_taken());
            let asked = retained_restored.ask_unconfirmed();
            assert!(
                retained_restored
                    .became(asked[0].key, Became::Taken, Some(restarted), true)
                    .is_none()
            );
            assert!(retained_restored.unconfirmed().is_empty());
        }
    }

    /// End-to-end check through `Action::Ready` and `Action::UnconfirmedBecame`:
    /// reconnecting on the same boot to a new daemon incarnation preserves
    /// accepted and `Became::Taken` prompts for `ReconnectOnly` chats while
    /// retained chats still deduplicate cleanly.
    #[test]
    fn a_same_boot_reconnect_keeps_non_retained_accepted_and_unconfirmed_messages() {
        let earlier_same_boot = DaemonRun::from(HostSessionProof {
            host_session_id: "earlier-host".into(),
            boot_id: "fixture-boot".into(),
            host_incarnation: "earlier-incarnation".into(),
        });

        for (provider, retained) in [(Provider::Omp, false), (Provider::Claude, true)] {
            // 1. Accepted in `settling` when live window reconnects (`Action::Ready`).
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat_for_provider(&mut app, provider, Some(KNOWN_THREAD));
            let target = chat_runtime(&app, card).target;
            if retained {
                app.chat_runtime_mut(target)
                    .unwrap()
                    .session
                    .native_continuity = chat::NativeContinuity::RetainedClaudeActor {
                    protocol: chat::NativeContinuity::RETAINED_ACTOR_PROTOCOL,
                };
            }
            sending(&mut app, card, "Survive same-boot crash");
            settle(&mut app, card, Ok(()));
            for outgoing in app
                .chat_runtime_mut(target)
                .unwrap()
                .commands
                .outgoing_mut()
            {
                outgoing.service = Some(earlier_same_boot.clone());
            }
            drop(app.update(Message::ChatUi(Action::Wake(
                target,
                Wake::Disconnected("fixture: daemon killed".into()),
            ))));
            drop(app.update(Message::ChatUi(Action::Reconnect(target))));
            let attempt = app.chat_ui.attempt(card).expect("reconnect attempt");
            let reconnected_target = attempt.target;
            let reconnected_session = attempt.session.clone();
            let handle = Arc::new(ClientHandle::fixture(
                reconnected_session,
                Snapshot {
                    session_id: Some(KNOWN_THREAD.into()),
                    ready: true,
                    ..Snapshot::default()
                },
            ));
            answer_start(&mut app, reconnected_target, Ok(handle));
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.commands.unconfirmed().len(), usize::from(!retained));
            if !retained {
                assert!(runtime.commands.unconfirmed()[0].outgoing.lost);
                assert_eq!(runtime.commands.unconfirmed()[0].doubt, Doubt::Unknown);
            }

            // 2. Unconfirmed prompt answered `Became::Taken` by restarted daemon.
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat_for_provider(&mut app, provider, Some(KNOWN_THREAD));
            let target = chat_runtime(&app, card).target;
            if retained {
                app.chat_runtime_mut(target)
                    .unwrap()
                    .session
                    .native_continuity = chat::NativeContinuity::RetainedClaudeActor {
                    protocol: chat::NativeContinuity::RETAINED_ACTOR_PROTOCOL,
                };
            }
            sending(&mut app, card, "Survive delivery check");
            settle(
                &mut app,
                card,
                Err(chat::failure::delivery::LOST_DELIVERY_OUTCOME.into()),
            );
            let key = {
                let runtime = app.chat_runtime_mut(target).unwrap();
                runtime.commands.unconfirmed_mut()[0].outgoing.service =
                    Some(earlier_same_boot.clone());
                runtime.commands.unconfirmed()[0].outgoing.delivery
            };
            drop(app.update(Message::ChatUi(Action::UnconfirmedBecame(
                target,
                vec![(key, chat::sent::Became::Taken)],
            ))));
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.commands.unconfirmed().len(), usize::from(!retained));
            if !retained {
                assert!(runtime.commands.unconfirmed()[0].outgoing.lost);
                assert_eq!(runtime.commands.unconfirmed()[0].doubt, Doubt::Unknown);
            }
        }
    }

    /// When a `ReconnectOnly` prompt fails with `LOST_DELIVERY_OUTCOME` on a
    /// dead handle, delivery checks must not evaluate `Became::Taken` against
    /// the dead handle's run before reconnect: the prompt stays preserved in
    /// `unconfirmed` and is marked `lost` once `Action::Ready` reconnects on
    /// the restarted same-boot daemon run.
    #[test]
    fn a_disconnected_delivery_check_waits_for_reconnect_before_evaluating_taken() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Omp, Some(KNOWN_THREAD));
        let target = sending(&mut app, card, "Survive fast restart");

        // Handle is closed (daemon died) before `CommandFinished` lands, so
        // `current_daemon_run()` still returns the dead handle's run.
        chat_runtime(&app, card)
            .handle()
            .unwrap()
            .disconnect_for_test();
        settle(
            &mut app,
            card,
            Err(chat::failure::delivery::LOST_DELIVERY_OUTCOME.into()),
        );
        let key = {
            let runtime = chat_runtime(&app, card);
            let [unconfirmed] = runtime.commands.unconfirmed() else {
                panic!("expected unconfirmed prompt");
            };
            assert_eq!(unconfirmed.doubt, Doubt::ToAsk);
            unconfirmed.outgoing.delivery
        };

        // Even if an earlier `UnconfirmedBecame(Taken)` arrives while the
        // handle is dead (and still matches `outgoing.service`), it must not
        // drop the prompt.
        drop(app.update(Message::ChatUi(Action::UnconfirmedBecame(
            target,
            vec![(key, chat::sent::Became::Taken)],
        ))));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.commands.unconfirmed().len(), 1);
        assert_eq!(runtime.commands.unconfirmed()[0].doubt, Doubt::ToAsk);
        assert!(!runtime.commands.unconfirmed()[0].outgoing.lost);

        // Now disconnect finishes and the chat reconnects on a new same-boot
        // daemon incarnation (`fixture-incarnation` vs `earlier-incarnation`).
        let earlier_same_boot = DaemonRun::from(HostSessionProof {
            host_session_id: "earlier-host".into(),
            boot_id: "fixture-boot".into(),
            host_incarnation: "earlier-incarnation".into(),
        });
        app.chat_runtime_mut(target)
            .unwrap()
            .commands
            .unconfirmed_mut()[0]
            .outgoing
            .service = Some(earlier_same_boot);
        drop(app.update(Message::ChatUi(Action::Wake(
            target,
            Wake::Disconnected("fixture: daemon killed".into()),
        ))));
        drop(app.update(Message::ChatUi(Action::Reconnect(target))));
        let attempt = app.chat_ui.attempt(card).expect("reconnect attempt");
        let reconnected_target = attempt.target;
        let handle = Arc::new(ClientHandle::fixture(
            attempt.session.clone(),
            Snapshot {
                session_id: Some(KNOWN_THREAD.into()),
                ready: true,
                ..Snapshot::default()
            },
        ));
        answer_start(&mut app, reconnected_target, Ok(handle));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.commands.unconfirmed().len(), 1);
        assert_eq!(runtime.commands.unconfirmed()[0].doubt, Doubt::Asked);
        assert!(!runtime.commands.unconfirmed()[0].outgoing.lost);

        // Answering `Became::Taken` against the live restarted daemon run now
        // marks the non-retained prompt lost rather than discarding it.
        drop(app.update(Message::ChatUi(Action::UnconfirmedBecame(
            reconnected_target,
            vec![(key, chat::sent::Became::Taken)],
        ))));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.commands.unconfirmed().len(), 1);
        assert!(runtime.commands.unconfirmed()[0].outgoing.lost);
        assert_eq!(runtime.commands.unconfirmed()[0].doubt, Doubt::Unknown);

        // Meanwhile, if the restarted daemon answers `Became::NotSent` from
        // persisted refusal history, the prompt still returns to the composer.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Omp, Some(KNOWN_THREAD));
        let target = sending(&mut app, card, "Refused before crash");
        chat_runtime(&app, card)
            .handle()
            .unwrap()
            .disconnect_for_test();
        settle(
            &mut app,
            card,
            Err(chat::failure::delivery::LOST_DELIVERY_OUTCOME.into()),
        );
        let earlier_same_boot = DaemonRun::from(HostSessionProof {
            host_session_id: "earlier-host".into(),
            boot_id: "fixture-boot".into(),
            host_incarnation: "earlier-incarnation".into(),
        });
        let key = {
            let runtime = app.chat_runtime_mut(target).unwrap();
            runtime.commands.unconfirmed_mut()[0].outgoing.service = Some(earlier_same_boot);
            runtime.commands.unconfirmed()[0].outgoing.delivery
        };
        drop(app.update(Message::ChatUi(Action::Wake(
            target,
            Wake::Disconnected("fixture: daemon killed".into()),
        ))));
        drop(app.update(Message::ChatUi(Action::Reconnect(target))));
        let attempt = app.chat_ui.attempt(card).expect("reconnect attempt");
        let reconnected_target = attempt.target;
        let handle = Arc::new(ClientHandle::fixture(
            attempt.session.clone(),
            Snapshot {
                session_id: Some(KNOWN_THREAD.into()),
                ready: true,
                ..Snapshot::default()
            },
        ));
        answer_start(&mut app, reconnected_target, Ok(handle));
        assert_eq!(
            chat_runtime(&app, card).commands.unconfirmed()[0].doubt,
            Doubt::Asked
        );
        drop(app.update(Message::ChatUi(Action::UnconfirmedBecame(
            reconnected_target,
            vec![(key, chat::sent::Became::NotSent)],
        ))));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.unconfirmed().is_empty());
        assert_eq!(runtime.composer.text().trim_end(), "Refused before crash");
    }

    /// Reconnecting onto a new retained successor when the original provider
    /// did not survive (dead helper or `ReconnectOnly` upgraded to retained)
    /// marks prior-run `unconfirmed` prompts as `lost` so a late `Became::Taken`
    /// on the retained successor cannot silently delete them.
    #[test]
    fn a_dead_provider_marks_unconfirmed_prompts_lost_on_retained_successor() {
        let earlier_same_boot = DaemonRun::from(HostSessionProof {
            host_session_id: "earlier-host".into(),
            boot_id: "fixture-boot".into(),
            host_incarnation: "earlier-incarnation".into(),
        });

        // Direct check: `mark_unconfirmed_lost_before_restart` marks prior-run
        // entries lost when `!retains_provider`, and `became(Taken)` with
        // `retains_provider == true` never deletes an already-lost entry.
        let before = third_turn(&["Fix the tests"]);
        let mut commands = next_window(&steered("Keep across dead helper", &before));
        commands.unconfirmed_mut()[0].outgoing.service = Some(earlier_same_boot.clone());
        let key = commands.unconfirmed()[0].outgoing.delivery;
        let new_run = DaemonRun::from(HostSessionProof {
            host_session_id: "fixture-host".into(),
            boot_id: "fixture-boot".into(),
            host_incarnation: "fixture-incarnation".into(),
        });
        commands.mark_unconfirmed_lost_before_restart(Some(&new_run), true);
        assert!(!commands.unconfirmed()[0].outgoing.lost);
        assert!(!commands.take_accepted_changed());

        commands.mark_unconfirmed_lost_before_restart(Some(&new_run), false);
        assert!(commands.unconfirmed()[0].outgoing.lost);
        assert_eq!(commands.unconfirmed()[0].doubt, Doubt::Unknown);
        assert!(commands.take_accepted_changed());
        assert!(
            commands
                .became(key, chat::sent::Became::Taken, Some(&new_run), true)
                .is_none()
        );
        assert_eq!(commands.unconfirmed().len(), 1);
        assert!(commands.unconfirmed()[0].outgoing.lost);

        // End-to-end: a `ReconnectOnly` chat reconnects on a new same-boot run
        // with a `RetainedClaudeActor` session; its prior-run unconfirmed prompt
        // is marked `lost` and survives `UnconfirmedBecame(Taken)`.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some(KNOWN_THREAD));
        let target = sending(&mut app, card, "Upgrade after crash");
        settle(
            &mut app,
            card,
            Err(chat::failure::delivery::LOST_DELIVERY_OUTCOME.into()),
        );
        let key = {
            let runtime = app.chat_runtime_mut(target).unwrap();
            runtime.commands.unconfirmed_mut()[0].outgoing.service = Some(earlier_same_boot);
            runtime.commands.unconfirmed()[0].outgoing.delivery
        };
        drop(app.update(Message::ChatUi(Action::Wake(
            target,
            Wake::Disconnected("fixture: daemon killed".into()),
        ))));
        drop(app.update(Message::ChatUi(Action::Reconnect(target))));
        let attempt = app.chat_ui.attempt(card).expect("reconnect attempt");
        let reconnected_target = attempt.target;
        let mut upgraded = attempt.session.clone();
        upgraded.native_continuity = chat::NativeContinuity::RetainedClaudeActor {
            protocol: chat::NativeContinuity::RETAINED_ACTOR_PROTOCOL,
        };
        let handle = Arc::new(ClientHandle::fixture(
            upgraded,
            Snapshot {
                session_id: Some(KNOWN_THREAD.into()),
                ready: true,
                ..Snapshot::default()
            },
        ));
        answer_start(&mut app, reconnected_target, Ok(handle));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.commands.unconfirmed().len(), 1);
        assert!(runtime.commands.unconfirmed()[0].outgoing.lost);
        assert_eq!(runtime.commands.unconfirmed()[0].doubt, Doubt::Unknown);

        drop(app.update(Message::ChatUi(Action::UnconfirmedBecame(
            reconnected_target,
            vec![(key, chat::sent::Became::Taken)],
        ))));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.commands.unconfirmed().len(), 1);
        assert!(runtime.commands.unconfirmed()[0].outgoing.lost);
    }

    /// Stop overtakes any non-prompt command in flight (`LoadEarlier`, `Seek`,
    /// `SetModel`, `SetPermissionMode`, `Refresh`, `RefreshPermissions`) on a
    /// busy chat, settles cleanly in either completion order, and still waits
    /// when a prompt in flight has not started its turn yet.
    #[test]
    fn stop_overtakes_non_prompt_in_flight_commands_on_a_busy_chat() {
        let non_prompt_commands = [
            Command::LoadEarlier,
            Command::Seek { index: 0 },
            Command::SetModel {
                model: "sonnet".into(),
                reasoning: None,
            },
            Command::SetPermissionMode {
                mode: "plan".into(),
            },
            Command::Refresh,
            Command::RefreshPermissions,
        ];
        for command in non_prompt_commands {
            for stop_finishes_first in [true, false] {
                let mut commands = Commands::default();
                let snapshot = Snapshot {
                    busy: true,
                    turn_generation: 2,
                    ..Snapshot::default()
                };
                let first = PendingCommand::new(1, &command);
                assert_eq!(
                    commands.push(first, command.clone(), &snapshot).unwrap().id,
                    1
                );

                // Stop overtakes immediately into `ahead`.
                let stop = PendingCommand::new(2, &Command::Interrupt);
                let dispatched = commands
                    .push(stop, Command::Interrupt, &snapshot)
                    .expect("Stop must overtake non-prompt in-flight command");
                assert_eq!(dispatched.id, 2);
                assert_eq!(dispatched.command, Command::Interrupt);
                assert!(commands.stopping());
                assert_eq!(commands.in_flight().unwrap().id, 1);
                assert_eq!(commands.ahead.as_ref().unwrap().id, 2);
                assert_eq!(commands.waiting(), 0);

                // A trailing command waits until both in_flight and ahead finish.
                let trailing = Command::SetModel {
                    model: "opus".into(),
                    reasoning: None,
                };
                let third = PendingCommand::new(3, &trailing);
                assert!(commands.push(third, trailing, &snapshot).is_none());

                let (first_done, second_done) = if stop_finishes_first { (2, 1) } else { (1, 2) };
                assert_eq!(commands.finish(first_done).unwrap().id, first_done);
                assert!(
                    commands.next(&snapshot, true).is_none(),
                    "trailing command waits until both active commands finish"
                );
                assert_eq!(commands.finish(second_done).unwrap().id, second_done);
                assert_eq!(commands.next(&snapshot, true).unwrap().id, 3);
                assert_eq!(commands.finish(3).unwrap().id, 3);
                assert!(commands.is_idle());
            }
        }

        // Idle chat: Stop does not overtake a non-prompt command in flight.
        let mut commands = Commands::default();
        let idle = Snapshot::default();
        assert_eq!(
            commands
                .push(
                    PendingCommand::new(1, &Command::LoadEarlier),
                    Command::LoadEarlier,
                    &idle
                )
                .unwrap()
                .id,
            1
        );
        assert!(
            commands
                .push(
                    PendingCommand::new(2, &Command::Interrupt),
                    Command::Interrupt,
                    &idle
                )
                .is_none()
        );
        assert!(commands.ahead.is_none());
        assert_eq!(commands.waiting(), 1);

        // Prompt in flight whose turn has not begun yet: Stop still waits.
        let mut commands = Commands::default();
        let mut snapshot = Snapshot::default();
        let send = Command::Prompt {
            text: "Start work".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        };
        let mut pending = PendingCommand::new(1, &send);
        pending.outgoing = Some(Outgoing::new(
            "Start work".into(),
            Vec::new(),
            PromptMode::Send,
            &snapshot,
        ));
        assert_eq!(commands.push(pending, send, &snapshot).unwrap().id, 1);
        snapshot.busy = true;
        assert!(
            commands
                .push(
                    PendingCommand::new(2, &Command::Interrupt),
                    Command::Interrupt,
                    &snapshot
                )
                .is_none(),
            "Stop must still wait when a prompt in flight has not started its turn"
        );
        assert!(commands.ahead.is_none());
        assert_eq!(commands.waiting(), 1);

        // StopSubagent also overtakes non-prompt commands in flight.
        {
            let mut commands = Commands::default();
            let snapshot = Snapshot {
                busy: true,
                turn_generation: 2,
                ..Snapshot::default()
            };
            assert_eq!(
                commands
                    .push(
                        PendingCommand::new(1, &Command::LoadEarlier),
                        Command::LoadEarlier,
                        &snapshot
                    )
                    .unwrap()
                    .id,
                1
            );
            let stop_sub = Command::StopSubagent { id: "child".into() };
            let dispatched = commands
                .push(
                    PendingCommand::new(2, &stop_sub),
                    stop_sub.clone(),
                    &snapshot,
                )
                .expect("StopSubagent must overtake non-prompt in-flight command");
            assert_eq!(dispatched.id, 2);
            assert_eq!(dispatched.command, stop_sub);
            assert_eq!(commands.ahead.as_ref().unwrap().id, 2);
        }

        // Turn-starting, stopping, branching, and request-answering commands
        // must NOT be overtaken by `Interrupt` or `StopSubagent`.
        let non_overtakeable = [
            Command::Compact,
            Command::Slash {
                command: "/review".into(),
            },
            Command::Prompt {
                text: "Cancel the scheduled run".into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            },
            Command::Interrupt,
            Command::StopSubagent { id: "other".into() },
            Command::StartQueued { id: "q1".into() },
            Command::SendQueuedNow,
            Command::RunMissed(cagents::chat::schedule::Stop::All),
            Command::Branch { id: None },
            Command::Answer {
                request_id: "req".into(),
                action: "allow".into(),
                answers: Vec::new(),
            },
        ];
        for in_flight in non_overtakeable {
            for stop in [
                Command::Interrupt,
                Command::StopSubagent { id: "child".into() },
            ] {
                let mut commands = Commands::default();
                let busy = Snapshot {
                    busy: true,
                    turn_generation: 2,
                    ..Snapshot::default()
                };
                assert_eq!(
                    commands
                        .push(PendingCommand::new(1, &in_flight), in_flight.clone(), &busy)
                        .unwrap()
                        .id,
                    1
                );
                assert!(
                    commands
                        .push(PendingCommand::new(2, &stop), stop.clone(), &busy)
                        .is_none(),
                    "{stop:?} must not overtake {in_flight:?}"
                );
                assert!(commands.ahead.is_none());
                assert_eq!(commands.waiting(), 1);
            }
        }
    }

    /// Through full app dispatch, pressing Stop while `Seek` or `LoadEarlier`
    /// is in flight dispatches `Command::Interrupt` immediately and finishes
    /// cleanly regardless of which response arrives first.
    #[test]
    fn stop_overtakes_in_flight_seek_and_load_earlier_through_dispatch() {
        for command in [Command::Seek { index: 0 }, Command::LoadEarlier] {
            for stop_finishes_first in [true, false] {
                let mut app = crate::app::tests::context_inspector_test_app(false);
                let card = live_chat(&mut app, Some(KNOWN_THREAD));
                let target = chat_runtime(&app, card).target;
                publish(&mut app, card, |snapshot| {
                    snapshot.busy = true;
                    snapshot.turn_generation = 2;
                    snapshot.has_earlier = true;
                });

                drop(app.update(Message::ChatUi(Action::Command(target, command.clone()))));
                let first_id = chat_runtime(&app, card)
                    .commands
                    .in_flight()
                    .expect("history command in flight")
                    .id;

                drop(app.update(Message::ChatUi(Action::Interrupt(target))));
                let commands = &chat_runtime(&app, card).commands;
                let stop_id = commands
                    .ahead
                    .as_ref()
                    .expect("Stop must dispatch immediately ahead of in-flight history command")
                    .id;
                assert_ne!(stop_id, first_id);
                assert!(commands.stopping());
                assert_eq!(commands.waiting(), 0);
                assert_eq!(commands.in_flight().unwrap().id, first_id);

                let order = if stop_finishes_first {
                    [stop_id, first_id]
                } else {
                    [first_id, stop_id]
                };
                for id in order {
                    drop(app.update(Message::ChatUi(Action::CommandFinished(target, id, Ok(())))));
                }
                let runtime = chat_runtime(&app, card);
                assert!(runtime.commands.is_idle());
                assert!(!runtime.commands.stopping());
                assert_eq!(runtime.error, None);
            }
        }
    }
}
