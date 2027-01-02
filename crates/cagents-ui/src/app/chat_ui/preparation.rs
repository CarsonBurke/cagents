//! Owned Markdown work. Renderer caches and reader interaction stay on the UI.
use super::logical_prose::ProseStart;
use super::*;
use std::{collections::BTreeMap, sync::atomic::AtomicUsize};

pub(super) const SOURCE_BYTES: usize = 32 * 1024 * 1024;
const QUEUED_BYTES: usize = 72 * 1024 * 1024;
const QUEUED_ITEMS: usize = 128;
/// The largest source, other than the growing answer's, that the update
/// staging it waits to parse; see [`State::settle_staged`]. A message this
/// size parses well within the budget, while a larger one, such as a long
/// finished message, would hold the update for the whole budget and still
/// arrive later.
const SETTLED_BYTES: usize = 16 * 1024;
/// How much source one chat's finished parses may hold while they wait for
/// the window; see [`Finished::add_in_turn`].
const WAITING_BYTES: usize = 1024 * 1024;
// Bytes leased across the application, bounded by QUEUED_BYTES.
application_atomic!(fn reserved() -> AtomicUsize);
static ATTEMPT: AtomicU64 = AtomicU64::new(1);

fn next_attempt() -> u64 {
    ATTEMPT.fetch_add(1, Ordering::Relaxed)
}

fn available() -> &'static tokio::sync::watch::Sender<u64> {
    static AVAILABLE: std::sync::OnceLock<tokio::sync::watch::Sender<u64>> =
        std::sync::OnceLock::new();
    AVAILABLE.get_or_init(|| tokio::sync::watch::channel(0).0)
}
fn notify_available() {
    available().send_modify(|epoch| *epoch = epoch.wrapping_add(1));
}
/// A current-state event closes the defer→subscription race. Final source
/// lease release can happen on the reclaimer after an output event/redraw.
pub(super) fn availability() -> Subscription<Message> {
    Subscription::run(availability_stream)
}
fn availability_stream() -> impl iced::futures::Stream<Item = Message> + Send {
    iced::futures::stream::unfold(
        (available().subscribe(), true),
        |(mut receiver, initial)| async move {
            if !initial {
                receiver.changed().await.ok()?;
            }
            receiver.borrow_and_update();
            Some((action(Action::PreparationAvailable), (receiver, false)))
        },
    )
}

#[derive(Clone)]
enum Input {
    Transcript(Arc<chat::Item>),
    Local(Arc<prompt::LocalSource>),
}
impl Input {
    fn transcript(&self) -> Option<&Arc<chat::Item>> {
        match self {
            Self::Transcript(item) => Some(item),
            Self::Local(_) => None,
        }
    }
}

#[derive(Clone)]
struct Request {
    input: Input,
    prose_start: ProseStart,
    reference_rows: Option<Arc<super::logical_prose::ReferenceRows>>,
    provider: Provider,
    growing: bool,
    version: u64,
    theme: crate::settings::SyntaxTheme,
    reader_proofs: Arc<HashMap<u64, reader_source::Proof>>,
    /// How pull request links read in what this parses.
    labels: Arc<pull_request_links::Labels>,
}

#[derive(Default)]
pub(super) struct Parsed {
    pub(super) source: markdown_source::Source,
    pub(super) markdown: markdown::Content,
}

// A compiler-enforced ownership contract. A worker mutates only its own
// parser continuation. Completed Markdown blocks are safe to share.
const _: fn() = || {
    fn send<T: Send>() {}
    send::<Parsed>();
    send::<prompt::Prepared>();
    send::<literal_content::Prepared>();
    send::<coordination::Prepared>();
    send::<prose_document::Data>();
    send::<syntax_fences::Fences>();
    send::<syntax_fences::WorkerFences>();
    send::<tool_text::PreparedSources>();
};

#[derive(Default)]
struct Canonical {
    parsed: Parsed,
    fence_rewrite: Option<super::logical_prose::FenceRewrite>,
    fences: syntax_fences::WorkerFences,
    document: prose_document::Builder,
    links: pull_request_links::NamedLinks,
    readers: Option<MarkdownReaders>,
}

/// Bytes charged to the application's budget. The budget is captured on the
/// UI thread at creation, since a lease may drop on the reclaimer.
pub(super) struct Lease {
    bytes: AtomicUsize,
    reserved: &'static AtomicUsize,
}
impl Default for Lease {
    fn default() -> Self {
        Self {
            bytes: AtomicUsize::new(0),
            reserved: reserved(),
        }
    }
}
impl Lease {
    fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }
    fn resize(&self, bytes: usize) -> bool {
        let old = self.bytes();
        if bytes > old {
            let extra = bytes - old;
            if self
                .reserved
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |total| {
                    total
                        .checked_add(extra)
                        .filter(|total| *total <= QUEUED_BYTES)
                })
                .is_err()
            {
                return false;
            }
        } else {
            self.reserved.fetch_sub(old - bytes, Ordering::Relaxed);
            if bytes < old {
                notify_available();
            }
        }
        self.bytes.store(bytes, Ordering::Relaxed);
        true
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        let bytes = self.bytes();
        self.reserved.fetch_sub(bytes, Ordering::Relaxed);
        if bytes != 0 {
            notify_available();
        }
    }
}

/// Bounded raw immutable owners displaced by authenticated metadata-only
/// publications. Hold this guard until the Runtime commits its new Snapshot,
/// then retire actual Items before releasing their source-byte reservation.
#[derive(Default)]
pub(super) struct MetadataRetirement(Option<MetadataItems>);
struct MetadataItems {
    items: Vec<Arc<chat::Item>>,
    #[cfg(test)]
    watchers: Vec<(
        std::sync::Weak<chat::Item>,
        std::sync::mpsc::Sender<(std::thread::ThreadId, bool)>,
    )>,
    // Actual Items and their String allocations drop before capacity returns.
    lease: Lease,
}
impl Drop for MetadataItems {
    fn drop(&mut self) {
        drop(std::mem::take(&mut self.items));
        #[cfg(test)]
        for (item, sender) in self.watchers.drain(..) {
            let _ = sender.send((std::thread::current().id(), item.upgrade().is_none()));
        }
    }
}
#[cfg(test)]
thread_local! {
    static METADATA_WATCH: std::cell::RefCell<HashMap<usize, std::sync::mpsc::Sender<(std::thread::ThreadId, bool)>>> = std::cell::RefCell::default();
}
#[cfg(test)]
fn watch_metadata_retirement(
    item: &Arc<chat::Item>,
) -> std::sync::mpsc::Receiver<(std::thread::ThreadId, bool)> {
    let (sender, receiver) = std::sync::mpsc::channel();
    METADATA_WATCH.with(|watch| {
        watch
            .borrow_mut()
            .insert(Arc::as_ptr(item) as usize, sender)
    });
    receiver
}
impl MetadataRetirement {
    fn reserve(&mut self, item: &Arc<chat::Item>) -> bool {
        let owned = self.0.get_or_insert_with(|| MetadataItems {
            items: Vec::new(),
            #[cfg(test)]
            watchers: Vec::new(),
            lease: Lease::default(),
        });
        // Include bounded item/vector bookkeeping even for an empty body.
        let payload = match &item.content {
            ItemContent::Text { text, .. } => text.capacity(),
            _ => unreachable!("metadata retirement only admits proven Text"),
        };
        let bytes = payload
            .saturating_add(item.id.capacity())
            .saturating_add(std::mem::size_of::<chat::Item>())
            .saturating_add(2 * std::mem::size_of::<Arc<chat::Item>>())
            .saturating_add(64);
        if !owned
            .lease
            .resize(owned.lease.bytes().saturating_add(bytes))
        {
            return false;
        }
        #[cfg(test)]
        if let Some(sender) =
            METADATA_WATCH.with(|watch| watch.borrow_mut().remove(&(Arc::as_ptr(item) as usize)))
        {
            owned.watchers.push((Arc::downgrade(item), sender));
        }
        true
    }
    pub(super) fn push(&mut self, item: Arc<chat::Item>) {
        self.0
            .as_mut()
            .expect("reserved metadata retirement")
            .items
            .push(item);
    }
}
impl Drop for MetadataRetirement {
    fn drop(&mut self) {
        if let Some(owned) = self.0.take() {
            if owned.items.is_empty() {
                drop(owned);
            } else {
                #[cfg(test)]
                let observed = !owned.watchers.is_empty();
                enqueue_retirement(Retirement::Metadata(owned));
                // Deterministically expose premature guard release: a wrong
                // pre-Snapshot enqueue must observe that obsolete owner live.
                #[cfg(test)]
                if observed {
                    retirement_barrier();
                }
            }
        }
    }
}

struct Shared {
    data: Option<Box<SharedData>>,
    // Capture admission on the UI thread where the application owns the job.
    // Its future may be polled on another executor thread.
    workers: Arc<Pool>,
}
struct SharedData {
    latest: Mutex<Request>,
    canonical: Mutex<Option<Canonical>>,
    cancelled: AtomicBool,
    // Where this input waits for a parser; see [`Pool`].
    priority: AtomicU64,
    place: Place,
    // Actual request/canonical allocations are destroyed before this lease.
    lease: Arc<Lease>,
    /// How long, in microseconds, this input's last parse took, or 0 before
    /// its first. A growing answer's parses mostly take longer as it grows,
    /// so an update only polls one this says will outlast its budget; see
    /// [`State::settle_staged`]. Every run overwrites it, so one slow parse
    /// skips at most one wait.
    parsed_in: AtomicU64,
}
impl std::ops::Deref for Shared {
    type Target = SharedData;
    fn deref(&self) -> &Self::Target {
        self.data.as_deref().expect("live preparation owner")
    }
}
impl Drop for Shared {
    fn drop(&mut self) {
        if let Some(data) = self.data.take() {
            if RECLAIMING_FLOW.with(std::cell::Cell::get) {
                drop(data);
            } else {
                enqueue_retirement(Retirement::SharedData(data));
            }
        }
    }
}
impl Shared {
    fn new(data: SharedData) -> Self {
        Self {
            data: Some(Box::new(data)),
            workers: workers(),
        }
    }
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

struct Entry {
    shared: Arc<Shared>,
    run: u64,
    running: bool,
    /// What parses this run.
    claim: std::cell::Cell<Claim>,
}
/// What parses an entry's current run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Claim {
    /// Nothing yet.
    Unclaimed,
    /// Its subscription, which may already hold a parser.
    Subscribed,
    /// The update that staged it handed it to a parser (`State::settle_staged`).
    HandedOver,
}

