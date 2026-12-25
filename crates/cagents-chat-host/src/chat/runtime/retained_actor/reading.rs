//! Reads what a helper of another version says as far as this version knows
//! its words.
//!
//! A helper keeps the version it started with for as long as its conversation
//! lives, so any version of the daemon may read any other's. A reply is read
//! as it is first. Only when that fails is the part this version cannot read
//! left out, and the reply read again: one unknown word then costs a message
//! or a menu entry, never the conversation. A request for a person's answer
//! says when any part of it was left out. What says who a helper is, and
//! what it owns, is never left out; a reply that words that differently is
//! refused whole. So is a request to a helper, which must do what it was
//! asked or say that it can't.
use super::journal::OutboxEntry;
use super::transport::Resident;
use crate::{
    agent::ActivityState,
    agent_execution::{ResultSummary, State, Update},
    chat::{Item, Request, SkillReach, Snapshot, Subject, Usage},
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

    /// The requests in it that wait for an answer.
    fn requests(&self) -> &[Request] {
        &[]
    }
}

impl Told for Resident {
    fn requests(&self) -> &[Request] {
        &self.requests
    }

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
    fn requests(&self) -> &[Request] {
        &self.requests
    }

    fn read_known(mut told: Value) -> Result<Self, String> {
        read_requests(&mut told);
        // Each by itself, so that a long conversation is read once and not
        // again for every message in it that has a part left out.
        if let Some(Value::Array(items)) = told.get_mut("items") {
            items.retain_mut(|item| leave_out::<Item>(item, &["id"]).is_ok());
        }
        leave_out(&mut told, &["session_id", "native_continuity"])
    }
}

impl Told for Vec<OutboxEntry> {
    /// An outcome that cannot be read still takes its turn, as one that
    /// settles nothing or, for a run that ended, only that: none may be
    /// missing, or every later one would wait for it for good.
    fn read_known(mut told: Value) -> Result<Self, String> {
        for entry in told.as_array_mut().into_iter().flatten() {
            let ended = ended_run(entry);
            if leave_out::<OutboxEntry>(entry, &["sequence"]).is_err()
                && let Some(entry) = entry.as_object_mut()
            {
                entry.insert(
                    "update".into(),
                    ended.unwrap_or_else(|| UNREAD_OUTCOME.into()),
                );
            }
        }
        serde_json::from_value(told).map_err(|error| error.to_string())
    }
}

/// The end of a run that `entry` tells of, however it says that the run
/// ended. Nothing tells of it again, so without it the run would never end
/// here; how it ended is what stays unknown.
fn ended_run(entry: &Value) -> Option<Value> {
    let told = entry.get("update")?.get("Execution")?;
    let finished = told.get("update")?.get("Finished")?;
    let mut result = finished
        .get("result")
        .and_then(|result| leave_out::<ResultSummary>(&mut result.clone(), &[]).ok())
        .unwrap_or_default();
    result.diagnostic.get_or_insert_with(|| {
        "This chat runs in another version of cagents, which said how the turn ended in words \
         this version doesn\u{2019}t know."
            .into()
    });
    serde_json::to_value(super::super::Update::Execution {
        run: part(told, "run")?,
        update: Update::Finished {
            state: State::Interrupted,
            result,
        },
    })
    .ok()
}

/// [`Update::Presentation`](super::super::Update::Presentation) as written,
/// which no helper has as an outcome.
const UNREAD_OUTCOME: &str = "Presentation";

/// Nobody may take part of a request for all of it, so one that does not read
/// whole says so, and is left to a person.
fn read_requests(told: &mut Value) {
    let Some(Value::Array(requests)) = told.get_mut("requests") else {
        return;
    };
    let mut in_part = Vec::new();
    requests.retain_mut(|request| {
        let known = match <Request as Deserialize>::deserialize(&*request) {
            Ok(known) if !says_more(request, &known) => return true,
            Ok(mut known) => {
                known.leave_part_unread();
                Some(known)
            }
            Err(_) => known_of_request(request),
        };
        note("requests");
        let Some(known) = known else {
            return false;
        };
        let Ok(shown) = serde_json::to_value(&known) else {
            return false;
        };
        *request = shown;
        in_part.push(known.id);
        true
    });
    // What it says of the request in a line may not be all of it either.
    if let Some(Value::Object(readings)) = told.get_mut("request_readings") {
        readings.retain(|id, _| !in_part.contains(id));
    }
}

