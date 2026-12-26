//! Finding text in the cached conversation. An answer reads its own snapshot
//! of the cache, covers a bounded part of it and leaves nothing behind.
use super::{
    CacheReader, EXCERPT_BYTES, EXCERPT_HEAD_BYTES, EXCERPT_TAIL_BYTES, PART_BYTES, Store,
    StoreError, read_field,
};
use crate::chat::{
    Item, ItemContent,
    find::{
        Author, Earlier, Excerpt, Found, MATCH_LIMIT, Match, Place, QUERY_LIMIT, Query, Reading,
        Request, Seen, Side, Start, Stream, captions,
    },
};
use rusqlite::{Connection, OptionalExtension};
use std::{
    path::Path,
    time::{Duration, Instant},
};

/// What one answer reads, at most, beyond the item it is in.
const ANSWER_BYTES: usize = 8 * 1024 * 1024;
const ANSWER_TIME: Duration = Duration::from_millis(50);
/// The longest message read as Markdown. A longer one matches as written.
const PROSE_BYTES: usize = 1024 * 1024;
/// How long a search that came to the oldest cached item has the provider's
/// earlier pages read for it, unless it asks again.
const LEASE: Duration = Duration::from_secs(5);
/// How much is quoted around text in the part of an output left out.
const QUOTE_BEFORE: usize = 24;
const QUOTE_AFTER: usize = 40;
/// How much is read around text in a long output for the line a list of the
/// matches shows.
const AROUND_BEFORE: usize = 400;
const AROUND_AFTER: usize = 1200;

impl CacheReader {
    pub(in crate::chat::runtime) fn find(&self, request: &Request) -> Result<Found, String> {
        self.read(|db| {
            find(
                db,
                request,
                Budget {
                    bytes: ANSWER_BYTES,
                    until: Instant::now() + ANSWER_TIME,
                },
            )
        })
        .map_err(String::from)
    }
}

impl Store {
    /// What comes before the oldest cached item, for a search that came to
    /// it. While searches ask, [`Store::fill`] has the provider's earlier
    /// pages read into the cache, and the window stays where it is.
    pub(in crate::chat::runtime) fn earlier_for_find(
        &mut self,
        live: bool,
        retry: bool,
    ) -> Earlier {
        if !self.provider_earlier {
            Earlier::None
        } else if !live {
            Earlier::NeedsResume
        } else if self.fill == super::Fill::Unanswered && !retry {
            Earlier::Failed
        } else {
            if self.fill == super::Fill::Unanswered {
                self.fill = super::Fill::Idle;
            }
            self.read_on(LEASE);
            Earlier::Loading
        }
    }

    pub(in crate::chat::runtime) fn has_provider_earlier(&self) -> bool {
        self.provider_earlier
    }
}

struct Budget {
    bytes: usize,
    until: Instant,
}
impl Budget {
    fn take(&mut self, bytes: usize) {
        self.bytes = self.bytes.saturating_sub(bytes);
    }
    fn spent(&self) -> bool {
        self.bytes == 0 || Instant::now() >= self.until
    }
}

/// A byte of one of an item's fields, and the terms found before it.
type Inside = (u8, u64, Seen);

/// What looking through one item came to. Each says where in it to go on once
/// the item has grown, or once there is a new budget.
enum Outcome {
    Absent(Option<Inside>),
    /// With the words around the text where the item doesn't show it.
    Holds(Option<Inside>, Option<String>),
    /// The budget ran out here.
    Unfinished(Inside),
}

