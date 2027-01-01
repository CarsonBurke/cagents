//! A reader far back in a conversation stays there while its background
//! service is replaced, while a chat they read from its saved page connects, or
//! while that page opens for one that lost its connection out of their sight.
//! So does one whose window was replaced as well, at the rows that it
//! [carried](super::carried_look).
//!
//! A new connection begins at the conversation's newest page, and Codex and
//! Claude hand older ones over a few at a time, so what the reader had on
//! screen isn't loaded any more. Their rows stay, under the new connection's
//! status, approvals and queue, until the window that holds their place has
//! loaded. The daemon is asked for that place a [`PAUSE`] apart, which also
//! has it fetch what comes before. Scrolling among the kept rows changes what
//! is asked for. Going to the end, sending or going anywhere else lets go of
//! them, and so does a place that can't be found: then the newest page shows,
//! and the composer says that it isn't where they were.
//! Going to a message of one's own that isn't among them waits for the place,
//! and goes on from there.
//!
//! This is for Codex and Claude. An agent spoken to over ACP has its items
//! counted anew when a conversation is read back, and Oh My Pi its notices, so
//! another one could be taken for the reader's.
//!
//! Claude's transcript names its messages and calls, so an ID says all there
//! is to know. What it doesn't name, as a notice of the connection that ended,
//! is found nowhere, and so is a message that is gone. The place is then the
//! nearest kept item that is left, once no more of the conversation can be
//! looked through.
//!
//! Older Codex threads number a turn's items anew when they are read back,
//! and what was cut off is gone, but the turn keeps its name. The place is
//! then the same words in that turn, or else its first row.
use super::*;
use chat::find::{Earlier, Found, Request, Side, Start};
use find_navigation::canonical;

/// How soon what isn't there yet is looked for again.
const PAUSE: Duration = Duration::from_millis(250);
/// How long the new connection may take to read its first page.
const OPENING: Duration = Duration::from_secs(30);
/// How long the search may go without coming any further.
const PATIENCE: Duration = Duration::from_secs(15);
/// How long it may go on at all, beyond [`OPENING`]. Nothing tells a turn that
/// has none of its words left from one that isn't loaded yet.
const LIMIT: Duration = Duration::from_secs(60);
/// How much of a line is looked for to find a turn by its words.
const LINE_BYTES: usize = 200;
/// What is said to those who end up at the newest messages without having gone
/// there.
const NOT_FOUND: &str = "Couldn't get back to where you were reading.";

/// What the daemon said about where the place is.
pub(super) type Answer = Result<Option<Box<Found>>, String>;

/// The rows being read when another connection took over.
pub(super) struct KeptPlace {
    /// As the daemon sent them, before a long message's parts are joined.
    page: Arc<Snapshot>,
    /// How many items came after them then, where that is known.
    pub(super) after: Option<u64>,
    /// Whether these were the conversation's newest when they were read.
    pub(super) reached_end: bool,
    /// Whether the reader was at their end, and so has no place to be brought
    /// back to. The rows stay only until the new connection has a page.
    from_end: bool,
    /// What the new connection read last, and that with these rows in it.
    shown: Option<(Arc<Snapshot>, Arc<Snapshot>)>,
    asked: Option<Sought>,
    /// Where the search goes on.
    from: Start,
    /// Where the place was last said to be.
    told: Option<Told>,
    /// The items the conversation turned out not to have.
    gone: HashSet<String>,
    /// The window was sent there, so the daemon holds it.
    held: bool,
    until: Instant,
    /// What `until` is never put off beyond.
    limit: Instant,
}

impl KeptPlace {
    fn new(page: Arc<Snapshot>, after: Option<u64>, reached_end: bool, from_end: bool) -> Self {
        let opens = Instant::now() + OPENING;
        Self {
            page,
            after,
            reached_end,
            from_end,
            shown: None,
            asked: None,
            from: Start::Newest,
            told: None,
            gone: HashSet::new(),
            held: false,
            until: opens,
            limit: opens + LIMIT,
        }
    }

    /// The search has come further, and may go on for as long again.
    fn has_come_further(&mut self, now: Instant) {
        self.until = (now + PATIENCE).min(self.limit);
    }

    /// The kept item to look for: the first of `seen` that may still be there,
    /// else the one nearest to them. What was delivered to the chat can be read
    /// back under another ID, so it comes after what else they saw.
    fn nearest_left(&self, seen: &[Seen]) -> Option<usize> {
        let left = |item: &chat::Item| !self.gone.contains(canonical(&item.id));
        let delivered = |item: &chat::Item| matches!(item.content, ItemContent::Delivery { .. });
        seen.iter()
            .map(|seen| seen.item)
            .find(|index| {
                let item = &self.page.items[*index];
                left(item) && !delivered(item)
            })
            .or_else(|| nearest(&self.page.items, seen.first()?.item, |_, item| left(item)))
    }
}

/// Whether a new connection hasn't read any of its conversation yet.
fn unread(read: &Snapshot) -> bool {
    read.items.is_empty()
        && (read.history_loading || !read.ready)
        && !read.exited
        && read.error.is_none()
}

/// Where in the conversation the daemon said the place is.
struct Told {
    index: u64,
    /// The item itself that is there, where the daemon has it. It is another
    /// one of the same turn otherwise.
    item: Option<String>,
}

/// What a step looks for.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Sought {
    item: String,
    turn: Option<String>,
    /// Some of the turn's words, or the item's ID where it has none. The
    /// daemon goes back through the conversation only for a text.
    words: String,
}

/// A row the reader sees, and the item of the kept page it draws.
struct Seen {
    row: String,
    /// How far below the viewport's top it is.
    at: f32,
    item: usize,
}

/// Where the reader's place is in a page that holds it.
struct Landing {
    item: usize,
    /// The kept item it was found by.
    kept: usize,
    at: f32,
    /// The row that keeps its place by itself, if the new page draws it.
    row: Option<String>,
}

/// The turn a Codex item belongs to, which its ID starts with.
fn turn_of(id: &str) -> Option<&str> {
    id.split_once('/')
        .map(|(turn, _)| turn)
        .filter(|turn| !turn.is_empty())
}

fn words(item: &chat::Item) -> Option<&str> {
    match &item.content {
        ItemContent::Text { text, .. } => Some(text),
        _ => None,
    }
}

/// Whether both say the same, whatever they are called.
fn alike(one: &chat::Item, other: &chat::Item) -> bool {
    one.role == other.role && words(one).is_some() && one.content == other.content
}

/// Whether `new` can be what `old` was. The same ID can name another item in
/// a turn that was numbered anew; a message can only have grown.
fn same_item(old: &chat::Item, new: &chat::Item) -> bool {
    if old.id != new.id {
        // Two parts of one message.
        return true;
    }
    old.role == new.role
        && std::mem::discriminant(&old.content) == std::mem::discriminant(&new.content)
        && words(old)
            .zip(words(new))
            .is_none_or(|(old, new)| old.starts_with(new) || new.starts_with(old))
}

/// The item nearest to `from` that `wanted` takes.
fn nearest(
    items: &[Arc<chat::Item>],
    from: usize,
    wanted: impl Fn(usize, &chat::Item) -> bool,
) -> Option<usize> {
    (0..items.len())
        .filter(|index| wanted(*index, &items[*index]))
        .min_by_key(|index| index.abs_diff(from))
}

/// How many items the conversation has after `page`, where that is known.
pub(super) fn later_items(page: &Snapshot) -> Option<u64> {
    (!page.has_later || page.history.after > 0).then_some(page.history.after)
}

/// How many items of `page` come after the one at `index`, or after the last
/// part of it.
pub(super) fn items_after(page: &Snapshot, index: usize) -> u64 {
    let items = page.items[index..].chunk_by(|one, next| canonical(&one.id) == canonical(&next.id));
    items.skip(1).count() as u64
}

/// The nearest item to `from` that belongs to a turn.
fn nearest_of_a_turn(items: &[Arc<chat::Item>], from: usize) -> Option<usize> {
    nearest(items, from, |_, item| turn_of(&item.id).is_some())
}

