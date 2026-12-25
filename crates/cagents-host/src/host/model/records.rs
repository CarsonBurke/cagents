//! Reading and writing records that a later release may have written: releases
//! take turns on one store. A record can hold a value this version has no word
//! for, which leaves it out of the lists here, or a field it doesn't know,
//! which stays when the record is written again.

use super::execution::encode;
use rusqlite::{Connection, OptionalExtension, Params, Statement};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    fmt::Display,
    sync::{Mutex, PoisonError},
};

/// What row `id` of `table` was read as, for a list, which goes on without
/// one that can't be read. Lists are read again and again, so each such row
/// is logged once. A try-out counts them.
pub(in crate::host) fn readable<T>(
    table: &'static str,
    id: &str,
    read: Result<T, impl Display>,
) -> Option<T> {
    static LOGGED: Mutex<BTreeSet<(&str, String)>> = Mutex::new(BTreeSet::new());
    crate::host::try_out::saw(table, id, read.is_ok());
    match read {
        Ok(record) => Some(record),
        Err(error) => {
            let mut logged = LOGGED.lock().unwrap_or_else(PoisonError::into_inner);
            if logged.insert((table, id.to_owned())) {
                tracing::warn!(table, id, %error, "a saved record can't be read, so lists leave it out");
            }
            None
        }
    }
}

/// What a list's `query` selects of `table`, each row an ID and its record,
/// without those that can't be read. It reads a row when the list takes it, so
/// a page is full even where one is left out.
pub(super) fn read_list<T: DeserializeOwned>(
    table: &'static str,
    query: &mut Statement<'_>,
    params: impl Params,
) -> Result<impl Iterator<Item = Result<T, String>>, String> {
    let rows = query
        .query_map(params, |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|error| error.to_string())?;
    Ok(rows.filter_map(move |row| match row {
        Ok((id, record)) => readable(table, &id, serde_json::from_str(&record)).map(Ok),
        Err(error) => Some(Err(error.to_string())),
    }))
}

/// `run` as the record to write over the one stored of it.
pub(super) fn run_over_stored(
    db: &Connection,
    run: &crate::agent_execution::Run,
) -> Result<String, String> {
    over_stored(
        db,
        "SELECT record FROM agent_runs WHERE id = ?1",
        run.id,
        run,
    )
}

/// `agent` as the record to write over the one stored of it. That can say
/// that the agent's process stopped, which each writer keeps or drops itself.
pub(super) fn agent_over_stored(
    db: &Connection,
    agent: &crate::agent_execution::Agent,
) -> Result<String, String> {
    over_stored(
        db,
        "SELECT json_remove(record, '$.process_end') FROM agents WHERE id = ?1",
        agent.id,
        agent,
    )
}

/// `new` as the record to write over the one that `stored` selects of `id`,
/// with what only a later release knows of it. Fails where that one can't be
/// read, rather than lose what it says.
pub(in crate::host) fn over_stored<T: Serialize + DeserializeOwned>(
    db: &Connection,
    stored: &str,
    id: impl Display,
    new: &T,
) -> Result<String, String> {
    let stored: Option<String> = db
        .prepare_cached(stored)
        .and_then(|mut query| {
            query
                .query_row([id.to_string()], |row| row.get(0))
                .optional()
        })
        .map_err(|error| error.to_string())?;
    match stored {
        Some(stored) => keep_unknown(&stored, new),
        None => encode(new),
    }
}

pub(in crate::host) fn keep_unknown<T: Serialize + DeserializeOwned>(
    stored: &str,
    new: &T,
) -> Result<String, String> {
    let known = serde_json::from_str::<T>(stored)
        .map_err(|error| format!("The saved record can't be read: {error}"))?;
    keep_unknown_with(stored, &known, new)
}

pub(in crate::host) fn keep_unknown_with<T: Serialize + DeserializeOwned>(
    stored: &str,
    known: &T,
    new: &T,
) -> Result<String, String> {
    let known = encode(known)?;
    let new = encode(new)?;
    if known == stored {
        return Ok(new);
    }
    let value =
        |record: &str| serde_json::from_str::<Value>(record).map_err(|error| error.to_string());
    let (mut stored, known, changed) = (value(stored)?, value(&known)?, value(&new)?);
    // None where it doesn't say what `new` does.
    let merged = |stored: &Value| {
        let merged = merge(stored.clone(), &known, changed.clone()).to_string();
        serde_json::from_str::<T>(&merged)
            .is_ok_and(|merged| encode(&merged).is_ok_and(|merged| merged == new))
            .then_some(merged)
    };
    if let Some(merged) = merged(&stored) {
        return Ok(merged);
    }
    // A field saved under a name it had before would now be there twice. Only
    // such a one goes.
    let mut unknown = Vec::new();
    find_unknown(&stored, &known, "", &mut unknown);
    for (at, key) in unknown {
        let mut alone = known.clone();
        if let Some(value) = stored.pointer(&at).and_then(|object| object.get(&key))
            && let Some(Value::Object(object)) = alone.pointer_mut(&at)
        {
            object.insert(key.clone(), value.clone());
        }
        if merged(&alone).is_none()
            && let Some(Value::Object(object)) = stored.pointer_mut(&at)
        {
            object.remove(&key);
        }
    }
    Ok(merged(&stored).unwrap_or(new))
}

