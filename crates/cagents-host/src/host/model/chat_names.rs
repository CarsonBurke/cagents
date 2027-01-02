//! What a session is called by the names saved around it: its pane's, its
//! channel's and its agent's. With its conversation's own title, these give
//! the one name every listing, message and notification uses; see
//! `workspace_model::ChatNames` for the order.
use super::{Registry, SCHEMA_VERSION, command_runs};
use crate::{
    agent_execution::{agent_label, console_agent, mailbox::opens_with_heading},
    model::{CardId, TerminalId, TerminalSession},
    workspace_model::{
        ChatNames, UNNAMED_CONVERSATION, channel_title, image_placeholder_prompt, names_nothing,
        request_title,
    },
};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use std::collections::{HashMap, HashSet};

/// The names saved around one session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::host) struct SavedNames {
    person: Option<String>,
    agent: Option<String>,
    channel: Option<String>,
    started_as: Option<String>,
    /// The title the channel took from its first chat, which is this one. A
    /// chat that has not begun gave it none: an earlier one did. Nor may one
    /// right of a terminal's agent have, which names the channel first.
    learned: Option<String>,
}

impl SavedNames {
    /// The session's name, given what its conversation is titled.
    pub(in crate::host) fn name(&self, conversation: Option<&str>) -> Option<String> {
        ChatNames {
            person: self.person.as_deref(),
            agent: self.agent.as_deref(),
            channel: self.channel.as_deref(),
            started_as: self.started_as.as_deref(),
            conversation: [conversation, self.learned.as_deref()]
                .into_iter()
                .flatten()
                .find(|title| !title.is_empty() && !opens_with_heading(title)),
        }
        .title()
        .map(str::to_owned)
    }
}

/// How much of an agent's first task is read to name it, which is what
/// `workspace_model::request_title` looks at.
const TASK_CHARS: usize = 32 * 1024;

/// Whether neither a bot's agent's own `name` nor its `task` says what to call
/// it, so that it is called as its bot is.
fn goes_by_its_bot(name: &str, task: Option<&str>) -> bool {
    let says = |task| request_title(task).is_some_and(|title| !names_nothing(&title));
    name.trim().is_empty() && !task.is_some_and(says)
}

/// What the agent of the bot `id` is called where neither its own `name` nor
/// its `task` says: as its bot is.
pub(super) fn bot_named(
    db: &Connection,
    id: uuid::Uuid,
    name: &str,
    task: Option<&str>,
) -> rusqlite::Result<Option<String>> {
    if !goes_by_its_bot(name, task) {
        return Ok(None);
    }
    let name = db
        .prepare_cached(
            "SELECT json_extract(record, '$.definition.name') FROM automations
              WHERE id = ?1 AND json_valid(record)",
        )?
        .query_row([id.to_string()], |row| row.get::<_, Option<String>>(0))
        .optional()?;
    Ok(name.flatten().as_deref().and_then(channel_title))
}

fn apply_pane_row(
    names: &mut SavedNames,
    person: Option<String>,
    agent: Option<String>,
    title: Option<String>,
    source: Option<i64>,
    gave: bool,
) {
    names.person = person;
    names.agent = agent;
    if source == Some(crate::model::ChannelTitleSource::Manual as i64) {
        names.channel = title;
    } else if gave && source != Some(crate::model::ChannelTitleSource::Agent as i64) {
        names.learned = title
            .filter(|title| title != UNNAMED_CONVERSATION)
            .map(|mut title| {
                // As the channel's own title is read.
                if source == Some(crate::model::ChannelTitleSource::Prompt as i64) {
                    crate::workspace_model::tidy_channel_title(
                        &mut title,
                        crate::model::ChannelTitleSource::Prompt,
                    );
                }
                title
            });
    }
}

fn resolve_started_as(
    name: Option<String>,
    task: Option<String>,
    command: Option<String>,
    bot: Option<String>,
) -> Option<String> {
    command
        .as_deref()
        .and_then(command_runs::run_title)
        .or(bot)
        .or_else(|| {
            (name.is_some() || task.is_some())
                .then(|| agent_label(name.as_deref().unwrap_or_default(), task.as_deref()))
        })
}

