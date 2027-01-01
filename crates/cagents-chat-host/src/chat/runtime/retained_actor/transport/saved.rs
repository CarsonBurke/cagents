//! The rest of a conversation whose agent stopped, read from what its provider
//! saved.
//!
//! A helper leaves two windows of its conversation as it ends. A reader who
//! goes past them is read the others from the provider's own file, by the
//! parsers that would show it if the agent were resumed, so rows keep their
//! IDs, order and folding across all three. Nothing here starts an agent or
//! writes to that file.
//!
//! One thread reads for a chat, and owns the cache it reads into. It ends by
//! itself once nobody has asked for a while or the chat is hidden, and at most
//! [`READERS`] run at once. Nothing waits for one to end: a chat can be
//! dropped under the host's lock, which a reader may be about to take.
use super::*;
use crate::chat::{
    HistoryExtent, Item, TextCopyPage, TextCopySource,
    failure::HISTORY_NOT_SAVED,
    find::{Earlier, Found, Request as FindRequest, Side, Start},
    own_window::{Ask, Scope},
    protocol::{
        Adapter, SavedTranscript, SetupError,
        saved_database::{Change, Stamp},
    },
    runtime::{ReadFailure, Store, preflight_for_start, recognize_event, store::saved::Turn},
};
use std::{
    collections::VecDeque,
    os::unix::fs::{FileExt as _, OpenOptionsExt as _},
    path::Path,
    sync::{Condvar, OnceLock, Weak, atomic::AtomicU64, mpsc},
};

/// How many chats are read at once. Each has a file open and a cache on disk.
const READERS: usize = 4;
/// How long a reader stays for the next request.
const IDLE: Duration = Duration::from_secs(60);
/// How long a page is waited for before the window is told that it is being
/// read, so that most refusals still answer the request itself.
const PROMPT_ANSWER: Duration = Duration::from_millis(250);
/// How many items are read beyond those a window needs, so that the reader's
/// next page is at hand.
const AHEAD: u64 = 64;
/// How far past where a row should be it is looked for. The file can lack a
/// row that only the running chat showed.
const ASTRAY: u64 = 256;
/// How long one search reads on past what is cached before it answers.
const SEARCH_STEP: Duration = Duration::from_millis(400);
/// How much of a file is compared to tell one that only grew from another.
const SAMPLE: u64 = 4096;

/// Why the saved conversation can't be read.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Failure {
    Missing,
    Other(String),
}
impl From<String> for Failure {
    fn from(error: String) -> Self {
        Self::Other(error)
    }
}
impl From<Failure> for String {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Missing => HISTORY_NOT_SAVED.into(),
            Failure::Other(error) => error,
        }
    }
}

/// What a chat keeps for its reader.
#[derive(Default)]
pub(super) struct Saved {
    reader: Mutex<Option<Arc<Desk>>>,
    messages: OnceLock<Arc<Recognizer>>,
    /// The last page asked for, which is the one to show.
    asked: AtomicU64,
    /// The last page that was answered.
    answered: AtomicU64,
    /// The file goes on after the newest messages the helper left, as where
    /// the conversation was continued in a terminal.
    outgrown: AtomicBool,
}
impl Saved {
    pub(super) fn recognize_with(&self, messages: Arc<Recognizer>) {
        let _ = self.messages.set(messages);
    }
    /// The window moves without the reader, whose page is no longer wanted.
    /// Called with the publication lock held.
    pub(super) fn moved_on(&self) {
        self.asked.fetch_add(1, Ordering::AcqRel);
    }
    pub(super) fn outgrown(&self) -> bool {
        self.outgrown.load(Ordering::Acquire)
    }
    /// Nobody looks at the chat, so its reader ends once it has answered.
    pub(super) fn leave(&self) {
        if let Some(desk) = self
            .reader
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            desk.leave();
        }
    }
}
impl Drop for Saved {
    fn drop(&mut self) {
        self.leave();
    }
}

enum Request {
    Page(Command, Page),
    Find(FindRequest, mpsc::SyncSender<Result<Found, String>>),
    Own(
        Ask,
        mpsc::SyncSender<Result<(Scope, Box<Snapshot>), String>>,
    ),
    Copy(
        TextCopySource,
        u64,
        mpsc::SyncSender<Result<TextCopyPage, String>>,
    ),
}

/// A page asked for. One that is dropped unanswered still says so, or the
/// window would wait for it for good.
struct Page {
    remote: Weak<Remote>,
    number: u64,
    reply: mpsc::SyncSender<Result<(), String>>,
    answered: bool,
}
impl Page {
    fn wanted(&self) -> bool {
        self.remote
            .upgrade()
            .is_some_and(|remote| remote.saved.asked.load(Ordering::Acquire) == self.number)
    }
    /// Shows `window` unless the reader has gone elsewhere since. Only which
    /// messages are shown changes: what else is known of the chat can have
    /// changed while they were read.
    fn answer(mut self, window: Result<Snapshot, String>) {
        self.settle(window);
    }
    fn settle(&mut self, window: Result<Snapshot, String>) {
        self.answered = true;
        let Some(remote) = self.remote.upgrade().map(RemoteActor) else {
            return;
        };
        let mut shows = false;
        let latest;
        {
            let _publication = remote
                .0
                .publication
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            latest = remote.0.saved.asked.load(Ordering::Acquire) == self.number;
            let mut shown = remote
                .0
                .final_snapshot
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(last) = shown.as_ref().filter(|_| latest) {
                let window = match &window {
                    Ok(window) => Some(window),
                    Err(_) => last.history_loading.then_some(last.as_ref()),
                };
                if let Some(window) = window {
                    let next = Snapshot {
                        generation: last.generation + 1,
                        history_loading: false,
                        items: window.items.clone(),
                        text_copy_sources: window.text_copy_sources.clone(),
                        has_earlier: window.has_earlier,
                        has_later: window.has_later,
                        history: window.history,
                        ..last.as_ref().clone()
                    };
                    *shown = Some(Arc::new(next));
                    shows = true;
                }
            }
            remote
                .0
                .saved
                .answered
                .fetch_max(self.number, Ordering::AcqRel);
        }
        if shows {
            (remote.0.notify)(Update::Presentation);
        }
        // Whatever asked for a page nobody wants any more has nothing to say.
        let _ = self
            .reply
            .try_send(if latest { window.map(drop) } else { Ok(()) });
    }
}
impl Drop for Page {
    fn drop(&mut self) {
        if !self.answered {
            self.settle(Err("The saved messages could not be read".into()));
        }
    }
}

