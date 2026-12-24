//! How many agent runs may be active or unconfirmed at once, and the refusal
//! that says which runs hold the slots when a submission would exceed it.
//!
//! The daemon owns the limits; a person sets them in a file of its own,
//! separate from window settings, which the daemon reads again whenever it
//! changes. A refusal travels as its sentence: [`LimitReached::recognize`]
//! reads the counts and holders back out of it, so a client reports them
//! without a protocol change.

use std::{fmt, io, path::Path, str::FromStr};

#[cfg(feature = "host")]
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::State;
use crate::model::{AgentId, RunId};

/// The least a computer allows unless it is configured: the runs of each
/// session or automation, and everyone's together. One with more memory
/// allows more; see [`Limits::automatic`].
pub const DEFAULT_PER_CALLER: usize = 8;
pub const DEFAULT_TOTAL: usize = 32;
/// The memory allowed for each run: its provider with the tools it starts.
/// Not a measurement; most runs need less, and some build software.
const MEMORY_PER_RUN: u64 = 1 << 30;
/// The most runs allowed for memory alone, as many as the chats the daemon
/// keeps open unless its chat capacity is raised.
const MAX_AUTOMATIC_TOTAL: usize = 128;
/// One caller's share of the total is one in this many, so that one that
/// starts agents without end leaves room for the others.
const CALLER_SHARE: usize = 4;
pub const MIN_LIMIT: usize = 1;
/// A safety bound on the setting, not a promise that this many providers fit
/// in memory.
pub const MAX_LIMIT: usize = 256;
/// The most holders a refusal names; it counts the rest.
pub const MAX_NAMED_HOLDERS: usize = 64;

/// The concurrency limits in effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// Runs one caller may hold: a session lineage and its successors, or one
    /// automation. A person's own shells have only the total.
    pub per_caller: usize,
    /// Runs every caller may hold together.
    pub total: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            per_caller: DEFAULT_PER_CALLER,
            total: DEFAULT_TOTAL,
        }
    }
}

impl Limits {
    /// What this computer allows where nothing is configured: a run for each
    /// GiB of its memory, and never less than the defaults.
    pub fn automatic() -> Self {
        physical_memory().map_or_else(Self::default, Self::for_memory)
    }

    fn for_memory(bytes: u64) -> Self {
        let runs = usize::try_from(bytes / MEMORY_PER_RUN).unwrap_or(usize::MAX);
        Self::with_total(runs.clamp(DEFAULT_TOTAL, MAX_AUTOMATIC_TOTAL))
    }

    /// `total`, with the share of it that one caller gets.
    fn with_total(total: usize) -> Self {
        Self {
            per_caller: (total / CALLER_SHARE).max(DEFAULT_PER_CALLER).min(total),
            total,
        }
    }

    pub fn validate(self) -> Result<Self, String> {
        // The total first: a caller's share follows from it.
        for (name, value) in [("total", self.total), ("per_caller", self.per_caller)] {
            if !(MIN_LIMIT..=MAX_LIMIT).contains(&value) {
                return Err(format!(
                    "The agent concurrency limit {name} must be {MIN_LIMIT} to {MAX_LIMIT}, not {value}"
                ));
            }
        }
        if self.per_caller > self.total {
            return Err(format!(
                "The per-caller agent concurrency limit ({}) cannot exceed the total ({})",
                self.per_caller, self.total
            ));
        }
        Ok(self)
    }
}

/// This computer's memory in bytes, if it says.
fn physical_memory() -> Option<u64> {
    // SAFETY: sysconf takes a scalar and reads no memory of ours.
    let read = |name| u64::try_from(unsafe { libc::sysconf(name) }).ok();
    read(libc::_SC_PHYS_PAGES)?.checked_mul(read(libc::_SC_PAGESIZE)?)
}

/// Which limit a refused submission reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// The caller's own runs.
    Caller,
    /// Every caller's runs together.
    Global,
}

impl Scope {
    const fn phrase(self) -> &'static str {
        match self {
            Self::Caller => "agent runs this caller may have at once",
            Self::Global => "agent runs all callers may have at once",
        }
    }
}

