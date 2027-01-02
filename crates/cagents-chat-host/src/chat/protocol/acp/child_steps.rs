//! What an Antigravity subagent did, from its own conversation.
//!
//! The parent's stream tells of some of a subagent's calls and of none of what
//! it wrote. Its conversation has all of it, and is read as it grows: each
//! look reads the steps that came since, and those that were still under way.
use super::saved_steps::{ERROR_MESSAGE, GENERIC, PLANNER_RESPONSE, SavedStep};
use super::subagent_records::{Records, Stamp, step_time};
use super::tools::Calls;
use super::{Item, ItemContent, Role, tool_item};
use crate::chat::Phase;
use rusqlite::{Connection, OptionalExtension as _, Row, params};
use serde_json::Value;
use std::collections::VecDeque;

/// The most steps one look reads, the newest. A subagent's transcript keeps
/// fewer rows than this.
const MOST_STEPS: usize = 96;
/// How much those steps have in them, which is more than a transcript keeps
/// too, as an edit has the whole file in it. A step with more isn't shown.
const MOST_BYTES: usize = 4 * 1024 * 1024;
/// The steps under way that are looked at again. Only steps that run side by
/// side are, so this is beyond what Antigravity starts.
const MOST_OPEN: usize = 32;

/// How far a subagent's conversation has been read.
#[derive(Default)]
pub(super) struct Reading {
    /// Its conversation's files as they were when last read.
    pub stamp: Option<Stamp>,
    /// The last step seen.
    through: Option<i64>,
    /// The steps that were still under way.
    open: Vec<Open>,
    /// The latest calls it showed the end of.
    ended: VecDeque<String>,
}

#[derive(Clone)]
struct Open {
    step: i64,
    /// The row that shows it.
    row: Option<String>,
    /// The subagent came to rest with it under way, so its row was settled.
    /// Only its own end changes that.
    settled: bool,
}

impl Reading {
    /// The rows shown as under way, for the caller to settle.
    pub fn settle(&mut self) -> Vec<String> {
        let open = self.open.iter_mut().filter(|open| !open.settled);
        open.filter_map(|open| {
            open.settled = true;
            open.row.clone()
        })
        .collect()
    }

    /// Notes that the transcript shows how the call `id` ended as it has it.
    pub fn end(&mut self, id: &str) {
        if self.ended.len() == MOST_STEPS {
            self.ended.pop_front();
        }
        self.ended.push_back(id.to_owned());
    }

    /// Whether it showed how the call `id` ended, which has all of the call.
    pub fn has_ended(&self, id: &str) -> bool {
        self.ended.iter().any(|ended| ended == id)
    }

    /// Keeps whichever reading is further along, and remembers every call
    /// either showed the end of.
    pub fn merge(&mut self, other: Self) {
        let take_other = match (self.stamp.is_some(), other.stamp.is_some()) {
            (_, false) => false,
            (false, true) => true,
            (true, true) => match other.through.cmp(&self.through) {
                std::cmp::Ordering::Greater => true,
                std::cmp::Ordering::Less => false,
                std::cmp::Ordering::Equal => {
                    other.open.len() < self.open.len()
                        || (other.open.len() == self.open.len()
                            && other.ended.len() > self.ended.len())
                }
            },
        };
        let (other_open, other_ended) = if take_other {
            let earlier = std::mem::replace(self, other);
            (earlier.open, earlier.ended)
        } else {
            (other.open, other.ended)
        };
        for open in &mut self.open {
            if other_open
                .iter()
                .any(|was| was.step == open.step && was.settled)
            {
                open.settled = true;
            }
        }
        for id in other_ended.into_iter().rev() {
            if self.ended.len() >= MOST_STEPS {
                break;
            }
            if !self.has_ended(&id) {
                self.ended.push_front(id);
            }
        }
    }
}

/// What one read of a subagent's conversation found.
#[derive(Default)]
pub(super) struct News {
    pub rows: Vec<Shown>,
    /// The rows of steps that it has no more.
    pub gone: Vec<String>,
}