/// Where a reader is asked.
struct Desk {
    queue: Mutex<Queue>,
    ready: Condvar,
}
struct Queue {
    requests: VecDeque<Request>,
    /// It ends as soon as nothing is left to answer.
    leaving: bool,
    /// It takes no more requests.
    closed: bool,
    /// Its reader is at work on a request.
    busy: bool,
    used: Instant,
}
impl Queue {
    /// Whether its reader ends as soon as it is asked to.
    fn idle(&self) -> bool {
        !self.busy && self.requests.is_empty()
    }
}
impl Desk {
    fn new() -> Self {
        Self {
            queue: Mutex::new(Queue {
                requests: VecDeque::new(),
                leaving: false,
                closed: false,
                busy: false,
                used: Instant::now(),
            }),
            ready: Condvar::new(),
        }
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|p| p.into_inner())
    }
    fn leave(&self) {
        self.lock().leaving = true;
        self.ready.notify_all();
    }
    /// Gives the request back where the reader has ended.
    fn put(&self, request: Request) -> Option<Request> {
        let mut queue = self.lock();
        if queue.closed {
            return Some(request);
        }
        queue.leaving = false;
        queue.used = Instant::now();
        queue.requests.push_back(request);
        self.ready.notify_all();
        None
    }
    /// The next request, once the reader is done with the one before.
    fn take(&self) -> Option<Request> {
        {
            let mut queue = self.lock();
            queue.busy = false;
            queue.used = Instant::now();
        }
        ROOM.changed();
        let mut queue = self.lock();
        let until = Instant::now() + IDLE;
        loop {
            if let Some(request) = queue.requests.pop_front() {
                queue.busy = true;
                return Some(request);
            }
            let left = until.saturating_duration_since(Instant::now());
            if queue.leaving || left.is_zero() {
                queue.closed = true;
                return None;
            }
            queue = self
                .ready
                .wait_timeout(queue, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }
}

/// The readers that run, of every chat.
struct Room {
    desks: Mutex<Vec<Arc<Desk>>>,
    /// One of them left or became idle.
    changed: Condvar,
}
impl Room {
    fn changed(&self) {
        // Whoever looked before this waits by now.
        drop(self.desks.lock().unwrap_or_else(|p| p.into_inner()));
        self.changed.notify_all();
    }
}
static ROOM: Room = Room {
    desks: Mutex::new(Vec::new()),
    changed: Condvar::new(),
};
/// Which of `desks` gives its place up: one that is leaving anyway, or else
/// the one idle the longest. One at work ends only once it has answered, so
/// where all are, the first to be done is waited for.
fn gives_way(desks: &[Arc<Desk>]) -> Option<&Arc<Desk>> {
    desks
        .iter()
        .filter_map(|desk| {
            let queue = desk.lock();
            queue.idle().then_some((!queue.leaving, queue.used, desk))
        })
        .min_by_key(|(stays, used, _)| (*stays, *used))
        .map(|(_, _, desk)| desk)
}
/// A reader's place among those that run, which it gives up however it ends.
struct Seat(Arc<Desk>);
impl Seat {
    /// Waits for a place, which the reader that was idle longest gives up.
    fn take(desk: &Arc<Desk>) -> Self {
        let mut desks = ROOM.desks.lock().unwrap_or_else(|p| p.into_inner());
        while desks.len() >= READERS {
            if let Some(desk) = gives_way(&desks) {
                desk.leave();
            }
            desks = ROOM
                .changed
                .wait_timeout(desks, Duration::from_secs(1))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        desks.push(desk.clone());
        Self(desk.clone())
    }
}
impl Drop for Seat {
    fn drop(&mut self) {
        let left = {
            let mut queue = self.0.lock();
            queue.closed = true;
            std::mem::take(&mut queue.requests)
        };
        ROOM.desks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|desk| !Arc::ptr_eq(desk, &self.0));
        ROOM.changed.notify_all();
        drop(left);
    }
}
#[cfg(test)]
fn running() -> usize {
    ROOM.desks.lock().unwrap_or_else(|p| p.into_inner()).len()
}

impl RemoteActor {
    /// The launch whose saved conversation has the rest of this one: under
    /// the chat's own account folder, by the ID its agent last confirmed.
    /// `None` where the provider saves nothing that can be read without it.
    fn saved_launch(&self) -> Option<chat::Launch> {
        if self.0.close_only {
            return None;
        }
        let mut launch = self.0.source.launch.clone();
        if !launch.provider.saves_readable_history() {
            return None;
        }
        let state = self.state();
        let shown = self
            .0
            .final_snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|shown| shown.session_id.clone());
        launch.session_id = state
            .confirmed_session
            .clone()
            .or(shown)
            .or_else(|| state.session_id.clone())
            .or(launch.session_id);
        launch.session_id.as_ref()?;
        chat::protocol::align_resume_identity(&mut launch).ok()?;
        Some(launch)
    }
    /// Whether what the helper left is not all that can be shown.
    pub(super) fn reads_saved(&self) -> bool {
        self.saved_launch().is_some()
    }
    fn ask_saved(&self, mut request: Request) -> Result<(), String> {
        let mut reader = self
            .0
            .saved
            .reader
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(desk) = reader.as_ref() {
            match desk.put(request) {
                None => return Ok(()),
                Some(back) => request = back,
            }
        }
        let desk = Arc::new(Desk::new());
        // Nothing else can close it yet.
        let _ = desk.put(request);
        let (remote, own) = (Arc::downgrade(&self.0), desk.clone());
        let started = thread::Builder::new()
            .name("cagents-saved-chat".into())
            .spawn(move || {
                let seat = Seat::take(&own);
                let mut reading = Reader { remote, open: None };
                while let Some(request) = own.take() {
                    reading.serve(request);
                }
                drop(seat);
            });
        if let Err(error) = started {
            let requests = std::mem::take(&mut desk.lock().requests);
            drop(reader);
            drop(requests);
            return Err(error.to_string());
        }
        *reader = Some(desk);
        Ok(())
    }
    /// Has the window moved to where `command` asks of the saved conversation.
    /// One that takes a while is published as loading, and answers `Ok`.
    pub(super) fn page_saved(&self, command: &Command) -> Result<(), String> {
        let number = {
            let _publication = self.0.publication.lock().unwrap_or_else(|p| p.into_inner());
            self.0.saved.asked.fetch_add(1, Ordering::AcqRel) + 1
        };
        let (reply, answer) = mpsc::sync_channel(1);
        self.ask_saved(Request::Page(
            command.clone(),
            Page {
                remote: Arc::downgrade(&self.0),
                number,
                reply,
                answered: false,
            },
        ))?;
        if let Ok(answer) = answer.recv_timeout(PROMPT_ANSWER) {
            return answer;
        }
        {
            let _publication = self.0.publication.lock().unwrap_or_else(|p| p.into_inner());
            if self.0.saved.answered.load(Ordering::Acquire) >= number {
                return answer.try_recv().unwrap_or(Ok(()));
            }
            if self.0.saved.asked.load(Ordering::Acquire) != number {
                return Ok(());
            }
            let mut shown = self
                .0
                .final_snapshot
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(last) = shown.as_ref() {
                let mut loading = last.as_ref().clone();
                loading.generation += 1;
                loading.history_loading = true;
                *shown = Some(Arc::new(loading));
            }
        }
        (self.0.notify)(Update::Presentation);
        Ok(())
    }
    /// Finds text in the whole conversation. `None` where only its helper had
    /// it.
    pub(super) fn find_saved(&self, request: &FindRequest) -> Option<Result<Found, ReadFailure>> {
        self.ask_when_ended(|reply| Request::Find(request.clone(), reply))
    }
    pub(in crate::chat::runtime) fn text_copy(
        &self,
        source: &TextCopySource,
        offset: u64,
    ) -> Result<TextCopyPage, String> {
        if source.scope == chat::TextCopyScope::Conversation
            && let Some(page) =
                self.ask_when_ended(|reply| Request::Copy(source.clone(), offset, reply))
        {
            return page.map_err(|failure| failure.message);
        }
        self.call("text_copy", json!([source, offset]))
    }
    /// The place of one reader's own that `ask` names, in the whole
    /// conversation.
    pub(super) fn own_window_saved(
        &self,
        ask: &Ask,
    ) -> Option<Result<(Scope, Box<Snapshot>), ReadFailure>> {
        self.ask_when_ended(|reply| Request::Own(ask.clone(), reply))
    }
    /// The answer to a question about the saved conversation. A slow one is
    /// asked again by whoever wants it: the reader has got further by then.
    fn ask_when_ended<T>(
        &self,
        request: impl FnOnce(mpsc::SyncSender<Result<T, String>>) -> Request,
    ) -> Option<Result<T, ReadFailure>> {
        let ended = self
            .0
            .final_snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some();
        if !ended || !self.reads_saved() {
            return None;
        }
        let (reply, answer) = mpsc::sync_channel(1);
        Some(match self.ask_saved(request(reply)) {
            Err(error) => Err(error.into()),
            Ok(()) => match answer.recv_timeout(READ_WAIT) {
                Ok(answer) => answer.map_err(ReadFailure::from),
                Err(_) => Err(ReadFailure {
                    message: STILL_READING.into(),
                    transient: true,
                }),
            },
        })
    }
}

