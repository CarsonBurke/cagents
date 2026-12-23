//! Counts what every conversation on this computer used, in the background
//! (see [`cagents_conversation_history::usage`]), and reports it.
//!
//! One thread watches the running chats for turns that ended. Another reads
//! transcripts and writes the counts. It gives way to everything else on the
//! computer, so it takes none of the daemon's locks: it would hold up
//! whoever waits for them.

use std::{
    collections::{HashMap, HashSet},
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use cagents_conversation_history::usage::{
    self as counts, Counter, Live, Root, SETTLING_MS, Sweep, Turn, report::Known,
};

use crate::{
    account::{Account, cache::Cache, home::Homes, registry::Store},
    agent::Provider,
    host::{model::usage::Ran, service, state::SharedHost},
    model::TerminalId,
    usage::{Query, Report},
};

use super::account_info::Candidates;

/// How often the running chats are looked at.
const TICK: Duration = Duration::from_secs(15);
/// How long after the daemon started the first transcript is read.
const START: Duration = Duration::from_secs(60);
/// How often everything on this computer is looked over for what is new.
/// Chats that end a turn are read right after it.
const SWEEP: Duration = Duration::from_secs(5 * 60);
/// How long reading rests after each step, in times what the step took.
const REST: u32 = 4;
const SHORTEST_REST: Duration = Duration::from_millis(20);
const LONGEST_REST: Duration = Duration::from_secs(2);
/// How long a failed step waits to be tried again.
const RETRY: Duration = Duration::from_secs(60);

/// What the thread that watches tells the one that counts.
#[derive(Debug, Default)]
struct Watched {
    chats: Vec<Chat>,
    /// Every conversation cagents ran, once read since the last look.
    ran: Option<Vec<Ran>>,
}

#[derive(Debug, Clone)]
struct Chat {
    id: TerminalId,
    session: String,
    model: String,
    launch: crate::chat::Launch,
    account: String,
    seen: Seen,
    /// When its latest turn ended, in Unix milliseconds.
    finished_ms: Option<i64>,
    now: Live,
}

/// How a chat's process was first seen running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seen {
    at_ms: i64,
    /// Whether it was no further than its first turn, so that its totals
    /// began at nothing.
    fresh: bool,
}

/// Starts counting.
pub(in crate::host) fn start(host: &SharedHost) -> io::Result<()> {
    let Some(path) = counts::store_path() else {
        return Ok(());
    };
    let watched = Arc::new(Mutex::new(Watched::default()));
    let stopping = Arc::new(AtomicBool::new(false));
    watch(host, Arc::clone(&watched), Arc::clone(&stopping))?;
    count(path, watched, stopping)
}

fn lock(watched: &Mutex<Watched>) -> std::sync::MutexGuard<'_, Watched> {
    watched.lock().unwrap_or_else(|p| p.into_inner())
}

fn now_ms() -> Option<i64> {
    crate::chat::now_ms().and_then(|now| i64::try_from(now).ok())
}

