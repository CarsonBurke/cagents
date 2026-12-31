//! What a client still has of a conversation it attaches to again, so that it
//! is sent only the messages it lacks. A lost link or a replaced daemon ends
//! its connection and leaves it the messages, most of which are as they were.
//!
//! It names each message by a digest of all that the two say to each other of
//! it. A message that differs in anything has another digest and is sent, so
//! neither needs to know what became of the conversation meanwhile, or which
//! process holds it now.
//!
//! Of those it lacks it can want the newest first. A conversation opens at its
//! end, and over a slow link the rest of its messages and what its subagents
//! said take far longer than what is seen of it.
use super::{Item, Snapshot, Subagent, SubagentPhase, TranscriptPart};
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
    /// How many bytes it wants now of what it lacks, the newest first. It
    /// reads the rest later. Without, it wants everything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    newest: Option<usize>,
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
    /// Whether messages were left out that the client doesn't have either, as
    /// it wanted only the newest.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub incomplete: bool,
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
    /// Names the messages of `snapshot` for a daemon that speaks `protocol`,
    /// which is to send only the `newest` this many bytes of the others.
    pub fn of(snapshot: &Snapshot, newest: Option<usize>, protocol: u16) -> Self {
        encoding_for(protocol, || Self {
            items: Named::Each(digests(&snapshot.items)),
            subagents: snapshot
                .subagents
                .iter()
                .filter(|agent| !agent.items.is_empty())
                .map(|agent| {
                    let each = digests(&agent.items);
                    let named = if agent.is_live() {
                        Named::Each(each)
                    } else {
                        Named::Whole(vec![together(&each)])
                    };
                    (agent.id.clone(), named)
                })
                .collect(),
            newest,
        })
    }

    /// Takes the messages the client has out of `snapshot`, and says where
    /// they belong. The client named them in `protocol`. What it doesn't want
    /// yet is taken out as well.
    pub fn leave_out(&self, snapshot: &mut Snapshot, protocol: u16) -> Places {
        encoding_for(protocol, || {
            let mut wanted = Wanted(self.newest);
            let held = self.items.places(&snapshot.items);
            let first = wanted.newest(&snapshot.items, &held);
            begin_at(snapshot, first);
            let mut places = Places {
                items: take_out(&mut snapshot.items, &held[first..]),
                subagents: BTreeMap::new(),
                incomplete: first > 0,
            };
            let mut agents: Vec<_> = (snapshot.subagents.iter_mut().rev())
                .filter(|agent| !agent.items.is_empty())
                .collect();
            agents.sort_by_key(|agent| tells_most(agent));
            for agent in agents {
                let held = match self.subagents.get(&agent.id) {
                    Some(named) => named.places(&agent.items),
                    None => vec![None; agent.items.len()],
                };
                // Its first message says since when it has been at work and its
                // last what became of it, so a part of them would tell
                // something else.
                if wanted.takes(lacking(&agent.items, &held)) {
                    let runs = take_out(&mut agent.items, &held);
                    if !runs.is_empty() {
                        places.subagents.insert(agent.id.clone(), runs);
                    }
                } else {
                    agent.items.clear();
                    snapshot.text_copy_sources.children.remove(&agent.id);
                    places.incomplete = true;
                }
            }
            places
        })
    }
}

/// How much the client still wants of what it lacks, in bytes. Everything
/// without a number.
struct Wanted(Option<usize>);

impl Wanted {
    /// Whether it wants all of `items`, which are then part of it.
    fn takes<'a>(&mut self, items: impl Iterator<Item = &'a Arc<Item>>) -> bool {
        let Some(left) = self.0 else {
            return true;
        };
        let rest = left.checked_sub(items.map(|item| size(item)).sum());
        self.0 = Some(rest.unwrap_or(left));
        rest.is_some()
    }

    /// From which of `items` on it wants them, up to the end. The last is
    /// always one of them. Those it has at the places in `held` cost nothing.
    fn newest(&mut self, items: &[Arc<Item>], held: &[Option<usize>]) -> usize {
        (0..items.len())
            .rev()
            .find(|&at| held[at].is_none() && !self.takes(items[at..=at].iter()))
            .map_or(0, |unwanted| (unwanted + 1).min(items.len() - 1))
    }
}

