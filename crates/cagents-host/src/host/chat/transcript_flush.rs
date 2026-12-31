//! Has the disk keep what providers write of a person's turns.
//!
//! Claude Code, Codex and Oh My Pi append to one file per conversation and
//! never flush it, and Antigravity commits to one database per conversation
//! without flushing that. So the kernel writes it out when it gets to it, up
//! to half a minute later. If the power goes before that, the prompt or answer
//! a person just sent is gone, and a young conversation altogether, while
//! cagents' own records, which are flushed, still name both.
//!
//! Flushing a conversation file on every agent update causes severe filesystem
//! write amplification (especially on copy-on-write filesystems such as btrfs)
//! without protecting anything a person typed or decided. The daemon therefore
//! flushes a conversation file only after a person writes to that chat (or once
//! when reattaching to a provider that outlived an earlier daemon), stopping as
//! soon as the write is on disk. What agents write on their own — ongoing tool
//! calls, replies, autonomous runs and subagent files — is left to the kernel,
//! while cagents' own flushed records replay unfinished agent and automation
//! prompts after power loss. Muse flushes its own after every record.
//!
//! Nothing waits for it: a trigger is handed to one thread, which alone looks
//! for files and touches the disk. A disk that hangs holds up that thread and
//! no chat.

use std::{
    collections::{BTreeMap, HashMap},
    fs::{File, OpenOptions},
    io,
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    time::{Duration, Instant, SystemTime},
};

use crate::{
    agent::Provider,
    chat::Launch,
    host::{
        service::{self, Next},
        state::{HostLock, HostState},
    },
    model::TerminalId,
};

const SERVICE: &str = "cagents-transcript-flush";

/// The wait before each look at a conversation waiting for a flush. Its
/// provider can write a moment after it accepted the prompt, and one that is
/// only starting has no file for a while. Each look skips flushing if the file
/// has not grown since the last flush.
const LOOKS: [Duration; 3] = [
    Duration::from_millis(500),
    Duration::from_secs(5),
    Duration::from_secs(10),
];

/// The least time between two looks at one conversation, however often a person
/// writes to it.
const BETWEEN: Duration = Duration::from_secs(5);

/// How long a conversation is remembered after its last look, so that the next
/// one keeps its distance and flushes no more than what is new.
const REMEMBERED: Duration = Duration::from_secs(60 * 60);

/// How many requests wait for the thread. More come only while the disk holds
/// it up, and are let go.
const WAITING: usize = 256;

/// Tracks which chats currently have an unfulfilled flush pending so hot
/// provider update paths skip locking and channel sends with one atomic load.
/// Each pending entry carries a monotonically increasing token so a worker
/// finishing an older look never clears a newer concurrent trigger.
#[derive(Default)]
struct Pending {
    count: AtomicUsize,
    next: AtomicU64,
    chats: Mutex<HashMap<TerminalId, u64>>,
}

impl Pending {
    fn contains(&self, chat: TerminalId) -> bool {
        if self.count.load(Ordering::Acquire) == 0 {
            return false;
        }
        self.chats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&chat)
    }

    /// Marks `chat` pending with a fresh token.
    fn mark(&self, chat: TerminalId) -> u64 {
        let token = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let mut chats = self
            .chats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if chats.insert(chat, token).is_none() {
            self.count.fetch_add(1, Ordering::Release);
        }
        token
    }

    /// Clears `chat` only if its active token still matches `token`.
    fn clear(&self, chat: TerminalId, token: u64) {
        let mut chats = self
            .chats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if chats.get(&chat).copied() == Some(token) {
            chats.remove(&chat);
            self.count.fetch_sub(1, Ordering::Release);
        }
    }
}

enum Request {
    PersonWrote {
        chat: TerminalId,
        launch: Option<Launch>,
        token: u64,
    },
    Reattached {
        chat: TerminalId,
        launch: Launch,
        token: u64,
    },
    Launch {
        chat: TerminalId,
        launch: Launch,
    },
}

#[derive(Clone)]
pub(in crate::host) struct Handle {
    sender: SyncSender<Request>,
    pending: Arc<Pending>,
}

