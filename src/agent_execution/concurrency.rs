//! How many agent runs may be active or unconfirmed at once on this computer,
//! and the refusal that says which runs hold the slots when one more would
//! exceed it.
//!
//! The daemon owns the limit, one ceiling for everyone together that stops a
//! runaway loop. A person can set it in a file of its own, separate from
//! window settings, which the daemon reads again whenever it changes. A
//! refusal travels as its sentence: [`LimitReached::recognize`] reads the
//! counts and holders back out of it, so a client reports them without a
//! protocol change.

use std::{fmt, io, path::Path, str::FromStr};

#[cfg(feature = "host")]
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::State;
use crate::model::{AgentId, RunId};

/// The least a computer allows unless it is configured. One with more memory
/// allows more; see [`automatic_total`].
pub const DEFAULT_TOTAL: usize = 32;
/// The memory allowed for each run: its provider with the tools it starts.
/// Not a measurement; most runs need less, and some build software.
const MEMORY_PER_RUN: u64 = 1 << 30;
/// The most runs allowed for memory alone, as many as the chats the daemon
/// keeps open unless its chat capacity is raised.
const MAX_AUTOMATIC_TOTAL: usize = 128;
pub const MIN_LIMIT: usize = 1;
/// A safety bound on the setting, not a promise that this many providers fit
/// in memory.
pub const MAX_LIMIT: usize = 256;
/// The most holders a refusal names; it counts the rest.
pub const MAX_NAMED_HOLDERS: usize = 64;

/// The runs this computer allows where nothing is configured: one for each GiB
/// of its memory, and never fewer than [`DEFAULT_TOTAL`].
pub fn automatic_total() -> usize {
    physical_memory().map_or(DEFAULT_TOTAL, total_for_memory)
}

fn total_for_memory(bytes: u64) -> usize {
    usize::try_from(bytes / MEMORY_PER_RUN)
        .unwrap_or(usize::MAX)
        .clamp(DEFAULT_TOTAL, MAX_AUTOMATIC_TOTAL)
}

/// This computer's memory in bytes, if it says.
fn physical_memory() -> Option<u64> {
    // SAFETY: sysconf takes a scalar and reads no memory of ours.
    let read = |name| u64::try_from(unsafe { libc::sysconf(name) }).ok();
    read(libc::_SC_PHYS_PAGES)?.checked_mul(read(libc::_SC_PAGESIZE)?)
}

/// A run that holds a slot, by its agent and state. An interrupted run holds
/// its slot until its agent is closed, unless its process is known to be gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    pub agent: AgentId,
    pub run: RunId,
    /// Its lowercase key, as the refusal and `agent list` write it.
    #[serde(with = "state_key")]
    pub state: State,
}

mod state_key {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    use super::State;

    pub fn serialize<S: Serializer>(state: &State, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(state.key())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<State, D::Error> {
        let key = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
        State::from_key(&key).ok_or_else(|| D::Error::custom(format!("unknown run state {key}")))
    }
}

/// How many agent slots are held across the daemon, and how many of those are
/// unacknowledged interrupted runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotOccupancy {
    /// Runs holding an agent slot across all callers (active or unconfirmed).
    pub running: usize,
    /// Maximum agent runs allowed at once.
    pub limit: usize,
    /// How many of `running` are unacknowledged interrupted runs across all
    /// callers.
    pub interrupted: usize,
    /// How many of `interrupted` belong to the requesting caller.
    #[serde(default)]
    pub your_interrupted: usize,
}

impl SlotOccupancy {
    /// Interrupted runs holding slots that belong to other callers or sessions.
    pub fn other_interrupted(&self) -> usize {
        self.interrupted.saturating_sub(self.your_interrupted)
    }

    /// Plain-language note when interrupted runs hold slots, or `None` when
    /// none do.
    pub fn interrupted_note(&self) -> Option<String> {
        if self.interrupted == 0 {
            return None;
        }
        let held = if self.interrupted == 1 {
            format!(
                "1 of {} agent slots is held by an interrupted run",
                self.limit
            )
        } else {
            format!(
                "{} of {} agent slots are held by interrupted runs",
                self.interrupted, self.limit
            )
        };
        Some(format!(
            "{held}. Interrupted runs keep their slots until acknowledged or their agents are closed."
        ))
    }
}

