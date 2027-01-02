//! What a client still has of a conversation it attaches to again, so that it
//! is sent only the messages it lacks. A lost link or a replaced daemon ends
//! its connection and leaves it the messages, most of which are as they were.
//!
//! It names each message by a digest of all that the two say to each other of
//! it. A message that differs in anything has another digest and is sent, so
//! neither needs to know what became of the conversation meanwhile, or which
//! process holds it now.
use super::{Item, Snapshot};
use crate::digest::DigestWriter;
use crate::terminal_ipc::encoding_for;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

/// The messages a client has of a conversation, without what they say.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    /// The conversation's own.
    items: Named,
    /// Those of each subagent of which it has any, by the subagent's ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    subagents: BTreeMap<String, Named>,
}

/// A list of messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Named {
    /// All of them at once. What a subagent that is done said rarely changes,
    /// and a conversation can have thousands of such messages.
    Whole(#[serde(with = "encoded")] Vec<Digest>),
    /// One after another.
    Each(#[serde(with = "encoded")] Vec<Digest>),
}

/// Half a SHA-256: enough that no two messages ever share one.
type Digest = [u8; 16];

/// Where the messages belong that an attachment left out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Places {
    /// The conversation's own messages in their order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    items: Vec<Run>,
    /// Those of each subagent of which any were left out, by its ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    subagents: BTreeMap<String, Vec<Run>>,
}

/// Messages that follow one another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Run {
    /// The next this many of those sent.
    Sent(usize),
    /// Of those the client has, `count` from its `first` on.
    Held { first: usize, count: usize },
}

/// The places name messages the client doesn't have, or not all it was sent.
#[derive(Debug, PartialEq, Eq)]
pub struct Misplaced;

impl Held {
    /// Names the messages of `snapshot` for a daemon that speaks `protocol`.
    pub fn of(snapshot: &Snapshot, protocol: u16) -> Self {
        let subagents = snapshot
            .subagents
            .iter()
            .filter(|agent| !agent.items.is_empty())
            .map(|agent| {
                let each = digests(&agent.items, protocol);
                let named = if agent.is_live() {
                    Named::Each(each)
                } else {
                    Named::Whole(vec![together(&each)])
                };
                (agent.id.clone(), named)
            })
            .collect();
        Self {
            items: Named::Each(digests(&snapshot.items, protocol)),
            subagents,
        }
    }

    /// Takes the messages the client has out of `snapshot`, and says where
    /// they belong. The client named them in `protocol`.
    pub fn leave_out(&self, snapshot: &mut Snapshot, protocol: u16) -> Places {
        let items = self.items.leave_out(&mut snapshot.items, protocol);
        let mut subagents = BTreeMap::new();
        for agent in &mut snapshot.subagents {
            if let Some(named) = self.subagents.get(&agent.id) {
                let runs = named.leave_out(&mut agent.items, protocol);
                if !runs.is_empty() {
                    subagents.insert(agent.id.clone(), runs);
                }
            }
        }
        Places { items, subagents }
    }
}

impl Named {
    /// Takes the messages named here out of `items`. Returns no runs where
    /// none of them was.
    fn leave_out(&self, items: &mut Vec<Arc<Item>>, protocol: u16) -> Vec<Run> {
        let present = digests(items, protocol);
        let mut held: HashMap<Digest, usize> = match self {
            Self::Each(each) => each.iter().copied().zip(0..).collect(),
            Self::Whole(whole) if *whole == [together(&present)] => {
                present.iter().copied().zip(0..).collect()
            }
            Self::Whole(_) => return Vec::new(),
        };
        let mut runs = Vec::new();
        let mut present = present.iter();
        let before = items.len();
        items.retain(|_| {
            // Each stands for one message, so that no more are put back than
            // the client has.
            let place = present.next().and_then(|digest| held.remove(digest));
            note(&mut runs, place);
            place.is_none()
        });
        if items.len() == before {
            runs.clear();
        }
        runs
    }
}

/// Adds the next message to `runs`: the client's own at `place`, or one sent.
fn note(runs: &mut Vec<Run>, place: Option<usize>) {
    match (runs.last_mut(), place) {
        (Some(Run::Sent(count)), None) => *count += 1,
        (Some(Run::Held { first, count }), Some(place)) if *first + *count == place => *count += 1,
        (_, None) => runs.push(Run::Sent(1)),
        (_, Some(first)) => runs.push(Run::Held { first, count: 1 }),
    }
}