impl Handle {
    /// A person just sent a prompt, slash command, or answer to `chat`. Never
    /// waits, so it may be called under any lock.
    pub(in crate::host) fn person_wrote(&self, chat: TerminalId, launch: Option<Launch>) {
        let token = self.pending.mark(chat);
        if self
            .sender
            .try_send(Request::PersonWrote {
                chat,
                launch,
                token,
            })
            .is_err()
        {
            self.pending.clear(chat, token);
            tracing::debug!(%chat, "a conversation's file is left to the kernel to write out");
        }
    }

    /// `chat` reattached to a provider that outlived an earlier daemon. Never
    /// waits, so it may be called under any lock.
    pub(in crate::host) fn reattached(&self, chat: TerminalId, launch: Launch) {
        let token = self.pending.mark(chat);
        if self
            .sender
            .try_send(Request::Reattached {
                chat,
                launch,
                token,
            })
            .is_err()
        {
            self.pending.clear(chat, token);
            tracing::debug!(%chat, "a conversation's file is left to the kernel to write out");
        }
    }

    /// Whether `chat` is currently waiting for a person-triggered or reattach
    /// flush. Fast-paths to one atomic load when no chat is pending.
    pub(in crate::host) fn is_pending(&self, chat: TerminalId) -> bool {
        self.pending.contains(chat)
    }

    /// Supplies the latest `launch` for a chat that already has a pending
    /// flush, e.g. once a brand-new conversation learns its provider session ID.
    pub(in crate::host) fn launch_known(&self, chat: TerminalId, launch: Launch) {
        if !self.is_pending(chat) {
            return;
        }
        if self
            .sender
            .try_send(Request::Launch { chat, launch })
            .is_err()
        {
            tracing::debug!(%chat, "a conversation's updated launch could not be sent to flush");
        }
    }
}

/// Starts the thread, which ends with the last [`Handle`].
pub(in crate::host) fn start() -> io::Result<Handle> {
    let (sender, changes) = mpsc::sync_channel(WAITING);
    let pending = Arc::new(Pending::default());
    let mut worker = Worker {
        changes,
        pending: Arc::clone(&pending),
        conversations: BTreeMap::new(),
    };
    service::spawn(SERVICE, Duration::from_secs(1), move || worker.step())?;
    Ok(Handle { sender, pending })
}

/// A person just wrote to `id` (prompt, slash command, answer, or queued send).
/// Reads the chat's current launch without acquiring `HostState`.
pub(in crate::host) fn person_wrote(host: &HostLock, id: TerminalId) {
    if let Some(flush) = host.services().transcript_flush() {
        let launch = host
            .chat_presentation()
            .stream(id)
            .map(|stream| stream.lock().current_session().launch);
        flush.person_wrote(id, launch);
    }
}

/// `id` was just put in `chats`, connected again to a provider that outlived
/// an earlier daemon. What that daemon had yet to flush, nothing announces to
/// this one.
pub(in crate::host) fn reattached(state: &HostState, id: TerminalId) {
    if let (Some(flush), Some(record)) = (state.services.transcript_flush(), state.chats.get(&id)) {
        flush.reattached(id, record.current_session().launch);
    }
}

struct Worker {
    changes: Receiver<Request>,
    pending: Arc<Pending>,
    conversations: BTreeMap<TerminalId, Conversation>,
}

impl Worker {
    fn step(&mut self) -> Next {
        let due = self.conversations.values().filter_map(|chat| chat.due);
        let change = match due.min() {
            Some(due) => self
                .changes
                .recv_timeout(due.saturating_duration_since(Instant::now())),
            None => self
                .changes
                .recv()
                .map_err(|_| RecvTimeoutError::Disconnected),
        };
        let now = Instant::now();
        match change {
            Ok(request) => self.handle_request(request, now),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Next::Stop,
        }
        // One in each step, so changes don't pile up behind a slow disk, and the
        // one that waited longest, so that none is passed over.
        let due = self
            .conversations
            .iter_mut()
            .filter(|(_, conversation)| conversation.due.is_some_and(|due| due <= now))
            .min_by_key(|(_, conversation)| conversation.due);
        if let Some((&chat, conversation)) = due {
            // Before the look, so that one that panics isn't due again at once.
            conversation.looking(now);
            let settled = conversation.look(chat);
            if settled {
                conversation.settle();
            }
            if conversation.due.is_none() {
                conversation.goal = None;
                self.pending.clear(chat, conversation.token);
            }
        }
        Next::Continue
    }