/// A submission refused because the runs already active or unconfirmed reach
/// the limit. Nothing was accepted, so the same request succeeds once a slot
/// frees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitReached {
    /// Runs holding a slot.
    pub running: usize,
    pub limit: usize,
    /// How many of them are the caller's.
    pub yours: usize,
    /// Up to [`MAX_NAMED_HOLDERS`] of the caller's, oldest first. Other
    /// callers' runs are only counted.
    pub holders: Vec<Holder>,
    /// How many of `running` are unacknowledged interrupted runs across all
    /// callers.
    #[serde(default)]
    pub interrupted: usize,
}

/// How the refusal's sentence begins.
pub const REFUSAL: &str = "Agent concurrency limit reached: ";
/// What it counts. Clients from before there was one limit know this phrase.
const COUNTED: &str = "agent runs all callers may have at once";
/// What a daemon from before then counts where a caller reached a limit of
/// its own.
const COUNTED_PER_CALLER: &str = "agent runs this caller may have at once";
const HELD_BY: &str = ". Yours: ";
const MORE: &str = " and ";
/// How the list ends with the caller's runs it did not name, and then with
/// other callers' runs, which it never names.
const MORE_YOURS: &str = " more";
const MORE_OTHERS: &str = " held by other callers";
const INTERRUPTED_ONE: &str = "1 slot is held by an interrupted run";
const INTERRUPTED_MANY: &str = " slots are held by interrupted runs";
const ADVICE: &str = ". Nothing was started; retry once a run finishes or an agent is closed. An interrupted run whose process may still be running keeps its slot until its agent is closed.";

impl fmt::Display for LimitReached {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{REFUSAL}{} of {} {COUNTED} are active or unconfirmed",
            self.running, self.limit
        )?;
        let named = &self.holders[..self.holders.len().min(MAX_NAMED_HOLDERS)];
        if !named.is_empty() {
            formatter.write_str(HELD_BY)?;
            for (index, holder) in named.iter().enumerate() {
                if index > 0 {
                    formatter.write_str(", ")?;
                }
                write!(
                    formatter,
                    "agent {} run {} {}",
                    holder.agent,
                    holder.run,
                    holder.state.key()
                )?;
            }
            let yours = self.yours.saturating_sub(named.len());
            if yours > 0 {
                write!(formatter, "{MORE}{yours}{MORE_YOURS}")?;
            }
            let others = self.running.saturating_sub(self.yours.max(named.len()));
            if others > 0 {
                write!(formatter, "{MORE}{others}{MORE_OTHERS}")?;
            }
        }
        if self.interrupted == 1 {
            write!(formatter, ". {INTERRUPTED_ONE}")?;
        } else if self.interrupted > 1 {
            write!(formatter, ". {}{INTERRUPTED_MANY}", self.interrupted)?;
        }
        formatter.write_str(ADVICE)
    }
}

