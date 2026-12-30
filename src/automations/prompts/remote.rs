//! How a linked computer's automations answer prompts waiting on this device,
//! through the `device.prompts.v3` capability.
//!
//! The computer's daemon asks over a connection it proved with a
//! [`Relay::Authenticate`](crate::device_trust::Relay::Authenticate), as it
//! does to carry its sessions' mail. It [`Request::Watch`]es for the prompts
//! no automation here covers and, as a run is about to decide one, asks for
//! what the run is told about it ([`Request::Look`]). It sends each decision
//! back as a [`Request::Answer`]. The device holds that to what it holds one
//! of its own automations' to: the prompt itself, whether it still waits, and
//! that the person wrote nothing since the look.
//!
//! A device gives prompts only to an automation its own record names, which a
//! link alone doesn't. A person's [`Request::SetAllowed`] writes that record.
//! It says whom the person allowed. It is no protection from a compromised
//! computer, since a link already runs over the person's SSH login.
//!
//! Both computers may be of different releases, so this travels as JSON, where
//! a field added later is ignored by whoever doesn't know it. The device
//! checks an answer itself, against the prompt as it knows it.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Offered, Outcome, PERSONS, PromptContext, Ruling, Said};
use crate::{chat, model::TerminalId};

/// The most automations of one computer a device's prompts go to.
pub const MAX_DECIDERS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// The linked computer this device knows as `peer` may answer the prompts
    /// here with exactly `deciders`, so none stops it. It is the person's, so
    /// it comes over a connection of their own, never one that proved a relay.
    /// What waits as one is added stays the person's to answer. One whose
    /// choice already ended on the device is refused ([`Reply::Stopped`]), so
    /// sending this again after its reply was lost never undoes a stop there.
    SetAllowed { peer: Uuid, deciders: Vec<Decider> },
    /// The prompts waiting here for automation `by`, as soon as they are no
    /// longer those the reply `seen` named, or [`Reply::Unchanged`] after
    /// [`crate::device_trust::RELAY_WATCH`].
    Watch { by: Uuid, seen: Option<String> },
    /// What a run of `by` is told about one prompt, read now.
    Look { by: Uuid, prompt: Named },
    /// What an automation decided about one prompt.
    Answer(Answer),
    /// No automation will decide this prompt: it stays the person's, and isn't
    /// offered again. No linked computer can take that back. Its session says `why`, if that is given.
    Leave {
        by: Uuid,
        prompt: Named,
        why: Option<String>,
    },
}

/// An automation on a linked computer that may decide a device's prompts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decider {
    pub automation: Uuid,
    /// What the notes on the device call it.
    pub name: String,
    /// The person's choice of this device for it. Choosing it anew, as after it
    /// was stopped, makes another.
    pub choice: Uuid,
}

/// A linked computer whose automations a device lets answer its prompts, as the
/// device lists them for the person there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answerer {
    pub peer: Uuid,
    /// The name it gave itself as it was linked.
    pub computer: String,
    /// What it calls them.
    pub automations: Vec<String>,
}

/// What a person asks a device about who answers its prompts, on the device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Answering {
    /// The linked computers that may.
    Read,
    /// `peer` answers here no more, whether or not it can be reached. Only a
    /// person choosing this device there again lets it.
    Stop { peer: Uuid },
}

/// One prompt on the device, by its session and its [`digest`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Named {
    pub session: TerminalId,
    pub digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    /// The device recorded a [`Request::SetAllowed`].
    Set,
    /// It recorded nothing: the choice of these automations ended there. A
    /// person has to choose the device for them again.
    Stopped(Vec<Uuid>),
    /// The device's record doesn't name that automation, as once someone
    /// stopped it there. Nothing was sent or done.
    NotAllowed,
    Waiting(Waiting),
    Unchanged,
    Look(Box<Look>),
    /// The prompt no longer waits for an automation elsewhere.
    Gone,
    /// The prompt's session can't be read now, so it is to be looked at later.
    Unread,
    Answered(Answered),
    /// Nothing became of the answer, and the prompt is to be looked at and
    /// decided again: the device doesn't know the look, as after it restarted,
    /// so it can't tell what was written in the session since.
    DecideAgain,
    Left,
}

