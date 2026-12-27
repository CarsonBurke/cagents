//! Preserving unknown JSON fields when overwriting records written by a newer
//! release, following `crates/cagents-host/src/host/model/records.rs::keep_unknown`.
//!
//! When an older release writes back a record it read from storage, unknown
//! fields added by a newer release stay in place, while known fields that were
//! intentionally cleared (including `skip_serializing_if` omissions) or
//! replaced (including enum variant switches and changed entity IDs) are never
//! resurrected.

use super::{Result, to_json};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// `new` serialized over `stored`, keeping unknown fields from `stored` when
/// `stored` decodes as `T`. Falls back to `to_json(new)` if `stored` cannot be
/// decoded as `T`.
pub(super) fn keep_unknown<T: Serialize + DeserializeOwned>(
    stored: &str,
    new: &T,
) -> Result<String> {
    let Ok(known) = serde_json::from_str::<T>(stored) else {
        return to_json(new);
    };
    keep_unknown_with(stored, &known, new)
}

/// `new` serialized over `stored`, given that `stored` already decoded to
/// `known`, keeping what only another release knows of it.
pub(super) fn keep_unknown_with<T: Serialize + DeserializeOwned>(
    stored: &str,
    known: &T,
    new: &T,
) -> Result<String> {
    let known = to_json(known)?;
    let new = to_json(new)?;
    if known == stored {
        return Ok(new);
    }
    let Ok(mut stored_val) = serde_json::from_str::<Value>(stored) else {
        return Ok(new);
    };
    let known_val: Value = serde_json::from_str(&known)?;
    if !has_unknown(&stored_val, &known_val) {
        return Ok(new);
    }
    if known == new {
        return Ok(stored.to_owned());
    }
    let changed_val: Value = serde_json::from_str(&new)?;
    // None where the merged JSON doesn't round-trip back to `new`.
    let merged = |stored: &Value| {
        let candidate = merge(stored.clone(), &known_val, changed_val.clone()).to_string();
        serde_json::from_str::<T>(&candidate)
            .is_ok_and(|decoded| to_json(&decoded).is_ok_and(|encoded| encoded == new))
            .then_some(candidate)
    };
    if let Some(merged) = merged(&stored_val) {
        return Ok(merged);
    }
    // A field saved under a name it had before (e.g. a serde alias) would now
    // be present twice. Only such a key is dropped.
    let mut unknown = Vec::new();
    find_unknown(&stored_val, &known_val, "", &mut unknown);
    for (at, key) in unknown {
        let mut alone = known_val.clone();
        if let Some(value) = stored_val.pointer(&at).and_then(|object| object.get(&key))
            && let Some(Value::Object(object)) = alone.pointer_mut(&at)
        {
            object.insert(key.clone(), value.clone());
        }
        if merged(&alone).is_none()
            && let Some(Value::Object(object)) = stored_val.pointer_mut(&at)
        {
            object.remove(&key);
        }
    }
    Ok(merged(&stored_val).unwrap_or(new))
}

/// Whether `stored` contains any JSON object key absent from `known`.
fn has_unknown(stored: &Value, known: &Value) -> bool {
    match (stored, known) {
        (Value::Object(stored), Value::Object(known)) => stored
            .iter()
            .any(|(key, value)| known.get(key).is_none_or(|known| has_unknown(value, known))),
        (Value::Array(stored), Value::Array(known)) if stored.len() == known.len() => stored
            .iter()
            .zip(known)
            .any(|(stored, known)| has_unknown(stored, known)),
        _ => false,
    }
}

/// Finds each key of `stored` that `known` doesn't have, and the JSON pointer
/// to the object it lives in, where `at` points to `stored`.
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

