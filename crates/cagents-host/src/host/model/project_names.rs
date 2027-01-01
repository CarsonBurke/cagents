//! The names the person gives projects.
//!
//! A project starts with its folder's name, which every window that opens it
//! says again. One the person gave is kept apart as well, so that neither that
//! nor closing the project loses it.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use super::{DeltaApplied, EditError, Registry, parse_kind, repository_key, schema};
use crate::workspace_model::{
    ModelEdit, ModelProject,
    delta::{EditEffects, EditReceipt},
};

/// The name the person gave the project, whether or not it is open.
pub(super) fn given(db: &Connection, repository: &str) -> Result<Option<String>, String> {
    db.prepare_cached("SELECT name FROM project_names WHERE repository = ?1")
        .and_then(|mut statement| {
            statement
                .query_row([repository], |row| row.get(0))
                .optional()
        })
        .map_err(|error| error.to_string())
}

/// Calls every open project what the person named it. How many were called
/// something else.
pub(super) fn name_as_given(transaction: &Transaction<'_>) -> rusqlite::Result<usize> {
    transaction.execute(
        "UPDATE projects SET name = given.name FROM project_names AS given
         WHERE given.repository = projects.repository AND given.name <> projects.name",
        [],
    )
}

/// Puts back the names that a release which doesn't know of them replaced.
pub(super) fn restore(transaction: &Transaction<'_>) -> Result<(), String> {
    if name_as_given(transaction).map_err(|error| error.to_string())? > 0 {
        next_sequence(transaction)?;
    }
    Ok(())
}

fn next_sequence(transaction: &Transaction<'_>) -> Result<(), String> {
    transaction
        .execute(
            "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
            [],
        )
        .map(|_| ())
        .map_err(|error| error.to_string())
}

impl Registry {
    /// Names an open project as the person. Returns also the edit that tells it
    /// to every window, whichever release it is: it opens the project under that
    /// name.
    pub(in crate::host) fn rename_project(
        &mut self,
        repository: &Path,
        name: &str,
    ) -> Result<(ModelEdit, DeltaApplied), EditError> {
        let key = repository_key(repository)?;
        let _turn = self.take_write_turn();
        let transaction = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        schema::require_current_with_cache(&transaction, &self.validated_schema_cookie)?;
        let Some((current, ordinal, kind)) = transaction
            .query_row(
                "SELECT name, ordinal, kind FROM projects WHERE repository = ?1",
                [key],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| error.to_string())?
        else {
            return Err(EditError::ChangeRefused(
                "The project was removed from cagents".into(),
            ));
        };
        let changed = current != name;
        if changed {
            // Kept where it is the folder's own too: a window that was away may
            // still say the name before it.
            transaction
                .execute(
                    "INSERT INTO project_names(repository, name) VALUES (?1, ?2)
                     ON CONFLICT(repository) DO UPDATE SET name = excluded.name",
                    params![key, name],
                )
                .map_err(|error| error.to_string())?;
            // Where a release that knows only this one reads it too.
            transaction
                .execute(
                    "UPDATE projects SET name = ?2 WHERE repository = ?1",
                    params![key, name],
                )
                .map_err(|error| error.to_string())?;
            next_sequence(&transaction)?;
        }
        let (identity, sequence) = transaction
            .query_row(
                "SELECT identity, sequence FROM metadata WHERE key = 0",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .map_err(|error| error.to_string())?;
        let project = ModelProject {
            repository: repository.to_owned(),
            name: name.to_owned(),
            kind: parse_kind(&kind)?,
            ordinal: ordinal as u32,
        };
        let edit = ModelEdit::OpenProject {
            repository: project.repository.clone(),
            name: project.name.clone(),
            kind: project.kind,
        };
        let receipt = EditReceipt {
            identity: identity
                .parse()
                .map_err(|error: uuid::Error| error.to_string())?,
            sequence: sequence as u64,
            effects: EditEffects {
                projects: vec![project],
                ..EditEffects::default()
            },
        };
        transaction.commit().map_err(|error| error.to_string())?;
        Ok((
            edit,
            DeltaApplied {
                changed,
                channel_created: false,
                receipt,
            },
        ))
    }
}

#[cfg(test)]
mod tests;