/// A run that holds a slot, by its agent and state. An interrupted run holds
/// its slot until its agent is closed, since its effects are unknown.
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

/// A submission refused because the runs already active or unconfirmed reach
/// a limit. Nothing was accepted, so the same request succeeds once a slot
/// frees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitReached {
    pub scope: Scope,
    /// Runs holding a slot in this scope.
    pub running: usize,
    pub limit: usize,
    /// How many of them are the caller's: all of them for its own limit.
    pub yours: usize,
    /// Up to [`MAX_NAMED_HOLDERS`] of the caller's, oldest first. Other
    /// callers' runs are only counted.
    pub holders: Vec<Holder>,
}

/// How the refusal's sentence begins.
pub const REFUSAL: &str = "Agent concurrency limit reached: ";
const HELD_BY: &str = ". Yours: ";
const MORE: &str = " and ";
/// How the list ends with the caller's runs it did not name, and then with
/// other callers' runs, which it never names.
const MORE_YOURS: &str = " more";
const MORE_OTHERS: &str = " held by other callers";
const ADVICE: &str = ". Nothing was started; retry once a run finishes or an agent is closed. An interrupted run keeps its slot until its agent is closed.";

impl fmt::Display for LimitReached {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{REFUSAL}{} of {} {} are active or unconfirmed",
            self.running,
            self.limit,
            self.scope.phrase()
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
        let held = rest
            .strip_prefix(&HELD_BY[1..])
            .map(|held| held.split_once('.').map_or(held, |(held, _)| held));
        let (running, rest) = counts.split_once(" of ")?;
        let (limit, phrase) = rest.split_once(' ')?;
        let scope = [Scope::Caller, Scope::Global]
            .into_iter()
            .find(|scope| phrase == format!("{} are active or unconfirmed", scope.phrase()))?;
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
        Some(Self {
            scope,
            running,
            limit: limit.parse().ok()?,
            yours: match scope {
                Scope::Caller => running,
                Scope::Global => holders.len() + unnamed,
            },
            holders,
        })
    }
}

/// The limits' file, in the configuration directory. A total it leaves out is
/// this computer's own, and a per-caller limit it leaves out is the share of
/// the total in effect.
pub const FILE_NAME: &str = "agent-concurrency.toml";
const LOCK_NAME: &str = "agent-concurrency.toml.lock";
const MAX_FILE_BYTES: u64 = 1024;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Configuration {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    per_caller: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    total: Option<usize>,
}

impl Configuration {
    /// The limits it sets, with what it leaves out chosen for this computer.
    fn limits(self) -> Result<Limits, String> {
        let chosen = self
            .total
            .map_or_else(Limits::automatic, Limits::with_total);
        Limits {
            per_caller: self.per_caller.unwrap_or(chosen.per_caller),
            ..chosen
        }
        .validate()
    }
}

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

/// This installation's limits file.
pub fn path() -> std::io::Result<std::path::PathBuf> {
    Ok(directory()?.join(FILE_NAME))
}

/// The limits configured in `directory`, or this computer's own when it has no
/// file.
pub fn load_from(directory: &Path) -> io::Result<Limits> {
    Ok(configured_in(directory)?.unwrap_or_else(Limits::automatic))
}

/// The limits configured in `directory`, if it has a file.
fn configured_in(directory: &Path) -> io::Result<Option<Limits>> {
    use crate::fs_safety::Root;
    crate::secure_file::reject_symlink_components(directory)?;
    let root = match Root::open(directory) {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(read_in(&root)?.map(|(_, limits)| limits))
}

/// What the file under `root` sets, and the limits that makes, if it is there.
fn read_in(root: &crate::fs_safety::Root) -> io::Result<Option<(Configuration, Limits)>> {
    use crate::fs_safety;
    let mut file = match fs_safety::open_beneath(root, Path::new(FILE_NAME)) {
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
            "it is empty; delete it to have the limits chosen for this computer",
        ));
    }
    let text =
        std::str::from_utf8(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let configuration: Configuration =
        toml::from_str(text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let limits = configuration
        .limits()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some((configuration, limits)))
}

/// This installation's limits.
pub fn load() -> std::io::Result<Limits> {
    load_from(&directory()?)
}

