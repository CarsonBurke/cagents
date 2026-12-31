use serde::{Deserialize, Serialize};

use super::{DAEMON_BUSY, FailureClass, RemovedAccount, failure, peer_encoding};
use crate::model::HostSessionProof;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ProtocolError {
    pub code: ProtocolErrorCode,
    #[serde(deserialize_with = "failure::message_for_a_person")]
    pub message: String,
    pub retryable: bool,
}

impl Serialize for ProtocolError {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        // Carried CLIs know Internal for transient daemon contention. Preserve
        // the diagnostic and retryability without sending a new enum variant.
        let code = match self.code {
            ProtocolErrorCode::StoreBusy
                if peer_encoding::encoding_before(peer_encoding::STORE_BUSY_ERROR) =>
            {
                ProtocolErrorCode::Internal
            }
            // Which refusal it was is in the message; what an older client
            // loses is only the proof that nothing changed.
            ProtocolErrorCode::NotAdmitted
                if peer_encoding::encoding_before(peer_encoding::NOT_ADMITTED_ERROR) =>
            {
                ProtocolErrorCode::InvalidRequest
            }
            code if peer_encoding::encoding_before(failure::TYPED_REFUSALS) => code.legacy_code(),
            ProtocolErrorCode::UntraceableChatOwner
                if peer_encoding::encoding_before(failure::UNTRACEABLE_CHAT_OWNER) =>
            {
                ProtocolErrorCode::UnprovenChatOwner
            }
            code @ ProtocolErrorCode::AccountSwitchSourceClosed
                if peer_encoding::encoding_before(failure::ACCOUNT_SWITCH_SOURCE_CLOSED) =>
            {
                code.legacy_code()
            }
            code @ ProtocolErrorCode::TerminalHandoffSourceClosed
                if peer_encoding::encoding_before(failure::TERMINAL_HANDOFF_SOURCE_CLOSED) =>
            {
                code.legacy_code()
            }
            code @ ProtocolErrorCode::ManagedAccountRemoved(_)
                if peer_encoding::encoding_before(failure::MANAGED_ACCOUNT_REMOVED) =>
            {
                code.legacy_code()
            }
            code => code,
        };
        let mut error = serializer.serialize_struct("ProtocolError", 3)?;
        error.serialize_field("code", &code)?;
        error.serialize_field("message", &self.message)?;
        error.serialize_field("retryable", &self.retryable)?;
        error.end()
    }
}

impl ProtocolError {
    pub fn new(code: ProtocolErrorCode, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code,
            message: message.into(),
            retryable,
        }
    }

    /// The same refusal, marked as one that came before the request changed
    /// anything ([`ProtocolErrorCode::NotAdmitted`]). Its sentence and
    /// retryability are kept.
    pub fn not_admitted(self) -> Self {
        Self {
            code: ProtocolErrorCode::NotAdmitted,
            ..self
        }
    }

    pub fn failure_class(&self) -> FailureClass {
        FailureClass::new(self.code, self.retryable)
    }

    /// The exclusive request timed out before admission and can be sent again.
    pub fn is_daemon_busy(&self) -> bool {
        self.failure_class().is_daemon_busy()
    }

    pub fn daemon_busy() -> Self {
        Self::new(ProtocolErrorCode::DaemonBusy, DAEMON_BUSY, true)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolErrorCode {
    AccountRemoved,
    UnsupportedVersion,
    HandshakeRequired,
    AlreadyConnected,
    ProofMismatch,
    InvalidRequest,
    TerminalNotFound,
    TerminalAlreadyExists,
    TerminalUnavailable,
    QueueFull,
    PermissionDenied,
    Internal,
    ViewConflict,
    ChatCapacity,
    StoreBusy,
    /// The request was refused before it changed anything, for the reason
    /// its message gives.
    /// Postcard encodes variant positions, so append new codes below.
    NotAdmitted,
    DaemonBusy,
    AccountRegistryBusy,
    AccountLifecycleBusy,
    StartupRecoveryHeld,
    UpdateRestartStopped,
    UnprovenChatOwner,
    TerminalInputWorkerClosed,
    TerminalOutputCompleted,
    TerminalCloseSourceConflict,
    TerminalCloseSourceAbsent,
    DaemonShutdownCommitted,
    /// A switch stopped its original actor, then failed to publish history
    /// before starting the alternate account.
    AccountSwitchSourceClosed,
    /// Terminal handoff proved the chat stopped and left it available for
    /// explicit exact resume.
    TerminalHandoffSourceClosed,
    /// An unlisted managed account and whether its home can be restored.
    ManagedAccountRemoved(RemovedAccount),
    /// No process check in this boot can rule out another writer of this chat.
    UntraceableChatOwner,
}

pub fn validate_proof(
    supplied: Option<&HostSessionProof>,
    current: &HostSessionProof,
) -> Result<(), ProtocolError> {
    match supplied {
        Some(supplied) if supplied == current => Ok(()),
        Some(_) => Err(ProtocolError::new(
            ProtocolErrorCode::ProofMismatch,
            "the request targets a different cagents daemon incarnation",
            false,
        )),
        None => Err(ProtocolError::new(
            ProtocolErrorCode::ProofMismatch,
            "a cagents daemon proof is required after the handshake",
            false,
        )),
    }
}
