//! Recovery and admission facts carried by a daemon refusal.

use super::{ProtocolError, ProtocolErrorCode};
use crate::account::remote::ListHeld;

pub(super) const TYPED_REFUSALS: u16 = 231;
pub(super) const ACCOUNT_SWITCH_SOURCE_CLOSED: u16 = 240;
pub(super) const TERMINAL_HANDOFF_SOURCE_CLOSED: u16 = 245;
pub(super) const MANAGED_ACCOUNT_REMOVED: u16 = 266;
pub(super) const UNTRACEABLE_CHAT_OWNER: u16 = 334;
const INPUT_WORKER_CLOSED: &str = "the terminal worker has closed";
const OUTPUT_COMPLETED: &str = "terminal output has completed";
const SHUTDOWN_COMMITTED: &str = "The background service is stopping or updating, so it isn't taking requests. Try again in a moment.";

/// What a person reads where the daemon had no room to store a request.
pub const DISK_FULL: &str = "The disk is full. Free up some space, then try again.";

/// How SQLite and the system end their reports that a write found no room.
const NO_ROOM: [&str; 3] = [
    "database or disk is full",
    "No space left on device (os error 28)",
    "Disk quota exceeded (os error 122)",
];

/// Whether a storage failure's `message` says that a write found no room: the
/// same write may go through once there is some.
pub fn says_disk_is_full(message: &str) -> bool {
    message.ends_with(DISK_FULL) || NO_ROOM.iter().any(|report| message.ends_with(report))
}

/// Reads a refusal's message, with a stopping daemon's fixed sentence and a
/// full disk in the words a person reads, whichever version sent it.
pub(super) fn message_for_a_person<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    let message = <String as serde::Deserialize>::deserialize(deserializer)?;
    if let Some(advice) = message.strip_prefix(super::DAEMON_DRAINING) {
        return Ok(format!("{}{advice}", super::DAEMON_STOPPING));
    }
    // What came before the report says which store it was, and stays.
    Ok(NO_ROOM
        .iter()
        .find_map(|report| message.strip_suffix(report))
        .map(|store| format!("{store}{DISK_FULL}"))
        .unwrap_or(message))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    Refused,
    Unknown,
}

/// Advice for recovery of the failed operation. Only a proven refusal before
/// admission can authorize automatic replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryAdvice {
    Retry,
    AfterStartupRecovery,
    Reopen,
    RecheckOwner,
    AfterRestart,
    None,
}

/// Interprets a refusal independently of the message shown to the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FailureClass {
    pub reason: ProtocolErrorCode,
    retryable: bool,
}

impl FailureClass {
    pub(crate) fn new(reason: ProtocolErrorCode, retryable: bool) -> Self {
        Self { reason, retryable }
    }

    pub fn admission(self) -> Admission {
        match self.reason {
            ProtocolErrorCode::NotAdmitted
            | ProtocolErrorCode::DaemonBusy
            | ProtocolErrorCode::AccountRegistryBusy
            | ProtocolErrorCode::AccountLifecycleBusy
            | ProtocolErrorCode::StartupRecoveryHeld => Admission::Refused,
            _ => Admission::Unknown,
        }
    }

    pub fn retry_advice(self) -> RetryAdvice {
        match self.reason {
            ProtocolErrorCode::StartupRecoveryHeld => RetryAdvice::AfterStartupRecovery,
            ProtocolErrorCode::UpdateRestartStopped => RetryAdvice::Reopen,
            ProtocolErrorCode::UnprovenChatOwner => RetryAdvice::RecheckOwner,
            ProtocolErrorCode::UntraceableChatOwner => RetryAdvice::AfterRestart,
            _ if self.retryable => RetryAdvice::Retry,
            _ => RetryAdvice::None,
        }
    }

    /// The daemon refused the request before admission because it was busy.
    pub fn is_daemon_busy(self) -> bool {
        self.reason == ProtocolErrorCode::DaemonBusy && self.retryable
    }
}

impl ProtocolError {
    pub fn account_list_held(held: ListHeld) -> Self {
        let code = match held {
            ListHeld::Registry => ProtocolErrorCode::AccountRegistryBusy,
            ListHeld::Lifecycle => ProtocolErrorCode::AccountLifecycleBusy,
        };
        Self::new(code, held.to_string(), true)
    }

    pub fn terminal_input_worker_closed() -> Self {
        Self::new(
            ProtocolErrorCode::TerminalInputWorkerClosed,
            INPUT_WORKER_CLOSED,
            true,
        )
    }

    pub fn terminal_output_completed() -> Self {
        Self::new(
            ProtocolErrorCode::TerminalOutputCompleted,
            OUTPUT_COMPLETED,
            false,
        )
    }

    pub fn daemon_shutdown_committed() -> Self {
        Self::new(
            ProtocolErrorCode::DaemonShutdownCommitted,
            SHUTDOWN_COMMITTED,
            false,
        )
    }

