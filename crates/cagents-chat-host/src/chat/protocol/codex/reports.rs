//! What a Codex subagent reports back to the conversation that started it.
//!
//! Codex's second multi-agent version hands a subagent's final answer to its
//! parent as a message the app-server never shows: the parent's turn records
//! only a `subAgentActivity` item of kind `completed`, whose ID names the
//! child's turn that finished. That turn's final answer is what the parent
//! read, and the child's own thread holds it in plain text. The report row is
//! drawn where the activity is, and gets its text from the child: from its
//! live stream when this conversation is watching it, and otherwise from one
//! read of the child's turn summaries, which give every turn's final answer.

use crate::chat::{DeliveryKind, Event, Item, ItemContent, Phase, Role};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet, VecDeque};

/// The prefix of a completion activity's ID; the rest is the child's turn.
const COMPLETED: &str = "subagent-completed-";
/// The answers kept for rows that ask for them later, as a history page or a
/// reread does, bounded by their total size.
const MAX_ANSWER_BYTES: usize = 4 * 1024 * 1024;
/// One answer, clipped beyond this. Final answers are summaries; one this
/// long is still read in the child's own transcript.
const MAX_ANSWER: usize = 64 * 1024;
/// Rows waiting on an answer. A conversation that orchestrates agents for a
/// day reports a few hundred times.
const MAX_WAITING: usize = 4096;
/// Turns per summary page, and the pages one read may follow back.
const PAGE_TURNS: u64 = 50;
const MAX_PAGES: usize = 20;
/// Summary reads out at once. The rest queue, so that a history page naming
/// thirty agents never crowds out the conversation's own requests.
pub(super) const MAX_READS: usize = 4;

/// The report row for a `subAgentActivity` item of kind `completed`, under
/// the scoped `id`: from the child, by its thread ID, which names it as this
/// conversation lists it. The text arrives with [`Reports::observe`].
pub(super) fn row(id: &str, value: &Value) -> Option<Item> {
    let child = value["agentThreadId"]
        .as_str()
        .filter(|id| !id.is_empty())?;
    child_turn(id)?;
    Some(Item {
        id: id.into(),
        role: Role::User,
        content: ItemContent::Delivery {
            kind: DeliveryKind::Report,
            from: String::new(),
            sender: child.into(),
            summary: String::new(),
            body: String::new(),
        },
        started_at: None,
        // When it reached the parent, which a replayed row keeps.
        at: value["completedAtMs"].as_u64(),
    })
}

/// The child turn a report row stands for, by the row's scoped ID.
fn child_turn(id: &str) -> Option<&str> {
    let (_, activity) = id.rsplit_once('/')?;
    activity
        .strip_prefix(COMPLETED)
        .filter(|turn| !turn.is_empty())
}

/// A report row still without its text: the child's thread and turn.
fn unanswered(item: &Item) -> Option<(&str, &str)> {
    match &item.content {
        ItemContent::Delivery {
            kind: DeliveryKind::Report,
            from,
            sender,
            body,
            ..
        } if from.is_empty() && !sender.is_empty() && body.is_empty() => {
            Some((sender, child_turn(&item.id)?))
        }
        _ => None,
    }
}

fn answer(item: &mut Item, text: &str) {
    if let ItemContent::Delivery { body, .. } = &mut item.content {
        *body = text.to_owned();
    }
}

/// A report row drawn without its text, until its child's answer is known.
struct Waiting {
    /// The subagent whose timeline holds the row, as a nested agent's does,
    /// or `None` for this conversation's own.
    owner: Option<String>,
    /// Whether it reached this conversation live. A live report is for the
    /// child's newest turn, so no older page of its turns can answer it.
    live: bool,
    item: Item,
}

impl Waiting {
    fn event(self) -> Event {
        match self.owner {
            None => Event::Item(self.item),
            // Its text may be long after the row, which came when it says.
            Some(id) => Event::SubagentHistory {
                id,
                items: vec![self.item],
            },
        }
    }
}

