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
//! To flush a few new lines, a file system writes many times as much of its own
//! records, and files flushed at the same moment share most of those. So the
//! chats with something new are flushed together, in rounds some seconds apart.
//! Only a prompt, or where a turn begins or ends, doesn't wait for the next one.
//!
//! No chat waits for any of it: a change is handed to one thread, and a disk
//! that hangs holds up only that one.

use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io,
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    time::{Duration, Instant, SystemTime},
};

use crate::{
    agent::{ActivityState, Provider},
    chat::{Launch, latest::Latest, runtime::Update},
    host::{
        service::{self, Next},
        state::{HostState, side_by_side},
        unfinished,
    },
    model::TerminalId,
};

const SERVICE: &str = "cagents-transcript-flush";

/// How long after it changed a conversation is looked at. Its provider can
/// write seconds after it reported the change, and other things before: Claude
/// Code writes a message only once the whole of it is finished. One that is
/// only starting has no file for a while.
const LOOKS: [Duration; 3] = [
    Duration::from_millis(500),
    Duration::from_secs(5),
    Duration::from_secs(15),
];

/// The least time between two rounds, however often conversations change.
const BETWEEN: Duration = Duration::from_secs(5);

/// The least time between two rounds when what is new presses.
const PRESSING: Duration = Duration::from_secs(1);

/// How long a conversation is remembered after it changed, so that its next
/// look flushes no more than what is new.
const REMEMBERED: Duration = Duration::from_secs(60 * 60);

/// How many changes wait for the thread. More come only while the disk holds
/// it up, and are let go.
const WAITING: usize = 256;

/// What a chat reported that its provider writes down.
pub(in crate::host) enum News {
    Activity(ActivityState),
    Latest(Arc<Latest>),
    Name,
    /// Whatever it was, an earlier daemon heard it.
    Unknown,
}

impl News {
    pub(in crate::host) fn of(update: &Update) -> Option<Self> {
        match update {
            Update::Activity { state, .. } => Some(Self::Activity(*state)),
            Update::Latest(latest) => Some(Self::Latest(Arc::clone(latest))),
            Update::ConversationNameChanged => Some(Self::Name),
            _ => None,
        }
    }
}

struct Change {
    chat: TerminalId,
    launch: Launch,
    news: News,
}

#[derive(Clone)]
pub(in crate::host) struct Handle(SyncSender<Change>);

impl Handle {
    /// The conversation `launch` names, in `chat`, has `news`. Never waits, so
    /// it may be called under any lock.
    pub(in crate::host) fn changed(&self, chat: TerminalId, launch: Launch, news: News) {
        if self.0.try_send(Change { chat, launch, news }).is_err() {
            tracing::debug!(%chat, "a conversation's file is left to the kernel to write out");
        }
    }
}

/// Starts the thread, which ends with the last [`Handle`].
pub(in crate::host) fn start() -> io::Result<Handle> {
    let (handle, changes) = mpsc::sync_channel(WAITING);
    let mut worker = Worker {
        changes,
        rounds: Rounds::default(),
    };
    service::spawn(SERVICE, Duration::from_secs(1), move || worker.step())?;
    Ok(Handle(handle))
}

/// `id` was just put in `chats`, connected again to a provider that outlived
/// an earlier daemon. What that daemon had yet to flush, nothing announces to
/// this one.
pub(in crate::host) fn reattached(state: &HostState, id: TerminalId) {
    if let (Some(flush), Some(record)) = (state.services.transcript_flush(), state.chats.get(&id)) {
        flush.changed(id, record.current_session().launch, News::Unknown);
    }
}

struct Worker {
    changes: Receiver<Change>,
    rounds: Rounds,
}

impl Worker {
    /// Waits for the next change or the next round, whichever comes first.
    fn step(&mut self) -> Next {
        let change = match self.rounds.due() {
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
            Ok(change) => self.rounds.changed(change, now),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Next::Stop,
        }
        if self.rounds.due().is_some_and(|due| due <= now) {
            look(self.rounds.begin(now));
        }
        Next::Continue
    }
}

/// When conversations are looked at, and which of them together.
#[derive(Default)]
struct Rounds {
    conversations: BTreeMap<TerminalId, Conversation>,
    /// When the last round began.
    last: Option<Instant>,
}

impl Rounds {
    fn changed(&mut self, change: Change, now: Instant) {
        self.conversations
            .retain(|_, conversation| !conversation.is_forgotten(now));
        let Change { chat, launch, news } = change;
        self.conversations
            .entry(chat)
            .or_insert_with(|| Conversation::new(launch.clone(), now))
            .changed(launch, news, now);
    }

    /// When the next round begins.
    fn due(&self) -> Option<Instant> {
        let after = |least: Duration, look: Option<Instant>| {
            look.map(|due| self.last.map_or(due, |last| due.max(last + least)))
        };
        let conversations = self.conversations.values();
        conversations
            .flat_map(|chat| [after(BETWEEN, chat.due), after(PRESSING, chat.pressing)])
            .flatten()
            .min()
    }

