//! What shell command triggers keep while no daemon runs: when each is next
//! due, and what it found that no run has taken up yet.
//!
//! A file of the daemon's own beside its database, whole at every write. One
//! that can't be read is set aside, for a person to look at, and every command
//! is checked at once.

use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    CommandTrigger, CommandTriggerKey, CommandTriggers, Held, TriggerCommand, TriggerOutput,
};

pub(super) const NAME: &str = "automation-triggers.json";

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
    index: usize,
    /// How long after `saved_ms` it is due.
    wait_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    held: Option<SavedOutput>,
}

#[derive(Serialize, Deserialize)]
struct SavedOutput {
    request: Uuid,
    text: String,
    digest: String,
    from: TriggerCommand,
    source: String,
}

fn millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

pub(super) fn encode(triggers: &CommandTriggers, now: Instant, now_ms: u64) -> io::Result<Vec<u8>> {
    let triggers = triggers
        .iter()
        .map(
            |(&(bot, execution_revision, index), trigger)| SavedTrigger {
                bot,
                execution_revision,
                index,
                wait_ms: if trigger.checking {
                    0
                } else {
                    millis(trigger.due.saturating_duration_since(now))
                },
                note: trigger.note.clone(),
                held: trigger.held.as_ref().map(|held| SavedOutput {
                    request: held.request,
                    text: held.output.text.clone(),
                    digest: held.output.digest.to_hex().to_string(),
                    from: held.from.clone(),
                    source: held.source.clone(),
                }),
            },
        )
        .collect();
    serde_json::to_vec(&Saved {
        saved_ms: now_ms,
        triggers,
    })
    .map_err(Into::into)
}

/// What `path` has. A file with anything that can't be read is set aside whole
/// first, since the next write leaves that out.
pub(super) fn read_or_set_aside(path: &Path, now: Instant, now_ms: u64) -> CommandTriggers {
    let (triggers, whole) = read(path, now, now_ms).unwrap_or_else(|error| {
        tracing::warn!(%error, "cannot read when bots' trigger commands last ran");
        (CommandTriggers::new(), false)
    });
    if !whole && let Err(error) = std::fs::rename(path, set_aside(path)) {
        tracing::warn!(%error, "cannot set aside what bots' trigger commands found");
    }
    triggers
}

pub(super) fn set_aside(path: &Path) -> PathBuf {
    path.with_extension("unreadable.json")
}

/// The triggers of `path` that can be read, and whether that is all of them.
pub(super) fn read(path: &Path, now: Instant, now_ms: u64) -> io::Result<(CommandTriggers, bool)> {
    let file = match crate::secure_file::open_existing_private_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((CommandTriggers::new(), true));
        }
        file => file?,
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "too large"));
    }
    let saved: Saved<serde_json::Value> = serde_json::from_slice(&bytes)?;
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
    now: Instant,
    passed: u64,
) -> io::Result<(CommandTriggerKey, CommandTrigger)> {
    let saved: SavedTrigger = serde_json::from_value(saved)?;
    let wait = Duration::from_millis(saved.wait_ms.saturating_sub(passed));
    let mut trigger = CommandTrigger::new(now.checked_add(wait).unwrap_or(now));
    trigger.note = saved.note;
    if let Some(held) = saved.held {
        let digest = blake3::Hash::from_hex(held.digest)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        trigger.held = Some(Held {
            // The same request as before, so that a run which took it up just
            // before the daemon ended isn't started twice.
            request: held.request,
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
    Ok(((saved.bot, saved.execution_revision, saved.index), trigger))
}