/// Report rows and the answers that fill them. Only the conversation's root
/// adapter keeps them: its subagents' events, nested ones' included, all pass
/// through it, and its reads count against its own request budget.
#[derive(Default)]
pub(super) struct Reports {
    /// Each child turn's final answer, by the turn's ID, oldest first for
    /// eviction.
    answers: BTreeMap<String, String>,
    order: VecDeque<String>,
    bytes: usize,
    /// Rows drawn without their text, by the child that will supply it.
    waiting: BTreeMap<String, Vec<Waiting>>,
    waiting_rows: usize,
    /// Children with a summary read queued or out.
    reading: HashSet<String>,
    /// Children a row asked for while their read was out, which that read,
    /// begun before the row's turn ended, may not answer: read again.
    again: HashSet<String>,
    /// Reads not yet sent: the child, the cursor to read from, and how many
    /// pages the read has taken before it.
    queued: VecDeque<(String, Option<String>, usize)>,
}

/// A summary read to send.
pub(super) struct Read {
    pub child: String,
    pub pages: usize,
    pub params: Value,
}

impl Reports {
    fn remember(&mut self, turn: &str, text: &str) {
        let mut end = text.len().min(MAX_ANSWER);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let text = text[..end].trim();
        if text.is_empty() {
            return;
        }
        if let Some(old) = self.answers.insert(turn.into(), text.into()) {
            self.bytes -= old.len();
        } else {
            self.order.push_back(turn.into());
        }
        self.bytes += text.len();
        while self.bytes > MAX_ANSWER_BYTES
            && let Some(oldest) = self.order.pop_front()
        {
            if let Some(old) = self.answers.remove(&oldest) {
                self.bytes -= old.len();
            }
        }
    }

    fn wait(&mut self, child: &str, waiting: Waiting) {
        let rows = self.waiting.entry(child.into()).or_default();
        if let Some(row) = rows
            .iter_mut()
            .find(|row| row.item.id == waiting.item.id && row.owner == waiting.owner)
        {
            // A history page that rereads a live row may look further back.
            row.live &= waiting.live;
            return;
        }
        if self.waiting_rows >= MAX_WAITING {
            return;
        }
        rows.push(waiting);
        self.waiting_rows += 1;
    }

    /// The rows of `child` whose answers are now known, filled in.
    fn settle(&mut self, child: &str) -> Vec<Event> {
        let Some(rows) = self.waiting.remove(child) else {
            return Vec::new();
        };
        let (mut known, rest): (Vec<Waiting>, Vec<Waiting>) = rows.into_iter().partition(|row| {
            unanswered(&row.item).is_some_and(|(_, turn)| self.answers.contains_key(turn))
        });
        self.waiting_rows -= known.len();
        for row in &mut known {
            if let Some((_, turn)) = unanswered(&row.item)
                && let Some(text) = self.answers.get(turn).cloned()
            {
                answer(&mut row.item, &text);
            }
        }
        if !rest.is_empty() {
            self.waiting.insert(child.into(), rest);
        }
        known.into_iter().map(Waiting::event).collect()
    }

    /// Forgets rows a rollback or fork removed, so no late answer draws
    /// them again.
    fn forget(&mut self, owner: Option<&str>, ids: &[String]) {
        let mut forgotten = 0;
        self.waiting.retain(|_, rows| {
            let before = rows.len();
            rows.retain(|row| !(row.owner.as_deref() == owner && ids.contains(&row.item.id)));
            forgotten += before - rows.len();
            !rows.is_empty()
        });
        self.waiting_rows -= forgotten;
    }

