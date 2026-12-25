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

use std::collections::VecDeque;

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
            ClientCommand::Mouse(input) => {
                // Turning the wheel moves what is on screen, and by the time
                // the program could hear of it that has changed.
                if matches!(
                    input.button,
                    Some(MouseButton::WheelUp | MouseButton::WheelDown)
                ) {
                    return Ok(());
                }
                // Of movements that follow each other where they led counts.
                if input.action == MouseAction::Motion
                    && let Some(ClientCommand::Mouse(waiting)) = self.waiting.back_mut()
                    && waiting.action == MouseAction::Motion
                    && waiting.button == input.button
                {
                    *waiting = *input;
                    return Ok(());
                }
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

    /// Drops what the person did for the program that the terminal ran, and
    /// returns how many things typed were among it.
    pub(super) fn forget_input(&mut self) -> Result<usize, Stopped> {
        let mut typed = 0;
        loop {
            self.keep_arrived()?;
            // More can wait in the channel once this one is full.
            let was_full = !self.has_room();
            typed += self.waiting.iter().filter(|it| it.is_typed()).count();
            self.forget(ClientCommand::is_input);
            self.bytes = self.waiting.iter().map(ClientCommand::weight).sum();
            if !was_full || !self.has_room() {
                return Ok(typed);
            }
        }
    }

    /// Has `commands` go out before everything that waits.
    pub(super) fn precede(&mut self, commands: Vec<ClientCommand>) {
        for command in commands.into_iter().rev() {
            self.bytes += command.weight();
            self.waiting.push_front(command);
        }
    }

    /// Has `command` go out after everything that waits. Scrolling that follows
    /// scrolling adds to it.
    pub(super) fn queue(&mut self, command: ClientCommand) {
        if let ClientCommand::Scroll(TerminalScroll::Lines(more)) = &command
            && let Some(ClientCommand::Scroll(TerminalScroll::Lines(waiting))) =
                self.waiting.back_mut()
        {
            *waiting = waiting.saturating_add(*more);
            return;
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

#[cfg(test)]
mod tests {
    use crossbeam_channel::{Sender, TrySendError};

    use cagents::terminal::{KeyModifiers, MouseInput, PasteOrigin};

    use super::*;

    fn outbox(capacity: usize) -> (Sender<ClientCommand>, Outbox) {
        let (commands, arriving) = crossbeam_channel::bounded(capacity);
        (commands, Outbox::new(arriving))
    }

    fn typed(number: usize) -> ClientCommand {
        ClientCommand::Input(number.to_string().into_bytes())
    }

    /// Everything that goes out until nothing waits.
    fn sent(outbox: &mut Outbox) -> Vec<String> {
        std::iter::from_fn(|| outbox.next())
            .map(|command| match command {
                ClientCommand::Input(bytes) => String::from_utf8(bytes).unwrap(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    /// The person is told at the key that doesn't fit, and everything before it
    /// arrives: nothing goes missing in the middle.
    #[test]
    fn what_no_longer_fits_is_refused_where_it_is_typed() {
        const CHANNEL: usize = 8;
        let (commands, mut outbox) = outbox(CHANNEL);
        let mut accepted = 0;
        loop {
            match commands.try_send(typed(accepted)) {
                Ok(()) => accepted += 1,
                Err(TrySendError::Full(_)) => {
                    outbox.keep_arrived().unwrap();
                    if !outbox.has_room() && commands.is_full() {
                        break;
                    }
                }
                Err(TrySendError::Disconnected(_)) => unreachable!("the outbox has the receiver"),
            }
        }
        assert_eq!(accepted, MAX_WAITING + CHANNEL);
        let expected: Vec<_> = (0..accepted).map(|number| number.to_string()).collect();
        assert_eq!(sent(&mut outbox), expected);
        assert!(outbox.has_room());
    }

    #[test]
    fn a_few_long_pastes_fill_it_too() {
        let (_commands, mut outbox) = outbox(1);
        let paste = || ClientCommand::Paste("x".repeat(MAX_INPUT_BYTES), PasteOrigin::Clipboard);
        for _ in 0..MAX_WAITING_BYTES / MAX_INPUT_BYTES {
            assert!(outbox.has_room());
            outbox.keep(paste()).unwrap();
        }
        assert!(!outbox.has_room());
        outbox.next().unwrap();
        assert!(outbox.has_room());
    }

    #[test]
    fn what_a_daemon_did_not_take_goes_before_what_waited() {
        let (commands, mut outbox) = outbox(8);
        for number in 1..=4 {
            commands.try_send(typed(number)).unwrap();
        }
        let first = [outbox.next().unwrap(), outbox.next().unwrap()];
        outbox.left(first).unwrap();
        commands.try_send(typed(5)).unwrap();
        assert_eq!(sent(&mut outbox), ["1", "2", "3", "4", "5"]);
        assert_eq!(outbox.bytes, 0);
    }

    #[test]
    fn a_view_that_is_gone_stops_it_wherever_it_waits() {
        let (commands, mut waiting) = outbox(1);
        drop(commands);
        assert_eq!(waiting.keep_arrived(), Err(Stopped));
        assert!(matches!(waiting.next(), Some(ClientCommand::Stop)));
        let (_commands, mut waiting) = outbox(1);
        assert_eq!(waiting.keep(ClientCommand::Stop), Err(Stopped));
    }

    #[test]
    fn only_the_newest_of_what_says_how_the_view_is_waits() {
        let (_commands, mut outbox) = outbox(1);
        let size = |columns| TerminalSize {
            columns,
            rows: 10,
            cell_width_px: 8,
            cell_height_px: 16,
        };
        let search = |request| ClientCommand::Search {
            request,
            query: "text".into(),
            case_sensitive: false,
        };
        let moved = |x| {
            ClientCommand::Mouse(MouseInput {
                action: MouseAction::Motion,
                button: Some(MouseButton::Left),
                modifiers: KeyModifiers::default(),
                x,
                y: 1.0,
                screen_width: 80,
                screen_height: 24,
                cell_width: 1,
                cell_height: 1,
                any_button_pressed: true,
            })
        };
        for command in [
            ClientCommand::Focus(true),
            search(1),
            ClientCommand::Resize(size(100)),
            typed(1),
            ClientCommand::Hibernate,
            moved(1.0),
            moved(2.0),
            search(2),
            ClientCommand::AcknowledgeOutput(4),
            ClientCommand::Scroll(TerminalScroll::Lines(3)),
            ClientCommand::Scroll(TerminalScroll::Lines(-1)),
            ClientCommand::Resize(size(120)),
            ClientCommand::Resume { visible: true },
            ClientCommand::Focus(false),
        ] {
            outbox.keep(command).unwrap();
        }
        let view: Vec<_> = outbox.view(&RenderSnapshot::empty()).collect();
        assert!(matches!(
            view.as_slice(),
            [ClientCommand::Resize(newest), ClientCommand::Focus(false)] if *newest == size(120)
        ));
        let waiting: Vec<_> = std::iter::from_fn(|| outbox.next()).collect();
        assert!(
            matches!(
                waiting.as_slice(),
                [
                    ClientCommand::Input(_),
                    ClientCommand::Mouse(MouseInput { x, .. }),
                    ClientCommand::Search { request: 2, .. },
                    ClientCommand::Scroll(TerminalScroll::Lines(2)),
                    ClientCommand::Resume { visible: true },
                ] if *x == 2.0
            ),
            "{waiting:?}"
        );
    }
}