/// Finds each key of `stored` that `known` doesn't have, and the pointer to the
/// object it is in, where `at` is the one to `stored`.
fn find_unknown(stored: &Value, known: &Value, at: &str, found: &mut Vec<(String, String)>) {
    match (stored, known) {
        (Value::Object(stored), Value::Object(known)) => {
            for (key, stored) in stored {
                if let Some(known) = known.get(key) {
                    let key = key.replace('~', "~0").replace('/', "~1");
                    find_unknown(stored, known, &format!("{at}/{key}"), found);
                } else {
                    found.push((at.to_owned(), key.clone()));
                }
            }
        }
        (Value::Array(stored), Value::Array(known)) if stored.len() == known.len() => {
            for (index, (stored, known)) in stored.iter().zip(known).enumerate() {
                find_unknown(stored, known, &format!("{at}/{index}"), found);
            }
        }
        _ => {}
    }
}

/// `stored` with what changed from `known`, which is all this version reads of
/// it, to `new`.
fn merge(stored: Value, known: &Value, new: Value) -> Value {
    if *known == new {
        return stored;
    }
    match (stored, known, new) {
        // With another ID it is another thing, of which `stored` says nothing.
        (Value::Object(stored), Value::Object(known), Value::Object(mut new))
            if known.get("id") == new.get("id") =>
        {
            for (key, stored) in stored {
                let value = match (known.get(&key), new.remove(&key)) {
                    (Some(known), Some(new)) => merge(stored, known, new),
                    (None, Some(new)) => new,
                    (None, None) => stored,
                    (Some(_), None) => continue,
                };
                new.insert(key, value);
            }
            Value::Object(new)
        }
        (Value::Array(stored), Value::Array(known), Value::Array(new))
            if stored.len() == known.len() && known.len() == new.len() =>
        {
            stored
                .into_iter()
                .zip(known)
                .zip(new)
                .map(|((stored, known), new)| merge(stored, known, new))
                .collect()
        }
        (_, _, new) => new,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde_json::json;

    #[derive(Serialize, Deserialize)]
    struct Record {
        step: Step,
        #[serde(default, alias = "remark", skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        #[serde(default)]
        parts: Vec<Part>,
    }

    #[derive(Serialize, Deserialize)]
    enum Step {
        Waits { until: u64 },
        Done { at: u64 },
    }

    #[derive(Serialize, Deserialize)]
    struct Part {
        id: u32,
        done: bool,
    }

    /// `stored` written again after `change`.
    fn rewritten(stored: &Value, change: impl FnOnce(&mut Record)) -> Value {
        let mut record: Record = serde_json::from_value(stored.clone()).unwrap();
        change(&mut record);
        let written = keep_unknown(&stored.to_string(), &record).unwrap();
        serde_json::from_str(&written).unwrap()
    }

    #[test]
    fn a_record_written_again_keeps_what_is_unknown_of_what_it_still_says() {
        let stored = json!({
            "step": {"Waits": {"until": 1, "later": "a"}},
            "note": "until noon",
            "parts": [{"id": 1, "done": false, "later": "b"}, {"id": 2, "done": false}],
            "later": {"more": "c"},
        });
        assert_eq!(rewritten(&stored, |_| {}), stored);
        assert_eq!(
            rewritten(&stored, |record| {
                record.step = Step::Waits { until: 2 };
                record.note = None;
                record.parts[0].done = true;
            }),
            json!({
                "step": {"Waits": {"until": 2, "later": "a"}},
                "parts": [{"id": 1, "done": true, "later": "b"}, {"id": 2, "done": false}],
                "later": {"more": "c"},
            })
        );
        // Another variant and other parts are not what the unknown was of.
        assert_eq!(
            rewritten(&stored, |record| {
                record.step = Step::Done { at: 3 };
                record.parts[0].id = 3;
            }),
            json!({
                "step": {"Done": {"at": 3}},
                "note": "until noon",
                "parts": [{"id": 3, "done": false}, {"id": 2, "done": false}],
                "later": {"more": "c"},
            })
        );
        assert_eq!(
            rewritten(&stored, |record| {
                record.parts.remove(0);
            })["parts"],
            json!([{"id": 2, "done": false}])
        );
    }

    #[test]
    fn a_record_that_would_say_something_else_is_written_as_this_version_has_it() {
        let stored = json!({
            "step": {"Done": {"at": 1}},
            "remark": "old name",
            "parts": [{"id": 1, "done": false, "later": "b"}],
            "later": "c",
        });
        assert_eq!(
            rewritten(&stored, |record| record.step = Step::Done { at: 2 }),
            json!({
                "step": {"Done": {"at": 2}},
                "note": "old name",
                "parts": [{"id": 1, "done": false, "later": "b"}],
                "later": "c",
            }),
            "only the field that is known by another name goes"
        );
        let unreadable = json!({"step": "Later"}).to_string();
        let new = Record {
            step: Step::Done { at: 1 },
            note: None,
            parts: Vec::new(),
        };
        assert!(keep_unknown(&unreadable, &new).is_err());
    }
}