impl Places {
    /// Puts back into `snapshot` what was left out of it, from `held`, which
    /// the client named.
    pub fn put_back(&self, snapshot: &mut Snapshot, held: &Snapshot) -> Result<(), Misplaced> {
        put_back(&self.items, &mut snapshot.items, &held.items)?;
        for (id, runs) in &self.subagents {
            let agent = snapshot.subagents.iter_mut().find(|agent| agent.id == *id);
            let held = held.subagents.iter().find(|agent| agent.id == *id);
            let (Some(agent), Some(held)) = (agent, held) else {
                return Err(Misplaced);
            };
            put_back(runs, &mut agent.items, &held.items)?;
        }
        Ok(())
    }
}

fn put_back(runs: &[Run], items: &mut Vec<Arc<Item>>, held: &[Arc<Item>]) -> Result<(), Misplaced> {
    if runs.is_empty() {
        return Ok(());
    }
    let most = items.len() + held.len();
    let mut placed = vec![false; held.len()];
    let mut sent = std::mem::take(items).into_iter();
    for run in runs {
        match *run {
            Run::Sent(count) => {
                let before = items.len();
                items.extend(sent.by_ref().take(count));
                if items.len() - before != count {
                    return Err(Misplaced);
                }
            }
            Run::Held { first, count } => {
                let end = first.checked_add(count).ok_or(Misplaced)?;
                for seen in placed.get_mut(first..end).ok_or(Misplaced)? {
                    if std::mem::replace(seen, true) {
                        return Err(Misplaced);
                    }
                }
                items.extend_from_slice(held.get(first..end).ok_or(Misplaced)?);
            }
        }
        if items.len() > most {
            return Err(Misplaced);
        }
    }
    if sent.next().is_some() {
        return Err(Misplaced);
    }
    Ok(())
}

/// Of messages as `protocol` writes them, so that two versions name alike what
/// they say alike.
fn digests(items: &[Arc<Item>], protocol: u16) -> Vec<Digest> {
    encoding_for(protocol, || items.iter().map(|item| digest(item)).collect())
}

fn digest(item: &Item) -> Digest {
    let mut hash = DigestWriter(Sha256::new());
    postcard::to_io(item, &mut hash).expect("a message can be written");
    half(hash.0)
}

/// Stands for messages with these digests in this order.
fn together(each: &[Digest]) -> Digest {
    half(Sha256::new().chain_update(each.as_flattened()))
}

fn half(hash: Sha256) -> Digest {
    hash.finalize()[..size_of::<Digest>()]
        .try_into()
        .expect("a SHA-256 has 32 bytes")
}