    /// Reads the step's events before they leave: fills in each report row
    /// whose answer is known, keeps the others waiting and queues a read of
    /// their children, and notes what the children it watches answered.
    pub(super) fn observe(&mut self, events: &mut Vec<Event>) {
        let mut answered = Vec::new();
        for event in events.iter() {
            let (child, items) = event.subagent_items().unwrap_or_default();
            for item in items {
                if item.role == Role::Assistant
                    && let ItemContent::Text {
                        text,
                        thinking: false,
                        phase: Phase::Final,
                    } = &item.content
                    && let Some((turn, _)) = item.id.split_once('/')
                {
                    self.remember(turn, text);
                    answered.push(child.to_owned());
                }
            }
            match event {
                Event::ItemsRemoved { ids } => self.forget(None, ids),
                Event::SubagentItemsRemoved { id, ids } => self.forget(Some(id), ids),
                _ => {}
            }
        }
        let mut read = Vec::new();
        let mut fill = |item: &mut Item, owner: Option<&str>, live: bool, reports: &mut Self| {
            let Some((child, turn)) = unanswered(item) else {
                return;
            };
            if let Some(text) = reports.answers.get(turn).cloned() {
                answer(item, &text);
                return;
            }
            let child = child.to_owned();
            reports.wait(
                &child,
                Waiting {
                    owner: owner.map(str::to_owned),
                    live,
                    item: item.clone(),
                },
            );
            if reports.reading.contains(&child) {
                reports.again.insert(child);
            } else if !read.contains(&child) {
                read.push(child);
            }
        };
        for event in events.iter_mut() {
            match event {
                Event::Item(item) => fill(item, None, true, self),
                // A subagent's rows come live and from its history alike.
                Event::SubagentItem { id, item } => fill(item, Some(id), false, self),
                Event::SubagentHistory { id, items } => {
                    for item in items {
                        fill(item, Some(id), false, self);
                    }
                }
                Event::History { items, .. } | Event::LatestHistory { items, .. } => {
                    for item in items {
                        fill(item, None, false, self);
                    }
                }
                _ => {}
            }
        }
        for child in answered {
            events.extend(self.settle(&child));
        }
        for child in read {
            if self.waiting.contains_key(&child) {
                self.reading.insert(child.clone());
                self.queued.push_back((child, None, 0));
            }
        }
    }

    /// The next queued read, which reads the child's turn summaries.
    pub(super) fn next_read(&mut self) -> Option<Read> {
        let (child, cursor, pages) = self.queued.pop_front()?;
        Some(Read {
            params: json!({
                "threadId": child,
                "cursor": cursor,
                "limit": PAGE_TURNS,
                "sortDirection": "desc",
                "itemsView": "summary",
            }),
            child,
            pages: pages + 1,
        })
    }

