//! One logical answer, parsed as one Markdown document.
//!
//! The transcript store presents a long message as parts of at most
//! [`chat::TRANSCRIPT_PART_BYTES`]. Parsed one at a time, a code fence, table,
//! list or emphasis that crosses a cut breaks, and a link reference defined in
//! a later part is lost. Before presentation the parts a window holds are
//! joined back into the message they came from. When the window holds only
//! some of them, the complete message is read through the same cache-only
//! source reads that Copy uses, and shown once it is whole; until then the
//! parts that are present are joined as they are. A message larger than a
//! whole window is never read whole: the loaded text is divided at paragraph
//! separators so its interior rows can be reused when the window slides.
use super::*;
use std::sync::Weak;

mod page;
use page::Page;
pub(super) use page::{FenceContext, FenceRewrite, PrefixScan};
mod references;
pub(super) use references::ReferenceRows;

/// The largest message read whole. Every message presented costs the view
/// work for each of its blocks on every frame; the store's window bounds that
/// work, so a message read whole may add at most another window's worth.
const READ_BYTES: usize = chat::TRANSCRIPT_WINDOW_BYTES;
/// Complete messages kept for windows that show only part of them, across the
/// application: the larger of two at a window's edges can still be read while
/// the other stays resident.
const HYDRATED_BYTES: usize = 2 * READ_BYTES;
/// Reads that fail are retried after a growing delay, then left alone until
/// the message is rewritten or its pane is shown again.
const ATTEMPTS: u32 = 3;

fn hydrated_budget() -> Arc<tokio::sync::Semaphore> {
    application_capacity!(HYDRATED_BYTES)
}

/// Complete reads for presentation run one at a time across the application,
/// so they never take the slots Copy needs.
fn read_slots() -> Arc<tokio::sync::Semaphore> {
    application_capacity!(1)
}

/// The identity a complete read is valid for. An append keeps it, so a read
/// made before an append still supplies the prefix.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Key {
    cache: uuid::Uuid,
    token: u64,
    revision: u64,
}
impl Key {
    fn of(source: &chat::TextCopySource) -> Option<Self> {
        (source.scope == chat::TextCopyScope::Conversation).then_some(Self {
            cache: source.cache,
            token: source.token,
            revision: source.revision,
        })
    }
}

/// A complete message, charged to the application's budget while held.
struct Hydrated {
    text: Arc<str>,
    _budget: tokio::sync::OwnedSemaphorePermit,
}

/// The bytes of one message that a presented text item holds. Within one
/// [`Key`] the source only grows by appending: the store bumps the revision on
/// any change it has not verified as an append, and publishes each item with
/// its source. Nothing here checks the text again, so an item holding a longer
/// range from the same start extends one holding a shorter range on the
/// strength of that store rule alone.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Span {
    item: String,
    key: Key,
    start: usize,
    end: usize,
    fence: Option<FenceContext>,
}

struct Merged {
    parts: Vec<usize>,
    hydrated: usize,
    item: Arc<chat::Item>,
}

/// Presentation context for a row starting inside a fenced block. Its source
/// remains the verbatim byte slice, including when copied or extended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Fence {
    marker: u8,
    length: usize,
    indent: u8,
    language: [u8; 32],
    language_len: u8,
}

impl Fence {
    fn write_opener(self, text: &mut String) {
        text.extend(std::iter::repeat_n(' ', self.indent as usize));
        text.extend(std::iter::repeat_n(char::from(self.marker), self.length));
        if let Ok(language) = std::str::from_utf8(&self.language[..self.language_len as usize]) {
            text.push_str(language);
        }
        text.push('\n');
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Seam {
    Paragraph,
    Forced,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ProseStart {
    #[default]
    Markdown,
    Fence(FenceContext),
    Literal,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MissingPrefix {
    Reading,
    Unavailable,
}

/// Geometry and parser context owned by the presented snapshot, including
/// while its raw parts and preparation caches are evicted.
#[derive(Clone, Default)]
pub(super) struct Layout {
    pub(super) middle: Option<usize>,
    pub(super) continuations: HashMap<usize, Seam>,
    pub(super) fences: HashMap<usize, FenceContext>,
    pub(super) missing_prefix: HashMap<usize, MissingPrefix>,
    pub(super) references: HashMap<usize, Arc<ReferenceRows>>,
}

struct PrefixRequest {
    source: chat::TextCopySource,
    attempt: u32,
    parts: Arc<[Arc<chat::Item>]>,
}

#[derive(Default)]
pub(super) struct State {
    hydrated: HashMap<Key, Hydrated>,
    failures: HashMap<Key, u32>,
    request: Option<(chat::TextCopySource, u32)>,
    prefix_request: Option<PrefixRequest>,
    prefix_failures: HashMap<(Key, usize), u32>,
    merged: HashMap<String, Merged>,
    page: Page,
    reference_rows: HashMap<Key, Arc<ReferenceRows>>,
    layout: Arc<Layout>,
    /// Spans of presented items that are still alive, by item address.
    spans: HashMap<usize, (Weak<chat::Item>, Span)>,
    /// The last publication projected, the state it was projected under, and
    /// the result: an unchanged publication keeps its exact presented Arc.
    last: Option<(Arc<Snapshot>, u64, Arc<Snapshot>)>,
    epoch: u64,
}

/// A run of adjacent parts of one message that a window presents.
struct Run<'a> {
    item: &'a str,
    start: usize,
    end: usize,
    parts: std::ops::Range<usize>,
}

fn text(item: &chat::Item) -> Option<(&str, bool, chat::Phase)> {
    match &item.content {
        ItemContent::Text {
            text,
            thinking,
            phase,
        } => Some((text, *thinking, *phase)),
        _ => None,
    }
}

fn text_part(id: &str, bytes: usize) -> Option<chat::TranscriptPart<'_>> {
    let part = chat::TranscriptPart::parse(id)?;
    let [(start, end), second] = part.fields;
    (part.layout == "text" && end - start == bytes && second == (0, 0)).then_some(part)
}

/// A later part names its message and offset in its ID. The first row keeps
/// the provider's ID, which may itself look like a later part.
fn place<'a>(
    items: &'a [Arc<chat::Item>],
    sources: Option<&[Option<chat::TextCopySource>]>,
    index: usize,
) -> Option<(&'a str, usize, usize)> {
    let item = &items[index];
    let (body, ..) = text(item)?;
    let first = (item.id.as_str(), 0, 0);
    let Some(part) = text_part(&item.id, body.len()) else {
        return Some(first);
    };
    // Part one names the provider's full ID and starts after the first
    // row's bytes. Shared copy authority rules out another message's row.
    if let Some(sources) = sources
        && let Some(next) = items.get(index + 1)
        && let Some(key) = sources[index].as_ref().and_then(Key::of)
        && sources[index + 1].as_ref().and_then(Key::of).as_ref() == Some(&key)
        && continues(item, next, &item.id, 0, body.len())
    {
        return Some(first);
    }
    Some((part.item, part.index, part.fields[0].0))
}

/// The part that `next` claims to be must continue `previous` exactly: same
/// item, the next position, the next bytes, and the same text kind.
fn continues(
    previous: &chat::Item,
    next: &chat::Item,
    item: &str,
    position: usize,
    end: usize,
) -> bool {
    let (Some((_, thinking, phase)), Some((body, next_thinking, next_phase))) =
        (text(previous), text(next))
    else {
        return false;
    };
    thinking == next_thinking
        && phase == next_phase
        && previous.role == next.role
        && text_part(&next.id, body.len()).is_some_and(|part| {
            part.item == item && part.index - 1 == position && part.fields[0].0 == end
        })
}

/// `sources` is `None` when the publication's sources do not align with its
/// items; then only the IDs vouch for a run.
fn run_at<'a>(
    items: &'a [Arc<chat::Item>],
    index: usize,
    sources: Option<&'a [Option<chat::TextCopySource>]>,
) -> Option<Run<'a>> {
    let source_at = |index: usize| sources.and_then(|sources| sources.get(index)?.as_ref());
    let first = &items[index];
    let (item, mut position, start) = place(items, sources, index)?;
    let (body, ..) = text(first)?;
    let source = source_at(index);
    let key = source.and_then(Key::of);
    let mut end = start + body.len();
    let mut next = index + 1;
    // Every real part of a message carries that message's source.
    while let Some(candidate) = items.get(next)
        && continues(&items[next - 1], candidate, item, position, end)
        && (sources.is_none() || source_at(next).and_then(Key::of) == key)
    {
        end += text(candidate).map_or(0, |(body, ..)| body.len());
        position += 1;
        next += 1;
    }
    // A source that does not reach the bytes the parts claim is not theirs.
    if source.is_some_and(|source| (source.bytes as usize) < end) {
        return None;
    }
    // A lone first part shows its own whole message unless its source says
    // the message continues past the window.
    // A single later part is only worth presenting differently once the
    // whole message can be read.
    let cut = next - index > 1
        || source.is_some_and(|source| {
            start > 0
                || (source.bytes as usize > end && body.len() + 4 > chat::TRANSCRIPT_PART_BYTES)
        });
    cut.then_some(Run {
        item,
        start,
        end,
        parts: index..next,
    })
}