fn save_in(root: &crate::fs_safety::Root, configuration: Configuration) -> io::Result<()> {
    use crate::fs_safety;
    use io::Write as _;
    let document = toml::to_string(&configuration).map_err(io::Error::other)?;
    let (mut file, name) = fs_safety::create_temporary_in(root, 0o600).map_err(io::Error::other)?;
    let result = (|| {
        file.write_all(document.as_bytes())?;
        file.sync_all()?;
        fs_safety::rename_within(root, &name, FILE_NAME.as_ref()).map_err(io::Error::other)?;
        // The rename took effect; a failed directory sync risks only a crash.
        let _ = fs_safety::sync_directory(root);
        Ok(())
    })();
    if result.is_err() {
        let _ = fs_safety::unlink_within(root, &name);
    }
    result
}

#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error(transparent)]
    Read(io::Error),
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Write(io::Error),
}

fn update_in(
    directory: &Path,
    per_caller: Option<usize>,
    total: Option<usize>,
) -> Result<Limits, UpdateError> {
    update_with_lock(directory, per_caller, total, |lock| {
        crate::instance::owned_file_lock(lock, libc::LOCK_EX)
    })
}

fn update_with_lock(
    directory: &Path,
    per_caller: Option<usize>,
    total: Option<usize>,
    acquire: impl FnOnce(std::fs::File) -> io::Result<crate::instance::OwnedLock>,
) -> Result<Limits, UpdateError> {
    use crate::{fs_safety, secure_file};

    if per_caller.is_none() && total.is_none() {
        return load_from(directory).map_err(UpdateError::Read);
    }
    let named = Configuration { per_caller, total };
    // A complete replacement can repair a file whose contents are invalid.
    let replaces = per_caller.is_some() && total.is_some();
    if replaces {
        named.limits().map_err(UpdateError::Invalid)?;
    }
    secure_file::prepare_private_directory(directory).map_err(UpdateError::Write)?;
    let root = fs_safety::Root::open(directory).map_err(UpdateError::Write)?;
    let lock = fs_safety::open_or_create_within(&root, LOCK_NAME.as_ref(), 0o600)
        .map_err(|error| UpdateError::Write(io::Error::other(error)))?;
    secure_file::validate_private_open_file(&directory.join(LOCK_NAME), &lock)
        .map_err(UpdateError::Write)?;
    // The lock lives next to the file so it survives the atomic replacement.
    let _lock = acquire(lock).map_err(UpdateError::Write)?;
    // Only what a person named is kept, so the rest still follows the computer.
    let configuration = if replaces {
        named
    } else {
        let current = read_in(&root)
            .map_err(UpdateError::Read)?
            .map_or_else(Configuration::default, |(current, _)| current);
        Configuration {
            per_caller: per_caller.or(current.per_caller),
            total: total.or(current.total),
        }
    };
    let limits = configuration.limits().map_err(UpdateError::Invalid)?;
    save_in(&root, configuration).map_err(UpdateError::Write)?;
    Ok(limits)
}

/// Changes the named limits using the most recent settings available under the
/// writer lock. A daemon takes the result at its next submission.
pub fn update(per_caller: Option<usize>, total: Option<usize>) -> Result<Limits, UpdateError> {
    update_in(&directory().map_err(UpdateError::Write)?, per_caller, total)
}

/// Replaces the limits configured in `directory` with `limits`, atomically.
pub fn save_to(directory: &Path, limits: Limits) -> io::Result<()> {
    update_in(directory, Some(limits.per_caller), Some(limits.total))
        .map(drop)
        .map_err(|error| match error {
            UpdateError::Read(error) | UpdateError::Write(error) => error,
            UpdateError::Invalid(error) => io::Error::new(io::ErrorKind::InvalidInput, error),
        })
}

/// Replaces this installation's configured limits.
pub fn save(limits: Limits) -> std::io::Result<()> {
    save_to(&directory()?, limits)
}

/// The limits a daemon applies, read again from their file whenever it
/// changes, so a new setting takes effect without a restart.
#[cfg(feature = "host")]
#[derive(Debug)]
pub struct Setting {
    /// The configuration directory, or none for fixed limits.
    directory: Option<std::path::PathBuf>,
    cached: std::sync::Mutex<Cached>,
}