/// Why a question about the saved conversation has no answer yet.
const STILL_READING: &str = "The saved messages are still being read";

/// What was saved when it was opened.
enum Reading {
    File(Text),
    Database(PathBuf, Stamp),
}
impl Reading {
    /// `None` where there is nothing.
    fn of(saved: &SavedTranscript) -> std::io::Result<Option<Self>> {
        let reading = match saved {
            SavedTranscript::At(path) => Text::of(path).map(Self::File),
            SavedTranscript::Database(path) => {
                Stamp::of(path).map(|stamp| Self::Database(path.clone(), stamp))
            }
            SavedTranscript::Missing => return Ok(None),
        };
        match reading {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            reading => reading.map(Some),
        }
    }
    /// What became of it since. What is gone is still read from where it was
    /// opened.
    fn change(&self, now: &SavedTranscript) -> Change {
        match (self, now) {
            (_, SavedTranscript::Missing) => Change::None,
            (Self::File(text), SavedTranscript::At(path)) => text.change(path),
            (Self::Database(opened, stamp), SavedTranscript::Database(path)) if opened == path => {
                stamp.change(path)
            }
            _ => Change::Replaced,
        }
    }
    /// How much there is to read from its end, where that can be done.
    fn length(&self) -> u64 {
        match self {
            Self::File(text) => text.length,
            Self::Database(..) => 0,
        }
    }
}