impl State {
    fn record(&mut self, item: &Arc<chat::Item>, span: Span) {
        self.spans
            .entry(Arc::as_ptr(item) as usize)
            .or_insert_with(|| (Arc::downgrade(item), span));
    }

    fn span(&self, item: &Arc<chat::Item>) -> Option<&Span> {
        let (weak, span) = self.spans.get(&(Arc::as_ptr(item) as usize))?;
        // A live item at this address is the one recorded there.
        (std::ptr::eq(weak.as_ptr(), Arc::as_ptr(item)) && weak.strong_count() > 0).then_some(span)
    }

    /// Whether `current` presents the same bytes of the same message as
    /// `previous` and possibly more after them. A joined message is a new
    /// item on every publication, so the client's wire lineage cannot vouch
    /// for it; the source's own append-only revision does.
    pub(super) fn proves(&self, previous: &Arc<chat::Item>, current: &Arc<chat::Item>) -> bool {
        match (self.span(previous), self.span(current)) {
            (Some(old), Some(new)) => {
                old.item == new.item
                    && old.key == new.key
                    && old.start == new.start
                    && old.end <= new.end
                    && old.fence == new.fence
            }
            _ => false,
        }
    }

    /// Whether `current` reaches at least as far into the same revision of
    /// the same message as `previous`. It may start elsewhere, so it is not an
    /// append, but everything `previous` shows is still true of the message:
    /// it can stay on screen while `current` is prepared.
    pub(super) fn supersedes(&self, previous: &Arc<chat::Item>, current: &Arc<chat::Item>) -> bool {
        match (self.span(previous), self.span(current)) {
            (Some(old), Some(new)) => {
                old.item == new.item
                    && old.key == new.key
                    && old.end <= new.end
                    && old.fence == new.fence
            }
            _ => false,
        }
    }

    /// What `raw` was presented as, while it is the last publication
    /// projected and no read has finished since.
    pub(super) fn projected(&self, raw: &Arc<Snapshot>) -> Option<&Arc<Snapshot>> {
        self.last
            .as_ref()
            .filter(|(previous, epoch, _)| Arc::ptr_eq(previous, raw) && *epoch == self.epoch)
            .map(|(.., projected)| projected)
    }

    /// Whether projecting `raw` again would give what it already gave.
    pub(super) fn has_projected(&self, raw: &Arc<Snapshot>) -> bool {
        self.projected(raw).is_some()
    }