impl LimitReached {
    /// The refusal a daemon's reply carries, if it is this one: retryable,
    /// in this refusal's own words.
    pub fn recognize(message: &str, retryable: bool) -> Option<Self> {
        if !retryable {
            return None;
        }
        // The counts and holders contain no full stop, so the sentence ends
        // at the first; what follows is advice that may be reworded.
        let (counts, rest) = message.strip_prefix(REFUSAL)?.split_once('.')?;
        let (held, after_held) = match rest.strip_prefix(&HELD_BY[1..]) {
            Some(held) => match held.split_once('.') {
                Some((held, after)) => (Some(held), after),
                None => (Some(held), ""),
            },
            None => (None, rest),
        };
        let (running, rest) = counts.split_once(" of ")?;
        let (limit, phrase) = rest.split_once(' ')?;
        let counted = phrase.strip_suffix(" are active or unconfirmed")?;
        if ![COUNTED, COUNTED_PER_CALLER].contains(&counted) {
            return None;
        }
        let running: usize = running.parse().ok()?;
        let mut holders = Vec::new();
        let mut unnamed = 0;
        if let Some(mut held) = held {
            // Peel " and N held by other callers", then " and N more".
            for suffix in [MORE_OTHERS, MORE_YOURS] {
                if let Some((named, more)) = held.rsplit_once(MORE)
                    && let Some(count) = more
                        .strip_suffix(suffix)
                        .and_then(|count| count.parse::<usize>().ok())
                {
                    held = named;
                    if suffix == MORE_YOURS {
                        unnamed = count;
                    }
                }
            }
            for item in held.split(", ") {
                let mut words = item.split(' ');
                let (Some("agent"), Some(agent), Some("run"), Some(run), Some(state), None) = (
                    words.next(),
                    words.next(),
                    words.next(),
                    words.next(),
                    words.next(),
                    words.next(),
                ) else {
                    return None;
                };
                holders.push(Holder {
                    agent: AgentId::from_str(agent).ok()?,
                    run: RunId::from_str(run).ok()?,
                    state: State::from_key(state)?,
                });
            }
        }
        let after_held = after_held.trim_start();
        let clause = after_held
            .split_once('.')
            .map_or(after_held, |(clause, _)| clause);
        let parsed_interrupted = if clause == INTERRUPTED_ONE {
            Some(1)
        } else {
            clause
                .strip_suffix(INTERRUPTED_MANY)
                .and_then(|count| count.parse::<usize>().ok())
        };
        let interrupted = parsed_interrupted.unwrap_or_else(|| {
            holders
                .iter()
                .filter(|holder| holder.state == State::Interrupted)
                .count()
        });
        Some(Self {
            running,
            limit: limit.parse().ok()?,
            yours: holders.len() + unnamed,
            holders,
            interrupted,
        })
    }
}

/// The limit's file, in the configuration directory. Without it the limit is
/// this computer's own.
pub const FILE_NAME: &str = "agent-concurrency.toml";
const MAX_FILE_BYTES: u64 = 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Configuration {
    #[serde(default)]
    total: Option<usize>,
    /// A limit each caller once had. A file that still sets it is as good as
    /// one that doesn't.
    #[serde(default, rename = "per_caller")]
    _per_caller: Option<serde::de::IgnoredAny>,
}

#[cfg(feature = "host")]
fn directory() -> std::io::Result<std::path::PathBuf> {
    crate::instance::project_dirs()
        .map(|dirs| dirs.config_dir().to_path_buf())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "configuration directory unavailable",
            )
        })
}

/// The limit the file in `directory` sets, or none without a file. One that
/// names no total leaves it to this computer.
pub fn configured_total(directory: &Path) -> io::Result<Option<usize>> {
    use crate::fs_safety::{self, Root};
    crate::secure_file::reject_symlink_components(directory)?;
    let root = match Root::open(directory) {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut file = match fs_safety::open_beneath(&root, Path::new(FILE_NAME)) {
        Ok(file) => file,
        Err(error) if error.is_not_found() => return Ok(None),
        Err(error) => return Err(io::Error::other(error)),
    };
    let bytes = fs_safety::read_bounded(&mut file, MAX_FILE_BYTES)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{FILE_NAME} exceeds {MAX_FILE_BYTES} bytes"),
        ));
    }
    // What an editor leaves for a moment before it writes, which must not
    // raise a lowered limit.
    if bytes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "it is empty; delete it to have the limit chosen for this computer",
        ));
    }
    let text =
        std::str::from_utf8(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let configuration: Configuration =
        toml::from_str(text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let total = configuration.total.unwrap_or_else(automatic_total);
    if !(MIN_LIMIT..=MAX_LIMIT).contains(&total) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("total must be {MIN_LIMIT} to {MAX_LIMIT}, not {total}"),
        ));
    }
    Ok(Some(total))
}

/// The limit a daemon applies, read again from its file whenever it
/// changes, so a new setting takes effect without a restart.
#[cfg(feature = "host")]
#[derive(Debug)]
pub struct Setting {
    /// The configuration directory, or none for a fixed limit.
    directory: Option<std::path::PathBuf>,
    cached: std::sync::Mutex<Cached>,
}

