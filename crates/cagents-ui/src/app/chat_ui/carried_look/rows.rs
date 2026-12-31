//! What a reader who is away from the end has before them, itself.
//!
//! A background service that was replaced together with the window begins at a
//! conversation's newest page, and Codex and Claude hand older ones over a few
//! at a time. The rows that were carried stand in until the one with the
//! reader's place has loaded, and say what to look for, as
//! [`KeptPlace`](kept_place::KeptPlace) does for a window that lived on.
use super::*;
use serde_json::value::RawValue;

/// How many items are carried on each side of those in view, so that
/// scrolling a little changes nothing of what is carried.
const AROUND: usize = 24;
/// What those on one side may take.
const AROUND_BYTES: usize = 64 << 10;
/// What the ones in view may take. Beyond that none are carried.
const SEEN_BYTES: usize = 1 << 20;

/// The conversation's items around those a reader sees.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct Rows {
    pub(super) conversation: Conversation,
    /// Each by itself, so that one of a kind that another version doesn't know
    /// costs only that one.
    items: Vec<Box<RawValue>>,
    /// How many items came before them in the conversation, as far as that was
    /// known.
    before: u64,
    unfetched: Option<u64>,
    has_earlier: bool,
    /// They went on to the conversation's end.
    reached_end: bool,
    /// How many items came after them, where that was known. Other versions
    /// don't say.
    after: Option<u64>,
}

/// Rows that were carried, as a page of the conversation they are shown in.
pub(in crate::app) struct Carried {
    pub(in crate::app::chat_ui) page: Arc<Snapshot>,
    pub(in crate::app::chat_ui) after: Option<u64>,
    pub(in crate::app::chat_ui) reached_end: bool,
}

/// Which rows were handed over last.
#[derive(Default)]
pub(in crate::app) struct Told {
    /// Whose they are.
    conversation: u64,
    /// `None` before any were handed over or forgotten.
    items: Option<Vec<Arc<chat::Item>>>,
    /// What the reader had before them then.
    seen: Option<Seen>,
}

struct Seen {
    page: std::sync::Weak<Snapshot>,
    first: String,
    last: String,
    busy: bool,
}

impl Seen {
    fn new(page: &Arc<Snapshot>, first: &str, last: &str, busy: bool) -> Self {
        Self {
            page: Arc::downgrade(page),
            first: first.to_owned(),
            last: last.to_owned(),
            busy,
        }
    }

    fn matches(&self, page: &Arc<Snapshot>, first: &str, last: &str, busy: bool) -> bool {
        self.busy == busy
            && self.first == first
            && self.last == last
            && std::ptr::eq(self.page.as_ptr(), Arc::as_ptr(page))
            && self.page.strong_count() > 0
    }
}

/// As many of `items` as fit in `room`, up to the first that doesn't.
fn written<'a>(
    items: impl Iterator<Item = &'a Arc<chat::Item>>,
    mut room: usize,
) -> Vec<Box<RawValue>> {
    items
        .map_while(|item| {
            let json = serde_json::value::to_raw_value(item).ok()?;
            room = room.checked_sub(json.get().len())?;
            Some(json)
        })
        .collect()
}

impl Rows {
    /// The items around those from `first` to `last` of `page`, and which of
    /// its items they are.
    fn around(
        page: &Snapshot,
        first: usize,
        last: usize,
    ) -> Option<(Self, std::ops::Range<usize>)> {
        let mut items = written(page.items[..first].iter().rev().take(AROUND), AROUND_BYTES);
        items.reverse();
        let start = first - items.len();
        let in_view = written(page.items[first..=last].iter(), SEEN_BYTES);
        if in_view.len() <= last - first {
            return None;
        }
        items.extend(in_view);
        items.extend(written(
            page.items[last + 1..].iter().take(AROUND),
            AROUND_BYTES,
        ));
        let end = start + items.len();
        // A message in several parts is one item of the conversation's.
        let earlier = page.items[..start]
            .chunk_by(|one, next| canonical(&one.id) == canonical(&next.id))
            .count();
        let rows = Self {
            items,
            before: page.history.before.saturating_add(earlier as u64),
            unfetched: page.history.unfetched,
            has_earlier: page.has_earlier || start > 0,
            reached_end: end == page.items.len() && !page.has_later,
            after: kept_place::later_items(page)
                .map(|later| later + kept_place::items_after(page, end - 1)),
            ..Self::default()
        };
        Some((rows, start..end))
    }