    /// Presents `raw` with each message's parts joined. Returns `raw` itself
    /// when no message in it is cut.
    pub(super) fn project(&mut self, raw: Arc<Snapshot>) -> Arc<Snapshot> {
        if let Some(projected) = self.projected(&raw) {
            return projected.clone();
        }
        let sources = &raw.text_copy_sources.conversation;
        let aligned = sources.len() == raw.items.len();
        let aligned_sources = aligned.then_some(sources.as_slice());
        let mut items = Vec::with_capacity(raw.items.len());
        let mut projected_sources = Vec::with_capacity(sources.len());
        let mut merged = HashMap::new();
        let mut page = Page::default();
        let mut reference_rows = HashMap::new();
        let mut prefix_request = None;
        let mut prefix_failures = HashMap::new();
        let mut wanted = Vec::new();
        let mut needed = HashSet::new();
        let mut spans = Vec::new();
        let mut changed = false;
        let raw_middle = raw.items.len() / 2;
        let mut layout = Layout::default();
        let mut index = 0;
        while index < raw.items.len() {
            let source = aligned_sources.and_then(|sources| sources[index].as_ref());
            let key = source.and_then(Key::of);
            let run = run_at(&raw.items, index, aligned_sources);
            let hydrated = run.as_ref().map(|run| {
                let complete =
                    source.is_none_or(|source| run.start == 0 && source.bytes as usize <= run.end);
                let readable =
                    !complete && source.is_some_and(|source| source.bytes as usize <= READ_BYTES);
                // A complete read supplies everything up to its own length;
                // parts the window holds beyond it are a later append.
                let stored = readable
                    .then(|| key.as_ref().and_then(|key| self.hydrated.get(key)))
                    .flatten()
                    .map(|hydrated| hydrated.text.clone());
                let hydrated = stored.clone().filter(|text| text.len() >= run.start);
                if readable && let (Some(source), Some(key)) = (source, &key) {
                    // While a message streams, the window slides forward past
                    // what the last read covers. Read it again once the window
                    // has moved half its length, so a fresh read arrives
                    // before the stored one stops reaching the window.
                    let slack = (run.end - run.start) / 2;
                    if stored.is_none_or(|text| text.len() < run.start + slack) {
                        wanted.push(source.clone());
                    }
                    needed.insert(key.clone());
                }
                // A message whose reads have all failed will not be read
                // whole either, until it is rewritten or shown again.
                let exhausted = key
                    .as_ref()
                    .and_then(|key| self.failures.get(key))
                    .is_some_and(|failed| *failed >= ATTEMPTS);
                (hydrated, readable && !exhausted)
            });
            if let Some(run) = &run
                && (run.start > 0
                    || source.is_some_and(|source| source.bytes as usize > READ_BYTES))
                && run.end - run.start <= preparation::SOURCE_BYTES
                && matches!(&hydrated, Some((None, false)))
            {
                let raw_parts = &raw.items[run.parts.clone()];
                let missing_prefix = run.start != 0 && !self.page.knows(key.as_ref(), run.start);
                let prefix = source
                    .filter(|_| missing_prefix)
                    .map(|source| chat::TextCopySource {
                        bytes: run.start as u64,
                        ..source.clone()
                    });
                let mut awaiting_prefix = false;
                if let (Some(prefix), Some(key)) = (prefix, &key) {
                    let attempts = self
                        .prefix_failures
                        .get(&(key.clone(), run.start))
                        .copied()
                        .unwrap_or_default();
                    if attempts != 0 {
                        prefix_failures.insert((key.clone(), run.start), attempts);
                    }
                    if attempts < ATTEMPTS {
                        awaiting_prefix = true;
                        prefix_request.get_or_insert_with(|| PrefixRequest {
                            source: prefix,
                            attempt: attempts,
                            parts: Arc::from(raw_parts),
                        });
                    }
                }
                let first_row = items.len();
                let mut reference_candidates = Vec::new();
                let mut at = run.start;
                for (
                    offset,
                    page::Row {
                        last,
                        item,
                        fence,
                        seam,
                        references,
                    },
                ) in page
                    .rows(&mut self.page, raw_parts, key.as_ref(), run.start)
                    .into_iter()
                    .enumerate()
                {
                    if index + last >= raw_middle {
                        layout.middle.get_or_insert(items.len());
                    }
                    if let Some(seam) = seam {
                        layout.continuations.insert(items.len(), seam);
                    }
                    if let Some(fence) = fence {
                        layout.fences.insert(items.len(), fence);
                    }
                    if missing_prefix {
                        layout.missing_prefix.insert(
                            items.len(),
                            if awaiting_prefix {
                                MissingPrefix::Reading
                            } else {
                                MissingPrefix::Unavailable
                            },
                        );
                    }
                    // A growing row resolves its own definitions. Publish its
                    // definitions to other rows once the row stops changing.
                    if references
                        && !(raw.busy && !raw.has_later && index + last == raw.items.len() - 1)
                    {
                        reference_candidates.push((item.clone(), fence));
                    }
                    let end = at + text(&item).expect("a page holds only text").0.len();
                    if let Some(key) = &key {
                        spans.push((
                            item.clone(),
                            Span {
                                item: run.item.to_owned(),
                                key: key.clone(),
                                start: at,
                                end,
                                fence,
                            },
                        ));
                    }
                    changed |= raw_parts
                        .get(offset)
                        .is_none_or(|part| !Arc::ptr_eq(part, &item));
                    items.push(item);
                    if aligned {
                        projected_sources.push(source.cloned());
                    }
                    at = end;
                }
                if items.len() > first_row + 1
                    && let Some(references) = ReferenceRows::reuse(
                        reference_candidates,
                        key.as_ref().and_then(|key| self.reference_rows.get(key)),
                    )
                {
                    layout
                        .references
                        .extend((first_row..items.len()).map(|index| (index, references.clone())));
                    if let Some(key) = key {
                        reference_rows.insert(key, references);
                    }
                }
                index = run.parts.end;
                continue;
            }
            let mut unjoined = index + 1;
            // A whole row must fit preparation and appear only once.
            let run = run.zip(hydrated).filter(|(run, (hydrated, readable))| {
                if run.start > 0 && hydrated.is_none() && !readable {
                    unjoined = run.parts.end;
                    return false;
                }
                let joined = hydrated
                    .as_ref()
                    .map_or(run.end - run.start, |text| text.len().max(run.end));
                let fits = joined <= preparation::SOURCE_BYTES;
                if !fits && let Some(key) = &key {
                    // A read this message has outgrown is never used again.
                    needed.remove(key);
                }
                let joins = fits && !merged.contains_key(run.item);
                if !joins {
                    unjoined = run.parts.end;
                }
                joins
            });
            let Some((run, (hydrated, _))) = run else {
                for (offset, item) in raw.items[index..unjoined].iter().enumerate() {
                    if index + offset >= raw_middle {
                        layout.middle.get_or_insert(items.len());
                    }
                    let key = aligned_sources
                        .and_then(|sources| sources[index + offset].as_ref())
                        .and_then(Key::of);
                    if let (Some(key), Some((message, _, start))) =
                        (key, place(&raw.items, aligned_sources, index + offset))
                    {
                        let end = start + text(item).map_or(0, |(body, ..)| body.len());
                        spans.push((
                            item.clone(),
                            Span {
                                item: message.to_owned(),
                                key,
                                start,
                                end,
                                fence: None,
                            },
                        ));
                    }
                    items.push(item.clone());
                    if aligned {
                        projected_sources.push(sources[index + offset].clone());
                    }
                }
                index = unjoined;
                continue;
            };
            let parts = &raw.items[run.parts.clone()];
            let pointers: Vec<usize> = parts
                .iter()
                .map(|part| Arc::as_ptr(part) as usize)
                .collect();
            let hydrated_len = hydrated.as_ref().map_or(0, |text| text.len());
            let item = match self.merged.remove(run.item) {
                Some(previous)
                    if previous.parts == pointers && previous.hydrated == hydrated_len =>
                {
                    previous.item
                }
                _ => {
                    let mut body = String::new();
                    let mut from = run.start;
                    if let Some(hydrated) = &hydrated {
                        body.push_str(hydrated);
                        from = hydrated.len();
                    }
                    let mut at = run.start;
                    for part in parts {
                        let (text, ..) = text(part).expect("a run holds only text");
                        let skip = from.saturating_sub(at).min(text.len());
                        body.push_str(&text[skip..]);
                        at += text.len();
                    }
                    let mut item = parts[0].as_ref().clone();
                    item.id = run.item.to_owned();
                    if let ItemContent::Text { text, .. } = &mut item.content {
                        *text = body;
                    }
                    Arc::new(item)
                }
            };
            if let Some(key) = &key {
                let start = if hydrated.is_some() { 0 } else { run.start };
                let end = start + text(&item).map_or(0, |(body, ..)| body.len());
                spans.push((
                    item.clone(),
                    Span {
                        item: run.item.to_owned(),
                        key: key.clone(),
                        start,
                        end,
                        fence: None,
                    },
                ));
            }
            merged.insert(
                run.item.to_owned(),
                Merged {
                    parts: pointers,
                    hydrated: hydrated_len,
                    item: item.clone(),
                },
            );
            if run.parts.end > raw_middle {
                layout.middle.get_or_insert(items.len());
            }
            items.push(item);
            if aligned {
                projected_sources.push(sources[run.parts.start].clone());
            }
            changed = true;
            index = run.parts.end;
        }
        self.merged = merged;
        self.page = page;
        self.reference_rows = reference_rows;
        self.prefix_request = prefix_request;
        self.prefix_failures = prefix_failures;
        changed |= self.layout.missing_prefix != layout.missing_prefix;
        self.layout = Arc::new(layout);
        self.spans.retain(|_, (item, _)| item.strong_count() > 0);
        for (item, span) in spans {
            self.record(&item, span);
        }
        // Keep complete reads only for messages this window still cuts.
        self.hydrated.retain(|key, _| needed.contains(key));
        self.failures.retain(|key, _| needed.contains(key));
        let budget = hydrated_budget().available_permits();
        let next = wanted.into_iter().find(|source| {
            source.bytes as usize <= budget
                && Key::of(source).is_some_and(|key| {
                    self.failures
                        .get(&key)
                        .is_none_or(|failed| *failed < ATTEMPTS)
                })
        });
        self.request = match (self.request.take(), next) {
            // An append keeps the read in flight: its prefix and the parts
            // the window holds after it still make the whole message.
            (Some((current, attempt)), Some(next)) if Key::of(&current) == Key::of(&next) => {
                Some((current, attempt))
            }
            (_, Some(next)) => {
                let attempt = Key::of(&next)
                    .and_then(|key| self.failures.get(&key).copied())
                    .unwrap_or(0);
                Some((next, attempt))
            }
            (_, None) => None,
        };
        let projected = if changed {
            let mut snapshot = (*raw).clone();
            snapshot.items = items;
            // Copy finds a message's source by position. Without aligned
            // sources none can be trusted, so Copy uses what is shown.
            snapshot.text_copy_sources.conversation = if aligned {
                projected_sources
            } else {
                Vec::new()
            };
            Arc::new(snapshot)
        } else {
            raw.clone()
        };
        self.last = Some((raw, self.epoch, projected.clone()));
        projected
    }

    /// The complete read this window still needs, if any.
    pub(super) fn request(&self) -> Option<(&chat::TextCopySource, u32)> {
        self.request
            .as_ref()
            .map(|(source, attempt)| (source, *attempt))
    }