fn find(db: &Connection, request: &Request, mut budget: Budget) -> Result<Found, StoreError> {
    if let Some(side) = request.message {
        return own_message(db, request, side, budget);
    }
    if request.query.is_empty() || request.query.len() > QUERY_LIMIT {
        return Err("Find needs a query of at most 4 KiB".into());
    }
    let query = if request.words {
        Query::prepare(&request.query, &|| true)
    } else {
        Query::phrase(&request.query, &|| true)
    }
    .ok_or("Find was cancelled")?;
    let directory = Path::new(&request.directory);
    let home = request.home.as_deref().map(Path::new);
    let (from, newer) = match request.from {
        Start::Newest => (
            Place {
                item: i64::MAX,
                ..Place::default()
            },
            false,
        ),
        Start::Before(place) => (place, false),
        Start::After(place) => (place, true),
    };
    // A place inside an item goes on in it; any other is between items.
    let within = from.inside.map(|(field, byte)| (field, byte, from.seen));
    let start: u64 = db.query_row(
        if newer != within.is_some() {
            "SELECT COUNT(*) FROM items WHERE ordinal<=?1"
        } else {
            "SELECT COUNT(*) FROM items WHERE ordinal<?1"
        },
        [from.item],
        |row| row.get(0),
    )?;
    let known = request
        .known
        .as_ref()
        .map(|item| {
            db.query_row(
                "SELECT (SELECT COUNT(*) FROM items AS before WHERE before.ordinal<items.ordinal) \
                 FROM items WHERE id=?1",
                [item],
                |row| row.get(0),
            )
            .optional()
        })
        .transpose()?
        .flatten();
    let mut statement = db.prepare(match (newer, within.is_some()) {
        (true, true) => {
            "SELECT id,ordinal,metadata,len0,len1 FROM items WHERE ordinal>=?1 ORDER BY ordinal"
        }
        (true, false) => {
            "SELECT id,ordinal,metadata,len0,len1 FROM items WHERE ordinal>?1 ORDER BY ordinal"
        }
        (false, true) => {
            "SELECT id,ordinal,metadata,len0,len1 FROM items WHERE ordinal<=?1 ORDER BY ordinal DESC"
        }
        (false, false) => {
            "SELECT id,ordinal,metadata,len0,len1 FROM items WHERE ordinal<?1 ORDER BY ordinal DESC"
        }
    })?;
    let mut rows = statement.query([from.item])?;
    let mut found = Found {
        matches: Vec::new(),
        start,
        end: start,
        next: from,
        known,
        newest: None,
        since: None,
        done: false,
        earlier: Earlier::None,
        words: request.words,
    };
    loop {
        let Some(row) = rows.next()? else {
            found.done = true;
            return Ok(found);
        };
        // An answer always covers something, so that asking again ends.
        if found.next != from && (budget.spent() || found.matches.len() >= MATCH_LIMIT) {
            return Ok(found);
        }
        let ordinal: i64 = row.get(1)?;
        let metadata = row
            .get_ref(2)?
            .as_blob()
            .map_err(|error| error.to_string())?;
        let lengths: [usize; 2] = [row.get(3)?, row.get(4)?];
        budget.take(metadata.len() + 128);
        let resumed = within.filter(|_| ordinal == from.item);
        // Where a later search of what has been added goes on.
        let mut grows = None;
        let index = if newer { found.end } else { found.end - 1 };
        // An item this version can't read is passed over: the window can't
        // show it either.
        if let Ok(item) = postcard::from_bytes::<Item>(metadata) {
            if let Some(at) = item.started_at.or(item.at) {
                found.since = Some(found.since.map_or(at, |since| since.min(at)));
            }
            let id = row
                .get_ref(0)?
                .as_str()
                .map_err(|error| error.to_string())?;
            let mut captioned = 0;
            let mut excerpt = Excerpt::new(&query);
            for text in captions(&item.content, directory, home) {
                let held = look(&query, &text, Reading::Written, captioned);
                if held != 0 {
                    captioned |= held;
                    let author = Author::of(&item);
                    excerpt.read(&text, Reading::Written, author, (false, false), &|| true);
                }
            }
            let outcome = if captioned == query.everything() {
                Outcome::Holds(None, None)
            } else {
                in_bodies(
                    db,
                    id,
                    &item,
                    lengths,
                    resumed,
                    captioned,
                    &query,
                    &mut excerpt,
                    &mut budget,
                )?
            };
            match outcome {
                Outcome::Absent(at) => grows = at,
                Outcome::Holds(at, hidden) => {
                    grows = at;
                    let (author, passage) = excerpt.found().unzip();
                    found.matches.push(Match {
                        item: id.to_owned(),
                        index,
                        hidden,
                        author: author.or_else(|| Some(Author::of(&item))),
                        at: item.started_at.or(item.at),
                        passage,
                    });
                }
                Outcome::Unfinished((field, byte, seen)) => {
                    found.next = Place {
                        item: ordinal,
                        inside: Some((field, byte)),
                        seen,
                    };
                    return Ok(found);
                }
            }
        }
        found.end = if newer { index + 1 } else { index };
        found.next = Place {
            item: ordinal,
            ..Place::default()
        };
        if newer || found.newest.is_none() {
            found.newest = Some(match grows {
                Some((field, byte, seen)) => Place {
                    item: ordinal,
                    inside: Some((field, byte)),
                    seen,
                },
                None => Place {
                    item: ordinal - 1,
                    ..Place::default()
                },
            });
        }
    }
}

