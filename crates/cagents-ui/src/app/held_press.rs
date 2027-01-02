//! A press the app can't act on yet waits for the one thing in its way, and is
//! then carried out by itself, rather than refused for the person to repeat.
//!
//! While it waits its notice says what will happen and when, with the way to
//! call it off. It is carried out once, and not at all if what it was made on
//! has gone or has been replaced. Nothing is assumed of what it meets by then:
//! it goes through the same checks, and asks the same questions, as one made
//! at that moment. A chat's close that only its shared views hold up waits
//! shorter and says nothing; see [`chat_close`](super::chat_close).
use super::branch_ui::{Comparison, HeldStage};
use super::*;
use crate::model::TerminalId;

/// What keeps a terminal from closing yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CloseWait {
    /// It is starting, so there is nothing to stop yet, or to ask about.
    Start,
    /// This window can't tell yet whether another one shows it.
    Views,
}

/// A press that waits.
pub(super) enum Press {
    /// Close, on a terminal's pane.
    Close {
        card: CardId,
        terminal: TerminalId,
        /// Whether it closes without asking what its terminal runs.
        unasked: bool,
        /// Whether its tab was closed, which only puts an agent at work away.
        tab: bool,
        wait: CloseWait,
    },
    /// Staging or unstaging a file, which Git is too busy for.
    Stage(HeldStage),
    /// Opening a comparison of a file whose editor is saving or reading it.
    /// It replaces what that editor shows, so it goes once the person has
    /// gone to another pane.
    Compare {
        comparison: Comparison,
        focused: Option<CardId>,
    },
}

/// Whether a press still waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    Waits,
    Ready,
    /// What it was made on has gone, or is something else now.
    Gone,
}

impl Press {
    /// Whether `self`, made later, takes `earlier`'s place.
    fn replaces(&self, earlier: &Self) -> bool {
        match (self, earlier) {
            (Self::Close { card, .. }, Self::Close { card: other, .. }) => card == other,
            (Self::Stage(stage), Self::Stage(other)) => stage.same_file(other),
            (Self::Compare { .. }, Self::Compare { .. }) => true,
            _ => false,
        }
    }

    /// What calling it off does, as its notice's button and for someone who
    /// hears that alone.
    fn call_off(&self) -> (&'static str, &'static str) {
        match self {
            Self::Close { .. } => ("Keep open", "Keep this terminal open"),
            Self::Stage(stage) if stage.stages() => ("Don't stage", "Leave this file unstaged"),
            Self::Stage(_) => ("Don't unstage", "Leave this file staged"),
            Self::Compare { .. } => ("Don't open", "Don't open this comparison"),
        }
    }
}

struct Held {
    id: u64,
    press: Press,
}

#[derive(Default)]
pub(super) struct State {
    held: Vec<Held>,
    last: u64,
}

#[derive(Debug, Clone, Copy)]
pub enum Action {
    /// What the press waited for is over.
    Carry(u64),
    /// The person called it off.
    CallOff(u64),
}

impl Cagents {
    /// Holds `press` until what it waits for is over. `message` says what will
    /// happen then.
    pub(super) fn hold_press(&mut self, press: Press, message: String) {
        let replaced: Vec<u64> = self
            .held_presses
            .held
            .extract_if(.., |held| press.replaces(&held.press))
            .map(|held| held.id)
            .collect();
        for id in replaced {
            self.resolve_notice(NoticeKey::HeldPress(id));
        }
        self.held_presses.last += 1;
        let id = self.held_presses.last;
        self.held_presses.held.push(Held { id, press });
        self.status = Some(TransientNotice::progress(
            Raised::Asked,
            NoticeKey::HeldPress(id),
            message,
        ));
    }

    /// Holds Close on the terminal in `card`, which still can't close for
    /// `wait`. It asks again what it has to unless it is `unasked`.
    pub(super) fn hold_close(&mut self, card: CardId, wait: CloseWait, unasked: bool) {
        let Some(CardState {
            kind: CardKind::Terminal(session),
            ..
        }) = self.card_state(card)
        else {
            return;
        };
        let press = Press::Close {
            card,
            terminal: session.id,
            unasked,
            tab: false,
            wait,
        };
        self.resolve_notice(NoticeKey::CloseKept(card));
        let name = self
            .notice_pane_name(card)
            .unwrap_or_else(|| "This terminal".to_owned());
        self.hold_press(
            press,
            match wait {
                CloseWait::Start => format!("{name} will close once it has started."),
                CloseWait::Views => {
                    format!("{name} will close once Cagents has finished connecting.")
                }
            },
        );
    }

    /// The close of `card`, if it was just held, was of its tab.
    pub(super) fn held_close_is_of_tab(&mut self, closed: CardId) {
        for held in &mut self.held_presses.held {
            if let Press::Close { card, tab, .. } = &mut held.press
                && *card == closed
            {
                *tab = true;
            }
        }
    }

