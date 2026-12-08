//! Acceptance for the Permission reviewer's turns. Its agent runs as the
//! built-in automation's, headless and without a firing, in a channel named
//! after it.

use rusqlite::{OptionalExtension, TransactionBehavior, params};
use std::path::{Path, PathBuf};

use super::{Registry, parse_channel_id, repository_key};
use crate::{
    agent_execution::{AcceptanceError, Accepted, Destination, Origin, Placement, Submit},
    model::ChannelId,
};

fn reviewer_origin() -> Origin {
    Origin::Automation {
        id: crate::permission_review::AUTOMATION_ID,
    }
}

/// The internal channel an earlier reviewer session ran in, in `repository`.
fn reviewer_channel_in(
    db: &rusqlite::Connection,
    repository: &Path,
) -> Result<Option<ChannelId>, String> {
    let repository = repository_key(repository)?;
    db.prepare_cached(
        "SELECT id FROM channels WHERE repository = ?1 AND internal = 1
         ORDER BY ordinal LIMIT 1",
    )
    .and_then(|mut statement| {
        statement
            .query_row([repository], |row| row.get::<_, String>(0))
            .optional()
    })
    .map_err(|error| error.to_string())?
    .map(|id| parse_channel_id(&id))
    .transpose()
}

/// Schema 51: adds the `internal` mark to channels and sets it on those the
/// reviewer's sessions have run in, read from every reviewer agent's own
/// record, whichever shape it was stored in. A channel the person has since
/// put panes in stays theirs.
pub(super) fn migrate_internal_channels(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    // A published step reads the records as they were stored at schema 50,
    // in SQL rather than through today's types, so a later change to an
    // agent's shape can't make it skip a channel: an agent placed in a
    // channel holds `"placement":{"Channel":id}`, or an older one the bare
    // id under `"channel"`.
    tx.execute(
        "ALTER TABLE channels ADD COLUMN internal INTEGER NOT NULL DEFAULT 0",
        [],
    )
    .and_then(|_| {
        tx.execute(
            "UPDATE channels SET internal = 1
             WHERE id IN (
                 SELECT CASE WHEN json_valid(record) THEN COALESCE(
                     json_extract(record, '$.placement.Channel'),
                     json_extract(record, '$.channel')) END
                 FROM agents
                 WHERE CASE WHEN json_valid(origin)
                     THEN json_extract(origin, '$.Automation.id') END = ?1)
             AND NOT EXISTS(
                 SELECT 1 FROM panes JOIN view_scopes ON view_scopes.id = panes.scope
                 WHERE view_scopes.channel = channels.id)",
            [crate::permission_review::AUTOMATION_ID.to_string()],
        )
    })
    .map(drop)
    .map_err(|error| error.to_string())
}

impl Registry {
    /// Accepts one reviewer turn. A new reviewer agent joins the channel an
    /// earlier one ran in, in the same project, so the reviewer keeps one
    /// channel there however often its session is replaced. The first is
    /// named after the reviewer rather than its instructions.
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
        let mut request = std::borrow::Cow::Borrowed(request);
        let mut fresh_channel = false;
        if let Destination::New(spec) = &request.destination
            && spec.target.placement.is_none()
        {
            match reviewer_channel_in(&tx, &spec.target.repository)? {
                Some(channel) => {
                    if let Destination::New(spec) = &mut request.to_mut().destination {
                        spec.target.placement = Some(Placement::Channel(channel));
                    }
                }
                None => fresh_channel = true,
            }
        }
        let accepted = Self::submit_agent_in(&tx, &reviewer_origin(), &request, now_ms, limits)?;
        if accepted.created
            && fresh_channel
            && let Some(channel) = accepted.agent.channel()
        {
            tx.execute(
                "UPDATE channels SET internal = 1 WHERE id = ?1",
                [channel.to_string()],
            )
            .map_err(|error| error.to_string())?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::Provider,
        agent_execution::{Spec, Surface, Target},
        model::ProjectKind,
        workspace_model::ModelEdit,
    };