/// The person's own message nearest to [`Request::known`] on `side` of it: the
/// first of the items it reached the conversation as, such as its words before
/// what was attached to them. `done` says that there is none among those cached.
fn own_message(
    db: &Connection,
    request: &Request,
    side: Side,
    mut budget: Budget,
) -> Result<Found, StoreError> {
    const BEFORE: &str = "SELECT COUNT(*) FROM items WHERE ordinal<?1";
    let known: i64 = db
        .query_row(
            "SELECT ordinal FROM items WHERE id=?1",
            [&request.known],
            |row| row.get(0),
        )
        .optional()?
        .ok_or("The conversation no longer holds that message")?;
    let from = match request.from {
        Start::Newest => Place {
            item: known,
            ..Place::default()
        },
        Start::Before(place) | Start::After(place) => place,
    };
    // How many items come before the ones looked through.
    let start: u64 = db.query_row(
        match side {
            Side::Earlier => BEFORE,
            Side::Later => "SELECT COUNT(*) FROM items WHERE ordinal<=?1",
        },
        [from.item],
        |row| row.get(0),
    )?;
    let mut found = Found {
        matches: Vec::new(),
        start,
        end: start,
        next: from,
        known: Some(db.query_row(BEFORE, [known], |row| row.get(0))?),
        newest: None,
        since: None,
        done: false,
        earlier: Earlier::None,
        words: false,
    };
    let mut statement = db.prepare(match side {
        Side::Earlier => {
            "SELECT id,ordinal,metadata FROM items WHERE ordinal<?1 ORDER BY ordinal DESC"
        }
        Side::Later => "SELECT id,ordinal,metadata FROM items WHERE ordinal>?1 ORDER BY ordinal",
    })?;
    let mut rows = statement.query([from.item])?;
    while let Some(row) = rows.next()? {
        // Once it is found it is followed to its first item.
        if found.matches.is_empty() && found.next != from && budget.spent() {
            return Ok(found);
        }
        let metadata = row
            .get_ref(2)?
            .as_blob()
            .map_err(|error| error.to_string())?;
        budget.take(metadata.len() + 128);
        let index = match side {
            Side::Earlier => found.end - 1,
            Side::Later => found.end,
        };
        let own = postcard::from_bytes::<Item>(metadata)
            .ok()
            .filter(|item| Author::of(item) == Author::Person);
        match own {
            Some(item) => {
                found.matches = vec![Match {
                    item: row.get(0)?,
                    index,
                    author: Some(Author::Person),
                    at: item.started_at.or(item.at),
                    ..Match::default()
                }];
                if side == Side::Later {
                    return Ok(found);
                }
            }
            None if !found.matches.is_empty() => return Ok(found),
            None => {}
        }
        found.end = match side {
            Side::Earlier => index,
            Side::Later => index + 1,
        };
        found.next = Place {
            item: row.get(1)?,
            ..Place::default()
        };
    }
    found.done = found.matches.is_empty();
    Ok(found)
}

/// The query's terms in `text`, beside those already `seen`.
fn look(query: &Query, text: &str, reading: Reading, seen: Seen) -> Seen {
    query
        .look(text, reading, seen, &|| true)
        .unwrap_or_default()
}

/// Where one of the query's terms is in a field.
struct Spot {
    term: Seen,
    field: usize,
    at: std::ops::Range<usize>,
}

/// Looks through an item's bodies for what its captions don't hold, from
/// `resumed` on where that is given.
fn in_bodies(
    db: &Connection,
    id: &str,
    item: &Item,
    lengths: [usize; 2],
    resumed: Option<Inside>,
    captioned: Seen,
    query: &Query,
    excerpt: &mut Excerpt<'_>,
    budget: &mut Budget,
) -> Result<Outcome, StoreError> {
    let everything = query.everything();
    // Text that came to be shorter was replaced, and what it held with it.
    let resumed = resumed.filter(|(field, byte, _)| {
        lengths
            .get(usize::from(*field))
            .is_some_and(|length| *byte < *length as u64)
    });
    let before = resumed.map_or(0, |(_, _, seen)| seen & everything);
    let mut seen = captioned | before;
    let mut grows = None;
    let mut spots = Vec::new();
    for (field, reading) in crate::chat::find::bodies(item).into_iter().enumerate() {
        let length = lengths[field];
        let Some(reading) = reading.filter(|_| length > 0) else {
            continue;
        };
        let start = match resumed {
            Some((at, ..)) if field < usize::from(at) => continue,
            Some((at, byte, _)) if field == usize::from(at) => byte as usize,
            _ => 0,
        };
        let whole = match reading {
            Reading::Written => 0,
            Reading::Prose => PROSE_BYTES,
            Reading::Input | Reading::Output => EXCERPT_BYTES,
        };
        if length <= whole {
            grows = Some((field as u8, 0, seen));
            let text =
                String::from_utf8_lossy(&read_field(db, id, field as i64, 0, length)?).into_owned();
            budget.take(length);
            let held = look(query, &text, reading, seen);
            if held != 0 {
                seen |= held;
                let author = Author::of_body(item, field);
                excerpt.read(&text, reading, author, (false, false), &|| true);
            }
        } else {
            let known = seen;
            let paused = written(
                db, id, field, start, length, query, &mut seen, &mut spots, budget,
            )?;
            if let Some(byte) = paused {
                return Ok(Outcome::Unfinished((field as u8, byte, seen)));
            }
            grows = Some(match spots.last() {
                // Found again from the last of them once the item has grown.
                Some(Spot { term, at, .. }) if seen == everything && known != seen => {
                    (field as u8, at.start as u64, seen & !term)
                }
                _ => {
                    let back = length.saturating_sub(query.reach()).max(start);
                    (field as u8, back as u64, seen)
                }
            });
        }
        if seen == everything {
            break;
        }
    }
    if seen != everything {
        return Ok(Outcome::Absent(grows));
    }
    for Spot { field, at, .. } in &spots {
        let length = lengths[*field];
        let start = at.start.saturating_sub(AROUND_BEFORE);
        let end = at.start.saturating_add(AROUND_AFTER).min(length);
        let bytes = read_field(db, id, *field as i64, start, end)?;
        budget.take(bytes.len());
        excerpt.read(
            &String::from_utf8_lossy(&bytes),
            // A message too long to read as Markdown matches as written.
            Reading::Written,
            Author::of_body(item, *field),
            (start > 0, end < length),
            &|| true,
        );
    }
    // A step's long output is one row that shows its first and last lines.
    let excerpted = matches!(
        item.content,
        ItemContent::Tool { .. } | ItemContent::Command { .. }
    );
    let left_out = |spot: &Spot| {
        let length = lengths[spot.field];
        length > EXCERPT_BYTES
            && spot.at.end > EXCERPT_HEAD_BYTES
            && spot.at.start < length - EXCERPT_TAIL_BYTES
    };
    if !excerpted || (before == 0 && !spots.iter().any(left_out)) {
        return Ok(Outcome::Holds(grows, None));
    }
    // The first of a word may be left out of what is shown while the last
    // lines show another.
    let shown = shown(db, id, item, lengths, captioned, query, budget)?;
    let quoted = spots
        .iter()
        .find(|spot| shown & spot.term == 0)
        .or(spots.last())
        .filter(|_| shown != everything);
    Ok(Outcome::Holds(
        grows,
        quoted
            .map(|spot| quote(db, id, spot.field, spot.at.clone(), lengths[spot.field]))
            .transpose()?,
    ))
}