/// Only selected transcript sources are queued. Inputs are shared immutable
/// items, not copied text; source-byte reservations are not RSS estimates.
#[derive(Default)]
pub(super) struct State {
    context: Option<(Target, Option<String>, Option<String>)>,
    entries: HashMap<String, Entry>,
    finished: Arc<Finished>,
    local: Option<(Target, Entry)>,
    local_error: Option<(std::sync::Weak<prompt::LocalSource>, String)>,
    errors: HashMap<String, (std::sync::Weak<chat::Item>, String)>,
    reader_proofs: Arc<HashMap<u64, reader_source::Proof>>,
    labels: Arc<pull_request_links::Labels>,
    provider: Option<Provider>,
    // Cursor into the authoritative selected Snapshot, never another retained
    // source queue. A pump examines at most128 metadata entries per event.
    deferred: Option<usize>,
    last_deferred: bool,
}
impl Drop for State {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Reader-only work shares the parser's source and output admission. It is
/// requested only when a remounted expanded tool has remembered geometry.
pub(super) fn source_bytes(content: &ItemContent) -> Option<usize> {
    CachedItem::prose(content)
        .map(str::len)
        .or_else(|| match content {
            ItemContent::Command {
                command, output, ..
            } => Some(command.len().saturating_add(output.len())),
            ItemContent::Tool { input, output, .. } => {
                Some(input.len().saturating_add(output.len()))
            }
            ItemContent::Changes { changes, .. } => {
                Some(changes.iter().fold(0usize, |bytes, change| {
                    bytes.saturating_add(change.diff.len())
                }))
            }
            ItemContent::WebSearch { query, results } => {
                Some(results.iter().fold(query.len(), |bytes, result| {
                    bytes
                        .saturating_add(result.title.len())
                        .saturating_add(result.url.len())
                        .saturating_add(result.snippet.len())
                }))
            }
            ItemContent::Delivery {
                kind: chat::DeliveryKind::Notice,
                summary,
                body,
                ..
            } => Some(body.len().saturating_add(summary.len())),
            ItemContent::Image {
                path, description, ..
            } => Some(path.len().saturating_add(description.len())),
            _ => None,
        })
}
fn verify_reader(
    identity: u64,
    text: &str,
    proofs: &HashMap<u64, reader_source::Proof>,
    verified: &mut HashMap<u64, (reader_source::Proof, reader_source::Proof)>,
) {
    if let Some(previous) = proofs.get(&identity)
        && let Some(pair) = reader_source::verify_prefix(text, *previous)
    {
        verified.insert(identity, pair);
    }
}
// Match Renderer::items/child exactly, including the nested list and table
// indices. The mutable path is shared throughout the recursive walk.
fn walk_markdown_readers<'a>(
    items: impl IntoIterator<Item = &'a markdown::Item>,
    path: &mut Vec<u32>,
    visit: &mut impl FnMut(&[u32], &Arc<str>, reader_source::Proof),
) {
    for (index, item) in items.into_iter().enumerate() {
        path.push(index as u32);
        walk_markdown_reader(item, path, visit);
        path.pop();
    }
}

fn walk_markdown_reader(
    item: &markdown::Item,
    path: &mut Vec<u32>,
    visit: &mut impl FnMut(&[u32], &Arc<str>, reader_source::Proof),
) {
    match item {
        markdown::Item::CodeBlock {
            source,
            reader_source,
            ..
        } => {
            visit(path, source, reader_source.proof());
        }
        markdown::Item::Quote(items) => walk_markdown_readers(items, path, visit),
        markdown::Item::List { bullets, .. } => {
            for (index, bullet) in bullets.iter().enumerate() {
                let (markdown::Bullet::Point { items } | markdown::Bullet::Task { items, .. }) =
                    bullet;
                path.push(index as u32);
                walk_markdown_readers(items, path, visit);
                path.pop();
            }
        }
        markdown::Item::Table { columns, rows } => {
            let depth = path.len();
            for (column, header) in columns.iter().enumerate() {
                path.extend([0, column as u32]);
                walk_markdown_readers(&header.header, path, visit);
                path.truncate(depth);
            }
            for (row, cells) in rows.iter().enumerate() {
                for (column, cell) in cells.cells.iter().enumerate() {
                    path.extend([row as u32 + 1, column as u32]);
                    walk_markdown_readers(cell, path, visit);
                    path.truncate(depth);
                }
            }
        }
        _ => {}
    }
}

fn verify_markdown_readers<'a>(
    item_id: &str,
    path: &[u32],
    items: impl IntoIterator<Item = &'a markdown::Item>,
    proofs: &HashMap<u64, reader_source::Proof>,
    verified: &mut HashMap<u64, (reader_source::Proof, reader_source::Proof)>,
) {
    if !proofs.is_empty() {
        walk_markdown_readers(items, &mut path.to_vec(), &mut |path, source, _| {
            verify_reader(
                selection::logical_identity(item_id, path),
                source,
                proofs,
                verified,
            );
        });
    }
}

/// Look up bookmarks by their logical identity instead of revisiting every
/// block. The parser tells us which suffix can have changed on a publication.
#[derive(Default)]
struct MarkdownReaders {
    identities: BTreeMap<usize, Vec<u64>>,
    sources: HashMap<u64, (Arc<str>, reader_source::Proof)>,
}
impl MarkdownReaders {
    fn verify(
        &mut self,
        item: &str,
        content: &markdown::Content,
        unchanged: usize,
        proofs: &HashMap<u64, reader_source::Proof>,
        verified: &mut HashMap<u64, (reader_source::Proof, reader_source::Proof)>,
    ) {
        for (_, identities) in self.identities.split_off(&unchanged) {
            for identity in identities {
                self.sources.remove(&identity);
            }
        }
        let mut path = super::prose::ROOT.to_vec();
        path.push(0);
        for (offset, block) in content.iter_from(unchanged).enumerate() {
            let index = unchanged + offset;
            *path.last_mut().expect("root block index") = index as u32;
            walk_markdown_reader(block, &mut path, &mut |path, source, proof| {
                let identity = selection::logical_identity(item, path);
                self.identities.entry(index).or_default().push(identity);
                self.sources.insert(identity, (source.clone(), proof));
            });
        }
        for (identity, previous) in proofs {
            if let Some((source, current)) = self.sources.get(identity)
                && let Some(pair) = if current == previous {
                    Some((*current, *previous))
                } else {
                    reader_source::verify_prefix(source, *previous)
                }
            {
                verified.insert(*identity, pair);
            }
        }
    }
}
/// Bookmarked readers need source verification even while their disclosure is
/// collapsed. Match only this item's exact paths; unrelated bookmarks must not
/// enqueue every collapsed tool in a long transcript.
pub(super) fn has_tool_reader_proofs(
    item: &chat::Item,
    proofs: &HashMap<u64, reader_source::Proof>,
) -> bool {
    let has_path = |path: &[u32]| {
        let logical = selection::logical_identity(&item.id, path);
        [scroll::ReaderAxis::Horizontal, scroll::ReaderAxis::Vertical]
            .into_iter()
            .any(|axis| proofs.contains_key(&scroll::reader_key(logical, axis)))
    };
    match &item.content {
        ItemContent::Command { .. } | ItemContent::Tool { .. } => has_path(&[4]) || has_path(&[5]),
        ItemContent::Changes { changes, .. } => {
            (0..changes.len()).any(|index| has_path(&[6, index as u32]))
        }
        _ => false,
    }
}

fn verify_tool_reader(
    item_id: &str,
    path: &[u32],
    text: &str,
    proofs: &HashMap<u64, reader_source::Proof>,
    verified: &mut HashMap<u64, (reader_source::Proof, reader_source::Proof)>,
) {
    let logical = selection::logical_identity(item_id, path);
    for axis in [scroll::ReaderAxis::Horizontal, scroll::ReaderAxis::Vertical] {
        verify_reader(scroll::reader_key(logical, axis), text, proofs, verified);
    }
}
fn verify_tool_readers(
    item: &chat::Item,
    proofs: &HashMap<u64, reader_source::Proof>,
    verified: &mut HashMap<u64, (reader_source::Proof, reader_source::Proof)>,
) {
    match &item.content {
        ItemContent::Command {
            command, output, ..
        } => {
            verify_tool_reader(&item.id, &[4], command, proofs, verified);
            verify_tool_reader(&item.id, &[5], output, proofs, verified);
        }
        ItemContent::Tool { input, output, .. } => {
            // The input and output are verified as their readers show them,
            // which costs a read of each: only when a reader holds a proof.
            let proven = |path: u32| {
                let logical = selection::logical_identity(&item.id, &[path]);
                [scroll::ReaderAxis::Horizontal, scroll::ReaderAxis::Vertical]
                    .into_iter()
                    .any(|axis| proofs.contains_key(&scroll::reader_key(logical, axis)))
            };
            if proven(4) {
                let (input, _) = tool_text::tool_input(input);
                verify_tool_reader(&item.id, &[4], &input, proofs, verified);
            }
            if proven(5) {
                let (output, _) = tool_text::tool_output(output);
                verify_tool_reader(&item.id, &[5], &output, proofs, verified);
            }
        }
        ItemContent::Changes { changes, .. } => {
            for (index, change) in changes.iter().enumerate() {
                verify_tool_reader(&item.id, &[6, index as u32], &change.diff, proofs, verified);
            }
        }
        _ => {}
    }
}

fn same_kind(previous: &chat::Item, current: &chat::Item) -> bool {
    if previous.role != current.role {
        return false;
    }
    match (&previous.content, &current.content) {
        (
            ItemContent::Text {
                thinking: a,
                phase: x,
                ..
            },
            ItemContent::Text {
                thinking: b,
                phase: y,
                ..
            },
        ) => a == b && x == y,
        (ItemContent::Delivery { kind: a, .. }, ItemContent::Delivery { kind: b, .. }) => a == b,
        _ => false,
    }
}

impl State {
    pub(super) fn clear_local(&mut self) {
        if let Some((_, entry)) = self.local.take() {
            entry.shared.cancel();
            retire_shared(entry.shared);
            notify_available();
        }
    }
    pub(super) fn stage_local(
        &mut self,
        target: Target,
        source: &Arc<prompt::LocalSource>,
        theme: crate::settings::SyntaxTheme,
    ) {
        if self
            .local_error
            .as_ref()
            .is_some_and(|(previous, _)| previous.as_ptr() == Arc::as_ptr(source))
        {
            return;
        }
        self.local_error = None;
        if source.allocation() > QUEUED_BYTES {
            self.clear_local();
            self.local_error = Some((
                Arc::downgrade(source),
                "This queued message is too large to display.".into(),
            ));
            return;
        }
        if self.local.as_ref().is_some_and(|(current, entry)| {
            let latest = entry
                .shared
                .latest
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *current == target
                && latest.theme == theme
                && Arc::ptr_eq(&latest.labels, &self.labels)
                && matches!(&latest.input, Input::Local(previous) if Arc::ptr_eq(previous, source))
        }) {
            return;
        }
        self.clear_local();
        if self.entries.len() >= QUEUED_ITEMS {
            return;
        }
        let lease = {
            let mut retained = source.lease.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(lease) = &*retained {
                lease.clone()
            } else {
                let lease = Arc::new(Lease::default());
                if !lease.resize(source.allocation()) {
                    return;
                }
                *retained = Some(lease.clone());
                lease
            }
        };
        self.local = Some((
            target,
            Entry {
                run: next_attempt(),
                running: true,
                claim: std::cell::Cell::new(Claim::Unclaimed),
                shared: Arc::new(Shared::new(SharedData {
                    latest: Mutex::new(Request {
                        input: Input::Local(source.clone()),
                        prose_start: ProseStart::Markdown,
                        reference_rows: None,
                        provider: Provider::Claude,
                        growing: false,
                        version: 1,
                        theme,
                        reader_proofs: Arc::default(),
                        // The prompt just sent reads its links as the
                        // transcript does, so they don't change on arrival.
                        labels: self.labels.clone(),
                    }),
                    // The prompt just sent shows where the reader is, so it
                    // ranks with the growing answer, and like it never takes
                    // the last parser while history waits: a short wait
                    // behind one history parse, rather than none left for it.
                    priority: AtomicU64::new(TAIL),
                    place: Place::default(),
                    canonical: Mutex::default(),
                    cancelled: AtomicBool::new(false),
                    lease,
                    parsed_in: AtomicU64::new(0),
                })),
            },
        ));
    }
    pub(super) fn accept_local(
        &mut self,
        target: Target,
        run: u64,
        source: &Arc<prompt::LocalSource>,
        ready: Ready,
    ) -> Option<Prepared> {
        let (current, entry) = self.local.as_ref()?;
        let latest = entry
            .shared
            .latest
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *current != target
            || entry.run != run
            || entry.shared.cancelled.load(Ordering::Acquire)
            || !matches!(&latest.input, Input::Local(previous) if Arc::ptr_eq(previous, source))
        {
            return None;
        }
        let result = ready.0.0.lock().unwrap_or_else(|e| e.into_inner()).take()?;
        let prepared = match result {
            Ok(prepared) => prepared,
            Err(error) => {
                drop(latest);
                self.clear_local();
                self.local_error = Some((Arc::downgrade(source), error));
                return None;
            }
        };
        if prepared.request.version != latest.version
            || !matches!(&prepared.request.input, Input::Local(previous) if Arc::ptr_eq(previous, source))
        {
            prepared.discard();
            return None;
        }
        drop(latest);
        self.clear_local();
        Some(prepared)
    }

