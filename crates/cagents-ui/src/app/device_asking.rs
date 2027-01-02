//! What a device's window reads and changes in the device's own settings. Its
//! daemon is asked, and only what it confirmed is shown.

use super::*;
use cagents::device_service::Unanswered;
use std::collections::VecDeque;

/// How long a request may take, with the connection it's made on.
const WAIT: Duration = Duration::from_secs(20);

/// What a device's daemon is asked about one part of its settings.
pub(super) trait Question: Clone + PartialEq + std::fmt::Debug + Send + 'static {
    type Reply: Send + 'static;
    /// What the device last confirmed.
    type Known;

    const READ: Self;
    /// What this is about, for the log.
    const ABOUT: &'static str;

    fn ask(self, cancel: &CancellationToken) -> Result<Self::Reply, Unanswered>;

    /// `None` where the device's settings file can't be used.
    fn known(reply: Self::Reply) -> Option<Self::Known>;

    /// Whether the device takes changes to it at all.
    fn changeable(_known: &Self::Known) -> bool {
        true
    }

    fn answered(number: u64, result: Result<Self::Reply, Unanswered>) -> Message;

    /// Whether making this change settles what became of `earlier`.
    fn replaces(&self, _earlier: &Self) -> bool {
        false
    }

    /// What is said of a change that `device` refused.
    fn refused(_device: &str, refusal: String) -> String {
        refusal
    }
}

pub(super) struct Asking<Q: Question> {
    device: String,
    pub(super) shown: Shown<Q::Known>,
    /// Counts requests, so an answer to an abandoned one is told apart.
    pub(super) number: u64,
    pub(super) pending: Option<(Q, CancellationToken)>,
    /// Changes asked for while another was under way.
    next: VecDeque<Q>,
    /// Those of them that the device can no longer be asked for.
    dropped: Vec<Q>,
    pub(super) failed: Option<Failed<Q>>,
}

/// The last change, if the device didn't confirm it.
pub(super) struct Failed<Q> {
    pub(super) request: Q,
    pub(super) message: String,
    /// It was on screen, so leaving the page is done with it.
    seen: bool,
}

pub(super) enum Shown<Known> {
    /// Nobody looks at it. It's read anew when someone does.
    Closed,
    /// The device is out of reach. It's read once the device is back.
    Lost,
    Reading,
    /// What the device last confirmed.
    Known(Known),
    Unreached,
    Outdated(String),
    Refused(String),
    Unusable,
}

impl<Q: Question> Asking<Q> {
    pub(super) fn new(device: String) -> Self {
        Self {
            device,
            shown: Shown::Closed,
            number: 0,
            pending: None,
            next: VecDeque::new(),
            dropped: Vec::new(),
            failed: None,
        }
    }

    /// What the person calls the device.
    pub(super) fn device(&self) -> &str {
        &self.device
    }

    fn ask(&mut self, request: Q) -> Task<Message> {
        self.cancel();
        self.number += 1;
        let number = self.number;
        let cancel = CancellationToken::new();
        self.pending = Some((request.clone(), cancel.clone()));
        cosmic::task::future(async move {
            let asking = {
                let cancel = cancel.clone();
                tokio::task::spawn_blocking(move || request.ask(&cancel))
            };
            let result = match tokio::time::timeout(WAIT, asking).await {
                Ok(Ok(result)) => result,
                Ok(Err(error)) => Err(Unanswered::Unreached(error.to_string())),
                Err(elapsed) => {
                    cancel.cancel();
                    Err(Unanswered::Unreached(elapsed.to_string()))
                }
            };
            Q::answered(number, result)
        })
    }

    fn read(&mut self) -> Task<Message> {
        self.shown = Shown::Reading;
        self.ask(Q::READ)
    }

    /// Asks the device for a change. What it last confirmed stays until it
    /// answers, and no other change is taken meanwhile.
    pub(super) fn change(&mut self, request: Q) -> Task<Message> {
        if self.pending.is_some() {
            return Task::none();
        }
        self.change_after(request)
    }

    /// As [`Self::change`], but one asked for while the device is still
    /// answering follows, as typed text does.
    pub(super) fn change_after(&mut self, request: Q) -> Task<Message> {
        if !matches!(&self.shown, Shown::Known(known) if Q::changeable(known)) {
            return Task::none();
        }
        self.failed = None;
        if self.pending.is_some() {
            self.next.push_back(request);
            return Task::none();
        }
        self.ask(request)
    }