fn watch(
    host: &SharedHost,
    watched: Arc<Mutex<Watched>>,
    stopping: Arc<AtomicBool>,
) -> io::Result<()> {
    let host = Arc::downgrade(host);
    let homes = Homes::installation();
    let mut accounts: HashMap<TerminalId, String> = HashMap::new();
    let mut seen: HashMap<(TerminalId, String), Seen> = HashMap::new();
    let mut ran_at: Option<Instant> = None;
    service::periodic("cagents-usage-watch", TICK, move || {
        let host = host
            .upgrade()
            .filter(|_| !crate::daemon::termination_requested());
        let Some(host) = host else {
            stopping.store(true, Ordering::Relaxed);
            return service::Next::Stop;
        };
        let Some(now_ms) = now_ms() else {
            return service::Next::Continue;
        };
        let running = host.chat_presentation().running_sessions();
        let ran = ran_at
            .is_none_or(|at| at.elapsed() >= SWEEP)
            .then(|| host.services().workspace_registry())
            .flatten()
            .map(|registry| {
                let connection = registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .execution_connection();
                connection.and_then(|connection| connection.conversations_ran())
            });
        drop(host);
        let ran = match ran {
            Some(Ok(ran)) => {
                ran_at = Some(Instant::now());
                Some(ran)
            }
            Some(Err(error)) => {
                tracing::debug!(%error, "the chats that ran could not be read");
                None
            }
            None => None,
        };
        let ids: HashSet<TerminalId> = running.iter().map(|(id, ..)| *id).collect();
        accounts.retain(|id, _| ids.contains(id));
        let mut candidates: Option<Option<Candidates>> = None;
        let mut chats = Vec::with_capacity(running.len());
        for (id, mut launch, handle) in running {
            let Some(session) = handle.session_id() else {
                continue;
            };
            launch.session_id = Some(session.clone());
            let account = match accounts.get(&id) {
                Some(account) => account.clone(),
                None => {
                    // The registry is read only for a chat not seen before.
                    let candidates = candidates
                        .get_or_insert_with(|| known_accounts(homes.as_ref()).map(Candidates::new));
                    let Some(candidates) = candidates else {
                        continue;
                    };
                    let account = candidates
                        .select_running(launch.provider, &handle)
                        .and_then(|account| account.cache_key())
                        // It pays with a key of its own.
                        .unwrap_or_else(|| format!("{}:", launch.provider.executable()));
                    accounts.insert(id, account.clone());
                    account
                }
            };
            let finished_ms = handle
                .finished_at()
                .and_then(|finished| i64::try_from(finished).ok());
            let seen = *seen.entry((id, session.clone())).or_insert(Seen {
                at_ms: now_ms,
                fresh: finished_ms.is_none() && handle.turn_generation() <= 1,
            });
            let usage = handle.usage();
            chats.push(Chat {
                id,
                session,
                model: handle
                    .active_model()
                    .1
                    .map(|model| model.id)
                    .unwrap_or_default(),
                account,
                seen,
                finished_ms,
                now: Live {
                    // Omp reports a cost with each response as well, which
                    // its transcripts have.
                    cost: usage
                        .cost_microusd
                        .filter(|_| launch.provider != Provider::Omp),
                    input: usage.input_tokens,
                    output: usage.output_tokens,
                    at_ms: finished_ms.unwrap_or(now_ms),
                },
                launch,
            });
        }
        seen.retain(|(id, _), _| ids.contains(id));
        let mut watched = lock(&watched);
        watched.chats = chats;
        if ran.is_some() {
            watched.ran = ran;
        }
        service::Next::Continue
    })
    .map(drop)
}

fn count(path: PathBuf, watched: Arc<Mutex<Watched>>, stopping: Arc<AtomicBool>) -> io::Result<()> {
    let homes = Homes::installation();
    let started = Instant::now();
    let mut counter: Option<Counter> = None;
    let mut roots: Vec<Root> = Vec::new();
    let mut swept: Option<Instant> = None;
    // The latest turn taken of each chat.
    let mut taken: HashMap<(TerminalId, String), i64> = HashMap::new();
    let mut lowered = false;
    let mut pass = move |stopping: &AtomicBool| -> Result<Duration, String> {
        if !std::mem::replace(&mut lowered, true) {
            give_way();
        }
        if started.elapsed() < START {
            return Ok(Duration::from_secs(1));
        }
        let Some(now_ms) = now_ms() else {
            return Ok(TICK);
        };
        let counter = match &mut counter {
            Some(counter) => counter,
            none => none.insert(Counter::open(&path)?),
        };
        let (chats, ran) = {
            let mut watched = lock(&watched);
            (watched.chats.clone(), watched.ran.take())
        };
        if let Some(ran) = ran {
            counter
                .store()
                .hosted(ran.iter().map(|ran| (ran.provider, ran.session.as_str())))?;
        }
        if swept.is_none_or(|at| at.elapsed() >= SWEEP) {
            match find_roots(homes.as_ref()) {
                Some(found) => roots = found,
                // A look at no folder would say that nothing was left to read.
                None if roots.is_empty() => return Ok(RETRY),
                None => {}
            }
            counter.sweep(
                Sweep {
                    roots: &roots,
                    running: chats
                        .iter()
                        .filter(|chat| chat.launch.provider == Provider::Claude)
                        .map(|chat| (chat.session.clone(), chat.seen.at_ms))
                        .collect(),
                    now_ms,
                },
                stopping,
            )?;
            swept = Some(Instant::now());
        }
        for chat in &chats {
            let Some(finished_ms) = chat.finished_ms else {
                continue;
            };
            let key = (chat.id, chat.session.clone());
            if taken.get(&key) == Some(&finished_ms) {
                continue;
            }
            // Its process reports running totals, so only the first turn of
            // one seen from its start is counted from nothing.
            let first = chat.seen.fresh && !taken.contains_key(&key);
            settle(counter, chat, first, &roots, stopping)?;
            taken.insert(key, finished_ms);
        }
        taken.retain(|(id, _), _| chats.iter().any(|chat| chat.id == *id));
        let step = Instant::now();
        Ok(match counter.step(now_ms, stopping)? {
            Some(_) => (step.elapsed() * REST).clamp(SHORTEST_REST, LONGEST_REST),
            None => TICK / 3,
        })
    };
    service::spawn("cagents-usage", RETRY, move || {
        if stopping.load(Ordering::Relaxed) {
            return service::Next::Stop;
        }
        let rest = pass(&stopping).unwrap_or_else(|error| {
            tracing::warn!(%error, "what conversations used could not be counted");
            RETRY
        });
        std::thread::sleep(rest);
        service::Next::Continue
    })
    .map(drop)
}