/// A row of the subagent's transcript.
pub(super) struct Shown {
    pub item: Item,
    /// What the conversation says of the call it shows, if it shows one that
    /// has ended.
    pub ended: Option<Value>,
}

struct Found {
    step: SavedStep,
    live: bool,
    ended: Option<u64>,
}

fn found(row: &Row<'_>) -> rusqlite::Result<Found> {
    let format: i64 = row.get(4)?;
    if format != 0 {
        return Err(rusqlite::Error::IntegralValueOutOfRange(4, format));
    }
    let status: i64 = row.get(2)?;
    Ok(Found {
        step: SavedStep {
            index: row.get(0)?,
            kind: row.get(1)?,
            payload: row
                .get_ref(3)?
                .as_blob_or_null()?
                .unwrap_or_default()
                .to_owned(),
        },
        live: super::subagent_records::LIVE.contains(&status),
        ended: row.get_ref(5)?.as_blob_or_null()?.and_then(step_time),
    })
}

const COLUMNS: &str =
    "SELECT idx, step_type, status, step_payload, step_format, metadata FROM steps";

/// The newest steps after `after` that one look reads, in order.
fn newest(connection: &Connection, after: i64) -> rusqlite::Result<Vec<i64>> {
    let mut statement = connection.prepare(
        "SELECT idx, ifnull(length(step_payload), 0) FROM steps
         WHERE idx > ?1 AND step_type IN (?2, ?3, ?4) ORDER BY idx DESC LIMIT ?5",
    )?;
    let mut rows = statement.query(params![
        after,
        PLANNER_RESPONSE,
        ERROR_MESSAGE,
        GENERIC,
        MOST_STEPS as i64
    ])?;
    let (mut steps, mut bytes) = (Vec::new(), 0_usize);
    while let Some(row) = rows.next()? {
        let size: usize = row.get(1)?;
        if size > MOST_BYTES {
            continue;
        }
        bytes += size;
        if bytes > MOST_BYTES {
            break;
        }
        steps.push(row.get(0)?);
    }
    steps.reverse();
    Ok(steps)
}

impl Records {
    /// What the subagent's conversation `child` shows that `reading` has not,
    /// in order. `None` when it can't be read now, which leaves `reading` as
    /// it was.
    pub fn steps(&self, child: &str, reading: &mut Reading) -> Option<News> {
        let stamp = self.stamp(child)?;
        let (found, through) = self.read(child, |connection| {
            let after = reading.through.unwrap_or(i64::MIN);
            let steps = newest(connection, after)?;
            let through = steps.last().copied().or(reading.through);
            let again = reading.open.iter().map(|open| open.step);
            let mut statement = connection.prepare(&format!("{COLUMNS} WHERE idx = ?1"))?;
            let found = again
                .chain(steps)
                .map(|index| statement.query_row([index], found).optional())
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok((found, through))
        })?;
        let mut before = std::mem::take(&mut reading.open).into_iter();
        let mut calls = Calls::default();
        let (mut news, mut open) = (News::default(), Vec::new());
        for found in found {
            let before = before.next();
            // One that is gone was taken back.
            let Some(found) = found else {
                news.gone.extend(before.and_then(|open| open.row));
                continue;
            };
            let rows = self.show(child, &found, &mut calls);
            if found.live {
                let row = rows.first().map(|row| row.item.id.clone());
                let settled = before.as_ref().is_some_and(|open| open.settled);
                open.push(Open {
                    step: found.step.index,
                    row: row.clone(),
                    settled,
                });
                if settled || before.is_some_and(|open| open.row.is_some() && open.row == row) {
                    continue;
                }
            }
            news.rows.extend(rows);
        }
        let past = open.len().saturating_sub(MOST_OPEN);
        open.drain(..past);
        reading.open = open;
        reading.through = through;
        reading.stamp = Some(stamp);
        Some(news)
    }