/// The terms that a step shows, beside those it is `captioned` with.
fn shown(
    db: &Connection,
    id: &str,
    item: &Item,
    lengths: [usize; 2],
    captioned: Seen,
    query: &Query,
    budget: &mut Budget,
) -> Result<Seen, StoreError> {
    let mut shown = captioned;
    for (field, reading) in crate::chat::find::bodies(item).into_iter().enumerate() {
        let length = lengths[field];
        let Some(reading) = reading.filter(|_| length > 0) else {
            continue;
        };
        budget.take(length.min(EXCERPT_BYTES));
        let mut read = |from, to, reading| -> Result<(), StoreError> {
            let bytes = read_field(db, id, field as i64, from, to)?;
            shown |= look(query, &String::from_utf8_lossy(&bytes), reading, shown);
            Ok(())
        };
        if length <= EXCERPT_BYTES {
            read(0, length, reading)?;
        } else {
            read(0, EXCERPT_HEAD_BYTES, Reading::Written)?;
            read(length - EXCERPT_TAIL_BYTES, length, Reading::Written)?;
        }
    }
    Ok(shown)
}

/// Looks in a field from byte `start` on for the terms not `seen` yet, and
/// notes where the first of each is. The byte the field goes on at where the
/// budget ran out.
fn written(
    db: &Connection,
    id: &str,
    field: usize,
    start: usize,
    length: usize,
    query: &Query,
    seen: &mut Seen,
    spots: &mut Vec<Spot>,
    budget: &mut Budget,
) -> Result<Option<u64>, StoreError> {
    let mut streams: Vec<_> = query
        .missing(*seen)
        .map(|(term, pattern)| (term, Stream::new(pattern, start)))
        .collect();
    let mut at = start;
    while at < length {
        let end = (at + PART_BYTES).min(length);
        let bytes = read_field(db, id, field as i64, at, end)?;
        if bytes.is_empty() {
            break;
        }
        at += bytes.len();
        budget.take(bytes.len());
        streams.retain_mut(|(term, stream)| {
            let Some(found) = stream.feed(&bytes) else {
                return true;
            };
            *seen |= *term;
            spots.push(Spot {
                term: *term,
                field,
                at: found,
            });
            false
        });
        if streams.is_empty() {
            break;
        }
        if at < length && budget.spent() {
            // Text that spans the pause is matched from its start again.
            let back = at.saturating_sub(query.reach()).max(start);
            if back > start {
                return Ok(Some(back as u64));
            }
        }
    }
    Ok(None)
}

/// The words around `at`, on one line.
fn quote(
    db: &Connection,
    id: &str,
    field: usize,
    at: std::ops::Range<usize>,
    length: usize,
) -> Result<String, StoreError> {
    let start = at.start.saturating_sub(QUOTE_BEFORE);
    let end = at.end.min(at.start + QUOTE_AFTER) + QUOTE_AFTER;
    let bytes = read_field(db, id, field as i64, start, end.min(length))?;
    let text = String::from_utf8_lossy(&bytes);
    // Characters the range divides are left out.
    let text = text.trim_matches(char::REPLACEMENT_CHARACTER);
    let words: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let before = if start > 0 { "… " } else { "" };
    let after = if end < length { " …" } else { "" };
    Ok(format!("{before}{words}{after}"))
}

#[cfg(test)]
mod tests {
    use super::super::PageResult;
    use super::*;
    use crate::chat::{Event, Phase, Role, ToolStatus};

