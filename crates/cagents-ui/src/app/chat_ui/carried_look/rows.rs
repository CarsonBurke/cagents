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

#[derive(PartialEq)]
struct Seen {
    page: *const Snapshot,
    first: String,
    last: String,
    busy: bool,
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
            before: page.history.before + earlier as u64,
            unfetched: page.history.unfetched,
            has_earlier: page.has_earlier || start > 0,
            reached_end: end == page.items.len() && !page.has_later,
            ..Self::default()
        };
        Some((rows, start..end))
    }

    /// The same as a page of the conversation that `now` is a page of.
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

    pub(super) fn reached_end(&self) -> bool {
        self.reached_end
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
        let mut rows = reading.rows().map(|(row, _)| row);
        let Some(first) = rows.next() else {
            return;
        };
        let last = rows.last().unwrap_or(first);
        let page = self.page_as_sent();
        let seen = Seen {
            page: Arc::as_ptr(&page),
            first: first.to_owned(),
            last: last.to_owned(),
            busy: self.snapshot.busy,
        };
        if told.seen.as_ref() == Some(&seen) {
            return;
        }
        let of = |row: &str| {
            let row = canonical(row).to_owned();
            move |item: &Arc<chat::Item>| canonical(&item.id) == row
        };
        let first = page.items.iter().position(of(first));
        let last = page.items.iter().rposition(of(last));
        let Some((first, last)) = first.zip(last).filter(|(first, last)| first <= last) else {
            return;
        };
        told.seen = Some(seen);
        if told.will_do(&page, &(first..=last), self.snapshot.busy) {
            return;
        }
        let Some((mut rows, range)) = Rows::around(&page, first, last) else {
            if told.forget() {
                tell(None);
            }
            return;
        };
        rows.conversation = self.conversation();
        // Rows that stand in for others are shown as if more came after them.
        if let Some(kept) = &self.kept_place {
            rows.reached_end = kept.reached_end && range.end == page.items.len();
        }
        told.items = Some(page.items[range].to_vec());
        tell(Some(&rows));
    }
}