    /// Accepts a finished read. Returns whether the presentation changes.
    pub(super) fn complete(
        &mut self,
        source: &chat::TextCopySource,
        result: Result<String, String>,
    ) -> bool {
        if self
            .request
            .as_ref()
            .is_none_or(|(current, _)| current != source)
        {
            return false;
        }
        let Some(key) = Key::of(source) else {
            return false;
        };
        self.request = None;
        let budget = match &result {
            Ok(text) if text.len() == source.bytes as usize => u32::try_from(text.len())
                .ok()
                .and_then(|bytes| hydrated_budget().try_acquire_many_owned(bytes).ok()),
            _ => None,
        };
        match (result, budget) {
            (Ok(text), Some(budget)) => {
                self.failures.remove(&key);
                self.hydrated.insert(
                    key,
                    Hydrated {
                        text: text.into(),
                        _budget: budget,
                    },
                );
            }
            _ => {
                *self.failures.entry(key).or_default() += 1;
            }
        }
        // Projecting again either uses the text or schedules the next attempt.
        self.epoch = self.epoch.wrapping_add(1);
        true
    }

    /// The raw publication last presented, to project again after a read.
    pub(super) fn raw(&self) -> Option<Arc<Snapshot>> {
        self.last.as_ref().map(|(raw, ..)| raw.clone())
    }

    pub(super) fn raw_items(&self) -> Option<&[Arc<chat::Item>]> {
        self.last.as_ref().map(|(raw, ..)| raw.items.as_slice())
    }

    pub(super) fn layout(&self) -> Arc<Layout> {
        self.layout.clone()
    }

    pub(super) fn complete_prefix(
        &mut self,
        source: chat::TextCopySource,
        scanned: Option<PrefixScan>,
    ) -> bool {
        let Some(request) = self
            .prefix_request
            .as_ref()
            .filter(|requested| requested.source == source)
        else {
            return false;
        };
        let Some(key) = Key::of(&source) else {
            return false;
        };
        let at = source.bytes as usize;
        if let Some(scanned) = scanned {
            self.page.install_prefix(&key, at, scanned);
            self.prefix_failures.remove(&(key, at));
        } else {
            self.prefix_failures.insert((key, at), request.attempt + 1);
        }
        self.prefix_request = None;
        self.epoch = self.epoch.wrapping_add(1);
        true
    }

    /// Drops every body this state holds: a hidden pane keeps none.
    pub(super) fn release(&mut self) {
        *self = Self::default();
    }
}

/// One complete read, run while its window still asks for it.
#[derive(Clone)]
pub(super) struct Read {
    target: Target,
    handle: Arc<ClientHandle>,
    source: chat::TextCopySource,
    attempt: u32,
    prefix_parts: Option<Arc<[Arc<chat::Item>]>>,
    /// Not part of the read's identity.
    slots: Arc<tokio::sync::Semaphore>,
}
impl PartialEq for Read {
    fn eq(&self, other: &Self) -> bool {
        self.target == other.target
            && Arc::ptr_eq(&self.handle, &other.handle)
            && self.source == other.source
            && self.attempt == other.attempt
            && self.prefix_parts.is_some() == other.prefix_parts.is_some()
    }
}
impl Eq for Read {}
impl std::hash::Hash for Read {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::any::TypeId::of::<Self>().hash(state);
        self.target.hash(state);
        Arc::as_ptr(&self.handle).hash(state);
        self.source.cache.hash(state);
        self.source.token.hash(state);
        self.source.revision.hash(state);
        self.source.bytes.hash(state);
        self.attempt.hash(state);
        self.prefix_parts.is_some().hash(state);
    }
}

pub(super) fn subscriptions(runtime: &Runtime) -> Option<Subscription<Message>> {
    let (source, attempt, prefix_parts) = runtime
        .logical_prose
        .request()
        .map(|(source, attempt)| (source, attempt, None))
        .or_else(|| {
            runtime
                .logical_prose
                .prefix_request
                .as_ref()
                .map(|request| {
                    (
                        &request.source,
                        request.attempt,
                        Some(request.parts.clone()),
                    )
                })
        })?;
    let handle = runtime.reader()?.clone();
    Some(Subscription::run_with(
        Read {
            target: runtime.target,
            handle,
            source: source.clone(),
            attempt,
            prefix_parts,
            slots: read_slots(),
        },
        read,
    ))
}

fn read(read: &Read) -> std::pin::Pin<Box<dyn iced::futures::Stream<Item = Message> + Send>> {
    let read = read.clone();
    Box::pin(iced::futures::stream::once(async move {
        if read.attempt > 0 {
            tokio::time::sleep(Duration::from_secs(u64::from(read.attempt))).await;
        }
        let handle = read.handle.clone();
        let source = read.source.clone();
        // The slot stays taken until the blocking read returns, even when a
        // hidden pane drops this subscription first.
        let slot = read.slots.clone().acquire_owned().await;
        if let Some(parts) = read.prefix_parts {
            struct CancelOnDrop(Arc<AtomicBool>);
            impl Drop for CancelOnDrop {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Relaxed);
                }
            }
            let cancelled = Arc::new(AtomicBool::new(false));
            let _cancel_on_drop = CancelOnDrop(cancelled.clone());
            let checkpoint = tokio::task::spawn_blocking(move || {
                let _slot = slot;
                let at = source.bytes as usize;
                let mut scan = page::Scan::default();
                handle
                    .visit_conversation_text_pages(source, |text| {
                        if cancelled.load(Ordering::Relaxed) {
                            return false;
                        }
                        scan.push(text);
                        true
                    })
                    .ok()
                    .and_then(|()| {
                        PrefixScan::new(scan, at, &parts, || cancelled.load(Ordering::Relaxed))
                    })
            })
            .await
            .ok()
            .flatten();
            return Message::ChatUi(Action::LogicalProsePrefix(
                read.target,
                read.source,
                checkpoint,
            ));
        }
        let result = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            handle.copy_text(source)
        })
        .await
        .map_err(|error| error.to_string())
        .and_then(|result| result);
        Message::ChatUi(Action::LogicalProseRead(read.target, read.source, result))
    }))
}