fn settle(
    counter: &mut Counter,
    chat: &Chat,
    first: bool,
    roots: &[Root],
    cancel: &AtomicBool,
) -> Result<(), String> {
    let provider = chat.launch.provider;
    let path =
        crate::agent::native_history_path(&chat.launch).and_then(|path| path.canonicalize().ok());
    let transcript = path.as_deref().and_then(|path| {
        roots
            .iter()
            .find(|root| root.provider == provider && path.starts_with(&root.path))
            .map(|root| (root, path))
    });
    counter.settle(
        &Turn {
            provider,
            session: &chat.session,
            account: &chat.account,
            directory: &chat.launch.recipe.working_directory,
            model: &chat.model,
            counted: !matches!(provider, Provider::Antigravity | Provider::Muse),
            since: first.then(|| Live {
                at_ms: chat.seen.at_ms - SETTLING_MS,
                ..Live::default()
            }),
            now: chat.now,
        },
        transcript,
        cancel,
    )
}

/// Every account set up here, or `None` while they can't be read.
fn known_accounts(homes: Option<&Homes>) -> Option<Vec<Account>> {
    let registry = Store::installation()?.try_load().ok()?;
    (!registry.is_newer()).then(|| registry.all_accounts(homes))
}

/// Where the providers of every account on this computer keep their records,
/// or `None` while the accounts can't be read.
fn find_roots(homes: Option<&Homes>) -> Option<Vec<Root>> {
    let mut roots: Vec<Root> = known_accounts(homes)?
        .into_iter()
        .filter_map(|account| {
            Some(Root {
                provider: account.provider,
                account: account.cache_key()?.into(),
                path: canonical(account.resolved_home()?),
            })
        })
        .collect();
    let environment = |name: &str| std::env::var(name).ok();
    if let Some(path) = crate::account::omp::data_root(&environment) {
        roots.push(Root {
            provider: Provider::Omp,
            account: format!("{}:{}", Provider::Omp.executable(), path.display()).into(),
            path: canonical(path),
        });
    }
    Some(roots)
}

/// `path` without links, so that a transcript has one path however it is
/// reached.
fn canonical(path: PathBuf) -> PathBuf {
    path.canonicalize().unwrap_or(path)
}

/// Lets everything else on the computer go before this thread, on the
/// processor and the disk.
fn give_way() {
    #[cfg(target_os = "linux")]
    // SAFETY: both calls take only numbers, and 0 names the calling thread.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
        // IOPRIO_WHO_PROCESS, and the idle class.
        libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13);
    }
    #[cfg(target_os = "macos")]
    // SAFETY: it takes only numbers and applies to the calling thread. The
    // background class also gives way on the disk.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_BACKGROUND, 0);
    }
}

/// Reports what was used, from the counts alone.
pub(in crate::host) fn report(host: &SharedHost, query: &Query) -> Result<Report, String> {
    if let Some(problem) = query.problem() {
        return Err(problem.into());
    }
    let registry = host
        .services()
        .workspace_registry()
        .ok_or("The chats are not available")?;
    let connection = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .execution_connection()?;
    let mut known = Known {
        accounts: known_accounts(Homes::installation().as_ref())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|account| Some((account.cache_key()?, account.id())))
            .collect(),
        projects: connection
            .projects()?
            .into_iter()
            .map(|project| project.repository)
            .collect(),
        ..Known::default()
    };
    let period = query.from_ms()..query.until_ms();
    for ran in connection.conversations_ran()? {
        let key = (ran.provider, ran.session);
        if let Some(created) = ran.created_ms.filter(|created| period.contains(created)) {
            known.began.insert(key.clone(), created);
        }
        if let Some(title) = ran.title {
            // A pane's, which is read first, is the one shown.
            known.titles.entry(key).or_insert(title);
        }
    }
    let path = counts::store_path().ok_or("The data directory is not available")?;
    let Some(mut store) = counts::store::Store::open_to_read(&path)? else {
        return Ok(Report::default());
    };
    let recorded = store.read(period.start, period.end)?;
    let now = crate::chat::now_ms().unwrap_or_default();
    let history = Cache::installation()
        .map(|cache| cache.history(now))
        .unwrap_or_default();
    let now_ms = i64::try_from(now).unwrap_or(i64::MAX);
    let retention = i64::try_from(crate::account::history::RETENTION * 1_000).unwrap_or(0);
    let watched = store.read(now_ms - retention, now_ms)?;
    Ok(counts::report::report(
        query, &recorded, &known, &history, &watched,
    ))
}