    /// Takes a page of `child`'s turn summaries, the `pages`th of this read,
    /// and returns the rows it answers. Where rows from history still wait on
    /// an older turn, the next page is queued ahead of other reads.
    pub(super) fn read(&mut self, child: &str, pages: usize, reply: &Value) -> Vec<Event> {
        for turn in reply["result"]["data"].as_array().into_iter().flatten() {
            let Some(id) = turn["id"].as_str() else {
                continue;
            };
            // A turn's summary is its final answer; an unclassified model's
            // answer has no phase, and the last message is the answer.
            let last = turn["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|item| item["type"] == "agentMessage" && item["phase"] != "commentary")
                .filter_map(|item| item["text"].as_str())
                .next_back();
            if let Some(text) = last {
                self.remember(id, text);
            }
        }
        let rows = self.settle(child);
        let older = self
            .waiting
            .get(child)
            .is_some_and(|rows| rows.iter().any(|row| !row.live));
        match reply["result"]["nextCursor"]
            .as_str()
            .filter(|_| older && pages < MAX_PAGES)
        {
            Some(cursor) => {
                self.queued
                    .push_front((child.to_owned(), Some(cursor.to_owned()), pages))
            }
            // A row that came while this read was out is for a turn that may
            // have ended after it: its newest turns once more.
            // The request stays while older pages are followed.
            None if self.again.remove(child)
                && self.waiting.contains_key(child)
                && pages < MAX_PAGES =>
            {
                self.queued.push_back((child.to_owned(), None, pages));
            }
            // Rows no page answers wait on the child's live stream, if any.
            None => {
                self.reading.remove(child);
            }
        }
        rows
    }

    /// A read the app-server refused: its rows keep only their heading.
    pub(super) fn failed(&mut self, child: &str) {
        self.reading.remove(child);
        self.again.remove(child);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn completed(parent_turn: &str, child: &str, child_turn: &str) -> Item {
        row(
            &format!("{parent_turn}/{COMPLETED}{child_turn}"),
            &json!({"type":"subAgentActivity","kind":"completed","agentThreadId":child,"agentPath":"/root/review","completedAtMs":1797031747750u64}),
        )
        .unwrap()
    }

    fn body(item: &Item) -> &str {
        match &item.content {
            ItemContent::Delivery { body, .. } => body,
            _ => panic!("not a delivery"),
        }
    }

    fn item(event: &Event) -> &Item {
        match event {
            Event::Item(item) => item,
            _ => panic!("not this conversation's row: {event:?}"),
        }
    }

    fn final_answer(child: &str, turn: &str, text: &str) -> Event {
        Event::SubagentItem {
            id: child.into(),
            item: Item {
                id: format!("{turn}/msg"),
                role: Role::Assistant,
                content: ItemContent::Text {
                    text: text.into(),
                    thinking: false,
                    phase: Phase::Final,
                },
                started_at: None,
                at: None,
            },
        }
    }

    #[test]
    fn a_report_is_from_its_child_and_keeps_when_it_arrived() {
        let item = completed("p1", "child", "c1");
        assert_eq!(item.at, Some(1797031747750));
        assert_eq!(unanswered(&item), Some(("child", "c1")));
        assert!(
            row("p1/call_1", &json!({"agentThreadId":"child"})).is_none(),
            "only a completion names the turn it reports"
        );
    }

    #[test]
    fn a_watched_childs_answer_fills_its_report_without_a_read() {
        let mut reports = Reports::default();
        let mut events = vec![final_answer("child", "c1", "Fixed it.")];
        reports.observe(&mut events);
        let mut events = vec![Event::Item(completed("p1", "child", "c1"))];
        reports.observe(&mut events);
        assert!(reports.next_read().is_none());
        let [Event::Item(row)] = events.as_slice() else {
            panic!("{events:?}")
        };
        assert_eq!(body(row), "Fixed it.");
    }

    #[test]
    fn commentary_is_not_the_report() {
        let mut reports = Reports::default();
        let mut events = vec![Event::SubagentItem {
            id: "child".into(),
            item: Item {
                id: "c1/msg".into(),
                role: Role::Assistant,
                content: ItemContent::Text {
                    text: "Checking".into(),
                    thinking: false,
                    phase: Phase::Commentary,
                },
                started_at: None,
                at: None,
            },
        }];
        reports.observe(&mut events);
        let mut events = vec![Event::Item(completed("p1", "child", "c1"))];
        reports.observe(&mut events);
        assert_eq!(
            reports.next_read().map(|read| read.child).as_deref(),
            Some("child")
        );
    }

    #[test]
    fn history_reads_each_child_once_and_fills_its_rows_in_place() {
        let mut reports = Reports::default();
        let mut events = vec![Event::LatestHistory {
            items: vec![
                completed("p1", "a", "a1"),
                completed("p1", "b", "b1"),
                completed("p2", "a", "a2"),
            ],
            has_earlier: false,
            unfetched: None,
        }];
        reports.observe(&mut events);
        // A reread while the reads are out asks nothing more of them.
        let mut again = vec![Event::Item(completed("p2", "a", "a2"))];
        reports.observe(&mut again);
        let reads: Vec<_> = std::iter::from_fn(|| reports.next_read()).collect();
        let children: Vec<_> = reads.iter().map(|read| read.child.as_str()).collect();
        assert_eq!(children, ["a", "b"]);
        assert_eq!(reads[0].pages, 1);
        assert_eq!(reads[0].params["itemsView"], "summary");
        assert_eq!(reads[0].params["cursor"], Value::Null);

        let page = json!({"result":{"data":[
            {"id":"a2","items":[{"type":"agentMessage","phase":"final_answer","text":"Second."}]},
            {"id":"a1","items":[{"type":"agentMessage","phase":null,"text":"First."}]},
        ],"nextCursor":"older"}});
        let rows = reports.read("a", 1, &page);
        assert!(
            reports.next_read().is_none(),
            "every row it waited on is answered"
        );
        let rows: Vec<_> = rows.iter().map(item).collect();
        let bodies: Vec<_> = rows
            .iter()
            .map(|row| (row.id.as_str(), body(row)))
            .collect();
        assert_eq!(
            bodies,
            [
                ("p1/subagent-completed-a1", "First."),
                ("p2/subagent-completed-a2", "Second.")
            ]
        );
        assert!(rows.iter().all(|row| row.at == Some(1797031747750)));
    }

    #[test]
    fn a_read_follows_older_pages_only_while_rows_from_history_wait() {
        let mut reports = Reports::default();
        let mut events = vec![Event::LatestHistory {
            items: vec![completed("p1", "a", "old")],
            has_earlier: false,
            unfetched: None,
        }];
        reports.observe(&mut events);
        let page = |cursor: Option<&str>| {
            json!({"result":{"data":[
                {"id":"new","items":[{"type":"agentMessage","phase":"final_answer","text":"New."}]},
            ],"nextCursor":cursor}})
        };
        let first = reports.next_read().unwrap();
        assert!(reports.read("a", first.pages, &page(Some("c2"))).is_empty());
        let second = reports.next_read().unwrap();
        assert_eq!((second.pages, &second.params["cursor"]), (2, &json!("c2")));
        assert!(reports.read("a", MAX_PAGES, &page(Some("c3"))).is_empty());
        assert!(
            reports.next_read().is_none(),
            "a read stops after its last page"
        );
        // The row still waits on the child's stream.
        let mut events = vec![final_answer("a", "old", "Late.")];
        reports.observe(&mut events);
        let [_, Event::Item(row)] = events.as_slice() else {
            panic!("{events:?}")
        };
        assert_eq!(body(row), "Late.");

        // A live report is for the child's newest turn: no older page has it.
        let mut events = vec![Event::Item(completed("p2", "b", "b2"))];
        reports.observe(&mut events);
        let read = reports.next_read().unwrap();
        assert!(reports.read("b", read.pages, &page(Some("c2"))).is_empty());
        assert!(reports.next_read().is_none(), "it waits on b's stream");
    }

    #[test]
    fn a_row_that_comes_while_its_childs_read_is_out_is_read_again() {
        let mut reports = Reports::default();
        let mut events = vec![Event::Item(completed("p1", "a", "a1"))];
        reports.observe(&mut events);
        let read = reports.next_read().unwrap();
        // a2 ends while the read of a1 is out.
        let mut events = vec![Event::Item(completed("p2", "a", "a2"))];
        reports.observe(&mut events);
        assert!(
            reports.next_read().is_none(),
            "one read of a child at a time"
        );
        let page = json!({"result":{"data":[
            {"id":"a1","items":[{"type":"agentMessage","phase":"final_answer","text":"First."}]},
        ],"nextCursor":null}});
        let rows = reports.read("a", read.pages, &page);
        assert_eq!(rows.len(), 1);
        let again = reports.next_read().expect("a2 is read again");
        assert_eq!(again.params["cursor"], Value::Null);
        let page = json!({"result":{"data":[
            {"id":"a2","items":[{"type":"agentMessage","phase":"final_answer","text":"Second."}]},
        ],"nextCursor":null}});
        let rows = reports.read("a", again.pages, &page);
        assert_eq!(body(item(&rows[0])), "Second.");
        assert!(reports.next_read().is_none());
    }

    #[test]
    fn a_nested_agents_report_fills_in_its_own_parents_timeline() {
        let mut reports = Reports::default();
        let mut events = vec![Event::SubagentItem {
            id: "child".into(),
            item: completed("c1", "grandchild", "g1"),
        }];
        reports.observe(&mut events);
        let read = reports.next_read().unwrap();
        assert_eq!(read.child, "grandchild");
        let page = json!({"result":{"data":[
            {"id":"g1","items":[{"type":"agentMessage","phase":"final_answer","text":"Nested."}]},
        ],"nextCursor":null}});
        let rows = reports.read("grandchild", read.pages, &page);
        let Some(("child", [item])) = rows[0].subagent_items() else {
            panic!("{rows:?}")
        };
        assert_eq!(body(item), "Nested.");
    }

    #[test]
    fn a_removed_row_is_not_drawn_again_by_its_late_answer() {
        let mut reports = Reports::default();
        let row = completed("p1", "a", "a1");
        let mut events = vec![Event::Item(row.clone())];
        reports.observe(&mut events);
        let mut events = vec![Event::ItemsRemoved { ids: vec![row.id] }];
        reports.observe(&mut events);
        let mut events = vec![final_answer("a", "a1", "Gone.")];
        reports.observe(&mut events);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(reports.waiting_rows, 0);
    }

    #[test]
    fn answers_are_bounded() {
        let mut reports = Reports::default();
        let long = "x".repeat(MAX_ANSWER * 2);
        for turn in 0..(MAX_ANSWER_BYTES / MAX_ANSWER + 8) {
            reports.remember(&turn.to_string(), &long);
        }
        assert!(reports.bytes <= MAX_ANSWER_BYTES);
        assert!(
            reports
                .answers
                .values()
                .all(|text| text.len() == MAX_ANSWER)
        );
        assert!(!reports.answers.contains_key("0"), "the oldest go first");
    }
}