/// Digests one after another as one text.
mod encoded {
    use super::Digest;
    use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};

    pub(super) fn serialize<S: Serializer>(
        digests: &[Digest],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        STANDARD_NO_PAD
            .encode(digests.as_flattened())
            .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<Digest>, D::Error> {
        let bytes = STANDARD_NO_PAD
            .decode(String::deserialize(deserializer)?)
            .map_err(D::Error::custom)?;
        match bytes.as_chunks() {
            (digests, []) => Ok(digests.to_vec()),
            _ => Err(D::Error::custom("a digest is cut short")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ItemContent, Phase, Role, Subagent, ToolStatus};
    use crate::terminal_ipc::PROTOCOL_VERSION;

    fn said(id: &str, text: &str) -> Arc<Item> {
        Arc::new(Item {
            started_at: Some(1),
            id: id.into(),
            role: Role::Assistant,
            content: ItemContent::Text {
                text: text.into(),
                thinking: false,
                phase: Phase::Final,
            },
            at: Some(2),
        })
    }

    fn agent(id: &str, status: ToolStatus, items: Vec<Arc<Item>>) -> Subagent {
        Subagent {
            id: id.into(),
            kind: "general-purpose".into(),
            description: "Look around".into(),
            status,
            model: None,
            waiting: false,
            detail: String::new(),
            background: false,
            items,
        }
    }

    fn conversation(items: Vec<Arc<Item>>, subagents: Vec<Subagent>) -> Snapshot {
        Snapshot {
            generation: 7,
            items,
            subagents,
            ..Snapshot::default()
        }
    }

    /// Sends `now` to a client that has `held`, over the encodings both ends
    /// use, and returns the messages that went with it. What the client ends
    /// up with is `now`.
    fn sent(now: &Snapshot, held: &Snapshot) -> Vec<String> {
        let named = serde_json::to_string(&Held::of(held, PROTOCOL_VERSION)).unwrap();
        let named: Held = serde_json::from_str(&named).unwrap();
        let mut snapshot = now.clone();
        let places = named.leave_out(&mut snapshot, PROTOCOL_VERSION);
        let places = serde_json::to_string(&places).unwrap();
        let sent = snapshot
            .items
            .iter()
            .chain(snapshot.subagents.iter().flat_map(|agent| &agent.items))
            .map(|item| item.id.clone())
            .collect();
        let places: Places = serde_json::from_str(&places).unwrap();
        places.put_back(&mut snapshot, held).unwrap();
        assert_eq!(snapshot, *now);
        sent
    }

    /// Two versions leave out what they name alike, so what a protocol names a
    /// message by never changes.
    #[test]
    fn messages_are_named_as_in_every_version() {
        let items = vec![said("a", "one"), said("b", "two")];
        let done = agent("done", ToolStatus::Succeeded, items.clone());
        let named = Held::of(&conversation(items, vec![done]), 332);
        assert_eq!(
            serde_json::to_value(named).unwrap(),
            serde_json::json!({
                "items": {"each": "L0o+ffGFZ3Pu1v3wsZkSrtJNCapVnJaWXncw3tcPv6U"},
                "subagents": {"done": {"whole": "th1DE8ljv263IE7mehZwtQ"}},
            })
        );
    }

    #[test]
    fn a_conversation_that_stood_still_is_sent_without_its_messages() {
        let now = conversation(
            vec![said("a", "one"), said("b", "two")],
            vec![
                agent("done", ToolStatus::Succeeded, vec![said("c", "three")]),
                agent("busy", ToolStatus::Running, vec![said("d", "four")]),
            ],
        );
        assert!(sent(&now, &now).is_empty());
    }

    #[test]
    fn a_client_with_nothing_is_sent_everything() {
        let now = conversation(
            vec![said("a", "one"), said("b", "two")],
            vec![agent(
                "done",
                ToolStatus::Succeeded,
                vec![said("c", "three")],
            )],
        );
        assert_eq!(sent(&now, &Snapshot::default()), ["a", "b", "c"]);
        assert!(sent(&Snapshot::default(), &now).is_empty());
    }

    #[test]
    fn only_messages_that_are_new_or_changed_are_sent() {
        let held = conversation(
            vec![
                said("a", "one"),
                said("b", "two"),
                said("c", "thr"),
                said("d", "four"),
            ],
            Vec::new(),
        );
        // The oldest left the window, one was written on, one came in between
        // and two at the end.
        let now = conversation(
            vec![
                said("b", "two"),
                said("c", "three"),
                said("between", "3½"),
                said("d", "four"),
                said("e", "five"),
                said("f", "six"),
            ],
            Vec::new(),
        );
        assert_eq!(sent(&now, &held), ["c", "between", "e", "f"]);
    }

    /// What a reader sees of a message isn't all there is to it.
    #[test]
    fn a_message_that_differs_in_its_times_alone_is_sent() {
        let held = conversation(vec![said("a", "one"), said("b", "two")], Vec::new());
        let mut later = said("b", "two");
        Arc::make_mut(&mut later).at = Some(3);
        let now = conversation(vec![said("a", "one"), later], Vec::new());
        assert_eq!(sent(&now, &held), ["b"]);
    }

    #[test]
    fn messages_keep_their_order_where_the_client_had_another() {
        let held = conversation(
            vec![said("a", "one"), said("b", "two"), said("c", "three")],
            Vec::new(),
        );
        let now = conversation(
            vec![said("c", "three"), said("a", "one"), said("b", "two")],
            Vec::new(),
        );
        assert!(sent(&now, &held).is_empty());
    }

    /// A message can stand twice in what a provider reports. The client has
    /// it once, so the other is sent.
    #[test]
    fn a_message_that_stands_twice_is_left_out_once() {
        let held = conversation(vec![said("a", "one")], Vec::new());
        let now = conversation(vec![said("a", "one"), said("a", "one")], Vec::new());
        assert_eq!(sent(&now, &held), ["a"]);
        assert!(sent(&held, &now).is_empty());
    }

    #[test]
    fn a_subagent_at_work_is_sent_what_it_added_and_a_finished_one_as_a_whole() {
        let has = |status| {
            conversation(
                Vec::new(),
                vec![agent(
                    "it",
                    status,
                    vec![said("a", "one"), said("b", "two")],
                )],
            )
        };
        let now = conversation(
            Vec::new(),
            vec![agent(
                "it",
                ToolStatus::Succeeded,
                vec![said("a", "one"), said("b", "two"), said("c", "three")],
            )],
        );
        assert_eq!(sent(&now, &has(ToolStatus::Running)), ["c"]);
        assert_eq!(sent(&now, &has(ToolStatus::Succeeded)), ["a", "b", "c"]);
    }

    #[test]
    fn subagents_that_came_or_went_leave_the_others_theirs() {
        let held = conversation(
            Vec::new(),
            vec![
                agent("gone", ToolStatus::Succeeded, vec![said("a", "one")]),
                agent("stays", ToolStatus::Succeeded, vec![said("b", "two")]),
            ],
        );
        let now = conversation(
            Vec::new(),
            vec![
                agent("new", ToolStatus::Running, vec![said("c", "three")]),
                agent("stays", ToolStatus::Succeeded, vec![said("b", "two")]),
            ],
        );
        assert_eq!(sent(&now, &held), ["c"]);
    }

    /// The rows a client keeps are its own, so what it prepared for them
    /// needn't be prepared again.
    #[test]
    fn what_is_put_back_is_what_the_client_has() {
        let held = conversation(vec![said("a", "one")], Vec::new());
        let mut now = conversation(vec![said("a", "one"), said("b", "two")], Vec::new());
        let held_by_client = Held::of(&held, PROTOCOL_VERSION);
        let places = held_by_client.leave_out(&mut now, PROTOCOL_VERSION);
        places.put_back(&mut now, &held).unwrap();
        assert!(Arc::ptr_eq(&now.items[0], &held.items[0]));
    }

    #[test]
    fn places_that_do_not_fit_are_refused() {
        let held = conversation(vec![said("a", "one"), said("b", "two")], Vec::new());
        let refused = |runs: Vec<Run>, count: usize| {
            let mut snapshot = conversation(vec![said("c", "three"); count], Vec::new());
            let places = Places {
                items: runs,
                subagents: BTreeMap::new(),
            };
            places.put_back(&mut snapshot, &held) == Err(Misplaced)
        };
        // More than it has, more than was sent, and less than was sent.
        assert!(refused(vec![Run::Held { first: 1, count: 2 }], 0));
        assert!(refused(
            vec![Run::Held {
                first: usize::MAX,
                count: 1
            }],
            0
        ));
        assert!(refused(vec![Run::Sent(2)], 1));
        assert!(refused(vec![Run::Held { first: 0, count: 1 }], 1));
        // The same again and again, including duplicates within `most`.
        assert!(refused(vec![Run::Held { first: 0, count: 2 }; 2], 0));
        assert!(refused(vec![Run::Held { first: 0, count: 1 }; 2], 0));
        assert!(!refused(
            vec![Run::Held { first: 0, count: 2 }, Run::Sent(1)],
            1
        ));

        let three = conversation(
            vec![said("a", "one"), said("b", "two"), said("c", "three")],
            Vec::new(),
        );
        let mut snapshot = conversation(Vec::new(), Vec::new());
        let overlapping = Places {
            items: vec![
                Run::Held { first: 0, count: 2 },
                Run::Held { first: 1, count: 1 },
            ],
            subagents: BTreeMap::new(),
        };
        assert_eq!(overlapping.put_back(&mut snapshot, &three), Err(Misplaced));

        let mut snapshot = conversation(Vec::new(), Vec::new());
        let places = Places {
            items: Vec::new(),
            subagents: [("unknown".to_owned(), vec![Run::Sent(1)])].into(),
        };
        assert_eq!(places.put_back(&mut snapshot, &held), Err(Misplaced));
    }

    /// What a version adds can only be ignored by an older one that is sent
    /// it, so a field it doesn't know doesn't cost it the messages.
    #[test]
    fn what_a_later_version_adds_is_passed_over() {
        let held = conversation(
            vec![said("a", "one")],
            vec![agent("done", ToolStatus::Succeeded, vec![said("b", "two")])],
        );
        let named = Held::of(&held, PROTOCOL_VERSION);
        let mut asked = serde_json::to_value(&named).unwrap();
        asked["added_later"] = true.into();
        assert_eq!(serde_json::from_value::<Held>(asked).unwrap(), named);
    }
}