/// Whether `known` and `new` describe the same JSON object: same `"id"` (when
/// present) and same internally-tagged string `"kind"` (when present).
///
/// Checking string `"kind"` avoids confusing an internally tagged enum variant
/// (such as `CardKind`, `#[serde(tag = "kind")]`) with a struct field whose
/// value is a nested object (such as `CardState::kind`).
fn same_object(
    known: &serde_json::Map<String, Value>,
    new: &serde_json::Map<String, Value>,
) -> bool {
    if known.get("id") != new.get("id") {
        return false;
    }
    match (known.get("kind"), new.get("kind")) {
        (Some(Value::String(a)), Some(Value::String(b))) => a == b,
        (Some(Value::String(_)), _) | (_, Some(Value::String(_))) => false,
        _ => true,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ElementId<'a> {
    Str(&'a str),
    Int(i64),
    Uint(u64),
}

fn element_id(value: &Value) -> Option<ElementId<'_>> {
    match value.as_object()?.get("id")? {
        Value::String(id) => Some(ElementId::Str(id.as_str())),
        Value::Number(number) => number
            .as_i64()
            .map(ElementId::Int)
            .or_else(|| number.as_u64().map(ElementId::Uint)),
        _ => None,
    }
}

/// Matches elements of an array by unique `"id"` so inserting, removing or
/// reordering items (such as `ProjectChannel` or `CardState`) preserves unknown
/// fields on the remaining items.
fn merge_array_by_id(stored: &[Value], known: &[Value], new: &[Value]) -> Option<Vec<Value>> {
    if stored.len() != known.len() || stored.is_empty() || new.is_empty() {
        return None;
    }
    let mut by_id = HashMap::with_capacity(stored.len());
    for (stored_item, known_item) in stored.iter().zip(known) {
        let id = element_id(known_item)?;
        if element_id(stored_item) != Some(id)
            || by_id.insert(id, (stored_item, known_item)).is_some()
        {
            return None;
        }
    }
    let mut seen_new = HashSet::with_capacity(new.len());
    for item in new {
        let id = element_id(item)?;
        if !seen_new.insert(id) {
            return None;
        }
    }
    Some(
        new.iter()
            .map(|item| {
                let id = element_id(item).expect("checked above");
                match by_id.get(&id) {
                    Some((stored_item, known_item)) => {
                        merge((*stored_item).clone(), known_item, item.clone())
                    }
                    None => item.clone(),
                }
            })
            .collect(),
    )
}

/// `stored` with what changed from `known` (everything this version reads of
/// `stored`) to `new`.
fn merge(stored: Value, known: &Value, new: Value) -> Value {
    if *known == new {
        return if has_unknown(&stored, known) {
            stored
        } else {
            new
        };
    }
    match (stored, known, new) {
        // With another ID or internally tagged variant, it is another thing,
        // of which `stored` says nothing.
        (Value::Object(stored), Value::Object(known), Value::Object(mut new))
            if same_object(known, &new) =>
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
            if stored.len() == known.len() =>
        {
            if let Some(merged) = merge_array_by_id(&stored, known, &new) {
                return Value::Array(merged);
            }
            if known.len() == new.len() {
                stored
                    .into_iter()
                    .zip(known)
                    .zip(new)
                    .map(|((stored, known), new)| merge(stored, known, new))
                    .collect()
            } else {
                Value::Array(new)
            }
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
    struct Item {
        id: String,
        width: f32,
        #[serde(default, alias = "remark", skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        kind: TaggedKind,
        #[serde(default)]
        children: Vec<Child>,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum TaggedKind {
        Alpha { id: String, count: u32 },
        Beta { id: String, label: String },
    }

    #[derive(Serialize, Deserialize)]
    struct Child {
        id: u32,
        done: bool,
    }

    fn rewrite(stored: &Value, change: impl FnOnce(&mut Item)) -> Value {
        let mut item: Item = serde_json::from_value(stored.clone()).unwrap();
        change(&mut item);
        let written = keep_unknown(&stored.to_string(), &item).unwrap();
        serde_json::from_str(&written).unwrap()
    }

    #[test]
    fn keeps_unknown_across_edits_array_growth_and_f32_while_dropping_cleared_and_switched_fields()
    {
        let stored = json!({
            "id": "item-1",
            "width": 0.3,
            "note": "keep or clear",
            "kind": {"kind": "alpha", "id": "shared-id", "count": 1, "future_alpha": "x"},
            "children": [
                {"id": 1, "done": false, "future_child": "c1"},
                {"id": 2, "done": false}
            ],
            "future_top": {"nested": true}
        });
        assert_eq!(rewrite(&stored, |_| {}), stored);

        // Clearing skip_serializing_if Option, updating fields, and adding/reordering children
        // keeps unknown fields on surviving items without resurrecting `note`.
        assert_eq!(
            rewrite(&stored, |item| {
                item.note = None;
                item.kind = TaggedKind::Alpha {
                    id: "shared-id".into(),
                    count: 2,
                };
                item.children.reverse();
                item.children.push(Child { id: 3, done: true });
            }),
            json!({
                "id": "item-1",
                "width": 0.3,
                "kind": {"kind": "alpha", "id": "shared-id", "count": 2, "future_alpha": "x"},
                "children": [
                    {"id": 2, "done": false},
                    {"id": 1, "done": false, "future_child": "c1"},
                    {"id": 3, "done": true}
                ],
                "future_top": {"nested": true}
            })
        );

        // Switching internally tagged `kind` (even with the same `id`) drops old variant's
        // unknown fields while preserving outer `Item` unknown fields.
        assert_eq!(
            rewrite(&stored, |item| {
                item.kind = TaggedKind::Beta {
                    id: "shared-id".into(),
                    label: "switched".into(),
                };
            }),
            json!({
                "id": "item-1",
                "width": 0.3,
                "note": "keep or clear",
                "kind": {"kind": "beta", "id": "shared-id", "label": "switched"},
                "children": [
                    {"id": 1, "done": false, "future_child": "c1"},
                    {"id": 2, "done": false}
                ],
                "future_top": {"nested": true}
            })
        );
    }

    #[test]
    fn prunes_only_conflicting_serde_alias_and_keeps_other_unknown_fields() {
        let stored = json!({
            "id": "item-1",
            "width": 0.5,
            "remark": "old alias",
            "kind": {"kind": "alpha", "id": "a", "count": 1},
            "children": [],
            "future_top": "keep"
        });
        assert_eq!(
            rewrite(&stored, |item| {
                item.kind = TaggedKind::Alpha {
                    id: "a".into(),
                    count: 2,
                };
            }),
            json!({
                "id": "item-1",
                "width": 0.5,
                "note": "old alias",
                "kind": {"kind": "alpha", "id": "a", "count": 2},
                "children": [],
                "future_top": "keep"
            })
        );
    }
}