    pub(super) fn set_reader_proofs(&mut self, proofs: Arc<HashMap<u64, reader_source::Proof>>) {
        self.reader_proofs = proofs;
    }
    /// How pull request links read in what is parsed from now on, including
    /// what is staged but not yet started, so a long transcript staged just
    /// before the labels arrive is parsed once. A publication already parsed,
    /// or being parsed, keeps its labels until it changes or is
    /// [forgotten](Self::forget); the caller relabels it on arrival.
    pub(super) fn set_labels(&mut self, labels: Arc<pull_request_links::Labels>) {
        for entry in self
            .entries
            .values()
            .chain(self.local.as_ref().map(|(_, entry)| entry))
        {
            entry
                .shared
                .latest
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .labels = labels.clone();
        }
        self.labels = labels;
    }
    /// Drops `id`'s preparation, running or done, so that staging it again
    /// parses its whole text afresh.
    pub(super) fn forget(&mut self, id: &str) {
        if let Some(entry) = self.entries.get(id) {
            entry.shared.cancel();
        }
        self.remove(id);
    }
    pub(super) fn clear(&mut self) {
        self.clear_local();
        for (_, entry) in self.entries.drain() {
            entry.shared.cancel();
            retire_shared(entry.shared);
        }
        drop(self.finished.take());
        self.errors.clear();
        self.local_error = None;
        self.context = None;
        self.deferred = None;
        self.last_deferred = false;
    }
    #[cfg(test)]
    pub(super) fn context(
        &mut self,
        target: Target,
        session: Option<&str>,
        selected: Option<&str>,
        items: &[Arc<chat::Item>],
    ) -> bool {
        self.sync_context(
            target,
            session,
            selected,
            items.iter().map(|item| item.id.as_str()).collect(),
        )
    }

    pub(super) fn sync_context(
        &mut self,
        target: Target,
        session: Option<&str>,
        selected: Option<&str>,
        ids: HashSet<&str>,
    ) -> bool {
        let context = (
            target,
            session.map(str::to_owned),
            selected.map(str::to_owned),
        );
        let changed = self.context.as_ref() != Some(&context);
        if changed {
            let local = self.local.take();
            self.clear();
            self.local = local;
            if self
                .local
                .as_ref()
                .is_some_and(|(current, _)| *current != target)
            {
                self.clear_local();
            }
            self.context = Some(context);
        }
        self.entries.retain(|id, entry| {
            let retain = ids.contains(id.as_str());
            if !retain {
                entry.shared.cancel();
                retire_shared(entry.shared.clone());
            }
            retain
        });
        self.errors.retain(|id, _| ids.contains(id.as_str()));
        changed
    }
    fn remove(&mut self, id: &str) {
        if let Some(entry) = self.entries.remove(id) {
            retire_shared(entry.shared);
            notify_available();
        }
    }
    pub(super) fn waiting(&self) -> bool {
        self.deferred.is_some()
    }
    /// Whether a whole pass over `target`'s transcript would still find work,
    /// though nothing new was published: rows are waiting for a pass, none was
    /// made since everything staged was dropped, or some still parse, whose
    /// turns then follow where the reader is now.
    pub(super) fn owes_pass(&self, target: Target) -> bool {
        self.waiting()
            || self
                .context
                .as_ref()
                .is_none_or(|(current, ..)| *current != target)
            || self.entries.values().any(|entry| entry.running)
    }
    pub(super) fn take_deferred(&mut self) -> Option<usize> {
        self.deferred.take()
    }
    pub(super) fn defer(&mut self, index: usize) {
        self.deferred = Some(self.deferred.map_or(index, |old| old.min(index)));
    }
    pub(super) fn reschedule(&self) {
        notify_available();
    }
    pub(super) fn was_deferred(&self) -> bool {
        self.last_deferred
    }
    pub(super) fn set_provider(&mut self, provider: Provider) {
        if self.provider.is_some_and(|old| old != provider) {
            self.clear();
        }
        self.provider = Some(provider);
    }
    pub(super) fn contains(&self, id: &str) -> bool {
        self.entries.contains_key(id)
    }
    /// Whether the current worker input already has an accepted presentation.
    pub(super) fn is_idle(&self, id: &str) -> bool {
        self.entries.get(id).is_some_and(|entry| !entry.running)
    }
    /// Rank a staged item's wait for a parser: lower ranks are parsed first.
    /// One already waiting moves to its new place; one already parsing keeps
    /// its parser.
    pub(super) fn rank(&self, id: &str, rank: u64) {
        if let Some(entry) = self.entries.get(id) {
            entry
                .shared
                .workers
                .rank(&entry.shared.priority, &entry.shared.place, rank);
        }
    }
    /// The capacity of the unfinished lines `id`'s parser keeps for its next
    /// append. A growing answer's parser lives here, on its preparation, and
    /// its presentations carry none of that scratch.
    #[cfg(test)]
    pub(super) fn parser_scratch_for_test(&self, id: &str) -> Option<usize> {
        let entry = self.entries.get(id)?;
        let canonical = entry.shared.canonical.lock().unwrap();
        canonical
            .as_ref()
            .map(|canonical| canonical.parsed.source.retained_tail_capacity())
    }
    /// The owner of `id`'s preparation, its parser included, so a test can
    /// tell when it has been destroyed rather than only removed from here.
    #[cfg(test)]
    pub(super) fn owner_for_test(&self, id: &str) -> Option<std::sync::Weak<dyn std::any::Any>> {
        let owner: Arc<dyn std::any::Any> = self.entries.get(id)?.shared.clone();
        Some(Arc::downgrade(&owner))
    }
    /// Whether a parser has `id`, given to it by the update that staged it.
    #[cfg(test)]
    pub(super) fn handed_over_for_test(&self, id: &str) -> bool {
        self.entries
            .get(id)
            .is_some_and(|entry| entry.running && entry.claim.get() == Claim::HandedOver)
    }
    #[cfg(test)]
    pub(super) fn growing_canonical_for_test(&self, item: &Arc<chat::Item>) -> Option<usize> {
        let entry = self.entries.get(&item.id)?;
        let latest = entry.shared.latest.lock().unwrap();
        if entry.running
            || !latest.growing
            || !latest
                .input
                .transcript()
                .is_some_and(|previous| Arc::ptr_eq(previous, item))
            || entry.shared.cancelled.load(Ordering::Acquire)
        {
            return None;
        }
        entry
            .shared
            .canonical
            .lock()
            .unwrap()
            .as_ref()
            .filter(|canonical| {
                canonical.parsed.markdown.has_open_fence_for_test() && !canonical.fences.is_empty()
            })
            .map(|canonical| canonical.parsed.markdown.parsed_work_bytes())
    }
    #[cfg(test)]
    pub(super) fn queued_bytes(&self) -> usize {
        self.entries
            .values()
            .map(|entry| entry.shared.lease.bytes())
            .chain(
                self.local
                    .iter()
                    .map(|(_, entry)| entry.shared.lease.bytes()),
            )
            .sum()
    }
    pub(super) fn error(&self) -> Option<&str> {
        self.errors
            .values()
            .next()
            .map(|(_, error)| error.as_str())
            .or_else(|| {
                self.local_error
                    .as_ref()
                    .filter(|(source, _)| source.strong_count() != 0)
                    .map(|(_, error)| error.as_str())
            })
    }
    pub(super) fn retry(&mut self) {
        self.errors.clear();
        self.local_error = None;
    }

    #[cfg(test)]
    pub(super) fn stage(
        &mut self,
        item: &Arc<chat::Item>,
        growing: bool,
        theme: crate::settings::SyntaxTheme,
        append: impl Fn(&Arc<chat::Item>, &Arc<chat::Item>) -> bool,
    ) -> bool {
        self.stage_reusing(
            (&item.id, item, ProseStart::Markdown, None),
            growing,
            theme,
            append,
            syntax_fences::WorkerFences::default,
        )
    }

    /// `append` is proof from the immutable source publication, not a tail
    /// digest or a guessed matching item ID. An unproven replacement starts a
    /// new lineage and cancels both queued and currently parsing old input.
    pub(super) fn stage_reusing(
        &mut self,
        (key, item, prose_start, reference_rows): (
            &str,
            &Arc<chat::Item>,
            ProseStart,
            Option<Arc<super::logical_prose::ReferenceRows>>,
        ),
        growing: bool,
        theme: crate::settings::SyntaxTheme,
        append: impl Fn(&Arc<chat::Item>, &Arc<chat::Item>) -> bool,
        reusable: impl FnOnce() -> syntax_fences::WorkerFences,
    ) -> bool {
        self.last_deferred = false;
        let Some(bytes) = source_bytes(&item.content) else {
            return false;
        };
        if self
            .errors
            .get(key)
            .is_some_and(|(old, _)| old.as_ptr() == Arc::as_ptr(item))
        {
            return false;
        }
        self.errors.remove(key);
        if bytes > QUEUED_BYTES
            || (bytes > SOURCE_BYTES && CachedItem::prose(&item.content).is_some())
        {
            if let Some(entry) = self.entries.get(key) {
                entry.shared.cancel();
            }
            self.remove(key);
            self.errors.insert(
                key.to_owned(),
                (
                    Arc::downgrade(item),
                    "This message is too large to display.".into(),
                ),
            );
            return true;
        }
        if let Some(entry) = self.entries.get_mut(key) {
            let mut latest = entry
                .shared
                .latest
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let same = latest
                .input
                .transcript()
                .is_some_and(|previous| Arc::ptr_eq(previous, item));
            let same_context = latest.prose_start == prose_start
                && match (&latest.reference_rows, &reference_rows) {
                    (None, None) => true,
                    (Some(previous), Some(current)) => Arc::ptr_eq(previous, current),
                    _ => false,
                };
            if same && latest.growing == growing && latest.theme == theme && same_context {
                return false;
            }
            if latest.theme == theme
                && same_context
                && (same
                    || (latest.input.transcript().is_some_and(|previous| {
                        same_kind(previous, item) && append(previous, item)
                    })))
                && entry.shared.lease.resize(bytes)
            {
                *latest = Request {
                    input: Input::Transcript(item.clone()),
                    prose_start,
                    reference_rows,
                    provider: self.provider.unwrap_or(Provider::Claude),
                    growing,
                    version: latest.version.wrapping_add(1),
                    theme,
                    reader_proofs: self.reader_proofs.clone(),
                    labels: self.labels.clone(),
                };
                if !entry.running {
                    entry.run = next_attempt();
                    entry.running = true;
                    entry.claim.set(Claim::Unclaimed);
                }
                return false;
            }
            entry.shared.cancel();
        }
        self.remove(key);
        let lease = Arc::new(Lease::default());
        if self
            .entries
            .len()
            .saturating_add(usize::from(self.local.is_some()))
            >= QUEUED_ITEMS
            || !lease.resize(bytes)
        {
            // A valid source waits in the selected Snapshot. Saturation is
            // temporary backpressure, never a sticky same-Arc parse error.
            self.last_deferred = true;
            return true;
        }
        self.entries.insert(
            key.to_owned(),
            Entry {
                run: next_attempt(),
                running: true,
                claim: std::cell::Cell::new(Claim::Unclaimed),
                shared: Arc::new(Shared::new(SharedData {
                    latest: Mutex::new(Request {
                        input: Input::Transcript(item.clone()),
                        prose_start,
                        reference_rows,
                        provider: self.provider.unwrap_or(Provider::Claude),
                        growing,
                        version: 1,
                        theme,
                        reader_proofs: self.reader_proofs.clone(),
                        labels: self.labels.clone(),
                    }),
                    priority: AtomicU64::new(UNRANKED),
                    place: Place::default(),
                    canonical: Mutex::new(Some(Canonical {
                        fences: reusable(),
                        ..Canonical::default()
                    })),
                    cancelled: AtomicBool::new(false),
                    lease,
                    parsed_in: AtomicU64::new(0),
                })),
            },
        );
        true
    }