    /// The same as a page of the conversation that `now` is a page of.
    pub(super) fn carried(&self, now: &Snapshot) -> Carried {
        Carried {
            page: Arc::new(self.page(now)),
            after: self.after,
            reached_end: self.reached_end,
        }
    }

    pub(super) fn page(&self, now: &Snapshot) -> Snapshot {
        Snapshot {
            session_id: now.session_id.clone(),
            items: (self.items.iter())
                .filter_map(|item| serde_json::from_str(item.get()).ok())
                .collect(),
            has_earlier: self.has_earlier,
            has_later: true,
            history: chat::HistoryExtent {
                before: self.before,
                after: 0,
                unfetched: self.unfetched,
            },
            ..Snapshot::default()
        }
    }
}

impl Told {
    /// Whether these go beyond `seen` on both sides, as far as `page` does,
    /// and still say what it says.
    fn will_do(&self, page: &Snapshot, seen: &std::ops::RangeInclusive<usize>, busy: bool) -> bool {
        let Some(items) = &self.items else {
            return false;
        };
        let Some(start) = items.first().and_then(|first| {
            let mut earlier = page.items[..=*seen.start()].iter();
            earlier.position(|item| item.id == first.id)
        }) else {
            return false;
        };
        let end = start + items.len();
        // What the agent is still at changes many times a second. It is handed
        // over once more when the turn ends.
        let same = |(old, new): (&Arc<chat::Item>, &Arc<chat::Item>)| {
            Arc::ptr_eq(old, new) || old.id == new.id && (busy || old == new)
        };
        (start < *seen.start() || start == 0)
            && (end > *seen.end() + 1 || end == page.items.len())
            && (page.items.get(start..end)).is_some_and(|now| items.iter().zip(now).all(same))
    }

    /// Nothing is carried any more. Says whether something was, or may be.
    fn forget(&mut self) -> bool {
        self.seen = None;
        (self.items.replace(Vec::new())).is_none_or(|items| !items.is_empty())
    }
}

