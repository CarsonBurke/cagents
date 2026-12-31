//! What shell command triggers keep while no daemon runs: when each is next
//! due, and what it found that no run has taken up yet.
//!
//! A file of the daemon's own beside its database, whole at every write. One
//! that makes no sense is set aside, for a person to look at, and every command
//! is checked at once. One that can't be read just now stays, and is read later;
//! one that still can't be after a while is set aside too, since nothing new
//! could be kept otherwise.

use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    Checks, CommandTrigger, CommandTriggerKey, CommandTriggers, Discarded, Held, TriggerCommand,
    TriggerId, TriggerOutput, TriggerTime,
};

pub(super) const NAME: &str = "automation-triggers.json";

/// Where the triggers are kept.
pub(super) struct TriggerFile {
    pub(super) path: PathBuf,
    /// What the last daemon kept there couldn't be read yet, so it must not be
    /// written over. From this time on it is set aside instead.
    pub(super) unread: Option<Instant>,
}

impl TriggerFile {
    pub(super) fn open(path: PathBuf, now: TriggerTime, now_ms: u64) -> (Self, CommandTriggers) {
        let read = read_or_set_aside(&path, now, now_ms);
        let unread = read.is_err().then(|| now.awake + KEEP_TRYING);
        let triggers = read.unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot read when bots' trigger commands last ran");
            CommandTriggers::new()
        });
        (Self { path, unread }, triggers)
    }
}

/// How long a file that can't be read is left where it is.
pub(super) const KEEP_TRYING: Duration = Duration::from_secs(5 * 60);

/// More than any set of bots holds: what one trigger does is a few hundred KiB
/// at most.
const MAX_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Saved<Trigger> {
    saved_ms: u64,
    triggers: Vec<Trigger>,
}

#[derive(Serialize, Deserialize)]
struct SavedTrigger {
    bot: Uuid,
    execution_revision: u64,
    /// One less than its ID, as earlier releases count their places from 0.
    index: TriggerId,
    /// How long after `saved_ms` it is due.
    wait_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checks: Option<Checks>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    held: Option<SavedOutput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    discarded: Option<SavedDiscard>,
}

#[derive(Serialize, Deserialize)]
struct SavedDiscard {
    from: TriggerCommand,
    digest: String,
}

#[derive(Serialize, Deserialize)]
struct SavedOutput {
    request: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    found: Option<Uuid>,
    text: String,
    digest: String,
    from: TriggerCommand,
    source: String,
}

fn millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

pub(super) fn encode(
    triggers: &CommandTriggers,
    now: TriggerTime,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    let triggers = triggers
        .iter()
        .map(|(&(bot, execution_revision, id), trigger)| SavedTrigger {
            bot,
            execution_revision,
            index: id.saturating_sub(1),
            wait_ms: if trigger.checking {
                0
            } else {
                millis(trigger.due.since(now))
            },
            checks: trigger.checks.clone(),
            note: trigger.note.clone(),
            discarded: trigger.discarded.as_ref().map(|discarded| SavedDiscard {
                from: discarded.from.clone(),
                digest: discarded.digest.to_hex().to_string(),
            }),
            held: trigger.held.as_ref().map(|held| SavedOutput {
                request: held.request,
                found: (held.found != held.request).then_some(held.found),
                text: held.output.text.clone(),
                digest: held.output.digest.to_hex().to_string(),
                from: held.from.clone(),
                source: held.source.clone(),
            }),
        })
        .collect();
    serde_json::to_vec(&Saved {
        saved_ms: now_ms,
        triggers,
    })
    .map_err(Into::into)
}

/// What `path` has. A file with anything that makes no sense is set aside
/// whole first, since the next write leaves that out. Fails, with the file as
/// it was, when it can't be read now.
pub(super) fn read_or_set_aside(
    path: &Path,
    now: TriggerTime,
    now_ms: u64,
) -> io::Result<CommandTriggers> {
    let (triggers, whole) = read(path, now, now_ms)?;
    if !whole {
        std::fs::rename(path, set_aside(path, now_ms))?;
    }
    Ok(triggers)
}

/// A name of its own for each, so that none replaces another.
pub(super) fn set_aside(path: &Path, now_ms: u64) -> PathBuf {
    path.with_extension(format!("unreadable-{now_ms}.json"))
}

/// Adds what was `read` late to `triggers`, where that isn't known better by
/// now.
pub(super) fn join(triggers: &mut CommandTriggers, read: CommandTriggers) {
    for (key, mut late) in read {
        let Some(there) = triggers.get_mut(&key) else {
            triggers.insert(key, late);
            continue;
        };
        if let Some(discarded) = late.discarded.take() {
            there.carry_discard(discarded);
        }
        if late.held.as_ref().is_none_or(|held| there.gave_up(held)) {
            continue;
        }
        if there.held.is_none() && !there.checking {
            there.held = late.held;
            there.note = late.note;
        } else {
            // It waits its turn, as output of an earlier revision does.
            let (bot, _, id) = key;
            triggers.insert((bot, 0, id), late);
        }
    }
}

/// The triggers of `path` that make sense, and whether that is all of them.
pub(super) fn read(
    path: &Path,
    now: TriggerTime,
    now_ms: u64,
) -> io::Result<(CommandTriggers, bool)> {
    let file = match crate::secure_file::open_existing_private_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((CommandTriggers::new(), true));
        }
        file => file?,
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        tracing::warn!("what bots' trigger commands found is too large to read");
        return Ok((CommandTriggers::new(), false));
    }
    let saved: Saved<serde_json::Value> = match serde_json::from_slice(&bytes) {
        Ok(saved) => saved,
        Err(error) => {
            tracing::warn!(%error, "cannot understand what bots' trigger commands found");
            return Ok((CommandTriggers::new(), false));
        }
    };
    // A clock that was turned back only makes a command wait its time again.
    let passed = now_ms.saturating_sub(saved.saved_ms);
    let mut whole = true;
    let mut triggers = CommandTriggers::new();
    for saved in saved.triggers {
        match read_trigger(saved, now, passed) {
            Ok((key, trigger)) => {
                triggers.insert(key, trigger);
            }
            Err(error) => {
                tracing::warn!(%error, "cannot read what a bot's trigger command found");
                whole = false;
            }
        }
    }
    Ok((triggers, whole))
}

fn read_trigger(
    saved: serde_json::Value,
    now: TriggerTime,
    passed: u64,
) -> io::Result<(CommandTriggerKey, CommandTrigger)> {
    let saved: SavedTrigger = serde_json::from_value(saved)?;
    let wait = Duration::from_millis(saved.wait_ms.saturating_sub(passed));
    let mut trigger = CommandTrigger::new(now.after(wait));
    trigger.checks = saved.checks;
    trigger.note = saved.note;
    let digest = |hex: String| {
        blake3::Hash::from_hex(hex)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    };
    if let Some(discarded) = saved.discarded {
        trigger.discarded = Some(Discarded {
            from: discarded.from,
            digest: digest(discarded.digest)?,
        });
    }
    if let Some(held) = saved.held {
        let digest = digest(held.digest)?;
        trigger.held = Some(Held {
            // The same request as before, so that a run which took it up just
            // before the daemon ended isn't started twice.
            request: held.request,
            found: held.found.unwrap_or(held.request),
            ..Held::new(
                TriggerOutput {
                    text: held.text,
                    digest,
                },
                held.from,
                held.source,
                now,
            )
        });
    }
    let id = saved.index.saturating_add(1);
    Ok(((saved.bot, saved.execution_revision, id), trigger))
}
