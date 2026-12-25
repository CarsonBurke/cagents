//! Answering a pending request from outside its conversation, as a phone does
//! from a notification: the token that names exactly the request the person
//! read, the answers safe to offer in one tap, and the check that completes
//! an answer the way the desktop does.

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{
    ACP_REJECT_ONCE_DESCRIPTION, Answer, Choice, Command, DENIAL_NOTE, DENY, DENY_AND_STOP,
    Request, RequestKind,
};
use crate::agent::Provider;

/// The longest choice label offered as a one-tap answer to a question.
pub const QUICK_LABEL_CHARS: usize = 24;
/// The most choices a question may offer to be answered in one tap.
pub const QUICK_CHOICES: usize = 2;

/// An answer the person can give without opening the conversation: a
/// complete [`Command::Answer`] to the request it was offered for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuickAnswer {
    /// What the button says.
    pub label: String,
    pub action: String,
    pub answers: Vec<Answer>,
    /// Whether it turns the request down.
    pub declines: bool,
}

/// What an action does to its request when it answers that request alone,
/// as its provider reads the action: allow it once, or refuse it and let
/// the turn go on. An action that does anything more, such as remembering
/// its answer or ending the turn, has no plain reading and is never offered
/// in one tap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlainAnswer {
    Allow,
    Refuse,
}

/// Why an answer does not fit its request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswerError {
    /// The request does not offer the action.
    NotOffered,
    /// A note came with an action that sends none.
    NoteNotTaken,
    /// An answer names a field the request does not have.
    UnknownField(String),
}

impl std::fmt::Display for AnswerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotOffered => f.write_str("That request doesn't offer this choice."),
            Self::NoteNotTaken => f.write_str("That choice doesn't take a note."),
            Self::UnknownField(field) => write!(f, "That request has no field {field:?}."),
        }
    }
}

