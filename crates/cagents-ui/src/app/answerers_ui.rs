//! The linked computers whose bots answer the permission prompts of the
//! computer this window works with. Its daemon keeps them, so it is asked for
//! them and to stop one, whether or not that one can be reached.

use super::*;
use cagents::{
    automations::prompts::remote::{Answerer, Answering},
    device_service::Unanswered,
    terminal_ipc::named::{DeviceAnswerers, DeviceAnswerersReply},
};
use cagents_ui_settings::{Answerers, Answers};

/// How long a request may take, with the connection it's made on.
const WAIT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug)]
pub enum Action {
    Ask(Answering),
    Answered {
        number: u64,
        result: Result<Vec<Answerer>, Unanswered>,
    },
}

#[derive(Default)]
pub(super) struct State {
    shown: Shown,
    /// Counts requests, so an answer to an abandoned one is told apart.
    number: u64,
    pending: Option<(Answering, CancellationToken)>,
    /// The computer to be stopped last, until the daemon says that it is.
    stopping: Option<uuid::Uuid>,
}

#[derive(Default)]
enum Shown {
    /// Nobody looks at them, or the daemon can't be reached. They're read anew
    /// when someone does.
    #[default]
    Closed,
    Reading,
    /// Its cagents knows of none.
    None,
    Unread,
    Known {
        /// Those that may answer and those stopped since the page was opened,
        /// each staying where it is.
        computers: Vec<Answerer>,
        allowed: BTreeSet<uuid::Uuid>,
    },
}

impl State {
    fn ask(&mut self, request: Answering) -> Task<Message> {
        self.abandon();
        self.number += 1;
        let number = self.number;
        let cancel = CancellationToken::new();
        self.pending = Some((request.clone(), cancel.clone()));
        cosmic::task::future(async move {
            let asked = tokio::task::spawn_blocking(move || {
                crate::device_service::request_named(
                    DeviceAnswerers(request),
                    WAIT,
                    &cancel,
                    "can’t show which computers answer its permission prompts",
                )
            });
            let result = match asked.await {
                Ok(result) => result.map(|DeviceAnswerersReply(answerers)| answerers),
                Err(error) => Err(Unanswered::Unreached(error.to_string())),
            };
            Message::Answerers(Action::Answered { number, result })
        })
    }

    fn update(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Ask(Answering::Read) if matches!(self.shown, Shown::Unread) => self.read(),
            Action::Ask(Answering::Stop { peer }) if self.may_stop(peer) => {
                self.stopping = Some(peer);
                self.ask(Answering::Stop { peer })
            }
            Action::Ask(_) => Task::none(),
            Action::Answered { number, result } => self.answered(number, result),
        }
    }

    fn read(&mut self) -> Task<Message> {
        self.shown = Shown::Reading;
        self.ask(Answering::Read)
    }

    fn may_stop(&self, peer: uuid::Uuid) -> bool {
        let Shown::Known { allowed, .. } = &self.shown else {
            return false;
        };
        self.pending.is_none() && allowed.contains(&peer)
    }

    fn answered(
        &mut self,
        number: u64,
        result: Result<Vec<Answerer>, Unanswered>,
    ) -> Task<Message> {
        if number != self.number {
            return Task::none();
        }
        let Some((request, _)) = self.pending.take() else {
            return Task::none();
        };
        match result {
            Ok(answerers) => self.know(answerers),
            Err(error) => {
                tracing::warn!(%error, ?request, "Couldn't ask which computers answer the prompts");
                match (&request, error) {
                    // It may have stopped it and not got to say so.
                    (Answering::Stop { .. }, Unanswered::Unreached(_)) => {
                        return self.ask(Answering::Read);
                    }
                    (Answering::Stop { .. }, _) => {}
                    (Answering::Read, Unanswered::Outdated(_)) => self.shown = Shown::None,
                    (Answering::Read, _) => self.shown = Shown::Unread,
                }
            }
        }
        Task::none()
    }

    fn know(&mut self, answerers: Vec<Answerer>) {
        let allowed: BTreeSet<_> = answerers.iter().map(|answerer| answerer.peer).collect();
        self.stopping.take_if(|peer| !allowed.contains(peer));
        let mut computers = match std::mem::take(&mut self.shown) {
            Shown::Known { computers, .. } => computers,
            _ => Vec::new(),
        };
        for answerer in answerers {
            match computers
                .iter_mut()
                .find(|known| known.peer == answerer.peer)
            {
                Some(known) => *known = answerer,
                None => computers.push(answerer),
            }
        }
        self.shown = Shown::Known { computers, allowed };
    }

    fn abandon(&mut self) {
        if let Some((_, cancel)) = self.pending.take() {
            cancel.cancel();
        }
    }

    /// Reads them as they come into view, and forgets them as they leave it.
    /// Leaving doesn't take a stop back.
    fn settle(&mut self, visible: bool) -> Task<Message> {
        let changing = matches!(&self.pending, Some((Answering::Stop { .. }, _)));
        match (&self.shown, visible) {
            (Shown::Closed, true) => return self.read(),
            (Shown::Closed, false) | (_, true) => {}
            (_, false) if changing => {}
            (_, false) => {
                self.abandon();
                self.stopping = None;
                self.shown = Shown::Closed;
            }
        }
        Task::none()
    }

    fn shown(&self) -> Answerers<'_> {
        let (computers, allowed) = match &self.shown {
            Shown::Closed | Shown::Reading | Shown::None => return Answerers::Unsaid,
            Shown::Unread => return Answerers::Unread,
            Shown::Known { computers, allowed } => (computers, allowed),
        };
        let stands = |peer| {
            if !allowed.contains(&peer) {
                Answers::Stopped
            } else if self.pending.is_none() && self.stopping == Some(peer) {
                Answers::NotStopped
            } else {
                Answers::Yes {
                    waits: self.pending.is_some(),
                }
            }
        };
        let computers = computers.iter();
        Answerers::Known(
            computers
                .map(|computer| (computer, stands(computer.peer)))
                .collect(),
        )
    }
}

impl Cagents {
    pub(super) fn update_answerers(&mut self, action: Action) -> Task<Message> {
        self.settings_ui.answerers.update(action)
    }

    pub(super) fn sync_answerers(&mut self) -> Task<Message> {
        let visible = (self.settings_ui.category == SettingsCategory::NativeChat
            || !self.settings_ui.search.trim().is_empty())
            && self.settings_visible()
            && !self.daemon_out_of_reach();
        self.settings_ui.answerers.settle(visible)
    }

    pub(super) fn answerers(&self) -> Answerers<'_> {
        self.settings_ui.answerers.shown()
    }
}

#[cfg(test)]
mod tests;