    /// Begins a round, with every conversation whose look is due before another
    /// round may follow, so that none waits longer because of this one. Those
    /// that aren't due yet still have that look too: their providers may only
    /// write by then.
    fn begin(&mut self, now: Instant) -> Vec<(TerminalId, &mut Conversation)> {
        self.last = Some(now);
        self.conversations
            .iter_mut()
            .filter(|(_, conversation)| conversation.due.is_some_and(|due| due <= now + BETWEEN))
            .map(|(&chat, conversation)| {
                // Before the look, so that one that panics isn't due again at once.
                conversation.looking(now);
                (chat, conversation)
            })
            .collect()
    }
}

struct Conversation {
    launch: Launch,
    activity: Option<ActivityState>,
    latest: Option<Arc<Latest>>,
    changed: Instant,
    /// When it last had something new that presses.
    pressed: Option<Instant>,
    /// When it is to be looked at next. `None` once it had all its looks.
    due: Option<Instant>,
    /// When it is to be looked at for what presses, without the wait between
    /// rounds.
    pressing: Option<Instant>,
    flushed: Option<Flushed>,
}

impl Conversation {
    fn new(launch: Launch, now: Instant) -> Self {
        Self {
            launch,
            activity: None,
            latest: None,
            changed: now,
            pressed: None,
            due: None,
            pressing: None,
            flushed: None,
        }
    }

    /// It has something new. A look that is due sooner stays, so one that
    /// changes all the time is still looked at.
    fn changed(&mut self, launch: Launch, news: News, now: Instant) {
        let soon = now + LOOKS[0];
        if self.presses(news) {
            self.pressed = Some(now);
            self.pressing.get_or_insert(soon);
        }
        self.changed = now;
        self.due = Some(self.due.map_or(soon, |due| due.min(soon)));
        self.launch = launch;
    }

    /// Takes in `news`. Whether it is what a person would miss most: what they
    /// or another agent asked, or where a turn began, stopped for them or ended.
    fn presses(&mut self, news: News) -> bool {
        match news {
            News::Activity(state) => self.activity.replace(state) != Some(state),
            News::Latest(latest) => {
                let before = self.latest.replace(Arc::clone(&latest));
                before.is_none_or(|before| !unfinished::goes_on(&before, &latest))
            }
            News::Name => false,
            News::Unknown => true,
        }
    }

    /// It is looked at `now`, which settles when it is again.
    fn looking(&mut self, now: Instant) {
        let looks = LOOKS.map(|wait| self.changed + wait);
        self.due = looks.into_iter().find(|&due| due > now);
        // One thing can press right after another, and isn't in the file yet.
        let pressing = self.pressed.map(|pressed| pressed + LOOKS[0]);
        self.pressing = pressing.filter(|&due| due > now);
    }

    fn is_forgotten(&self, now: Instant) -> bool {
        self.due.is_none() && now.saturating_duration_since(self.changed) > REMEMBERED
    }
}

/// A file with something new.
struct Grown<'a> {
    chat: TerminalId,
    conversation: &'a mut Conversation,
    file: File,
    found: Flushed,
}

/// Looks at `conversations`, and flushes the files that have something new, all
/// at the same time.
fn look(conversations: Vec<(TerminalId, &mut Conversation)>) {
    let mut grown = Vec::new();
    for (chat, conversation) in conversations {
        // One that panics takes no other's look along.
        let found = service::attempt(SERVICE, || {
            open(&conversation.launch, conversation.flushed.as_ref())
                .map_err(|error| error.to_string())
        });
        match found {
            Ok(Some((file, found))) if conversation.flushed.as_ref() != Some(&found) => {
                grown.push(Grown {
                    chat,
                    conversation,
                    file,
                    found,
                });
            }
            // It is as it was, or not there yet.
            Ok(_) => {}
            Err(error) => {
                tracing::debug!(%chat, %error, "a conversation's file could not be opened");
            }
        }
    }
    let flushed = side_by_side::each(&grown, |grown| {
        let provider = grown.conversation.launch.provider;
        let last = grown.conversation.flushed.as_ref();
        flush(&grown.file, &grown.found, provider, last)
    });
    for (grown, flushed) in grown.into_iter().zip(flushed) {
        match flushed {
            Ok(()) => grown.conversation.flushed = Some(grown.found),
            Err(error) => {
                let chat = grown.chat;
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

/// The file of the conversation `launch` names, and what it is now. `None` where
/// there is no such file yet. `last` is what it was flushed as.
fn open(launch: &Launch, last: Option<&Flushed>) -> io::Result<Option<(File, Flushed)>> {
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
    Ok(Some((file, found)))
}

/// Flushes `file`, which `provider` made and `found` describes. `last` is what
/// it was flushed as before.
fn flush(
    file: &File,
    found: &Flushed,
    provider: Provider,
    last: Option<&Flushed>,
) -> io::Result<()> {
    if last.is_some_and(|last| (&last.path, last.inode) == (&found.path, found.inode)) {
        file.sync_data()?;
    } else {
        file.sync_all()?;
        flush_directories(provider, &found.path);
    }
    #[cfg(test)]
    tests::FLUSHED.lock().unwrap().push(found.clone());
    Ok(())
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