    fn text(id: &str, text: &str) -> Item {
        Item {
            id: id.into(),
            role: Role::Assistant,
            content: ItemContent::Text {
                text: text.into(),
                thinking: false,
                phase: Phase::Final,
            },
            started_at: None,
            at: None,
        }
    }
    fn tool(id: &str, output: &str) -> Item {
        Item {
            content: ItemContent::Tool {
                name: "Build".into(),
                input: String::new(),
                output: output.into(),
                status: ToolStatus::Succeeded,
            },
            ..text(id, "")
        }
    }
    fn store(items: Vec<Item>, has_earlier: bool) -> Store {
        let mut store = Store::new().unwrap();
        store
            .apply(Event::LatestHistory {
                items,
                has_earlier,
                unfetched: None,
            })
            .unwrap();
        store
    }
    fn request(query: &str, from: Start) -> Request {
        Request {
            chat: crate::model::TerminalId::new(),
            query: query.into(),
            from,
            directory: String::new(),
            home: None,
            retry: false,
            known: None,
            words: crate::chat::find::terms(query).len() > 1,
            message: None,
        }
    }
    fn within(store: &Store, query: &str, from: Start, bytes: usize) -> Found {
        unhurried(store, &request(query, from), bytes)
    }
    /// An answer that no slow machine cuts short.
    fn unhurried(store: &Store, request: &Request, bytes: usize) -> Found {
        store
            .reader()
            .read(|db| {
                super::find(
                    db,
                    request,
                    Budget {
                        bytes,
                        until: Instant::now() + Duration::from_secs(60),
                    },
                )
            })
            .unwrap()
    }
    fn ids(found: &Found) -> Vec<(&str, u64)> {
        found
            .matches
            .iter()
            .map(|found| (found.item.as_str(), found.index))
            .collect()
    }

    #[test]
    fn answers_go_on_where_the_last_one_ended() {
        let items = (0..40)
            .map(|index| {
                text(
                    &format!("item-{index}"),
                    if index % 10 == 3 {
                        "a **bold** word"
                    } else {
                        "nothing"
                    },
                )
            })
            .collect();
        let store = store(items, false);
        let whole = unhurried(&store, &request("bold word", Start::Newest), ANSWER_BYTES);
        assert!(whole.done);
        // A person's search gets as much of this as its time allows.
        let hurried = store
            .reader()
            .find(&request("bold word", Start::Newest))
            .unwrap();
        assert!(ids(&whole).starts_with(&ids(&hurried)));
        assert_eq!(
            ids(&whole),
            [
                ("item-33", 33),
                ("item-23", 23),
                ("item-13", 13),
                ("item-3", 3)
            ]
        );
        assert_eq!((whole.start, whole.end), (40, 0));
        let newest = whole.newest.unwrap();
        let after = unhurried(
            &store,
            &request("nothing", Start::After(newest)),
            ANSWER_BYTES,
        );
        assert!(after.done);
        assert_eq!(ids(&after), [("item-39", 39)], "it may have grown");
        assert_eq!((after.start, after.end), (39, 40));
        assert_eq!(after.newest, Some(newest));

        let (mut from, mut matches, mut answers) = (Start::Newest, Vec::new(), 0);
        loop {
            let found = within(&store, "bold word", from, 1);
            answers += 1;
            matches.extend(found.matches);
            if found.done {
                break;
            }
            from = Start::Before(found.next);
        }
        assert_eq!(matches, whole.matches);
        assert_eq!(answers, 40, "each answer covers one item");
    }

    #[test]
    fn the_persons_own_messages_are_gone_through_one_by_one() {
        let asked = |id: &str| Item {
            role: Role::User,
            ..text(id, "a question")
        };
        let mut items = vec![text("greeting", "hello"), asked("first")];
        items.extend((0..5).map(|index| tool(&format!("step-{index}"), "ran")));
        items.extend([asked("second"), asked("attached"), text("answer", "done")]);
        let store = store(items, false);
        let beside = |known: &str, side, from, bytes| {
            let request = Request {
                known: Some(known.into()),
                message: Some(side),
                ..request("", from)
            };
            unhurried(&store, &request, bytes)
        };
        let nearest = |known: &str, side| beside(known, side, Start::Newest, ANSWER_BYTES);
        // Two items that came together are one message.
        let second = nearest("answer", Side::Earlier);
        assert_eq!(ids(&second), [("second", 7)]);
        assert_eq!(second.known, Some(9));
        assert!(!second.done);
        assert_eq!(ids(&nearest("second", Side::Earlier)), [("first", 1)]);
        assert_eq!(ids(&nearest("first", Side::Later)), [("second", 7)]);
        assert_eq!(ids(&nearest("greeting", Side::Later)), [("first", 1)]);
        for (known, side) in [("first", Side::Earlier), ("answer", Side::Later)] {
            let none = nearest(known, side);
            assert!(none.matches.is_empty() && none.done);
        }
        assert!(
            store
                .reader()
                .find(&Request {
                    known: Some("gone".into()),
                    message: Some(Side::Earlier),
                    ..request("", Start::Newest)
                })
                .is_err()
        );

        // An answer cut short goes on where it ended.
        let (mut from, mut answers) = (Start::Newest, 0);
        let found = loop {
            let found = beside("second", Side::Earlier, from, 1);
            answers += 1;
            if !found.matches.is_empty() || found.done {
                break found;
            }
            from = Start::Before(found.next);
        };
        assert_eq!(ids(&found), [("first", 1)]);
        assert_eq!(answers, 6, "each covers one of the steps between them");
    }