#[cfg(feature = "host")]
#[derive(Debug)]
struct Cached {
    /// The version of the file last read, if any was.
    stamp: Option<Stamp>,
    total: usize,
    /// When that version was first found gone, until its absence counts.
    gone: Option<Instant>,
}

#[cfg(feature = "host")]
impl Cached {
    const fn new(total: usize) -> Self {
        Self {
            stamp: None,
            total,
            gone: None,
        }
    }
}

/// How long after it was first missed a file must still be gone to count as
/// deleted. An editor that replaces it leaves it missing for a moment.
#[cfg(feature = "host")]
const GONE_AFTER: Duration = Duration::from_secs(2);

/// What identifies one version of the file without reading it.
#[cfg(feature = "host")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stamp {
    Absent,
    Unreadable(std::io::ErrorKind),
    Present {
        device: u64,
        inode: u64,
        length: u64,
        modified: (i64, i64),
    },
}

#[cfg(feature = "host")]
impl Setting {
    /// A limit that never changes, for a registry with no configuration.
    pub fn fixed(total: usize) -> Self {
        Self {
            directory: None,
            cached: std::sync::Mutex::new(Cached::new(total)),
        }
    }

    /// This installation's limit.
    pub fn configured() -> std::io::Result<Self> {
        Ok(Self::in_directory(directory()?))
    }

    pub fn in_directory(directory: std::path::PathBuf) -> Self {
        Self {
            directory: Some(directory),
            cached: std::sync::Mutex::new(Cached::new(DEFAULT_TOTAL)),
        }
    }

    /// The limit in effect now. A file that cannot be read or holds an invalid
    /// limit, as while an editor rewrites it, leaves the last valid one in
    /// effect, or the least a computer allows if none was read, so it never
    /// raises a lowered limit. It is reported once per change. Without a file
    /// it is this computer's own, once the file is not only missing while an
    /// editor replaces it.
    pub fn current(&self) -> usize {
        self.current_at(Instant::now())
    }

    fn current_at(&self, now: Instant) -> usize {
        let mut cached = self.cached.lock().unwrap_or_else(|p| p.into_inner());
        let Some(directory) = &self.directory else {
            return cached.total;
        };
        let stamp = stamp(&directory.join(FILE_NAME));
        if cached.stamp == Some(stamp) {
            cached.gone = None;
            return cached.total;
        }
        let configured = match stamp {
            Stamp::Absent => Ok(None),
            Stamp::Unreadable(_) | Stamp::Present { .. } => configured_total(directory),
        };
        match configured {
            Ok(Some(total)) => {
                *cached = Cached {
                    stamp: Some(stamp),
                    total,
                    gone: None,
                };
            }
            Ok(None) => {
                // Where there was none from the start, none went missing.
                let never =
                    stamp == Stamp::Absent && cached.stamp.is_none() && cached.gone.is_none();
                let since = *cached.gone.get_or_insert(now);
                if never || now.duration_since(since) >= GONE_AFTER {
                    *cached = Cached {
                        stamp: Some(Stamp::Absent),
                        total: automatic_total(),
                        gone: None,
                    };
                }
            }
            Err(error) => {
                cached.stamp = Some(stamp);
                cached.gone = None;
                tracing::warn!(
                    %error,
                    file = FILE_NAME,
                    total = cached.total,
                    "the agent concurrency limit cannot be used; the one before it stays in effect"
                );
            }
        }
        cached.total
    }
}

