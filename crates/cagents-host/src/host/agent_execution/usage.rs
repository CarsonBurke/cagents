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
    daemon::holder_registry::Process,
    host::{
        model::{ReadonlyRegistry, usage::Ran},
        service,
        state::SharedHost,
    },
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
    /// Distinguishes consecutive provider process generations for the same
    /// conversation even within the same millisecond.
    generation: u64,
    /// When its latest turn ended, in Unix milliseconds.
    finished_ms: Option<i64>,
    now: Live,
}

/// How a chat's process was first seen running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seen {
    /// From when it is known to run.
    at_ms: i64,
    /// Whether it was no further than its first turn, so that its totals
    /// began at nothing.
    fresh: bool,
}

impl Seen {
    /// A process this daemon took over from one that crashed can have used a
    /// good deal in its first turn before it is seen, all of it in the totals
    /// it goes on to report. So it counts as seen when it `began`, where that
    /// is longer ago than [`SETTLING_MS`], which is allowed for anyway.
    fn first(now_ms: i64, fresh: bool, began_ms: Option<i64>) -> Self {
        Self {
            at_ms: began_ms
                .filter(|began_ms| fresh && *began_ms < now_ms - SETTLING_MS)
                .unwrap_or(now_ms),
            fresh,
        }
    }
}

/// A chat's process, where it is known which, and how it was first seen.
#[derive(Debug)]
struct First {
    process: Option<Process>,
    seen: Seen,
    generation: u64,
}

impl First {
    /// Whether the chat now runs as another process than this one, whose
    /// totals begin at nothing again. It can start over between two looks.
    fn is_over(&self, now: Option<&Process>) -> bool {
        self.process
            .as_ref()
            .zip(now)
            .is_some_and(|(first, now)| first != now)
    }
}

struct ObservedChat<H> {
    id: TerminalId,
    session: String,
    model: String,
    launch: crate::chat::Launch,
    process: Option<Process>,
    finished_ms: Option<i64>,
    turn_generation: u64,
    usage: crate::chat::Usage,
    handle: H,
}

#[derive(Debug, Default)]
struct Watcher {
    accounts: HashMap<TerminalId, String>,
    seen: HashMap<(TerminalId, String), First>,
    next_generation: u64,
}

impl Watcher {
    fn advance_generation(next_generation: &mut u64) -> u64 {
        *next_generation = next_generation.wrapping_add(1).max(1);
        *next_generation
    }

    fn observe<H>(
        &mut self,
        now_ms: i64,
        running_ids: &HashSet<TerminalId>,
        observed: Vec<ObservedChat<H>>,
        mut resolve_account: impl FnMut(&ObservedChat<H>) -> Option<String>,
        mut began_ms: impl FnMut(&ObservedChat<H>) -> Option<i64>,
    ) -> Vec<Chat> {
        self.accounts.retain(|id, _| running_ids.contains(id));
        let mut chats = Vec::with_capacity(observed.len());
        for chat in observed {
            let account = match self.accounts.get(&chat.id) {
                Some(account) => account.clone(),
                None => {
                    let Some(account) = resolve_account(&chat) else {
                        continue;
                    };
                    self.accounts.insert(chat.id, account.clone());
                    account
                }
            };
            let key = (chat.id, chat.session.clone());
            let (seen, generation) = if let Some(known) = self.seen.get_mut(&key) {
                if known.is_over(chat.process.as_ref()) {
                    // A new provider process started over for this chat; its
                    // running totals begin from nothing even on turn 2+.
                    let generation = Self::advance_generation(&mut self.next_generation);
                    let began = began_ms(&chat);
                    *known = First {
                        process: chat.process.clone(),
                        seen: Seen::first(now_ms, true, began),
                        generation,
                    };
                } else if known.process.is_none() {
                    known.process.clone_from(&chat.process);
                }
                (known.seen, known.generation)
            } else {
                let fresh = chat.finished_ms.is_none() && chat.turn_generation <= 1;
                let generation = Self::advance_generation(&mut self.next_generation);
                let began = fresh.then(|| began_ms(&chat)).flatten();
                let entry = First {
                    process: chat.process.clone(),
                    seen: Seen::first(now_ms, fresh, began),
                    generation,
                };
                let seen = entry.seen;
                self.seen.insert(key, entry);
                (seen, generation)
            };
            chats.push(Chat {
                id: chat.id,
                session: chat.session,
                model: chat.model,
                account,
                seen,
                generation,
                finished_ms: chat.finished_ms,
                now: Live {
                    // Omp reports a cost with each response as well, which
                    // its transcripts have.
                    cost: chat
                        .usage
                        .cost_microusd
                        .filter(|_| chat.launch.provider != Provider::Omp),
                    input: chat.usage.input_tokens,
                    output: chat.usage.output_tokens,
                    at_ms: chat.finished_ms.unwrap_or(now_ms),
                },
                launch: chat.launch,
            });
        }
        self.seen.retain(|(id, _), _| running_ids.contains(id));
        chats
    }
}