/// A file that is only written to at its end.
#[derive(Debug, PartialEq, Eq)]
struct Text {
    path: PathBuf,
    device: u64,
    inode: u64,
    length: u64,
    modified: (i64, i64),
    /// Its last bytes, which one that only grew still has there.
    sample: Vec<u8>,
}
impl Text {
    /// Opens the file as the parsers do.
    fn open(path: &Path) -> std::io::Result<(File, std::fs::Metadata)> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(std::io::Error::other(
                "The saved conversation must be a regular file",
            ));
        }
        Ok((file, metadata))
    }
    fn of(path: &Path) -> std::io::Result<Self> {
        let (file, metadata) = Self::open(path)?;
        let length = metadata.len();
        Ok(Self {
            path: path.into(),
            device: metadata.dev(),
            inode: metadata.ino(),
            length,
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            sample: Self::sample(&file, length)?,
        })
    }
    fn sample(file: &File, end: u64) -> std::io::Result<Vec<u8>> {
        let from = end.saturating_sub(SAMPLE);
        let mut sample = vec![0; (end - from) as usize];
        file.read_exact_at(&mut sample, from)?;
        Ok(sample)
    }
    fn change(&self, path: &Path) -> Change {
        if path != self.path {
            return Change::Replaced;
        }
        let (file, metadata) = match Self::open(path) {
            Ok(opened) => opened,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Change::None,
            Err(_) => return Change::Replaced,
        };
        if (metadata.dev(), metadata.ino()) != (self.device, self.inode)
            || metadata.len() < self.length
        {
            return Change::Replaced;
        }
        if metadata.len() == self.length
            && (metadata.mtime(), metadata.mtime_nsec()) == self.modified
        {
            return Change::None;
        }
        let kept = Self::sample(&file, self.length);
        if kept.is_ok_and(|sample| sample == self.sample) {
            if metadata.len() == self.length {
                Change::None
            } else {
                Change::Grown
            }
        } else {
            Change::Replaced
        }
    }
}