    /// The caller already proved an authenticated equal-body Text publication
    /// in this exact selected context. A running/finalizing parser cannot be
    /// relabeled; only its accepted idle canonical input may follow metadata.
    pub(super) fn retarget_metadata(
        &mut self,
        previous: &Arc<chat::Item>,
        current: &Arc<chat::Item>,
        growing: bool,
        theme: crate::settings::SyntaxTheme,
        preparing: bool,
        provisional: bool,
        retired: &mut MetadataRetirement,
    ) -> bool {
        if let Some(entry) = self.entries.get_mut(&current.id) {
            if entry.running || entry.shared.cancelled.load(Ordering::Acquire) {
                return false;
            }
            let mut latest = entry
                .shared
                .latest
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !latest
                .input
                .transcript()
                .is_some_and(|old| Arc::ptr_eq(old, previous))
                || latest.growing != growing
                || latest.theme != theme
                || self.provider != Some(latest.provider)
                || !retired.reserve(previous)
            {
                return false;
            }
            let Input::Transcript(previous) =
                std::mem::replace(&mut latest.input, Input::Transcript(current.clone()))
            else {
                unreachable!("transcript entry")
            };
            retired.push(previous);
            true
        } else {
            !preparing && !growing && !provisional && retired.reserve(previous)
        }
    }

    /// Parse what this update staged for the transcript now, on the parsers
    /// that are free, and wait up to `budget` in all for them, so the update
    /// that staged them can also install them.
    ///
    /// A streamed chunk otherwise costs two updates and two frames: the
    /// wake that stages the publication draws the old text while its parse
    /// runs, and the prepared message draws again. That holds for every
    /// message a publication brings, not only the growing answer: a step that
    /// adds a message and then a tool call leaves the message behind the
    /// newest row before it is ever parsed. A parse usually takes well under
    /// a millisecond, far less than the frame between them. A parse that
    /// outlasts the budget keeps going, and the window is told of it as of
    /// any other.
    ///
    /// Only ranked inputs no subscription has seen yet are taken, best rank
    /// first, and only while a parser is free with nobody queued for it, so
    /// nothing waiting is overtaken. Besides the growing answer, whose
    /// parse picks up where its last one ended, only sources up to
    /// [`SETTLED_BYTES`] are waited for; larger ones parse in their turn.
    ///
    /// Returns what has finished, for the caller to install.
    pub(super) fn settle_staged(&mut self, budget: Duration) -> Vec<Output> {
        self.settle(budget, SETTLED_BYTES)
    }

    /// The same for the messages a chat comes into view with, whatever their
    /// size: there is nothing to show without them.
    pub(super) fn settle_opening(&mut self, budget: Duration) -> Vec<Output> {
        self.settle(budget, SOURCE_BYTES)
    }

    /// Takes finished sources of up to `largest` bytes; see
    /// [`Self::settle_staged`].
    fn settle(&mut self, budget: Duration, largest: usize) -> Vec<Output> {
        // Outside the application's executor (as in most tests) the
        // subscriptions parse them.
        let Ok(executor) = tokio::runtime::Handle::try_current() else {
            return Vec::new();
        };
        let mut staged: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, entry)| {
                // A run its subscription has seen may already be parsing.
                entry.running
                    && entry.claim.get() == Claim::Unclaimed
                    && !entry.shared.cancelled.load(Ordering::Relaxed)
                    && match entry.shared.priority.load(Ordering::Relaxed) {
                        UNRANKED => false,
                        TAIL => true,
                        _ => entry.shared.lease.bytes() <= largest,
                    }
            })
            .map(|(id, entry)| (entry.shared.priority.load(Ordering::Relaxed), id, entry))
            .collect();
        staged.sort_unstable_by(|(a, a_id, _), (b, b_id, _)| a.cmp(b).then_with(|| a_id.cmp(b_id)));
        let told = self.finished.hold_back();
        let mut awaited = Vec::new();
        for (rank, id, entry) in staged {
            let Some(permit) = entry.shared.workers.try_acquire_free(rank == TAIL) else {
                break;
            };
            entry.claim.set(Claim::HandedOver);
            // Read before the parse can record this run's own time. A parse
            // that took longer than the budget last time takes longer still
            // now: waiting for it would hold the update for the whole budget
            // and still leave it to arrive on its own.
            if Duration::from_micros(entry.shared.parsed_in.load(Ordering::Relaxed)) <= budget {
                awaited.push(entry.run);
            }
            executor.spawn_blocking({
                let finished = self.finished.clone();
                let shared = entry.shared.clone();
                let (id, run) = (id.clone(), entry.run);
                move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        execute(shared, permit)
                    }))
                    .unwrap_or_else(|_| {
                        Err("A message could not be loaded. Retry loading it.".into())
                    });
                    finished.add(id, run, result);
                }
            });
        }
        self.finished.take_with(&awaited, budget, told)
    }

    /// The parses that finished since the window last took them.
    pub(super) fn take_finished(&self) -> Vec<Output> {
        self.finished.take()
    }

    /// The handed-over parse of `run` was not accepted, so the run parses
    /// again once a subscription or another wake picks it up.
    pub(super) fn unclaim(&self, id: &str, run: u64) {
        if let Some(entry) = self.entries.get(id)
            && entry.run == run
            && entry.claim.get() == Claim::HandedOver
        {
            entry.claim.set(Claim::Unclaimed);
        }
    }

    /// Tells the window of finished parses, while there are any to come.
    pub(super) fn arrivals(&self, target: Target) -> Option<Subscription<Message>> {
        let expected = self.entries.values().any(|entry| entry.running)
            || !self.finished.lock().outputs.is_empty();
        expected.then(|| {
            let finished = self.finished.clone();
            Subscription::run_with(Arrivals { target, finished }, arrivals)
        })
    }

    pub(super) fn subscriptions(&self, target: Target) -> Vec<Subscription<Message>> {
        // A chat hidden before the window took a finished parse still has it
        // on its return, and needs no second one.
        let finished = self.finished.lock();
        let mut subscriptions: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, entry)| {
                entry.running
                    && entry.claim.get() != Claim::HandedOver
                    && !finished.holds(entry.run)
            })
            .map(|(id, entry)| {
                entry.claim.set(Claim::Subscribed);
                Subscription::run_with(
                    Job {
                        target,
                        input: Some((id.clone(), self.finished.clone())),
                        run: entry.run,
                        shared: entry.shared.clone(),
                    },
                    stream,
                )
            })
            .collect();
        drop(finished);
        if let Some((current, entry)) = &self.local
            && *current == target
            && entry.running
        {
            subscriptions.push(Subscription::run_with(
                Job {
                    target,
                    input: None,
                    run: entry.run,
                    shared: entry.shared.clone(),
                },
                stream,
            ));
        }
        subscriptions
    }

    pub(super) fn accept(
        &mut self,
        target: Target,
        id: &str,
        run: u64,
        ready: Ready,
    ) -> Option<Prepared> {
        let entry = self.entries.get_mut(id)?;
        if entry.run != run
            || self
                .context
                .as_ref()
                .is_none_or(|(current, _, _)| *current != target)
            || entry.shared.cancelled.load(Ordering::Relaxed)
        {
            return None;
        }
        let result = ready.0.0.lock().unwrap_or_else(|e| e.into_inner()).take()?;
        let prepared = match result {
            Ok(prepared) => prepared,
            Err(error) => {
                let item = entry
                    .shared
                    .latest
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .input
                    .transcript()
                    .expect("transcript entry")
                    .clone();
                entry.shared.cancel();
                self.remove(id);
                self.errors
                    .insert(id.into(), (Arc::downgrade(&item), error));
                return None;
            }
        };
        let latest = entry
            .shared
            .latest
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if latest.version != prepared.request.version {
            // Every intervening transition preserved this exact append
            // lineage. Publish useful progress and coalesce one newer job.
            entry.run = next_attempt();
            entry.running = true;
        } else {
            entry.running = false;
        }
        entry.claim.set(Claim::Unclaimed);
        let finished = !latest.growing && latest.version == prepared.request.version;
        drop(latest);
        if finished {
            self.remove(id);
        }
        Some(prepared)
    }
}

pub(super) struct Prepared {
    request: Request,
    pub(super) parsed: Parsed,
    /// The pull requests the prepared text links to or mentions by number.
    links: Arc<[pull_request_links::Named]>,
    document: prose_document::Data,
    reasoning: Option<super::reasoning::Preview>,
    message_preview: Option<String>,
    prompt: Option<Box<prompt::Prepared>>,
    literal: Option<literal_content::Prepared>,
    coordination: Option<coordination::Prepared>,
    fences: syntax_fences::Fences,
    reader_verifications: HashMap<u64, (reader_source::Proof, reader_source::Proof)>,
    prepared_tools: Option<Arc<tool_text::PreparedSources>>,
    #[cfg(test)]
    syntax_work: (usize, usize),
    // Retain the source lease through queued output as well as execution.
    // Evicting State cannot make the global counter forget this input owner.
    _owner: Arc<Shared>,
    // Hold admission until there is room among what waits for the window, or
    // through UI consumption for a prompt just sent: completed outputs cannot
    // build an unbounded queue while a busy UI has yet to take them.
    permit: Option<Permit>,
}
impl Prepared {
    pub(super) fn install_local(mut self, presentation: &mut prompt::LocalPresentation) {
        let previous = std::mem::replace(&mut presentation.prepared, self.prompt.take());
        presentation.revision = CachedItem::next_revision();
        if let Some(previous) = previous {
            retire_prompt(previous);
        }
        self.discard();
    }
    pub(super) fn is_coordination(&self) -> bool {
        self.coordination.is_some()
    }
    /// The labels the text was parsed with.
    pub(super) fn labels(&self) -> &Arc<pull_request_links::Labels> {
        &self.request.labels
    }
    pub(super) fn item(&self) -> &Arc<chat::Item> {
        self.request.input.transcript().expect("transcript output")
    }
    pub(super) fn discard(self) {
        retire(Retired {
            _parsed: self.parsed,
            _document: Some(self.document),
            _coordination: self.coordination,
            _prompt: self.prompt,
            _literal: self.literal,
            _fences: self.fences,
            _item: self.request.input.transcript().cloned(),
            _local: match self.request.input {
                Input::Local(source) => Some(source),
                _ => None,
            },
            _prepared_tools: self.prepared_tools,
            _owner: self._owner,
            _permit: self.permit,
        });
    }
    pub(super) fn install(self, cached: &mut CachedItem, managed: bool, expanded: bool) {
        cached
            .reader_memory
            .verified_readers(cached.reader_context.as_deref(), self.reader_verifications);
        let previous_prompt = std::mem::replace(&mut cached.prompt, self.prompt);
        let previous_literal = cached.literal.take();
        let previous_tools = cached.prepared_tools.take();
        let previous_coordination = cached.coordination.take();
        if CachedItem::prose(
            &self
                .request
                .input
                .transcript()
                .expect("transcript output")
                .content,
        )
        .is_none()
        {
            let mut previous = std::mem::replace(
                cached,
                CachedItem::preparing(
                    self.request.input.transcript().expect("transcript output"),
                    self.request.theme,
                ),
            );
            previous.item = Some(
                self.request
                    .input
                    .transcript()
                    .expect("transcript output")
                    .clone(),
            );
            previous.prepared_tools.clone_from(&self.prepared_tools);
            // The retained item now names the new content, so a title read
            // from the old one must not pass for it.
            previous.title = None;
            *cached = CachedItem::updated(
                &self
                    .request
                    .input
                    .transcript()
                    .expect("transcript output")
                    .content,
                self.request.theme,
                Some(previous),
                expanded,
                false,
                None,
            );
        }
        // Move the old owned parser containers out before replacing them:
        // their destructors may visit thousands of blocks and free code.
        cached.document = Some(prose_document::Document::new(
            self.document,
            retire_document,
        ));
        cached.reasoning = self.reasoning;
        cached.message_preview = self.message_preview;
        cached.literal = self.literal.map(literal_content::Prepared::install);
        drop(previous_literal);
        cached.coordination = self
            .coordination
            .map(|prepared| Box::new(coordination::Coordinated::from_prepared(prepared)));
        drop(previous_coordination);
        let retired = Retired {
            _document: None,
            _coordination: None,
            _prompt: previous_prompt,
            _literal: None,
            _parsed: Parsed {
                source: std::mem::replace(&mut cached.source, self.parsed.source),
                markdown: std::mem::replace(&mut cached.markdown, self.parsed.markdown),
            },
            _fences: std::mem::replace(&mut cached.fences, self.fences),
            _item: cached.item.replace(
                self.request
                    .input
                    .transcript()
                    .expect("transcript output")
                    .clone(),
            ),
            _local: None,
            _prepared_tools: previous_tools,
            _owner: self._owner,
            _permit: self.permit,
        };
        cached.token = ChangeToken::of(
            &self
                .request
                .input
                .transcript()
                .expect("transcript output")
                .content,
        );
        cached.pull_request_links = self.links;
        cached.prose_start = self.request.prose_start;
        cached.reference_rows = self.request.reference_rows.as_ref().map(Arc::downgrade);
        cached.preparing = self.request.growing || managed;
        cached.prepared_while_growing = self.request.growing;
        cached.placeholder = false;
        cached.revision = CachedItem::next_revision();
        retire(retired);
    }
}

