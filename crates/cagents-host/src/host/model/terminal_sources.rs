//! Canonical source generations share the workspace SQL writer. Admission is
//! acquired before HostState, and held through the resident publication edge.
use super::*;
use crate::{
    model::{CardId, CardKind, TerminalSession},
    workspace_model::views::{CapturedTerminalSource, Change, Pane, Scope, TerminalRemovalBasis},
};

#[cfg(test)]
thread_local! {
    pub(in crate::host) static FAIL_RETRY_SAVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) const RETRY_RECEIPTS: &str = "CREATE TABLE terminal_retry_receipts(
    operation TEXT PRIMARY KEY,
    pane TEXT NOT NULL REFERENCES panes(id) ON DELETE CASCADE,
    capture TEXT NOT NULL,
    result TEXT NOT NULL,
    worker TEXT NOT NULL
) STRICT;
CREATE INDEX terminal_retry_receipts_by_pane ON terminal_retry_receipts(pane);";
pub(super) const RETRY_ACCEPTANCES: &str = "CREATE TABLE terminal_retry_acceptances(
    pane TEXT PRIMARY KEY REFERENCES panes(id) ON DELETE CASCADE,
    operation TEXT NOT NULL UNIQUE,
    capture TEXT NOT NULL,
    birth INTEGER NOT NULL CHECK(birth >= 0),
    replacement TEXT NOT NULL
) STRICT;";

#[derive(Clone, Debug, PartialEq)]
pub(in crate::host) struct RetryPublication {
    pub capture: CapturedTerminalSource,
    pub operation: Uuid,
    pub birth: u64,
}

pub(in crate::host) struct RetrySource {
    pub session: TerminalSession,
    pub birth: u64,
    pub worker: Option<TerminalRemovalBasis>,
    pub issued: Option<TerminalSession>,
}

fn capture_digest(capture: &CapturedTerminalSource) -> Result<String, EditError> {
    let encoded = serde_json::to_vec(capture).map_err(|error| error.to_string())?;
    Ok(blake3::hash(&encoded).to_hex().to_string())
}

pub(in crate::host) struct SourceAdmission<'a>(rusqlite::Transaction<'a>);

impl Registry {
    pub(in crate::host) fn unbound_terminal_update(
        db: &Connection,
        edit: &ModelEdit,
    ) -> Result<bool, String> {
        let ModelEdit::ChangeView {
            change: Change::UpdateTerminalSource { before, .. },
            ..
        } = edit
        else {
            return Ok(false);
        };
        Ok(views::bindings::read(db, before.id)?.is_none_or(|b| b.basis.is_none()))
    }
    pub(in crate::host) fn terminal_publication_source(
        &self,
        terminal: crate::model::TerminalId,
    ) -> Result<Option<(CardId, u64)>, String> {
        let raw: Option<(String, i64)> = self.db.query_row(
            "SELECT p.id,b.birth_sequence FROM panes p JOIN terminal_pane_bindings b ON b.pane=p.id WHERE p.kind='terminal' AND p.resource=?1",
            [terminal.to_string()], |r| Ok((r.get(0)?, r.get(1)?))).optional().map_err(|e| e.to_string())?;
        raw.map(|(id, birth)| {
            Ok((
                id.parse::<CardId>().map_err(|e| e.to_string())?,
                birth as u64,
            ))
        })
        .transpose()
    }
    pub(in crate::host) fn source_admission(&mut self) -> Result<SourceAdmission<'_>, String> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        schema::require_current(&tx)?;
        Ok(SourceAdmission(tx))
    }
}

/// Only committed SQL source publication can construct this permit.
pub(in crate::host) struct PublishedTerminal(());

