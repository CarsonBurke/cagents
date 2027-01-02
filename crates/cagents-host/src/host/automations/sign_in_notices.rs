//! Tells the reader, once, of a signed-out account that automations wait
//! for, of what keeps an automation from starting its run, or of a scheduled
//! run that was skipped or failed before it had an agent. As with the other
//! automation attention, nothing waits for the notification journal under the
//! registry's lock, and what the journal hasn't confirmed is sent again after
//! a restart.
use std::{
    borrow::Cow,
    sync::mpsc,
    time::{Duration, Instant},
};

use super::notifications::{RECEIPT_POLL, RETRY};
use crate::{
    automations::SkipReason,
    host::{
        agent_execution::SharedRegistry,
        model::automation_sign_ins::{Missed, Untold},
        notifications::Handle,
    },
    notifications::{Content, Event, Evidence, Kind, Target, presentation},
};

/// Which account isn't said, nor why a run can't start: the desktop shows this
/// outside the app. The automation, which the notice opens, says it.
const SIGNED_OUT: &str =
    "Its account is signed out. Sign in to it under Accounts, and it goes on by itself.";
const REFUSED: &str =
    "Its run can't start. Open the run to see what stops it; it starts by itself once it can.";

const AWAITING_ANSWER: &str =
    "The run before it was waiting for your answer. Open the automation to find that run.";

const AWAITING_START: &str = "The run before it is still waiting to start, and does this one's work once it starts. Open the automation to see what that run waits for.";

const FAILED: &str = "Its run failed before its agent started. Its history says why.";

/// What a notice says of a run that was skipped for `reason`.
fn skipped(reason: &SkipReason) -> Cow<'static, str> {
    let why = reason.why();
    match reason {
        SkipReason::MissedDeadline => format!("{why} You can run it now.").into(),
        _ => why.into(),
    }
}

#[derive(Default)]
pub(super) struct Transfer {
    sent: Option<(Untold, mpsc::Receiver<Result<(), String>>)>,
    retry_at: Option<Instant>,
    /// The notices last seen to be over, which the notification broker was
    /// asked to withdraw. After a restart it looks by itself.
    over: Vec<(String, u64)>,
}

impl Transfer {
    /// Sends one notice, or takes the journal's answer to one. Returns when
    /// to look again, where something is outstanding.
    pub(super) fn advance(
        &mut self,
        registry: &SharedRegistry,
        notifications: &Handle,
    ) -> Result<Option<Duration>, String> {
        let now = Instant::now();
        if let Some(at) = self.retry_at.filter(|at| *at > now) {
            return Ok(Some(at - now));
        }
        self.retry_at = None;
        let result = self.advance_ready(registry, notifications);
        if result.is_err() {
            self.sent = None;
            self.retry_at = Some(now + RETRY);
        }
        result
    }

    fn advance_ready(
        &mut self,
        registry: &SharedRegistry,
        notifications: &Handle,
    ) -> Result<Option<Duration>, String> {
        if let Some((told, receipt)) = &self.sent {
            match receipt.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return Ok(Some(RECEIPT_POLL)),
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err("The notification journal's reply was lost".into());
                }
                Ok(committed) => committed?,
            }
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .told_of_wait(told)?;
            self.sent = None;
        }
        let over = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .wait_notices_over()?;
        if over != self.over {
            if !over.is_empty() {
                notifications.reconcile_automation_attention();
            }
            self.over = over;
        }
        let now = super::service::now()?;
        let untold = {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            registry.untold_wait(now)?.map(|untold| {
                let name = registry
                    .automation(untold.automation)
                    .map(|automation| automation.definition.name)
                    .unwrap_or_default();
                (untold, name)
            })
        };
        let Some((untold, name)) = untold else {
            return Ok(None);
        };
        let previous = (untold.automation.to_string(), untold.sequence);
        if self.over.contains(&previous) {
            // The journal can't tell the two apart until the last is withdrawn
            // and forgotten.
            let withdrawn = notifications.is_restored()
                && !notifications
                    .unread_automation_notices()
                    .iter()
                    .any(|(_, id, sequence)| {
                        (*id, *sequence) == (untold.automation, untold.sequence)
                    });
            if !withdrawn {
                return Ok(Some(RECEIPT_POLL));
            }
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .forget_wait_notice(untold.automation)?;
            self.over.retain(|over| *over != previous);
        }
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .telling_of_wait(&untold)?;
        let receipt = notifications.record_committed(event(&untold, &name))?;
        self.sent = Some((untold, receipt));
        Ok(Some(RECEIPT_POLL))
    }
}

fn event(untold: &Untold, name: &str) -> Event {
    let conversation = presentation::title(&crate::hidden_text::shown_line(name));
    Event {
        target: Target::Automation {
            id: untold.automation,
            sequence: untold.sequence,
        },
        source_session: None,
        provider: None,
        directory: None,
        destination: None,
        evidence: Evidence {
            key: untold.evidence_key(),
            kind: if untold.missed.is_some() {
                Kind::Failed
            } else {
                Kind::Waiting
            },
        },
        content: (!conversation.is_empty()).then(|| Content {
            conversation,
            preview: presentation::plain_preview(&match &untold.missed {
                Some(Missed::Skipped(reason)) => skipped(reason),
                Some(Missed::AwaitingAnswer) => AWAITING_ANSWER.into(),
                Some(Missed::AwaitingStart) => AWAITING_START.into(),
                Some(Missed::Failed) => FAILED.into(),
                None if untold.is_refused_start() => REFUSED.into(),
                None => SIGNED_OUT.into(),
            }),
            request: None,
        }),
    }
}