/// Which subagents' messages say most of how things stand, lowest first: those
/// of one at work, then what went wrong.
fn tells_most(agent: &Subagent) -> u8 {
    match agent.phase() {
        phase if phase.is_live() => 0,
        SubagentPhase::Failed => 1,
        _ => 2,
    }
}

/// Has the window of `snapshot` begin at its message `first`, as if the
/// reader had yet to go further up.
fn begin_at(snapshot: &mut Snapshot, first: usize) {
    if first == 0 {
        return;
    }
    let gone = snapshot.items[..=first]
        .windows(2)
        .filter(|rows| message_of(&rows[0]) != message_of(&rows[1]))
        .count();
    snapshot.items.drain(..first);
    let sources = &mut snapshot.text_copy_sources.conversation;
    sources.drain(..first.min(sources.len()));
    snapshot.history.before += gone as u64;
    snapshot.has_earlier = true;
}

/// The message that `row` is of. A long one has several, and is inside the
/// window while any of them is.
fn message_of(row: &Item) -> &str {
    TranscriptPart::parse(&row.id).map_or(row.id.as_str(), |part| part.item)
}

impl Named {
    /// Where the client has each of `items`, for those it has. Each of its
    /// own stands for one message, so that no more are put back than it has.
    fn places(&self, items: &[Arc<Item>]) -> Vec<Option<usize>> {
        match self {
            Self::Each(each) if !each.is_empty() => {
                let mut held: HashMap<Digest, usize> = each.iter().copied().zip(0..).collect();
                items.iter().map(|item| held.remove(&digest(item))).collect()
            }
            Self::Whole(whole) if *whole == [together(&digests(items))] => {
                (0..items.len()).map(Some).collect()
            }
            _ => vec![None; items.len()],
        }
    }
}

fn lacking<'a>(
    items: &'a [Arc<Item>],
    held: &'a [Option<usize>],
) -> impl Iterator<Item = &'a Arc<Item>> {
    (items.iter().zip(held)).filter_map(|(item, held)| held.is_none().then_some(item))
}