/// The longest line of a message, as it was written, cut to what is worth
/// looking for.
fn line_of(item: &chat::Item) -> Option<&str> {
    let line = words(item)?
        .lines()
        .map(str::trim)
        .max_by_key(|line| line.len())
        .filter(|line| !line.is_empty())?;
    let mut end = line.len().min(LINE_BYTES);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    Some(line[..end].trim_end())
}

/// Words that tell where `turn` is, from as near to `from` as there are any.
/// The turn's last item may have been cut off, and be gone when read back.
fn turn_words<'a>(items: &'a [Arc<chat::Item>], from: usize, turn: &str) -> Option<&'a str> {
    let of_turn = |item: &chat::Item| turn_of(&item.id) == Some(turn);
    let last = items.iter().rposition(|item| of_turn(item))?;
    let speaks = |item: &chat::Item| of_turn(item) && line_of(item).is_some();
    let index = nearest(items, from, |index, item| index != last && speaks(item))
        .or_else(|| nearest(items, from, |_, item| speaks(item)))?;
    line_of(&items[index])
}

impl Runtime {
    /// Whether an item's ID starts with its turn's, within which items can be
    /// numbered anew. Claude's IDs stay with what they name.
    fn numbers_items_by_turn(&self) -> bool {
        self.session.launch.provider == Provider::Codex
    }

    /// Whether `new`, under the ID of `old`, is what that was.
    pub(super) fn is_still(&self, old: &chat::Item, new: &chat::Item) -> bool {
        !self.numbers_items_by_turn() || same_item(old, new)
    }

    /// What is shown as the daemon sent it, before a long message's parts are
    /// joined.
    pub(super) fn page_as_sent(&self) -> Arc<Snapshot> {
        (self.logical_prose.raw()).unwrap_or_else(|| self.snapshot.clone())
    }

    /// Whether this pane shows rows that can be found again in a conversation
    /// that no longer has them loaded.
    fn shows_keepable_rows(&self) -> bool {
        matches!(
            self.session.launch.provider,
            Provider::Codex | Provider::Claude
        ) && self.is_visible()
            && !self.presentation_evicted
            && !self.retains_source_body()
    }

    /// Whether the reader is away from the end, at rows that can be found
    /// again in a conversation that no longer has them loaded.
    pub(super) fn may_keep_rows(&self) -> bool {
        self.shows_keepable_rows() && !self.scroll_memory.follows_end()
    }

    /// The rows to keep while the chat shown as `session` goes over to a new
    /// connection: those of a reader who is away from the end, or of any
    /// while that connection, which reads `new`, has nothing to show yet.
    pub(super) fn place_to_keep(&self, session: TerminalId, new: &Snapshot) -> Option<KeptPlace> {
        let page = self.page_as_sent();
        let from_end = self.scroll_memory.follows_end();
        let reads = self.shows_keepable_rows()
            && self.session.id == session
            && !page.items.is_empty()
            && (!from_end || unread(new));
        // Rows kept once already are shown as if more came after them.
        let reached_end =
            (self.kept_place.as_ref()).map_or(!page.has_later, |kept| kept.reached_end);
        let after = match &self.kept_place {
            Some(kept) => kept.after,
            None => later_items(&page),
        };
        reads.then(|| KeptPlace::new(page, after, reached_end, from_end))
    }

    /// Shows the `carried` rows, which the window's last process had, until the reader's
    /// place in it is loaded here. They are on the way to that place already.
    pub(super) fn keep_carried_place(&mut self, carried: carried_look::Carried) {
        if self.retains_source_body() {
            return;
        }
        self.kept_place = Some(KeptPlace::new(
            carried.page,
            carried.after,
            carried.reached_end,
            false,
        ));
        self.refresh();
        if self
            .kept_place
            .as_ref()
            .is_some_and(|kept| kept.shown.is_none())
        {
            self.drop_kept_place();
        }
    }

    /// Whether the kept rows are there for a reader still at their end.
    fn waits_at_end(&self) -> bool {
        self.kept_place.as_ref().is_some_and(|kept| kept.from_end)
            && self.scroll_memory.follows_end()
    }

    /// `read` as this shows it: with the kept rows, if it does.
    pub(super) fn with_kept_place<'a>(&'a self, read: &'a Arc<Snapshot>) -> &'a Arc<Snapshot> {
        self.kept_place
            .as_ref()
            .and_then(|kept| kept.shown.as_ref())
            .filter(|(from, _)| Arc::ptr_eq(from, read))
            .map_or(read, |(_, shown)| shown)
    }

    /// `read` with the kept rows in place of its own, until it holds the
    /// reader's place. Then it is `read` itself, with the row to bring them
    /// to and how far below the top, where no row they saw keeps their place.
    pub(super) fn over_kept_place(
        &mut self,
        read: Arc<Snapshot>,
    ) -> (Arc<Snapshot>, Option<(String, f32)>) {
        let Some(kept) = &self.kept_place else {
            return (read, None);
        };
        // A finished read of a long message installs again what was shown.
        if Arc::ptr_eq(&kept.page, &read) {
            return (read, None);
        }
        if let Some((from, shown)) = &kept.shown
            && (Arc::ptr_eq(from, &read) || Arc::ptr_eq(shown, &read))
        {
            return (shown.clone(), None);
        }
        let replaced = kept
            .page
            .session_id
            .as_ref()
            .zip(read.session_id.as_ref())
            .is_some_and(|(kept, read)| kept != read);
        if replaced || !self.presents() {
            self.drop_kept_place();
            return (read, None);
        }
        let at_end = self.waits_at_end();
        // A saved conversation is laid over what the pane knows of the chat,
        // such as that its agent was ready, so only what its reader said
        // tells whether that has read anything.
        let reader = self.saved_shown.as_ref().map_or(&read, |(from, _)| from);
        if at_end && !unread(reader) {
            self.drop_kept_place();
            return (read, None);
        }
        if let Some(landing) = self.place_in(&read) {
            if let Some(side) = self.own_message_side() {
                let from = self.passed_in(&read, &landing, side);
                self.look_for_own_message_from(&read.items[from].id);
            }
            let kept = self.kept_place.take();
            // They haven't seen what arrived while the chat changed hands.
            let went_on = kept.as_ref().is_some_and(|kept| {
                kept.after.is_some_and(|after| {
                    items_after(&read, landing.item) + view::later_history(&read)
                        > items_after(&kept.page, landing.kept) + after
                })
            });
            self.unseen_activity |= went_on && !self.parent_scroll().at_bottom();
            let sent = kept.is_some_and(|kept| kept.held);
            if !sent && !read.has_later {
                // The new daemon follows the newest items, whatever the last
                // one held for this reader, so it is told once more.
                self.window_held = false;
                self.defer_history_hold();
            }
            let drawn = self.logical_prose.project(read.clone());
            let holds = |id: &str| drawn.items.iter().any(|item| item.id == id);
            if landing.row.as_deref().is_some_and(holds) {
                return (read, None);
            }
            let id = read.items[landing.item].id.as_str();
            let row = drawn
                .items
                .iter()
                .find(|item| item.id == id)
                .or_else(|| {
                    let whole = canonical(id);
                    drawn.items.iter().find(|item| canonical(&item.id) == whole)
                })
                .map(|item| (item.id.clone(), landing.at.max(0.0)));
            return (read, row);
        }
        let mut shown = (*read).clone();
        shown.items.clone_from(&kept.page.items);
        let sources = &kept.page.text_copy_sources;
        shown.text_copy_sources.conversation_revision = sources.conversation_revision;
        shown
            .text_copy_sources
            .conversation
            .clone_from(&sources.conversation);
        shown.has_earlier = kept.page.has_earlier;
        shown.history = kept.page.history;
        // Even kept from the newest page, these rows are no longer the
        // conversation's end: that is where End and scrolling past them go.
        shown.has_later = !at_end || kept.page.has_later;
        let shown = Arc::new(shown);
        if let Some(kept) = &mut self.kept_place {
            kept.shown = Some((read, shown.clone()));
        }
        (shown, None)
    }

