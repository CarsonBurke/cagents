//! What became of a message whose sender lost the answer: asked by the key it
//! was sent under, instead of sending it again.
use super::{DeliveryKey, Deserialize, Serialize};
use crate::model::DaemonRun;

/// Asks after one message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    pub key: DeliveryKey,
    /// The run of the daemon the message was first sent to. Only that one can
    /// say that it never got the message: named another, it would answer for
    /// itself.
    pub service: DaemonRun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Became {
    /// The conversation has it.
    Taken,
    /// The conversation never got it, and for as long as this daemon runs it
    /// refuses it under this key, so the person can safely send it again. A
    /// request still on its way ends with the daemon it was made to.
    NotSent,
    /// It was given to the provider, which has yet to answer.
    Pending,
    /// The conversation may have it.
    Unknown,
}
