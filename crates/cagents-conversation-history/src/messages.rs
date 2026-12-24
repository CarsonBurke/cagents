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
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use store::Store;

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
/// Characters of a query that are looked for.
const QUERY: usize = 1_024;

/// A transcript with something to read.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Unread {
    provider: Provider,
    path: PathBuf,
    modified_ms: i64,
    /// Its version when it was looked at.
    stamp: Vec<u8>,
}

/// Looks for `query` in everything said in this computer's conversations, and
/// has what isn't read yet read for the next time. An empty query only does
/// that. The store is kept beside `catalog`, where the daemon keeps what its
/// listings read; without one nothing is read or found.
pub(crate) fn installation(query: &str, catalog: Option<&Path>) -> Result<Messages, String> {
    static KEEPER: Keeper = Keeper(Mutex::new(Status::new()));
    let Some(path) = catalog.map(|catalog| catalog.with_file_name("messages.sqlite3")) else {
        return Ok(Messages::default());
    };
    KEEPER.ask(&path)?;
    let query: String = query.chars().take(QUERY).collect();
    KEEPER.search(&path, &Query::new(&query))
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
    /// Whether the transcripts are to be looked over for what is new.
    due: bool,
    /// Whether a thread is reading.
    running: bool,
    asked: Option<Instant>,
    looked: Option<Instant>,
    failed: Option<Instant>,
    /// Transcripts read to their end, of how many there are.
    read: usize,
    total: usize,
}

impl Status {
    const fn new() -> Self {
        Self {
            due: false,
            running: false,
            asked: None,
            looked: None,
            failed: None,
            read: 0,
            total: 0,
        }
    }
}

struct Keeper(Mutex<Status>);

impl Keeper {
    fn status(&self) -> MutexGuard<'_, Status> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Has what was said since the last look read, on a thread that ends once
    /// there is nothing left.
    fn ask(&'static self, path: &Path) -> Result<(), String> {
        let mut status = self.status();
        status.asked = Some(Instant::now());
        if status.failed.is_some_and(|at| at.elapsed() < RETRY) {
            return Ok(());
        }
        status.due |= status.looked.is_none_or(|at| at.elapsed() > FRESH);
        if !status.due || status.running {
            return Ok(());
        }
        let path = path.to_owned();
        std::thread::Builder::new()
            .name("cagents-messages".into())
            .spawn(move || {
                crate::give_way();
                self.run(&path, accounts);
            })
            .map_err(|error| format!("What was said in chats can't be read: {error}"))?;
        status.running = true;
        Ok(())
    }

    fn search(&self, path: &Path, query: &Query) -> Result<Messages, String> {
        // Taken before the search, so one that says reading had ended looked
        // through everything there was.
        let messages = {
            let status = self.status();
            Messages {
                heard: Vec::new(),
                read: status.read,
                total: status.total,
                reading: status.due || status.running,
                failed: status.failed.is_some(),
            }
        };
        Ok(Messages {
            heard: store::search(path, query)?,
            ..messages
        })
    }

    fn run(&self, path: &Path, accounts: impl Fn() -> Result<Vec<chat::Launch>, String>) {
        let _recovered = crate::instance::recovered_panic_scope();
        let work = std::panic::AssertUnwindSafe(|| self.work(path, accounts));
        let result = std::panic::catch_unwind(work)
            .unwrap_or_else(|_| Err("reading them stopped unexpectedly".into()));
        if let Err(error) = result {
            tracing::warn!(%error, "what was said in chats could not be read");
            let mut status = self.status();
            status.running = false;
            status.looked = None;
            status.failed = Some(Instant::now());
        }
    }

    /// Reads until there is nothing left, or the daemon stops.
    fn work(
        &self,
        path: &Path,
        accounts: impl Fn() -> Result<Vec<chat::Launch>, String>,
    ) -> Result<(), String> {
        let cancel = AtomicBool::new(false);
        let mut store = Store::open(path)?;
        let mut left: VecDeque<Unread> = VecDeque::new();
        // Another thread may begin as soon as this one says that it ended, so
        // nothing after that may touch the status.
        while !crate::daemon::termination_requested() {
            let (due, asked) = {
                let mut status = self.status();
                let due = std::mem::take(&mut status.due);
                if due {
                    status.looked = Some(Instant::now());
                } else if left.is_empty() {
                    status.running = false;
                    return Ok(());
                }
                (due, status.asked)
            };
            if due {
                let (unread, total) = look_over(&mut store, &accounts()?, &cancel)?;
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
            if read_on(&mut store, unread, STRETCH, &cancel)? {
                left.pop_front();
                self.status().read += 1;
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
/// and how many there are in all. Forgets those that are gone.
fn look_over(
    store: &mut Store,
    accounts: &[chat::Launch],
    cancel: &AtomicBool,
) -> Result<(VecDeque<Unread>, usize), String> {
    let mut known = store.stamps()?;
    let found = catalog::candidates(accounts, cancel);
    let total = found.len();
    let left = found
        .into_iter()
        .filter_map(|candidate| {
            let stamp = candidate.stamp();
            let read = known.remove(&candidate.path).flatten();
            (read.as_ref() != Some(&stamp)).then(|| Unread {
                provider: accounts[candidate.seed].provider,
                modified_ms: candidate.modified_ms(),
                path: candidate.path,
                stamp,
            })
        })
        .collect();
    let gone: Vec<_> = known
        .into_keys()
        .filter(|path| history_is_there(path))
        .collect();
    store.forget(&gone)?;
    Ok((left, total))
}

/// Whether the history the transcript at `path` was found in is there, rather
/// than all of it out of reach, such as on a disk that isn't mounted.
fn history_is_there(path: &Path) -> bool {
    path.ancestors()
        .skip(1)
        .find(|folder| {
            folder
                .file_name()
                .is_some_and(|name| name == "projects" || name == "sessions")
        })
        .is_some_and(Path::is_dir)
}

/// Reads and keeps about `length` more bytes of a transcript, and says whether
/// that was the last of it. One that can't be read is left for the next look.
fn read_on(
    store: &mut Store,
    unread: &Unread,
    length: u64,
    cancel: &AtomicBool,
) -> Result<bool, String> {
    let place = store.place(&unread.path)?;
    let Some(stretch) = scan::listen(
        unread.provider,
        &unread.path,
        place.as_ref(),
        length,
        cancel,
    ) else {
        return Ok(true);
    };
    store.keep(unread, &stretch)?;
    Ok(stretch.ended)
}

#[cfg(test)]
mod tests;