    /// The kept rows the reader sees, or the one nearest to them where they
    /// see only the space beside those.
    fn seen_of_kept(&self, page: &Snapshot) -> Vec<Seen> {
        let mut places: HashMap<&str, usize> = HashMap::new();
        for (index, item) in page.items.iter().enumerate() {
            places.entry(item.id.as_str()).or_insert(index);
            places.entry(canonical(&item.id)).or_insert(index);
        }
        let item = |row: &str| {
            (places.get(row))
                .or_else(|| places.get(canonical(row)))
                .copied()
        };
        let mut seen = Vec::new();
        if let Some(reading) = self.scroll_memory.reading(None) {
            for (row, at) in reading.rows() {
                if let Some(item) = item(row) {
                    seen.push(Seen {
                        row: row.to_owned(),
                        at,
                        item,
                    });
                }
            }
        }
        if seen.is_empty() {
            seen.extend(
                self.scroll_memory
                    .offsets()
                    .into_iter()
                    .filter_map(|(row, at)| {
                        let item = item(&row)?;
                        Some(Seen { row, at, item })
                    })
                    .min_by(|one, other| one.at.abs().total_cmp(&other.at.abs())),
            );
        }
        seen
    }

    /// Where `read` has the reader's place, once it does.
    fn place_in(&self, read: &Snapshot) -> Option<Landing> {
        let kept = self.kept_place.as_ref()?;
        let page = &kept.page;
        let seen = self.seen_of_kept(page);
        let mut places: HashMap<&str, usize> = HashMap::new();
        for (index, item) in read.items.iter().enumerate() {
            places.entry(item.id.as_str()).or_insert(index);
            places.entry(canonical(&item.id)).or_insert(index);
        }
        // Another item under the ID of a row further up would be taken for it.
        let mut mistaken = false;
        for seen in &seen {
            let old = &page.items[seen.item];
            let Some(&item) = places
                .get(old.id.as_str())
                .or_else(|| places.get(canonical(&old.id)))
            else {
                continue;
            };
            if self.is_still(old, &read.items[item]) {
                return Some(Landing {
                    item,
                    kept: seen.item,
                    at: seen.at,
                    row: (!mistaken).then(|| seen.row.clone()),
                });
            }
            mistaken = true;
        }

        let first = seen.first()?;
        if !self.numbers_items_by_turn() {
            // Another item stands in for the rows they saw only where the
            // daemon has it and doesn't have those.
            let nearest = kept.nearest_left(&seen)?;
            let sought = canonical(&page.items[nearest].id);
            let told = kept.told.as_ref()?.item.as_deref();
            let item = (told == Some(sought)).then(|| places.get(sought))?;
            return item.map(|item| Landing {
                item: *item,
                kept: nearest,
                at: first.at,
                row: None,
            });
        }
        // The daemon has the row itself, so this isn't the window it is in:
        // earlier messages arrived before the window moved. Only one that has
        // another item under its ID can't be waited for.
        let told = kept.told.as_ref();
        let sought = canonical(&page.items[first.item].id);
        if !mistaken && told.is_some_and(|told| told.item.as_deref() == Some(sought)) {
            return None;
        }
        let known = nearest_of_a_turn(&page.items, first.item)?;
        let old = &page.items[known];
        let turn = turn_of(&old.id)?;
        let of_turn = |item: &chat::Item| turn_of(&item.id) == Some(turn);
        let start = read.items.iter().position(|item| of_turn(item))?;
        let end = read.items.iter().rposition(|item| of_turn(item))?;
        // The window was sent to it, or shows what comes before and after it.
        let sent = told
            .and_then(|told| Self::window_row(read, told.index))
            .is_some_and(|row| of_turn(&read.items[row]));
        let begins = start > 0 || (!read.has_earlier && read.history.earlier() == 0);
        let ends = end + 1 < read.items.len() || !read.has_later;
        if !sent && !(begins && ends && !read.history_loading) {
            return None;
        }
        let before = page.items[..known]
            .iter()
            .filter(|item| of_turn(item) && alike(old, item))
            .count();
        let twins: Vec<usize> = (start..=end)
            .filter(|index| of_turn(&read.items[*index]) && alike(old, &read.items[*index]))
            .collect();
        let item = twins.get(before).or(twins.last()).copied().unwrap_or(start);
        Some(Landing {
            item,
            kept: known,
            at: first.at,
            row: None,
        })
    }

    /// The item of `read` that a message of the reader's own is looked for
    /// from on `side`. None is left there among the kept rows, so for a later
    /// one that is the last row they see: the first can come before a message
    /// they are at already.
    fn passed_in(&self, read: &Snapshot, landing: &Landing, side: Side) -> usize {
        let kept = self.kept_place.as_ref().filter(|_| side == Side::Later);
        kept.and_then(|kept| {
            let seen = self.seen_of_kept(&kept.page);
            seen.iter().rev().find_map(|seen| {
                let old = &kept.page.items[seen.item];
                (read.items.iter()).rposition(|item| {
                    canonical(&item.id) == canonical(&old.id) && self.is_still(old, item)
                })
            })
        })
        .unwrap_or(landing.item)
    }

    /// What to look for, from where the reader is in the kept rows now.
    fn sought_place(&self) -> Option<Sought> {
        let kept = self.kept_place.as_ref()?;
        let page = &kept.page;
        let seen = self.seen_of_kept(page);
        let first = if self.numbers_items_by_turn() {
            seen.first()?.item
        } else {
            kept.nearest_left(&seen)?
        };
        let item = canonical(&page.items[first].id).to_owned();
        let turn = (self.numbers_items_by_turn())
            .then(|| nearest_of_a_turn(&page.items, first))
            .flatten()
            .and_then(|known| turn_of(&page.items[known].id));
        let words = turn
            .and_then(|turn| turn_words(&page.items, first, turn))
            .unwrap_or(&item)
            .to_owned();
        Some(Sought {
            turn: turn.map(str::to_owned),
            words,
            item,
        })
    }

    /// Has the search go on to the next nearest item, as the conversation
    /// doesn't have the one that was asked for. Says whether there is one. A
    /// Codex item's turn was looked for with it, so none is nearer.
    fn passes_over_missing(&mut self) -> bool {
        if self.numbers_items_by_turn() {
            return false;
        }
        let Some(kept) = &mut self.kept_place else {
            return false;
        };
        let Some(asked) = &kept.asked else {
            return false;
        };
        kept.gone.insert(asked.item.clone());
        self.sought_place().is_some()
    }

    /// Forgets the kept rows, which stay until the next page is installed.
    pub(super) fn drop_kept_place(&mut self) {
        if self.kept_place.take().is_some_and(|kept| !kept.held) {
            // Only the last daemon was told to hold a window.
            self.window_held = false;
        }
    }

    /// Shows what the new connection has read in place of the kept rows.
    pub(super) fn let_go_of_kept_place(&mut self) {
        // At their end, nothing newer has been read that could show instead.
        if self.kept_place.is_some() && !self.waits_at_end() {
            self.drop_kept_place();
            self.refresh();
        }
    }

    /// Says that the reader isn't where they were. Anything the composer says
    /// already comes first.
    fn say_kept_place_is_gone(&mut self) {
        if self.selected_subagent.is_none() && self.composer_note().is_none() {
            self.note_attempt(NOT_FOUND);
        }
    }

    /// The window couldn't be moved to the place. The reader goes to the
    /// newest messages, as nothing else is loaded.
    pub(super) fn kept_place_refused(&mut self) {
        self.let_go_of_kept_place();
        self.stay_from_own_message();
        self.window_held = false;
        self.scroll_memory.request_edge(None, scroll::Edge::Latest);
        self.say_kept_place_is_gone();
    }
}