/// A single background reclaimer drops only Send data. An output that still
/// has its parser's permit keeps it through retirement; detached canonical
/// owners retain their existing source/item admission until dropped.
/// Reader Rc state and renderer trees never leave the event thread.
struct Retired {
    _parsed: Parsed,
    _document: Option<prose_document::Data>,
    _coordination: Option<coordination::Prepared>,
    _prompt: Option<Box<prompt::Prepared>>,
    _literal: Option<literal_content::Prepared>,
    _fences: syntax_fences::Fences,
    _item: Option<Arc<chat::Item>>,
    _local: Option<Arc<prompt::LocalSource>>,
    _prepared_tools: Option<Arc<tool_text::PreparedSources>>,
    _owner: Arc<Shared>,
    // Declared last so retirement completes before the next parser is admitted.
    _permit: Option<Permit>,
}
#[allow(dead_code)] // Fields deliberately retain owned allocations until background drop.
pub(super) struct Presentation {
    pub(super) parsed: Parsed,
    pub(super) fences: syntax_fences::Fences,
    pub(super) item: Option<Arc<chat::Item>>,
    pub(super) prepared_tools: Option<Arc<tool_text::PreparedSources>>,
    pub(super) prompt: Option<Box<prompt::Prepared>>,
}

enum Retirement {
    Catalog(Box<selection::CatalogData>),
    Metadata(MetadataItems),
    Find(find_navigation::RetiredWork),
    LocalText(RawLocal),
    Prompt(Box<prompt::Prepared>),
    Literal(literal_content::Prepared),
    FlowSource(Box<flow_layout::RawSource>),
    FlowOutput(flow_layout::OutputRetirement),
    Document(prose_document::Data),
    Coordination(Box<coordination::Prepared>),
    Styles(syntax_fences::Fences),
    Geometry(
        Box<flow_layout::Geometry>,
        Option<Arc<flow_layout::OutputAdmission>>,
    ),
    Presentation(Box<Presentation>),
    Installed(Box<Retired>),
    // Keep the existing queued-source lease until canonical parser/source
    // destructors finish, including cancelled/hidden sources without output.
    Detached(Arc<Shared>),
    SharedData(Box<SharedData>),
    Barrier(std::sync::mpsc::Sender<std::thread::ThreadId>),
    #[cfg(test)]
    Hold(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>),
}
thread_local! {
    // Only the process-owned raw-payload reclaimer sets this. A final shared
    // Flow guard can be released by a retired Geometry; destroy its source and
    // slot inline there, before an already queued generation barrier.
    static RECLAIMING_FLOW: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
pub(super) struct RawLocal {
    pub(super) text: String,
    #[cfg(test)]
    pub(super) disposed: Option<std::sync::mpsc::Sender<(std::thread::ThreadId, usize)>>,
    // Same admitted source reservation, released after the actual String.
    #[allow(dead_code)]
    pub(super) lease: Option<Arc<Lease>>,
}
impl Drop for RawLocal {
    fn drop(&mut self) {
        let text = std::mem::take(&mut self.text);
        #[cfg(test)]
        let bytes = text.len();
        drop(text);
        #[cfg(test)]
        if let Some(disposed) = self.disposed.take() {
            let _ = disposed.send((std::thread::current().id(), bytes));
        }
    }
}
pub(super) fn retire_local_text(text: RawLocal) {
    if RECLAIMING_FLOW.with(std::cell::Cell::get) {
        drop(text);
    } else {
        enqueue_retirement(Retirement::LocalText(text));
    }
}
pub(super) fn retire_catalog(data: Box<selection::CatalogData>) {
    if RECLAIMING_FLOW.with(std::cell::Cell::get) {
        drop(data);
    } else {
        enqueue_retirement(Retirement::Catalog(data));
    }
}
pub(super) fn retire_prompt(prompt: Box<prompt::Prepared>) {
    if RECLAIMING_FLOW.with(std::cell::Cell::get) {
        drop(prompt);
    } else {
        enqueue_retirement(Retirement::Prompt(prompt));
    }
}
pub(super) fn reclaiming_find() -> bool {
    RECLAIMING_FLOW.with(std::cell::Cell::get)
}
pub(super) fn retire_literal(prepared: literal_content::Prepared) {
    if RECLAIMING_FLOW.with(std::cell::Cell::get) {
        drop(prepared);
    } else {
        enqueue_retirement(Retirement::Literal(prepared));
    }
}
pub(super) fn retire_find(work: find_navigation::RetiredWork) {
    enqueue_retirement(Retirement::Find(work));
}
pub(super) fn retire_flow_source(source: flow_layout::RawSource) {
    if RECLAIMING_FLOW.with(std::cell::Cell::get) {
        drop(source);
    } else {
        enqueue_retirement(Retirement::FlowSource(Box::new(source)));
    }
}
pub(super) fn retire_flow_output(output: flow_layout::OutputRetirement) {
    if RECLAIMING_FLOW.with(std::cell::Cell::get) {
        drop(output);
    } else {
        enqueue_retirement(Retirement::FlowOutput(output));
    }
}
pub(super) fn retire_styles(fences: syntax_fences::Fences) {
    enqueue_retirement(Retirement::Styles(fences));
}
pub(super) fn retire_coordination(prepared: coordination::Prepared) {
    enqueue_retirement(Retirement::Coordination(Box::new(prepared)));
}
pub(super) fn retire_document(document: prose_document::Data) {
    enqueue_retirement(Retirement::Document(document));
}
pub(super) fn retire_geometry(
    geometry: Box<flow_layout::Geometry>,
    admission: Option<Arc<flow_layout::OutputAdmission>>,
) {
    enqueue_retirement(Retirement::Geometry(geometry, admission));
}
pub(super) fn retire_presentation(presentation: Presentation) {
    enqueue_retirement(Retirement::Presentation(Box::new(presentation)));
}
fn retire_shared(shared: Arc<Shared>) {
    enqueue_retirement(Retirement::Detached(shared));
}
fn retire(retired: Retired) {
    enqueue_retirement(Retirement::Installed(Box::new(retired)));
}
// Ownership already resident in the active graph may retire as one batch.
// Worker producers fence reclamation before allocating another generation, so
// repeated hide/reveal cannot add generations behind an unfinished batch. The
// queue is process-owned: a stopped worker never falls back to UI destruction.
struct Reclaimer {
    pending: Mutex<std::collections::VecDeque<Retirement>>,
    wake: std::sync::Condvar,
}
static RETIRING: AtomicUsize = AtomicUsize::new(0);
/// Pending retirement items before workers fence reclamation. Below this
/// watermark, concurrent streaming parsers and Flow workers do not serialize
/// behind the single retirement thread on every delta.
const RETIREMENT_WATERMARK: usize = 32;
/// Reserved source-byte watermark (half of [`QUEUED_BYTES`]) above which
/// workers fence reclamation to release queued leases promptly.
const RETIREMENT_BYTES_WATERMARK: usize = QUEUED_BYTES / 2;
#[cfg(test)]
static RETIREMENT_HELD: AtomicUsize = AtomicUsize::new(0);
fn enqueue_retirement(retired: Retirement) {
    static RETIRE: std::sync::OnceLock<Arc<Reclaimer>> = std::sync::OnceLock::new();
    let reclaimer = RETIRE.get_or_init(|| {
        let owner = Arc::new(Reclaimer { pending: Mutex::default(), wake: std::sync::Condvar::new() });
        let worker = owner.clone();
        std::thread::Builder::new().name("chat-presentation-retire".into()).spawn(move || {
          RECLAIMING_FLOW.with(|reclaiming| reclaiming.set(true));
          loop {
            let retired = {
                let mut pending = worker.pending.lock().unwrap_or_else(|e| e.into_inner());
                while pending.is_empty() {
                    pending = worker.wake.wait(pending).unwrap_or_else(|e| e.into_inner());
                }
                pending.pop_front().expect("queued retirement")
            };
            match retired {
                Retirement::Catalog(data) => drop(data),
                Retirement::Metadata(owned) => drop(owned),
                Retirement::Find(work) => drop(work),
                Retirement::LocalText(text) => drop(text),
                Retirement::Prompt(prompt) => drop(prompt),
                Retirement::Literal(prepared)=>drop(prepared),
                Retirement::FlowSource(source) => drop(source),
                Retirement::FlowOutput(output) => drop(output),
                Retirement::Document(document) => drop(document),
                Retirement::Coordination(prepared) => drop(prepared),
                Retirement::Styles(fences) => drop(fences),
                Retirement::Geometry(geometry, admission) => { drop(geometry); drop(admission); }
                Retirement::Presentation(presentation) => drop(presentation),
                Retirement::Installed(retired) => drop(retired),
                Retirement::Detached(owner) => drop(owner),
                Retirement::SharedData(data) => drop(data),
                Retirement::Barrier(reply) => { let _ = reply.send(std::thread::current().id()); }
                #[cfg(test)]
                Retirement::Hold(entered, release) => {
                    let _ = entered.send(());
                    let _ = release.recv_timeout(Duration::from_secs(10));
                    RETIREMENT_HELD.fetch_sub(1, Ordering::Release);
                }
            }
            let remaining = RETIRING.fetch_sub(1, Ordering::AcqRel) - 1;
            tracing::trace!(target: "cagents::memory", owner = "chat_retirement", pending_items = remaining);
            if remaining == 0 {
                // A new enqueue may race this observation; this is not a
                // global quiescence or resident-memory assertion.
                crate::ui_memory::trace_allocator("retirement_queue_observed_zero");
            }
          }
        }).expect("start presentation retirement worker");
        owner
    });
    let queued = RETIRING.fetch_add(1, Ordering::AcqRel) + 1;
    reclaimer
        .pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(retired);
    reclaimer.wake.notify_one();
    tracing::trace!(target: "cagents::memory", owner = "chat_retirement", pending_items = queued);
}

fn reclamation_barrier() -> Result<std::thread::ThreadId, String> {
    let (sender, receiver) = std::sync::mpsc::channel();
    enqueue_retirement(Retirement::Barrier(sender));
    receiver
        .recv_timeout(Duration::from_secs(30))
        .map_err(|_| "Previous message storage could not be released; retry loading it.".to_owned())
}
/// Blocking worker boundary only. Never call this from update/layout/draw or
/// while holding a parser, reader, font-system or reclaimer lock.
pub(super) fn reclaim_before_work() -> Result<(), String> {
    #[cfg(test)]
    if RETIREMENT_HELD.load(Ordering::Acquire) > 0 {
        return reclamation_barrier().map(|_| ());
    }
    if RETIRING.load(Ordering::Acquire) < RETIREMENT_WATERMARK
        && reserved().load(Ordering::Relaxed) < RETIREMENT_BYTES_WATERMARK
    {
        return Ok(());
    }
    reclamation_barrier().map(|_| ())
}
#[cfg(test)]
pub(super) fn hold_retirement() -> std::sync::mpsc::Sender<()> {
    let (entered, observed) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    RETIREMENT_HELD.fetch_add(1, Ordering::Release);
    enqueue_retirement(Retirement::Hold(entered, held));
    observed
        .recv_timeout(Duration::from_secs(10))
        .expect("retirement fixture entered");
    release
}
#[cfg(test)]
pub(super) fn retirement_barrier() -> std::thread::ThreadId {
    reclamation_barrier().expect("retirement worker remains alive")
}

pub(super) fn prime_plain<'a>(
    items: impl IntoIterator<Item = &'a markdown::Item>,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    for item in items {
        if cancelled.load(Ordering::Relaxed) {
            return Err("Message loading was cancelled.".into());
        }
        match item {
            markdown::Item::Paragraph(text) | markdown::Item::Heading(_, text) => {
                text.plain_prefixes();
            }
            markdown::Item::Image {
                alt, title_text, ..
            } => {
                alt.plain_prefixes();
                title_text.plain_prefixes();
            }
            markdown::Item::Quote(items) => prime_plain(items, cancelled)?,
            markdown::Item::List { bullets, .. } => {
                for bullet in bullets {
                    let (markdown::Bullet::Point { items } | markdown::Bullet::Task { items, .. }) =
                        bullet;
                    prime_plain(items, cancelled)?;
                }
            }
            markdown::Item::Table { columns, rows } => {
                for column in columns {
                    prime_plain(&column.header, cancelled)?;
                }
                for row in rows {
                    for cell in &row.cells {
                        prime_plain(cell, cancelled)?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

struct ReplySlot(Mutex<Option<Result<Prepared, String>>>);
impl Drop for ReplySlot {
    fn drop(&mut self) {
        if let Some(Ok(prepared)) = self
            .0
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            prepared.discard();
        }
    }
}
/// One chat's finished parses, waiting for the window to install them.
///
/// The messages a chat opens on parse far faster than the window draws. The
/// window is told once, and all that finished by the time it comes shares
/// that update and its frame.
#[derive(Default)]
struct Finished {
    waiting: Mutex<Waiting>,
    /// Wakes an update that waits for what it handed over.
    added: std::sync::Condvar,
    /// Wakes the parses that wait for room.
    taken: tokio::sync::Notify,
}
#[derive(Default)]
struct Waiting {
    outputs: Vec<Output>,
    /// How much source they hold.
    bytes: usize,
    /// The window was told and has yet to come, or an update waits here.
    told: bool,
    /// Wakes the subscription that tells the window, the one begun last. When
    /// the chat gets a new target, the one for the old target still runs as
    /// the new one begins, and nobody would hear what it says.
    teller: Arc<tokio::sync::Notify>,
}
/// What parsing one transcript input came to.
pub(super) struct Output {
    pub(super) id: String,
    pub(super) run: u64,
    pub(super) ready: Ready,
    bytes: usize,
}
impl Output {
    /// Also returns the parser, which need not wait for the window.
    fn new(id: String, run: u64, mut result: Result<Prepared, String>) -> (Self, Option<Permit>) {
        let (bytes, parser) = match &mut result {
            Ok(prepared) => (prepared._owner.lease.bytes(), prepared.permit.take()),
            Err(_) => (0, None),
        };
        let ready = Ready::new(result);
        (
            Self {
                id,
                run,
                ready,
                bytes,
            },
            parser,
        )
    }
}
impl Waiting {
    fn holds(&self, run: u64) -> bool {
        self.outputs.iter().any(|output| output.run == run)
    }
    fn has_room(&self, bytes: usize) -> bool {
        self.outputs.is_empty() || self.bytes.saturating_add(bytes) <= WAITING_BYTES
    }
    fn take(&mut self) -> Vec<Output> {
        self.bytes = 0;
        std::mem::take(&mut self.outputs)
    }
}
impl Finished {
    fn lock(&self) -> std::sync::MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Adds what an update's own parse of `run` came to. There are never more
    /// of these than parsers, and each such update takes all that waits.
    fn add(&self, id: String, run: u64, result: Result<Prepared, String>) {
        let (output, parser) = Output::new(id, run, result);
        self.push(self.lock(), output, parser);
    }
    /// Adds what a subscription's parse of `run` came to, once the window has
    /// left room for it. Only until then does it keep its parser: a window
    /// that is busy for long can't have a chat's whole history parsed and
    /// waiting, and a chat that hides ends its subscriptions, so it keeps no
    /// parser from the others.
    async fn add_in_turn(&self, id: String, run: u64, result: Result<Prepared, String>) {
        let (output, parser) = Output::new(id, run, result);
        loop {
            let taken = self.taken.notified();
            {
                let waiting = self.lock();
                if waiting.has_room(output.bytes) {
                    return self.push(waiting, output, parser);
                }
            }
            taken.await;
        }
    }
    /// Adds `output`, and `parser` may go on to the next input.
    fn push(
        &self,
        mut waiting: std::sync::MutexGuard<'_, Waiting>,
        output: Output,
        parser: Option<Permit>,
    ) {
        waiting.bytes = waiting.bytes.saturating_add(output.bytes);
        waiting.outputs.push(output);
        let teller = waiting.teller.clone();
        drop(waiting);
        drop(parser);
        self.added.notify_all();
        teller.notify_one();
    }
    /// Begins a subscription that tells the window, in place of the last,
    /// which may have told of parses the window never heard of.
    fn teller(&self) -> Arc<tokio::sync::Notify> {
        let teller = Arc::default();
        let mut waiting = self.lock();
        waiting.told = false;
        waiting.teller = Arc::clone(&teller);
        teller
    }
    /// Whether `teller` is to tell the window now: once for all that waits.
    fn tell(&self, teller: &Arc<tokio::sync::Notify>) -> bool {
        let mut waiting = self.lock();
        Arc::ptr_eq(&waiting.teller, teller)
            && !waiting.outputs.is_empty()
            && !std::mem::replace(&mut waiting.told, true)
    }
    /// All that waits, for the window that was told of it.
    fn take(&self) -> Vec<Output> {
        let mut waiting = self.lock();
        waiting.told = false;
        self.emptied(waiting)
    }
    /// Has the window told of nothing until [`Self::take_with`], as it is here
    /// itself. Returns whether it was told before.
    fn hold_back(&self) -> bool {
        std::mem::replace(&mut self.lock().told, true)
    }
    /// All that waits, once it holds what `runs` come to or `budget` is over.
    /// `told` is what [`Self::hold_back`] returned.
    fn take_with(&self, runs: &[u64], budget: Duration, told: bool) -> Vec<Output> {
        let (mut waiting, _) = self
            .added
            .wait_timeout_while(self.lock(), budget, |waiting| {
                !runs.iter().all(|run| waiting.holds(*run))
            })
            .unwrap_or_else(|e| e.into_inner());
        waiting.told = told;
        self.emptied(waiting)
    }
    fn emptied(&self, mut waiting: std::sync::MutexGuard<'_, Waiting>) -> Vec<Output> {
        let outputs = waiting.take();
        drop(waiting);
        self.taken.notify_waiters();
        outputs
    }
}

struct Arrivals {
    target: Target,
    finished: Arc<Finished>,
}
impl PartialEq for Arrivals {
    fn eq(&self, other: &Self) -> bool {
        self.target == other.target
    }
}
impl Eq for Arrivals {}
impl std::hash::Hash for Arrivals {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::any::TypeId::of::<Self>().hash(state);
        self.target.hash(state);
    }
}
fn arrivals(source: &Arrivals) -> Pin<Box<dyn iced::futures::Stream<Item = Message> + Send>> {
    let target = source.target;
    let state = (source.finished.clone(), source.finished.teller());
    Box::pin(iced::futures::stream::unfold(
        state,
        move |(finished, teller)| async move {
            while !finished.tell(&teller) {
                teller.notified().await;
            }
            let told = action(Action::MarkdownPrepared(target));
            Some((told, (finished, teller)))
        },
    ))
}
#[derive(Clone)]
pub struct Ready(Arc<ReplySlot>);
impl Ready {
    fn new(result: Result<Prepared, String>) -> Self {
        Self(Arc::new(ReplySlot(Mutex::new(Some(result)))))
    }
}
impl std::fmt::Debug for Ready {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PreparedMarkdown")
    }
}

#[derive(Clone)]
struct Job {
    target: Target,
    /// Which transcript input this parses and where that goes, or none for
    /// the prompt just sent.
    input: Option<(String, Arc<Finished>)>,
    run: u64,
    shared: Arc<Shared>,
}
impl Job {
    fn id(&self) -> Option<&str> {
        self.input.as_ref().map(|(id, _)| id.as_str())
    }
}
impl PartialEq for Job {
    fn eq(&self, other: &Self) -> bool {
        self.target == other.target && self.id() == other.id() && self.run == other.run
    }
}
impl Eq for Job {}
impl std::hash::Hash for Job {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::any::TypeId::of::<Self>().hash(state);
        self.target.hash(state);
        self.id().hash(state);
        self.run.hash(state);
    }
}
/// The rank of a staged input no caller has ranked.
const UNRANKED: u64 = u64::MAX;

/// Parser admission for one application, granted in rank order.
///
/// Every queued message is its own subscription, and subscriptions start in
/// no particular order, so a plain semaphore parsed a returning transcript in
/// whatever order its entries hashed to: the rows on screen could wait behind
/// the whole history. Waiters here queue by the rank their transcript gives
/// them, ties in arrival order, and ranking a waiting input again moves it.
/// Only the waiter at the head contends for a permit, and only a change of
/// head wakes anyone, so a queue of n waiters costs O(n log n), not O(n²).
///
/// The growing tail ranks first, but never holds every parser while others
/// wait: with two or more parsers, one is always left for the rest, so a
/// streaming chat cannot stall a transcript's history however long it runs.
struct Pool {
    permits: Arc<tokio::sync::Semaphore>,
    capacity: usize,
    queue: Mutex<Queue>,
    #[cfg(test)]
    wakes: AtomicUsize,
    /// Whether ranks order the queue; measurements compare arrival order.
    #[cfg(test)]
    ranked: bool,
    /// Runs as a waiter arrives, before it takes its place in the queue.
    #[cfg(test)]
    arriving: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}
#[derive(Default)]
struct Queue {
    waiting: std::collections::BTreeMap<(u64, u64), Arc<Ticket>>,
    arrivals: u64,
    /// The waiter contending for the next permit.
    head: Option<(u64, u64)>,
    /// Parsers the growing tail holds.
    tail_held: usize,
}
/// One waiter: its place in the queue, which ranking can move, and how it
/// is told it reached or lost the head.
struct Ticket {
    key: Mutex<(u64, u64)>,
    turn: tokio::sync::Notify,
}
/// Where a staged input's waiter is, so ranking it again finds it.
#[derive(Default)]
pub(super) struct Place(Mutex<std::sync::Weak<Ticket>>);
/// A parser's permit. Held while it parses, and while there is no room for
/// what it parsed; see [`Finished::add_in_turn`].
pub(super) struct Permit {
    tail: Option<Arc<Pool>>,
    _permit: tokio::sync::OwnedSemaphorePermit,
}
/// A permit outside any application's queue, as fixtures grant.
impl From<tokio::sync::OwnedSemaphorePermit> for Permit {
    fn from(permit: tokio::sync::OwnedSemaphorePermit) -> Self {
        Self {
            tail: None,
            _permit: permit,
        }
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(pool) = self.tail.take() {
            let mut queue = pool.lock();
            queue.tail_held -= 1;
            queue.advance(pool.capacity);
        }
    }
}
const TAIL: u64 = 0;
impl Queue {
    /// Who should contend next: the best-ranked waiter, unless it is the
    /// tail and the tail already holds all but one parser while other work
    /// waits.
    fn eligible(&self, capacity: usize) -> Option<(u64, u64)> {
        let first = *self.waiting.keys().next()?;
        if first.0 == TAIL
            && capacity > 1
            && self.tail_held + 1 >= capacity
            && let Some(other) = self.waiting.keys().find(|key| key.0 != TAIL)
        {
            return Some(*other);
        }
        Some(first)
    }
    /// Wake the new head, and the old one so it stops contending, when the
    /// head changed.
    fn advance(&mut self, capacity: usize) {
        let next = self.eligible(capacity);
        if next == self.head {
            return;
        }
        for key in [self.head, next].into_iter().flatten() {
            if let Some(ticket) = self.waiting.get(&key) {
                ticket.turn.notify_one();
            }
        }
        self.head = next;
    }
}
impl Pool {
    fn new(permits: usize) -> Self {
        Self {
            permits: Arc::new(tokio::sync::Semaphore::new(permits)),
            capacity: permits,
            queue: Mutex::default(),
            #[cfg(test)]
            wakes: AtomicUsize::new(0),
            #[cfg(test)]
            ranked: true,
            #[cfg(test)]
            arriving: Mutex::default(),
        }
    }
    /// Scale parser concurrency with available CPU parallelism while keeping
    /// working sets bounded, and keeping one slot reserved for non-tail work
    /// (see [`Queue::eligible`]) so multiple streaming chats parse in parallel
    /// without starving history.
    fn parsers() -> usize {
        let cpus = std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get);
        (cpus / 2).clamp(2, 6)
    }

    fn sized() -> Self {
        #[cfg(all(test, feature = "measurements"))]
        if let Some((capacity, ranked)) = POLICY.get() {
            return Self {
                ranked,
                ..Self::new(capacity)
            };
        }
        Self::new(Self::parsers())
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }
    #[cfg(test)]
    fn first(&self) -> Option<(u64, u64)> {
        self.lock().waiting.keys().next().copied()
    }
    /// Rank the input whose wait for a parser `priority` and `place` record.
    ///
    /// A waiter reads its rank under the queue's lock as it joins, and a
    /// waiter in the queue moves under that lock, so a rank given while the
    /// input joins is either read as it joins or moves it once it is there.
    fn rank(&self, priority: &AtomicU64, place: &Place, rank: u64) {
        if priority.swap(rank, Ordering::Relaxed) != rank {
            self.rerank(place, rank);
        }
    }
    /// Move the waiter at `place`, if it is still waiting, to `rank`.
    fn rerank(&self, place: &Place, rank: u64) {
        #[cfg(test)]
        if !self.ranked {
            return;
        }
        // The queue's lock first: a waiter joining now has either taken its
        // place by then or will read the rank just stored.
        let mut queue = self.lock();
        let Some(ticket) = place.0.lock().unwrap_or_else(|e| e.into_inner()).upgrade() else {
            return;
        };
        let mut key = ticket.key.lock().unwrap_or_else(|e| e.into_inner());
        if key.0 == rank {
            return;
        }
        let Some(ticket) = queue.waiting.remove(&key) else {
            return;
        };
        let was_head = queue.head == Some(*key);
        key.0 = rank;
        let moved = *key;
        drop(key);
        queue.waiting.insert(moved, ticket.clone());
        if was_head {
            if queue.eligible(self.capacity) == Some(moved) {
                // Still first, as when an append shifts every rank alike:
                // it keeps contending, and nobody is woken.
                queue.head = Some(moved);
                return;
            }
            // Someone else is eligible now: it stops contending, and
            // `advance` tells the new head.
            queue.head = None;
            ticket.turn.notify_one();
        }
        queue.advance(self.capacity);
    }
    /// Wait for a parser at the rank `priority` holds when this joins the
    /// queue, or any rank it is given later through `place`.
    async fn acquire(
        self: &Arc<Self>,
        priority: &AtomicU64,
        place: Option<&Place>,
    ) -> Result<Permit, tokio::sync::AcquireError> {
        #[cfg(test)]
        if let Some(arriving) = self
            .arriving
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            arriving();
        }
        struct Waiting<'a>(&'a Pool, &'a Ticket, bool);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                if self.2 {
                    return;
                }
                let mut queue = self.0.lock();
                let key = *self.1.key.lock().unwrap_or_else(|e| e.into_inner());
                queue.waiting.remove(&key);
                queue.advance(self.0.capacity);
            }
        }
        let ticket = {
            let mut queue = self.lock();
            let rank = priority.load(Ordering::Relaxed);
            #[cfg(test)]
            let rank = if self.ranked { rank } else { UNRANKED };
            let key = (rank, queue.arrivals);
            queue.arrivals += 1;
            let ticket = Arc::new(Ticket {
                key: Mutex::new(key),
                turn: tokio::sync::Notify::new(),
            });
            queue.waiting.insert(key, ticket.clone());
            if let Some(place) = place {
                *place.0.lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&ticket);
            }
            ticket
        };
        let mut waiting = Waiting(self, &ticket, false);
        // Subscriptions started together all queue before any contends, so
        // the first parsers go by rank too rather than by start order.
        tokio::task::yield_now().await;
        self.lock().advance(self.capacity);
        loop {
            let turn = ticket.turn.notified();
            let turn = std::pin::pin!(turn);
            let mine = {
                let queue = self.lock();
                queue.head == Some(*ticket.key.lock().unwrap_or_else(|e| e.into_inner()))
            };
            if !mine {
                turn.await;
                #[cfg(test)]
                self.wakes.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let acquire = std::pin::pin!(self.permits.clone().acquire_owned());
            if let iced::futures::future::Either::Left((permit, _)) =
                iced::futures::future::select(acquire, turn).await
            {
                let permit = permit?;
                let mut queue = self.lock();
                let key = *ticket.key.lock().unwrap_or_else(|e| e.into_inner());
                if queue.head != Some(key) {
                    // It lost the head while the semaphore had already
                    // queued it for this permit; the permit goes back for
                    // the waiter that is ahead now.
                    drop(queue);
                    drop(permit);
                    continue;
                }
                queue.waiting.remove(&key);
                let tail = key.0 == TAIL;
                if tail {
                    queue.tail_held += 1;
                }
                queue.advance(self.capacity);
                waiting.2 = true;
                return Ok(Permit {
                    tail: tail.then(|| self.clone()),
                    _permit: permit,
                });
            }
            // Told while contending: it may have lost the head.
            #[cfg(test)]
            self.wakes.fetch_add(1, Ordering::Relaxed);
        }
    }
}
impl Pool {
    /// A parser at once, if one is free and no other input waits for it.
    /// Nothing is overtaken: with a waiter queued this declines, and the
    /// input waits its turn through the queue as usual. A parser the growing
    /// tail holds counts toward the share it may take while others wait.
    fn try_acquire_free(self: &Arc<Self>, tail: bool) -> Option<Permit> {
        let mut queue = self.lock();
        if !queue.waiting.is_empty() {
            return None;
        }
        let permit = self.permits.clone().try_acquire_owned().ok()?;
        if tail {
            queue.tail_held += 1;
        }
        Some(Permit {
            tail: tail.then(|| self.clone()),
            _permit: permit,
        })
    }
}
#[cfg(all(test, feature = "measurements"))]
thread_local! {
    /// The parser count and whether ranks apply, for pools this thread
    /// creates from now on; measurements compare policies on fresh threads.
    pub(super) static POLICY: std::cell::Cell<Option<(usize, bool)>> =
        const { std::cell::Cell::new(None) };
}
fn workers() -> Arc<Pool> {
    application_shared!(Pool, Pool::sized())
}
fn stream(job: &Job) -> Pin<Box<dyn iced::futures::Stream<Item = Message> + Send>> {
    use iced::futures::StreamExt as _;
    let job = job.clone();
    Box::pin(
        iced::futures::stream::once(async move {
            let result = run(job.shared).await;
            match job.input {
                Some((id, finished)) => {
                    finished.add_in_turn(id, job.run, result).await;
                    None
                }
                None => Some(action(Action::LocalPromptPrepared(
                    job.target,
                    job.run,
                    Ready::new(result),
                ))),
            }
        })
        .filter_map(std::future::ready),
    )
}
async fn run(shared: Arc<Shared>) -> Result<Prepared, String> {
    let permit = shared
        .workers
        .acquire(&shared.priority, Some(&shared.place))
        .await
        .map_err(|_| "Message loading stopped.".to_owned())?;
    if shared.cancelled.load(Ordering::Relaxed) {
        return Err("Message loading was cancelled.".into());
    }
    tokio::task::spawn_blocking(move || execute(shared, permit))
        .await
        .map_err(|_| "A message could not be loaded. Retry loading it.".to_owned())?
}