    /// Whether a daemon refused before it did anything because it is ending, or
    /// has yet to finish taking over: the same goes to the next daemon, or to
    /// this one a moment later.
    pub fn is_turned_away(&self) -> bool {
        self.failure_class().reason == ProtocolErrorCode::DaemonShutdownCommitted
            || self.retryable
                && self.code == ProtocolErrorCode::TerminalUnavailable
                && (crate::control::is_daemon_stopping(self.code, &self.message)
                    || self.message == super::DAEMON_TAKING_OVER)
    }

    /// Interprets a legacy wire reply at the boundary where the peer's protocol
    /// is known. Generic errors from current daemons never acquire meaning
    /// from their diagnostic text.
    pub(crate) fn adapt_legacy_refusal(&mut self, protocol: u16) {
        if protocol < TYPED_REFUSALS {
            self.code = legacy_refusal(self.code, &self.message, self.retryable);
        }
    }
}

impl ProtocolErrorCode {
    /// The code clients received before typed refusals were introduced.
    #[doc(hidden)]
    pub fn legacy_code(self) -> Self {
        use ProtocolErrorCode::*;
        match self {
            DaemonBusy => Internal,
            AccountRegistryBusy
            | AccountLifecycleBusy
            | UnprovenChatOwner
            | UntraceableChatOwner
            | TerminalCloseSourceConflict => InvalidRequest,
            StartupRecoveryHeld
            | UpdateRestartStopped
            | TerminalInputWorkerClosed
            | TerminalOutputCompleted
            | DaemonShutdownCommitted
            | AccountSwitchSourceClosed
            | TerminalHandoffSourceClosed => TerminalUnavailable,
            TerminalCloseSourceAbsent => TerminalNotFound,
            ManagedAccountRemoved(_) => AccountRemoved,
            code => code,
        }
    }
}

// These literals describe replies from shipped daemons. Keep them when the
// current daemon's display text changes.
const LEGACY_BUSY: &str = "The daemon is finishing another operation. Wait for it and retry.";
const LEGACY_SHUTDOWN_COMMITTED: &str =
    "Daemon upgrade/shutdown is committed; no further control mutations are accepted";
const LEGACY_REGISTRY_HELD: &str =
    "Another window is saving the account list. Try again in a moment.";
const LEGACY_LIFECYCLE_HELD: &str =
    "Another window is changing accounts, or an agent is starting on one. Try again in a moment.";
const LEGACY_UNPROVEN_OWNER: &str = "This conversation's earlier Claude process ended without recording its close, and cagents cannot prove that nothing else still holds the conversation, so nothing was started in its place. It can be reopened after you restart this computer.";
const EARLIER_UNPROVEN_OWNER_REFUSAL: &str = "This conversation's earlier Claude process ended without recording its close, and cagents cannot prove that nothing else still holds the conversation, so nothing was started in its place. It can be resumed after this computer restarts";
const LEGACY_STARTUP_HOLD: &str = "Startup recovery retained original ownership; inspect available sessions or explicitly Close the original actor: ";
const LEGACY_UPDATE_STOPPED: &str = "This conversation could not be restarted after the update. ";
const LEGACY_CLOSE_CONFLICT: &str = "The terminal changed or still owns work; nothing was closed";
const LEGACY_CLOSE_ABSENT: &str = "The captured terminal is no longer resident; nothing was closed";