    fn review(repository: &Path, key: &str) -> Submit {
        Submit {
            name: None,
            destination: Destination::New(Spec {
                provider: Provider::Codex,
                account: None,
                target: Target {
                    repository: repository.to_owned(),
                    directory: repository.to_owned(),
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: Some("never/read-only".into()),
                reasoning_effort: None,
            }),
            prompt: crate::permission_review::INSTRUCTIONS.into(),
            idempotency_key: key.into(),
        }
    }

    #[test]
    fn every_reviewer_session_in_a_project_runs_in_its_one_named_channel() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let directory = tempfile::tempdir_in(parent).unwrap();
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let projects: Vec<PathBuf> = ["one", "two"]
            .map(|name| directory.path().join(name))
            .into_iter()
            .collect();
        for repository in &projects {
            registry
                .apply(&ModelEdit::OpenProject {
                    repository: repository.clone(),
                    name: "Fixture".into(),
                    kind: ProjectKind::Folder,
                })
                .unwrap();
        }
        let internal = |registry: &Registry| -> Vec<ChannelId> {
            let (model, _) = registry.subscriber_snapshot().unwrap();
            model
                .channels
                .iter()
                .filter(|channel| channel.internal)
                .map(|channel| channel.id)
                .collect()
        };
        assert!(internal(&registry).is_empty());
        let first = registry
            .submit_permission_review(&review(&projects[0], "first"), 1)
            .unwrap();
        let channel = first.agent.channel().unwrap();
        let second = registry
            .submit_permission_review(&review(&projects[0], "second"), 2)
            .unwrap();
        assert_ne!(first.agent.id, second.agent.id);
        assert_eq!(second.agent.channel(), Some(channel), "reused");
        let elsewhere = registry
            .submit_permission_review(&review(&projects[1], "third"), 3)
            .unwrap()
            .agent
            .channel()
            .unwrap();
        assert_ne!(elsewhere, channel, "one per project");
        assert_eq!(internal(&registry), vec![channel, elsewhere]);
        for id in [channel, elsewhere] {
            let row = registry.channel(id).unwrap().unwrap();
            assert_eq!(row.title, crate::permission_review::NAME);
            assert!(row.internal, "a single row is marked as the snapshot is");
        }
        // A person's own agent is not the reviewer's, and its channel isn't
        // left out.
        let mut own = review(&projects[0], "own");
        own.prompt = "Fix the tests".into();
        let own = registry.submit_agent(&Origin::User, &own, 4).unwrap();
        let own = own.agent.channel().unwrap();
        assert!(!registry.channel(own).unwrap().unwrap().internal);
        assert_eq!(internal(&registry).len(), 2);
    }

    /// Schema 51 marks the channels earlier reviewer sessions ran in, from
    /// records in either placement shape, but leaves one the person has put
    /// panes in, and every other channel, theirs.
    #[test]
    fn the_migration_marks_the_reviewers_earlier_channels() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let directory = tempfile::tempdir_in(parent).unwrap();
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let projects: Vec<PathBuf> = ["one", "two", "three"]
            .map(|name| directory.path().join(name))
            .into_iter()
            .collect();
        for repository in &projects {
            registry
                .apply(&ModelEdit::OpenProject {
                    repository: repository.clone(),
                    name: "Fixture".into(),
                    kind: ProjectKind::Folder,
                })
                .unwrap();
        }
        let [current, legacy, worked_in] = [0, 1, 2].map(|at| {
            registry
                .submit_permission_review(&review(&projects[at], &at.to_string()), 1)
                .unwrap()
                .agent
        });
        let mut own = review(&projects[0], "own");
        own.prompt = "Fix the tests".into();
        let own = registry
            .submit_agent(&Origin::User, &own, 2)
            .unwrap()
            .agent
            .channel()
            .unwrap();
        // The legacy agent was stored with the bare channel it ran in.
        let mut record: serde_json::Value = serde_json::from_str(
            &registry
                .db
                .query_row(
                    "SELECT record FROM agents WHERE id = ?1",
                    [legacy.id.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .unwrap(),
        )
        .unwrap();
        let object = record.as_object_mut().unwrap();
        object.remove("placement").unwrap();
        object.insert(
            "channel".into(),
            legacy.channel().unwrap().to_string().into(),
        );
        let worked_in = worked_in.channel().unwrap();
        registry
            .db
            .execute(
                "UPDATE agents SET record = ?2 WHERE id = ?1",
                params![legacy.id.to_string(), record.to_string()],
            )
            .unwrap();
        registry
            .db
            .execute_batch(&format!(
                "INSERT OR IGNORE INTO view_scopes(channel, revision) VALUES('{worked_in}', 0);
                 INSERT INTO panes(id, scope, position, title, width_fraction,
                     pending_terminal_start, kind, resource, descriptor_format, descriptor)
                 SELECT 'pane', id, 0, 'Shell', 1.0, 0, 'terminal', '{}', 1, '{{}}'
                 FROM view_scopes WHERE channel = '{worked_in}';",
                uuid::Uuid::new_v4()
            ))
            .unwrap();
        registry
            .db
            .execute_batch("ALTER TABLE channels DROP COLUMN internal;")
            .unwrap();
        let tx = registry.db.transaction().unwrap();
        migrate_internal_channels(&tx).unwrap();
        tx.commit().unwrap();
        let internal = |id| registry.channel(id).unwrap().unwrap().internal;
        assert!(internal(current.channel().unwrap()));
        assert!(internal(legacy.channel().unwrap()), "a legacy record");
        assert!(!internal(worked_in), "the person's panes keep it theirs");
        assert!(!internal(own));
    }
}
