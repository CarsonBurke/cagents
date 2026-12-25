//! Everything said in the conversations on this computer, for searching.
//!
//! The daemon reads the messages out of the transcripts into a store of their
//! own ([`store`]), and after that only what is added to them. It starts when
//! a client first searches, goes through the latest conversations first, and
//! gives way to everything else on the computer. A search looks through what
//! has been read so far, and says how far that is.
mod store;

use crate::account::{home::Homes, registry};
use crate::agent::Provider;
use crate::search::Query;
use crate::wire::Messages;
use crate::{catalog, chat, scan};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use store::{Store, Trouble};

/// How much of a transcript is read at a time, and kept before the next.
const STRETCH: u64 = 16 << 20;
/// How long a look over the transcripts serves searches before what changed
/// since is looked for again.
const FRESH: Duration = Duration::from_secs(20);
/// How long reading rests after each stretch, in times what the stretch took:
/// while somebody searches, and when nobody has for [`ASKING`].
const REST_ASKED: u32 = 1;
const REST: u32 = 4;
const LONGEST_REST: Duration = Duration::from_secs(2);
const ASKING: Duration = Duration::from_secs(10);
/// How long reading that failed waits to be tried again.
const RETRY: Duration = Duration::from_secs(60);
/// How long one search looks before it answers with what it found.
const LOOKING: Duration = Duration::from_secs(5);
/// Characters of a query that are looked for.
const QUERY: usize = 1_024;

/// A transcript with something to read.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Unread {
    provider: Provider,
    path: PathBuf,
}

/// Looks for `query` in everything said in this computer's conversations, and
/// has what isn't read yet read for the next time. An empty query only does
/// that. The store is kept beside `catalog`, where the daemon keeps what its
/// listings read; without one nothing is read or found.
pub(crate) fn installation(query: &str, catalog: Option<&Path>) -> Result<Messages, String> {
    static KEEPER: Keeper = Keeper::new(Status::new());
    let Some(path) = catalog.map(|catalog| catalog.with_file_name("messages.sqlite3")) else {
        return Ok(Messages::default());
    };
    let query: String = query.chars().take(QUERY).collect();
    KEEPER
        .ask(&path)
        .and_then(|()| KEEPER.search(&path, &Query::new(&query), LOOKING))
        .map_err(|error| {
            tracing::warn!(%error, "what was said in chats could not be searched");
            "What was said in chats couldn't be searched. Try again.".into()
        })
}

/// The sessions of this computer's accounts, by which their histories are
/// found.
fn accounts() -> Result<Vec<chat::Launch>, String> {
    let registry = registry::Store::installation()
        .ok_or("This computer's accounts can't be read")?
        .load()
        .map_err(|error| error.to_string())?;
    Ok(registry
        .accounts(Homes::installation().as_ref())
        .iter()
        .filter_map(|account| {
            // The directory a session would start in plays no part.
            chat::fresh_session(
                account.provider,
                crate::model::TerminalId::new(),
                PathBuf::from("/"),
                account,
            )
            .ok()
        })
        .map(|session| session.launch)
        .collect())
}

/// How reading goes.
#[derive(Debug)]
struct Status {
    /// The accounts whose transcripts are to be looked over for what is new.
    due: Option<Vec<chat::Launch>>,
    /// Whether a thread is reading.
    running: bool,
    asked: Option<Instant>,
    looked: Option<Instant>,
    failed: Option<Instant>,
    /// Whether the store turned out damaged, and is to be made again.
    damaged: bool,
    /// How often it was opened to be read into, and so may have been made
    /// again: damage found by a search that began before says nothing of it.
    opened: u64,
    /// Transcripts read to their end, of how many there are.
    read: usize,
    total: usize,
}

impl Status {
    const fn new() -> Self {
        Self {
            due: None,
            running: false,
            asked: None,
            looked: None,
            failed: None,
            damaged: false,
            opened: 0,
            read: 0,
            total: 0,
        }
    }
}

struct Keeper {
    status: Mutex<Status>,
    /// Held by the one search that looks through the store at a time.
    searching: Mutex<()>,
}

impl Keeper {
    const fn new(status: Status) -> Self {
        Self {
            status: Mutex::new(status),
            searching: Mutex::new(()),
        }
    }

    fn status(&self) -> MutexGuard<'_, Status> {
        self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Has what was said since the last look read, on a thread that ends once
    /// there is nothing left.
    fn ask(&'static self, path: &Path) -> Result<(), Trouble> {
        {
            let mut status = self.status();
            status.asked = Some(Instant::now());
            if status.failed.is_some_and(|at| at.elapsed() < RETRY)
                || status.due.is_some()
                || status.looked.is_some_and(|at| at.elapsed() <= FRESH)
            {
                return Ok(());
            }
        }
        // Read here, since the reading thread would keep everybody else
        // waiting for the lock on the accounts at its low priority.
        let accounts = match accounts() {
            Ok(accounts) => accounts,
            Err(error) => {
                self.failed(&Trouble::Other(error));
                return Ok(());
            }
        };
        let mut status = self.status();
        if !status.running {
            let path = path.to_owned();
            std::thread::Builder::new()
                .name("cagents-messages".into())
                .spawn(move || {
                    crate::give_way();
                    self.run(&path);
                })?;
            status.running = true;
        }
        status.due = Some(accounts);
        Ok(())
    }