#[cfg(feature = "host")]
#[derive(Debug)]
struct Cached {
    /// The version of the file last read, if any was.
    stamp: Option<Stamp>,
    limits: Limits,
    /// When that version was first found gone, until its absence counts.
    gone: Option<Instant>,
}

#[cfg(feature = "host")]
impl Cached {
    const fn new(limits: Limits) -> Self {
        Self {
            stamp: None,
            limits,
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
    /// Limits that never change, for a registry with no configuration.
    pub fn fixed(limits: Limits) -> Self {
        Self {
            directory: None,
            cached: std::sync::Mutex::new(Cached::new(limits)),
        }
    }

    /// This installation's limits.
    pub fn configured() -> std::io::Result<Self> {
        Ok(Self::in_directory(directory()?))
    }

    pub fn in_directory(directory: std::path::PathBuf) -> Self {
        Self {
            directory: Some(directory),
            cached: std::sync::Mutex::new(Cached::new(Limits::default())),
        }
    }

    /// The limits in effect now. A file that cannot be read or holds invalid
    /// limits, as while an editor rewrites it, leaves the last valid ones in
    /// effect, or the defaults if none was read, so it never raises a lowered
    /// limit. It is reported once per change. Without a file they are this
    /// computer's own, once it is not only missing while an editor replaces it.
    pub fn current(&self) -> Limits {
        self.current_at(Instant::now())
    }

    fn current_at(&self, now: Instant) -> Limits {
        let mut cached = self.cached.lock().unwrap_or_else(|p| p.into_inner());
        let Some(directory) = &self.directory else {
            return cached.limits;
        };
        let stamp = stamp(&directory.join(FILE_NAME));
        if cached.stamp == Some(stamp) {
            cached.gone = None;
            return cached.limits;
        }
        let configured = match stamp {
            Stamp::Absent => Ok(None),
            Stamp::Unreadable(_) | Stamp::Present { .. } => configured_in(directory),
        };
        match configured {
            Ok(Some(limits)) => {
                *cached = Cached {
                    stamp: Some(stamp),
                    limits,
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
                        limits: Limits::automatic(),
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
                    per_caller = cached.limits.per_caller,
                    total = cached.limits.total,
                    "the agent concurrency limits cannot be used; those before them stay in effect"
                );
            }
        }
        cached.limits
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

    fn refusal(scope: Scope, running: usize, limit: usize, named: usize) -> LimitReached {
        let states = [
            State::Accepted,
            State::Running,
            State::Waiting,
            State::Interrupted,
        ];
        LimitReached {
            scope,
            running,
            limit,
            yours: match scope {
                Scope::Caller => running,
                Scope::Global => named,
            },
            holders: (0..named)
                .map(|index| Holder {
                    agent: AgentId::new(),
                    run: RunId::new(),
                    state: states[index % states.len()],
                })
                .collect(),
        }
    }

    #[test]
    fn a_refusal_reads_back_from_its_sentence_only_when_retryable() {
        for expected in [
            refusal(Scope::Caller, 8, 8, 8),
            refusal(Scope::Global, 32, 32, 32),
            refusal(Scope::Global, 3, 2, 0),
        ] {
            let message = expected.to_string();
            assert!(message.starts_with(REFUSAL), "{message}");
            assert_eq!(LimitReached::recognize(&message, true), Some(expected));
            assert_eq!(LimitReached::recognize(&message, false), None);
        }
        let message = refusal(Scope::Caller, 1, 1, 1).to_string();
        assert!(message.contains("1 of 1 agent runs this caller may have at once"));
        assert!(message.contains("Nothing was started"));
        assert_eq!(
            LimitReached::recognize("Agent concurrency limit reached; wait", true),
            None
        );
        // A daemon that words its advice differently still reports its counts
        // and holders.
        let expected = refusal(Scope::Caller, 2, 2, 2);
        let reworded = expected
            .to_string()
            .replace(ADVICE, ". Wait for a run to finish.");
        assert_eq!(LimitReached::recognize(&reworded, true), Some(expected));
    }

    #[test]
    fn a_refusal_names_its_first_holders_and_counts_the_rest() {
        // The caller's own runs past the named ones, then other callers'.
        let mut expected = refusal(Scope::Global, 200, 200, 80);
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
        let mut expected = refusal(Scope::Caller, 100, 100, 100);
        let message = expected.to_string();
        assert!(message.contains(" and 36 more."), "{message}");
        assert!(!message.contains("other callers"), "{message}");
        expected.holders.truncate(MAX_NAMED_HOLDERS);
        assert_eq!(LimitReached::recognize(&message, true), Some(expected));
        let expected = refusal(Scope::Global, 32, 32, 3);
        let message = expected.to_string();
        assert!(
            message.contains("waiting and 29 held by other callers."),
            "{message}"
        );
        assert_eq!(LimitReached::recognize(&message, true), Some(expected));
    }

    #[test]
    fn a_computer_allows_more_runs_with_more_memory_and_never_fewer_than_the_defaults() {
        const GIB: u64 = 1 << 30;
        for (memory, per_caller, total) in [
            (0, 8, 32),
            (16 * GIB, 8, 32),
            (32 * GIB, 8, 32),
            (62 * GIB, 15, 62),
            (128 * GIB, 32, 128),
            (u64::MAX, 32, 128),
        ] {
            let limits = Limits::for_memory(memory);
            assert_eq!(limits, Limits { per_caller, total }, "{memory}");
            assert_eq!(limits.validate(), Ok(limits));
        }
        assert!(physical_memory().is_some_and(|bytes| bytes > 0));
    }

    #[test]
    fn a_limit_that_is_not_named_follows_the_computer_and_the_total() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let automatic = Limits::automatic();
        let changed = update_in(directory, Some(4), None).unwrap();
        assert_eq!(
            changed,
            Limits {
                per_caller: 4,
                ..automatic
            }
        );
        assert_eq!(load_from(directory).unwrap(), changed);
        assert_eq!(
            std::fs::read_to_string(directory.join(FILE_NAME)).unwrap(),
            "per_caller = 4\n"
        );
        let changed = update_in(directory, None, Some(40)).unwrap();
        assert_eq!(
            changed,
            Limits {
                per_caller: 4,
                total: 40
            }
        );
        std::fs::remove_file(directory.join(FILE_NAME)).unwrap();
        // A total below what one caller gets lowers that too.
        for (total, per_caller) in [(2, 2), (40, 10)] {
            let limits = Limits { per_caller, total };
            assert_eq!(update_in(directory, None, Some(total)).unwrap(), limits);
            assert_eq!(load_from(directory).unwrap(), limits);
        }
    }

    #[test]
    fn limits_save_load_and_reject_invalid_values_without_overwrite() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("configuration");
        assert_eq!(load_from(&directory).unwrap(), Limits::automatic());
        let chosen = Limits {
            per_caller: 20,
            total: 60,
        };
        save_to(&directory, chosen).unwrap();
        assert_eq!(load_from(&directory).unwrap(), chosen);
        for invalid in [
            Limits {
                per_caller: 0,
                total: 32,
            },
            Limits {
                per_caller: 8,
                total: MAX_LIMIT + 1,
            },
            Limits {
                per_caller: 9,
                total: 8,
            },
        ] {
            assert!(save_to(&directory, invalid).is_err());
            assert_eq!(load_from(&directory).unwrap(), chosen);
        }
        for text in [
            "",
            "total = 0",
            "per_caller = '8'",
            "total = 40\nunknown = 1",
        ] {
            std::fs::write(directory.join(FILE_NAME), text).unwrap();
            assert!(load_from(&directory).is_err(), "{text}");
            assert!(matches!(
                update_in(&directory, Some(chosen.per_caller), None),
                Err(UpdateError::Read(_))
            ));
            assert_eq!(
                std::fs::read_to_string(directory.join(FILE_NAME)).unwrap(),
                text
            );
        }
        assert_eq!(
            update_in(&directory, Some(chosen.per_caller), Some(chosen.total)).unwrap(),
            chosen
        );
        assert_eq!(load_from(&directory).unwrap(), chosen);
    }

    #[test]
    fn a_waiting_partial_update_uses_the_limits_written_under_the_lock() {
        use crate::{fs_safety::Root, instance};

        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let initial = Limits::default();
        save_to(directory, initial).unwrap();
        let root = Root::open(directory).unwrap();
        let first_writer = instance::owned_lock(&directory.join(LOCK_NAME), libc::LOCK_EX).unwrap();
        let first_edit = Limits {
            per_caller: 12,
            ..initial
        };

        let updated = update_with_lock(directory, None, Some(64), |lock| {
            // Use the second writer's descriptor to prove it found the first
            // writer. Publish at this point so a read before acquisition sees
            // the old version even if the entire test runs on one thread.
            assert!(matches!(
                lock.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
            save_in(
                &root,
                Configuration {
                    per_caller: Some(first_edit.per_caller),
                    total: Some(first_edit.total),
                },
            )
            .unwrap();
            drop(first_writer);
            instance::owned_file_lock(lock, libc::LOCK_EX)
        })
        .unwrap();

        assert_eq!(
            updated,
            Limits {
                total: 64,
                ..first_edit
            }
        );
        assert_eq!(load_from(directory).unwrap(), updated);
    }

    #[test]
    fn an_update_refuses_a_multiply_linked_lock_without_changing_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("config");
        crate::secure_file::prepare_private_directory(&directory).unwrap();
        let target = temp.path().join("fixture-file");
        std::fs::write(&target, "unrelated file").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::hard_link(&target, directory.join(LOCK_NAME)).unwrap();

        assert!(matches!(
            update_in(&directory, Some(12), None),
            Err(UpdateError::Write(error)) if error.kind() == io::ErrorKind::PermissionDenied
        ));
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(!directory.join(FILE_NAME).exists());
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_setting_follows_its_file_and_keeps_the_last_valid_limits() {
        let temp = tempfile::tempdir().unwrap();
        let setting = Setting::in_directory(temp.path().to_path_buf());
        assert_eq!(setting.current(), Limits::automatic());
        let raised = Limits {
            per_caller: 16,
            total: 64,
        };
        save_to(temp.path(), raised).unwrap();
        assert_eq!(setting.current(), raised);
        let lowered = Limits {
            per_caller: 1,
            total: 2,
        };
        save_to(temp.path(), lowered).unwrap();
        assert_eq!(setting.current(), lowered);
        // Invalid, cut short, and empty as an editor leaves it before it writes.
        for text in ["per_caller = 0\n", "per_caller = 1\ntotal =", ""] {
            std::fs::write(temp.path().join(FILE_NAME), text).unwrap();
            assert_eq!(setting.current(), lowered, "{text:?}");
        }
        // A daemon that starts with such a file has no limits before it, and
        // takes the least a computer allows.
        let unread = Setting::in_directory(temp.path().to_path_buf());
        assert_eq!(unread.current(), Limits::default());
        let fixed = Limits {
            per_caller: 2,
            total: 3,
        };
        assert_eq!(Setting::fixed(fixed).current(), fixed);
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_file_an_editor_replaces_keeps_its_limits_and_a_deleted_one_does_not() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join(FILE_NAME);
        let lowered = Limits {
            per_caller: 1,
            total: 2,
        };
        save_to(temp.path(), lowered).unwrap();
        let setting = Setting::in_directory(temp.path().to_path_buf());
        let start = Instant::now();
        assert_eq!(setting.current_at(start), lowered);

        std::fs::remove_file(&file).unwrap();
        assert_eq!(setting.current_at(start), lowered);
        let replaced = Limits {
            per_caller: 2,
            total: 3,
        };
        save_to(temp.path(), replaced).unwrap();
        assert_eq!(setting.current_at(start + GONE_AFTER), replaced);

        // The time it was missing before does not count.
        std::fs::remove_file(&file).unwrap();
        let missed = start + GONE_AFTER * 2;
        assert_eq!(setting.current_at(missed), replaced);
        assert_eq!(setting.current_at(missed + GONE_AFTER / 2), replaced);
        assert_eq!(setting.current_at(missed + GONE_AFTER), Limits::automatic());
    }
}
