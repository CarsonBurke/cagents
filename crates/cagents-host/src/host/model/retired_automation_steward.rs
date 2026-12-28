//! Automations that stewarded queued candidates, which nothing could turn on
//! outside of tests, retained only for store conversion. The running daemon
//! neither reads nor maintains what schema 65 added.

use rusqlite::Transaction;

/// Schema 65 added the checkout a firing ran in and the receipts of the
/// attempts whose firings left the history. Schema 67 drops both with the
/// feature, so going back from it adds them again, empty.
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "ALTER TABLE automation_firings ADD COLUMN target_override TEXT;
         CREATE TABLE automation_steward_receipts (
             automation TEXT NOT NULL REFERENCES automations(id),
             attempt TEXT NOT NULL,
             revision INTEGER NOT NULL,
             firing TEXT NOT NULL,
             state TEXT NOT NULL,
             agent TEXT,
             run TEXT,
             finished_ms INTEGER,
             diagnostic TEXT,
             PRIMARY KEY(automation, attempt)
         ) STRICT, WITHOUT ROWID;",
    )
    .map_err(|error| error.to_string())
}

/// Schema 67 retires the feature, as an older daemon that never knew it is
/// left without it: an automation it started is removed with its history kept,
/// on a schedule it never runs on, and its runs read as started by hand. It is
/// removed as of now, so its history stays as long as that of any other.
pub(super) fn remove(tx: &Transaction<'_>) -> Result<(), String> {
    let key = "candidate-steward";
    let steward = |column: &str, path: &str| {
        format!(
            "json_valid({column}) AND json_type({column}, '{path}.candidate_steward') = 'object'"
        )
    };
    let removed: u32 = tx
        .query_row(
            &format!(
                "SELECT count(*) FROM automations WHERE deleted_ms IS NULL AND {}",
                steward("record", "$.definition")
            ),
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    let now_ms =
        crate::chat::now_ms().map_or_else(|| "updated_ms".to_owned(), |now| now.to_string());
    let mut batch = format!(
        "DROP TABLE automation_steward_receipts;
         ALTER TABLE automation_firings DROP COLUMN target_override;
         UPDATE automation_firings SET record = json_set(json_remove(record, '$.trigger'),
             '$.trigger', json_object('manual', json_object('request',
                 json_extract(record, '$.trigger.candidate_steward.attempt'))))
             WHERE json_valid(record)
               AND json_type(record, '$.trigger.candidate_steward') IS NOT NULL;
         UPDATE automations SET enabled = 0, next_due_ms = NULL, active_firing = NULL,
             deleted_ms = COALESCE(deleted_ms, {now_ms}),
             record = json_set(record, '$.enabled', json('false'), '$.next', NULL,
                 '$.active_firing', NULL),
             summary = CASE WHEN json_valid(summary) THEN json_set(summary,
                 '$.enabled', json('false'), '$.next', NULL, '$.active_firing', NULL)
                 ELSE summary END
             WHERE {};
         UPDATE automations SET summary = json_remove(summary, '$.event')
             WHERE json_valid(summary)
               AND json_type(summary, '$.event.candidate_steward') IS NOT NULL;
         UPDATE automations SET builtin = NULL WHERE builtin = '{key}';
         UPDATE automations SET summary = json_remove(summary, '$.builtin')
             WHERE json_valid(summary) AND json_extract(summary, '$.builtin.key') = '{key}';
         DELETE FROM automation_builtins_added WHERE key = '{key}';",
        steward("record", "$.definition"),
    );
    for (table, column, path) in super::automations::DEFINITIONS {
        batch.push_str(&format!(
            "UPDATE {table} SET {column} = json_remove(json_set({column}, '{path}.schedule',
                 json('{never}')), '{path}.candidate_steward')
                 WHERE {};
             UPDATE {table} SET {column} = json_remove({column}, '{path}.builtin')
                 WHERE json_valid({column})
                   AND json_extract({column}, '{path}.builtin.key') = '{key}';",
            steward(column, path),
            never = super::automations::NEVER,
        ));
    }
    tx.execute_batch(&batch)
        .map_err(|error| error.to_string())?;
    if removed > 0 {
        tracing::info!(
            removed,
            "removed the automations that stewarded queued candidates and kept their history"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;
    use uuid::Uuid;

    use super::super::{AUTOMATION_STEWARD_SCHEMA, Registry, SCHEMA_VERSION, schema};
    use crate::{
        agent::Provider,
        agent_execution::{Spec, Surface, Target},
        automations::{
            Definition, DirectoryIdentity, Schedule, SchedulePattern, SessionMode, Trigger,
            Visibility, When,
        },
        model::ProjectKind,
        workspace_model::ModelEdit,
    };

    fn daily(name: &str, target: &Target) -> Definition {
        Definition {
            name: name.into(),
            prompt: "Check".into(),
            agent: Spec {
                provider: Provider::Claude,
                account: None,
                target: target.clone(),
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            when: When::Schedule(Schedule {
                pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
                timezone: "UTC".into(),
            }),
            builtin: None,
            bot: Default::default(),
            visibility: Some(Visibility::Headless),
            session_mode: SessionMode::Fresh,
            reuse_minutes: None,
            account_chosen: false,
            command: None,
            precheck: None,
        }
    }

    #[test]
    fn an_upgrade_removes_a_steward_automation_and_keeps_its_history() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let directory = tempfile::tempdir_in(parent).unwrap();
        let path = directory.path().join("model.sqlite3");
        let target = Target {
            repository: directory.path().to_owned(),
            directory: directory.path().to_owned(),
            placement: None,
        };
        let identity = || DirectoryIdentity {
            device: 1,
            inode: 1,
        };
        let mut registry = Registry::at(&path).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: target.repository.clone(),
                name: "Fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let kept = registry
            .create_automation(daily("Daily check", &target), 100, identity())
            .unwrap();
        let steward = registry
            .create_automation(daily("Candidate steward", &target), 105, identity())
            .unwrap();
        let attempt = Uuid::new_v4();
        let firing = registry
            .claim_automation(
                steward.id,
                steward.execution_revision,
                None,
                Trigger::Manual { request: attempt },
                None,
                true,
                None,
                110,
            )
            .unwrap()
            .firing;
        drop(registry);

        // As a daemon at schema 65 kept them.
        assert_eq!(
            Registry::downgrade_at(&path, AUTOMATION_STEWARD_SCHEMA).unwrap(),
            Some(SCHEMA_VERSION)
        );
        let db = Connection::open(&path).unwrap();
        let id = steward.id.to_string();
        for (table, column, path, key) in [
            ("automations", "record", "$.definition", "id"),
            ("automation_revisions", "definition", "$", "automation"),
        ] {
            let changed = db
                .execute(
                    &format!(
                        "UPDATE {table} SET {column} = json_set(json_remove({column},
                             '{path}.schedule'), '{path}.candidate_steward',
                             json_object('scope', 'project')) WHERE {key} = ?1"
                    ),
                    [&id],
                )
                .unwrap();
            assert_eq!(changed, 1, "{table}");
        }
        db.execute(
            "UPDATE automation_firings SET target_override = '/checkout',
                 record = json_set(json_remove(record, '$.trigger'), '$.trigger',
                     json_object('candidate_steward', json_object('attempt', ?2,
                         'candidate', ?2, 'mode', 'Soft'))) WHERE id = ?1",
            [firing.id.to_string(), attempt.to_string()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO automation_steward_receipts(automation, attempt, revision, firing, state)
             VALUES (?1, ?2, 1, ?3, 'succeeded')",
            [&id, &Uuid::new_v4().to_string(), &firing.id.to_string()],
        )
        .unwrap();
        drop(db);

        let upgraded_ms = crate::chat::now_ms().unwrap();
        let registry = Registry::at(&path).unwrap();
        assert_eq!(
            registry.automation(kept.id).unwrap().definition,
            kept.definition
        );
        assert!(registry.automation(steward.id).is_err());
        assert!(
            registry
                .automations(None, 10)
                .unwrap()
                .iter()
                .all(|automation| automation.id == kept.id)
        );
        drop(registry);
        let db = schema::open_readonly(&path).unwrap();
        // Last edited long ago, it is still removed only now: its history is
        // kept from here on, not already past its time.
        let removed_ms: u64 = db
            .query_row(
                "SELECT deleted_ms FROM automations WHERE id = ?1",
                [&id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(removed_ms >= upgraded_ms, "{removed_ms} < {upgraded_ms}");
        let trigger: String = db
            .query_row(
                "SELECT json_extract(record, '$.trigger.manual.request')
                 FROM automation_firings WHERE id = ?1",
                [firing.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(trigger, attempt.to_string());
        let left: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema
                     WHERE (sql LIKE '%steward%' AND tbl_name <> 'automation_steward_queue')
                        OR sql LIKE '%target_override%')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!left);
    }
}
