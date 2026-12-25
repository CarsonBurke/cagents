//! What a view asks of its terminal, on its way to the daemon.
//!
//! The daemon can be away for a moment, as while another version of it takes
//! over. What the person types, pastes and clicks meanwhile waits here and goes
//! out in order once the terminal is attached again, after what the last daemon
//! said it hadn't taken. Whatever only says how the view is now, such as its
//! size, waits as its newest state.
//!
//! The outbox takes only so much. Past that it leaves commands in the channel,
//! which fills up and refuses the next one where it is made, so nothing goes
//! missing between two that arrive.

use std::{collections::VecDeque, time::Instant};

use crossbeam_channel::{Receiver, TryRecvError};

use cagents::terminal::{
    MouseAction, MouseButton, RenderSnapshot, TerminalSize, ipc::MAX_INPUT_BYTES,
    ipc::TerminalScroll,
};

use super::ClientCommand;

/// How many commands wait at most. A held key repeats some thirty times a
/// second, which the daemon would have to be away over two minutes to exceed.
const MAX_WAITING: usize = 4096;
/// The most bytes that wait: a few of the longest pastes.
const MAX_WAITING_BYTES: usize = 4 * MAX_INPUT_BYTES;

/// The view as the daemon was last told of it. It keeps that for one
/// connection only, and the view, which outlives connections, says it once.
#[derive(Default)]
struct SentView {
    size: Option<TerminalSize>,
    focused: Option<bool>,
}

/// The view asked to stop, or is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Stopped;

pub(super) struct Outbox {
    commands: Receiver<ClientCommand>,
    waiting: VecDeque<ClientCommand>,
    /// What the waiting input weighs.
    bytes: usize,
    view: SentView,
}

impl Outbox {
    pub(super) fn new(commands: Receiver<ClientCommand>) -> Self {
        Self {
            commands,
            waiting: VecDeque::new(),
            bytes: 0,
            view: SentView::default(),
        }
    }

    /// Where the view's commands arrive. Whoever takes one hands it to
    /// [`Self::keep`] or [`Self::queue`], and only takes one while this
    /// [`Self::has_room`].
    pub(super) fn arriving(&self) -> &Receiver<ClientCommand> {
        &self.commands
    }

    pub(super) fn has_room(&self) -> bool {
        self.waiting.len() < MAX_WAITING && self.bytes < MAX_WAITING_BYTES
    }

    /// Takes in what has arrived while no daemon is attached.
    pub(super) fn keep_arrived(&mut self) -> Result<(), Stopped> {
        while self.has_room() {
            match self.commands.try_recv() {
                Ok(command) => self.keep(command)?,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Err(Stopped),
            }
        }
        Ok(())
    }

    /// Has `command` wait for the next daemon. It is attached to anew, so a
    /// command whose effect that repeats is only noted, and of those that
    /// replace each other the newest stays.
    pub(super) fn keep(&mut self, command: ClientCommand) -> Result<(), Stopped> {
        match &command {
            ClientCommand::Stop => return Err(Stopped),
            ClientCommand::Resize(_) | ClientCommand::Focus(_) => {
                self.view.note(&command);
                return Ok(());
            }
            // The epoch it carries is repeated with the attachment, and a
            // conversation was read on the connection that showed it.
            ClientCommand::AcknowledgeOutput(_) | ClientCommand::AcknowledgeConversation(_) => {
                return Ok(());
            }
            // Turning the wheel moves what is on screen, and by the time the
            // program could hear of it that has changed.
            ClientCommand::Mouse(input)
                if matches!(
                    input.button,
                    Some(MouseButton::WheelUp | MouseButton::WheelDown)
                ) =>
            {
                return Ok(());
            }
            ClientCommand::SetTheme(..) => {
                self.forget(|waiting| matches!(waiting, ClientCommand::SetTheme(..)));
            }
            ClientCommand::Search { .. } => {
                self.forget(|waiting| matches!(waiting, ClientCommand::Search { .. }));
            }
            ClientCommand::Visibility(_)
            | ClientCommand::Hibernate
            | ClientCommand::Resume { .. } => self.forget(|waiting| {
                matches!(
                    waiting,
                    ClientCommand::Visibility(_)
                        | ClientCommand::Hibernate
                        | ClientCommand::Resume { .. }
                )
            }),
            _ => {}
        }
        self.queue(command);
        Ok(())
    }

    fn forget(&mut self, replaced: impl Fn(&ClientCommand) -> bool) {
        self.waiting.retain(|waiting| !replaced(waiting));
    }

    /// Has `command` go out after everything that waits. Of movements that
    /// follow each other only where they led counts.
    pub(super) fn queue(&mut self, command: ClientCommand) {
        match (self.waiting.back_mut(), &command) {
            (
                Some(ClientCommand::Scroll(TerminalScroll::Lines(waiting))),
                ClientCommand::Scroll(TerminalScroll::Lines(more)),
            ) => {
                *waiting = waiting.saturating_add(*more);
                return;
            }
            (Some(ClientCommand::Mouse(waiting)), ClientCommand::Mouse(moved))
                if waiting.action == MouseAction::Motion
                    && moved.action == MouseAction::Motion
                    && waiting.button == moved.button =>
            {
                *waiting = *moved;
                return;
            }
            _ => {}
        }
        self.bytes += command.weight();
        self.waiting.push_back(command);
    }

    /// The next command to send.
    pub(super) fn next(&mut self) -> Option<ClientCommand> {
        if self.waiting.is_empty() {
            loop {
                match self.commands.try_recv() {
                    Ok(command) => self.queue(command),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Some(ClientCommand::Stop),
                }
            }
        }
        let command = self.waiting.pop_front()?;
        self.bytes -= command.weight();
        self.view.note(&command);
        Some(command)
    }

    /// The daemon is gone. `untaken` is what it was sent and said it hadn't
    /// taken, in the order it was sent, which goes to the next one before what
    /// still waited.
    pub(super) fn left(
        &mut self,
        untaken: impl IntoIterator<Item = ClientCommand>,
    ) -> Result<(), Stopped> {
        let waiting = std::mem::take(&mut self.waiting);
        self.bytes = 0;
        for command in untaken.into_iter().chain(waiting) {
            self.keep(command)?;
        }
        Ok(())
    }

    /// The commands that give a new connection the view the last one had,
    /// scrolled as in `frame`, the last one shown.
    pub(super) fn view(&self, frame: &RenderSnapshot) -> impl Iterator<Item = ClientCommand> {
        let scroll = frame.scroll;
        let scrolled = scroll.scrollable() && scroll.offset < scroll.max_offset();
        [
            self.view.size.map(ClientCommand::Resize),
            scrolled.then_some(ClientCommand::Scroll(TerminalScroll::Row(scroll.offset))),
            self.view.focused.map(ClientCommand::Focus),
        ]
        .into_iter()
        .flatten()
    }
}

impl SentView {
    fn note(&mut self, command: &ClientCommand) {
        match command {
            ClientCommand::Resize(size) => self.size = Some(*size),
            ClientCommand::Focus(focused) => self.focused = Some(*focused),
            _ => {}
        }
    }
}