/// When the process a chat's provider runs as began, in Unix milliseconds.
fn began_ms(process: Option<&Process>) -> Option<i64> {
    let process = process?;
    let pid = u32::try_from(process.pid).ok()?;
    let began = crate::process::clock::started_at(pid, process.start)?;
    let began = began.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(began.as_millis()).ok()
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
    let mut watcher = Watcher::default();
    let started = Instant::now();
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
        let model_path = (started.elapsed() >= START
            && ran_at.is_none_or(|at| at.elapsed() >= SWEEP))
        .then(|| host.services().workspace_registry())
        .flatten()
        .map(|registry| {
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .path()
                .to_owned()
        });
        drop(host);
        let ran = model_path.map(|path| {
            ReadonlyRegistry::read_snapshot(&path, |snapshot| snapshot.conversations_ran())
        });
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
        let mut candidates: Option<Option<Candidates>> = None;
        let observed: Vec<_> = running
            .into_iter()
            .filter_map(|(id, mut launch, handle)| {
                let session = handle.session_id()?;
                launch.session_id = Some(session.clone());
                let finished_ms = handle
                    .finished_at()
                    .and_then(|finished| i64::try_from(finished).ok());
                Some(ObservedChat {
                    id,
                    session,
                    model: handle
                        .active_model()
                        .1
                        .map(|model| model.id)
                        .unwrap_or_default(),
                    launch,
                    process: handle.provider_process(),
                    finished_ms,
                    turn_generation: handle.turn_generation(),
                    usage: handle.usage(),
                    handle,
                })
            })
            .collect();
        let chats = watcher.observe(
            now_ms,
            &ids,
            observed,
            |chat| {
                // The registry is read only for a chat not seen before.
                let candidates = candidates
                    .get_or_insert_with(|| known_accounts(homes.as_ref()).map(Candidates::new));
                let candidates = candidates.as_ref()?;
                Some(
                    candidates
                        .select_running(chat.launch.provider, &chat.handle)
                        .and_then(|account| account.cache_key())
                        // It pays with a key of its own.
                        .unwrap_or_else(|| format!("{}:", chat.launch.provider.executable())),
                )
            },
            |chat| began_ms(chat.process.as_ref()),
        );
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
    // The latest turn taken of each chat, and the process generation it was of.
    let mut taken: HashMap<(TerminalId, String), (i64, u64)> = HashMap::new();
    // Sessions already marked hosted in the usage store during this daemon run.
    let mut hosted_seen: HashSet<(Provider, String)> = HashSet::new();
    let mut lowered = false;
    let mut pass = move |stopping: &AtomicBool| -> Result<Duration, String> {
        if !std::mem::replace(&mut lowered, true) {
            cagents_conversation_history::give_way();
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
            let pending_hosted: Vec<_> = ran
                .into_iter()
                .filter(|ran| !hosted_seen.contains(&(ran.provider, ran.session.clone())))
                .collect();
            if !pending_hosted.is_empty() {
                let confirmed = counter.store().mark_hosted(
                    pending_hosted
                        .iter()
                        .map(|ran| (ran.provider, ran.session.as_str())),
                )?;
                hosted_seen.extend(confirmed);
            }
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
                    running: running(&chats).collect(),
                    now_ms,
                },
                stopping,
            )?;
            swept = Some(Instant::now());
        }
        counter.resumed(running(&chats));
        settle_finished(counter, &mut taken, &chats, &roots, stopping)?;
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