fn legacy_refusal(code: ProtocolErrorCode, message: &str, retryable: bool) -> ProtocolErrorCode {
    use ProtocolErrorCode::*;
    match (code, retryable, message) {
        (Internal | NotAdmitted | InvalidRequest, true, LEGACY_BUSY) => DaemonBusy,
        (InvalidRequest, true, LEGACY_REGISTRY_HELD) => AccountRegistryBusy,
        (InvalidRequest, true, LEGACY_LIFECYCLE_HELD) => AccountLifecycleBusy,
        (InvalidRequest, false, LEGACY_UNPROVEN_OWNER | EARLIER_UNPROVEN_OWNER_REFUSAL) => {
            UnprovenChatOwner
        }
        (TerminalUnavailable, false, _) if message.starts_with(LEGACY_STARTUP_HOLD) => {
            StartupRecoveryHeld
        }
        (TerminalUnavailable, _, _) if message.starts_with(LEGACY_UPDATE_STOPPED) => {
            UpdateRestartStopped
        }
        (TerminalUnavailable, _, LEGACY_SHUTDOWN_COMMITTED) => DaemonShutdownCommitted,
        (TerminalUnavailable, true, INPUT_WORKER_CLOSED) => TerminalInputWorkerClosed,
        (TerminalUnavailable, false, OUTPUT_COMPLETED) => TerminalOutputCompleted,
        (InvalidRequest, false, LEGACY_CLOSE_CONFLICT) => TerminalCloseSourceConflict,
        (TerminalNotFound, false, LEGACY_CLOSE_ABSENT) => TerminalCloseSourceAbsent,
        _ => code,
    }
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    #[test]
    fn a_full_disk_reads_as_one_whichever_layer_reported_it() {
        let read = |message: &str| {
            let sent = ProtocolError::new(ProtocolErrorCode::Internal, message, false);
            let sent = serde_json::to_string(&sent).unwrap();
            serde_json::from_str::<ProtocolError>(&sent)
                .unwrap()
                .message
        };
        for report in NO_ROOM {
            assert!(says_disk_is_full(report));
            assert_eq!(read(report), DISK_FULL);
        }
        let named = read("Work board store: database or disk is full");
        assert_eq!(named, format!("Work board store: {DISK_FULL}"));
        assert!(says_disk_is_full(&named));
        for other in [
            "database is locked",
            "Image storage is full.",
            "\"database or disk is full\" isn't a channel",
        ] {
            assert!(!says_disk_is_full(other));
            assert_eq!(read(other), other);
        }
    }

    #[test]
    fn historical_refusals_keep_their_recovery_and_wire_fields() {
        use ProtocolErrorCode::*;
        let cases = [
            (Internal, LEGACY_BUSY.into(), true, DaemonBusy),
            (NotAdmitted, LEGACY_BUSY.into(), true, DaemonBusy),
            (
                InvalidRequest,
                LEGACY_REGISTRY_HELD.into(),
                true,
                AccountRegistryBusy,
            ),
            (
                InvalidRequest,
                LEGACY_LIFECYCLE_HELD.into(),
                true,
                AccountLifecycleBusy,
            ),
            (
                InvalidRequest,
                LEGACY_UNPROVEN_OWNER.into(),
                false,
                UnprovenChatOwner,
            ),
            (
                InvalidRequest,
                EARLIER_UNPROVEN_OWNER_REFUSAL.into(),
                false,
                UnprovenChatOwner,
            ),
            (
                TerminalUnavailable,
                format!("{LEGACY_STARTUP_HOLD}old owner"),
                false,
                StartupRecoveryHeld,
            ),
            (
                TerminalUnavailable,
                format!(
                    "{LEGACY_UPDATE_STOPPED}provider stopped. It isn't running, and nothing was resent."
                ),
                true,
                UpdateRestartStopped,
            ),
            (
                TerminalUnavailable,
                INPUT_WORKER_CLOSED.into(),
                true,
                TerminalInputWorkerClosed,
            ),
            (
                TerminalUnavailable,
                OUTPUT_COMPLETED.into(),
                false,
                TerminalOutputCompleted,
            ),
            (
                TerminalUnavailable,
                LEGACY_SHUTDOWN_COMMITTED.into(),
                false,
                DaemonShutdownCommitted,
            ),
            (
                TerminalUnavailable,
                LEGACY_SHUTDOWN_COMMITTED.into(),
                true,
                DaemonShutdownCommitted,
            ),
            (
                InvalidRequest,
                LEGACY_CLOSE_CONFLICT.into(),
                false,
                TerminalCloseSourceConflict,
            ),
            (
                TerminalNotFound,
                LEGACY_CLOSE_ABSENT.into(),
                false,
                TerminalCloseSourceAbsent,
            ),
        ];
        for (legacy, message, retryable, typed) in cases {
            let mut unknown =
                ProtocolError::new(legacy, format!("The provider quoted: {message}"), retryable);
            unknown.adapt_legacy_refusal(TYPED_REFUSALS - 1);
            assert_eq!(unknown.code, legacy);

            let mut error = ProtocolError::new(legacy, &message, retryable);
            error.adapt_legacy_refusal(TYPED_REFUSALS);
            assert_eq!(error.code, legacy);
            error.adapt_legacy_refusal(TYPED_REFUSALS - 1);
            assert_eq!(error, ProtocolError::new(typed, message, retryable));
        }
    }

    /// Every version sends the same fixed sentence, which no client shows.
    #[test]
    fn a_stopping_daemons_refusal_is_read_in_a_persons_words() {
        for (sent, read) in [
            (super::super::DAEMON_DRAINING, super::super::DAEMON_STOPPING),
            ("gone", "gone"),
        ] {
            let error = ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                format!("{sent} Advice."),
                true,
            );
            let read_back: ProtocolError =
                serde_json::from_str(&serde_json::to_string(&error).unwrap()).unwrap();
            assert_eq!(read_back.message, format!("{read} Advice."));
        }
    }

    #[test]
    fn retry_advice_does_not_prove_admission_and_explicit_refusal_replaces_reason() {
        use ProtocolErrorCode::*;
        let uncertain = ProtocolError::new(TerminalUnavailable, super::super::DAEMON_BUSY, true);
        assert_eq!(uncertain.failure_class().retry_advice(), RetryAdvice::Retry);
        assert_eq!(uncertain.failure_class().admission(), Admission::Unknown);
        assert!(!uncertain.is_daemon_busy());

        let busy = ProtocolError::daemon_busy();
        assert_eq!(busy.failure_class().admission(), Admission::Refused);
        assert!(busy.is_daemon_busy());

        let refused = busy.clone().not_admitted();
        assert_eq!(refused.code, NotAdmitted);
        assert_eq!(refused.message, busy.message);
        assert_eq!(refused.retryable, busy.retryable);
        assert_eq!(refused.failure_class().admission(), Admission::Refused);
        assert!(!refused.is_daemon_busy());
    }
}