/// Takes those of `items` out that the client has, at its places in `held`.
/// Returns no runs where it has none of them.
fn take_out(items: &mut Vec<Arc<Item>>, held: &[Option<usize>]) -> Vec<Run> {
    let mut runs = Vec::new();
    let mut places = held.iter().copied();
    let before = items.len();
    items.retain(|_| {
        let place = places.next().flatten();
        note(&mut runs, place);
        place.is_none()
    });
    if items.len() == before {
        runs.clear();
    }
    runs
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

fn digests(items: &[Arc<Item>]) -> Vec<Digest> {
    items.iter().map(|item| digest(item)).collect()
}

/// Of a message as the connection's protocol writes it, so that two versions
/// name alike what they say alike.
fn digest(item: &Item) -> Digest {
    let mut hash = DigestWriter(Sha256::new());
    postcard::to_io(item, &mut hash).expect("a message can be written");
    half(hash.0)
}

fn size(item: &Item) -> usize {
    postcard::experimental::serialized_size(item).expect("a message can be written")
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
    use crate::chat::{ItemContent, Phase, Role, TextCopyScope, TextCopySource, ToolStatus};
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

    /// What a client that has `held` is sent of `now`, and what it ends up
    /// with.
    struct Answer {
        sent: Vec<String>,
        shown: Snapshot,
        incomplete: bool,
    }

    /// Sends `now` to a client that has `held` and wants the `newest` of the
    /// rest, over the encodings both ends use.
    fn answer(now: &Snapshot, held: &Snapshot, newest: Option<usize>) -> Answer {
        let named = serde_json::to_string(&Held::of(held, newest, PROTOCOL_VERSION)).unwrap();
        let named: Held = serde_json::from_str(&named).unwrap();
        let mut snapshot = now.clone();
        let places = named.leave_out(&mut snapshot, PROTOCOL_VERSION);
        let places = serde_json::to_string(&places).unwrap();
        let sent = every_message(&snapshot);
        let places: Places = serde_json::from_str(&places).unwrap();
        places.put_back(&mut snapshot, held).unwrap();
        Answer {
            sent,
            shown: snapshot,
            incomplete: places.incomplete,
        }
    }

    fn every_message(snapshot: &Snapshot) -> Vec<String> {
        (snapshot.items.iter())
            .chain(snapshot.subagents.iter().flat_map(|agent| &agent.items))
            .map(|item| item.id.clone())
            .collect()
    }

    /// The messages that go to a client that has `held` and wants everything.
    /// What it ends up with is `now`.
    fn sent(now: &Snapshot, held: &Snapshot) -> Vec<String> {
        let answer = answer(now, held, None);
        assert_eq!(answer.shown, *now);
        assert!(!answer.incomplete);
        answer.sent
    }

    /// The bytes of `count` messages as [`said`] makes them of one letter
    /// each.
    fn bytes_of(count: usize) -> usize {
        count * size(&said("a", "1"))
    }

    fn source(token: u64) -> Option<TextCopySource> {
        Some(TextCopySource {
            cache: uuid::Uuid::nil(),
            scope: TextCopyScope::Conversation,
            token,
            revision: 1,
            bytes: 1,
        })
    }

    /// Two versions leave out what they name alike, so what a protocol names a
    /// message by never changes.
    #[test]
    fn messages_are_named_as_in_every_version() {
        let items = vec![said("a", "one"), said("b", "two")];
        let done = agent("done", ToolStatus::Succeeded, items.clone());
        let named = Held::of(&conversation(items, vec![done]), None, 332);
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
        let held_by_client = Held::of(&held, None, PROTOCOL_VERSION);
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
                ..Places::default()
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
        // The same again and again.
        assert!(refused(vec![Run::Held { first: 0, count: 2 }; 2], 0));
        assert!(!refused(
            vec![Run::Held { first: 0, count: 2 }, Run::Sent(1)],
            1
        ));

        let mut snapshot = conversation(Vec::new(), Vec::new());
        let places = Places {
            subagents: [("unknown".to_owned(), vec![Run::Sent(1)])].into(),
            ..Places::default()
        };
        assert_eq!(places.put_back(&mut snapshot, &held), Err(Misplaced));
    }

    #[test]
    fn a_client_that_wants_only_the_newest_is_sent_what_it_wants() {
        let ids = ["a", "b", "c", "d", "e"];
        let mut now = conversation(ids.map(|id| said(id, "1")).to_vec(), Vec::new());
        now.text_copy_sources.conversation = (1..=5).map(source).collect();
        now.history.before = 10;
        let newest = |bytes| {
            let answer = answer(&now, &Snapshot::default(), Some(bytes));
            assert_eq!(answer.sent, every_message(&answer.shown));
            answer
        };

        let two = newest(bytes_of(2));
        assert_eq!(two.sent, ["d", "e"]);
        assert!(two.incomplete && two.shown.has_earlier);
        // It stands in the conversation as a window further down does.
        assert_eq!(two.shown.history.before, 13);
        assert_eq!(
            two.shown.text_copy_sources.conversation,
            [source(4), source(5)]
        );

        assert_eq!(newest(bytes_of(3) - 1).sent, ["d", "e"]);
        // The very newest whatever its size, as a conversation shown without
        // any would seem to have none.
        assert_eq!(newest(0).sent, ["e"]);

        let all = newest(bytes_of(5));
        assert_eq!(all.shown, now);
        assert!(!all.incomplete);
    }

    #[test]
    fn what_the_client_has_counts_for_nothing_of_what_it_wants() {
        let ids = ["a", "b", "c", "d", "e", "f"];
        let now = conversation(ids.map(|id| said(id, "1")).to_vec(), Vec::new());
        let held = conversation(vec![said("c", "1"), said("d", "1")], Vec::new());
        let two = answer(&now, &held, Some(bytes_of(2)));
        assert_eq!(two.sent, ["e", "f"]);
        assert_eq!(every_message(&two.shown), ["c", "d", "e", "f"]);
        assert!(two.incomplete);

        // One it has beyond those it lacks doesn't join on to the others.
        let one = answer(&now, &held, Some(bytes_of(1)));
        assert_eq!(every_message(&one.shown), ["f"]);
        assert_eq!(one.shown.history.before, 5);

        // Nor is anything to come once it has them all.
        let caught_up = answer(&now, &now, Some(0));
        assert!(caught_up.sent.is_empty() && !caught_up.incomplete);
        assert_eq!(caught_up.shown, now);
    }

    #[test]
    fn a_message_cut_in_two_stays_inside_the_window() {
        let part = |index| {
            TranscriptPart {
                item: "long",
                index,
                layout: "1",
                fields: [(0, 1), (0, 0)],
            }
            .id()
        };
        let rows = [
            said("a", "1"),
            said("long", "1"),
            said(&part(1), "1"),
            said(&part(2), "1"),
            said("z", "1"),
        ];
        let from = |first: usize| {
            let bytes = rows[first..].iter().map(|row| size(row)).sum();
            let now = conversation(rows.to_vec(), Vec::new());
            let shown = answer(&now, &Snapshot::default(), Some(bytes)).shown;
            assert_eq!(shown.items, rows[first..]);
            shown.history.before
        };
        assert_eq!([from(1), from(2), from(3), from(4)], [1, 1, 1, 2]);
    }

    #[test]
    fn subagents_are_sent_whole_or_later_and_those_at_work_first() {
        let two = |id: &str| vec![said(&format!("{id}1"), "1"), said(&format!("{id}2"), "1")];
        let mut now = conversation(
            vec![said("a", "1")],
            vec![
                agent("old", ToolStatus::Succeeded, two("o")),
                agent("busy", ToolStatus::Running, two("b")),
                agent("failed", ToolStatus::Failed, two("f")),
                agent("new", ToolStatus::Succeeded, two("n")),
            ],
        );
        for agent in &now.subagents {
            let sources = vec![source(1), source(2)];
            (now.text_copy_sources.children).insert(agent.id.clone(), sources);
        }
        let row = size(&said("b1", "1"));
        let sent = |held: &Snapshot, rows: usize| {
            let mut answer = answer(&now, held, Some(bytes_of(1) + rows * row));
            for agent in &answer.shown.subagents {
                let sources = answer.shown.text_copy_sources.children.get(&agent.id);
                assert_eq!(agent.items.len(), sources.map_or(0, Vec::len));
            }
            // Each is listed, with what it said or without.
            assert_eq!(answer.shown.subagents.len(), 4);
            assert_eq!(answer.incomplete, answer.shown != now);
            answer.sent.retain(|id| id != "a");
            answer.sent
        };
        let nothing = Snapshot::default();
        assert!(sent(&nothing, 1).is_empty());
        assert_eq!(sent(&nothing, 3), ["b1", "b2"]);
        assert_eq!(sent(&nothing, 4), ["b1", "b2", "f1", "f2"]);
        assert_eq!(sent(&nothing, 6), ["b1", "b2", "f1", "f2", "n1", "n2"]);
        assert_eq!(sent(&nothing, 8).len(), 8);

        // Those the client has stay, and what one added since is all it takes.
        let held = conversation(
            Vec::new(),
            vec![
                agent("old", ToolStatus::Succeeded, two("o")),
                agent("busy", ToolStatus::Running, vec![said("b1", "1")]),
            ],
        );
        assert_eq!(sent(&held, 1), ["b2"]);
        assert_eq!(sent(&held, 3), ["b2", "f1", "f2"]);
    }

    /// What a version adds can only be ignored by an older one that is sent
    /// it, so a field it doesn't know doesn't cost it the messages.
    #[test]
    fn what_a_later_version_adds_is_passed_over() {
        let held = conversation(
            vec![said("a", "one")],
            vec![agent("done", ToolStatus::Succeeded, vec![said("b", "two")])],
        );
        let named = Held::of(&held, None, PROTOCOL_VERSION);
        let mut asked = serde_json::to_value(&named).unwrap();
        asked["added_later"] = true.into();
        assert_eq!(serde_json::from_value::<Held>(asked).unwrap(), named);
    }
}