impl Cagents {
    /// The next step toward the place `target`'s reader kept, with the
    /// daemon's `answer` where it was asked for one.
    pub(super) fn seek_kept_place(
        &mut self,
        target: Target,
        answer: Option<Answer>,
    ) -> Task<Message> {
        let starting = self.chat_start_pending(target.card);
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let at_end = runtime.waits_at_end();
        let reaches = runtime.reaches_history();
        let Some(kept) = &mut runtime.kept_place else {
            return self.resume_history_navigation(target);
        };
        // The next connection takes the place over.
        if !reaches {
            return Task::none();
        }
        let now = Instant::now();
        if at_end {
            // What the connection reads takes these rows' place by itself.
            if now < kept.until {
                return Self::await_kept_place(target);
            }
            runtime.drop_kept_place();
            runtime.refresh();
            return self.resume_history_navigation(target);
        }
        let read = kept.shown.as_ref().map(|(read, _)| read.clone());
        let Some(answer) = answer else {
            if now >= kept.until {
                return self.kept_place_is_gone(target);
            }
            // Until it has read a page, a daemon can't tell that there are
            // earlier ones. From then on it is asked while it loads them, as
            // it goes on only for someone who does.
            let readable = kept.asked.is_some()
                || read.is_some_and(|read| !read.items.is_empty() && !read.history_loading);
            // Nor while the window is on its way there: each ask has the
            // daemon load on.
            let moving = kept.told.is_some() && !runtime.commands.is_idle();
            return if starting || !readable || moving {
                Self::await_kept_place(target)
            } else {
                self.ask_for_kept_place(target)
            };
        };
        let found = match answer {
            Ok(Some(found)) => *found,
            // A daemon that predates the search can't say.
            Ok(None) => return self.kept_place_is_gone(target),
            Err(error) => {
                tracing::debug!(%error, "the place being read could not be looked for");
                return Self::await_kept_place(target);
            }
        };
        let turn = kept.asked.as_ref().and_then(|asked| asked.turn.as_deref());
        let index = found.known.or_else(|| {
            let of_turn = |id: &str| turn.is_some() && turn_of(id) == turn;
            found
                .matches
                .iter()
                .find(|found| of_turn(&found.item))
                .map(|found| found.index)
        });
        let Some(index) = index else {
            let on = Start::Before(found.next);
            if kept.from != on {
                kept.from = on;
                kept.has_come_further(now);
            }
            if now >= kept.until {
                return self.kept_place_is_gone(target);
            }
            return match found.earlier {
                _ if !found.done => self.ask_for_kept_place(target),
                Earlier::Loading => Self::await_kept_place(target),
                // What couldn't be loaded may still hold it.
                Earlier::None if runtime.passes_over_missing() => self.ask_for_kept_place(target),
                Earlier::None | Earlier::Failed | Earlier::NeedsResume => {
                    self.kept_place_is_gone(target)
                }
            };
        };
        let item = (found.known)
            .and(kept.asked.as_ref())
            .map(|asked| asked.item.clone());
        // Being told again where it is brings nobody closer.
        if kept.told.replace(Told { index, item }).is_none() {
            kept.has_come_further(now);
        }
        if read.is_some_and(|read| Runtime::window_row(&read, index).is_some()) {
            // The page there is may do, now that the place is known.
            kept.shown = None;
            runtime.refresh();
            if runtime.kept_place.is_none() {
                return self.resume_history_navigation(target);
            }
        }
        if starting || !runtime.commands.is_idle() || runtime.queued.is_some() {
            return Self::await_kept_place(target);
        }
        // Earlier messages may still be loading, as asking has them do. Those
        // that arrive first move the place, which is then asked for again.
        let sent = self.enqueue_chat_command(
            target,
            Command::Seek { index },
            Carrying::Nothing,
            None,
            LatestReader::Follow,
        );
        if sent.is_some()
            && let Some(kept) = self
                .chat_runtime_mut(target)
                .and_then(|runtime| runtime.kept_place.as_mut())
        {
            kept.held = true;
        }
        Task::batch([
            sent.unwrap_or_else(Task::none),
            Self::await_kept_place(target),
        ])
    }

    /// Asks the daemon where the place is, off the UI thread.
    fn ask_for_kept_place(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let Some(sought) = runtime.sought_place() else {
            return self.kept_place_is_gone(target);
        };
        let Some(handle) = runtime.reader().cloned() else {
            return Task::none();
        };
        let Some(kept) = &mut runtime.kept_place else {
            return Task::none();
        };
        let first = kept.asked.is_none();
        if first {
            kept.has_come_further(Instant::now());
        }
        // An item is known by its ID wherever the search has come to. Only a
        // turn's words have to be looked for from the start.
        if (kept.asked.as_ref())
            .is_none_or(|asked| sought.turn.is_some() && asked.words != sought.words)
        {
            kept.from = Start::Newest;
        }
        let request = Request {
            chat: handle.id(),
            query: sought.words.clone(),
            from: kept.from,
            directory: String::new(),
            home: None,
            retry: first,
            known: Some(sought.item.clone()),
            words: false,
            message: None,
        };
        kept.asked = Some(sought);
        let until = kept.until;
        cosmic::task::future(async move {
            let answer = tokio::task::spawn_blocking(move || {
                handle.find_within(&request, until.saturating_duration_since(Instant::now()))
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()))
            .map(|found| found.map(Box::new));
            action(Action::SeekKeptPlace(target, Some(answer)))
        })
    }

    pub(super) fn await_kept_place(target: Target) -> Task<Message> {
        cosmic::task::future(async move {
            tokio::time::sleep(PAUSE).await;
            action(Action::SeekKeptPlace(target, None))
        })
    }