impl SourceAdmission<'_> {
    /// The worker request may outlive the daemon and its reply. A durable
    /// acceptance fences another dispatch until the exact result is found.
    pub(in crate::host) fn accept_retry(
        self,
        retry: &RetryPublication,
        replacement: &TerminalSession,
    ) -> Result<(), EditError> {
        views::bindings::captured(&self.0, &retry.capture, Some(retry.birth))?;
        self.0
            .execute(
                "INSERT INTO terminal_retry_acceptances(pane,operation,capture,birth,replacement)
             VALUES (?1,?2,?3,?4,?5)",
                params![
                    retry.capture.before.id.to_string(),
                    retry.operation.to_string(),
                    serde_json::to_string(&retry.capture).map_err(|error| error.to_string())?,
                    retry.birth as i64,
                    serde_json::to_string(replacement).map_err(|error| error.to_string())?,
                ],
            )
            .map_err(|error| error.to_string())?;
        self.0.commit().map_err(|error| error.to_string())?;
        Ok(())
    }

    pub(in crate::host) fn withdraw_retry(self, retry: &RetryPublication) -> Result<(), String> {
        self.0.execute(
            "DELETE FROM terminal_retry_acceptances WHERE pane=?1 AND operation=?2 AND birth=?3",
            params![retry.capture.before.id.to_string(), retry.operation.to_string(), retry.birth as i64],
        ).map_err(|error| error.to_string())?;
        self.0.commit().map_err(|error| error.to_string())
    }

    pub(in crate::host) fn accepted_retry(
        &self,
        requested: &RetryPublication,
    ) -> Result<Option<(RetryPublication, TerminalSession)>, EditError> {
        let raw: Option<(String, String, i64, String)> = self
            .0
            .query_row(
                "SELECT operation,capture,birth,replacement FROM terminal_retry_acceptances
             WHERE operation=?1 OR pane=?2 ORDER BY operation=?1 DESC LIMIT 1",
                params![
                    requested.operation.to_string(),
                    requested.capture.before.id.to_string()
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some((operation, capture, birth, replacement)) = raw else {
            return Ok(None);
        };
        let accepted = RetryPublication {
            operation: operation
                .parse::<Uuid>()
                .map_err(|error| error.to_string())?,
            capture: serde_json::from_str(&capture).map_err(|error| error.to_string())?,
            birth: birth as u64,
        };
        if accepted.capture.before.id != requested.capture.before.id
            || accepted.birth != requested.birth
            || (accepted.operation == requested.operation && accepted != *requested)
        {
            return Err(EditError::RemovalConflict);
        }
        let replacement = serde_json::from_str(&replacement).map_err(|error| error.to_string())?;
        Ok(Some((accepted, replacement)))
    }

    pub(in crate::host) fn retry_source(
        &self,
        capture: &CapturedTerminalSource,
    ) -> Result<RetrySource, EditError> {
        let binding = views::bindings::captured(&self.0, capture, None)?;
        let view = views::read(&self.0, &capture.scope)?;
        let Some(CardKind::Terminal(session)) = view
            .panes
            .into_iter()
            .find(|pane| pane.id == capture.before.id)
            .map(|pane| pane.kind)
        else {
            return Err(EditError::RemovalConflict);
        };
        let issued = views::terminal_source(&self.0, capture.before.id)?
            .filter(|(_, ended)| *ended == session)
            .map(|(issued, _)| issued)
            .or_else(|| {
                binding
                    .source
                    .continuity
                    .live_proof()
                    .map(|_| binding.source)
            });
        Ok(RetrySource {
            session,
            birth: binding.birth_sequence,
            worker: binding.basis,
            issued,
        })
    }

    /// A replay must name the original request, and the pane must still point
    /// to its outcome. A later Retry, Close or move can invalidate presentation.
    pub(in crate::host) fn retry_receipt(
        &self,
        operation: Uuid,
        capture: &CapturedTerminalSource,
    ) -> Result<Option<(TerminalSession, TerminalRemovalBasis)>, EditError> {
        let raw: Option<(String, String, String, String)> = self
            .0
            .query_row(
                "SELECT pane,capture,result,worker FROM terminal_retry_receipts WHERE operation=?1",
                [operation.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some((pane, digest, result, worker)) = raw else {
            return Ok(None);
        };
        let result: TerminalSession =
            serde_json::from_str(&result).map_err(|error| error.to_string())?;
        if pane != capture.before.id.to_string()
            || digest != capture_digest(capture)?
            || views::owner(&self.0, capture.before.id)?.as_ref() != Some(&capture.scope)
            || views::bindings::read(&self.0, capture.before.id)?
                .is_none_or(|binding| binding.source.id != result.id)
        {
            return Err(EditError::RemovalConflict);
        }
        Ok(Some((
            result,
            serde_json::from_str(&worker).map_err(|error| error.to_string())?,
        )))
    }

    pub(in crate::host) fn retention_pin_generation(
        &self,
        terminal: crate::model::TerminalId,
    ) -> Result<Option<String>, String> {
        terminal_retention::read_generation(&self.0, terminal)
    }
    pub(in crate::host) fn validate(&self, capture: &CapturedTerminalSource) -> Result<(), String> {
        views::bindings::captured(&self.0, capture, None)?;
        Ok(())
    }

    pub(in crate::host) fn agent_for_session(
        &self,
        session: crate::model::TerminalId,
    ) -> Result<Option<crate::agent_execution::Agent>, String> {
        super::execution::agent_for_session_in(&self.0, session)
    }

    pub(in crate::host) fn validate_pending(
        &self,
        scope: &Scope,
        pane: &Pane,
    ) -> Result<(), String> {
        let view = views::read(&self.0, scope)?;
        if view.retired.contains(&pane.id)
            || view.panes.iter().find(|candidate| candidate.id == pane.id) != Some(pane)
        {
            return Err(Registry::VIEW_SOURCE_CONFLICT.into());
        }
        Ok(())
    }

    pub(in crate::host) fn publish(
        self,
        session: &TerminalSession,
        worker: &TerminalRemovalBasis,
        pending: Option<CardId>,
        original: Option<(CardId, u64)>,
    ) -> Result<
        (
            PublishedTerminal,
            Vec<(ModelEdit, crate::workspace_model::delta::EditReceipt)>,
        ),
        EditError,
    > {
        self.publish_with_retry(session, worker, pending, original, None)
    }

    pub(in crate::host) fn publish_retry(
        self,
        session: &TerminalSession,
        worker: &TerminalRemovalBasis,
        retry: &RetryPublication,
        recovered_by: Option<&RetryPublication>,
    ) -> Result<
        (
            PublishedTerminal,
            Vec<(ModelEdit, crate::workspace_model::delta::EditReceipt)>,
        ),
        EditError,
    > {
        self.publish_with_retry(session, worker, None, None, Some((retry, recovered_by)))
    }

    fn publish_with_retry(
        self,
        session: &TerminalSession,
        worker: &TerminalRemovalBasis,
        pending: Option<CardId>,
        original: Option<(CardId, u64)>,
        retry: Option<(&RetryPublication, Option<&RetryPublication>)>,
    ) -> Result<
        (
            PublishedTerminal,
            Vec<(ModelEdit, crate::workspace_model::delta::EditReceipt)>,
        ),
        EditError,
    > {
        if pending.is_some() || retry.is_some() {
            Registry::pending_terminal_save_fixture_error()?;
        }
        #[cfg(test)]
        if retry.is_some() && FAIL_RETRY_SAVE.replace(false) {
            return Err("fixture refused the terminal Retry save".to_owned().into());
        }
        let tx = self.0;
        let mut edges = Vec::new();
        let pane: Option<String> = if let Some((retry, recovered_by)) = retry {
            views::bindings::captured(&tx, &retry.capture, Some(retry.birth))?;
            if let Some(recovery) = recovered_by {
                views::bindings::captured(&tx, &recovery.capture, Some(retry.birth))?;
            }
            Some(retry.capture.before.id.to_string())
        } else {
            tx.query_row(
                "SELECT id FROM panes WHERE kind='terminal' AND resource=?1",
                [session.id.to_string()],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
        };
        let mut scopes = pane
            .map(|id| -> Result<_, EditError> {
                let id = id.parse::<CardId>().map_err(|e| e.to_string())?;
                let scope = views::owner(&tx, id)?.ok_or(EditError::RemovalConflict)?;
                views::read(&tx, &scope).map_err(EditError::from)
            })
            .transpose()?
            .into_iter()
            .collect::<Vec<_>>();
        for view in &mut scopes {
            let Some(index) = view.panes.iter().position(|p| match retry {
                Some((retry, _)) => p.id == retry.capture.before.id,
                None => matches!(&p.kind, CardKind::Terminal(s) if s.id == session.id),
            }) else {
                continue;
            };
            let before = view.clone();
            let old = view.panes[index].clone();
            if let Some((pane, birth)) = original {
                if pane != old.id
                    || views::bindings::read(&tx, pane)?.is_none_or(|b| b.birth_sequence != birth)
                {
                    return Err(EditError::RemovalConflict);
                }
            } else if retry.is_none() {
                let CardKind::Terminal(saved) = &old.kind else {
                    unreachable!()
                };
                let mut comparable = session.clone();
                comparable.continuity = saved.continuity.clone();
                if saved.resume_hint.is_none()
                    && comparable.resume_hint
                        == crate::model::agent_recovery::observed_hint_from_launch(&saved.launch)
                {
                    comparable.resume_hint = None;
                }
                if comparable != *saved {
                    return Err(EditError::RemovalConflict);
                }
            }

            if let Some(pending) = pending
                && (old.id != pending
                    || !old.pending_terminal_start
                    || !matches!(&old.kind, CardKind::Terminal(s) if s.launch == session.launch))
            {
                return Err(EditError::RemovalConflict);
            }
            view.panes[index].kind = CardKind::Terminal(session.clone());
            view.panes[index].pending_terminal_start = false;
            views::update_terminal_source(
                &tx,
                old.id,
                &old.kind,
                Some(&old.kind),
                Some(&view.panes[index].kind),
            )?;
            view.revision = views::store::next_revision(&tx)?;
            let mut recorder = views::Recorder::default();
            views::write_from(&tx, &before, view, &mut recorder)?;
            let sequence: i64 = tx
                .query_row(
                    "UPDATE metadata SET sequence=sequence+1 WHERE key=0 RETURNING sequence",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())?;
            views::bindings::write(
                &tx,
                &view.panes[index],
                sequence as u64,
                view.revision,
                Some(worker),
            )?;
            if let Some((retry, recovered_by)) = retry {
                let pane = old.id.to_string();
                // A fresh binding fences the old gestures. Keep only the
                // receipt(s) that can attach this binding, for the start and
                // for the request that recovered its failed publication.
                tx.execute("DELETE FROM terminal_retry_receipts WHERE pane=?1", [&pane])
                    .map_err(|error| error.to_string())?;
                tx.execute(
                    "DELETE FROM terminal_retry_acceptances WHERE pane=?1 AND operation=?2",
                    params![pane, retry.operation.to_string()],
                )
                .map_err(|error| error.to_string())?;
                for operation in std::iter::once(retry).chain(recovered_by) {
                    tx.execute(
                        "INSERT INTO terminal_retry_receipts(operation,pane,capture,result,worker)
                        VALUES (?1,?2,?3,?4,?5)",
                        params![
                            operation.operation.to_string(),
                            pane,
                            capture_digest(&operation.capture)?,
                            serde_json::to_string(session).map_err(|error| error.to_string())?,
                            serde_json::to_string(worker).map_err(|error| error.to_string())?,
                        ],
                    )
                    .map_err(|error| error.to_string())?;
                }
            }
            let edit = ModelEdit::ChangeView {
                scope: view.scope.clone(),
                expected_revision: before.revision,
                operation: Uuid::new_v4(),
                change: Change::Update {
                    before: old,
                    pane: view.panes[index].clone(),
                },
            };
            let mut effects = recorder.finish(&tx)?;
            effects
                .views
                .push(crate::workspace_model::delta::ViewRevision {
                    scope: view.scope.clone(),
                    before: Some(before.revision),
                    after: Some(view.revision),
                });
            edges.push((
                edit,
                crate::workspace_model::delta::EditReceipt {
                    identity: tx
                        .query_row("SELECT identity FROM metadata WHERE key=0", [], |r| {
                            r.get::<_, String>(0)
                        })
                        .map_err(|e| e.to_string())?
                        .parse::<Uuid>()
                        .map_err(|e| e.to_string())?,
                    sequence: sequence as u64,
                    effects,
                },
            ));
        }
        if (pending.is_some() || original.is_some() || retry.is_some()) && edges.is_empty() {
            return Err(EditError::RemovalConflict);
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok((PublishedTerminal(()), edges))
    }
}

#[cfg(test)]
impl PublishedTerminal {
    pub(in crate::host) fn fixture() -> Self {
        Self(())
    }
}
