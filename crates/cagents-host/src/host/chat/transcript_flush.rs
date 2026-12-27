//! Has the disk keep what providers write of their conversations.
//!
//! Claude Code, Codex and Oh My Pi append to one file per conversation and
//! never flush it, and Antigravity commits to one database per conversation
//! without flushing that. So the kernel writes it out when it gets to it, up
//! to half a minute later. If the power goes before that, the prompt a person
//! just sent is gone, and a young conversation altogether, while cagents' own
//! records, which are flushed, still name both. The daemon therefore flushes
//! that file itself, a moment after a chat was asked something, said something,
//! or began or ended a turn. What an agent does between two messages waits for
//! the next one or for the kernel. Its subagents' own files are left to the
//! kernel. Muse flushes its own after every record.
//!
//! Nothing waits for it: a change is handed to one thread, which alone looks
//! for files and touches the disk. A disk that hangs holds up that thread and
//! no chat.

use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io,
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    time::{Duration, Instant, SystemTime},
};

use crate::{
    agent::Provider,
    chat::Launch,
    host::{
        service::{self, Next},
        state::HostState,
    },
    model::TerminalId,
};

const SERVICE: &str = "cagents-transcript-flush";

/// The wait before each look at a conversation that changed. Its provider can
/// write a moment after it reported the change, and one that is only starting
/// has no file for a while.
const LOOKS: [Duration; 3] = [
    Duration::from_millis(500),
    Duration::from_secs(5),
    Duration::from_secs(10),
];

/// The least time between two looks at one conversation, however often it
/// changes.
const BETWEEN: Duration = Duration::from_secs(5);

/// How long a conversation is remembered after its last look, so that the next
/// one keeps its distance and flushes no more than what is new.
const REMEMBERED: Duration = Duration::from_secs(60 * 60);

/// How many changes wait for the thread. More come only while the disk holds
/// it up, and are let go.
const WAITING: usize = 256;

#[derive(Clone)]
pub(in crate::host) struct Handle(SyncSender<(TerminalId, Launch)>);

impl Handle {
    /// The conversation `launch` names, in `chat`, has something new. Never
    /// waits, so it may be called under any lock.
    pub(in crate::host) fn changed(&self, chat: TerminalId, launch: Launch) {
        if self.0.try_send((chat, launch)).is_err() {
            tracing::debug!(%chat, "a conversation's file is left to the kernel to write out");
        }
    }
}

/// Starts the thread, which ends with the last [`Handle`].
pub(in crate::host) fn start() -> io::Result<Handle> {
    let (handle, changes) = mpsc::sync_channel(WAITING);
    let mut worker = Worker {
        changes,
        conversations: BTreeMap::new(),
    };
    service::spawn(SERVICE, Duration::from_secs(1), move || worker.step())?;
    Ok(Handle(handle))
}

/// `id` was just put in `chats`, connected again to a provider that outlived
/// an earlier daemon. What that daemon had yet to flush, nothing announces to
/// this one.
pub(in crate::host) fn reattached(state: &HostState, id: TerminalId) {
    if let (Some(flush), Some(record)) = (state.services.transcript_flush(), state.chats.get(&id)) {
        flush.changed(id, record.current_session().launch);
    }
}

struct Worker {
    changes: Receiver<(TerminalId, Launch)>,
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
            Ok((chat, launch)) => {
                self.conversations
                    .retain(|_, conversation| !conversation.is_forgotten(now));
                self.conversations
                    .entry(chat)
                    .or_insert_with(|| Conversation::new(launch.clone()))
                    .changed(launch, now);
            }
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
            conversation.look(chat);
        }
        Next::Continue
    }
}

struct Conversation {
    launch: Launch,
    /// When it is looked at next. `None` once it had all its looks.
    due: Option<Instant>,
    /// How many of [`LOOKS`] it had since it changed last.
    looks: usize,
    looked: Option<Instant>,
    flushed: Option<Flushed>,
}

impl Conversation {
    fn new(launch: Launch) -> Self {
        Self {
            launch,
            due: None,
            looks: 0,
            looked: None,
            flushed: None,
        }
    }

    /// It has something new. A look that is due sooner stays, so one that
    /// changes all the time is still looked at.
    fn changed(&mut self, launch: Launch, now: Instant) {
        let soon = now + LOOKS[0];
        let soon = self
            .looked
            .map_or(soon, |looked| soon.max(looked + BETWEEN));
        self.launch = launch;
        self.due = Some(self.due.map_or(soon, |due| due.min(soon)));
        self.looks = 0;
    }

    /// It is looked at `now`, which settles when it is again.
    fn looking(&mut self, now: Instant) {
        self.looked = Some(now);
        self.looks += 1;
        self.due = LOOKS.get(self.looks).map(|&wait| now + wait);
    }

    fn is_forgotten(&self, now: Instant) -> bool {
        self.due.is_none()
            && self
                .looked
                .is_none_or(|looked| now.saturating_duration_since(looked) > REMEMBERED)
    }

    fn look(&mut self, chat: TerminalId) {
        match flush(&self.launch, self.flushed.as_ref()) {
            Ok(Some(flushed)) => self.flushed = Some(flushed),
            Ok(None) => {}
            Err(error) => {
                tracing::debug!(%chat, %error, "a conversation's file could not be flushed");
            }
        }
    }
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

/// Flushes the file of the conversation `launch` names, unless it is still as
/// it was `last`. `None` where there is no such file yet.
fn flush(launch: &Launch, last: Option<&Flushed>) -> io::Result<Option<Flushed>> {
    // Looked up each time, as Codex can go on with a thread in another file.
    // Oh My Pi's takes a look through every folder, so only once it is gone.
    let known = last
        .filter(|last| launch.provider == Provider::Omp && last.is_of(launch))
        .map(|last| last.path.clone());
    let Some(path) = known.or_else(|| crate::agent::unflushed_history_path(launch)) else {
        return Ok(None);
    };
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&path);
    let file = match opened {
        // SQLite takes it away once all of it is in the database, flushed.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        opened => opened?,
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Ok(None);
    }
    // Taken before the flush, so what is written during it counts as new.
    let found = Flushed {
        inode: metadata.ino(),
        length: metadata.len(),
        modified: metadata.modified()?,
        path,
    };
    if last == Some(&found) {
        return Ok(Some(found));
    }
    if last.is_some_and(|last| (&last.path, last.inode) == (&found.path, found.inode)) {
        file.sync_data()?;
    } else {
        file.sync_all()?;
        flush_directories(launch.provider, &found.path);
    }
    #[cfg(test)]
    tests::FLUSHED.lock().unwrap().push(found.clone());
    Ok(Some(found))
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