#[cfg(feature = "host")]
fn stamp(path: &std::path::Path) -> Stamp {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => Stamp::Present {
            device: metadata.dev(),
            inode: metadata.ino(),
            length: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Stamp::Absent,
        // Reading it reports why it cannot be read.
        Err(error) => Stamp::Unreadable(error.kind()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refusal(running: usize, limit: usize, yours: usize) -> LimitReached {
        let states = [
            State::Accepted,
            State::Running,
            State::Waiting,
            State::Interrupted,
        ];
        let holders: Vec<_> = (0..yours)
            .map(|index| Holder {
                agent: AgentId::new(),
                run: RunId::new(),
                state: states[index % states.len()],
            })
            .collect();
        let interrupted = holders
            .iter()
            .filter(|holder| holder.state == State::Interrupted)
            .count();
        LimitReached {
            running,
            limit,
            yours,
            holders,
            interrupted,
        }
    }

    #[test]
    fn a_refusal_reports_other_callers_interrupted_slots_and_reads_older_daemons() {
        let other_many = LimitReached {
            running: 32,
            limit: 32,
            yours: 0,
            holders: Vec::new(),
            interrupted: 28,
        };
        let message = other_many.to_string();
        assert!(
            message.contains(". 28 slots are held by interrupted runs."),
            "{message}"
        );
        assert_eq!(LimitReached::recognize(&message, true), Some(other_many));

        let other_one = LimitReached {
            running: 4,
            limit: 4,
            yours: 0,
            holders: Vec::new(),
            interrupted: 1,
        };
        let message = other_one.to_string();
        assert!(
            message.contains(". 1 slot is held by an interrupted run."),
            "{message}"
        );
        assert_eq!(LimitReached::recognize(&message, true), Some(other_one));

        // Older daemons omit the interrupted-slot count sentence; recognize
        // still recovers the caller's own interrupted holders.
        let holder = Holder {
            agent: AgentId::new(),
            run: RunId::new(),
            state: State::Interrupted,
        };
        let older = format!(
            "{REFUSAL}2 of 2 {COUNTED} are active or unconfirmed. Yours: agent {} run {} interrupted and 1 held by other callers{ADVICE}",
            holder.agent, holder.run
        );
        assert_eq!(
            LimitReached::recognize(&older, true),
            Some(LimitReached {
                running: 2,
                limit: 2,
                yours: 1,
                holders: vec![holder],
                interrupted: 1,
            })
        );
    }

    #[test]
    fn a_refusal_reads_back_from_its_sentence_only_when_retryable() {
        for expected in [refusal(32, 32, 32), refusal(32, 32, 3), refusal(3, 2, 0)] {
            let message = expected.to_string();
            assert!(message.starts_with(REFUSAL), "{message}");
            assert_eq!(LimitReached::recognize(&message, true), Some(expected));
            assert_eq!(LimitReached::recognize(&message, false), None);
        }
        // Clients from before there was one limit know exactly these words.
        let message = refusal(1, 1, 1).to_string();
        assert!(
            message.contains(
                "1 of 1 agent runs all callers may have at once are active or unconfirmed"
            ),
            "{message}"
        );
        assert!(message.contains("Nothing was started"));
        assert_eq!(
            LimitReached::recognize("Agent concurrency limit reached; wait", true),
            None
        );
        // A daemon that words its advice differently still reports its counts
        // and holders.
        let expected = refusal(2, 2, 2);
        let reworded = expected
            .to_string()
            .replace(ADVICE, ". Wait for a run to finish.");
        assert_eq!(LimitReached::recognize(&reworded, true), Some(expected));
    }

    #[test]
    fn a_daemon_that_still_limits_each_caller_is_understood() {
        let mut expected = refusal(80, 80, 80);
        let message = expected.to_string().replace(COUNTED, COUNTED_PER_CALLER);
        assert!(
            message.contains("80 of 80 agent runs this caller may have at once"),
            "{message}"
        );
        expected.holders.truncate(MAX_NAMED_HOLDERS);
        assert_eq!(LimitReached::recognize(&message, true), Some(expected));
    }

    #[test]
    fn a_refusal_names_its_first_holders_and_counts_the_rest() {
        // The caller's own runs past the named ones, then other callers'.
        let mut expected = refusal(200, 200, 80);
        let message = expected.to_string();
        assert!(
            message.contains(&format!(
                " and {} more and 120 held by other callers.",
                80 - MAX_NAMED_HOLDERS
            )),
            "{message}"
        );
        expected.holders.truncate(MAX_NAMED_HOLDERS);
        assert_eq!(LimitReached::recognize(&message, true), Some(expected));
        let mut expected = refusal(100, 100, 100);
        let message = expected.to_string();
        assert!(message.contains(" and 36 more."), "{message}");
        assert!(!message.contains("other callers"), "{message}");
        expected.holders.truncate(MAX_NAMED_HOLDERS);
        assert_eq!(LimitReached::recognize(&message, true), Some(expected));
        let expected = refusal(32, 32, 3);
        let message = expected.to_string();
        assert!(
            message.contains("waiting and 29 held by other callers."),
            "{message}"
        );
        assert_eq!(LimitReached::recognize(&message, true), Some(expected));
    }

    #[test]
    fn a_computer_allows_more_runs_with_more_memory_and_never_fewer_than_the_default() {
        const GIB: u64 = 1 << 30;
        for (memory, total) in [
            (0, 32),
            (16 * GIB, 32),
            (32 * GIB, 32),
            (62 * GIB, 62),
            (128 * GIB, 128),
            (u64::MAX, 128),
        ] {
            assert_eq!(total_for_memory(memory), total, "{memory}");
        }
        assert!(physical_memory().is_some_and(|bytes| bytes > 0));
    }

    #[test]
    fn a_file_sets_the_total_and_a_limit_for_each_caller_in_it_is_ignored() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        assert_eq!(configured_total(directory).unwrap(), None);
        for (text, total) in [
            ("total = 60\n", 60),
            ("per_caller = 20\ntotal = 60\n", 60),
            // More than the total, or nothing a limit could be: it means
            // nothing now.
            ("per_caller = 9\ntotal = 8\n", 8),
            ("per_caller = 0\ntotal = 8\n", 8),
            ("per_caller = 4\n", automatic_total()),
        ] {
            std::fs::write(directory.join(FILE_NAME), text).unwrap();
            assert_eq!(configured_total(directory).unwrap(), Some(total), "{text}");
        }
        for text in ["", "total = 0", "total = 257", "total = 40\nunknown = 1"] {
            std::fs::write(directory.join(FILE_NAME), text).unwrap();
            assert!(configured_total(directory).is_err(), "{text}");
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_setting_follows_its_file_and_keeps_the_last_valid_limit() {
        let temp = tempfile::tempdir().unwrap();
        let write = |text: &str| std::fs::write(temp.path().join(FILE_NAME), text).unwrap();
        let setting = Setting::in_directory(temp.path().to_path_buf());
        assert_eq!(setting.current(), automatic_total());
        write("total = 64\n");
        assert_eq!(setting.current(), 64);
        write("total = 2\n");
        assert_eq!(setting.current(), 2);
        // Invalid, cut short, and empty as an editor leaves it before it writes.
        for text in ["total = 0\n", "per_caller = 1\ntotal =", ""] {
            write(text);
            assert_eq!(setting.current(), 2, "{text:?}");
        }
        // A daemon that starts with such a file has no limit before it, and
        // takes the least a computer allows.
        let unread = Setting::in_directory(temp.path().to_path_buf());
        assert_eq!(unread.current(), DEFAULT_TOTAL);
        // One that names only the limit each caller once had is a file like
        // any other, in effect at once.
        write("per_caller = 1\n");
        assert_eq!(setting.current(), automatic_total());
        assert_eq!(Setting::fixed(3).current(), 3);
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_file_an_editor_replaces_keeps_its_limit_and_a_deleted_one_does_not() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join(FILE_NAME);
        std::fs::write(&file, "total = 2\n").unwrap();
        let setting = Setting::in_directory(temp.path().to_path_buf());
        let start = Instant::now();
        assert_eq!(setting.current_at(start), 2);

        std::fs::remove_file(&file).unwrap();
        assert_eq!(setting.current_at(start), 2);
        std::fs::write(&file, "total = 3\n").unwrap();
        assert_eq!(setting.current_at(start + GONE_AFTER), 3);

        // The time it was missing before does not count.
        std::fs::remove_file(&file).unwrap();
        let missed = start + GONE_AFTER * 2;
        assert_eq!(setting.current_at(missed), 3);
        assert_eq!(setting.current_at(missed + GONE_AFTER / 2), 3);
        assert_eq!(setting.current_at(missed + GONE_AFTER), automatic_total());
    }
}
