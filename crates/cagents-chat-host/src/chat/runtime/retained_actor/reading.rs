//! Reads what a helper of another version says as far as this version knows
//! its words.
//!
//! A helper keeps the version it started with for as long as its conversation
//! lives, so any version of the daemon may read any other's. A reply is read
//! as it is first. Only when that fails is the part this version cannot read
//! left out, and the reply read again: one unknown word then costs a message
//! or a menu entry, never the conversation. A message that says nothing this
//! version knows keeps its place and says so, and a request for a person's
//! answer says when any part of it was left out. What says who a helper is, and
//! what it owns, is never left out; a reply that words that differently is
//! refused whole. So is a request to a helper, which must do what it was
//! asked or say that it can't.
use super::super::Unread;
use super::final_snapshot::Newest;
use super::journal::OutboxEntry;
use super::transport::Resident;
use crate::{
    agent::ActivityState,
    agent_execution::{ResultSummary, State, Update, permission::Restriction},
    chat::{
        Item, ItemContent, Phase, Request, RequestReading, Role, SkillReach, Snapshot, Subject,
        ToolStatus, Usage, own_window::Scope, presentation::Presentation, subject::UNREAD_ITEM,
    },
    model::TerminalId,
    terminal_ipc::ServerResponse,
};
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, value::RawValue};
use std::{
    collections::{BTreeMap, BTreeSet},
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

    /// What it says of them in a line, by their IDs.
    fn request_readings(&self) -> Option<&BTreeMap<String, RequestReading>> {
        None
    }
}

/// [`Told::requests`] and [`Told::request_readings`] as they came.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Asked {
    requests: Vec<Value>,
    request_readings: Map<String, Value>,
}

impl Asked {
    /// Whether `read` has all that this says. Nobody may take part of a
    /// request, or of the line it is answered from, for all of it.
    fn is_whole_in(&self, read: &impl Told) -> bool {
        let requests = read.requests();
        requests.len() == self.requests.len()
            && requests
                .iter()
                .zip(&self.requests)
                .all(|(known, told)| !says_more(told, known))
            && read.request_readings().is_none_or(|readings| {
                self.request_readings.iter().all(|(id, told)| {
                    readings
                        .get(id)
                        .is_some_and(|known| !says_more(told, known))
                })
            })
    }
}

impl Told for Resident {
    fn requests(&self) -> &[Request] {
        &self.requests
    }

