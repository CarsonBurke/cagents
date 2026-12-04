//! Acceptance for the Permission reviewer's turns. Its agent runs as the
//! built-in automation's, headless and without a firing, in a channel named
//! after it.

use rusqlite::{OptionalExtension, TransactionBehavior, params};
use std::path::{Path, PathBuf};

use super::Registry;
use crate::agent_execution::{AcceptanceError, Accepted, Origin, Submit};

impl Registry {
    /// Accepts one reviewer turn. A new reviewer agent's channel is named
    /// after the reviewer rather than its instructions.
    pub(crate) fn submit_permission_review(
        &mut self,
        request: &Submit,
        now_ms: u64,
    ) -> Result<Accepted, AcceptanceError> {
        let limits = self.concurrency();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let accepted = Self::submit_agent_in(
            &tx,
            &Origin::Automation {
                id: crate::permission_review::AUTOMATION_ID,
            },
            request,
            now_ms,
            limits,
        )?;
        if accepted.created
            && matches!(
                &request.destination,
                crate::agent_execution::Destination::New(spec) if spec.target.placement.is_none()
            )
            && let Some(channel) = accepted.agent.channel()
        {
            tx.execute(
                "UPDATE channels SET title = ?2, title_source = ?3
                 WHERE id = ?1 AND checkout IS NULL",
                params![
                    channel.to_string(),
                    crate::permission_review::NAME,
                    crate::model::ChannelTitleSource::Manual as i64,
                ],
            )
            .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(accepted)
    }

    /// The open project `directory` belongs to: the one whose repository
    /// holds it, or else the first project, since the reviewer only needs
    /// somewhere to run. `None` when no project is open.
    pub(crate) fn permission_review_project(
        &self,
        directory: &Path,
    ) -> Result<Option<PathBuf>, String> {
        let projects = self
            .db
            .prepare("SELECT repository FROM projects ORDER BY ordinal")
            .map_err(|error| error.to_string())?
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| error.to_string())?;
        let projects: Vec<PathBuf> = projects.into_iter().map(PathBuf::from).collect();
        Ok(projects
            .iter()
            .filter(|project| directory.starts_with(project))
            .max_by_key(|project| project.components().count())
            .or_else(|| projects.first())
            .cloned())
    }

    /// What `agent` was first asked to do: the task a session it runs was
    /// started with.
    pub(crate) fn first_agent_prompt(
        &self,
        agent: crate::model::AgentId,
    ) -> Result<Option<String>, String> {
        self.db
            .query_row(
                "SELECT json_extract(request, '$.prompt') FROM agent_runs
                 WHERE agent = ?1 ORDER BY rowid LIMIT 1",
                [agent.to_string()],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map(Option::flatten)
            .map_err(|error| error.to_string())
    }
}