fn execute(shared: Arc<Shared>, permit: impl Into<Permit>) -> Result<Prepared, String> {
    let started = std::time::Instant::now();
    let permit = permit.into();
    reclaim_before_work()?;
    let request = shared
        .latest
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Input::Local(source) = &request.input {
        let prompt = prompt::Prepared::new(source.text().trim_end(), &shared.cancelled)?;
        return Ok(Prepared {
            request,
            parsed: Parsed::default(),
            document: prose_document::Data::snapshot(&markdown::Content::default()),
            reasoning: None,
            message_preview: None,
            prompt: Some(prompt),
            literal: None,
            links: Arc::default(),
            coordination: None,
            fences: syntax_fences::Fences::default(),
            reader_verifications: HashMap::new(),
            prepared_tools: None,
            #[cfg(test)]
            syntax_work: (0, 0),
            _owner: shared,
            permit: Some(permit),
        });
    }
    let item = request.input.transcript().expect("transcript dispatch");
    let mut canonical = shared
        .canonical
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .unwrap_or_default();
    let mut reader_verifications = HashMap::new();
    let prompt = match (&item.role, &item.content) {
        (chat::Role::User, ItemContent::Text { text, .. }) => {
            Some(prompt::Prepared::new(text, &shared.cancelled)?)
        }
        _ => None,
    };
    let literal = literal_content::Prepared::new(&item.content, &shared.cancelled)?;
    if prompt.is_none()
        && literal.is_none()
        && let Some(body) = CachedItem::prose(&item.content)
    {
        if request.prose_start == ProseStart::Literal {
            canonical.parsed.markdown = markdown::Content::literal(body.to_owned());
        } else {
            let fenced = match request.prose_start {
                ProseStart::Fence(fence) => Some(fence.rewrite(body)),
                _ => None,
            };
            if let Some((_, rewrite)) = &fenced {
                // The source lineage proves the raw append. Keep the parser's
                // continuation when the synthetic edits preserve that prefix.
                if canonical
                    .fence_rewrite
                    .is_some_and(|previous| !rewrite.extends(previous))
                {
                    canonical.parsed = Parsed::default();
                }
                canonical.fence_rewrite = Some(*rewrite);
            }
            parse_publication(
                &mut canonical.parsed,
                fenced.as_ref().map_or(body, |(text, _)| text.as_str()),
                request.growing,
                &request.labels,
                request
                    .reference_rows
                    .as_ref()
                    .map(|rows| rows.definitions()),
                &shared.cancelled,
            )?;
        }
    } else {
        verify_tool_readers(item, &request.reader_proofs, &mut reader_verifications);
    }
    let content = &mut canonical.parsed.markdown;
    let unchanged = content.take_unchanged_prefix();
    prime_plain(content.iter_from(unchanged), &shared.cancelled)?;
    if !request.reader_proofs.is_empty() {
        let readers_unchanged = if canonical.readers.is_some() {
            unchanged
        } else {
            0
        };
        canonical
            .readers
            .get_or_insert_with(MarkdownReaders::default)
            .verify(
                &item.id,
                content,
                readers_unchanged,
                &request.reader_proofs,
                &mut reader_verifications,
            );
    } else {
        canonical.readers = None;
    }
    let coordinated = coordination::Prepared::prepare(
        chat::coordination::recognize(item, request.provider),
        &request.labels,
        &shared.cancelled,
    )?;
    if let Some(coordinated) = &coordinated {
        for (index, content) in coordinated.contents().enumerate() {
            if shared.cancelled.load(Ordering::Relaxed) {
                return Err("Message loading was cancelled.".into());
            }
            verify_markdown_readers(
                &item.id,
                &[1, index as u32],
                content.iter(),
                &request.reader_proofs,
                &mut reader_verifications,
            );
        }
    }
    let _syntax_work = if let Some(coordinated) = &coordinated {
        canonical.fences.prepare(
            canonical
                .parsed
                .markdown
                .iter()
                .chain(coordinated.contents().flat_map(markdown::Content::iter)),
            request.theme,
            &shared.cancelled,
        )
    } else {
        let content = &canonical.parsed.markdown;
        canonical.fences.prepare_publication(
            unchanged,
            content.len(),
            content.iter_from(unchanged),
            request.theme,
            request.growing,
            &shared.cancelled,
        )
    };
    if shared.cancelled.load(Ordering::Relaxed) {
        return Err("Message loading was cancelled.".into());
    }
    // Keep the relabeling index on the same authenticated raw source lineage
    // as the parser, reusing the parser's incremental scope tracker when both
    // read the exact same raw body. Coordinated tool messages have their own
    // parsed fields.
    let links = if let Some(coordinated) = &coordinated {
        let mut links = coordinated.links();
        pull_request_links::deduplicate(&mut links);
        links.into()
    } else if let Some(body) = CachedItem::prose(&item.content)
        && prompt.is_none()
        && literal.is_none()
    {
        if request.prose_start == ProseStart::Markdown {
            canonical
                .links
                .update_with_scope(body, canonical.parsed.markdown.scope_tracker_mut())
        } else {
            canonical.links.update(body)
        }
    } else {
        Arc::default()
    };
    let (mut parsed, fences) = if request.growing {
        (
            Parsed {
                source: canonical.parsed.source.presentation(),
                markdown: canonical.parsed.markdown.presentation(),
            },
            canonical.fences.snapshot(),
        )
    } else {
        (
            std::mem::take(&mut canonical.parsed),
            std::mem::take(&mut canonical.fences),
        )
    };
    if !request.growing {
        parsed.source.suspend();
        parsed.markdown.discard_continuation();
    }
    let fences = fences.publish();
    let prepared_tools = CachedItem::prose(&item.content)
        .is_none()
        .then(|| Arc::new(tool_text::PreparedSources::new(&item.content)));
    let document = canonical.document.snapshot(
        &parsed.markdown,
        unchanged,
        &Arc::from(item.id.as_str()),
        &super::prose::ROOT,
    );
    if shared.cancelled.load(Ordering::Relaxed) {
        return Err("Message loading was cancelled.".into());
    }
    if request.growing {
        *shared.canonical.lock().unwrap_or_else(|e| e.into_inner()) = Some(canonical);
    }
    let reasoning = super::reasoning::Preview::of(&item.content);
    let message_preview = super::coordination::delivery_preview(&item.content);
    let parsed_in = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    shared.parsed_in.store(parsed_in.max(1), Ordering::Relaxed);
    Ok(Prepared {
        request,
        parsed,
        document,
        reasoning,
        message_preview,
        prompt,
        literal,
        links,
        coordination: coordinated,
        fences,
        reader_verifications,
        prepared_tools,
        #[cfg(test)]
        syntax_work: _syntax_work.counts(),
        _owner: shared,
        permit: Some(permit),
    })
}