    fn handle_request(&mut self, request: Request, now: Instant) {
        self.conversations
            .retain(|_, conversation| !conversation.is_forgotten(now));
        match request {
            Request::PersonWrote {
                chat,
                launch,
                token,
            } => {
                self.conversations
                    .entry(chat)
                    .or_insert_with(|| Conversation::new(launch.clone()))
                    .person_wrote(launch, token, now);
            }
            Request::Reattached {
                chat,
                launch,
                token,
            } => {
                self.conversations
                    .entry(chat)
                    .or_insert_with(|| Conversation::new(Some(launch.clone())))
                    .reattached(launch, token, now);
            }
            Request::Launch { chat, launch } => {
                if let Some(conversation) = self.conversations.get_mut(&chat) {
                    conversation.launch_known(launch, now);
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Goal {
    /// Run the bounded [`LOOKS`] window after a person writes so steered,
    /// queued, or newly created transcripts are flushed even if the agent is
    /// already streaming, without flushing ongoing agent output afterwards.
    PersonWrite,
    /// Flush once on reattach to a provider that outlived an earlier daemon.
    Reattach,
}

struct Conversation {
    launch: Option<Launch>,
    /// When it is looked at next. `None` once it settled or exhausted its looks.
    due: Option<Instant>,
    /// How many of [`LOOKS`] it had since it was scheduled.
    looks: usize,
    looked: Option<Instant>,
    flushed: Option<Flushed>,
    goal: Option<Goal>,
    token: u64,
}

impl Conversation {
    fn new(launch: Option<Launch>) -> Self {
        Self {
            launch,
            due: None,
            looks: 0,
            looked: None,
            flushed: None,
            goal: None,
            token: 0,
        }
    }

    /// A person wrote to this conversation. Schedules the bounded [`LOOKS`]
    /// retry window so the prompt lands on disk even if the provider writes it
    /// after an ongoing agent line or creates a new file a moment later.
    fn person_wrote(&mut self, launch: Option<Launch>, token: u64, now: Instant) {
        if let Some(launch) = launch {
            self.launch = Some(launch);
        }
        self.token = token;
        self.goal = Some(Goal::PersonWrite);
        self.schedule(now);
    }

    fn reattached(&mut self, launch: Launch, token: u64, now: Instant) {
        self.launch = Some(launch);
        self.token = token;
        if self.goal.is_none() {
            self.goal = Some(Goal::Reattach);
        }
        self.schedule(now);
    }

    fn launch_known(&mut self, launch: Launch, now: Instant) {
        let gained_session = self
            .launch
            .as_ref()
            .is_none_or(|old| old.session_id.is_none() || old.session_id != launch.session_id)
            && launch.session_id.is_some();
        self.launch = Some(launch);
        if gained_session && self.goal.is_some() {
            self.schedule(now);
        }
    }

    /// Schedules the first look. A look that is due sooner stays, so rapid
    /// writes are still looked at within `BETWEEN`.
    fn schedule(&mut self, now: Instant) {
        let soon = now + LOOKS[0];
        let soon = self
            .looked
            .map_or(soon, |looked| soon.max(looked + BETWEEN));
        self.due = Some(self.due.map_or(soon, |due| due.min(soon)));
        self.looks = 0;
    }

    /// It is looked at `now`, which settles when it is again unless [`Self::settle`]
    /// cancels the remaining retries.
    fn looking(&mut self, now: Instant) {
        self.looked = Some(now);
        self.looks += 1;
        self.due = LOOKS.get(self.looks).map(|&wait| now + wait);
    }

    fn settle(&mut self) {
        self.due = None;
        self.goal = None;
    }

    fn is_forgotten(&self, now: Instant) -> bool {
        self.due.is_none()
            && self
                .looked
                .is_none_or(|looked| now.saturating_duration_since(looked) > REMEMBERED)
    }

    /// Performs one look. Returns `true` when the current [`Goal`] is satisfied
    /// and no further retry looks are needed.
    fn look(&mut self, chat: TerminalId) -> bool {
        let Some(launch) = &self.launch else {
            return false;
        };
        match flush(launch, self.flushed.as_ref()) {
            Ok(FlushOutcome::Missing) => false,
            Ok(FlushOutcome::Unchanged(found) | FlushOutcome::Flushed(found)) => {
                self.flushed = Some(found);
                matches!(self.goal, Some(Goal::Reattach) | None)
            }
            Err(error) => {
                tracing::debug!(%chat, %error, "a conversation's file could not be flushed");
                false
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FlushOutcome {
    Missing,
    Unchanged(Flushed),
    Flushed(Flushed),
}

/// What a conversation's file was just before it was flushed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Flushed {
    path: PathBuf,
    inode: u64,
    length: u64,
    modified: SystemTime,
}

impl Flushed {
    /// Whether it is still there, and by its name the one of `launch`.
    fn is_of(&self, launch: &Launch) -> bool {
        launch.provider.session_file_id(&self.path) == launch.session_id && self.path.is_file()
    }
}

fn resolve_path(launch: &Launch, last: Option<&Flushed>) -> Option<PathBuf> {
    // Looked up each time, as Codex can go on with a thread in another file.
    // Oh My Pi's takes a look through every folder, so only once it is gone.
    let known = last
        .filter(|last| launch.provider == Provider::Omp && last.is_of(launch))
        .map(|last| last.path.clone());
    known.or_else(|| crate::agent::unflushed_history_path(launch))
}

/// Flushes the file of the conversation `launch` names, unless it is still as
/// it was `last`. Returns [`FlushOutcome::Missing`] where there is no such file yet.
fn flush(launch: &Launch, last: Option<&Flushed>) -> io::Result<FlushOutcome> {
    let Some(path) = resolve_path(launch, last) else {
        return Ok(FlushOutcome::Missing);
    };
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&path);
    let file = match opened {
        // SQLite takes it away once all of it is in the database, flushed.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(FlushOutcome::Missing),
        opened => opened?,
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Ok(FlushOutcome::Missing);
    }
    // Taken before the flush, so what is written during it counts as new.
    let found = Flushed {
        inode: metadata.ino(),
        length: metadata.len(),
        modified: metadata.modified()?,
        path,
    };
    if last == Some(&found) {
        return Ok(FlushOutcome::Unchanged(found));
    }
    if last.is_some_and(|last| (&last.path, last.inode) == (&found.path, found.inode)) {
        file.sync_data()?;
    } else {
        file.sync_all()?;
        flush_directories(launch.provider, &found.path);
    }
    #[cfg(test)]
    tests::FLUSHED.lock().unwrap().push(found.clone());
    Ok(FlushOutcome::Flushed(found))
}

/// Flushes the directories `provider` may have made for a new `file`, and the
/// one it made them in. Without that a file system may keep the file and lose
/// its name. Not every one can flush a directory.
fn flush_directories(provider: Provider, file: &Path) {
    let made = match provider {
        // `projects/PROJECT` and `sessions/PROJECT`
        Provider::Claude | Provider::Omp => 2,
        // `sessions/YEAR/MONTH/DAY`
        Provider::Codex => 4,
        // `conversations`
        Provider::Antigravity => 1,
        // It flushes its own.
        Provider::Muse => 0,
    };
    for directory in file.ancestors().skip(1).take(made + 1) {
        if let Err(error) = File::open(directory).and_then(|directory| directory.sync_all()) {
            tracing::debug!(%error, "a directory of conversations could not be flushed");
        }
    }
}

#[cfg(test)]
pub(in crate::host) mod tests;