/// Whether `told`, which reads as `known`, says something this version does
/// not know: a field that isn't among those `known` has, unless it says
/// nothing.
fn says_more(told: &Value, known: &Request) -> bool {
    fn beyond(told: &Value, known: &Value) -> bool {
        match (told, known) {
            (Value::Object(told), Value::Object(known)) => {
                told.iter().any(|(name, told)| match known.get(name) {
                    Some(known) => beyond(told, known),
                    None => says_something(told),
                })
            }
            (Value::Array(told), Value::Array(known)) => {
                told.len() != known.len()
                    || told
                        .iter()
                        .zip(known)
                        .any(|(told, known)| beyond(told, known))
            }
            _ => false,
        }
    }
    serde_json::to_value(known).is_ok_and(|known| beyond(told, &known))
}

fn says_something(told: &Value) -> bool {
    match told {
        Value::Null => false,
        Value::Bool(told) => *told,
        Value::Number(told) => told.as_f64() != Some(0.0),
        Value::String(told) => !told.is_empty(),
        Value::Array(told) => told.iter().any(says_something),
        Value::Object(told) => told.values().any(says_something),
    }
}

/// What this version knows of a request it can't read whole. `None` for one
/// that nothing could answer.
fn known_of_request(request: &Value) -> Option<Request> {
    let title: String = part(request, "title").unwrap_or_default();
    let description: String = part(request, "description").unwrap_or_default();
    // Its answers go with what it asks to be filled in.
    let (fields, actions) = part(request, "fields")
        .zip(part(request, "actions"))
        .unwrap_or_default();
    Some(Request {
        kind: part(request, "kind").unwrap_or_default(),
        id: part(request, "id")?,
        subject: Some(Box::new(Subject::unread(&title, &description))),
        title,
        description,
        fields,
        actions,
    })
}

/// The part `name` of `told`, if it is there and reads.
fn part<T: DeserializeOwned>(told: &Value, name: &str) -> Option<T> {
    T::deserialize(told.get(name)?).ok()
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
    let unread = match T::deserialize(&told) {
        Ok(read) => {
            let asked = told.get("requests").and_then(Value::as_array);
            if are_whole(read.requests(), asked.map_or(&[], Vec::as_slice)) {
                return Ok(read);
            }
            None
        }
        Err(error) => Some(error.to_string()),
    };
    T::read_known(told).map_err(|error| unread.unwrap_or(error))
}

/// For `#[serde(deserialize_with)]`; see [`Told`].
pub(super) fn told<'de, D: Deserializer<'de>, T: Told>(deserializer: D) -> Result<T, D::Error> {
    #[derive(Deserialize)]
    struct Asked {
        requests: Vec<Value>,
    }
    let text = Box::<RawValue>::deserialize(deserializer)?;
    let unread = match serde_json::from_str::<T>(text.get()) {
        Ok(read) if read.requests().is_empty() => return Ok(read),
        Ok(read) => {
            let asked = serde_json::from_str::<Asked>(text.get());
            if asked.is_ok_and(|asked| are_whole(read.requests(), &asked.requests)) {
                return Ok(read);
            }
            None
        }
        Err(error) => Some(error.to_string()),
    };
    serde_json::from_str(text.get())
        .map_err(|error| error.to_string())
        .and_then(T::read_known)
        .map_err(|error| serde::de::Error::custom(unread.unwrap_or(error)))
}

/// Whether `requests` are all that `told` says of them.
fn are_whole(requests: &[Request], told: &[Value]) -> bool {
    requests.len() == told.len()
        && requests
            .iter()
            .zip(told)
            .all(|(request, told)| !says_more(told, request))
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