    #[test]
    fn a_long_output_is_searched_a_part_at_a_time() {
        let mut output = "漢 line\n".repeat(200_000);
        let middle = PART_BYTES * 8 - 3;
        let middle = (middle..).find(|at| output.is_char_boundary(*at)).unwrap();
        output.insert_str(middle, "linker exited with 1");
        let store = store(vec![text("before", "linker"), tool("log", &output)], false);
        let (mut from, mut answers) = (Start::Newest, 0);
        let found = loop {
            let found = within(&store, "LINKER exited", from, PART_BYTES);
            answers += 1;
            if !found.matches.is_empty() || found.done {
                break found;
            }
            assert!(found.next.inside.is_some());
            assert_eq!(found.end, 2, "the output still has text to search");
            from = Start::Before(found.next);
        };
        assert!(answers > 5);
        assert_eq!(ids(&found), [("log", 1)]);
        let hidden = found.matches[0].hidden.as_deref().unwrap();
        assert!(hidden.contains("linker exited with 1"), "{hidden}");
        assert!(
            hidden.starts_with("… ") && hidden.ends_with(" …"),
            "{hidden}"
        );

        // Text its last lines show is not in the part left out.
        let store = self::store(vec![tool("log", &format!("{output}linker exited"))], false);
        let found = unhurried(
            &store,
            &request("linker exited", Start::Newest),
            ANSWER_BYTES,
        );
        let found = if found.matches.is_empty() {
            within(
                &store,
                "linker exited",
                Start::Before(found.next),
                ANSWER_BYTES,
            )
        } else {
            found
        };
        assert_eq!(found.matches[0].hidden, None);
    }

    #[test]
    fn a_growing_output_is_searched_only_where_it_grew() {
        let mut store = store(
            vec![
                text("before", "linker"),
                tool("log", &"a line\n".repeat(200_000)),
            ],
            false,
        );
        let grow = |store: &mut Store, offset: &mut usize, delta: &str| {
            store
                .apply(Event::OutputDelta {
                    id: "log".into(),
                    offset: *offset,
                    delta: delta.into(),
                })
                .unwrap();
            store.window().unwrap();
            *offset += delta.len();
        };
        let mut offset = "a line\n".len() * 200_000;

        // An answer toward the newest end stops as soon as any other does.
        let (mut from, mut answers) = (
            Start::After(Place {
                item: i64::MIN,
                ..Place::default()
            }),
            0,
        );
        let covered = loop {
            let found = within(&store, "exited with 1", from, PART_BYTES);
            answers += 1;
            assert!(found.matches.is_empty());
            if found.done {
                break found;
            }
            if found.next.inside.is_some() {
                assert_eq!(found.end, 1, "the output still has text to search");
            }
            from = Start::After(found.next);
        };
        assert!(answers > 5);
        assert_eq!((covered.start, covered.end), (1, 2));

        // What it gains is searched from just before its old end.
        grow(&mut store, &mut offset, "linker exi");
        let grown = within(
            &store,
            "exited with 1",
            Start::After(covered.newest.unwrap()),
            PART_BYTES,
        );
        assert!(grown.done, "one answer covers what was added");
        assert!(grown.matches.is_empty());
        grow(&mut store, &mut offset, "ted with 1\n");
        let found = within(
            &store,
            "exited with 1",
            Start::After(grown.newest.unwrap()),
            PART_BYTES,
        );
        assert!(found.done);
        assert_eq!(ids(&found), [("log", 1)]);
        assert_eq!(found.matches[0].hidden, None);

        // A match already found is found again from where it is.
        grow(&mut store, &mut offset, &"a line\n".repeat(100_000));
        let again = within(
            &store,
            "exited with 1",
            Start::After(found.newest.unwrap()),
            PART_BYTES,
        );
        assert!(again.done);
        assert_eq!(ids(&again), [("log", 1)]);
        assert!(again.matches[0].hidden.is_some(), "more lines came after");
        assert_eq!(again.newest, found.newest);
    }

    #[test]
    fn a_match_says_who_wrote_it_and_the_words_around_the_text() {
        let mut asked = text("asked", "Why does the **linker**\nrun out?");
        asked.role = Role::User;
        asked.at = Some(7);
        let output = format!(
            "{}needle in here{}",
            "x \n".repeat(80_000),
            " y".repeat(9_000)
        );
        let store = store(
            vec![
                asked,
                text("answered", "It links with too many jobs."),
                tool("step", &output),
            ],
            false,
        );
        let one = |query: &str| {
            let found = within(&store, query, Start::Newest, ANSWER_BYTES);
            assert!(!format!("{found:?}").contains(query), "a log never has it");
            let [found] = &found.matches[..] else {
                panic!("one match: {found:?}")
            };
            let passage = found.passage.clone().unwrap();
            let marked: Vec<_> = passage
                .marks
                .iter()
                .map(|mark| passage.text[mark.clone()].to_owned())
                .collect();
            assert_eq!(marked, [query]);
            (found.author.unwrap(), found.at, passage.text)
        };
        let words = "Why does the linker run out?".to_owned();
        assert_eq!(one("linker"), (Author::Person, Some(7), words));
        let words = "It links with too many jobs.".to_owned();
        assert_eq!(one("jobs"), (Author::Agent, None, words));
        // Both from its middle, however long it is.
        let (author, _, words) = one("needle");
        assert_eq!(author, Author::Output);
        assert!(words.starts_with("… x") && words.ends_with(" …"), "{words}");
        assert!(words.len() < 200);
        let words = "Build".to_owned();
        assert_eq!(one("Build"), (Author::Step, None, words));
    }