impl Registry {
    /// The names saved around `session`: those of the one pane that shows it,
    /// and the agent it runs for.
    pub(in crate::host) fn saved_names(&self, session: TerminalId) -> Result<SavedNames, String> {
        let error = |error: rusqlite::Error| error.to_string();
        let mut names = SavedNames::default();
        let placement = self.chat_placement(session)?;
        if placement.panes.len() == 1
            && let Some(pane) = placement.panes.first()
        {
            // A chat is a channel's first when no other precedes it, which is
            // the one whose conversation names the channel.
            let row = self
                .db
                .prepare_cached(
                    "SELECT p.user_title, p.agent_title, c.title, c.title_source,
                            p.provider_session IS NOT NULL AND NOT EXISTS (
                                SELECT 1 FROM panes earlier
                                 WHERE earlier.scope = p.scope AND earlier.kind = 'terminal'
                                   AND (json_extract(earlier.descriptor, '$.resume_hint') IS NOT NULL
                                        OR (json_array_length(earlier.descriptor, '$.launch.arguments') = 3
                                            AND json_extract(earlier.descriptor, '$.launch.arguments[0]') = 'agent'
                                            AND json_extract(earlier.descriptor, '$.launch.arguments[1]') = 'console'))
                                   AND (earlier.position, earlier.id) < (p.position, p.id))
                       FROM panes p
                       JOIN view_scopes s ON s.id = p.scope
                       LEFT JOIN channels c ON c.id = s.channel AND c.title <> ''
                        AND p.kind = 'chat'
                        AND NOT EXISTS (
                            SELECT 1 FROM panes earlier
                             WHERE earlier.scope = p.scope AND earlier.kind = 'chat'
                               AND (earlier.position, earlier.id) < (p.position, p.id))
                      WHERE p.id = ?1",
                )
                .map_err(error)?
                .query_row([pane.to_string()], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                        row.get::<_, bool>(4)?,
                    ))
                })
                .optional()
                .map_err(error)?;
            if let Some((person, agent, title, source, gave)) = row {
                apply_pane_row(&mut names, person, agent, title, source, gave);
            }
        }
        // The task is what `agent_execution::Submit::subject` says, unless a
        // saved command started the agent.
        let started = self
            .db
            .prepare_cached(&format!(
                "SELECT json_extract(a.record, '$.name'),
                        substr(coalesce(
                            nullif(trim(json_extract(
                                r.request, '$.destination.Saved[1].title')), ''),
                            json_extract(r.request, '$.prompt')), 1, ?2),
                        {title},
                        json_extract(a.record, '$.origin.Automation.id')
                   FROM live_agents a
                   LEFT JOIN agent_runs r ON r.rowid = (
                        SELECT first.rowid FROM agent_runs first
                         WHERE first.agent = a.id ORDER BY first.rowid LIMIT 1)
                  WHERE a.session_id = ?1",
                title = command_runs::run_title_column(SCHEMA_VERSION),
            ))
            .map_err(error)?
            .query_row(params![session.to_string(), TASK_CHARS as i64], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .optional()
            .map_err(error)?;
        let bot = match &started {
            Some((name, task, _, Some(bot))) => match uuid::Uuid::parse_str(bot) {
                Ok(bot) => bot_named(
                    &self.db,
                    bot,
                    name.as_deref().unwrap_or_default(),
                    task.as_deref(),
                )
                .map_err(error)?,
                Err(_) => None,
            },
            _ => None,
        };
        names.started_as = started
            .and_then(|(name, task, command, _)| resolve_started_as(name, task, command, bot));
        Ok(names)
    }

    /// Batched version of [`Self::saved_names`] for many live sessions at once,
    /// avoiding N+1 SQLite queries under the registry lock during Work board
    /// assembly.
    pub(in crate::host) fn saved_names_batch(
        &self,
        sessions: &[TerminalId],
    ) -> Result<HashMap<TerminalId, SavedNames>, String> {
        let error = |error: rusqlite::Error| error.to_string();
        if sessions.is_empty() {
            return Ok(HashMap::new());
        }
        let mut unique = Vec::with_capacity(sessions.len());
        let mut seen = HashSet::with_capacity(sessions.len());
        for &session in sessions {
            if seen.insert(session) {
                unique.push(session);
            }
        }
        let mut result: HashMap<TerminalId, SavedNames> = unique
            .iter()
            .map(|&session| (session, SavedNames::default()))
            .collect();

        // 1. Batch pane placements, then batch pane/channel metadata for
        // sessions shown in exactly one pane.
        let placements = self.chat_placements_batch(&unique)?;
        let mut pane_to_sessions: HashMap<CardId, Vec<TerminalId>> = HashMap::new();
        for (&session, placement) in &placements {
            if placement.panes.len() == 1
                && let Some(&pane) = placement.panes.first()
            {
                pane_to_sessions.entry(pane).or_default().push(session);
            }
        }
        let pane_ids: Vec<CardId> = pane_to_sessions.keys().copied().collect();
        for chunk in pane_ids.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT p.id, p.user_title, p.agent_title, c.title, c.title_source,
                        p.provider_session IS NOT NULL AND NOT EXISTS (
                            SELECT 1 FROM panes earlier
                             WHERE earlier.scope = p.scope AND earlier.kind = 'terminal'
                               AND (json_extract(earlier.descriptor, '$.resume_hint') IS NOT NULL
                                    OR (json_array_length(earlier.descriptor, '$.launch.arguments') = 3
                                        AND json_extract(earlier.descriptor, '$.launch.arguments[0]') = 'agent'
                                        AND json_extract(earlier.descriptor, '$.launch.arguments[1]') = 'console'))
                               AND (earlier.position, earlier.id) < (p.position, p.id))
                   FROM panes p
                   JOIN view_scopes s ON s.id = p.scope
                   LEFT JOIN channels c ON c.id = s.channel AND c.title <> ''
                    AND p.kind = 'chat'
                    AND NOT EXISTS (
                        SELECT 1 FROM panes earlier
                         WHERE earlier.scope = p.scope AND earlier.kind = 'chat'
                           AND (earlier.position, earlier.id) < (p.position, p.id))
                  WHERE p.id IN ({placeholders})"
            );
            let id_strings: Vec<String> = chunk.iter().map(ToString::to_string).collect();
            let mut statement = self.db.prepare(&sql).map_err(error)?;
            let rows = statement
                .query_map(params_from_iter(id_strings.iter()), |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<i64>>(4)?,
                        row.get::<_, bool>(5)?,
                    ))
                })
                .map_err(error)?;
            for row in rows {
                let (pane_str, person, agent, title, source, gave) = row.map_err(error)?;
                let Ok(pane_id) = pane_str.parse::<CardId>() else {
                    continue;
                };
                if let Some(target_sessions) = pane_to_sessions.get(&pane_id) {
                    for &session in target_sessions {
                        if let Some(names) = result.get_mut(&session) {
                            apply_pane_row(
                                names,
                                person.clone(),
                                agent.clone(),
                                title.clone(),
                                source,
                                gave,
                            );
                        }
                    }
                }
            }
        }

        // 2. Batch `live_agents` + first `agent_runs` across all sessions.
        type StartedRow = (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<uuid::Uuid>,
        );
        let mut started_map: HashMap<TerminalId, StartedRow> = HashMap::new();
        let mut bots_needed: HashSet<uuid::Uuid> = HashSet::new();
        let title_col = command_runs::run_title_column(SCHEMA_VERSION);
        for chunk in unique.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT a.session_id,
                        json_extract(a.record, '$.name'),
                        substr(coalesce(
                            nullif(trim(json_extract(
                                r.request, '$.destination.Saved[1].title')), ''),
                            json_extract(r.request, '$.prompt')), 1, ?),
                        {title_col},
                        json_extract(a.record, '$.origin.Automation.id')
                   FROM live_agents a
                   LEFT JOIN agent_runs r ON r.rowid = (
                        SELECT first.rowid FROM agent_runs first
                         WHERE first.agent = a.id ORDER BY first.rowid LIMIT 1)
                  WHERE a.session_id IN ({placeholders})"
            );
            let mut bound = Vec::with_capacity(chunk.len() + 1);
            bound.push(rusqlite::types::Value::Integer(TASK_CHARS as i64));
            for session in chunk {
                bound.push(rusqlite::types::Value::Text(session.to_string()));
            }
            let mut statement = self.db.prepare(&sql).map_err(error)?;
            let rows = statement
                .query_map(params_from_iter(bound), |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                })
                .map_err(error)?;
            for row in rows {
                let (session_str, name, task, command, bot_str) = row.map_err(error)?;
                let Ok(session_id) = session_str.parse::<TerminalId>() else {
                    continue;
                };
                if started_map.contains_key(&session_id) {
                    continue;
                }
                let bot_uuid = bot_str
                    .as_deref()
                    .and_then(|bot| uuid::Uuid::parse_str(bot).ok())
                    .filter(|_| {
                        goes_by_its_bot(name.as_deref().unwrap_or_default(), task.as_deref())
                    });
                if let Some(bot_id) = bot_uuid {
                    bots_needed.insert(bot_id);
                }
                started_map.insert(session_id, (name, task, command, bot_uuid));
            }
        }

        // 3. Batch-lookup automation bot names when needed.
        let mut bot_names: HashMap<uuid::Uuid, String> = HashMap::new();
        if !bots_needed.is_empty() {
            let bot_ids: Vec<uuid::Uuid> = bots_needed.into_iter().collect();
            for chunk in bot_ids.chunks(500) {
                let placeholders = vec!["?"; chunk.len()].join(",");
                let sql = format!(
                    "SELECT id, json_extract(record, '$.definition.name')
                       FROM automations
                      WHERE id IN ({placeholders}) AND json_valid(record)"
                );
                let id_strings: Vec<String> = chunk.iter().map(ToString::to_string).collect();
                let mut statement = self.db.prepare(&sql).map_err(error)?;
                let rows = statement
                    .query_map(params_from_iter(id_strings.iter()), |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                    })
                    .map_err(error)?;
                for row in rows {
                    let (id_str, raw_name) = row.map_err(error)?;
                    if let Ok(bot_id) = uuid::Uuid::parse_str(&id_str)
                        && let Some(title) = raw_name.as_deref().and_then(channel_title)
                    {
                        bot_names.insert(bot_id, title);
                    }
                }
            }
        }

        for (session_id, (name, task, command, bot_uuid)) in started_map {
            let bot = bot_uuid.and_then(|id| bot_names.get(&id).cloned());
            if let Some(names) = result.get_mut(&session_id) {
                names.started_as = resolve_started_as(name, task, command, bot);
            }
        }

        Ok(result)
    }

    /// Whether `session` goes by a name that no title of its conversation
    /// would take the place of: one somebody gave it, or that of the bot or
    /// the saved command it was started by. An agent's name doesn't say what
    /// that agent is about, so its chat is titled as any other.
    pub(in crate::host) fn has_given_name(&self, session: TerminalId) -> Result<bool, String> {
        let names = self.saved_names(session)?;
        if [names.person, names.agent, names.channel]
            .iter()
            .flatten()
            .any(|name| !name.trim().is_empty())
        {
            return Ok(true);
        }
        // An agent gets its session only once it has started.
        let started_as = self
            .db
            .prepare_cached(
                "SELECT json_extract(a.record, '$.origin.Automation.id') IS NOT NULL
                        OR EXISTS(SELECT 1 FROM agent_runs r JOIN command_runs c ON c.run = r.id
                                   WHERE r.agent = a.id)
                   FROM live_agents a
                  WHERE a.session_id = ?1
                     OR a.id = (SELECT agent FROM agent_launches WHERE session_id = ?1)",
            )
            .and_then(|mut read| {
                read.query_row([session.to_string()], |row| row.get(0))
                    .optional()
            })
            .map_err(|error| error.to_string())?;
        Ok(started_as.unwrap_or(false))
    }

    /// The channel name of an open console agent from its accepted record and
    /// first task, used before its paired conversation reports one of its own.
    pub(in crate::host) fn console_agent_title(
        &self,
        session: &TerminalSession,
    ) -> Result<Option<String>, String> {
        console_agent_title(&self.db, session)
    }
}

/// The channel name of an open console agent from its accepted record and
/// first task, used before its paired conversation reports one of its own.
pub(in crate::host) fn console_agent_title(
    db: &Connection,
    session: &TerminalSession,
) -> Result<Option<String>, String> {
    let Some(agent_id) = console_agent(&session.launch) else {
        return Ok(None);
    };
    let row = db
        .prepare_cached(
            "SELECT json_extract(a.record, '$.name'),
                    (SELECT substr(coalesce(
                                nullif(trim(json_extract(
                                    r.request, '$.destination.Saved[1].title')), ''),
                                json_extract(r.request, '$.prompt')), 1, ?3)
                       FROM agent_runs r WHERE r.agent = a.id ORDER BY r.rowid LIMIT 1)
               FROM live_agents a WHERE a.id = ?1 AND a.session_id = ?2",
        )
        .map_err(|error| error.to_string())?
        .query_row(
            params![
                agent_id.to_string(),
                session.id.to_string(),
                TASK_CHARS as i64
            ],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let Some((name, task)) = row else {
        return Ok(None);
    };
    Ok(task
        .as_deref()
        .and_then(request_title)
        .filter(|title| !image_placeholder_prompt(title))
        .or_else(|| name.as_deref().and_then(channel_title)))
}