    fn search(&self, path: &Path, query: &Query, time: Duration) -> Result<Messages, Trouble> {
        // One without a word looks through nothing, so it waits for no other.
        let _one = (!query.words().is_empty()).then(|| {
            self.searching
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        });
        // Taken before the search, so one that says reading had ended looked
        // through everything there was.
        let (messages, opened) = {
            let status = self.status();
            let messages = Messages {
                heard: Vec::new(),
                read: status.read,
                total: status.total,
                reading: status.due.is_some() || status.running,
                failed: status.failed.is_some(),
            };
            (messages, status.opened)
        };
        let (heard, whole) =
            store::search(path, query, Instant::now() + time).inspect_err(|error| {
                let mut status = self.status();
                if matches!(error, Trouble::Damaged(_)) && status.opened == opened {
                    // The next search has it made again, without a wait.
                    status.damaged = true;
                    status.looked = None;
                    status.failed = None;
                }
            })?;
        Ok(Messages {
            heard,
            failed: messages.failed || !whole,
            ..messages
        })
    }

    /// Notes why what was said can't be read, to be tried again in a while.
    fn failed(&self, error: &Trouble) {
        tracing::warn!(%error, "what was said in chats could not be read");
        let mut status = self.status();
        status.damaged |= matches!(error, Trouble::Damaged(_));
        status.looked = None;
        status.failed = Some(Instant::now());
    }

    fn run(&self, path: &Path) {
        let _recovered = crate::instance::recovered_panic_scope();
        let work = std::panic::AssertUnwindSafe(|| self.work(path));
        let result = std::panic::catch_unwind(work)
            .unwrap_or_else(|_| Err(Trouble::Other("reading them stopped unexpectedly".into())));
        if let Err(error) = result {
            self.failed(&error);
            let mut status = self.status();
            status.due = None;
            status.running = false;
        }
    }

    /// Opens the store to read into, made again if it is damaged.
    fn open(&self, path: &Path) -> Result<Store, Trouble> {
        if self.status().damaged {
            store::discard(path)?;
        }
        let store = Store::open(path)?;
        let mut status = self.status();
        status.damaged = false;
        status.opened += 1;
        Ok(store)
    }

    /// Reads until there is nothing left, or the daemon stops.
    fn work(&self, path: &Path) -> Result<(), Trouble> {
        let cancel = AtomicBool::new(false);
        let mut store = self.open(path)?;
        let mut left: VecDeque<Unread> = VecDeque::new();
        // Another thread may begin as soon as this one says that it ended, so
        // nothing after that may touch the status.
        while !crate::daemon::termination_requested() {
            if left.is_empty() {
                store.wipe_rest()?;
            }
            let (due, asked, damaged) = {
                let mut status = self.status();
                let due = status.due.take();
                if due.is_some() {
                    status.looked = Some(Instant::now());
                } else if left.is_empty() {
                    status.running = false;
                    return Ok(());
                }
                (due, status.asked, status.damaged)
            };
            if let Some(accounts) = due {
                if damaged {
                    drop(store);
                    store = self.open(path)?;
                }
                let (unread, total) = look_over(&mut store, &accounts, &cancel)?;
                left = unread;
                let mut status = self.status();
                status.failed = None;
                status.total = total;
                status.read = total - left.len();
                continue;
            }
            let Some(unread) = left.front() else {
                continue;
            };
            let began = Instant::now();
            match read_on(&mut store, unread, STRETCH, &cancel)? {
                Reached::More => {}
                Reached::End => {
                    left.pop_front();
                    self.status().read += 1;
                }
                Reached::Nothing => {
                    left.pop_front();
                }
            }
            let rest = if asked.is_some_and(|at| at.elapsed() < ASKING) {
                REST_ASKED
            } else {
                REST
            };
            std::thread::sleep((began.elapsed() * rest).min(LONGEST_REST));
        }
        Ok(())
    }
}

/// The transcripts of `accounts` with something to read, the latest first,
/// and how many there are in all. Forgets those that were deleted.
fn look_over(
    store: &mut Store,
    accounts: &[chat::Launch],
    cancel: &AtomicBool,
) -> Result<(VecDeque<Unread>, usize), Trouble> {
    let mut known = store.known()?;
    let found = catalog::candidates(accounts, cancel);
    let total = found.len();
    // A file system can have another number after a restart.
    let mut devices = HashMap::new();
    let mut renumbered = Vec::new();
    let mut left = VecDeque::new();
    for candidate in found {
        let stamp = candidate.stamp();
        let (device, inode) = candidate.file();
        if let Some(known) = known.remove(&candidate.path) {
            if known.inode == inode {
                devices.insert(known.device, device);
            }
            if known.stamp.as_ref() == Some(&stamp) {
                if known.device != device {
                    renumbered.push((candidate.path, device));
                }
                continue;
            }
        }
        left.push_back(Unread {
            provider: accounts[candidate.seed].provider,
            path: candidate.path,
        });
    }
    // One that is merely not found may be in a folder that can't be listed
    // now, or of an account that was set aside.
    let deleted: Vec<_> = known
        .into_iter()
        .filter(|(path, known)| known.deleted(path, &devices))
        .map(|(path, _)| path)
        .collect();
    store.forget(&deleted)?;
    store.renumber(&renumbered)?;
    Ok((left, total))
}

/// How far reading a transcript came.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reached {
    More,
    End,
    /// It can't be read, and is left for the next look.
    Nothing,
}

/// Reads and keeps about `length` more bytes of a transcript.
fn read_on(
    store: &mut Store,
    unread: &Unread,
    length: u64,
    cancel: &AtomicBool,
) -> Result<Reached, Trouble> {
    let place = store.place(&unread.path)?;
    let Some(stretch) = scan::listen(
        unread.provider,
        &unread.path,
        place.as_ref(),
        length,
        cancel,
    ) else {
        return Ok(Reached::Nothing);
    };
    store.keep(unread, &stretch)?;
    Ok(if stretch.ended {
        Reached::End
    } else {
        Reached::More
    })
}

#[cfg(test)]
mod tests;