fn settle_finished(
    counter: &mut Counter,
    taken: &mut HashMap<(TerminalId, String), (i64, u64)>,
    chats: &[Chat],
    roots: &[Root],
    stopping: &AtomicBool,
) -> Result<(), String> {
    for chat in chats {
        let Some(finished_ms) = chat.finished_ms else {
            continue;
        };
        let key = (chat.id, chat.session.clone());
        let before = taken.get(&key).copied();
        if before.is_some_and(|(taken_ms, _)| taken_ms == finished_ms) {
            continue;
        }
        // Its process reports running totals, so only the first turn of
        // one seen from its start is counted from nothing.
        let first =
            chat.seen.fresh && before.is_none_or(|(_, generation)| generation != chat.generation);
        settle(counter, chat, first, roots, stopping)?;
        taken.insert(key, (finished_ms, chat.generation));
    }
    taken.retain(|(id, _), _| chats.iter().any(|chat| chat.id == *id));
    Ok(())
}

/// Those of `chats` whose cost is reported as their turns end, as
/// [`Sweep::running`] takes them.
fn running(chats: &[Chat]) -> impl Iterator<Item = (String, i64)> {
    chats
        .iter()
        .filter(|chat| chat.launch.provider == Provider::Claude)
        .map(|chat| (chat.session.clone(), chat.seen.at_ms))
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
    counter.settle(
        &Turn {
            provider,
            session: &chat.session,
            account: &chat.account,
            directory: &chat.launch.recipe.working_directory,
            model: &chat.model,
            // Muse keeps durable per-response token usage in `session.jsonl`,
            // counted by `cagents_conversation_history::usage`.
            counted: !provider.is_acp() || provider == Provider::Muse,
            since: first.then(|| Live {
                at_ms: chat.seen.at_ms - SETTLING_MS,
                ..Live::default()
            }),
            now: chat.now,
        },
        path.as_deref(),
        roots,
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
    let environment = |name: &str| std::env::var(name).ok();
    let mut roots: Vec<Root> = known_accounts(homes)?
        .into_iter()
        .filter_map(|account| {
            // Muse keeps its login in `$XDG_CONFIG_HOME/muse` (`resolved_home`),
            // while its durable session logs live under `$XDG_DATA_HOME/muse`.
            let path = match account.provider {
                Provider::Muse => crate::agent::muse::data_root_in(&environment)?,
                _ => account.resolved_home()?,
            };
            Some(Root {
                provider: account.provider,
                account: account.cache_key()?.into(),
                path: canonical(path),
            })
        })
        .collect();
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

/// Reports what was used, from the counts alone.
pub(in crate::host) fn report(host: &SharedHost, query: &Query) -> Result<Report, String> {
    if let Some(problem) = query.problem() {
        return Err(problem.into());
    }
    let path = host
        .services()
        .workspace_registry()
        .ok_or("The chats are not available")?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .path()
        .to_owned();
    let (projects, ran, bots) = ReadonlyRegistry::read_snapshot(&path, |snapshot| {
        Ok((
            snapshot.projects()?,
            snapshot.conversations_ran()?,
            snapshot.automation_names()?,
        ))
    })?;
    let mut known = Known {
        accounts: known_accounts(Homes::installation().as_ref())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|account| Some((account.cache_key()?, account.id())))
            .collect(),
        projects: projects
            .into_iter()
            .map(|project| project.repository)
            .collect(),
        bots,
        ..Known::default()
    };
    let period = query.from_ms()..query.until_ms();
    for ran in ran {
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
    let mut report = counts::report::report(query, &recorded, &known, &history, &watched);
    fill_untitled_conversations(&store, &mut report.conversations);
    Ok(report)
}

/// Fills missing titles on the handful of top conversations from cached
/// conversation-history catalogs or bounded head scans of their transcripts.
fn fill_untitled_conversations(
    store: &counts::store::Store,
    conversations: &mut [crate::usage::Conversation],
) {
    let catalog_stores: Vec<PathBuf> = [
        cagents_conversation_history::store_path(),
        cagents_conversation_history::device::store_path(),
    ]
    .into_iter()
    .flatten()
    .collect();
    fill_untitled_conversations_with(store, &catalog_stores, conversations);
}

fn fill_untitled_conversations_with(
    store: &counts::store::Store,
    catalog_stores: &[PathBuf],
    conversations: &mut [crate::usage::Conversation],
) {
    let untitled: Vec<&str> = conversations
        .iter()
        .filter(|chat| chat.title.is_none())
        .map(|chat| chat.session.as_str())
        .collect();
    if untitled.is_empty() {
        return;
    }
    let Ok(paths) = store.transcript_paths(&untitled) else {
        return;
    };
    if paths.is_empty() {
        return;
    }
    let targets: Vec<(Provider, &std::path::Path)> = conversations
        .iter()
        .filter(|chat| chat.title.is_none())
        .filter_map(|chat| Some((chat.provider, paths.get(&chat.session)?.as_path())))
        .collect();
    let titles = cagents_conversation_history::fallback_titles(catalog_stores, targets);
    for chat in conversations.iter_mut().filter(|chat| chat.title.is_none()) {
        if let Some(path) = paths.get(&chat.session)
            && let Some(title) = titles.get(path)
        {
            chat.title = Some(title.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// 2026-12-01T10:00:00Z.
    const BEGAN: i64 = 1_796_119_200_000;

    #[test]
    fn a_process_taken_over_in_its_first_turn_counts_as_seen_when_it_began() {
        let now = BEGAN + 20 * 60_000;
        let seen = |fresh, began_ms| Seen::first(now, fresh, began_ms).at_ms;
        assert_eq!(seen(true, Some(BEGAN)), BEGAN);
        assert_eq!(seen(true, Some(now - 5_000)), now, "one just started");
        assert_eq!(seen(true, None), now);
        assert_eq!(seen(false, Some(BEGAN)), now, "one past its first turn");
    }

    #[test]
    fn a_chat_that_started_over_between_two_looks_is_seen_anew() {
        let process = |pid, start| Process { pid, start };
        let first = |process| First {
            process,
            seen: Seen::first(BEGAN, true, None),
            generation: 1,
        };
        assert!(first(Some(process(1, 7))).is_over(Some(&process(2, 7))));
        assert!(first(Some(process(1, 7))).is_over(Some(&process(1, 8))));
        assert!(!first(Some(process(1, 7))).is_over(Some(&process(1, 7))));
        // It may be the same one.
        assert!(!first(None).is_over(Some(&process(1, 7))));
        assert!(!first(Some(process(1, 7))).is_over(None));
    }

    #[test]
    fn watcher_detects_multi_turn_restart_and_counts_new_process_first_turn_in_full() {
        const CHAT: &str = "33333333-3333-4333-8333-333333333333";
        let folder = tempfile::tempdir().unwrap();
        let root_dir = folder.path().canonicalize().unwrap();
        let claude_home = root_dir.join("claude");
        let root = Root {
            provider: Provider::Claude,
            account: "claude:a".into(),
            path: claude_home.clone(),
        };
        let mut counter = Counter::open(&folder.path().join("usage.sqlite3")).unwrap();
        let roots = [root];
        let cancel = AtomicBool::new(false);
        let mut watcher = Watcher::default();
        let mut taken = HashMap::new();
        let chat_id = TerminalId::new();
        let ids = HashSet::from([chat_id]);

        let launch = crate::chat::Launch {
            provider: Provider::Claude,
            recipe: crate::model::LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: PathBuf::from("/shop"),
                environment: std::collections::BTreeMap::from([(
                    "CLAUDE_CONFIG_DIR".into(),
                    claude_home.to_string_lossy().into_owned(),
                )]),
                unset_environment: Default::default(),
            },
            session_id: Some(CHAT.into()),
            draft_model: None,
        };
        let observe = |watcher: &mut Watcher,
                       now_ms,
                       process,
                       finished_ms,
                       turn_generation,
                       cost_microusd| {
            watcher.observe(
                now_ms,
                &ids,
                vec![ObservedChat {
                    id: chat_id,
                    session: CHAT.into(),
                    model: "claude-opus-5-6".into(),
                    launch: launch.clone(),
                    process,
                    finished_ms,
                    turn_generation,
                    usage: crate::chat::Usage {
                        cost_microusd: Some(cost_microusd),
                        input_tokens: 10,
                        output_tokens: 20,
                        ..Default::default()
                    },
                    handle: (),
                }],
                |_| Some("claude:a".into()),
                |_| None,
            )
        };

        // Tick 1: initially observed without process (process becomes Some later).
        let chats = observe(&mut watcher, BEGAN, None, None, 0, 0);
        settle_finished(&mut counter, &mut taken, &chats, &roots, &cancel).unwrap();

        // Tick 2: process p1 finishes turn 1 (cost 500) and turn 2 (cost 800 -> +300).
        let p1 = Process { pid: 10, start: 1 };
        let chats = observe(
            &mut watcher,
            BEGAN + 10_000,
            Some(p1.clone()),
            Some(BEGAN + 9_000),
            1,
            500,
        );
        settle_finished(&mut counter, &mut taken, &chats, &roots, &cancel).unwrap();
        let chats = observe(
            &mut watcher,
            BEGAN + 25_000,
            Some(p1),
            Some(BEGAN + 24_000),
            2,
            800,
        );
        settle_finished(&mut counter, &mut taken, &chats, &roots, &cancel).unwrap();

        // Tick 3: provider restarts on turn 2+ (same PID reused with newer start!).
        // `finished_at` still holds p1's last turn and `turn_generation` is 2.
        let p2 = Process { pid: 10, start: 2 };
        let chats = observe(
            &mut watcher,
            BEGAN + 30_000,
            Some(p2.clone()),
            Some(BEGAN + 24_000),
            2,
            0,
        );
        assert!(chats[0].seen.fresh);
        // Already-taken turn 2 must NOT be re-settled.
        settle_finished(&mut counter, &mut taken, &chats, &roots, &cancel).unwrap();

        // Tick 4: new process finishes its first turn (turn 3 overall) costing 200 (< 800).
        let chats = observe(
            &mut watcher,
            BEGAN + 45_000,
            Some(p2.clone()),
            Some(BEGAN + 40_000),
            3,
            200,
        );
        settle_finished(&mut counter, &mut taken, &chats, &roots, &cancel).unwrap();

        // Tick 5: same process finishes turn 4 costing 350 -> only +150 delta added.
        let chats = observe(
            &mut watcher,
            BEGAN + 60_000,
            Some(p2),
            Some(BEGAN + 55_000),
            4,
            350,
        );
        settle_finished(&mut counter, &mut taken, &chats, &roots, &cancel).unwrap();

        const DAY_MS: i64 = 86_400_000;
        let recorded = counter
            .store()
            .read(BEGAN - DAY_MS, BEGAN + DAY_MS)
            .unwrap();
        let mut costs: Vec<_> = recorded
            .reported
            .iter()
            .map(|r| (r.until_ms, r.microusd))
            .collect();
        costs.sort_unstable();
        assert_eq!(
            costs,
            [
                (BEGAN + 9_000, 500),
                (BEGAN + 24_000, 300),
                (BEGAN + 40_000, 200),
                (BEGAN + 55_000, 150),
            ]
        );
    }

    #[test]
    fn watcher_resolves_each_uncached_chats_own_handle_and_defers_began_ms() {
        let mut watcher = Watcher::default();
        let first_id = TerminalId::new();
        let second_id = TerminalId::new();
        let launch_for = |session: &str| crate::chat::Launch {
            provider: Provider::Claude,
            recipe: crate::model::LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: PathBuf::from("/shop"),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: Some(session.into()),
            draft_model: None,
        };
        let make_observed =
            |id, session: &str, pid: i32, start: u64, handle: &'static str| ObservedChat {
                id,
                session: session.into(),
                model: "claude-opus-5-6".into(),
                launch: launch_for(session),
                process: Some(Process { pid, start }),
                finished_ms: None,
                turn_generation: 0,
                usage: crate::chat::Usage::default(),
                handle,
            };

        // Tick 1: first chat is uncached; both account and began_ms are resolved for it.
        let ids = HashSet::from([first_id]);
        let mut resolved = Vec::new();
        let mut began_calls = Vec::new();
        let chats = watcher.observe(
            BEGAN + 120_000,
            &ids,
            vec![make_observed(first_id, "s1", 101, 1, "claude:first")],
            |chat| {
                resolved.push((chat.id, chat.handle));
                Some(chat.handle.into())
            },
            |chat| {
                began_calls.push((chat.id, chat.handle));
                Some(BEGAN)
            },
        );
        assert_eq!(resolved, [(first_id, "claude:first")]);
        assert_eq!(began_calls, [(first_id, "claude:first")]);
        assert_eq!(chats[0].account, "claude:first");
        assert_eq!(chats[0].seen.at_ms, BEGAN);

        // Tick 2: first chat is already cached; second uncached chat follows it.
        // resolve_account must receive second's own handle, and began_ms must not
        // be called again for first whose process is unchanged.
        let ids = HashSet::from([first_id, second_id]);
        resolved.clear();
        began_calls.clear();
        let chats = watcher.observe(
            BEGAN + 135_000,
            &ids,
            vec![
                make_observed(first_id, "s1", 101, 1, "claude:first"),
                make_observed(second_id, "s2", 202, 1, "claude:second"),
            ],
            |chat| {
                resolved.push((chat.id, chat.handle));
                Some(chat.handle.into())
            },
            |chat| {
                began_calls.push((chat.id, chat.handle));
                Some(BEGAN + 10_000)
            },
        );
        assert_eq!(resolved, [(second_id, "claude:second")]);
        assert_eq!(began_calls, [(second_id, "claude:second")]);
        assert_eq!(chats.len(), 2);
        assert_eq!(chats[0].id, first_id);
        assert_eq!(chats[0].account, "claude:first");
        assert_eq!(chats[1].id, second_id);
        assert_eq!(chats[1].account, "claude:second");
        assert_eq!(chats[1].seen.at_ms, BEGAN + 10_000);

        // Tick 3: first chat restarts as a new process while second stays unchanged.
        // Neither account needs re-resolving, and only first queries began_ms.
        resolved.clear();
        began_calls.clear();
        let chats = watcher.observe(
            BEGAN + 150_000,
            &ids,
            vec![
                make_observed(first_id, "s1", 101, 2, "claude:first"),
                make_observed(second_id, "s2", 202, 1, "claude:second"),
            ],
            |chat| {
                resolved.push((chat.id, chat.handle));
                Some(chat.handle.into())
            },
            |chat| {
                began_calls.push((chat.id, chat.handle));
                Some(BEGAN + 20_000)
            },
        );
        assert!(resolved.is_empty());
        assert_eq!(began_calls, [(first_id, "claude:first")]);
        assert_eq!(chats[0].seen.at_ms, BEGAN + 20_000);
        assert_eq!(chats[1].seen.at_ms, BEGAN + 10_000);
    }

    /// The daemon crashed during a chat's first turn, and another took it over.
    #[test]
    fn a_first_turn_a_crash_cuts_through_is_not_estimated_as_well() {
        const CHAT: &str = "11111111-1111-4111-8111-111111111111";
        let folder = tempfile::tempdir().unwrap();
        let root_dir = folder.path().canonicalize().unwrap();
        let root = Root {
            provider: Provider::Claude,
            account: "claude:a".into(),
            path: root_dir.join("claude"),
        };
        let path = root.path.join(format!("projects/-shop/{CHAT}.jsonl"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let response = serde_json::json!({
            "type": "assistant", "timestamp": "2026-12-01T10:00:10.000Z",
            "sessionId": CHAT, "cwd": "/shop",
            "message": {
                "id": "one", "model": "claude-opus-5-6",
                "usage": {"input_tokens": 1, "output_tokens": 10},
            },
        });
        std::fs::write(&path, format!("{response}\n")).unwrap();

        let now_ms = BEGAN + 20 * 60_000;
        let seen = Seen::first(now_ms, true, Some(BEGAN));
        let cancel = AtomicBool::new(false);
        let mut counter = Counter::open(&folder.path().join("usage.sqlite3")).unwrap();
        let roots = [root];
        let sweep = Sweep {
            roots: &roots,
            running: HashMap::from([(CHAT.to_owned(), seen.at_ms)]),
            now_ms,
        };
        counter.sweep(sweep, &cancel).unwrap();
        while counter.step(now_ms, &cancel).unwrap().is_some() {}
        let turn = Turn {
            provider: Provider::Claude,
            session: CHAT,
            account: "claude:a",
            directory: Path::new("/shop"),
            model: "",
            counted: true,
            since: Some(Live {
                at_ms: seen.at_ms - SETTLING_MS,
                ..Live::default()
            }),
            now: Live {
                cost: Some(1_000),
                at_ms: now_ms + 60_000,
                ..Live::default()
            },
        };
        counter.settle(&turn, Some(&path), &roots, &cancel).unwrap();
        while counter.step(now_ms, &cancel).unwrap().is_some() {}
        let recorded = counter
            .store()
            .read(BEGAN - 60 * 60_000, now_ms + 60 * 60_000)
            .unwrap();
        assert_eq!(recorded.rows.len(), 1);
        assert!(recorded.rows[0].reported);
        assert_eq!(recorded.reported[0].microusd, 1_000);
    }

    #[test]
    fn muse_live_settle_does_not_double_count_session_jsonl_usage() {
        const CHAT: &str = "22222222-2222-4222-8222-222222222222";
        let folder = tempfile::tempdir().unwrap();
        let root = Root {
            provider: Provider::Muse,
            account: "muse:/config/muse".into(),
            path: folder.path().join("data/muse"),
        };
        let path = root
            .path
            .join(format!("sessions/2026/12/30/{CHAT}/session.jsonl"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let meta = serde_json::json!({
            "schema_version": 1,
            "id": "01a2c8e9-0001-7000-8000-000000000001",
            "stream": {"kind": "session", "id": CHAT},
            "sequence": 1,
            "recorded_at": (BEGAN + 1_000) * 1_000,
            "record_type": "event",
            "durability": "durable",
            "payload_type": "runtime.session.metadata",
            "payload_schema_version": 1,
            "payload": {
                "kind": "metadata",
                "record": {"workspace_root": "/shop", "model_id": "muse-spark-1.2"}
            }
        });
        let completed = serde_json::json!({
            "schema_version": 1,
            "id": "01a2c8e9-0002-7000-8000-000000000002",
            "stream": {"kind": "session", "id": CHAT},
            "sequence": 2,
            "recorded_at": (BEGAN + 10_000) * 1_000,
            "record_type": "event",
            "durability": "durable",
            "payload_type": "runtime.session",
            "payload_schema_version": 1,
            "payload": {
                "kind": "run",
                "run_id": "run-1",
                "event": {
                    "kind": "model_completed",
                    "usage": {
                        "input_tokens": 2_000,
                        "output_tokens": 300,
                        "cached_tokens": 500,
                        "reasoning_tokens": 50
                    }
                }
            }
        });
        std::fs::write(&path, format!("{meta}\n{completed}\n")).unwrap();

        let now_ms = BEGAN + 60_000;
        let cancel = AtomicBool::new(false);
        let mut counter = Counter::open(&folder.path().join("usage.sqlite3")).unwrap();
        let roots = [root];
        counter
            .sweep(
                Sweep {
                    roots: &roots,
                    running: HashMap::new(),
                    now_ms,
                },
                &cancel,
            )
            .unwrap();
        while counter.step(now_ms, &cancel).unwrap().is_some() {}
        // Live turn settlement marks Muse as `counted: true` (matching
        // `usage::settle`) and passes `None` for `native_history_path`.
        let turn = Turn {
            provider: Provider::Muse,
            session: CHAT,
            account: "muse:/config/muse",
            directory: Path::new("/shop"),
            model: "muse-spark-1.2",
            counted: true,
            since: Some(Live {
                at_ms: BEGAN - SETTLING_MS,
                ..Live::default()
            }),
            now: Live {
                cost: None,
                input: 2_000,
                output: 300,
                at_ms: BEGAN + 12_000,
            },
        };
        counter.settle(&turn, None, &roots, &cancel).unwrap();
        let recorded = counter
            .store()
            .read(BEGAN - 60 * 60_000, now_ms + 60 * 60_000)
            .unwrap();
        assert_eq!(recorded.rows.len(), 1);
        assert_eq!(recorded.rows[0].tokens.input, 1_500);
        assert_eq!(recorded.rows[0].tokens.cached, 500);
        assert_eq!(recorded.rows[0].tokens.output, 300);
    }

    #[test]
    fn untitled_top_conversations_are_enriched_from_transcript_opening_prompt() {
        const CHAT: &str = "22222222-2222-4222-8222-222222222222";
        let folder = tempfile::tempdir().unwrap();
        let root_dir = folder.path().canonicalize().unwrap();
        let root = Root {
            provider: Provider::Claude,
            account: "claude:a".into(),
            path: root_dir.join("claude"),
        };
        let path = root.path.join(format!("projects/-shop/{CHAT}.jsonl"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let user = serde_json::json!({
            "type": "user",
            "timestamp": "2026-12-01T10:00:00.000Z",
            "sessionId": CHAT,
            "cwd": "/shop",
            "message": {
                "role": "user",
                "content": "Investigate checkout tax rounding mismatch"
            }
        });
        let assistant = serde_json::json!({
            "type": "assistant",
            "timestamp": "2026-12-01T10:00:10.000Z",
            "sessionId": CHAT,
            "cwd": "/shop",
            "message": {
                "id": "one",
                "model": "claude-opus-5-6",
                "usage": {"input_tokens": 100, "output_tokens": 50}
            }
        });
        std::fs::write(&path, format!("{user}\n{assistant}\n")).unwrap();

        let now_ms = BEGAN + 20 * 60_000;
        let cancel = AtomicBool::new(false);
        let store_path = folder.path().join("usage.sqlite3");
        let mut counter = Counter::open(&store_path).unwrap();
        let roots = [root];
        counter
            .sweep(
                Sweep {
                    roots: &roots,
                    running: HashMap::new(),
                    now_ms,
                },
                &cancel,
            )
            .unwrap();
        while counter.step(now_ms, &cancel).unwrap().is_some() {}

        let store = counts::store::Store::open_to_read(&store_path)
            .unwrap()
            .unwrap();
        let mut conversations = vec![
            crate::usage::Conversation {
                provider: Provider::Claude,
                session: CHAT.into(),
                title: None,
                hosted: false,
                project: "shop".into(),
                worktree: None,
                models: vec!["claude-opus-5-6".into()],
                from_ms: BEGAN,
                until_ms: now_ms,
                figures: crate::usage::Figures::default(),
            },
            crate::usage::Conversation {
                provider: Provider::Claude,
                session: "already-titled".into(),
                title: Some("Existing pane title".into()),
                hosted: true,
                project: "shop".into(),
                worktree: None,
                models: vec!["claude-opus-5-6".into()],
                from_ms: BEGAN,
                until_ms: now_ms,
                figures: crate::usage::Figures::default(),
            },
        ];
        fill_untitled_conversations_with(&store, &[], &mut conversations);
        assert_eq!(
            conversations[0].title.as_deref(),
            Some("Investigate checkout tax rounding mismatch")
        );
        assert_eq!(
            conversations[1].title.as_deref(),
            Some("Existing pane title")
        );

        // When a resume catalog already holds a cached title for the path,
        // fallback_titles resolves it directly from SQLite without reading the file.
        let catalog_path = root_dir.join("resume-catalog");
        let account = Account {
            provider: Provider::Claude,
            home: crate::account::AccountHome::Linked {
                key: uuid::Uuid::new_v4(),
                path: root_dir.join("claude"),
            },
        };
        let seed = crate::chat::fresh_session(
            Provider::Claude,
            TerminalId::new(),
            PathBuf::from("/shop"),
            &account,
        )
        .unwrap();
        let (mut listing, _) = cagents_conversation_history::Listing::open(
            vec![seed.launch],
            Default::default(),
            Some(catalog_path.clone()),
            &[],
            &cancel,
        );
        let page = listing.read(0, 16, None, &cancel);
        assert_eq!(page.conversations.len(), 1);
        // Remove the raw transcript so the title can ONLY come from the SQLite catalog.
        std::fs::remove_file(&path).unwrap();
        conversations[0].title = None;
        fill_untitled_conversations_with(&store, &[catalog_path], &mut conversations);
        assert_eq!(
            conversations[0].title.as_deref(),
            Some("Investigate checkout tax rounding mismatch")
        );
    }
}
