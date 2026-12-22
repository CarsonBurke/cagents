//! How a linked computer's automations answer prompts waiting on this
//! device, through the `device.prompts.v1` capability.
//!
//! The computer's daemon asks over a connection it proved with a
//! [`Relay::Authenticate`](crate::device_trust::Relay::Authenticate), as it
//! does to carry its sessions' mail. It [`Request::Watch`]es for the prompts
//! no automation here answers, each with what a run is told about it, decides
//! them there, and sends each decision back as a [`Request::Answer`]. The
//! device checks a decision as it would one of its own automations': against
//! the prompt itself, and only while that very prompt still waits.
//!
//! Both computers may be of different releases, so this travels as JSON,
//! where a field added later is ignored by whoever doesn't know it, and a
//! prompt is named by its digest rather than sent back.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Outcome, PromptContext, Verdict};
use crate::{chat, model::TerminalId};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// The prompts waiting here for an automation elsewhere, as soon as they
    /// are no longer those the reply `seen` gave, or
    /// [`Reply::Unchanged`] after [`crate::device_trust::RELAY_WATCH`].
    Watch {
        seen: Option<String>,
        /// Who decides them, which the prompts here say.
        by: Decider,
    },
    /// What an automation decided about one prompt.
    Answer(Answer),
    /// No automation will decide this prompt, as when its run failed: it
    /// stays the person's, and isn't offered again.
    Leave { session: TerminalId, digest: String },
}

/// The automation on the linked computer that decides a device's prompts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decider {
    pub automation: Uuid,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Waiting(Waiting),
    Unchanged,
    Answered(Answered),
    Left,
}

/// Every prompt waiting on a device for an automation elsewhere.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waiting {
    /// Names exactly these prompts, for the next watch.
    pub seen: String,
    #[serde(deserialize_with = "readable")]
    pub prompts: Vec<Offer>,
}

/// One prompt a session on a device waits on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    pub session: TerminalId,
    /// [`digest`] of the prompt, which an answer names it by.
    pub digest: String,
    pub prompt: PromptContext,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    /// The decision's own ID. One sent again, as when its reply was lost, is
    /// applied once and answered as before.
    pub id: Uuid,
    pub session: TerminalId,
    pub digest: String,
    /// Who decided it, for the session's note.
    pub by: Decider,
    pub verdict: Verdict,
}

/// What became of an [`Answer`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answered {
    pub outcome: Outcome,
    /// The label of the action it chose.
    pub action: Option<String>,
    pub reason: String,
}

/// Names `request` between two computers: the same for as long as it is the
/// same prompt, and never telling a secret it is filled in with.
pub fn digest(request: &chat::Request) -> String {
    let shown = super::without_secrets(request);
    crate::digest::sha256_hex(serde_json::to_vec(&shown).expect("a request is plain data"))
}

/// The prompts this computer can read. One of a kind only a newer cagents
/// knows is left for the person, and holds up no other.
fn readable<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<Offer>, D::Error> {
    Ok(Vec::<serde_json::Value>::deserialize(deserializer)?
        .into_iter()
        .filter_map(|offer| {
            Offer::deserialize(offer)
                .inspect_err(|error| {
                    tracing::warn!(%error, "a linked device's prompt can't be read here");
                })
                .ok()
        })
        .collect())
}