#[cfg(test)]
/// Presents `message` exactly as the store's window does: the first part
/// under the item's ID and each later one under its part ID.
pub(super) fn parts(
    id: &str,
    message: &str,
    window: std::ops::Range<usize>,
) -> Vec<Arc<chat::Item>> {
    let mut cuts = vec![0];
    while *cuts.last().unwrap() < message.len() {
        let mut end = (cuts.last().unwrap() + chat::TRANSCRIPT_PART_BYTES).min(message.len());
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        cuts.push(end);
    }
    cuts.windows(2)
        .enumerate()
        .filter(|(index, _)| window.contains(index))
        .map(|(index, range)| {
            let part_id = if index == 0 {
                id.to_owned()
            } else {
                chat::TranscriptPart {
                    item: id,
                    index,
                    layout: "text",
                    fields: [(range[0], range[1]), (0, 0)],
                }
                .id()
            };
            tests::text_item(&part_id, &message[range[0]..range[1]])
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PART: usize = chat::TRANSCRIPT_PART_BYTES;

    fn source(bytes: usize) -> chat::TextCopySource {
        chat::TextCopySource {
            cache: uuid::Uuid::from_u128(7),
            scope: chat::TextCopyScope::Conversation,
            token: 3,
            revision: 1,
            bytes: bytes as u64,
        }
    }

    pub(super) fn text_item(id: &str, body: &str) -> Arc<chat::Item> {
        Arc::new(chat::Item {
            id: id.into(),
            role: chat::Role::Assistant,
            at: None,
            started_at: None,
            content: ItemContent::Text {
                text: body.into(),
                thinking: false,
                phase: chat::Phase::Final,
            },
        })
    }

    fn snapshot(
        items: Vec<Arc<chat::Item>>,
        source: Option<chat::TextCopySource>,
    ) -> Arc<Snapshot> {
        let mut snapshot = Snapshot::default();
        snapshot.text_copy_sources.conversation = items.iter().map(|_| source.clone()).collect();
        snapshot.items = items;
        Arc::new(snapshot)
    }

    fn message() -> String {
        // A fence opens in the first part and closes in the second; the
        // multibyte filler makes the cut land inside a character.
        let mut message = "λ".repeat(PART / 2 - 10);
        message.push_str("\n\n```rust\n");
        message.push_str(&"let crab = 🦀;\n".repeat(PART / 16));
        message.push_str("```\n\nAfter the fence.\n");
        message.push_str(&"tail ".repeat(PART / 5));
        message
    }

    fn body(item: &chat::Item) -> &str {
        text(item).unwrap().0
    }

    #[test]
    fn resident_parts_join_into_their_message_and_keep_its_source() {
        let message = message();
        let mut items = vec![text_item("before", "short")];
        items.extend(parts("answer", &message, 0..usize::MAX));
        items.push(text_item("after", "short"));
        assert!(items.len() > 4);
        let raw = snapshot(items, Some(source(message.len())));
        let mut state = State::default();
        let projected = state.project(raw.clone());
        let ids: Vec<_> = projected
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect();
        assert_eq!(ids, ["before", "answer", "after"]);
        assert_eq!(body(&projected.items[1]), message);
        assert_eq!(projected.text_copy_sources.conversation.len(), 3);
        assert_eq!(
            projected.text_copy_sources.conversation[1],
            Some(source(message.len()))
        );
        assert!(
            state.request().is_none(),
            "a resident message needs no read"
        );
        assert!(Arc::ptr_eq(&state.project(raw), &projected));
    }

    #[test]
    fn a_window_without_cut_messages_is_presented_unchanged() {
        let raw = snapshot(
            vec![text_item("a", "one"), text_item("b", "two")],
            Some(source(3)),
        );
        let mut state = State::default();
        assert!(Arc::ptr_eq(&state.project(raw.clone()), &raw));
        assert!(state.request().is_none());
    }

    #[test]
    fn a_message_the_window_cuts_is_read_whole_then_shown_complete() {
        let message = message();
        let tail = parts("answer", &message, 1..usize::MAX);
        assert_eq!(
            tail.len() + 1,
            parts("answer", &message, 0..usize::MAX).len()
        );
        assert!(tail.len() > 1, "the window holds several later parts");
        let raw = snapshot(tail, Some(source(message.len())));
        let mut state = State::default();
        let projected = state.project(raw.clone());
        assert_eq!(projected.items.len(), 1);
        assert_eq!(projected.items[0].id, "answer");
        assert_eq!(
            body(&projected.items[0]),
            &message[message.len() - body(&projected.items[0]).len()..]
        );
        let (request, attempt) = state.request().unwrap();
        assert_eq!((request.clone(), attempt), (source(message.len()), 0));
        assert!(
            !state.complete(&source(1), Ok("stale".into())),
            "only the requested read is accepted"
        );
        assert!(state.complete(&source(message.len()), Ok(message.clone())));
        let projected = state.project(raw);
        assert_eq!(body(&projected.items[0]), message);
        assert!(state.request().is_none());
    }

    #[test]
    fn a_split_message_with_a_part_shaped_id_is_presented_once() {
        let id = chat::TranscriptPart {
            item: "answer",
            index: 1,
            layout: "text",
            fields: [(PART, 2 * PART), (0, 0)],
        }
        .id();
        let message = format!("{}{}end", "a".repeat(PART), "b".repeat(PART));
        let source = source(message.len());
        let assert_message = |projected: Arc<Snapshot>, expected: &str| {
            assert_eq!(projected.items.len(), 1);
            assert_eq!(projected.items[0].id, id);
            assert_eq!(body(&projected.items[0]), expected);
            assert_eq!(
                projected.text_copy_sources.conversation,
                [Some(source.clone())]
            );
        };
        let mut state = State::default();
        let fresh = snapshot(parts(&id, &message, 0..3), Some(source.clone()));
        assert_message(state.project(fresh), &message);
        assert!(state.request().is_none());

        // Pages can hold either end of the same message. Both hydrate under
        // the provider's original ID, independently of previous publications.
        for (window, visible) in [(0..2, &message[..2 * PART]), (1..3, &message[PART..])] {
            let mut state = State::default();
            let page = snapshot(parts(&id, &message, window), Some(source.clone()));
            assert_message(state.project(page.clone()), visible);
            assert_eq!(state.request(), Some((&source, 0)));
            assert!(state.complete(&source, Ok(message.clone())));
            assert_message(state.project(page), &message);
            assert!(state.request().is_none());
        }
    }

    #[test]
    fn an_adjacent_part_with_another_source_does_not_claim_the_previous_row() {
        let message = "x".repeat(2 * PART + 3);
        let first = parts("answer", &message, 1..2).pop().unwrap();
        let next = parts(&first.id, &message, 1..2).pop().unwrap();
        let original = source(message.len());
        let mut other = original.clone();
        other.token += 1;
        let mut raw = Snapshot {
            items: vec![first.clone(), next],
            ..Snapshot::default()
        };
        let sources = vec![Some(original), Some(other)];
        raw.text_copy_sources.conversation = sources.clone();

        let projected = State::default().project(Arc::new(raw));
        assert_eq!(projected.items.len(), 2);
        assert_eq!(projected.items[0].id, "answer");
        assert_eq!(projected.items[1].id, first.id);
        assert_eq!(projected.text_copy_sources.conversation, sources);
    }

    #[test]
    fn a_lone_first_part_is_read_when_its_message_continues_past_the_window() {
        let message = message();
        let head = parts("answer", &message, 0..1);
        let raw = snapshot(head, Some(source(message.len())));
        let mut state = State::default();
        let projected = state.project(raw.clone());
        assert!(
            Arc::ptr_eq(&projected.items[0], &raw.items[0])
                || body(&projected.items[0]) == body(&raw.items[0])
        );
        assert!(state.request().is_some());
        assert!(state.complete(&source(message.len()), Ok(message.clone())));
        assert_eq!(body(&state.project(raw).items[0]), message);
    }

    #[test]
    fn a_complete_read_is_extended_by_parts_appended_after_it() {
        let message = message();
        let longer = format!("{message}{}", "more ".repeat(PART / 4));
        let mut state = State::default();
        let first = snapshot(
            parts("answer", &message, 1..usize::MAX),
            Some(source(message.len())),
        );
        state.project(first);
        assert!(state.complete(&source(message.len()), Ok(message.clone())));
        let grown = snapshot(
            parts("answer", &longer, 1..usize::MAX),
            Some(source(longer.len())),
        );
        let projected = state.project(grown);
        assert_eq!(body(&projected.items[0]), longer);
        assert!(
            state.request().is_none(),
            "the resident tail completes the earlier read"
        );
    }

    #[test]
    fn a_window_sliding_past_its_read_asks_for_a_fresh_one_before_losing_it() {
        let message = "streamed line\n".repeat(16 * PART / 14);
        let window = |end: usize| {
            let count = end.div_ceil(PART);
            snapshot(
                parts("answer", &message[..end], count - 3..count),
                Some(source(end)),
            )
        };
        let mut state = State::default();
        state.project(window(6 * PART));
        assert!(state.complete(&source(6 * PART), Ok(message[..6 * PART].to_owned())));
        let mut end = 6 * PART;
        // While the window still starts inside the read, every publication
        // shows the whole message; a fresh read is asked for before it ends.
        let asked = loop {
            end += PART / 4;
            let projected = state.project(window(end));
            assert_eq!(body(&projected.items[0]), &message[..end]);
            if let Some((read, _)) = state.request() {
                break read.clone();
            }
        };
        assert_eq!(asked, source(end));
        let start = (end.div_ceil(PART) - 3) * PART;
        assert!(
            start + PART <= 6 * PART,
            "asked with {} bytes of the read still ahead of the window",
            6 * PART - start
        );
        assert!(state.complete(&asked, Ok(message[..end].to_owned())));
        assert!(state.request().is_none());
    }

    #[test]
    fn failed_reads_retry_a_bounded_number_of_times_and_rewrites_drop_old_text() {
        let message = message();
        let raw = snapshot(
            parts("answer", &message, 1..usize::MAX),
            Some(source(message.len())),
        );
        let mut state = State::default();
        // While a read may still come, the parts the window holds are joined.
        assert_eq!(state.project(raw.clone()).items.len(), 1);
        for attempt in 0..ATTEMPTS {
            assert_eq!(state.request().map(|(_, attempt)| attempt), Some(attempt));
            assert!(state.complete(&source(message.len()), Err("busy".into())));
            state.project(raw.clone());
        }
        assert!(state.request().is_none());
        // Once the full read is exhausted, ask for prefix context instead.
        let exhausted = state.project(raw.clone());
        assert_eq!(
            exhausted
                .items
                .iter()
                .map(|item| body(item))
                .collect::<String>(),
            &message[text_part(&raw.items[0].id, body(&raw.items[0]).len())
                .unwrap()
                .fields[0]
                .0..]
        );
        assert_eq!(exhausted.items[0].id, raw.items[0].id);
        assert!(state.request().is_none());
        let mut rewritten = source(message.len());
        rewritten.revision += 1;
        let raw = snapshot(
            parts("answer", &message, 1..usize::MAX),
            Some(rewritten.clone()),
        );
        assert_eq!(state.project(raw).items.len(), 1);
        assert_eq!(
            state.request().map(|(source, _)| source.clone()),
            Some(rewritten)
        );
    }

    #[test]
    fn claimed_part_ids_that_do_not_continue_their_bytes_stay_separate() {
        let message = message();
        let mut items = parts("answer", &message, 0..usize::MAX);
        // Same claimed item, but the bytes skip ahead.
        let forged = chat::TranscriptPart {
            item: "answer",
            index: items.len(),
            layout: "text",
            fields: [(message.len() + 5, message.len() + 9), (0, 0)],
        }
        .id();
        items.push(text_item(&forged, "nope"));
        items.push(text_item("opaque:native-part:1", "provider id"));
        let raw = snapshot(items, None);
        let mut state = State::default();
        let projected = state.project(raw);
        let ids: Vec<_> = projected
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect();
        assert_eq!(ids, ["answer", forged.as_str(), "opaque:native-part:1"]);
        assert_eq!(body(&projected.items[0]), message);
    }

    #[test]
    fn a_growing_message_proves_each_joined_publication_appends_to_the_last() {
        let message = message();
        let mut state = State::default();
        // Streaming starts with one part, shown as it is.
        let head = &message[..PART / 4];
        let first = snapshot(
            parts("answer", head, 0..usize::MAX),
            Some(source(head.len())),
        );
        let first = state.project(first);
        assert_eq!(first.items.len(), 1);
        let mut previous = first.items[0].clone();
        let mut grown_to = head.len();
        for end in [PART + PART / 3, 2 * PART + 7, message.len()] {
            let mut end = end.min(message.len());
            while !message.is_char_boundary(end) {
                end -= 1;
            }
            let body = &message[..end];
            let projected = state.project(snapshot(
                parts("answer", body, 0..usize::MAX),
                Some(source(body.len())),
            ));
            let current = projected.items[0].clone();
            assert!(!Arc::ptr_eq(&previous, &current), "a joined item is new");
            assert!(
                state.proves(&previous, &current),
                "{grown_to} -> {end} bytes appends"
            );
            assert!(!state.proves(&current, &previous), "shrinking is no append");
            previous = current;
            grown_to = end;
        }
    }

    #[test]
    fn a_rewrite_or_a_window_from_another_start_is_not_an_append() {
        let message = message();
        let mut state = State::default();
        let whole = state.project(snapshot(
            parts("answer", &message, 0..usize::MAX),
            Some(source(message.len())),
        ));
        let whole = whole.items[0].clone();
        let mut rewritten = source(message.len());
        rewritten.revision += 1;
        let replaced = state.project(snapshot(
            parts("answer", &message, 0..usize::MAX),
            Some(rewritten),
        ));
        assert!(!state.proves(&whole, &replaced.items[0]));
        // A window paged past the first part presents bytes from elsewhere.
        let later = state.project(snapshot(
            parts("answer", &message, 1..usize::MAX),
            Some(source(message.len())),
        ));
        assert!(!state.proves(&whole, &later.items[0]));
        // Items this state never presented prove nothing.
        assert!(!state.proves(&text_item("a", "x"), &text_item("a", "xy")));
    }

    #[test]
    fn parts_whose_sources_disagree_or_fall_short_are_not_joined() {
        let message = message();
        let cut = parts("answer", &message, 0..usize::MAX);
        let mut other = source(message.len());
        other.token += 1;
        let mut sources: Vec<_> = cut.iter().map(|_| Some(source(message.len()))).collect();
        *sources.last_mut().unwrap() = Some(other);
        let mut raw = Snapshot {
            items: cut.clone(),
            ..Snapshot::default()
        };
        raw.text_copy_sources.conversation = sources;
        let projected = State::default().project(Arc::new(raw));
        assert_eq!(
            projected.items.len(),
            2,
            "the last part is another message's"
        );
        assert!(Arc::ptr_eq(&projected.items[1], cut.last().unwrap()));
        // A lone later part whose source ends before its own bytes is forged.
        let tail = parts("answer", &message, 2..3);
        let raw = snapshot(tail.clone(), Some(source(PART)));
        let mut state = State::default();
        let projected = state.project(raw.clone());
        assert!(Arc::ptr_eq(&projected, &raw));
        assert!(state.request().is_none());
    }

    #[test]
    fn joining_without_aligned_sources_leaves_copy_to_what_is_shown() {
        let message = message();
        let mut raw = Snapshot {
            items: parts("answer", &message, 0..usize::MAX),
            ..Snapshot::default()
        };
        raw.text_copy_sources.conversation = vec![Some(source(message.len()))];
        let projected = State::default().project(Arc::new(raw));
        assert_eq!(body(&projected.items[0]), message);
        assert!(projected.text_copy_sources.conversation.is_empty());
    }

    #[test]
    fn a_message_larger_than_preparation_accepts_keeps_its_parts() {
        let message = "word ".repeat(preparation::SOURCE_BYTES / 5 + PART);
        let cut = parts("answer", &message, 0..usize::MAX);
        let raw = snapshot(cut.clone(), Some(source(message.len())));
        let projected = State::default().project(raw.clone());
        assert!(Arc::ptr_eq(&projected, &raw));
    }

    #[test]
    fn a_message_larger_than_a_window_is_paged_not_read_whole() {
        let message = "word ".repeat((READ_BYTES + PART) / 5);
        let count = message.len().div_ceil(PART);
        // A single unbroken paragraph must still yield bounded rows.
        let tail = snapshot(
            parts("answer", &message, count - 4..count),
            Some(source(message.len())),
        );
        let mut state = State::default();
        state.project(tail.clone());
        finish_test_prefix(&mut state, &message);
        let projected = state.project(tail.clone());
        assert_eq!(projected.items.len(), 2);
        assert_eq!(projected.items[0].id, tail.items[0].id);
        assert_eq!(state.layout().middle, Some(0));
        assert_eq!(
            projected
                .items
                .iter()
                .map(|item| body(item))
                .collect::<String>(),
            &message[(count - 4) * PART..]
        );
        assert!(
            projected
                .items
                .iter()
                .all(|item| body(item).len() <= page::ROW_BYTES)
        );
        assert_eq!(
            projected.text_copy_sources.conversation,
            vec![Some(source(message.len())); 2]
        );
        assert!(state.request().is_none());
        // The cap also applies when the window holds the start.
        let head = snapshot(parts("answer", &message, 0..4), Some(source(message.len())));
        let projected = state.project(head);
        assert_eq!(projected.items.len(), 2);
        assert_eq!(
            projected
                .items
                .iter()
                .map(|item| body(item))
                .collect::<String>(),
            &message[..4 * PART]
        );
        assert!(state.request().is_none());
    }

    #[test]
    fn an_unclosed_pre_tag_before_the_window_allows_forced_row_cuts() {
        let opener = "<pre> blocks keep whitespace.\n";
        let message = format!("{opener}{}", "x".repeat(READ_BYTES + PART - opener.len()));
        let window = 1..5;
        let raw = snapshot(
            parts("answer", &message, window.clone()),
            Some(source(message.len())),
        );
        let mut state = State::default();
        state.project(raw.clone());
        finish_test_prefix(&mut state, &message);
        let projected = state.project(raw);

        assert_eq!(projected.items.len(), 2);
        assert!(
            projected
                .items
                .iter()
                .all(|item| body(item).len() <= page::ROW_BYTES)
        );
        assert_eq!(
            projected
                .items
                .iter()
                .map(|item| body(item))
                .collect::<String>(),
            message[window.start * PART..window.end * PART]
        );
    }

    #[test]
    fn a_fence_continues_across_a_forced_cut_after_an_unclosed_pre_tag() {
        let opener = "```rust\n<pre>\n";
        let code = "let tag = \"<br>\";\n";
        let tail = format!("{code}```\n\nAfter the fence.\n");
        let message = format!(
            "{opener}{}\n{tail}",
            "x".repeat(page::ROW_BYTES - opener.len() - 1)
        );
        // Only the start of a reply too large to hydrate is loaded.
        let raw = snapshot(
            parts("answer", &message, 0..4),
            Some(source(READ_BYTES + message.len())),
        );
        let mut state = State::default();
        let projected = state.project(raw);
        assert_eq!(projected.items.len(), 2);
        let layout = state.layout();
        assert_eq!(layout.continuations.get(&1), Some(&Seam::Forced));
        let continuation = body(&projected.items[1]);
        assert_eq!(continuation, tail);

        let fenced = layout.fences[&1].add_opener(continuation);
        let source = markdown_source::rewrite(&fenced);
        assert!(matches!(
            markdown::Content::parse(&source).items(),
            [markdown::Item::CodeBlock { code: text, language: Some(language), .. }, markdown::Item::Paragraph(prose)]
                if text.as_ref() == code && language == "rust" && prose.plain().as_ref() == "After the fence."
        ));
    }

    #[test]
    fn a_paged_answer_keeps_split_sentences_together_and_reuses_interior_rows() {
        let separator = "\r\n \t\r\n";
        let sentence = "Final report line 089224: every check passed 🦀.";
        let mut message = String::new();
        for cut in 1..=5 {
            let before = format!("Report {cut}{separator}");
            let split = sentence.find('🦀').unwrap() + 1;
            message.push_str(&"x".repeat(cut * PART - split - before.len() - message.len()));
            message.push_str(&before);
            message.push_str(sentence);
            message.push_str(separator);
        }
        // The rest is outside both pages and too large to hydrate.
        let source = source(READ_BYTES + PART);
        let raw = |window| snapshot(parts("answer", &message, window), Some(source.clone()));
        let first = raw(1..5);
        // The daemon may republish the raw parts instead of retaining their
        // Arc addresses. Immutable source ranges still identify the rows.
        let next = raw(2..6);
        let mut state = State::default();
        state.project(first.clone());
        finish_test_prefix(&mut state, &message);
        let before = state.project(first.clone());
        let after = state.project(next);

        for (projected, original) in [(before.as_ref(), raw(1..5)), (after.as_ref(), raw(2..6))] {
            let joined: String = projected.items.iter().map(|item| body(item)).collect();
            assert_eq!(
                joined,
                original
                    .items
                    .iter()
                    .map(|item| body(item))
                    .collect::<String>()
            );
            assert_eq!(
                projected.text_copy_sources.conversation,
                original.text_copy_sources.conversation
            );
            // Each internal seam falls inside the same sentence in the store.
            // The renderer gets the complete sentence, including its emoji.
            for row in &projected.items[1..] {
                assert!(markdown::Content::parse(body(row)).items().iter().any(|block| {
                    matches!(block, markdown::Item::Paragraph(text) if text.plain().contains(sentence))
                }));
            }
        }
        assert!(Arc::ptr_eq(&before.items[2], &after.items[1]));
        assert!(state.proves(&before.items[2], &after.items[1]));
        assert!(state.request().is_none());
    }

    #[test]
    fn a_blank_line_inside_a_fence_does_not_cut_the_block() {
        let fence = "\n\n```python\nfirst()\n\nlast()\n```\n";
        let closing = fence.rfind("\n```").unwrap();
        for cut in [closing, fence.len()] {
            let message = format!("{}{fence}Next paragraph.\n\n", "x".repeat(2 * PART - cut));
            let page = snapshot(
                parts("answer", &message, 1..3),
                Some(source(READ_BYTES + PART)),
            );
            let mut state = State::default();
            state.project(page.clone());
            finish_test_prefix(&mut state, &message);
            let projected = state.project(page);
            assert_eq!(
                projected
                    .items
                    .iter()
                    .map(|item| body(item))
                    .collect::<String>(),
                &message[PART..]
            );
            assert!(projected.items.iter().any(|item| {
                let parsed = markdown::Content::parse(body(item));
                parsed.items().iter().any(|block| {
                    matches!(block, markdown::Item::CodeBlock { code, .. }
                    if code.as_ref() == "first()\n\nlast()\n")
                })
            }));
        }
    }

    #[test]
    fn a_long_fence_keeps_its_context_at_forced_breaks_and_on_the_overlapping_page() {
        let prefix = "Before.\n\n   ~~~~rust\n";
        let message = format!(
            "{prefix}{}   ~~~~\n\nAfter the code.\n",
            "    keep_this();\n\n".repeat(PART / 3)
        );
        let copy = source(READ_BYTES + message.len());
        let mut state = State::default();
        let first = state.project(snapshot(
            parts("answer", &message, 0..5),
            Some(copy.clone()),
        ));
        assert!(
            first
                .items
                .iter()
                .all(|item| body(item).len() <= page::ROW_BYTES)
        );
        assert!(
            !state.layout().fences.is_empty(),
            "at least one forced cut needs its opener"
        );

        let page = state.project(snapshot(
            parts("answer", &message, 3..usize::MAX),
            Some(copy.clone()),
        ));
        assert!(
            state.layout().fences.contains_key(&0),
            "the overlap proves the starting fence"
        );
        let layout = state.layout();
        let visible = page
            .items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let body = body(item);
                markdown::Content::parse(
                    &layout
                        .fences
                        .get(&index)
                        .map_or_else(|| body.to_owned(), |fence| fence.add_opener(body)),
                )
            })
            .collect::<Vec<_>>();
        assert!(visible.iter().any(|row| row.items().iter().any(|block| {
            matches!(block, markdown::Item::Paragraph(text) if text.plain().contains("After the code."))
        })));
        assert_eq!(
            page.items.iter().map(|item| body(item)).collect::<String>(),
            &message[3 * PART..]
        );
        assert!(
            page.text_copy_sources
                .conversation
                .iter()
                .all(|source| source.as_ref() == Some(&copy))
        );
    }

    #[test]
    fn paging_pivot_counts_parts_in_messages_merged_before_the_middle() {
        let long = "a".repeat(3 * PART);
        let mut raw = Snapshot::default();
        raw.items.extend(parts("joined", &long, 0..3));
        raw.items
            .extend((3..9).map(|index| text_item(&index.to_string(), "short")));
        raw.text_copy_sources.conversation = vec![Some(source(long.len())); 3];
        raw.text_copy_sources.conversation.resize(9, None);
        let mut state = State::default();
        let projected = state.project(Arc::new(raw));
        let layout = state.layout();
        assert_eq!(projected.items.len(), 7);
        assert_eq!(layout.middle, Some(2));
        assert_eq!(projected.items[layout.middle.unwrap()].id, "4");
        state.release();
        assert_eq!(
            layout.middle,
            Some(2),
            "the presented window retains its pivot"
        );
    }

    fn finish_test_prefix(state: &mut State, message: &str) {
        let request = state
            .prefix_request
            .as_ref()
            .expect("missing prefix request");
        let offset = request.source.bytes as usize;
        let mut scan = page::Scan::default();
        let mut at = 0;
        while at < offset {
            let mut end = (at + PART).min(offset);
            while !message.is_char_boundary(end) {
                end -= 1;
            }
            scan.push(&message[at..end]);
            at = end;
        }
        let scanned = PrefixScan::new(scan, offset, &request.parts, || false).unwrap();
        assert!(state.complete_prefix(request.source.clone(), Some(scanned)));
    }

    #[test]
    fn a_cold_window_beyond_three_mib_recovers_a_bare_fence() {
        let start = READ_BYTES + PART;
        let opener = "```\n";
        let prefix = format!("{opener}{}\n", "x".repeat(start - opener.len() - 1));
        let message = format!("{prefix}# Still a code comment.\n\n```\n\nAfter the fence.\n");
        let raw = snapshot(
            parts("answer", &message, start / PART..usize::MAX),
            Some(source(message.len())),
        );
        let mut state = State::default();
        let pending = state.project(raw.clone());
        assert_eq!(pending.items.len(), 1);
        assert!(state.layout().missing_prefix.get(&0) == Some(&MissingPrefix::Reading));
        assert!(state.layout().fences.is_empty());
        let request = state.prefix_request.as_ref().unwrap();
        assert_eq!(request.source.bytes as usize, start);
        assert_eq!(request.attempt, 0);
        finish_test_prefix(&mut state, &message);
        let projected = state.project(raw);
        let body = body(&projected.items[0]);
        assert_eq!(body, &message[start..]);
        let layout = state.layout();
        assert!(layout.missing_prefix.is_empty());
        let parsed = markdown::Content::parse(&layout.fences[&0].add_opener(body));
        assert!(
            matches!(parsed.items(), [markdown::Item::CodeBlock { code, .. }, markdown::Item::Paragraph(text)]
            if code.contains("# Still a code comment.") && text.plain().contains("After the fence."))
        );
        assert!(state.prefix_request.is_none());
    }

    #[test]
    fn prefix_proof_republishes_a_single_unmodified_prose_part() {
        let message = format!("{}\n\nEnd of the report.", "x".repeat(READ_BYTES));
        let raw = snapshot(
            parts("answer", &message, READ_BYTES / PART..usize::MAX),
            Some(source(message.len())),
        );
        let mut state = State::default();
        let pending = state.project(raw.clone());
        assert!(state.layout().missing_prefix.get(&0) == Some(&MissingPrefix::Reading));
        finish_test_prefix(&mut state, &message);
        let presented = state.project(raw);
        assert!(state.layout().missing_prefix.is_empty());
        assert!(Arc::ptr_eq(&pending.items[0], &presented.items[0]));
        assert!(!Arc::ptr_eq(&pending, &presented));
    }

    #[test]
    fn an_unavailable_prefix_keeps_one_literal_row_without_fence_context() {
        let message = format!(
            "{}\n```\n\nEnd of the report.",
            "x".repeat(READ_BYTES + PART)
        );
        let raw = snapshot(
            parts("answer", &message, READ_BYTES / PART..usize::MAX),
            Some(source(message.len())),
        );
        let mut state = State::default();
        for attempt in 0..ATTEMPTS {
            state.project(raw.clone());
            let request = state.prefix_request.as_ref().unwrap();
            assert_eq!(request.attempt, attempt);
            assert!(state.complete_prefix(request.source.clone(), None));
        }
        let projected = state.project(raw);
        assert_eq!(projected.items.len(), 1);
        assert_eq!(body(&projected.items[0]), &message[READ_BYTES..]);
        assert!(state.layout().missing_prefix.get(&0) == Some(&MissingPrefix::Unavailable));
        assert!(state.layout().fences.is_empty());
        assert!(state.prefix_request.is_none());
    }

    #[test]
    fn the_row_cap_does_not_cut_a_fence_delimiter_across_storage_parts() {
        let message = format!(
            "{}\n```rust\nkept();\n```\n\nAfter.\n",
            "x".repeat(page::ROW_BYTES - 3)
        );
        let raw = snapshot(
            parts("answer", &message, 0..4),
            Some(source(READ_BYTES + PART)),
        );
        let projected = State::default().project(raw);
        assert_eq!(projected.items.len(), 2);
        assert!(
            projected
                .items
                .iter()
                .all(|item| body(item).len() <= page::ROW_BYTES)
        );
        assert_eq!(
            projected
                .items
                .iter()
                .map(|item| body(item))
                .collect::<String>(),
            message
        );
        let parsed = markdown::Content::parse(body(&projected.items[1]));
        assert!(
            matches!(parsed.items(), [markdown::Item::CodeBlock { code, .. }, markdown::Item::Paragraph(_)]
            if code.as_ref() == "kept();\n")
        );
    }

    #[test]
    fn complete_reads_share_one_slot_and_one_budget_across_panes() {
        assert!(Arc::ptr_eq(&read_slots(), &read_slots()));
        assert_eq!(read_slots().available_permits(), 1);
        let budget = hydrated_budget();
        let before = budget.available_permits();
        let message = message();
        let mut state = State::default();
        state.project(snapshot(
            parts("answer", &message, 1..usize::MAX),
            Some(source(message.len())),
        ));
        assert!(state.complete(&source(message.len()), Ok(message.clone())));
        assert_eq!(budget.available_permits(), before - message.len());
        state.release();
        assert_eq!(budget.available_permits(), before);
        // A read the budget cannot hold counts as a failed attempt.
        let held = budget
            .clone()
            .try_acquire_many_owned(before as u32)
            .unwrap();
        state.project(snapshot(
            parts("answer", &message, 1..usize::MAX),
            Some(source(message.len())),
        ));
        assert!(
            state.request().is_none(),
            "no read starts without room for its text"
        );
        drop(held);
    }

    #[test]
    fn joined_markdown_keeps_a_fence_that_crosses_a_part_boundary() {
        let message = message();
        let lines = PART / 16;
        let fences = |body: &str| -> Vec<usize> {
            markdown::Content::parse(body)
                .items()
                .iter()
                .filter_map(|item| match item {
                    markdown::Item::CodeBlock { code, .. } => {
                        Some(code.matches("let crab").count())
                    }
                    _ => None,
                })
                .collect()
        };
        let cut = parts("answer", &message, 0..usize::MAX);
        assert!(
            cut.iter().all(|part| fences(body(part)) != [lines]),
            "no single part holds the whole fence"
        );
        let mut state = State::default();
        let projected = state.project(snapshot(cut, Some(source(message.len()))));
        assert_eq!(fences(body(&projected.items[0])), [lines]);
    }
}
