//! What shell command triggers keep while no daemon runs: when each is next
//! due, and what it found that no run has taken up yet.
//!
//! A file of the daemon's own beside its database, whole at every write. One
//! that can't be read only means that every command is checked at once.

use std::{
    io::{self, Read},
    path::Path,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{CommandTrigger, CommandTriggers, Held, TriggerCommand, TriggerOutput};

pub(super) const NAME: &str = "automation-triggers.json";

#[derive(Serialize, Deserialize)]
struct Saved {
    saved_ms: u64,
    triggers: Vec<SavedTrigger>,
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

pub(super) fn read(path: &Path, now: Instant, now_ms: u64) -> io::Result<CommandTriggers> {
    let mut file = match crate::secure_file::open_existing_private_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Default::default()),
        file => file?,
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let saved: Saved = serde_json::from_slice(&bytes)?;
    // A clock that was turned back only makes a command wait its time again.
    let passed = now_ms.saturating_sub(saved.saved_ms);
    saved
        .triggers
        .into_iter()
        .map(|saved| {
            let wait = Duration::from_millis(saved.wait_ms.saturating_sub(passed));
            let mut trigger = CommandTrigger::new(now.checked_add(wait).unwrap_or(now));
            trigger.note = saved.note;
            if let Some(held) = saved.held {
                let digest = blake3::Hash::from_hex(held.digest)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                trigger.held = Some(Held {
                    // The same request as before, so that a run which took it
                    // up just before the daemon ended isn't started twice.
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
        })
        .collect()
}
