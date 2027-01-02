//! What a session is called by the names saved around it: its pane's, its
//! channel's and its agent's. With its conversation's own title, these give
//! the one name every listing, message and notification uses; see
//! `workspace_model::ChatNames` for the order.
use super::{Registry, SCHEMA_VERSION, command_runs};
use crate::{
    agent_execution::{agent_label, agent_title, console_agent, mailbox::opens_with_heading},
    model::{TerminalId, TerminalSession},
    workspace_model::{
        ChatNames, UNNAMED_CONVERSATION, channel_title, image_placeholder_prompt, names_nothing,
        request_title,
    },
};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;

/// The names saved around one session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::host) struct SavedNames {
    person: Option<String>,
    agent: Option<String>,
    channel: Option<String>,
    started_as: Option<String>,
    /// The name its agent was given.
    agent_name: Option<String>,
    /// Whether its conversation's title takes the place of `started_as`. A
    /// bot's chat is told from others by its bot, and an agent's terminal is
    /// called by its label in the window too.
    takes_title: bool,
    /// The title the channel took from its first chat, which is this one. A
    /// chat that has not begun gave it none: an earlier one did. Nor may one
    /// right of a terminal's agent have, which names the channel first.
    learned: Option<String>,
}

impl SavedNames {
    /// The session's name, given what its conversation is titled.
    pub(in crate::host) fn name(&self, conversation: Option<&str>) -> Option<String> {
        let titled = conversation.filter(|title| self.takes_title && !opens_with_heading(title));
        let started_as = self
            .started_as
            .as_deref()
            .map(|label| agent_title(self.agent_name.as_deref(), label, titled));
        ChatNames {
            person: self.person.as_deref(),
            agent: self.agent.as_deref(),
            channel: self.channel.as_deref(),
            started_as: started_as.as_deref(),
            conversation: [conversation, self.learned.as_deref()]
                .into_iter()
                .flatten()
                .find(|title| !title.is_empty() && !opens_with_heading(title)),
        }
        .title()
        .map(str::to_owned)
    }

