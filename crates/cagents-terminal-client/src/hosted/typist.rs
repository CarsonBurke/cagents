//! What this view typed into its terminal and may have to send again.
//!
//! The view is a [writer](cagents::terminal::typing). Everything that has to
//! arrive once gets a number and is kept until the daemon says that it is
//! settled, which is later than its answer: that only means that the daemon has
//! it, and it can die before the program does. A daemon that is met anew says
//! what is settled, and gets the rest again.
//!
//! A daemon without a record of this view, or without records at all, leaves
//! only what the last connection told. What a daemon answered is done, what it
//! turned away or left behind with its last word goes to the next one, and the
//! rest may have arrived or not. That is never sent again: a second Enter can
//! run a command twice.

use std::collections::VecDeque;

use cagents::{
    model::TerminalId,
    terminal::{
        KeyAction, MouseAction, MouseButton,
        typing::{Known, NumberedInput, TypedInput, Typing, TypingReply},
    },
};
use uuid::Uuid;

use super::ClientCommand;
use crate::key_identity::KeyIdentity;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sent {
    /// No daemon has it.
    No,
    /// Nor has the last one that got it, which did nothing with it.
    TurnedAway,
    /// Over this connection, and not answered yet.
    Unanswered,
    /// Over one that ended with neither an answer nor the last word.
    Unknown,
    /// A daemon has it, and has yet to say that it is settled.
    Taken,
}

#[derive(Debug)]
struct Kept {
    number: u64,
    command: ClientCommand,
    /// The number of the press that this releases.
    press: Option<u64>,
    /// The one before it that the daemon was told of, 0 for none.
    after: u64,
    /// That one was refused for good, so this one is not to arrive either.
    orphaned: bool,
    /// It overtook what was typed before it.
    interrupts: bool,
    sent: Sent,
}

impl Kept {
    fn is_waiting(&self) -> bool {
        matches!(self.sent, Sent::No | Sent::TurnedAway)
    }