/// The prompts waiting on a device for an automation elsewhere.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waiting {
    /// Names exactly these prompts, for the next watch.
    pub seen: String,
    #[serde(deserialize_with = "readable")]
    pub prompts: Vec<Waits>,
}

/// One prompt a session on a device waits on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waits {
    pub prompt: Named,
    pub request: chat::Request,
}

/// What a run is told about one prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Look {
    /// Names this look, for the answer made on it.
    pub id: Uuid,
    pub context: PromptContext,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    /// The decision's own ID. One sent again, as when its reply was lost, is
    /// applied once and answered as before.
    pub id: Uuid,
    pub by: Uuid,
    pub prompt: Named,
    /// The [`Look`] it was decided on.
    pub look: Uuid,
    pub verdict: Verdict,
}

/// A decision as it travels: the words of a time when an automation chose an
/// action itself, which every release reads and writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    /// Which prompt of its run it was about. No longer read.
    #[serde(rename = "ref")]
    reference: String,
    decision: Decided,
    #[serde(default)]
    action: Option<String>,
    /// What an earlier release's automation filled in.
    #[serde(default)]
    answers: Vec<chat::Answer>,
    #[serde(default)]
    reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Decided {
    Answer,
    Defer,
}

impl Verdict {
    /// What `said` decides about `request`, for the device it waits on.
    pub fn of(request: &chat::Request, said: &Said) -> Result<Self, String> {
        let action = match said.ruling {
            Ruling::Leave => None,
            ruling => {
                let offered = Offered::of(request).ok_or(PERSONS)?;
                Some(if ruling == Ruling::Allow {
                    offered.allow
                } else {
                    offered.deny
                })
            }
        };
        Ok(Self {
            reference: String::new(),
            decision: if action.is_some() {
                Decided::Answer
            } else {
                Decided::Defer
            },
            action: action.map(|action| action.id.clone()),
            answers: Vec::new(),
            reason: said.reason.clone(),
        })
    }

    /// What it says of `request`. The device answers in its own way from that,
    /// so an action counts only for whether it allows or refuses this request
    /// alone, and nothing filled in is ever passed on.
    pub fn said(&self, request: &chat::Request) -> Result<Said, String> {
        let ruling = match (self.decision, &self.action) {
            (Decided::Defer, _) => Ruling::Leave,
            (Decided::Answer, None) => {
                return Err("The automation answered without choosing an action".into());
            }
            (Decided::Answer, Some(id)) => {
                let offered = Offered::of(request).ok_or(PERSONS)?;
                let mut answers = self.answers.iter().flat_map(|answer| &answer.values);
                if answers.any(|value| !value.trim().is_empty()) {
                    return Err("It filled in what only you can".into());
                }
                let chosen = request.actions.iter().find(|choice| choice.id == *id);
                match chosen {
                    Some(choice) if choice == offered.allow => Ruling::Allow,
                    Some(choice)
                        if super::may_choose(request, choice)
                            && request.declined_by(choice) == Some(true) =>
                    {
                        Ruling::Deny
                    }
                    Some(choice) => {
                        return Err(format!("Only you can choose {:?}", choice.label));
                    }
                    None => return Err(format!("The prompt offers no action {id:?}")),
                }
            }
        };
        let mut reason = super::one_line(&self.reason);
        crate::agent_execution::truncate(&mut reason, super::MAX_REASON_BYTES);
        Ok(Said { ruling, reason })
    }
}

/// What became of an [`Answer`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answered {
    pub outcome: Outcome,
    /// The label of the action it chose.
    pub action: Option<String>,
    pub reason: String,
}

/// Names `request` for as long as it is the same prompt, never telling a
/// secret it is filled in with. Only the device it waits on makes one.
pub fn digest(request: &chat::Request) -> String {
    let shown = super::without_secrets(request);
    crate::digest::sha256_hex(serde_json::to_vec(&shown).expect("a request is plain data"))
}

/// The prompts this computer can read. One of a kind only a newer cagents
/// knows is left for the person, and holds up no other.
fn readable<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<Waits>, D::Error> {
    Ok(Vec::<serde_json::Value>::deserialize(deserializer)?
        .into_iter()
        .filter_map(|waits| {
            Waits::deserialize(waits)
                .inspect_err(|error| {
                    tracing::warn!(%error, "a linked device's prompt can't be read here");
                })
                .ok()
        })
        .collect())
}