    /// The changes the device hasn't confirmed yet, in order.
    pub(super) fn unconfirmed_changes(&self) -> impl Iterator<Item = &Q> {
        self.pending
            .iter()
            .map(|(request, _)| request)
            .chain(&self.next)
            .filter(|request| **request != Q::READ)
    }

    /// Reads it again where that may help.
    pub(super) fn retry(&mut self) -> Task<Message> {
        match self.shown {
            Shown::Unreached | Shown::Unusable => self.read(),
            _ => Task::none(),
        }
    }

    pub(super) fn answered(
        &mut self,
        number: u64,
        result: Result<Q::Reply, Unanswered>,
    ) -> Task<Message> {
        if number != self.number {
            return Task::none();
        }
        let Some((request, _)) = self.pending.take() else {
            return Task::none();
        };
        let change = request != Q::READ;
        if let Err(error) = &result {
            tracing::warn!(%error, ?request, "The device didn't answer about {}", Q::ABOUT);
        }
        self.shown = match result {
            Ok(reply) => Q::known(reply).map_or(Shown::Unusable, Shown::Known),
            Err(Unanswered::Outdated(outdated)) => Shown::Outdated(outdated),
            Err(Unanswered::Unreached(_)) if change => {
                self.unconfirmed(request);
                // What it last said stays, without a change to make, until the
                // device says what it has now. What was to follow comes then.
                return self.ask(Q::READ);
            }
            Err(Unanswered::Refused(refusal)) if change => {
                let message = Q::refused(&self.device, refusal);
                self.fail(request, message);
                return self.go_on();
            }
            Err(Unanswered::Unreached(_)) => Shown::Unreached,
            Err(Unanswered::Refused(refusal)) => Shown::Refused(refusal),
        };
        self.go_on()
    }

    /// Asks for the next change, as far as the device still takes any.
    fn go_on(&mut self) -> Task<Message> {
        if !matches!(self.shown, Shown::Known(_)) {
            self.dropped.extend(self.next.drain(..));
        }
        match self.next.pop_front() {
            Some(request) => {
                self.failed
                    .take_if(|failed| request.replaces(&failed.request));
                self.ask(request)
            }
            None => Task::none(),
        }
    }

    /// The changes that were to follow and that the device was never asked
    /// for, once.
    pub(super) fn take_dropped(&mut self) -> Vec<Q> {
        std::mem::take(&mut self.dropped)
    }

    fn fail(&mut self, request: Q, message: String) {
        self.failed = Some(Failed {
            request,
            message,
            seen: false,
        });
    }

    /// The device may have made the change and not got to say so.
    fn unconfirmed(&mut self, request: Q) {
        let message = format!(
            "{} didn’t confirm this change. It may or may not have been saved.",
            self.device
        );
        self.fail(request, message);
    }

    fn cancel(&mut self) {
        if let Some((_, cancel)) = self.pending.take() {
            cancel.cancel();
        }
    }

    fn abandon(&mut self) {
        self.cancel();
        self.dropped.extend(self.next.drain(..));
    }

    /// Whether a change is under way or still to be asked for.
    pub(super) fn changing(&self) -> bool {
        self.unconfirmed_changes().next().is_some()
    }

    /// Reads it when it comes into view, and drops it when it can no longer be
    /// vouched for.
    pub(super) fn settle(&mut self, visible: bool, out_of_reach: bool) -> Task<Message> {
        if out_of_reach {
            if let Some((request, cancel)) = self.pending.take() {
                cancel.cancel();
                if request != Q::READ {
                    self.unconfirmed(request);
                }
            }
            self.abandon();
            self.shown = Shown::Lost;
        } else if !visible {
            // Leaving the page doesn't take a change back.
            if !self.changing() {
                self.abandon();
                self.shown = Shown::Closed;
                self.failed.take_if(|failed| failed.seen);
            }
        } else {
            match (&self.shown, &mut self.failed) {
                (Shown::Closed | Shown::Lost, _) => return self.read(),
                (Shown::Known(_), Some(failed)) => failed.seen = true,
                _ => {}
            }
        }
        Task::none()
    }

    /// The window connected anew, maybe to a newer daemon.
    pub(super) fn reconnected(&mut self) {
        if !self.changing() {
            self.abandon();
            self.shown = Shown::Closed;
        }
    }
}