#[cfg(test)]
pub(super) fn local_reply_for_test(runtime: &mut Runtime) -> (u64, Ready) {
    runtime.prepare_local_prompt();
    let (_, entry) = runtime
        .preparation
        .local
        .as_ref()
        .expect("admitted actual local input");
    let run = entry.run;
    let shared = entry.shared.clone();
    let permit = Arc::new(tokio::sync::Semaphore::new(1))
        .try_acquire_owned()
        .unwrap();
    (
        run,
        Ready::new(
            std::thread::spawn(move || execute(shared, permit))
                .join()
                .unwrap(),
        ),
    )
}

/// Rendering fixtures explicitly complete the production engine before
/// inspecting widgets. Production scheduling has no test-specific bypass.
#[cfg(test)]
pub(super) fn drain_fixture(runtime: &mut Runtime) {
    drain_fixture_within(runtime, 4096);
}

/// [`drain_fixture`] for a transcript with more than its few thousand
/// preparations, such as a measurement of a long one.
#[cfg(test)]
pub(super) fn drain_fixture_within(runtime: &mut Runtime, limit: usize) {
    let permits = Arc::new(tokio::sync::Semaphore::new(1));
    for _ in 0..limit {
        let Some((id, run, shared)) = runtime
            .preparation
            .entries
            .iter()
            .find(|(_, entry)| entry.running)
            .map(|(id, entry)| (id.clone(), entry.run, entry.shared.clone()))
        else {
            return;
        };
        let permit = iced::futures::executor::block_on(permits.clone().acquire_owned())
            .expect("a finished parse releases its admission");
        let result = execute(shared, permit);
        runtime.preparation.finished.add(id, run, result);
        runtime.install_prepared();
    }
    panic!("fixture preparation did not quiesce");
}