    /// Whether `card` closes by itself once it can.
    pub(super) fn close_held(&self, card: CardId) -> bool {
        self.held_presses
            .held
            .iter()
            .any(|held| matches!(held.press, Press::Close { card: closing, .. } if closing == card))
    }

    /// Whether a press waits for something that ends soon, which an update
    /// taking the window now would forget. A background service that doesn't
    /// answer is no reason to stay on this version, nor is a file left to be
    /// looked at.
    pub(super) fn presses_held(&self) -> bool {
        self.held_presses.held.iter().any(|held| match held.press {
            Press::Close { wait, .. } => {
                wait == CloseWait::Start && !self.daemon_health_ui.health.unavailable()
            }
            Press::Stage(_) => true,
            Press::Compare { .. } => false,
        })
    }

    /// Whether any press waits, for whatever it waits.
    #[cfg(test)]
    pub(super) fn holds_a_press(&self) -> bool {
        !self.held_presses.held.is_empty()
    }

    fn press_standing(&self, press: &Press) -> Standing {
        let waits = match press {
            Press::Close {
                card,
                terminal,
                wait,
                ..
            } => {
                let same = self.card_state(*card).is_some_and(|state| {
                    state.existence.is_open()
                        && matches!(&state.kind, CardKind::Terminal(session)
                            if session.id == *terminal)
                });
                if !same {
                    return Standing::Gone;
                }
                match wait {
                    CloseWait::Start => {
                        self.terminal_start_in_flight(*card) || self.terminal_start_unsettled(*card)
                    }
                    CloseWait::Views => self.terminal_views_unanswered(*card),
                }
            }
            Press::Stage(stage) => {
                if !self.stages_from_open(stage.key()) {
                    return Standing::Gone;
                }
                self.index_change_waits(stage.key())
            }
            Press::Compare {
                comparison,
                focused,
            } => {
                if self.workspace.focused() != *focused {
                    return Standing::Gone;
                }
                self.comparison_waits(comparison)
            }
        };
        if waits {
            Standing::Waits
        } else {
            Standing::Ready
        }
    }

    /// Drops held presses whose target has gone, and the task that carries out
    /// those that wait no longer. Runs after every update, as each wait ends in
    /// several places.
    pub(super) fn settle_held_presses(&mut self) -> Task<Message> {
        if self.held_presses.held.is_empty() {
            return Task::none();
        }
        let standing: Vec<(u64, Standing)> = self
            .held_presses
            .held
            .iter()
            .map(|held| (held.id, self.press_standing(&held.press)))
            .collect();
        let covered = self.held_presses_covered();
        let mut ready = Vec::new();
        for (id, standing) in standing {
            match standing {
                Standing::Gone => drop(self.take_held_press(id)),
                Standing::Ready if !covered => {
                    ready.push(cosmic::task::message(Message::HeldPress(Action::Carry(id))));
                }
                Standing::Ready | Standing::Waits => {}
            }
        }
        Task::batch(ready)
    }

    /// Whether the person is in the middle of something else, which the press
    /// could change under them, or an update is about to take the window.
    fn held_presses_covered(&self) -> bool {
        self.modal_is_open()
            || self.chrome_ui.is_open()
            || self.palette.is_open()
            || self.window_exit.update_prepared
    }

    fn take_held_press(&mut self, id: u64) -> Option<Press> {
        let held = &mut self.held_presses.held;
        let at = held.iter().position(|held| held.id == id)?;
        let press = held.remove(at).press;
        self.resolve_notice(NoticeKey::HeldPress(id));
        Some(press)
    }

    /// The way to call off the press `id`'s notice is about.
    pub(super) fn held_press_action(
        &self,
        id: u64,
        control: String,
    ) -> Option<notice_row::NoticeAction> {
        let held = self.held_presses.held.iter().find(|held| held.id == id)?;
        let (label, name) = held.press.call_off();
        Some(notice_row::NoticeAction::new(
            label,
            name,
            control,
            Message::HeldPress(Action::CallOff(id)),
        ))
    }

    pub(super) fn update_held_press(&mut self, action: Action) -> Task<Message> {
        let id = match action {
            Action::CallOff(id) => {
                drop(self.take_held_press(id));
                return Task::none();
            }
            Action::Carry(id) => id,
        };
        // Something may have begun, or opened, since this was sent.
        let ready = self
            .held_presses
            .held
            .iter()
            .find(|held| held.id == id)
            .is_some_and(|held| self.press_standing(&held.press) == Standing::Ready)
            && !self.held_presses_covered();
        if !ready {
            return Task::none();
        }
        match self.take_held_press(id) {
            Some(Press::Close {
                card, unasked, tab, ..
            }) => {
                if tab && let Some(away) = self.put_away(card) {
                    return away;
                }
                self.reset_shared_removal_for_new_close(card);
                let closing = self.continue_card_close(card, unasked);
                if tab {
                    self.held_close_is_of_tab(card);
                }
                closing
            }
            Some(Press::Stage(stage)) => self.stage_held(stage),
            Some(Press::Compare { comparison, .. }) => self.open_comparison(comparison).0,
            None => Task::none(),
        }
    }
}