impl Runtime {
    /// Hands `tell` the rows around those the reader sees where the ones that
    /// were `told` won't do any more, or that there are none to carry.
    pub(in crate::app) fn tell_rows(&self, told: &mut Told, tell: impl FnOnce(Option<&Rows>)) {
        let conversation = self.conversation_stamp();
        if told.conversation != conversation {
            *told = Told {
                conversation,
                ..Told::default()
            };
        }
        let reading = (self.may_keep_rows())
            .then(|| self.scroll_memory.reading(None))
            .flatten();
        let Some(reading) = reading else {
            if told.forget() {
                tell(None);
            }
            return;
        };
        let mut rows = reading
            .rows()
            .map(|(row, _)| row)
            .filter(|row| !row.starts_with("virtual-chunk-"));
        let Some(first_row) = rows.next() else {
            return;
        };
        let last_row = rows.last().unwrap_or(first_row);
        let page = self.page_as_sent();
        if told
            .seen
            .as_ref()
            .is_some_and(|seen| seen.matches(&page, first_row, last_row, self.snapshot.busy))
        {
            return;
        }
        let mut bounds: Option<(usize, usize)> = None;
        for (row, _) in reading.rows() {
            if row.starts_with("virtual-chunk-") {
                continue;
            }
            let row = canonical(row);
            let matches = |item: &Arc<chat::Item>| canonical(&item.id) == row;
            if let Some(low) = page.items.iter().position(matches) {
                let high = page.items.iter().rposition(matches).unwrap_or(low);
                bounds = Some(match bounds {
                    Some((first, last)) => (first.min(low), last.max(high)),
                    None => (low, high),
                });
            }
        }
        let Some((first, last)) = bounds else {
            return;
        };
        let seen = Seen::new(&page, first_row, last_row, self.snapshot.busy);
        if told.will_do(&page, &(first..=last), self.snapshot.busy) {
            told.seen = Some(seen);
            return;
        }
        let Some((mut rows, range)) = Rows::around(&page, first, last) else {
            if told.forget() {
                tell(None);
            }
            told.seen = Some(seen);
            return;
        };
        rows.conversation = self.conversation();
        // Rows that stand in for others are shown as if more came after them.
        if let Some(kept) = &self.kept_place {
            rows.reached_end = kept.reached_end && range.end == page.items.len();
            rows.after =
                (kept.after).map(|after| after + kept_place::items_after(&page, range.end - 1));
        }
        told.seen = Some(seen);
        told.items = Some(page.items[range].to_vec());
        tell(Some(&rows));
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::tests::{live_runtime, presentation_text, publish_runtime};
    use super::*;

    fn snapshot_with(items: Vec<Arc<chat::Item>>, before: u64, has_later: bool) -> Snapshot {
        Snapshot {
            items,
            has_earlier: before > 0,
            has_later,
            history: chat::HistoryExtent {
                before,
                after: 0,
                unfetched: Some(7),
            },
            ..Snapshot::default()
        }
    }

    #[test]
    fn around_bounds_context_count_bytes_and_split_parts() {
        let items: Vec<_> = (0..100)
            .map(|index| presentation_text(&format!("turn/item-{index}"), &format!("{index}")))
            .collect();
        let page = snapshot_with(items, 50, true);
        let (rows, range) = Rows::around(&page, 50, 51).expect("fits in bounds");
        assert_eq!(range, 26..76);
        assert_eq!(rows.items.len(), 50);
        assert_eq!(rows.before, 76);
        assert_eq!(rows.unfetched, Some(7));
        assert!(rows.has_earlier);
        assert!(!rows.reached_end);
        // Nothing says how much of the conversation is after the page.
        assert_eq!(rows.after, None);

        // Each side is bounded by AROUND_BYTES as well as AROUND item count.
        let chunk = "x".repeat(30 << 10);
        let big_around: Vec<_> = (0..20)
            .map(|index| presentation_text(&format!("turn/item-{index}"), &chunk))
            .collect();
        let page = snapshot_with(big_around, 0, false);
        let (rows, range) = Rows::around(&page, 10, 10).expect("in-view item fits");
        assert_eq!(range, 8..13);
        assert_eq!(rows.items.len(), 5);
        assert!(!rows.reached_end);
        assert_eq!(rows.after, Some(7));
        let mut page = page;
        page.has_later = true;
        page.history.after = 30;
        let (rows, _) = Rows::around(&page, 10, 10).expect("in-view item fits");
        assert_eq!(rows.after, Some(37));

        // An oversized item in view carries nothing instead of bloating storage.
        let huge = "y".repeat(SEEN_BYTES + 1);
        let oversized = vec![
            presentation_text("turn/item-0", "small"),
            presentation_text("turn/item-1", &huge),
            presentation_text("turn/item-2", "small"),
        ];
        let page = snapshot_with(oversized, 0, false);
        assert!(Rows::around(&page, 1, 1).is_none());

        // Split parts of one message before `start` count as a single earlier item.
        let part_1 = chat::TranscriptPart {
            item: "turn/msg-0",
            index: 1,
            layout: "text",
            fields: [(6, 12), (0, 0)],
        }
        .id();
        let mut split = vec![
            presentation_text("turn/msg-0", "part 0"),
            presentation_text(&part_1, "part 1"),
        ];
        for index in 1..=AROUND + 2 {
            split.push(presentation_text(&format!("turn/msg-{index}"), "body"));
        }
        let page = snapshot_with(split, 10, false);
        let last = page.items.len() - 1;
        let (rows, range) = Rows::around(&page, last, last).expect("split fits");
        assert_eq!(range.start, 3);
        assert_eq!(rows.before, 12);
        assert!(rows.reached_end);
        assert_eq!(rows.after, Some(0));
    }

    #[test]
    fn tell_rows_handles_virtual_chunks_buffering_busy_streaming_and_oversized_views() {
        let items: Vec<_> = (0..60)
            .map(|index| (*presentation_text(&format!("turn/item-{index}"), "hello")).clone())
            .collect();
        let (mut runtime, handle) = live_runtime(Provider::Codex, items);
        let mut told = Told::default();

        // Virtual chunk rows alongside real items do not prevent carrying.
        runtime.scroll_memory.save_window(
            None,
            &[
                "virtual-chunk-0000000000000001",
                "turn/item-30",
                "turn/item-31",
                "virtual-chunk-0000000000000002",
            ],
        );
        let mut emitted: Vec<Option<Rows>> = Vec::new();
        runtime.tell_rows(&mut told, |rows| emitted.push(rows.cloned()));
        assert_eq!(emitted.len(), 1);
        let carried = emitted
            .pop()
            .unwrap()
            .expect("rows carried")
            .page(&runtime.snapshot);
        assert_eq!(carried.items.len(), 50);
        assert_eq!(carried.items[0].id, "turn/item-6");
        assert_eq!(carried.items.last().unwrap().id, "turn/item-55");

        // Repeating at the same place or moving within the carried buffer does nothing.
        runtime.tell_rows(&mut told, |rows| emitted.push(rows.cloned()));
        assert!(emitted.is_empty());
        runtime
            .scroll_memory
            .save_window(None, &["turn/item-31", "turn/item-32"]);
        runtime.tell_rows(&mut told, |rows| emitted.push(rows.cloned()));
        assert!(emitted.is_empty());

        // Reaching the edge of the carried buffer re-emits a shifted window.
        runtime.scroll_memory.save_window(None, &["turn/item-6"]);
        runtime.tell_rows(&mut told, |rows| emitted.push(rows.cloned()));
        assert_eq!(emitted.len(), 1);
        let shifted = emitted
            .pop()
            .unwrap()
            .expect("shifted rows")
            .page(&runtime.snapshot);
        assert_eq!(shifted.items[0].id, "turn/item-0");
        assert_eq!(shifted.items.last().unwrap().id, "turn/item-30");

        // While busy, streaming updates inside the buffer are skipped until the turn ends.
        publish_runtime(&mut runtime, &handle, |snapshot| {
            snapshot.busy = true;
            snapshot.items[10] = presentation_text("turn/item-10", "streaming");
        });
        runtime.tell_rows(&mut told, |rows| emitted.push(rows.cloned()));
        assert!(emitted.is_empty());
        publish_runtime(&mut runtime, &handle, |snapshot| {
            snapshot.busy = false;
            snapshot.items[10] = presentation_text("turn/item-10", "finished");
        });
        runtime.tell_rows(&mut told, |rows| emitted.push(rows.cloned()));
        assert_eq!(emitted.len(), 1);
        let finished = emitted
            .pop()
            .unwrap()
            .expect("finished rows")
            .page(&runtime.snapshot);
        assert!(matches!(
            &finished.items[10].content,
            ItemContent::Text { text, .. } if text == "finished"
        ));

        // An oversized item in view forgets carried rows once and caches the sight.
        let huge = "z".repeat(SEEN_BYTES + 1);
        publish_runtime(&mut runtime, &handle, |snapshot| {
            snapshot.items[6] = presentation_text("turn/item-6", &huge);
        });
        runtime.tell_rows(&mut told, |rows| emitted.push(rows.cloned()));
        assert_eq!(emitted.len(), 1);
        assert!(emitted.pop().unwrap().is_none());
        runtime.tell_rows(&mut told, |rows| emitted.push(rows.cloned()));
        assert!(emitted.is_empty(), "oversized view is cached");
    }
}
