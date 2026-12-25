//! Reads what a helper of another version says as far as this version knows
//! its words.
//!
//! A helper keeps the version it started with for as long as its conversation
//! lives, so any version of the daemon may read any other's. A reply is read
//! as it is first. Only when that fails is the part this version cannot read
//! left out, and the reply read again: one unknown word then costs a message
//! or a menu entry, never the conversation. What says who a helper is, and
//! what it owns, is never left out; a reply that words that differently is
//! refused whole. So is a request to a helper, which must do what it was
//! asked or say that it can't.
use super::super::Unread;
use super::journal::OutboxEntry;
use super::transport::Resident;
use crate::{
    agent::ActivityState,
    agent_execution::permission::Restriction,
    chat::{Item, Request, SkillReach, Snapshot, Usage},
};
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::{Value, value::RawValue};
use std::{
    collections::BTreeSet,
    sync::{Mutex, PoisonError},
};

/// How many parts of one entry are left out before it is given up.
const MOST_LEFT_OUT: usize = 256;

/// What a helper tells of its conversation.
pub(super) trait Told: DeserializeOwned {
    /// Reads what of `told` this version knows the words for, once it could
    /// not be read as it is.
    fn read_known(told: Value) -> Result<Self, String>;
}

impl Told for Resident {
    fn read_known(mut told: Value) -> Result<Self, String> {
        read_requests(&mut told);
        leave_out(
            &mut told,
            &[
                "provider_process",
                "session_id",
                "confirmed_session",
                "native_continuity",
                "close",
                "continuity_loss",
            ],
        )
    }
}

impl Told for Snapshot {
    fn read_known(mut told: Value) -> Result<Self, String> {
        read_requests(&mut told);
        read_items(&mut told);
        leave_out(&mut told, &["session_id", "native_continuity"])
    }
}

impl Told for Unread {
    fn read_known(mut told: Value) -> Result<Self, String> {
        read_items(&mut told);
        leave_out(&mut told, &[])
    }
}

impl Told for Vec<OutboxEntry> {
    /// An outcome that cannot be read still takes its turn, as one that
    /// settles nothing: none may be missing, or every later one would wait
    /// for it for good.
    fn read_known(mut told: Value) -> Result<Self, String> {
        for entry in told.as_array_mut().into_iter().flatten() {
            if leave_out::<OutboxEntry>(entry, &["sequence"]).is_err()
                && let Some(entry) = entry.as_object_mut()
            {
                entry.insert("update".into(), UNREAD_OUTCOME.into());
            }
        }
        serde_json::from_value(told).map_err(|error| error.to_string())
    }
}

/// [`Update::Presentation`](super::super::Update::Presentation) as written,
/// which no helper has as an outcome.
const UNREAD_OUTCOME: &str = "Presentation";

/// Reads each message by itself, so that a long conversation is read once and
/// not again for every message in it that has a part left out.
fn read_items(told: &mut Value) {
    if let Some(Value::Array(items)) = told.get_mut("items") {
        items.retain_mut(|item| leave_out::<Item>(item, &["id"]).is_ok());
    }
}

/// A request is shown and answered as its provider asked it, or not at all:
/// nobody approves what they were shown only in part. Its subject alone may
/// go, since the description says the same.
fn read_requests(told: &mut Value) {
    let Some(Value::Array(requests)) = told.get_mut("requests") else {
        return;
    };
    requests.retain_mut(|request| {
        let reads = |request: &Value| <Request as Deserialize>::deserialize(request).is_ok();
        if reads(request) {
            return true;
        }
        note("requests");
        request
            .as_object_mut()
            .is_some_and(|request| request.remove("subject").is_some())
            && reads(request)
    });
}

/// A reply, or part of one, that is read as [`Told`].
pub(super) struct Reading<T>(pub(super) T);

impl<'de, T: Told> Deserialize<'de> for Reading<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        told(deserializer).map(Self)
    }
}

/// Reads `told` as it is, or as [`Told`].
pub(super) fn read<T: Told>(told: Value) -> Result<T, String> {
    match T::deserialize(&told) {
        Ok(read) => Ok(read),
        Err(unread) => T::read_known(told).map_err(|_| unread.to_string()),
    }
}