    /// The rows of a step. What the agent is still writing has none yet.
    fn show(&self, child: &str, found: &Found, calls: &mut Calls) -> Vec<Shown> {
        let Found { step, live, ended } = found;
        if *live && step.kind != GENERIC {
            return Vec::new();
        }
        let mut shown = Vec::new();
        // Each message has a row of its own, so none stands apart from others.
        for mut update in step.updates(&self.folder, &mut false) {
            let (ended_call, mut item) = match update["toolCallId"].as_str().map(str::to_owned) {
                Some(call) => {
                    // As its stream tells it, which may yet tell of this call.
                    let call = format!("{child}:{call}");
                    update["toolCallId"] = call.into();
                    if *live {
                        update["status"] = "in_progress".into();
                        if let Some(raw) = update["rawOutput"].as_object_mut() {
                            raw.remove("exit_code");
                        }
                    }
                    let Some((id, content)) = calls.merge(false, &update, None) else {
                        continue;
                    };
                    ((!live).then_some(update), tool_item(id, content))
                }
                None => {
                    let Some(item) = written(child, &update) else {
                        continue;
                    };
                    (None, item)
                }
            };
            item.at = ended.filter(|_| !live);
            shown.push(Shown {
                item,
                ended: ended_call,
            });
        }
        shown
    }
}

/// What the subagent wrote, shown as its parent's own words are.
fn written(child: &str, update: &Value) -> Option<Item> {
    let (voice, phase) = match update["sessionUpdate"].as_str()? {
        "agent_thought_chunk" => ("thought", Phase::Commentary),
        "agent_message_chunk" => ("message", Phase::Final),
        _ => return None,
    };
    let message = update["messageId"].as_str()?;
    Some(Item {
        id: format!("acp-{voice}:{child}:{message}"),
        role: Role::Assistant,
        content: ItemContent::Text {
            text: update["content"]["text"]
                .as_str()?
                .trim_matches('\n')
                .to_owned(),
            thinking: false,
            phase,
        },
        started_at: None,
        at: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(len: u64) -> Stamp {
        let mut stamp = Stamp::default();
        stamp.0[0] = Some((len, None));
        stamp
    }

    #[test]
    fn merge_keeps_progressed_reading_when_other_is_unread() {
        let mut merged = Reading {
            stamp: Some(stamp(42)),
            through: Some(3),
            open: vec![Open {
                step: 3,
                row: Some("tool:c:b".into()),
                settled: false,
            }],
            ended: VecDeque::from(["c:a".into()]),
        };
        merged.merge(Reading::default());
        assert_eq!(merged.stamp, Some(stamp(42)));
        assert_eq!(merged.through, Some(3));
        assert_eq!(merged.open.len(), 1);
        assert_eq!(merged.open[0].step, 3);
        assert!(merged.has_ended("c:a"));
    }

    #[test]
    fn merge_prefers_further_reading_and_unions_settled_open_and_ended() {
        let mut earlier = Reading {
            stamp: Some(stamp(10)),
            through: Some(2),
            open: vec![Open {
                step: 2,
                row: Some("tool:c:b".into()),
                settled: true,
            }],
            ended: VecDeque::from(["c:a".into()]),
        };
        let later = Reading {
            stamp: Some(stamp(20)),
            through: Some(5),
            open: vec![
                Open {
                    step: 2,
                    row: Some("tool:c:b".into()),
                    settled: false,
                },
                Open {
                    step: 5,
                    row: Some("tool:c:d".into()),
                    settled: false,
                },
            ],
            ended: VecDeque::from(["c:c".into()]),
        };
        earlier.merge(later);
        assert_eq!(earlier.stamp, Some(stamp(20)));
        assert_eq!(earlier.through, Some(5));
        assert!(earlier.open[0].settled);
        assert!(!earlier.open[1].settled);
        assert!(earlier.has_ended("c:a"));
        assert!(earlier.has_ended("c:c"));
        assert_eq!(
            earlier.ended,
            VecDeque::from(["c:a".to_owned(), "c:c".to_owned()])
        );
    }
}