    /// The place can't be found, so the newest messages are shown.
    fn kept_place_is_gone(&mut self, target: Target) -> Task<Message> {
        let shown = self.follow_sent_message(target);
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.say_kept_place_is_gone();
        }
        shown
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        KNOWN_THREAD, answer_start, chat_runtime, chat_runtime_attempt, fixture_handle,
        history_app_for, presentation_text, publish, republish, scrolled, settle,
    };
    use super::*;
    use crate::workspace_widget::WorkspaceViewportEvent;
    use chat::find::Match;

    /// A line only this item has.
    fn body(turn: u64, item: &str) -> String {
        format!("What {item} of turn {turn} says")
    }

    /// Four items to a turn, as Codex names them.
    fn id(index: u64) -> String {
        format!("turn-{}/item-{index}", index / 4)
    }

    /// An item by the ID of its message, as Claude names them.
    fn message(index: u64) -> String {
        format!("msg_{index}:0")
    }

    fn named(range: std::ops::Range<u64>, name: fn(u64) -> String) -> Vec<Arc<chat::Item>> {
        range
            .map(|index| presentation_text(&name(index), &body(index / 4, &index.to_string())))
            .collect()
    }

    fn items(range: std::ops::Range<u64>) -> Vec<Arc<chat::Item>> {
        named(range, id)
    }

    fn show(snapshot: &mut Snapshot, before: u64, items: Vec<Arc<chat::Item>>) {
        snapshot.has_earlier = true;
        snapshot.has_later = false;
        snapshot.history_loading = false;
        snapshot.history.before = before;
        snapshot.items = items;
    }

    /// An open chat holding items 200 to 327, read at 205 and 206.
    fn reading() -> (Cagents, CardId) {
        reading_with(Provider::Codex, id)
    }

    fn reading_with(provider: Provider, name: fn(u64) -> String) -> (Cagents, CardId) {
        let (mut app, card, target, handle) = history_app_for(provider);
        // No pane is on screen until the window has a size.
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Resized(1_600.0),
        }));
        assert_eq!(
            app.workspace.visibility(card),
            Some(VisibilityClass::Visible)
        );
        publish(&mut app, target, &handle, |snapshot| {
            show(snapshot, 200, named(200..328, name));
        });
        read_at(&app, card, &[&name(205), &name(206)]);
        (app, card)
    }

    fn read_at(app: &Cagents, card: CardId, rows: &[&str]) {
        chat_runtime(app, card)
            .scroll_memory
            .save_window(None, rows);
    }

    /// Another daemon takes the chat over, and has read what `edit` makes.
    fn reconnect(
        app: &mut Cagents,
        card: CardId,
        edit: impl FnOnce(&mut Snapshot),
    ) -> (Target, Arc<ClientHandle>) {
        let target = chat_runtime(app, card).target;
        app.chat_runtime_mut(target).unwrap().set_disconnected(true);
        let session = chat_runtime(app, card).session.clone();
        drop(app.start_chat(card, session, chat::Intent::Restore, None, false));
        let target = chat_runtime_attempt(app, card);
        let handle = fixture_handle(app, card, Some(KNOWN_THREAD));
        republish(&handle, edit);
        answer_start(app, target, Ok(handle.clone()));
        (target, handle)
    }

    /// [`reading`], over a new connection that has read items 500 to 519.
    fn reconnected() -> (Cagents, CardId, Target, Arc<ClientHandle>) {
        let (mut app, card) = reading();
        let (target, handle) = reconnect(&mut app, card, |snapshot| {
            show(snapshot, 0, items(500..520));
        });
        assert!(keeps(&app, card));
        (app, card, target, handle)
    }

    /// [`reconnected`] for a Claude chat.
    fn claude_reconnected() -> (Cagents, CardId, Target, Arc<ClientHandle>) {
        let (mut app, card) = reading_with(Provider::Claude, message);
        let (target, handle) = reconnect(&mut app, card, |snapshot| {
            show(snapshot, 0, named(500..520, message));
        });
        assert!(keeps(&app, card));
        (app, card, target, handle)
    }

    fn keeps(app: &Cagents, card: CardId) -> bool {
        chat_runtime(app, card).kept_place.is_some()
    }

    fn note(app: &Cagents, card: CardId) -> Option<&str> {
        chat_runtime(app, card).composer_note()
    }

    fn first_row(app: &Cagents, card: CardId) -> &str {
        &chat_runtime(app, card).snapshot.items[0].id
    }

    fn asked(app: &Cagents, card: CardId) -> Option<&Sought> {
        chat_runtime(app, card).kept_place.as_ref()?.asked.as_ref()
    }

    fn step(app: &mut Cagents, target: Target, answer: Option<Answer>) {
        drop(app.handle_chat_ui(Action::SeekKeptPlace(target, answer)));
    }

    fn found(known: Option<u64>, earlier: Earlier) -> Found {
        Found {
            matches: Vec::new(),
            start: 0,
            end: 0,
            next: chat::find::Place::default(),
            known,
            newest: None,
            since: None,
            done: true,
            earlier,
            words: false,
        }
    }

    fn answer(known: Option<u64>, earlier: Earlier) -> Option<Answer> {
        Some(Ok(Some(Box::new(found(known, earlier)))))
    }

    /// The rows scrolled down as far as they go.
    fn at_the_end() -> view::Scroll {
        view::Scroll::new(600.0, 1000.0, 400.0)
    }

    fn seeks(app: &Cagents, card: CardId, index: u64) -> bool {
        (chat_runtime(app, card).commands).repeats(&Command::Seek { index })
    }

    /// The row the reader is brought to, as nothing they saw is left.
    fn brought_to(app: &Cagents, card: CardId, row: &str) -> bool {
        chat_runtime(app, card).scroll_memory.goes_to(row)
    }

    #[test]
    fn a_reconnected_codex_reader_keeps_their_rows_until_the_place_is_loaded() {
        let (mut app, card, target, handle) = reconnected();
        assert_eq!(first_row(&app, card), id(200));
        assert!(!chat_runtime(&app, card).can_page());
        assert_eq!(
            chat_runtime(&app, card).paging(),
            Some(view::Page::Earlier),
            "what comes before is on its way"
        );

        step(&mut app, target, None);
        assert_eq!(asked(&app, card).unwrap().item, id(205));
        step(&mut app, target, answer(None, Earlier::Loading));
        assert!(keeps(&app, card));
        assert!(chat_runtime(&app, card).commands.is_idle());

        step(&mut app, target, answer(Some(205), Earlier::None));
        assert!(seeks(&app, card, 205));
        assert_eq!(first_row(&app, card), id(200));
        settle(&mut app, card, Ok(()));

        publish(&mut app, target, &handle, |snapshot| {
            show(snapshot, 150, items(150..278));
            snapshot.has_later = true;
        });
        let runtime = chat_runtime(&app, card);
        assert!(runtime.kept_place.is_none());
        assert_eq!(first_row(&app, card), id(150));
        assert!(runtime.window_held && runtime.can_page());
        assert_eq!(runtime.paging(), None);
        assert_eq!(
            runtime.scroll_memory.reading_rows(None),
            std::collections::HashSet::from([id(205), id(206)]),
            "their own rows hold the place"
        );
        assert!(!brought_to(&app, card, &id(205)));
    }

    #[test]
    fn a_place_is_not_looked_for_before_the_new_connection_has_read_a_page() {
        let (mut app, card) = reading();
        let (target, handle) = reconnect(&mut app, card, |snapshot| {
            snapshot.history_loading = true;
        });
        step(&mut app, target, None);
        assert!(keeps(&app, card) && asked(&app, card).is_none());
        assert_eq!(first_row(&app, card), id(200));

        publish(&mut app, target, &handle, |snapshot| {
            show(snapshot, 0, items(500..520));
        });
        step(&mut app, target, None);
        assert_eq!(asked(&app, card).unwrap().item, id(205));

        // From then on it is, as the daemon loads only for one who asks.
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.history_loading = true;
        });
        read_at(&app, card, &[&id(210)]);
        step(&mut app, target, None);
        assert_eq!(asked(&app, card).unwrap().item, id(210));
    }

    #[test]
    fn scrolling_in_kept_rows_moves_the_place_that_is_sought() {
        let (mut app, card, target, _handle) = reconnected();
        step(&mut app, target, None);
        read_at(&app, card, &[&id(240)]);
        step(&mut app, target, None);
        let sought = asked(&app, card).unwrap();
        assert_eq!(sought.item, id(240));
        assert_eq!(sought.words, body(60, "240"));
        assert!(chat_runtime(&app, card).commands.is_idle());
    }

    /// Asking for the place is what has history load, so its loading is no
    /// reason to wait. A command on its way is.
    #[test]
    fn a_kept_place_waits_for_a_busy_chat() {
        let (mut app, card, target, handle) = reconnected();
        step(&mut app, target, None);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.history_loading = true;
        });
        step(&mut app, target, answer(Some(205), Earlier::Loading));
        assert!(seeks(&app, card, 205));

        read_at(&app, card, &[&id(225)]);
        step(&mut app, target, None);
        let sought = &asked(&app, card).unwrap().item;
        assert_eq!(*sought, id(205), "the window is on its way");
        step(&mut app, target, answer(Some(225), Earlier::Loading));
        assert!(!seeks(&app, card, 225));
        settle(&mut app, card, Ok(()));
        step(&mut app, target, answer(Some(225), Earlier::Loading));
        assert!(seeks(&app, card, 225), "it goes where they are now");
    }

    #[test]
    fn scrolling_past_the_newest_kept_rows_goes_to_the_newest() {
        let (mut app, card, target, _handle) = reconnected();
        for direction in [None, Some(view::Page::Earlier)] {
            scrolled(&mut app, target, at_the_end(), direction);
            assert!(keeps(&app, card), "nobody went further down");
        }
        scrolled(&mut app, target, at_the_end(), Some(view::Page::Newer));
        assert!(!keeps(&app, card));
        assert_eq!(first_row(&app, card), id(500));
    }

    #[test]
    fn scrolling_past_kept_rows_that_others_followed_stays_there() {
        let (mut app, card) = reading();
        let runtime = chat_runtime(&app, card);
        let (target, handle) = (runtime.target, runtime.handle().unwrap().clone());
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.has_later = true;
        });
        read_at(&app, card, &[&id(205), &id(206)]);
        // Rows kept once more are still not the conversation's newest.
        for newest in [500, 510] {
            let (target, _handle) = reconnect(&mut app, card, |snapshot| {
                show(snapshot, 0, items(newest..newest + 20));
            });
            for direction in [None, Some(view::Page::Newer)] {
                scrolled(&mut app, target, at_the_end(), direction);
                assert!(keeps(&app, card));
                assert_eq!(first_row(&app, card), id(200));
            }
            step(&mut app, target, None);
            assert!(asked(&app, card).is_some(), "the search goes on");
        }
    }

    #[test]
    fn rows_kept_twice_still_lead_to_the_newest() {
        let (mut app, card, _, _handle) = reconnected();
        let (target, _handle) = reconnect(&mut app, card, |snapshot| {
            show(snapshot, 0, items(510..530));
        });
        assert!(keeps(&app, card));
        scrolled(&mut app, target, at_the_end(), Some(view::Page::Newer));
        assert!(!keeps(&app, card));
        assert_eq!(first_row(&app, card), id(510));
    }

    /// None of the kept rows are the person's own.
    #[test]
    fn going_to_ones_own_message_waits_for_the_place() {
        for (side, from) in [(Side::Earlier, 205), (Side::Later, 206)] {
            let (mut app, card, target, handle) = reconnected();
            drop(app.go_to_own_message(target, side));
            assert!(keeps(&app, card));
            assert_eq!(first_row(&app, card), id(200));
            assert!(chat_runtime(&app, card).commands.is_idle());

            step(&mut app, target, answer(Some(205), Earlier::None));
            settle(&mut app, card, Ok(()));
            publish(&mut app, target, &handle, |snapshot| {
                show(snapshot, 180, items(180..308));
                snapshot.has_later = true;
            });
            let runtime = chat_runtime(&app, card);
            assert!(runtime.kept_place.is_none());
            assert_eq!(runtime.own_message_side(), Some(side));
            assert_eq!(runtime.own_message.as_ref().unwrap().known, id(from));
        }
    }

    /// The new daemon counts fewer items before it than the kept rows say, so
    /// asking for it by their count would take the reader somewhere else.
    #[test]
    fn a_message_among_kept_rows_is_not_asked_for_by_its_old_index() {
        let asks = |snapshot: &mut Snapshot, row: usize| {
            snapshot.items[row] = Arc::new(chat::Item {
                role: chat::Role::User,
                ..(*presentation_text(&id(202), "Why is it slow?")).clone()
            });
        };
        let (mut app, card) = reading();
        let runtime = chat_runtime(&app, card);
        let (target, handle) = (runtime.target, runtime.handle().unwrap().clone());
        publish(&mut app, target, &handle, |snapshot| asks(snapshot, 2));
        read_at(&app, card, &[&id(205), &id(206)]);
        let (target, handle) = reconnect(&mut app, card, |snapshot| {
            show(snapshot, 0, items(500..520));
        });
        step(&mut app, target, answer(Some(105), Earlier::None));
        assert!(seeks(&app, card, 105));

        let goes_there = |app: &Cagents| {
            (chat_runtime(app, card).scroll_memory.bound_for())
                .is_some_and(|rows| rows.contains_key(&id(202)))
        };
        drop(app.go_to_own_message(target, Side::Earlier));
        assert!(keeps(&app, card) && goes_there(&app));
        assert_eq!(chat_runtime(&app, card).deferred_page, None);

        settle(&mut app, card, Ok(()));
        publish(&mut app, target, &handle, |snapshot| {
            show(snapshot, 50, items(150..278));
            snapshot.has_later = true;
            asks(snapshot, 52);
        });
        assert!(!keeps(&app, card) && goes_there(&app));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.deferred_page, None);
        assert!(runtime.commands.is_idle());
    }

    #[test]
    fn going_elsewhere_ends_the_wait_for_ones_own_message() {
        let (mut app, card, target, _handle) = reconnected();
        drop(app.go_to_own_message(target, Side::Earlier));
        step(&mut app, target, answer(None, Earlier::None));
        assert!(!keeps(&app, card));
        assert_eq!(chat_runtime(&app, card).own_message_side(), None);
    }

    /// Over ACP, and in Oh My Pi, an item's ID can name another one after a
    /// restart.
    #[test]
    fn a_chat_that_counts_its_items_anew_keeps_no_rows() {
        for provider in [Provider::Antigravity, Provider::Muse, Provider::Omp] {
            let (mut app, card) = reading_with(provider, id);
            reconnect(&mut app, card, |snapshot| {
                show(snapshot, 0, items(500..520));
            });
            assert!(!keeps(&app, card), "{provider:?}");
            assert_eq!(first_row(&app, card), id(500), "{provider:?}");
        }
    }

    #[test]
    fn a_reconnected_claude_reader_keeps_their_rows_until_the_place_is_loaded() {
        let (mut app, card, target, handle) = claude_reconnected();
        step(&mut app, target, None);
        let sought = asked(&app, card).unwrap();
        assert_eq!(sought.item, message(205));
        assert_eq!(sought.turn, None, "nothing is read into its ID");
        step(&mut app, target, answer(None, Earlier::Loading));
        assert_eq!(first_row(&app, card), message(200));

        step(&mut app, target, answer(Some(205), Earlier::Loading));
        assert!(seeks(&app, card, 205));
        settle(&mut app, card, Ok(()));
        publish(&mut app, target, &handle, |snapshot| {
            show(snapshot, 150, named(150..278, message));
            snapshot.has_later = true;
        });
        assert!(!keeps(&app, card));
        assert_eq!(first_row(&app, card), message(150));
        assert_eq!(
            chat_runtime(&app, card).scroll_memory.reading_rows(None),
            HashSet::from([message(205), message(206)]),
            "their own rows hold the place"
        );
        assert_eq!(note(&app, card), None);
    }

    /// Claude's ID names the same message, whatever has become of its words.
    #[test]
    fn a_claude_message_that_reads_otherwise_is_still_the_place() {
        let (mut app, card) = reading_with(Provider::Claude, message);
        read_at(&app, card, &[&message(205)]);
        reconnect(&mut app, card, |snapshot| {
            let mut read = named(190..240, message);
            read[15] = presentation_text(&message(205), "Said otherwise");
            show(snapshot, 190, read);
        });
        assert!(!keeps(&app, card));
        assert!(!brought_to(&app, card, &message(205)));
    }

    /// Claude's process had ended, so the conversation goes on in a new chat
    /// that takes the place of the one they read.
    #[test]
    fn a_claude_chat_that_goes_on_under_a_new_id_keeps_the_place() {
        let (mut app, card) = reading_with(Provider::Claude, message);
        let mut source = chat_runtime(&app, card).session.clone();
        source.launch.session_id = Some(KNOWN_THREAD.into());
        source.native_continuity = chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        app.card_state_mut(card).unwrap().kind = CardKind::Chat(source.clone());
        let target = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.session = source.clone();
        runtime.set_disconnected(true);
        drop(app.start_chat(card, source.clone(), chat::Intent::Restore, None, false));
        // The store has the new chat already.
        let Some(Phase::Starting(attempt)) = app.chat_ui.phases.get_mut(&card) else {
            panic!("the chat is starting");
        };
        attempt.resume_committed = true;
        let target = attempt.target;

        let mut successor = source.clone();
        successor.id = TerminalId::new();
        let mut read = Snapshot {
            ready: true,
            session_id: successor.launch.session_id.clone(),
            native_continuity: successor.native_continuity.clone(),
            ..Snapshot::default()
        };
        show(&mut read, 0, named(500..520, message));
        let handle = ClientHandle::fixture_resumed(source, successor.clone(), read);
        answer_start(&mut app, target, Ok(Arc::new(handle)));

        assert_eq!(chat_runtime(&app, card).session.id, successor.id);
        assert!(keeps(&app, card));
        assert_eq!(first_row(&app, card), message(200));
        step(&mut app, target, None);
        assert_eq!(asked(&app, card).unwrap().item, message(205));
    }

    /// A message that couldn't be loaded isn't gone, so nothing stands in for
    /// it unsaid.
    #[test]
    fn a_claude_message_that_could_not_be_loaded_is_not_passed_over() {
        for earlier in [Earlier::Failed, Earlier::NeedsResume] {
            let (mut app, card, target, _handle) = claude_reconnected();
            step(&mut app, target, None);
            step(&mut app, target, answer(None, earlier));
            assert!(!keeps(&app, card));
            assert_eq!(note(&app, card), Some(NOT_FOUND));
        }
    }

    /// What was delivered to a chat can have another ID when it is read back.
    #[test]
    fn a_claude_place_is_looked_for_by_a_message_before_a_delivery() {
        let (mut app, card) = reading_with(Provider::Claude, message);
        let target = chat_runtime(&app, card).target;
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        publish(&mut app, target, &handle, |snapshot| {
            let item = Arc::make_mut(&mut snapshot.items[5]);
            item.content = ItemContent::Delivery {
                kind: chat::DeliveryKind::Notice,
                from: String::new(),
                sender: String::new(),
                summary: "The build finished".into(),
                body: String::new(),
            };
        });
        read_at(&app, card, &[&message(205), &message(206)]);
        let (target, _handle) = reconnect(&mut app, card, |snapshot| {
            show(snapshot, 0, named(500..520, message));
        });
        step(&mut app, target, None);
        assert_eq!(asked(&app, card).unwrap().item, message(206));
    }

    /// The nearest message that is left stands in for one that is gone, but
    /// not before the whole conversation was looked through.
    #[test]
    fn a_claude_message_that_is_gone_gives_way_to_the_nearest_left() {
        let (mut app, card, target, handle) = claude_reconnected();
        read_at(&app, card, &[&message(205)]);
        step(&mut app, target, None);
        step(&mut app, target, answer(None, Earlier::Loading));
        assert_eq!(asked(&app, card).unwrap().item, message(205));
        for next in [204, 206] {
            step(&mut app, target, answer(None, Earlier::None));
            assert_eq!(asked(&app, card).unwrap().item, message(next));
        }
        step(&mut app, target, answer(Some(204), Earlier::None));
        assert!(seeks(&app, card, 204));
        settle(&mut app, card, Ok(()));

        publish(&mut app, target, &handle, |snapshot| {
            let mut read = named(150..204, message);
            read.extend(named(206..240, message));
            show(snapshot, 150, read);
            snapshot.has_later = true;
        });
        assert!(!keeps(&app, card));
        assert!(brought_to(&app, card, &message(206)));
        assert_eq!(note(&app, card), None);
    }

    #[test]
    fn a_claude_chat_that_has_none_of_the_kept_rows_shows_the_newest_page() {
        let (mut app, card, target, _handle) = claude_reconnected();
        step(&mut app, target, None);
        for _ in 200..328 {
            assert!(keeps(&app, card));
            step(&mut app, target, answer(None, Earlier::None));
        }
        assert!(!keeps(&app, card));
        assert_eq!(first_row(&app, card), message(500));
        assert_eq!(note(&app, card), Some(NOT_FOUND));
    }

    #[test]
    fn going_to_the_end_or_sending_lets_go_of_kept_rows() {
        type Goes = fn(&mut Cagents, Target) -> Task<Message>;
        let ways: [Goes; 3] = [
            |app, target| app.handle_chat_ui(Action::Latest(target)),
            |app, target| app.follow_sent_message(target),
            |app, target| app.go_to_edge(target, scroll::Edge::Start),
        ];
        for goes in ways {
            let (mut app, card, target, _handle) = reconnected();
            step(&mut app, target, None);
            drop(goes(&mut app, target));
            assert!(!keeps(&app, card));
            assert_eq!(first_row(&app, card), id(500));
            step(&mut app, target, answer(Some(205), Earlier::None));
            assert!(!seeks(&app, card, 205), "a late answer moves nobody");
            step(&mut app, target, None);
            assert_eq!(note(&app, card), None, "they went there themselves");
        }
    }

    #[test]
    fn a_place_that_is_gone_shows_the_newest_page() {
        for earlier in [Earlier::None, Earlier::Failed, Earlier::NeedsResume] {
            let (mut app, card, target, _handle) = reconnected();
            app.chat_runtime_mut(target).unwrap().window_held = true;
            step(&mut app, target, answer(None, earlier));
            let runtime = chat_runtime(&app, card);
            assert!(!keeps(&app, card) && !runtime.window_held);
            assert_eq!(first_row(&app, card), id(500));
            assert_eq!(runtime.scroll_memory.edge(None), Some(scroll::Edge::Latest));
            assert_eq!(note(&app, card), Some(NOT_FOUND));
        }
    }

    #[test]
    fn a_reconnect_that_still_holds_the_rows_keeps_nothing_back() {
        let (mut app, card) = reading();
        reconnect(&mut app, card, |snapshot| {
            show(snapshot, 190, items(190..318));
        });
        assert!(!keeps(&app, card));
        assert_eq!(first_row(&app, card), id(190));
        assert!(!brought_to(&app, card, &id(205)));
    }

    #[test]
    fn a_reader_at_the_end_keeps_nothing() {
        let (mut app, card) = reading();
        chat_runtime(&app, card)
            .scroll_memory
            .request_edge(None, scroll::Edge::Latest);
        reconnect(&mut app, card, |snapshot| {
            show(snapshot, 0, items(500..520));
        });
        assert!(!keeps(&app, card));
        assert_eq!(first_row(&app, card), id(500));
    }

    #[test]
    fn approvals_arrive_while_rows_are_kept() {
        let (mut app, card, target, handle) = reconnected();
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.busy = true;
            snapshot.requests = vec![chat::Request {
                kind: chat::RequestKind::Approval,
                id: "approval".into(),
                title: "Allow this call?".into(),
                description: String::new(),
                fields: vec![],
                actions: vec![],
                subject: None,
            }];
        });
        let runtime = chat_runtime(&app, card);
        assert!(runtime.snapshot.busy);
        assert_eq!(runtime.snapshot.requests[0].id, "approval");
        assert_eq!(first_row(&app, card), id(200));
    }

    /// A finished read of a long message installs what was shown once more.
    #[test]
    fn installing_kept_rows_again_neither_ends_nor_repeats_them() {
        let (mut app, card, target, _handle) = reconnected();
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert!(runtime.shows_publication());
        let shown = runtime.logical_prose.raw().unwrap();
        let clock = runtime.source_clock;
        runtime.install_snapshot(shown.clone(), clock);
        assert!(Arc::ptr_eq(&runtime.logical_prose.raw().unwrap(), &shown));
        assert!(keeps(&app, card));
    }

    #[test]
    fn a_second_reconnect_goes_on_keeping_the_rows() {
        let (mut app, card, first, _handle) = reconnected();
        step(&mut app, first, None);
        let (target, _handle) = reconnect(&mut app, card, |snapshot| {
            show(snapshot, 0, items(510..530));
        });
        assert_eq!(first_row(&app, card), id(200));
        step(&mut app, first, answer(None, Earlier::None));
        assert!(keeps(&app, card), "the old connection has no say");
        step(&mut app, target, answer(Some(205), Earlier::None));
        assert!(seeks(&app, card, 205));
    }

    #[test]
    fn a_hidden_chat_keeps_no_rows() {
        let (mut app, card, target, _handle) = reconnected();
        app.chat_runtime_mut(target).unwrap().show(false);
        assert!(!keeps(&app, card));
        app.chat_runtime_mut(target).unwrap().show(true);
        let shown = &chat_runtime(&app, card).snapshot.items;
        assert!(shown.iter().all(|item| item.id != id(205)));
    }

    #[test]
    fn a_window_that_cannot_move_to_the_place_shows_the_newest_page() {
        let (mut app, card, target, _handle) = reconnected();
        step(&mut app, target, answer(Some(205), Earlier::None));
        settle(&mut app, card, Err("No such place".into()));
        let runtime = chat_runtime(&app, card);
        assert!(!keeps(&app, card) && !runtime.window_held);
        assert_eq!(runtime.error, None, "nobody asked for it");
        assert_eq!(note(&app, card), Some(NOT_FOUND));
        assert_eq!(first_row(&app, card), id(500));
    }

    #[test]
    fn a_place_is_not_looked_for_for_ever() {
        let (mut app, card, target, _handle) = reconnected();
        step(&mut app, target, None);
        let late = Instant::now();
        let kept = |app: &mut Cagents| {
            let runtime = app.chat_runtime_mut(target).unwrap();
            runtime.kept_place.as_mut().unwrap().until = late;
        };
        // Coming further gives it more time.
        kept(&mut app);
        step(&mut app, target, answer(None, Earlier::Loading));
        step(&mut app, target, None);
        assert!(keeps(&app, card));
        // The same answer again doesn't.
        kept(&mut app);
        step(&mut app, target, answer(None, Earlier::Loading));
        step(&mut app, target, None);
        assert!(!keeps(&app, card));
    }

    /// Being told where the place is, time and again, brings nobody there.
    #[test]
    fn a_place_that_never_loads_is_given_up() {
        let (mut app, card, target, _handle) = reconnected();
        step(&mut app, target, answer(Some(205), Earlier::Loading));
        settle(&mut app, card, Ok(()));
        let late = Instant::now();
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.kept_place.as_mut().unwrap().until = late;
        step(&mut app, target, answer(Some(225), Earlier::Loading));
        settle(&mut app, card, Ok(()));
        step(&mut app, target, None);
        assert!(!keeps(&app, card));
        assert_eq!(first_row(&app, card), id(500));
        assert_eq!(note(&app, card), Some(NOT_FOUND));
    }

    /// Why something else didn't happen isn't lost to it.
    #[test]
    fn a_place_that_is_gone_leaves_what_was_said_before() {
        let (mut app, card, target, _handle) = reconnected();
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.note_attempt("The file is too large.");
        step(&mut app, target, answer(None, Earlier::None));
        assert!(!keeps(&app, card));
        assert_eq!(note(&app, card), Some("The file is too large."));
    }

    #[test]
    fn a_place_that_is_gone_leaves_the_warning_of_a_draft_that_may_have_arrived() {
        let (mut app, card, target, _handle) = reconnected();
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.replace_draft(text_editor::Content::with_text("push it"));
        runtime.note_may_have_arrived(true);
        let warning = note(&app, card).map(str::to_owned);
        assert!(warning.is_some());
        step(&mut app, target, answer(None, Earlier::None));
        assert!(!keeps(&app, card));
        assert_eq!(note(&app, card), warning.as_deref());
    }

    /// Earlier messages that arrived before the window moved put other items
    /// at the index it was sent to.
    #[test]
    fn a_window_short_of_the_row_is_not_taken_for_its_place() {
        let (mut app, card, target, handle) = reconnected();
        step(&mut app, target, None);
        step(&mut app, target, answer(Some(205), Earlier::Loading));
        settle(&mut app, card, Ok(()));
        let short = |snapshot: &mut Snapshot| {
            let mut read = items(190..205);
            read.extend((0..20).map(|index| {
                let id = format!("turn-51/more-{index}");
                presentation_text(&id, &format!("Step {index}"))
            }));
            show(snapshot, 185, read);
            snapshot.has_later = true;
        };
        publish(&mut app, target, &handle, short);
        assert!(keeps(&app, card));
        assert_eq!(first_row(&app, card), id(200));

        step(&mut app, target, None);
        step(&mut app, target, answer(Some(225), Earlier::Loading));
        assert!(seeks(&app, card, 225));
    }

    /// Another turn is at the index that the turn's own words were found at.
    #[test]
    fn a_window_that_holds_another_turn_there_is_not_the_place() {
        let (mut app, card, target, handle) = reconnected();
        step(&mut app, target, None);
        let mut twin = found(None, Earlier::Loading);
        twin.matches = vec![Match {
            item: "turn-51/item-2".into(),
            index: 180,
            ..Match::default()
        }];
        step(&mut app, target, Some(Ok(Some(Box::new(twin)))));
        settle(&mut app, card, Ok(()));
        publish(&mut app, target, &handle, |snapshot| {
            let mut read = items(150..200);
            read.push(presentation_text("turn-51/item-1", "Something else"));
            show(snapshot, 150, read);
            snapshot.has_later = true;
        });
        assert!(keeps(&app, card));
        assert_eq!(first_row(&app, card), id(200));
    }

    /// A turn that has none of its words left is never found.
    #[test]
    fn a_search_that_comes_further_ends_at_its_limit() {
        let (mut app, card, target, _handle) = reconnected();
        step(&mut app, target, None);
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.kept_place.as_mut().unwrap().limit = Instant::now();
        step(&mut app, target, answer(None, Earlier::Loading));
        assert!(!keeps(&app, card));
        assert_eq!(first_row(&app, card), id(500));
    }

    /// Codex numbered the turn anew, so its words tell where it is.
    #[test]
    fn a_renumbered_turn_is_found_by_its_words() {
        let (mut app, card, target, handle) = reconnected();
        step(&mut app, target, None);
        let sought = asked(&app, card).unwrap();
        assert_eq!(sought.turn.as_deref(), Some("turn-51"));
        assert_eq!(sought.words, body(51, "205"));

        let mut twin = found(None, Earlier::None);
        twin.matches = [("turn-9/item-1", 36), ("turn-51/item-2", 180)]
            .map(|(item, index)| Match {
                item: item.into(),
                index,
                ..Match::default()
            })
            .into();
        step(&mut app, target, Some(Ok(Some(Box::new(twin)))));
        assert!(seeks(&app, card, 180));
        settle(&mut app, card, Ok(()));

        publish(&mut app, target, &handle, |snapshot| {
            let mut read = items(150..170);
            read.push(presentation_text("turn-51/item-1", "Something else"));
            read.push(presentation_text("turn-51/item-2", &body(51, "205")));
            read.extend(items(208..240));
            show(snapshot, 159, read);
            snapshot.has_later = true;
        });
        assert!(!keeps(&app, card));
        assert!(brought_to(&app, card, "turn-51/item-2"));
    }

    /// What was cut off is gone when its turn is read back.
    #[test]
    fn a_row_gone_from_its_turn_gives_way_to_the_turns_first() {
        let (mut app, card) = reading();
        reconnect(&mut app, card, |snapshot| {
            let mut read = items(190..205);
            read.extend(items(208..240));
            show(snapshot, 0, read);
        });
        assert!(!keeps(&app, card), "the turn is loaded, so none is sought");
        assert!(brought_to(&app, card, &id(204)));
    }

    /// An ID that names something else now isn't the reader's row.
    #[test]
    fn a_reused_id_is_not_taken_for_the_row() {
        let (mut app, card) = reading();
        read_at(&app, card, &[&id(205)]);
        reconnect(&mut app, card, |snapshot| {
            let mut read = items(190..204);
            read.push(presentation_text(&id(205), "Something else"));
            read.push(presentation_text("turn-51/item-7", &body(51, "205")));
            read.extend(items(208..240));
            show(snapshot, 0, read);
        });
        assert!(!keeps(&app, card));
        assert!(brought_to(&app, card, "turn-51/item-7"));
    }

    #[test]
    fn a_turn_is_known_by_what_its_items_are_called() {
        assert_eq!(turn_of("turn-1/item-2"), Some("turn-1"));
        assert_eq!(turn_of("notice"), None);
        assert_eq!(turn_of("/item"), None);
        let long = format!("short\n  {}\n", "é".repeat(LINE_BYTES));
        let item = presentation_text("turn-1/item-2", &long);
        let line = line_of(&item).unwrap();
        assert_eq!(line, "é".repeat(LINE_BYTES / 2));
        assert_eq!(line_of(&presentation_text("turn-1/item-3", " \n")), None);
    }
}