/// For `#[serde(deserialize_with)]`; see [`Told`].
pub(super) fn told<'de, D: Deserializer<'de>, T: Told>(deserializer: D) -> Result<T, D::Error> {
    let text = Box::<RawValue>::deserialize(deserializer)?;
    let unread = match serde_json::from_str(text.get()) {
        Ok(read) => return Ok(read),
        Err(error) => error,
    };
    serde_json::from_str(text.get())
        .map_err(|error| error.to_string())
        .and_then(T::read_known)
        .map_err(|_| serde::de::Error::custom(unread))
}

/// For `#[serde(deserialize_with)]`: what restricts a conversation. One this
/// version cannot read still restricts it, so it is never left out.
pub(super) fn restrictions<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<Restriction>>, D::Error> {
    let known = |told| serde_json::from_value(told).unwrap_or(Restriction::UnreadableSettings);
    Ok(Some(match Value::deserialize(deserializer)? {
        Value::Array(told) => told.into_iter().map(known).collect(),
        _ => vec![Restriction::UnreadableSettings],
    }))
}

/// What `part` says when it says nothing, for one that every reply has and
/// that alone is no reason to lose the rest. No other part that is always
/// there can be made up.
fn nothing_said(part: &str) -> Option<Value> {
    match part {
        "activity" => serde_json::to_value(ActivityState::Unknown),
        "skill_reach" => serde_json::to_value(SkillReach::default()),
        "usage" => serde_json::to_value(Usage::default()),
        _ => return None,
    }
    .ok()
}

/// Reads `told`, leaving out each part that does not read, and whatever then
/// lacks a part it needs. Fails once nothing is left to leave out, or what
/// does not read is among `essential`.
fn leave_out<T: DeserializeOwned>(told: &mut Value, essential: &[&str]) -> Result<T, String> {
    for _ in 0..=MOST_LEFT_OUT {
        let error = match serde_path_to_error::deserialize::<_, T>(&*told) {
            Ok(read) => return Ok(read),
            Err(error) => error,
        };
        let path = steps(error.path());
        let known = matches!(path.last(), Some(Step::Key(key)) if nothing_said(key).is_some())
            || !matches!(path.first(), Some(Step::Key(key)) if essential.contains(&key.as_str()));
        if !known || !remove(told, &path) {
            return Err(error.into_inner().to_string());
        }
        note(
            &path
                .iter()
                .filter_map(|step| match step {
                    Step::Key(key) => Some(key.as_str()),
                    Step::Index(_) => None,
                })
                .collect::<Vec<_>>()
                .join("."),
        );
    }
    Err("Too much of a helper's reply cannot be read".into())
}

enum Step {
    Key(String),
    Index(usize),
}

/// Where reading stopped, as far as it is known.
fn steps(path: &serde_path_to_error::Path) -> Vec<Step> {
    use serde_path_to_error::Segment;
    path.iter()
        .map_while(|segment| match segment {
            // An externally tagged variant is the key of its own object.
            Segment::Map { key } | Segment::Enum { variant: key } => Some(Step::Key(key.clone())),
            Segment::Seq { index } => Some(Step::Index(*index)),
            Segment::Unknown => None,
        })
        .collect()
}

/// Removes the innermost part of `told` on `path`, or has it say nothing.
/// False when that part is `told` itself.
fn remove(told: &mut Value, path: &[Step]) -> bool {
    let Some((step, inner)) = path.split_first() else {
        return false;
    };
    let part = match step {
        Step::Key(key) => told.get_mut(key.as_str()),
        Step::Index(index) => told.get_mut(*index),
    };
    let Some(part) = part else {
        return false;
    };
    if remove(part, inner) {
        return true;
    }
    match (told, step) {
        (Value::Object(told), Step::Key(key)) => match nothing_said(key) {
            Some(nothing) if told.get(key) != Some(&nothing) => {
                told.insert(key.clone(), nothing).is_some()
            }
            _ => told.remove(key).is_some(),
        },
        (Value::Array(told), Step::Index(index)) => {
            told.remove(*index);
            true
        }
        _ => false,
    }
}

/// Says once per kind of part that it is being left out, by its name alone:
/// the part itself may hold what the conversation says.
fn note(part: &str) {
    static NOTED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let mut noted = NOTED.lock().unwrap_or_else(PoisonError::into_inner);
    if noted.len() < 64 && noted.insert(part.into()) {
        tracing::warn!(
            part,
            "a helper of another version says something this version does not know; leaving it out"
        );
    }
}

#[cfg(test)]
#[path = "reading_tests.rs"]
mod tests;
