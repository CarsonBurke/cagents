//! What became of a message whose sender lost the answer: asked by the key it
//! was sent under, instead of sending it again.
use super::{DeliveryKey, Deserialize, Serialize};
use crate::model::HostSessionProof;

/// Asks after one message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    pub key: DeliveryKey,
    /// The daemon the message was sent to. Only that one can say that it
    /// never got the message.
    pub service: HostSessionProof,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Became {
    /// The conversation has it.
    Taken,
    /// The conversation never got it, and from now on the daemon refuses it
    /// under this key, so the person can safely send it again.
    NotSent,
    /// It was given to the provider, which has yet to answer.
    Pending,
    /// The conversation may have it.
    Unknown,
}
