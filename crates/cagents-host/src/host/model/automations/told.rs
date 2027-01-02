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
    prompt_data,
};

/// The most earlier runs that are looked at. Their prompts are only needed to
/// tell other instructions apart, and the last ones matter most.
const LATEST_RUNS: usize = 100;

/// What a message that an automation's chat was sent holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::host) enum Holds {
    /// The instructions that the next run has.
    Same,
    Others,
}

/// What a run finds in the chat it goes on in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host) struct Told {
    /// The instructions of the run, which name the images in them.
    wanted: String,
    /// By the digest of each of the latest runs' prompts.
    prompts: HashMap<blake3::Hash, Holds>,
    /// Whether a run that its provider began had other instructions, and none
    /// with these has succeeded since. The conversation may not show it: a
    /// provider can save a message in other words than it was sent.
    pub changed: bool,
    /// What came with the run's trigger.
    pub input: Option<String>,
}

impl Told {
    /// What `prompt`, a message of the conversation, holds if it is a run's.
    pub fn holds(&self, prompt: &str) -> Option<Holds> {
        (self.prompts.get(&digest(prompt)).copied())
            .or_else(|| reads_as(prompt, &self.wanted).then_some(Holds::Same))
    }

    #[cfg(test)]
    pub fn fixture(wanted: &str, prompts: &[(&str, Holds)]) -> Self {
        Self {
            wanted: wanted.into(),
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
    blake3::hash(prompt.trim().as_bytes())
}

/// The automation's own part of `prompt`, which `input` follows if its trigger
/// brought any. `None` if it was put together in another way.
fn instructions<'a>(prompt: &'a str, input: Option<&str>) -> Option<&'a str> {
    match input {
        Some(input) => prompt.strip_suffix(input)?.strip_suffix("\n\n"),
        None => Some(prompt),
    }
    .map(str::trim)
}

/// The images a run was given, from its request's attachments.
fn images(attachments: Option<&str>) -> Result<Vec<uuid::Uuid>, String> {
    let attachments: Vec<crate::chat::Attachment> =
        attachments.map_or_else(|| Ok(Vec::new()), decode)?;
    Ok(attachments
        .into_iter()
        .filter_map(|attachment| Some(attachment.reference?.id))
        .collect())
}

/// Whether `prompt` is the instructions `wanted`, by itself or with what came
/// with a trigger: a paragraph of cagents' that says what it is, and the data.
fn reads_as(prompt: &str, wanted: &str) -> bool {
    let prompt = prompt.trim();
    prompt == wanted
        || prompt_data::instructions(prompt)
            .and_then(|told| told.rsplit_once("\n\n"))
            .is_some_and(|(told, _)| told.trim() == wanted)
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
                "SELECT json_extract(r.request,'$.prompt'), f.input,
                        json_extract(f.record,'$.trigger'),
                        json_extract(r.request,'$.attachments')
                 FROM agent_runs r JOIN automation_firings f ON f.run_id=r.id
                 WHERE r.id=?1 AND r.agent=?2",
                params![run.id.to_string(), agent.id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some((prompt, input, trigger, attachments)) = own else {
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
        let wanted_images = images(attachments.as_deref())?;
        let mut earlier = self
            .db
            .prepare_cached(
                "SELECT json_extract(r.request,'$.prompt'), f.input,
                        json_extract(f.record,'$.trigger'),
                        json_extract(r.record,'$.started_ms') IS NOT NULL,
                        r.state='succeeded',
                        json_extract(r.request,'$.attachments')
                 FROM agent_runs r LEFT JOIN automation_firings f ON f.run_id=r.id
                 WHERE r.agent=?1 AND r.origin=?2 AND r.id<>?3
                 ORDER BY r.rowid DESC LIMIT ?4",
            )
            .map_err(|error| error.to_string())?;
        let mut rows = earlier
            .query(params![
                agent.id.to_string(),
                encode(&agent.origin)?,
                run.id.to_string(),
                LATEST_RUNS
            ])
            .map_err(|error| error.to_string())?;
        let mut told = Told {
            wanted: wanted.to_owned(),
            prompts: HashMap::new(),
            changed: false,
            input: input.clone(),
        };
        let mut settled = false;
        while let Some(row) = rows.next().map_err(|error| error.to_string())? {
            let read = || -> rusqlite::Result<_> {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, bool>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            };
            let (prompt, input, trigger, started, succeeded, attachments) =
                read().map_err(|error| error.to_string())?;
            let same = match trigger {
                // What came with a trigger that is forgotten is told from the
                // instructions by how it reads.
                None => reads_as(&prompt, wanted),
                Some(trigger) if tells_itself(&trigger)? => return Ok(None),
                Some(_) => instructions(&prompt, input.as_deref()) == Some(wanted),
            };
            // An older version sent the words alone.
            let same = same && images(attachments.as_deref())? == wanted_images;
            let holds = if same { Holds::Same } else { Holds::Others };
            if started && !settled {
                told.changed = !same;
                settled = !same || succeeded;
            }
            // Two runs can be sent the same words for other instructions.
            let known = told.prompts.entry(digest(&prompt)).or_insert(holds);
            if !same {
                *known = holds;
            }
        }
        Ok((!told.prompts.is_empty()).then_some(told))
    }
}
