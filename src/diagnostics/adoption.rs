//! A version on trial can be gone before its normal log writer runs. Keep
//! its missing sessions separately, so an older daemon coming back can
//! still read its own lifecycle and warning records.
use super::{Event, Record, event_label, relative_time};
use crate::agent::Provider;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(super) const DIRECTORY: &str = "update-adoption";

/// Only the local session ID, never the provider's conversation ID. The
/// provider is known once a chat helper has answered an inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdoptionFailure {
    pub session: Uuid,
    pub provider: Option<Provider>,
    pub step: AdoptionStep,
    pub problem: AdoptionProblem,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdoptionStep {
    TakeOver,
    InspectChat,
    RestoreChat,
    ConfirmChat,
    InspectTerminal,
    RestoreTerminal,
    RecordTerminal,
}

/// Provider and OS errors can contain credentials, output and file names.
/// There is deliberately no free-form message in this record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdoptionProblem {
    NotFinished,
    NoAnswer,
    NotFound,
    NotSupported,
    PermissionDenied,
    AccountRemoved,
    AccountBusy,
    ChatCapacity,
    OwnershipConflict,
    SessionMismatch,
    ConversationChanged,
    ProviderExited,
    ProviderFailed,
    StoppedForUpdate,
    ProviderNotReady,
    Busy,
    InvalidRequest,
    Unavailable,
    Refused,
}

impl AdoptionFailure {
    pub(super) fn label(self) -> String {
        let step = match self.step {
            AdoptionStep::TakeOver => "taking over the session",
            AdoptionStep::InspectChat => "contacting the chat helper",
            AdoptionStep::RestoreChat => "reattaching the chat",
            AdoptionStep::ConfirmChat => "confirming the conversation with the provider",
            AdoptionStep::InspectTerminal => "contacting the terminal helper",
            AdoptionStep::RestoreTerminal => "reattaching the terminal",
            AdoptionStep::RecordTerminal => "recording the restored terminal",
        };
        let reason = match self.problem {
            AdoptionProblem::NotFinished => "did not finish before the update deadline",
            AdoptionProblem::NoAnswer => "the helper did not answer in time",
            AdoptionProblem::NotFound => "the session was not found",
            AdoptionProblem::NotSupported => "incompatible version",
            AdoptionProblem::PermissionDenied => "permission denied",
            AdoptionProblem::AccountRemoved => "account removed",
            AdoptionProblem::AccountBusy => "account busy",
            AdoptionProblem::ChatCapacity => "chat capacity reached",
            AdoptionProblem::OwnershipConflict => "another owner or pending handoff",
            AdoptionProblem::SessionMismatch => "session identity did not match",
            AdoptionProblem::ConversationChanged => {
                "the provider confirmed a different conversation"
            }
            AdoptionProblem::ProviderExited => "provider disconnected",
            AdoptionProblem::ProviderFailed => "provider reported an error",
            AdoptionProblem::StoppedForUpdate => "stopped by an earlier update",
            AdoptionProblem::ProviderNotReady => {
                "provider did not confirm the conversation in time"
            }
            AdoptionProblem::Busy => "service busy",
            AdoptionProblem::InvalidRequest => "invalid request",
            AdoptionProblem::Unavailable => "service unavailable",
            AdoptionProblem::Refused => "request refused",
        };
        let session = self.session;
        match self.provider {
            Some(provider) => format!("session {session}, {}, {step} ({reason})", provider.label()),
            None => format!("session {session}, {step} ({reason})"),
        }
    }
}

pub(super) fn report(lines: &mut Vec<String>, records: Option<&[Record]>, now: u64) {
    let Some(records) = records else {
        lines.push("Update adoption diagnostics unavailable".into());
        return;
    };
    let mut latest = records
        .iter()
        .rev()
        .filter(|record| matches!(record.event, Event::UpdateAdoptionFailed(_)));
    for record in latest.by_ref().take(3) {
        lines.push(format!(
            "Update to {} could not carry over {}, {}",
            record.version,
            event_label(&record.event),
            relative_time(record.at_unix_ms, now),
        ));
    }
    let earlier = latest.count();
    if earlier > 0 {
        lines.push(format!("{earlier} earlier update failures in --json"));
    }
}

/// The supervisor may stop this process as soon as the trial is refused.
/// Give the private writer a short head start, without holding the daemon
/// or delaying rollback on a stuck file system.
#[cfg(feature = "host")]
#[doc(hidden)]
pub fn record_update_failures(failures: Vec<AdoptionFailure>) {
    if cfg!(any(test, feature = "test-support")) || failures.is_empty() {
        return;
    }
    super::daemon_trace::within(std::time::Duration::from_secs(1), move || {
        if let Ok(path) = super::state_path()
            && let Ok(mut recorder) = super::Recorder::open_version(
                &path.join(DIRECTORY),
                super::Product::Daemon,
                crate::version(),
            )
        {
            for failure in failures {
                if recorder
                    .append_with_gap(Event::UpdateAdoptionFailed(failure), &mut 0)
                    .is_err()
                {
                    break;
                }
            }
        }
    });
}