impl Request {
    /// Names exactly this request: its ID and everything it shows. A
    /// provider that reuses an ID after it restarts asks something new under
    /// a new token, so an answer to what the person read never reaches
    /// another request.
    pub fn token(&self) -> String {
        let mut hash = Sha256::new();
        let mut text = |text: &str| {
            hash.update((text.len() as u64).to_le_bytes());
            hash.update(text.as_bytes());
        };
        text(&self.id);
        text(match self.kind {
            RequestKind::Approval => "approval",
            RequestKind::Question => "question",
            RequestKind::Consent => "consent",
            RequestKind::Plan => "plan",
        });
        text(&self.title);
        text(&self.description);
        text(&self.fields.len().to_string());
        for field in &self.fields {
            text(&field.id);
            text(&field.label);
            text(&field.description);
            text(&field.initial);
            let flags = [field.multiple, field.secret, field.choices_only];
            text(
                &flags
                    .map(|flag| if flag { '1' } else { '0' })
                    .iter()
                    .collect::<String>(),
            );
            text(&field.choices.len().to_string());
            for choice in &field.choices {
                text(&choice.id);
                text(&choice.label);
                text(&choice.description);
            }
        }
        text(&self.actions.len().to_string());
        for action in &self.actions {
            text(&action.id);
            text(&action.label);
            text(&action.description);
        }
        if let Some(subject) = &self.subject {
            // Its JSON names every part, so one read as another differs.
            text(&serde_json::to_string(subject).unwrap_or_default());
        }
        let digest = hash.finalize();
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&digest[..16])
    }

    /// Whether refusing this request can carry a note to the agent.
    pub fn takes_denial_note(&self) -> bool {
        self.fields.iter().any(|field| field.id == DENIAL_NOTE)
    }

    /// `action` with `answers`, completed as the desktop completes an
    /// answer: the action must be one the request offers, a note goes only
    /// with a refusal that takes one, and every field is answered, a field
    /// left out with no values.
    pub fn complete_answer(
        &self,
        action: String,
        answers: Vec<Answer>,
    ) -> Result<Command, AnswerError> {
        if !self.actions.iter().any(|choice| choice.id == action) {
            return Err(AnswerError::NotOffered);
        }
        let noted = answers.iter().any(|answer| {
            answer.field == DENIAL_NOTE
                && answer.values.iter().any(|value| !value.trim().is_empty())
        });
        if noted && !(action == DENY && self.takes_denial_note()) {
            return Err(AnswerError::NoteNotTaken);
        }
        if let Some(unknown) = answers
            .iter()
            .find(|answer| !self.fields.iter().any(|field| field.id == answer.field))
        {
            return Err(AnswerError::UnknownField(unknown.field.clone()));
        }
        let answers = self
            .fields
            .iter()
            .map(|field| Answer {
                field: field.id.clone(),
                values: answers
                    .iter()
                    .find(|answer| answer.field == field.id)
                    .map(|answer| answer.values.clone())
                    .unwrap_or_default(),
            })
            .collect();
        Ok(Command::Answer {
            request_id: self.id.clone(),
            action,
            answers,
        })
    }

    /// Whether `action` may be given from outside the conversation: one
    /// this request offers that answers it alone, neither remembered past
    /// it nor approving a plan into a mode that edits unasked. See
    /// [`crate::automations::prompts::may_choose`].
    pub fn answers_alone(&self, action: &str) -> bool {
        self.actions.iter().any(|choice| {
            choice.id == action && crate::automations::prompts::may_choose(self, choice)
        })
    }

    /// Whether `choice` turns this request of `provider`'s down, as far as
    /// the request says. The provider's adapter, which may run in an older
    /// helper, decides whether an answer does; this says which to offer where
    /// only a refusal is accepted, and leaves out one it can't tell.
    pub fn refused_by(&self, provider: Provider, choice: &Choice) -> bool {
        let named = self.subject.as_ref().and_then(|it| it.refuses.as_ref());
        if named == Some(&choice.id) {
            return true;
        }
        if provider.speaks_acp() && self.kind == RequestKind::Approval {
            // The agent's own IDs and names say nothing.
            return choice.description == ACP_REJECT_ONCE_DESCRIPTION;
        }
        if provider == Provider::Codex && choice.id.starts_with("decision-") {
            // Codex's decisions are numbered, and named by the adapter. The
            // second name is an older helper's.
            return matches!(
                choice.label.as_str(),
                "Deny" | "Deny and cancel" | DENY_AND_STOP
            );
        }
        super::declines(&choice.id)
    }

    /// The plain reading of `action` for a provider whose action IDs say
    /// what they do, as Claude's do: a refusal by its ID, except one that
    /// ends the turn, and anything else an approval, unless it lasts or
    /// widens a mode (see [`Self::answers_alone`]).
    pub fn plain_answer_by_id(&self, action: &str) -> Option<PlainAnswer> {
        if !self.answers_alone(action) || matches!(action, "cancel" | "abort") {
            return None;
        }
        Some(if super::declines(action) {
            PlainAnswer::Refuse
        } else {
            PlainAnswer::Allow
        })
    }

    /// The answers to offer in one tap, given whether the request's summary
    /// shows all of it. An approval offers to allow it once and to refuse
    /// it; a question with one field and at most [`QUICK_CHOICES`] short
    /// choices, none described further, offers each choice. Nothing is
    /// offered for a request the
    /// person can't read whole, a lasting or wider permission, a plan or a
    /// form.
    /// `read` is the provider's plain reading of each action by ID.
    pub fn quick_answers(
        &self,
        whole: bool,
        read: impl Fn(&str) -> Option<PlainAnswer>,
    ) -> Vec<QuickAnswer> {
        if !whole {
            return Vec::new();
        }
        // An action is offered only as the provider reads it, and never
        // one that answers more than this request.
        let reads = |action: &super::Choice, reading| {
            read(&action.id) == Some(reading) && self.answers_alone(&action.id)
        };
        match self.kind {
            RequestKind::Approval => self.quick_approval(reads),
            RequestKind::Question => self.quick_question(reads),
            RequestKind::Plan | RequestKind::Consent => Vec::new(),
        }
    }

    fn quick_approval(
        &self,
        reads: impl Fn(&super::Choice, PlainAnswer) -> bool,
    ) -> Vec<QuickAnswer> {
        if self.fields.iter().any(|field| field.id != DENIAL_NOTE) {
            return Vec::new();
        }
        let allow = self
            .actions
            .iter()
            .find(|action| reads(action, PlainAnswer::Allow));
        let deny = self
            .actions
            .iter()
            .find(|action| reads(action, PlainAnswer::Refuse));
        let (Some(allow), Some(deny)) = (allow, deny) else {
            return Vec::new();
        };
        [(allow, false), (deny, true)]
            .into_iter()
            .map(|(action, declines)| QuickAnswer {
                label: action.label.clone(),
                action: action.id.clone(),
                // The approval's only field is the note, which the phone
                // never sees and the daemon answers empty as it completes
                // the answer.
                answers: Vec::new(),
                declines,
            })
            .collect()
    }

    fn quick_question(
        &self,
        reads: impl Fn(&super::Choice, PlainAnswer) -> bool,
    ) -> Vec<QuickAnswer> {
        let [field] = self.fields.as_slice() else {
            return Vec::new();
        };
        if field.multiple
            || field.secret
            || field.choices.is_empty()
            || field.choices.len() > QUICK_CHOICES
            || field.choices.iter().any(|choice| {
                // A choice's description says what choosing it does, which
                // a button with only its label would leave unread.
                choice.label.trim().is_empty()
                    || choice.label.chars().count() > QUICK_LABEL_CHARS
                    || !choice.description.trim().is_empty()
            })
        {
            return Vec::new();
        }
        let mut submits = self
            .actions
            .iter()
            .filter(|action| reads(action, PlainAnswer::Allow));
        let (Some(submit), None) = (submits.next(), submits.next()) else {
            return Vec::new();
        };
        field
            .choices
            .iter()
            .map(|choice| QuickAnswer {
                label: choice.label.clone(),
                action: submit.id.clone(),
                answers: vec![Answer {
                    field: field.id.clone(),
                    values: vec![choice.id.clone()],
                }],
                declines: false,
            })
            .collect()
    }
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
#[path = "request_answer_tests.rs"]
mod tests;
