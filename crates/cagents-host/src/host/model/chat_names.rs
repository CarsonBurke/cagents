//! What a session is called by the names saved around it: its pane's, its
//! channel's and its agent's. With its conversation's own title, these give
//! the one name every listing, message and notification uses; see
//! `workspace_model::ChatNames` for the order.
use super::{Registry, SCHEMA_VERSION, command_runs};
use crate::{
    agent_execution::{Origin, agent_label, console_agent},
    model::{TerminalId, TerminalSession},
    workspace_model::{
        ChatNames, UNNAMED_CONVERSATION, channel_title, image_placeholder_prompt, request_title,
    },
};
use rusqlite::{Connection, OptionalExtension, params};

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
            conversation: conversation
                .filter(|title| !title.is_empty())
                .or(self.learned.as_deref()),
        }
        .title()
        .map(str::to_owned)
    }
}

/// The name of the automation that started the agent `a`, as a column of a
/// query over agents.
pub(super) const AUTOMATION_NAME: &str = "(SELECT json_extract(d.summary, '$.name')
    FROM automations d WHERE d.id = json_extract(a.origin, '$.Automation.id'))";

/// What an agent is called from its own name, that of the `automation` that
/// started it and its first task. A permission request is what another chat
/// asked for, so the automation that answers it goes before it: a chat called
/// `rm -rf build` would read as the one that runs that.
pub(super) fn agent_title(
    name: Option<&str>,
    automation: Option<&str>,
    task: Option<&str>,
) -> String {
    let answers = || {
        automation.filter(|_| {
            task.and_then(crate::agent_execution::mailbox::permission_asked)
                .is_some()
        })
    };
    agent_label(name.or_else(answers).unwrap_or_default(), task)
}

/// What names the channel made for an agent of `origin` that begins with
/// `task`, as [`agent_title`] names its chat.
pub(super) fn channel_title_of_agent(
    db: &Connection,
    origin: &Origin,
    task: &str,
) -> Result<Option<String>, String> {
    let Origin::Automation { id } = origin else {
        return Ok(request_title(task));
    };
    if crate::agent_execution::mailbox::permission_asked(task).is_none() {
        return Ok(request_title(task));
    }
    let automation: Option<String> = db
        .prepare_cached("SELECT json_extract(summary, '$.name') FROM automations WHERE id = ?1")
        .map_err(|error| error.to_string())?
        .query_row([id.to_string()], |row| row.get(0))
        .optional()
        .map_err(|error| error.to_string())?;
    Ok(Some(agent_title(None, automation.as_deref(), Some(task))))
}

/// How much of an agent's first task is read to name it, which is what
/// `workspace_model::request_title` looks at.
const TASK_CHARS: usize = 32 * 1024;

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
                names.person = person;
                names.agent = agent;
                if source == Some(crate::model::ChannelTitleSource::Manual as i64) {
                    names.channel = title;
                } else if gave && source != Some(crate::model::ChannelTitleSource::Agent as i64) {
                    names.learned =
                        title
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
                        {AUTOMATION_NAME}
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
        names.started_as = started.and_then(|(name, task, command, automation)| {
            command
                .as_deref()
                .and_then(command_runs::run_title)
                .or_else(|| {
                    (name.is_some() || task.is_some()).then(|| {
                        agent_title(name.as_deref(), automation.as_deref(), task.as_deref())
                    })
                })
        });
        Ok(names)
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