/// One reading of the file, never mixed with another.
struct Open {
    store: Store,
    adapter: Box<dyn Adapter>,
    messages: Option<Arc<Recognizer>>,
    file: Reading,
    /// How much of the file's end is read, where that is not all of it.
    ending: Option<u64>,
}
impl Open {
    /// Opens the file on its newest page, from no more of its end than that
    /// takes and more than `beyond` bytes of it.
    fn on_end(
        launch: &chat::Launch,
        messages: Option<Arc<Recognizer>>,
        beyond: Option<u64>,
    ) -> Result<Self, Failure> {
        for _ in 0..3 {
            let file = Reading::of(&Self::locate(launch)?)
                .map_err(|error| Failure::Other(error.to_string()))?
                .ok_or(Failure::Missing)?;
            let opened = Self::with(launch, &messages, beyond, file)?;
            // What was opened may already be another than what was looked at.
            if opened.file.change(&Self::locate(launch)?) != Change::Replaced {
                return Ok(opened);
            }
        }
        Err("The saved conversation keeps changing".to_owned().into())
    }
    fn locate(launch: &chat::Launch) -> Result<SavedTranscript, Failure> {
        chat::protocol::saved_transcript(launch).map_err(|error| Failure::Other(error.to_string()))
    }
    fn with(
        launch: &chat::Launch,
        messages: &Option<Arc<Recognizer>>,
        beyond: Option<u64>,
        file: Reading,
    ) -> Result<Self, Failure> {
        let read = |ending: Option<u64>| -> Result<_, SetupError> {
            let (mut spec, mut adapter) = chat::protocol::create_saved_pages(launch, ending)?;
            if !matches!(spec.transport, TransportSpec::History) {
                return Err("The saved conversation cannot be read without its agent".into());
            }
            spec.messages = messages.clone();
            let mut initial = adapter.initialize_for_start()?;
            refuse(&initial)?;
            Ok((preflight_for_start(&spec, &mut initial)?, adapter))
        };
        let endings = chat::protocol::saved_endings(launch.provider, file.length())
            .filter(|ending| beyond.is_none_or(|beyond| *ending > beyond));
        for ending in endings {
            match read(Some(ending)) {
                Ok((store, adapter)) => {
                    return Ok(Self {
                        store,
                        adapter,
                        messages: messages.clone(),
                        file,
                        ending: Some(ending),
                    });
                }
                Err(error) => tracing::debug!(ending, %error, "Reading more of a saved chat"),
            }
        }
        let (store, adapter) = read(None).map_err(|error| Failure::Other(error.to_string()))?;
        Ok(Self {
            store,
            adapter,
            messages: messages.clone(),
            file,
            ending: None,
        })
    }
    /// Reads the page before those cached. `false` where the file's end that
    /// is read has no more, and more of it has to be.
    fn earlier(&mut self) -> Result<bool, Failure> {
        let step = self
            .adapter
            .command(Command::LoadEarlier)
            .and_then(|step| refuse(&step).map(|()| step).map_err(|e| e.to_string()));
        let step = match step {
            Ok(step) => step,
            Err(_) if self.ending.is_some() => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let before = self.store.len();
        let mut paged = false;
        for mut event in step.events {
            paged |= matches!(event, chat::Event::History { .. });
            recognize_event(self.messages.as_deref(), &mut event);
            self.store.apply(event)?;
        }
        if !paged && self.store.len() == before {
            return Err("The saved conversation gave no earlier page"
                .to_owned()
                .into());
        }
        Ok(true)
    }
}
/// Says why a step holds no page.
fn refuse(step: &chat::protocol::Step) -> Result<(), SetupError> {
    if !step.writes.is_empty() {
        return Err("A saved conversation wants to write to an agent".into());
    }
    step.events.iter().try_for_each(|event| match event {
        chat::Event::HistoryError(error) => Err(SetupError::Unavailable(error.clone())),
        _ => Ok(()),
    })
}

/// How far the places of the saved conversation are from those the reader's
/// window counts by: an item `index` items into the one is `index - shift`
/// into the other. A chat counts from the oldest message it has loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Shift(i64);
impl Shift {
    fn saved(self, shown: u64) -> i64 {
        shown as i64 + self.0
    }
    fn shown(self, saved: u64) -> i64 {
        saved as i64 - self.0
    }
}

/// Where the newest rows a helper left are in the saved conversation.
struct Ending {
    /// The place of the last one that both have, and the place its helper
    /// counted for it.
    saved: u64,
    shown: u64,
    /// How many of them come after it. Only the running chat had those, as a
    /// notice of its own.
    apart: u64,
    /// How many items the file has after it.
    added: u64,
}
impl Ending {
    /// `None` where the file has none of them, as far as it was read.
    fn of(left: &Snapshot, store: &Store) -> Result<Option<Self>, Failure> {
        let mut asked = 0;
        for ((row, index), apart) in item_indexes(left).into_iter().rev().zip(0..) {
            if !names_one(row) {
                asked += 1;
                continue;
            }
            if let Some(saved) = store.index_of(row)? {
                // What the person wrote after it is in both, under another ID.
                let both = store
                    .beside(row, Turn::Later, asked as usize + ASTRAY as usize)?
                    .into_iter()
                    .flatten()
                    .filter(|id| !names_one(id) || id.starts_with(PICTURE))
                    .count() as u64;
                let both = both.min(asked);
                return Ok(Some(Self {
                    saved,
                    shown: left.history.before + index,
                    apart: apart - both,
                    added: store.len().saturating_sub(saved + 1 + both),
                }));
            }
        }
        Ok(None)
    }
}

struct Reader {
    remote: Weak<Remote>,
    open: Option<Open>,
}
impl Reader {
    fn serve(&mut self, request: Request) {
        match request {
            Request::Page(command, page) => {
                if !page.wanted() {
                    page.answer(Err("The window went elsewhere".into()));
                    return;
                }
                let window = self.page(&command, &page).map_err(String::from);
                if let Err(error) = &window {
                    tracing::debug!(%error, ?command, "a saved chat's page was not read");
                }
                page.answer(window);
            }
            Request::Find(request, reply) => {
                let _ = reply.try_send(self.find(&request).map_err(String::from));
            }
            Request::Own(ask, reply) => {
                let window = self.own(&ask);
                let reads_on = matches!(
                    window,
                    Ok((
                        Scope::Own {
                            earlier: Earlier::Loading,
                            ..
                        },
                        _
                    ))
                );
                let _ = reply.try_send(
                    window
                        .map(|(scope, snapshot)| (scope, Box::new(snapshot)))
                        .map_err(String::from),
                );
                if reads_on {
                    self.read_on();
                }
            }
            Request::Copy(source, offset, reply) => {
                let _ = reply.try_send(self.copy(&source, offset).map_err(String::from));
            }
        }
    }
    /// Reads further back for a reader who was told more is on its way, and
    /// has them ask for it.
    fn read_on(&mut self) {
        let until = Instant::now() + SEARCH_STEP;
        while Instant::now() < until && self.read_back().unwrap_or(false) {}
        if let Ok(remote) = self.remote() {
            (remote.0.notify)(Update::Presentation);
        }
    }
    fn remote(&self) -> Result<RemoteActor, Failure> {
        self.remote
            .upgrade()
            .map(RemoteActor)
            .ok_or_else(|| Failure::Other("The chat is gone".into()))
    }
    fn shown(&self) -> Result<Arc<Snapshot>, Failure> {
        let remote = self.remote()?;
        let shown = remote
            .0
            .final_snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        shown.ok_or_else(|| Failure::Other("The chat has not ended".into()))
    }
    /// The newest rows its helper left, where those are all of its end.
    fn left(&self, shown: &Snapshot) -> Result<Option<Snapshot>, Failure> {
        let remote = self.remote()?;
        let newest = remote
            .0
            .final_newest
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        Ok(newest.map(|newest| newest.shown_in(shown)))
    }
    fn reopen(&mut self, beyond: Option<u64>) -> Result<(), Failure> {
        let (launch, messages) = {
            let remote = self.remote()?;
            (
                remote.saved_launch().ok_or(Failure::Missing)?,
                remote.0.saved.messages.get().cloned(),
            )
        };
        // The one it replaces goes first, with its cache.
        self.open = None;
        self.open = Some(Open::on_end(&launch, messages, beyond)?);
        Ok(())
    }
    /// The reading that is open, or a new one where the file is another.
    /// `newest` wants what was added to it since as well.
    fn opened(&mut self, newest: bool) -> Result<&mut Open, Failure> {
        let stale = match &self.open {
            None => true,
            Some(open) => {
                let launch = self.remote()?.saved_launch().ok_or(Failure::Missing)?;
                match open.file.change(&Open::locate(&launch)?) {
                    Change::None => false,
                    Change::Grown => newest,
                    Change::Replaced => true,
                }
            }
        };
        if stale {
            self.reopen(None)?;
        }
        self.reading()
    }
    fn reading(&mut self) -> Result<&mut Open, Failure> {
        self.open
            .as_mut()
            .ok_or_else(|| Failure::Other("The saved conversation is closed".into()))
    }
    /// Reads one page further back. `false` at the conversation's start.
    fn read_back(&mut self) -> Result<bool, Failure> {
        let open = self.reading()?;
        if !open.store.has_provider_earlier() {
            return Ok(false);
        }
        let read = open.ending;
        match open.earlier() {
            Ok(true) => {}
            Ok(false) => self.reopen(read)?,
            // Its parser is past the page that its store may lack, so whoever
            // asks again has it read anew.
            Err(failure) => {
                self.open = None;
                return Err(failure);
            }
        }
        Ok(true)
    }
    /// Where `shown` is in the saved conversation, by a row both have. Reads
    /// as far back as that row should be.
    fn shift(&mut self, shown: &Snapshot, page: Option<&Page>) -> Result<Shift, Failure> {
        let rows = item_indexes(shown);
        let count = rows.last().map_or(0, |(_, index)| index + 1);
        let left = self.left(shown)?;
        loop {
            let store = &self.reading()?.store;
            for (row, index) in rows.iter().filter(|(row, _)| names_one(row)) {
                if let Some(at) = store.index_of(row)? {
                    return Ok(Shift(at as i64 - (shown.history.before + index) as i64));
                }
            }
            let ending = match &left {
                Some(left) => Ending::of(left, store)?,
                None => None,
            };
            // Where none of the end the helper left is read yet, more than
            // that was added to the file.
            let beyond = left.is_some() && ending.is_none();
            let added = ending.as_ref().map_or(0, |ending| ending.added);
            let far = added + shown.history.after + count + ASTRAY;
            if !beyond && store.len() >= far || !self.read_back()? {
                // Only what the running chat said of itself is shown. It is
                // placed by the end its helper left, which else is the saved
                // conversation's.
                return Ok(match ending {
                    Some(ending) => Shift(ending.saved as i64 - ending.shown as i64),
                    None => {
                        let total = shown.history.before + count + shown.history.after;
                        Shift(self.reading()?.store.len() as i64 - total as i64)
                    }
                });
            }
            self.go_on(page)?;
        }
    }
    /// Stops a read that nobody waits for.
    fn go_on(&self, page: Option<&Page>) -> Result<(), Failure> {
        let wanted = match page {
            Some(page) => page.wanted(),
            None => self.remote.strong_count() > 0,
        };
        if wanted {
            Ok(())
        } else {
            Err("The window went elsewhere".to_owned().into())
        }
    }
    fn page(&mut self, command: &Command, page: &Page) -> Result<Snapshot, Failure> {
        let shown = self.shown()?;
        let end = matches!(command, Command::Refresh);
        if let Err(failure) = self.opened(end).map(drop) {
            // What was added can't be read, but the end its helper left can.
            return match self.left(&shown)? {
                Some(left) if end => Ok(left),
                _ => Err(failure),
            };
        }
        let mut shift = self.shift(&shown, Some(page))?;
        match command {
            Command::Seek { index } => {
                loop {
                    if shift.saved(*index) >= AHEAD as i64 || !self.read_back()? {
                        break;
                    }
                    self.go_on(Some(page))?;
                    shift = self.shift(&shown, Some(page))?;
                }
                let store = &mut self.reading()?.store;
                let last = store.len().saturating_sub(1) as i64;
                let at = shift.saved(*index).clamp(0, last.max(0)) as u64;
                store.latest();
                store.seek(at)?;
                let window = store.window()?;
                self.place(&shown, window, shift, false)
            }
            Command::Refresh => {
                let store = &mut self.reading()?.store;
                store.latest();
                let window = store.window()?;
                self.place(&shown, window, shift, false)
            }
            Command::LoadEarlier => {
                loop {
                    let store = &self.reading()?.store;
                    let first = match saved_rows(&shown, store)?.first() {
                        Some(row) => store.index_of(row)?,
                        None => None,
                    };
                    let before =
                        first.unwrap_or_else(|| shift.saved(shown.history.before).max(0) as u64);
                    if before >= AHEAD || !self.read_back()? {
                        break;
                    }
                    self.go_on(Some(page))?;
                    shift = self.shift(&shown, Some(page))?;
                }
                let store = &mut self.reading()?.store;
                let rows = saved_rows(&shown, store)?;
                let rows = || rows.iter().map(String::as_str);
                match store.page_from(rows(), Turn::Earlier)? {
                    Some(window) => self.place(&shown, window, shift, true),
                    None if !store.holds_any(rows())? => {
                        let before = shift.saved(shown.history.before).max(0) as u64;
                        store.latest();
                        store.seek(before.saturating_sub(AHEAD))?;
                        let window = store.window()?;
                        self.place(&shown, window, shift, true)
                    }
                    // They were shown its start already.
                    None => Ok(Snapshot {
                        has_earlier: false,
                        history: HistoryExtent {
                            before: 0,
                            unfetched: Some(0),
                            ..shown.history
                        },
                        ..shown.as_ref().clone()
                    }),
                }
            }
            Command::LoadLater => {
                let later = |store: &mut Store| {
                    let rows = saved_rows(&shown, store)?;
                    let rows = rows.iter().map(String::as_str);
                    store.page_from(rows, Turn::Later).map_err(Failure::from)
                };
                let mut window = later(&mut self.reading()?.store)?;
                if window.as_ref().is_none_or(|window| !window.has_later) {
                    // What was added since is read once they come to it, not
                    // for every page of a conversation that is written to.
                    self.opened(true)?;
                    shift = self.shift(&shown, Some(page))?;
                    window = later(&mut self.reading()?.store)?;
                }
                if let Some(window) = window {
                    return self.place(&shown, window, shift, false);
                }
                // Only the helper had what comes after this, unless the file
                // went on from there.
                let left = self.left(&shown)?;
                let added = match &left {
                    Some(left) => Ending::of(left, &self.reading()?.store)?
                        .is_some_and(|ending| ending.added > 0),
                    None => false,
                };
                left.filter(|_| !added)
                    .ok_or_else(|| "No newer cached transcript is available".to_owned().into())
            }
            _ => Err("Not a page".to_owned().into()),
        }
    }
    /// `window` of the saved conversation as the one `shown` turns to, which
    /// goes on counting from where it did. Only `grows` lets it count from
    /// further back, as a chat does when it loads what comes before.
    fn place(
        &mut self,
        shown: &Snapshot,
        window: crate::chat::runtime::store::Window,
        shift: Shift,
        grows: bool,
    ) -> Result<Snapshot, Failure> {
        let left = self.left(shown)?;
        let store = &self.reading()?.store;
        let mut copies = Snapshot::default();
        store.publish_copy_sources(&mut copies);
        let mut sources = copies.text_copy_sources.conversation;
        let mut items = window.items;
        let mut known = window.history.earlier();
        let mut has_earlier = window.has_earlier;
        let mut before = shift.shown(window.history.before);
        if before < 0 && !grows {
            // The items before the first one it counts would move the others.
            let skipped = item_starts(&items)
                .nth(before.unsigned_abs() as usize)
                .unwrap_or(0);
            items.drain(..skipped);
            sources.drain(..skipped.min(sources.len()));
            has_earlier |= skipped > 0;
            known += before.unsigned_abs();
            before = 0;
        } else if grows && shift.0 > 0 {
            self.remote()?.count_from_further_back(shift.0 as u64);
            before = window.history.before as i64;
        }
        if !has_earlier {
            before = 0;
        }
        let before = before.max(0) as u64;
        let (mut has_later, mut after) = (window.has_later, window.history.after);
        if let Some(left) = left {
            match Ending::of(&left, &self.reading()?.store)? {
                Some(ending) if ending.added > 0 => {
                    self.remote()?
                        .0
                        .saved
                        .outgrown
                        .store(true, Ordering::Release);
                }
                // What only the running chat had comes after what was saved.
                Some(ending) if ending.apart > 0 => {
                    has_later = true;
                    after += ending.apart;
                }
                _ => {}
            }
        }
        let unfetched = window
            .history
            .unfetched
            .map(|_| known.saturating_sub(before));
        Ok(Snapshot {
            items,
            text_copy_sources: chat::TextCopySources {
                conversation: sources,
                ..shown.text_copy_sources.clone()
            },
            has_earlier: has_earlier || before > 0,
            has_later,
            history: HistoryExtent {
                before,
                after,
                unfetched,
            },
            ..shown.clone()
        })
    }
    fn find(&mut self, request: &FindRequest) -> Result<Found, Failure> {
        self.opened(false)?;
        let mut shift = self.shift(&*self.shown()?, None)?;
        if shift.0 > 0 {
            // What it finds is counted from the oldest item read, as in a
            // chat that loaded this far back.
            let remote = self.remote()?;
            remote.count_from_further_back(shift.0 as u64);
            (remote.0.notify)(Update::Presentation);
            shift = self.shift(&*self.shown()?, None)?;
        }
        let shown = self.shown()?;
        let left = self.left(&shown)?;
        let store = &mut self.reading()?.store;
        let rows = saved_as(&shown, store)?;
        let mut request = request.clone();
        if let Some(known) = &mut request.known
            && !names_one(known)
        {
            let saved = match (saved_row(&rows, known), &left) {
                (None, Some(left)) => saved_row(&saved_as(left, store)?, known),
                (saved, _) => saved,
            };
            *known = saved.unwrap_or_else(|| known.clone());
        }
        let mut found = store.reader().map_err(String::from)?.find(&request)?;
        let ahead = (-shift.0).max(0) as u64;
        found.start += ahead;
        found.end += ahead;
        if let Some(known) = &mut found.known {
            *known += ahead;
        }
        for found in &mut found.matches {
            found.index += ahead;
            // The window looks for it among the rows it shows.
            if let Some((shown, _)) = rows.iter().find(|(_, saved)| *saved == found.item) {
                found.item.clone_from(shown);
            }
        }
        let later = match request.message {
            Some(side) => side == Side::Later,
            None => matches!(request.from, Start::After(_)),
        };
        if found.done && !later && self.reading()?.store.has_provider_earlier() {
            found.earlier = Earlier::Loading;
            // The next question finds these.
            let until = Instant::now() + SEARCH_STEP;
            while Instant::now() < until && self.read_back()? {}
        }
        Ok(found)
    }
    fn own(&mut self, ask: &Ask) -> Result<(Scope, Snapshot), Failure> {
        let until = Instant::now() + READ_WAIT / 2;
        self.opened(false)?;
        let shown = self.shown()?;
        let left = self.left(&shown)?;
        loop {
            let mut snapshot = shown.as_ref().clone();
            // Whoever reads apart from the window opened on the rows that the
            // helper left, and holds them under its IDs.
            let store = &mut self.reading()?.store;
            let (rows, added) = match &left {
                Some(left) => (
                    saved_as(left, store)?,
                    Ending::of(left, store)?.is_some_and(|ending| ending.added > 0),
                ),
                None => Default::default(),
            };
            let mut ask = ask.clone();
            for row in [&mut ask.from, &mut ask.before].into_iter().flatten() {
                if let Some(saved) = saved_row(&rows, row) {
                    *row = saved;
                }
            }
            let (full, earlier) = store.own_into(&mut snapshot, &ask, true)?;
            // They stay so, except beside newer ones that may have the same.
            if !added {
                for item in &mut snapshot.items {
                    let id = whole(&item.id);
                    if let Some((left, _)) = rows.iter().find(|(_, saved)| saved == id) {
                        let id = format!("{left}{}", &item.id[id.len()..]);
                        Arc::make_mut(item).id = id;
                    }
                }
            }
            snapshot.text_copy_sources.conversation_revision =
                shown.text_copy_sources.conversation_revision;
            // A row further back than was read yet reads as one that is gone.
            let astray = [&ask.from, &ask.before]
                .into_iter()
                .flatten()
                .map(|row| self.reading()?.store.index_of(row).map_err(Failure::from))
                .collect::<Result<Vec<_>, _>>()?
                .contains(&None);
            if (earlier == Earlier::Loading || astray)
                && Instant::now() < until
                && self.read_back()?
            {
                continue;
            }
            snapshot.history_loading = false;
            return Ok((
                Scope::Own {
                    full,
                    earlier,
                    // Another reading may count its changes the same.
                    rows: 0,
                },
                snapshot,
            ));
        }
    }
    fn copy(&mut self, source: &TextCopySource, offset: u64) -> Result<TextCopyPage, Failure> {
        self.opened(false)?;
        let shown = self.shown()?;
        let windows = [Some(shown.as_ref().clone()), self.left(&shown)?];
        // The one that gave the text may have ended since. Its row says what
        // it was of.
        let held = windows.iter().flatten().find_map(|window| {
            window
                .items
                .iter()
                .zip(&window.text_copy_sources.conversation)
                .find(|(_, held)| held.as_ref() == Some(source))
                .map(|(item, _)| (window, item.id.as_str()))
        });
        let reader = |open: &mut Open, source: &TextCopySource| -> Result<TextCopyPage, Failure> {
            let reader = open.store.reader().map_err(String::from)?;
            Ok(reader.text_copy(source, offset)?)
        };
        let Some((window, row)) = held else {
            return reader(self.reading()?, source);
        };
        loop {
            let store = &self.reading()?.store;
            let saved = if names_one(row) {
                Some(row.to_owned())
            } else {
                saved_row(&saved_as(window, store)?, row)
            };
            let own = match saved {
                Some(saved) => store.copy_source_of(&saved)?,
                None => None,
            };
            if let Some(own) = own {
                if own.bytes != source.bytes {
                    return Err(chat::TEXT_COPY_CHANGED.to_owned().into());
                }
                let page = reader(self.reading()?, &own)?;
                return Ok(TextCopyPage {
                    source: source.clone(),
                    ..page
                });
            }
            if !self.read_back()? {
                return Err(chat::TEXT_COPY_UNAVAILABLE.to_owned().into());
            }
            self.go_on(None)?;
        }
    }
}
impl RemoteActor {
    /// Counts the windows of an ended chat from `items` further back.
    fn count_from_further_back(&self, items: u64) {
        {
            let _publication = self.0.publication.lock().unwrap_or_else(|p| p.into_inner());
            let count = |history: &mut HistoryExtent| {
                history.before += items;
                history.unfetched = history.unfetched.map(|left| left.saturating_sub(items));
            };
            for window in [&self.0.final_snapshot, &self.0.final_left] {
                if let Some(window) = window.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
                    let window = Arc::make_mut(window);
                    count(&mut window.history);
                    window.generation += 1;
                }
            }
            if let Some(newest) = self
                .0
                .final_newest
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_mut()
            {
                count(Arc::make_mut(newest).history_mut());
            }
        }
    }
}