    /// Whether it counts among what was typed and isn't answered.
    fn is_open(&self) -> bool {
        self.sent != Sent::Taken && self.command.is_typed()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Held {
    Key(KeyIdentity),
    Button(MouseButton),
}

impl Held {
    /// What `command` holds down, or lets go of.
    fn by(command: &ClientCommand) -> Option<(Self, bool)> {
        match command {
            ClientCommand::Key(key) if key.action != KeyAction::Tap => {
                Some((Self::Key(key.into()), key.action != KeyAction::Release))
            }
            ClientCommand::Mouse(mouse) => mouse
                .button
                .map(|button| (Self::Button(button), mouse.action != MouseAction::Release)),
            _ => None,
        }
    }
}

/// What hearing from a daemon, or its silence, says of the things typed.
#[derive(Debug, Default)]
pub(super) struct Account {
    /// How many of them are not unanswered any more.
    pub(super) settled: usize,
    /// How many of them were answered, and are to be answered again.
    pub(super) reopened: usize,
    /// One of them may be missing.
    pub(super) lost: bool,
    /// The terminal runs another program, for which nothing here was meant.
    pub(super) replaced: bool,
    /// What no daemon has, to go out before anything typed later.
    pub(super) untaken: Vec<ClientCommand>,
}

#[derive(Debug)]
pub(super) struct Typist {
    writer: Uuid,
    /// The number of what is typed next.
    next: u64,
    /// In the order of their numbers, some of which can be missing.
    kept: VecDeque<Kept>,
    /// What the terminal ran when the daemon was last met.
    execution: Option<Uuid>,
    /// The highest number of which the person knows that it may be missing.
    uncertain: u64,
    /// What is held down, and the number of its press, not of its repeats.
    down: Vec<(Held, u64)>,
    /// What came before this number is no business of the daemon met last.
    met: u64,
}

impl Typist {
    pub(super) fn new() -> Self {
        Self {
            writer: Uuid::new_v4(),
            next: 1,
            kept: VecDeque::new(),
            execution: None,
            uncertain: 0,
            down: Vec::new(),
            met: 1,
        }
    }

    /// Whether `command` has to arrive once. Of where the mouse moved only the
    /// newest counts, and turning its wheel moves what is on screen now.
    pub(super) fn takes(command: &ClientCommand) -> bool {
        match command {
            ClientCommand::Input(_) | ClientCommand::Paste(..) | ClientCommand::Key(_) => true,
            ClientCommand::Mouse(input) => {
                input.action != MouseAction::Motion
                    && !matches!(
                        input.button,
                        None | Some(MouseButton::WheelUp | MouseButton::WheelDown)
                    )
            }
            _ => false,
        }
    }

    /// The lowest number that is still kept, or the next one.
    fn first(&self) -> u64 {
        self.kept.front().map_or(self.next, |kept| kept.number)
    }

    /// What a daemon is asked before it is sent anything typed.
    pub(super) fn meeting(&self, terminal: TerminalId) -> Typing {
        Typing {
            terminal,
            writer: self.writer,
            first: self.first(),
            input: None,
        }
    }

    /// The answer to [`Self::meeting`]. What is kept from here on is what this
    /// daemon has to get.
    pub(super) fn met(&mut self, reply: TypingReply) -> Account {
        let another = self
            .execution
            .is_some_and(|execution| execution != reply.execution);
        let mut account = if another {
            self.replaced()
        } else if reply.known.before {
            self.resume(reply.known)
        } else {
            self.unrecorded()
        };
        for kept in &mut self.kept {
            account.reopened += usize::from(kept.command.is_typed() && kept.sent == Sent::Taken);
            kept.sent = Sent::No;
        }
        self.execution = Some(reply.execution);
        self.met = self.first();
        account
    }

    /// The terminal runs another program than the one this was typed for.
    pub(super) fn replaced(&mut self) -> Account {
        self.execution = None;
        self.down.clear();
        Account {
            replaced: true,
            ..self.give_up()
        }
    }

    fn resume(&mut self, known: Known) -> Account {
        let mut account = Account::default();
        if self.may_miss(known) {
            account.lost = true;
            // The daemon still gets the one it is about, which can be a paste
            // that the program has to see the end of, and what lets go of a
            // key or button that the program may hold down.
            let (kept, dropped): (VecDeque<_>, VecDeque<_>) = std::mem::take(&mut self.kept)
                .into_iter()
                .partition(|kept| {
                    let had = known.uncertain.max(known.through);
                    kept.number <= known.uncertain || kept.press.is_some_and(|press| press <= had)
                });
            self.kept = kept;
            for kept in dropped {
                account.settled += usize::from(kept.is_open());
                self.release(kept.number);
            }
        }
        // Turned away and settled all the same: an interrupt dropped it.
        self.owe_again(|kept| kept.number <= known.through && kept.sent == Sent::TurnedAway);
        account.settled += self.settle(known.through);
        account
    }

    /// Whether `known` says of something typed that it may be missing, and the
    /// person doesn't know yet.
    fn may_miss(&mut self, known: Known) -> bool {
        if known.uncertain <= self.uncertain {
            return false;
        }
        self.uncertain = known.uncertain;
        self.position(known.uncertain)
            .is_none_or(|index| self.kept[index].command.is_typed())
    }

    /// Goes by what the connections told alone.
    pub(super) fn unrecorded(&mut self) -> Account {
        let unknown = |kept: &Kept| kept.sent == Sent::Unknown && kept.command.is_typed();
        if self.kept.iter().any(unknown) {
            return self.give_up();
        }
        Account {
            untaken: std::mem::take(&mut self.kept)
                .into_iter()
                .filter(Kept::is_waiting)
                .map(|kept| kept.command)
                .collect(),
            ..Account::default()
        }
    }

    fn give_up(&mut self) -> Account {
        let settled = self.kept.iter().filter(|kept| kept.is_open()).count();
        self.kept.clear();
        Account {
            settled,
            lost: settled > 0,
            ..Account::default()
        }
    }

    fn settle(&mut self, through: u64) -> usize {
        let mut settled = 0;
        while let Some(kept) = self.kept.pop_front_if(|kept| kept.number <= through) {
            settled += usize::from(kept.is_open());
        }
        settled
    }

    /// Numbers the releases anew that are among what an interrupt `dropped`.
    /// Each is still owed for a press that wasn't dropped with it, unless that
    /// is down again by now.
    fn owe_again(&mut self, dropped: impl Fn(&Kept) -> bool) {
        let dropped: Vec<_> = self
            .kept
            .iter()
            .filter(|kept| dropped(kept))
            .map(|kept| (kept.number, kept.press))
            .collect();
        let is_dropped = |number: u64| dropped.iter().any(|(dropped, _)| *dropped == number);
        for (number, press) in &dropped {
            if press.is_some_and(|press| !is_dropped(press))
                && !self.is_pressed_after(*number, is_dropped)
                && let Some(index) = self.position(*number)
                && let Some(kept) = self.kept.remove(index)
            {
                let number = self.next;
                self.next += 1;
                self.queue(number, kept.command, kept.press);
            }
        }
    }

    /// Whether what `release` lets go of was pressed again after it, by a press
    /// that isn't dropped.
    fn is_pressed_after(&self, release: u64, is_dropped: impl Fn(u64) -> bool) -> bool {
        let command = |number| Some(&self.kept[self.position(number)?].command);
        let Some((held, _)) = command(release).and_then(Held::by) else {
            return false;
        };
        self.kept.iter().any(|later| {
            later.number > release
                && !is_dropped(later.number)
                && Held::by(&later.command) == Some((held, true))
        })
    }

    fn position(&self, number: u64) -> Option<usize> {
        self.kept
            .binary_search_by_key(&number, |kept| kept.number)
            .ok()
    }

    /// Nothing is held down by this press.
    fn release(&mut self, press: u64) {
        self.down.retain(|(_, number)| *number != press);
    }

    /// Gives `command`, which this [takes](Self::takes), the next number.
    pub(super) fn keep(&mut self, command: ClientCommand) {
        let number = self.next;
        self.next += 1;
        let press = Held::by(&command).and_then(|(held, pressed)| {
            let earlier = self
                .down
                .iter()
                .position(|(down, _)| *down == held)
                .map(|index| self.down.swap_remove(index).1);
            if !pressed {
                return earlier;
            }
            let repeats =
                matches!(&command, ClientCommand::Key(key) if key.action == KeyAction::Repeat);
            self.down
                .push((held, earlier.filter(|_| repeats).unwrap_or(number)));
            None
        });
        self.queue(number, command, press);
    }

    fn queue(&mut self, number: u64, command: ClientCommand, press: Option<u64>) {
        self.kept.push_back(Kept {
            number,
            command,
            press,
            after: 0,
            orphaned: false,
            interrupts: false,
            sent: Sent::No,
        });
    }

    /// The next one that the daemon has to get, which counts as sent from here
    /// on.
    pub(super) fn send(&mut self, terminal: TerminalId) -> Option<(u64, Typing)> {
        let index = self.kept.iter().position(Kept::is_waiting)?;
        let kept = &self.kept[index];
        let held = kept.press.is_some_and(|press| press < self.met);
        let input = match kept.command.clone() {
            ClientCommand::Input(bytes) => TypedInput::Bytes(bytes),
            ClientCommand::Paste(text, origin) => TypedInput::Paste { text, origin },
            ClientCommand::Key(key) if held => TypedInput::HeldKey(key),
            ClientCommand::Key(key) => TypedInput::Key(key),
            ClientCommand::Mouse(mouse) if held => TypedInput::HeldButton(mouse),
            ClientCommand::Mouse(mouse) => TypedInput::Mouse(mouse),
            other => unreachable!("{} is never kept", other.operation()),
        };
        let number = kept.number;
        // An interrupt overtakes what waits, whatever became of that.
        let interrupts = input.is_interrupt();
        let after = match index.checked_sub(1) {
            Some(before) if !interrupts => self.kept[before].number,
            _ => 0,
        };
        let kept = &mut self.kept[index];
        kept.sent = Sent::Unanswered;
        (kept.after, kept.orphaned) = (after, false);
        kept.interrupts = interrupts;
        Some((
            number,
            Typing {
                terminal,
                writer: self.writer,
                first: self.first(),
                input: Some(NumberedInput {
                    number,
                    after,
                    execution: self.execution,
                    input,
                }),
            },
        ))
    }

    /// The daemon has the input of this number.
    pub(super) fn answered(&mut self, number: u64, known: Known) -> Account {
        let mut account = Account {
            lost: self.may_miss(known),
            ..Account::default()
        };
        let mut interrupts = false;
        if let Some(index) = self.position(number) {
            let kept = &mut self.kept[index];
            account.settled += usize::from(kept.is_open());
            kept.sent = Sent::Taken;
            interrupts = kept.interrupts;
        }
        if interrupts {
            // The daemon answers in order, so what it hasn't taken by now it
            // had turned away before, and the interrupt dropped that.
            self.owe_again(|kept| kept.number < number && kept.sent != Sent::Taken);
        }
        account.settled += self.settle(known.through);
        account
    }

    /// The daemon did nothing with it, as it lacks the one typed before. If
    /// that was refused for good, so is this one, and given back as such. Else
    /// it is sent again, as is what lets go of a key or button that the program
    /// saw go down.
    pub(super) fn missing(&mut self, number: u64) -> Option<ClientCommand> {
        let kept = &self.kept[self.position(number)?];
        if kept.orphaned {
            if kept.press.is_none() {
                return self.refused(number);
            }
            self.orphan(number);
        }
        self.turned_away(number);
        None
    }

    /// What was sent to follow `number` was typed for what came before that.
    fn orphan(&mut self, number: u64) {
        for kept in &mut self.kept {
            kept.orphaned |= kept.sent == Sent::Unanswered && kept.after == number;
        }
    }

    /// The daemon is ending or not yet up, and did nothing with it.
    pub(super) fn turned_away(&mut self, number: u64) {
        if let Some(index) = self.position(number) {
            self.kept[index].sent = Sent::TurnedAway;
        }
    }

    /// The daemon refused it for good. It is given back as something typed that
    /// is still unanswered.
    pub(super) fn refused(&mut self, number: u64) -> Option<ClientCommand> {
        let index = self.position(number)?;
        self.release(number);
        self.orphan(number);
        for kept in &mut self.kept {
            // The program never saw it go down.
            kept.press = kept.press.filter(|press| *press != number);
        }
        self.kept.remove(index).map(|kept| kept.command)
    }

    /// The connection ended, after the daemon's last word if it `left`.
    pub(super) fn disconnected(&mut self, left: bool) {
        for kept in &mut self.kept {
            if kept.sent == Sent::Unanswered {
                kept.sent = if left {
                    Sent::TurnedAway
                } else {
                    Sent::Unknown
                };
            }
        }
    }
}