    fn request_readings(&self) -> Option<&BTreeMap<String, RequestReading>> {
        Some(&self.request_readings)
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

/// What a [`Snapshot`] is worth nothing without.
const SNAPSHOT_ESSENTIAL: &[&str] = &["session_id", "native_continuity"];

impl Told for Snapshot {
    fn requests(&self) -> &[Request] {
        &self.requests
    }

    fn read_known(mut told: Value) -> Result<Self, String> {
        read_requests(&mut told);
        read_items(&mut told);
        read_subagents(&mut told);
        leave_out(&mut told, SNAPSHOT_ESSENTIAL)
    }
}

impl Told for Unread {
    fn read_known(mut told: Value) -> Result<Self, String> {
        read_items(&mut told);
        leave_out(&mut told, &[])
    }
}

impl Told for Newest {
    fn read_known(mut told: Value) -> Result<Self, String> {
        read_items(&mut told);
        leave_out(&mut told, &[])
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

/// Each message by itself, so that a long conversation is read once and not
/// again for every message in it that has a part left out.
fn read_items(told: &mut Value) {
    if let Some(Value::Array(items)) = told.get_mut("items") {
        items.retain_mut(|item| {
            leave_out::<Item>(item, &["id"]).is_ok()
                || unread_item(item).map(|unread| *item = unread).is_some()
        });
    }
}

/// A subagent stays when its status is a word this version doesn't know: what
/// changes names each of them, as it does the messages. It counts as working,
/// as one does for a window that doesn't know how it waits.
fn read_subagents(told: &mut Value) {
    if let Some(Value::Array(subagents)) = told.get_mut("subagents") {
        for subagent in subagents {
            read_items(subagent);
            if let Some(status) = subagent.get_mut("status")
                && ToolStatus::deserialize(&*status).is_err()
            {
                note("subagents.status");
                *status = "Running".into();
            }
        }
    }
}

/// Stands where `item` does. What changes in a conversation is told by the
/// messages it names, so one that went missing would have to be told again
/// with all the others, each time.
fn unread_item(item: &Value) -> Option<Value> {
    serde_json::to_value(Item {
        id: part(item, "id")?,
        role: Role::System,
        content: ItemContent::Text {
            text: UNREAD_ITEM.into(),
            thinking: false,
            phase: Phase::default(),
        },
        started_at: part(item, "started_at"),
        at: part(item, "at"),
    })
    .ok()
}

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
        readings.retain(|id, reading| {
            !in_part.contains(id)
                && <RequestReading as Deserialize>::deserialize(&*reading)
                    .is_ok_and(|known| !says_more(reading, &known))
        });
    }
}

/// Whether `told`, which reads as `known`, says something this version does
/// not know: a field that isn't among those `known` has, unless it says
/// nothing.
fn says_more(told: &Value, known: &impl Serialize) -> bool {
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
        Ok(read) if read.requests().is_empty() => return Ok(read),
        Ok(read) => {
            if Asked::deserialize(&told).is_ok_and(|asked| asked.is_whole_in(&read)) {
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
    let text = Box::<RawValue>::deserialize(deserializer)?;
    let unread = match serde_json::from_str::<T>(text.get()) {
        Ok(read) if read.requests().is_empty() => return Ok(read),
        Ok(read) => {
            let asked = serde_json::from_str::<Asked>(text.get());
            if asked.is_ok_and(|asked| asked.is_whole_in(&read)) {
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

/// What a helper presents of its conversation to whoever looks at it.
// Never stored: whoever asked for it takes it apart at once.
#[allow(clippy::large_enum_variant)]
pub(super) enum Presented {
    Known(ServerResponse),
    /// What changed, in words this version doesn't all know. A change is
    /// taken whole or not at all: ask for the conversation itself.
    UnknownChange,
}

impl<'de> Deserialize<'de> for Presented {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// [`ServerResponse`], as far as a conversation is presented with it.
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        #[allow(clippy::large_enum_variant)]
        enum Response {
            ChatSnapshot {
                chat_id: TerminalId,
                snapshot: Option<Reading<Snapshot>>,
            },
            ChatUpdate {
                chat_id: TerminalId,
                update: Box<RawValue>,
            },
        }
        Ok(match Response::deserialize(deserializer)? {
            Response::ChatSnapshot { chat_id, snapshot } => {
                Self::Known(ServerResponse::ChatSnapshot {
                    chat_id,
                    snapshot: snapshot.map(|Reading(snapshot)| snapshot),
                })
            }
            Response::ChatUpdate { chat_id, update } => match read_change(&update) {
                Some(update) => Self::Known(ServerResponse::ChatUpdate { chat_id, update }),
                None => Self::UnknownChange,
            },
        })
    }
}

/// What changed, unless this version doesn't know a word of the messages in
/// it. What goes with them is told whole each time, so of that it is read as
/// far as it is known, as in a [`Snapshot`].
fn read_change(told: &RawValue) -> Option<Presentation> {
    #[derive(Deserialize)]
    struct Changed {
        metadata: Asked,
    }
    if let Ok(read) = serde_json::from_str::<Presentation>(told.get())
        && (read.metadata.requests.is_empty()
            || serde_json::from_str::<Changed>(told.get())
                .is_ok_and(|changed| changed.metadata.is_whole_in(&read.metadata)))
    {
        return Some(read);
    }
    let mut told: Value = serde_json::from_str(told.get()).ok()?;
    let metadata = told.get_mut("metadata")?;
    read_requests(metadata);
    read_subagents(metadata);
    leave_out::<Snapshot>(metadata, SNAPSHOT_ESSENTIAL).ok()?;
    Presentation::deserialize(told).ok()
}

/// Which window a helper says it shows, or `None` where this version doesn't
/// know that kind.
pub(super) struct Shown(pub(super) Option<Scope>);

impl<'de> Deserialize<'de> for Shown {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Value::deserialize(deserializer).map(|told| Self(Scope::deserialize(told).ok()))
    }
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

/// For `#[serde(deserialize_with)]` on a conversation's newest messages, which
/// a helper leaves beside its final window. Where they don't read, that window
/// is shown, as when an older helper left none.
pub(super) fn newest<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Newest>, D::Error> {
    let told = Option::<Box<RawValue>>::deserialize(deserializer)?;
    Ok(told
        .and_then(|told| serde_json::from_str::<Reading<Newest>>(told.get()).ok())
        .map(|Reading(newest)| newest))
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
