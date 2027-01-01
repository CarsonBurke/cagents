//! What the chat that an automation's runs go on in was told by the runs before.
//!
//! A chat that has the automation's instructions isn't sent them again at each
//! run. Nothing is kept for that, since a record could outlive what it says: the
//! requests of the earlier runs tell which messages in the conversation hold the
//! instructions, and what its provider saved, whether they are still there.

use std::collections::HashMap;

use rusqlite::{OptionalExtension, params};

use super::{Registry, decode, encode};
use crate::{
    agent::Provider,
    agent_execution::{Agent, Origin, Run, Surface},
    automations::Trigger,
};

/// What a message of an earlier run holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::host) enum Holds {
    /// The instructions that the next run has.
    Same,
    Others,
    /// Some instructions. Which isn't known: the run's trigger was forgotten,
    /// or two runs that had others were sent the same words.
    Some,
}

/// What a run finds in the chat it goes on in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host) struct Told {
    /// By the digest of each earlier run's prompt.
    prompts: HashMap<blake3::Hash, Holds>,
    /// Whether the last run that its provider began had other instructions.
    pub changed: bool,
    /// What came with the run's trigger.
    pub input: Option<String>,
}

impl Told {
    /// What `prompt`, a message of the conversation, holds if it is a run's.
    pub fn holds(&self, prompt: &str) -> Option<Holds> {
        self.prompts.get(&digest(prompt)).copied()
    }

    #[cfg(test)]
    pub fn fixture(prompts: &[(&str, Holds)]) -> Self {
        Self {
            prompts: prompts
                .iter()
                .map(|(prompt, holds)| (digest(prompt), *holds))
                .collect(),
            changed: false,
            input: None,
        }
    }
}

fn digest(prompt: &str) -> blake3::Hash {
    blake3::hash(prompt.trim_end().as_bytes())
}

/// The automation's own part of `prompt`, which `input` follows if its trigger
/// brought any. `None` if it was put together in another way.
fn instructions<'a>(prompt: &'a str, input: Option<&str>) -> Option<&'a str> {
    match input {
        Some(input) => prompt.strip_suffix(input)?.strip_suffix("\n\n"),
        None => Some(prompt),
    }
    .map(str::trim_end)
}

/// Whether `provider` may do more with `instructions` than read them: each time
/// they are sent, it runs the command they open with, or adds the file or skill
/// they name as it is then.
fn act_when_sent(provider: Provider, instructions: &str) -> bool {
    instructions.trim_start().starts_with('/')
        || instructions
            .split(|ch: char| ch.is_whitespace() || "()[]<>\"'`,;".contains(ch))
            .any(|word| {
                if let Some(path) = word.strip_prefix('@') {
                    path.trim_end_matches(|ch: char| ch.is_ascii_punctuation())
                        .contains(['/', '.'])
                } else if let Some(skill) = word.strip_prefix('$') {
                    provider == Provider::Codex
                        && skill.starts_with(|ch: char| ch.is_ascii_lowercase())
                } else {
                    false
                }
            })
}

impl Registry {
    /// What `run` finds that earlier runs of its automation told the chat of
    /// `agent`, or `None` if it is to be sent its whole prompt whatever the chat
    /// was told.
    pub(in crate::host) fn told_before(
        &self,
        agent: &Agent,
        run: &Run,
    ) -> Result<Option<Told>, String> {
        let Origin::Automation { .. } = agent.origin else {
            return Ok(None);
        };
        if agent.spec.surface != Surface::Chat {
            return Ok(None);
        }
        let own = self
            .db
            .query_row(
                "SELECT json_extract(r.request,'$.prompt'), f.input, json_extract(f.record,'$.trigger')
                 FROM agent_runs r JOIN automation_firings f ON f.run_id=r.id
                 WHERE r.id=?1 AND r.agent=?2",
                params![run.id.to_string(), agent.id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some((prompt, input, trigger)) = own else {
            return Ok(None);
        };
        // Those have their own ways of being told.
        let tells_itself = |trigger: &str| {
            decode::<Trigger>(trigger)
                .map(|trigger| trigger.answers_prompts() || trigger.stewards())
        };
        if tells_itself(&trigger)? {
            return Ok(None);
        }
        let Some(wanted) = instructions(&prompt, input.as_deref())
            .filter(|text| !text.is_empty() && !act_when_sent(agent.spec.provider, text))
        else {
            return Ok(None);
        };
        let mut earlier = self
            .db
            .prepare_cached(
                "SELECT json_extract(r.request,'$.prompt'), f.input,
                        json_extract(f.record,'$.trigger'),
                        json_extract(r.record,'$.started_ms') IS NOT NULL
                 FROM agent_runs r LEFT JOIN automation_firings f ON f.run_id=r.id
                 WHERE r.agent=?1 AND r.origin=?2 AND r.id<>?3
                 ORDER BY r.rowid DESC",
            )
            .map_err(|error| error.to_string())?;
        let mut rows = earlier
            .query(params![
                agent.id.to_string(),
                encode(&agent.origin)?,
                run.id.to_string()
            ])
            .map_err(|error| error.to_string())?;
        let mut told = Told {
            prompts: HashMap::new(),
            changed: false,
            input: input.clone(),
        };
        let mut last = None;
        while let Some(row) = rows.next().map_err(|error| error.to_string())? {
            let read = || -> rusqlite::Result<_> {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, bool>(3)?,
                ))
            };
            let (prompt, input, trigger, started) = read().map_err(|error| error.to_string())?;
            let holds = match trigger {
                None => Holds::Some,
                Some(trigger) if tells_itself(&trigger)? => return Ok(None),
                Some(_) => match instructions(&prompt, input.as_deref()) {
                    Some(text) if text == wanted => Holds::Same,
                    Some(_) => Holds::Others,
                    None => Holds::Some,
                },
            };
            if started {
                last.get_or_insert(holds);
            }
            told.prompts
                .entry(digest(&prompt))
                .and_modify(|known| {
                    if *known != holds {
                        *known = Holds::Some;
                    }
                })
                .or_insert(holds);
        }
        told.changed = last == Some(Holds::Others);
        Ok((!told.prompts.is_empty()).then_some(told))
    }
}