    #[test]
    fn several_words_are_found_wherever_an_item_holds_them() {
        let line = "a line\n".repeat(30_000);
        let store = store(
            vec![
                text("order", "The memory of the\n**linker**"),
                text("one", "only the linker"),
                // One word names the tool, and the other is deep in what it
                // printed.
                Item {
                    content: ItemContent::Tool {
                        name: "linker".into(),
                        input: String::new(),
                        output: format!("{line}memory\n{line}"),
                        status: ToolStatus::Succeeded,
                    },
                    ..text("named", "")
                },
                // Far enough apart that more than one answer looks for them,
                // and only the first is in the lines shown.
                tool("apart", &format!("linker\n{line}{line}memory\n{line}")),
            ],
            false,
        );
        let whole = within(&store, "linker memory", Start::Newest, ANSWER_BYTES);
        assert!(whole.words && whole.done);
        assert_eq!(ids(&whole), [("apart", 3), ("named", 2), ("order", 0)]);
        for found in &whole.matches[..2] {
            let hidden = found.hidden.as_deref().unwrap();
            assert!(hidden.contains("memory"), "the word not shown: {hidden}");
        }

        let (mut from, mut matches, mut kept) = (Start::Newest, Vec::new(), false);
        loop {
            let found = within(&store, "linker memory", from, 1);
            matches.extend(found.matches);
            if found.done {
                break;
            }
            kept |= found.next.inside.is_some() && found.next.seen != 0;
            from = Start::Before(found.next);
        }
        assert!(kept, "a pause keeps the words found before it");
        // The words around a match are read where the last answer looked, so
        // that they can be those around another of the words.
        let places = |matches: &[Match]| -> Vec<_> {
            let of = |found: &Match| (found.item.clone(), found.index, found.hidden.clone());
            matches.iter().map(of).collect()
        };
        assert_eq!(places(&matches), places(&whole.matches));
        for found in &matches {
            assert!(!found.passage.as_ref().unwrap().marks.is_empty());
        }

        // A passage, in quotes or from a window that asks for one, stands as
        // it is written.
        let quoted = within(&store, r#""the linker""#, Start::Newest, ANSWER_BYTES);
        assert_eq!(quoted.matches.len(), 0, "the quotes are part of it");
        let asked = within(
            &store,
            r#""the linker" memory"#,
            Start::Newest,
            ANSWER_BYTES,
        );
        assert!(asked.words && asked.done);
        assert_eq!(ids(&asked), [("order", 0)]);
        let phrase = Request {
            words: false,
            ..request("linker memory", Start::Newest)
        };
        let phrase = unhurried(&store, &phrase, ANSWER_BYTES);
        assert!(phrase.done && phrase.matches.is_empty() && !phrase.words);
    }

    #[test]
    fn appended_text_is_matched_across_its_chunks() {
        let mut store = store(vec![text("said", "find the nee")], false);
        store
            .apply(Event::TextDelta {
                id: "said".into(),
                role: Role::Assistant,
                thinking: false,
                delta: "dle here".into(),
            })
            .unwrap();
        store.window().unwrap();
        let found = unhurried(&store, &request("needle", Start::Newest), ANSWER_BYTES);
        assert_eq!(ids(&found), [("said", 0)]);
    }

    #[test]
    fn a_place_holds_while_items_are_added_at_either_end() {
        let mut store = store(vec![text("two", "word"), text("three", "word")], true);
        let first = within(&store, "word", Start::Newest, 1);
        assert_eq!(ids(&first), [("three", 1)]);
        store.window().unwrap();
        assert!(store.earlier_for_find(true, false) == Earlier::Loading);
        assert!(store.fill());
        store
            .apply(Event::History {
                items: vec![text("zero", "word"), text("one", "other")],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        store.apply(Event::Item(text("four", "word"))).unwrap();

        let rest = unhurried(
            &store,
            &Request {
                known: Some("two".into()),
                ..request("word", Start::Before(first.next))
            },
            ANSWER_BYTES,
        );
        assert_eq!(rest.known, Some(2), "the window last saw it at 0");
        assert_eq!(rest.start, 3, "two items arrived before the place");
        assert_eq!(ids(&rest), [("two", 2), ("zero", 0)]);
        let newer = unhurried(
            &store,
            &request("word", Start::After(first.next)),
            ANSWER_BYTES,
        );
        assert_eq!(ids(&newer), [("four", 4)]);
        assert_eq!(newer.start, 4);
        assert_eq!(store.earlier_for_find(true, false), Earlier::None);
    }

    /// Home and a long scroll come to the oldest cached item again and again.
    #[test]
    fn pages_are_read_on_for_a_reader_who_keeps_asking() {
        fn page(from: usize) -> Vec<Item> {
            (from..from + super::super::WINDOW_ITEMS)
                .map(|index| text(&format!("item-{index}"), "word"))
                .collect()
        }
        for answers_later in [false, true] {
            let mut store = store(page(9000), true);
            let mut next = 8000;
            let mut arrive = |store: &mut Store| {
                if answers_later {
                    store.apply(Event::HistoryLoading(true)).unwrap();
                }
                store
                    .apply(Event::History {
                        items: page(next),
                        has_earlier: true,
                        unfetched: None,
                    })
                    .unwrap();
                next -= 1000;
            };
            store.window().unwrap();
            assert_eq!(store.earlier().unwrap(), PageResult::AskProvider);
            arrive(&mut store);
            store.window().unwrap();
            assert!(!store.wants_fill(), "one page for one who asks once");

            store.seek(0).unwrap();
            store.window().unwrap();
            assert_eq!(store.earlier().unwrap(), PageResult::AskProvider);
            arrive(&mut store);
            assert_eq!(store.wants_fill(), !answers_later);
            if answers_later {
                continue;
            }
            // The next page needs nobody to look at the window, and what has
            // arrived since it was built is there for the reader.
            assert!(store.fill());
            arrive(&mut store);
            assert_eq!(store.earlier().unwrap(), PageResult::Cached);
            let shown = store.window().unwrap().items;
            assert!(shown.iter().any(|item| item.id.starts_with("item-7")));
            store.read_on_until = None;
            assert!(!store.wants_fill());
        }
    }

    /// A long Claude chat opened on its end is read whole before its first
    /// earlier page comes. The rest are at hand from then on.
    #[test]
    fn one_page_that_took_a_while_does_not_slow_the_others() {
        let page = |name: &str| Event::History {
            items: (0..super::super::WINDOW_ITEMS)
                .map(|index| text(&format!("{name}-{index}"), "word"))
                .collect(),
            has_earlier: true,
            unfetched: None,
        };
        let mut store = store(vec![text("newest", "word")], true);
        store.window().unwrap();
        store.read_on(LEASE);
        assert!(store.fill());
        store.apply(Event::HistoryLoading(true)).unwrap();
        store.apply(page("third")).unwrap();
        store.apply(Event::HistoryLoading(false)).unwrap();
        assert!(!store.wants_fill(), "shown before the next is asked for");
        store.window().unwrap();
        assert!(store.fill());
        store.apply(page("second")).unwrap();
        assert!(store.wants_fill(), "it was at hand");
        // One that has to be waited for is shown first again.
        assert!(store.fill());
        store.apply(Event::HistoryLoading(true)).unwrap();
        store.apply(page("first")).unwrap();
        store.apply(Event::HistoryLoading(false)).unwrap();
        assert!(!store.wants_fill());
    }

    /// An index says where an item is until an earlier page arrives, so none
    /// does between a reader's move and the window that answers it.
    #[test]
    fn a_reader_who_moves_is_shown_where_before_pages_are_read_on() {
        let items: Vec<_> = (0..super::super::WINDOW_ITEMS * 3)
            .map(|index| text(&format!("item-{index}"), "word"))
            .collect();
        let mut store = store(items, true);
        store.window().unwrap();
        assert_eq!(store.earlier_for_find(true, false), Earlier::Loading);
        assert!(store.wants_fill());

        store.seek(0).unwrap();
        assert!(!store.wants_fill());
        // The search asks again before the window is shown.
        assert_eq!(store.earlier_for_find(true, false), Earlier::Loading);
        assert!(!store.wants_fill());
        // A phone that reads its own place shows this reader nothing.
        store
            .newest_into(&mut crate::chat::Snapshot::default())
            .unwrap();
        assert!(!store.wants_fill());
        assert!(store.settles_until.is_none());
        let shown = store.window().unwrap();
        assert_eq!(shown.items[0].id, "item-0");
        assert_eq!(shown.history.before, 0);
        store.settles_until = Some(Instant::now() + LEASE);
        assert!(!store.wants_fill(), "the reader may have to correct it");
        store.settles_until = Some(Instant::now());
        assert!(store.wants_fill(), "the search goes on");

        // A reader who goes on from there has seen it.
        store.seek(0).unwrap();
        store.window().unwrap();
        for _ in 0..2 {
            assert_eq!(store.earlier().unwrap(), PageResult::AskProvider);
        }
        store
            .apply(Event::History {
                items: vec![text("before", "word")],
                has_earlier: true,
                unfetched: None,
            })
            .unwrap();
        assert!(store.wants_fill());
    }

    #[test]
    fn earlier_pages_are_read_only_while_a_search_asks() {
        let items: Vec<_> = (0..super::super::WINDOW_ITEMS * 2)
            .map(|index| text(&format!("item-{index}"), "word"))
            .collect();
        let mut store = store(items, true);
        store.window().unwrap();
        assert!(!store.wants_fill(), "a full window asks for nothing");
        assert_eq!(store.earlier_for_find(false, false), Earlier::NeedsResume);
        assert!(!store.wants_fill());
        assert_eq!(store.earlier_for_find(true, false), Earlier::Loading);
        assert!(store.fill());
        store.history_failed();
        assert_eq!(store.earlier_for_find(true, false), Earlier::Failed);
        assert_eq!(store.earlier_for_find(true, true), Earlier::Loading);
        assert!(store.wants_fill());
        // Nobody needs to look at the window between two pages.
        assert!(store.fill());
        store
            .apply(Event::History {
                items: vec![text("older", "word")],
                has_earlier: true,
                unfetched: None,
            })
            .unwrap();
        assert!(store.wants_fill());
        store.read_on_until = None;
        assert!(!store.wants_fill());
    }
}