    /// Takes the channel's `title` as a person's name for this chat, or as what
    /// the channel learned from it where it `gave` the title.
    fn take_channel(&mut self, title: Option<String>, source: Option<i64>, gave: bool) {
        use crate::model::ChannelTitleSource::{Agent, Manual, Prompt};
        if source == Some(Manual as i64) {
            self.channel = title;
        } else if gave && source != Some(Agent as i64) {
            self.learned = title.filter(|title| title != UNNAMED_CONVERSATION);
            if source == Some(Prompt as i64)
                && let Some(title) = &mut self.learned
            {
                // As the channel's own title is read.
                crate::workspace_model::tidy_channel_title(title, Prompt);
            }
        }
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

impl Registry {
    /// The names saved around `session`: those of the one pane that shows it,
    /// and the agent it runs for.
    pub(in crate::host) fn saved_names(&self, session: TerminalId) -> Result<SavedNames, String> {
        let mut names = self.saved_names_batch(&[session])?;
        Ok(names.remove(&session).unwrap_or_default())
    }

    /// [`Self::saved_names`] of each of `sessions`, read together.
    pub(in crate::host) fn saved_names_batch(
        &self,
        sessions: &[TerminalId],
    ) -> Result<HashMap<TerminalId, SavedNames>, String> {
        let error = |error: rusqlite::Error| error.to_string();
        let mut names: HashMap<TerminalId, SavedNames> = sessions
            .iter()
            .map(|session| (*session, SavedNames::default()))
            .collect();
        if names.is_empty() {
            return Ok(names);
        }

        let mut shown_in: HashMap<String, Vec<TerminalId>> = HashMap::new();
        for (session, placement) in self.chat_placements_batch(sessions)? {
            if let (1, Some(pane)) = (placement.panes.len(), placement.panes.first()) {
                shown_in.entry(pane.to_string()).or_default().push(session);
            }
        }
        let mut shown_as_chat = HashMap::new();
        if !shown_in.is_empty() {
            // A chat is a channel's first when no other precedes it, which is
            // the one whose conversation names the channel.
            let mut panes = self
                .db
                .prepare_cached(
                    "SELECT p.id, p.user_title, p.agent_title, c.title, c.title_source,
                            p.provider_session IS NOT NULL AND NOT EXISTS (
                                SELECT 1 FROM panes earlier
                                 WHERE earlier.scope = p.scope AND earlier.kind = 'terminal'
                                   AND (json_extract(earlier.descriptor, '$.resume_hint') IS NOT NULL
                                        OR (json_array_length(earlier.descriptor, '$.launch.arguments') = 3
                                            AND json_extract(earlier.descriptor, '$.launch.arguments[0]') = 'agent'
                                            AND json_extract(earlier.descriptor, '$.launch.arguments[1]') = 'console'))
                                   AND (earlier.position, earlier.id) < (p.position, p.id)),
                            p.kind = 'chat'
                       FROM panes p
                       JOIN view_scopes s ON s.id = p.scope
                       LEFT JOIN channels c ON c.id = s.channel AND c.title <> ''
                        AND p.kind = 'chat'
                        AND NOT EXISTS (
                            SELECT 1 FROM panes earlier
                             WHERE earlier.scope = p.scope AND earlier.kind = 'chat'
                               AND (earlier.position, earlier.id) < (p.position, p.id))
                      WHERE p.id IN (SELECT value FROM json_each(?1))",
                )
                .map_err(error)?;
            let ids = serde_json::to_string(&shown_in.keys().collect::<Vec<_>>())
                .map_err(|error| error.to_string())?;
            let mut rows = panes.query([ids]).map_err(error)?;
            while let Some(row) = rows.next().map_err(error)? {
                let pane: String = row.get(0).map_err(error)?;
                let mut saved = SavedNames {
                    person: row.get(1).map_err(error)?,
                    agent: row.get(2).map_err(error)?,
                    ..Default::default()
                };
                saved.take_channel(
                    row.get(3).map_err(error)?,
                    row.get(4).map_err(error)?,
                    row.get(5).map_err(error)?,
                );
                let chat: bool = row.get(6).map_err(error)?;
                for session in shown_in.get(&pane).into_iter().flatten() {
                    shown_as_chat.insert(*session, chat);
                    names.insert(*session, saved.clone());
                }
            }
        }

        // The task is what `agent_execution::Submit::subject` says, unless a
        // saved command started the agent.
        let mut agents = self
            .db
            .prepare_cached(&format!(
                "SELECT a.session_id,
                        json_extract(a.record, '$.name'),
                        substr(coalesce(
                            nullif(trim(json_extract(
                                r.request, '$.destination.Saved[1].title')), ''),
                            json_extract(r.request, '$.prompt')), 1, ?2),
                        {title},
                        json_extract(a.record, '$.origin.Automation.id'),
                        json_extract(a.record, '$.session.Chat') IS NOT NULL,
                        json_extract(a.record, '$.console') IS NULL
                   FROM live_agents a
                   LEFT JOIN agent_runs r ON r.rowid = (
                        SELECT first.rowid FROM agent_runs first
                         WHERE first.agent = a.id ORDER BY first.rowid LIMIT 1)
                  WHERE a.session_id IN (SELECT value FROM json_each(?1))",
                title = command_runs::run_title_column(SCHEMA_VERSION),
            ))
            .map_err(error)?;
        let ids = serde_json::to_string(
            &names
                .keys()
                .map(|session| session.to_string())
                .collect::<Vec<_>>(),
        )
        .map_err(|error| error.to_string())?;
        let mut rows = agents
            .query(params![ids, TASK_CHARS as i64])
            .map_err(error)?;
        while let Some(row) = rows.next().map_err(error)? {
            let session: String = row.get(0).map_err(error)?;
            let Ok(session) = session.parse::<TerminalId>() else {
                continue;
            };
            let Some(saved) = names.get_mut(&session) else {
                continue;
            };
            let name: Option<String> = row.get(1).map_err(error)?;
            let task: Option<String> = row.get(2).map_err(error)?;
            let command: Option<String> = row.get(3).map_err(error)?;
            let bot: Option<String> = row.get(4).map_err(error)?;
            let has_chat: bool = row.get(5).map_err(error)?;
            let has_no_console: bool = row.get(6).map_err(error)?;
            // An agent can have both a chat and a terminal: the pane says which
            // one is shown, and without one pane, having a terminal does.
            saved.takes_title = bot.is_none()
                && has_chat
                && shown_as_chat
                    .get(&session)
                    .copied()
                    .unwrap_or(has_no_console);
            let label = || agent_label(name.as_deref().unwrap_or_default(), task.as_deref());
            saved.started_as = match command.as_deref().and_then(command_runs::run_title) {
                Some(command) => Some(command),
                None => bot
                    .and_then(|bot| uuid::Uuid::parse_str(&bot).ok())
                    .map(|bot| {
                        let name = name.as_deref().unwrap_or_default();
                        bot_named(&self.db, bot, name, task.as_deref())
                    })
                    .transpose()
                    .map_err(error)?
                    .flatten()
                    .or_else(|| (name.is_some() || task.is_some()).then(label)),
            };
            saved.agent_name = name;
        }
        Ok(names)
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