#[cfg(all(test, feature = "measurements"))]
impl State {
    /// How many messages are being prepared, and how many of them wait for a
    /// parser.
    pub(super) fn counts_for_test(&self) -> (usize, usize) {
        let running = self.entries.values().filter(|entry| entry.running).count();
        (self.entries.len(), running)
    }
}

/// Parses the messages `runtime` waits for, as many as there is room for, as
/// the application's parsers do while the window draws a frame. Returns how
/// many it parsed, which the window has yet to be told of.
#[cfg(test)]
pub(super) fn parse_staged_for_test(runtime: &Runtime) -> usize {
    let State {
        entries, finished, ..
    } = &runtime.preparation;
    let mut staged = entries
        .iter()
        .filter(|(_, entry)| entry.running)
        .map(|(id, entry)| (entry.shared.priority.load(Ordering::Relaxed), id, entry))
        .collect::<Vec<_>>();
    staged.sort_unstable_by(|(a, a_id, _), (b, b_id, _)| a.cmp(b).then_with(|| a_id.cmp(b_id)));
    let mut parsed = 0;
    for (_, id, entry) in staged {
        if !finished.lock().has_room(entry.shared.lease.bytes()) {
            break;
        }
        let permit = Arc::new(tokio::sync::Semaphore::new(1))
            .try_acquire_owned()
            .expect("a new semaphore has its permit");
        let result = execute(entry.shared.clone(), permit);
        finished.add(id.clone(), entry.run, result);
        parsed += 1;
    }
    parsed
}

/// Drive the production parser admission as the application's subscriptions
/// do: every running entry starts at once, in the order the subscriptions
/// list them. Results are installed on this thread in UI updates: each takes
/// all that finished by the time it comes, then `frame` draws.
#[cfg(all(test, feature = "measurements"))]
pub(super) fn drain_concurrently<T>(
    owner: &mut T,
    runtime: impl Fn(&mut T) -> &mut Runtime,
    mut frame: impl FnMut(&mut T),
) -> Drained {
    let executor = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let start = std::time::Instant::now();
    let finished = runtime(owner).preparation.finished.clone();
    let target = runtime(owner).target;
    let mut arriving = arrivals(&Arrivals {
        target,
        finished: finished.clone(),
    });
    let mut started = std::collections::HashSet::new();
    let mut drained = Drained::default();
    let mut pending = 0usize;
    loop {
        for (id, entry) in runtime(owner)
            .preparation
            .entries
            .iter()
            .filter(|(_, entry)| entry.running)
        {
            if started.insert(entry.run) {
                pending += 1;
                executor.spawn(iced::futures::StreamExt::count(stream(&Job {
                    target,
                    input: Some((id.clone(), finished.clone())),
                    run: entry.run,
                    shared: entry.shared.clone(),
                })));
            }
        }
        if pending == 0 {
            return drained;
        }
        executor.block_on(iced::futures::StreamExt::next(&mut arriving));
        let clock = std::time::Instant::now();
        let batch = finished.take();
        let count = batch.len();
        pending -= count;
        let ids: Vec<_> = batch.iter().map(|output| output.id.clone()).collect();
        runtime(owner).install(batch);
        let installing = clock.elapsed();
        let installed = start.elapsed();
        drained
            .installed
            .extend(ids.into_iter().map(|id| (id, installed)));
        let clock = std::time::Instant::now();
        frame(owner);
        let framing = clock.elapsed();
        drained.updates.push(Update {
            outputs: count,
            installing,
            framing,
            drawn: start.elapsed(),
        });
    }
}

/// What [`drain_concurrently`] saw: when each output was installed, and each
/// UI update that installed some.
#[cfg(all(test, feature = "measurements"))]
#[derive(Default)]
pub(super) struct Drained {
    pub(super) installed: Vec<(String, std::time::Duration)>,
    pub(super) updates: Vec<Update>,
}
#[cfg(all(test, feature = "measurements"))]
pub(super) struct Update {
    pub(super) outputs: usize,
    pub(super) installing: std::time::Duration,
    pub(super) framing: std::time::Duration,
    /// When the frame that shows this update's outputs was done.
    pub(super) drawn: std::time::Duration,
}

/// Parse one coalesced publication once. The parser can reparse an unfinished
/// rich block on append; feeding a cold body in artificial chunks amplifies
/// that cost. Cancellation fences ownership before and after the parser call;
/// it does not preempt pulldown-cmark inside a single rich block.
///
/// Text parsed before keeps the labels it was parsed with. When `labels`
/// read a pull request that `body` names differently, the whole body is
/// parsed again; otherwise only what is appended reads them.
fn parse_publication(
    parsed: &mut Parsed,
    body: &str,
    growing: bool,
    labels: &Arc<pull_request_links::Labels>,
    references: Option<Arc<markdown::ReferenceDefinitions>>,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    if cancelled.load(Ordering::Relaxed) {
        return Err("Message loading was cancelled.".into());
    }
    let previous = parsed.markdown.labels();
    // A fresh parser has parsed nothing to relabel.
    if parsed.markdown.is_empty() {
        parsed.markdown.set_labels(labels.clone());
    } else if !Arc::ptr_eq(previous, labels) {
        if pull_request_links::named(body)
            .iter()
            .any(|key| !previous.reads_alike(labels, key))
        {
            *parsed = Parsed::default();
        }
        parsed.markdown.set_labels(labels.clone());
    }
    // A message that goes on to name another repository can change what an
    // earlier `#N` in it means.
    if parsed.markdown.rescope(body, growing) {
        let scope = parsed.markdown.scope().clone();
        *parsed = Parsed::default();
        parsed.markdown.set_labels(labels.clone());
        parsed.markdown.set_scope(scope);
    }
    parsed
        .markdown
        .set_reference_definitions(references.clone());
    if let Some(text) = parsed
        .source
        .advance_into(body, growing, &mut parsed.markdown)
    {
        let scope = parsed.markdown.scope().clone();
        let mut markdown = markdown::Content::new();
        markdown.set_scope(scope);
        markdown.set_labels(labels.clone());
        markdown.set_reference_definitions(references);
        markdown.push_str(&text);
        parsed.markdown = markdown;
    }
    if cancelled.load(Ordering::Relaxed) {
        return Err("Message loading was cancelled.".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