fn whole(row: &str) -> &str {
    chat::TranscriptPart::parse(row).map_or(row, |part| part.item)
}
/// Where in `items` each item's first row is: a long message has several.
fn item_starts(items: &[Arc<Item>]) -> impl Iterator<Item = usize> {
    items
        .chunk_by(|row, next| whole(&row.id) == whole(&next.id))
        .scan(0, |at, rows| {
            let start = *at;
            *at += rows.len();
            Some(start)
        })
}
/// The rows of `window`, each with how many of its items come before it.
fn item_indexes(window: &Snapshot) -> Vec<(&str, u64)> {
    window
        .items
        .chunk_by(|row, next| whole(&row.id) == whole(&next.id))
        .zip(0..)
        .map(|(rows, index)| (rows[0].id.as_str(), index))
        .collect()
}

/// Whether `row` is the same one wherever its conversation is read. An ACP
/// agent gives no ID to what the person wrote, which is only counted, and an
/// agent that ran counted more than its saved conversation has.
fn names_one(row: &str) -> bool {
    !row.starts_with("acp:")
}
/// How the ID of a picture the person sent begins in a saved conversation. The
/// running chat counts it with what they wrote.
const PICTURE: &str = "acp-image:";

/// The IDs of what the person wrote in `window`, each with the one it has in
/// the saved conversation. They are told by their order between the rows that
/// have the same ID in both, and by their text.
fn saved_as(window: &Snapshot, store: &Store) -> Result<Vec<(String, String)>, Failure> {
    let sources = &window.text_copy_sources.conversation;
    let rows: Vec<_> = item_starts(&window.items)
        .map(|at| (&window.items[at], sources.get(at).and_then(Option::as_ref)))
        .collect();
    let mut pairs = Vec::new();
    if rows.iter().all(|(item, _)| names_one(&item.id)) {
        return Ok(pairs);
    }
    let mut both = Vec::new();
    for (at, (item, _)) in rows.iter().enumerate() {
        if names_one(&item.id) && store.beside(&item.id, Turn::Later, 0)?.is_some() {
            both.push(at);
        }
    }
    let Some(&first) = both.first() else {
        return Ok(pairs);
    };
    let ends = both.iter().skip(1).copied().chain([rows.len()]);
    let after = both
        .iter()
        .zip(ends)
        .map(|(&from, to)| (from, Turn::Later, (from + 1..to).collect::<Vec<_>>()));
    let before = (first, Turn::Earlier, (0..first).rev().collect());
    for (from, turn, between) in std::iter::once(before).chain(after) {
        let written: Vec<_> = between
            .iter()
            .map(|&at| rows[at])
            .filter(|(item, _)| {
                !names_one(&item.id) && !matches!(item.content, chat::ItemContent::Image { .. })
            })
            .collect();
        if written.is_empty() {
            continue;
        }
        let most = between.len() + ASTRAY as usize;
        let beside = store.beside(&rows[from].0.id, turn, most)?;
        let mut saved = beside
            .into_iter()
            .flatten()
            .take_while(|id| !both.iter().any(|&at| whole(&rows[at].0.id) == id))
            .filter(|id| !names_one(id))
            .peekable();
        for (item, source) in written {
            let Some(id) = saved.peek() else {
                break;
            };
            // One that was refused may not be saved. What another agent or
            // cagents wrote is shown as a notice, which has no text to copy.
            let alike = match (&item.content, store.copy_source_of(id)?) {
                (chat::ItemContent::Text { text, .. }, Some(own)) => {
                    source.is_none_or(|source| source.bytes == own.bytes)
                        && same_text(&item.id, text, store, &own)
                }
                (chat::ItemContent::Text { .. }, None) | (_, Some(_)) => false,
                (_, None) => true,
            };
            if !alike {
                continue;
            }
            pairs.push((whole(&item.id).to_owned(), id.clone()));
            saved.next();
        }
    }
    Ok(pairs)
}
/// The IDs that the rows of `window` have in the saved conversation. What the
/// person wrote is left out where it can't be told which it is.
fn saved_rows(window: &Snapshot, store: &Store) -> Result<Vec<String>, Failure> {
    let written = saved_as(window, store)?;
    let rows = window.items.iter().map(|item| item.id.as_str());
    Ok(rows
        .filter_map(|row| {
            if names_one(row) {
                Some(row.to_owned())
            } else {
                saved_row(&written, row)
            }
        })
        .collect())
}
/// Whether `text`, which `row` shows, is what `saved` has in its place, as far
/// as a page of each goes. The row can be a later part of a long message.
fn same_text(row: &str, text: &str, store: &Store, saved: &TextCopySource) -> bool {
    let start = chat::TranscriptPart::parse(row).map_or(0, |part| part.fields[0].0);
    let Ok(page) = store.copy_page(saved, start as u64, false) else {
        return false;
    };
    let most = text.len().min(page.text.len());
    text.as_bytes()[..most] == page.text.as_bytes()[..most]
}
/// The ID `row` has in the saved conversation.
fn saved_row(rows: &[(String, String)], row: &str) -> Option<String> {
    let item = whole(row);
    let (_, saved) = rows.iter().find(|(shown, _)| shown == item)?;
    Some(format!("{saved}{}", &row[item.len()..]))
}

#[cfg(test)]
mod tests;
