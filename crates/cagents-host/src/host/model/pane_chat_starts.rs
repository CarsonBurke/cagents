//! Private pane allocation bindings survive requests, view removal and daemon
//! replacement. Local panes need no public shared view to retain their owner.
use super::*;
use crate::{
    chat::Session,
    model::{CardId, CardKind, TerminalId},
    terminal_ipc::PaneResumeOrigin,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::host) struct Binding {
    pub candidate: Option<Session>,
    pub current: TerminalId,
}

/// The sessions of each typed succession in flight, with the count of requests
/// holding each. [`Registry::succeed`] makes a successor its pane's current
/// allocation before that successor starts, and in that gap nothing else shows
/// it starting: it is not resident and has no holder yet. Its predecessor is
/// listed too, for a reader that read the pane's allocations just before the
/// succession recorded the successor among them. A pane whose current
/// allocation is not its first-send candidate may be replaced only when none of
/// its allocations is listed here, resident or retained.
///
/// The gap is in-process: a successor's start that outlives its request, as
/// after a prepared resume, is a separate request that checks under the
/// workspace writer that its allocation is still current and the pane still
/// presents it or its predecessor. A new daemon starts with none listed.
static IN_SUCCESSION: std::sync::Mutex<std::collections::BTreeMap<TerminalId, usize>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// A typed succession [`Registry::succeed`] recorded, whose successor has not
/// started yet. Hold it until the successor is resident, or until this request
/// will not start it; until then its pane treats both sessions as starting.
#[must_use = "a successor is starting until this is dropped"]
pub(crate) struct Succession {
    pub lineage: crate::agent_execution::Lineage,
    listed: Vec<TerminalId>,
}

impl Succession {
    /// Listed before the succession can commit, so a reader that sees the
    /// successor as its pane's allocation also sees it starting.
    pub(super) fn begin(successor: TerminalId, predecessor: TerminalId) -> Self {
        let mut succession = Self {
            lineage: crate::agent_execution::Lineage(successor),
            listed: Vec::with_capacity(3),
        };
        succession.list(successor);
        succession.list(predecessor);
        succession
    }

    /// Also list `allocation`, the pane's current one that this succession
    /// replaces when it is not the named predecessor.
    pub(super) fn list(&mut self, allocation: TerminalId) {
        *IN_SUCCESSION
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(allocation)
            .or_default() += 1;
        self.listed.push(allocation);
    }
}

impl Drop for Succession {
    fn drop(&mut self) {
        let mut listed = IN_SUCCESSION.lock().unwrap_or_else(|p| p.into_inner());
        for allocation in &self.listed {
            if let std::collections::btree_map::Entry::Occupied(mut entry) =
                listed.entry(*allocation)
            {
                *entry.get_mut() -= 1;
                if *entry.get() == 0 {
                    entry.remove();
                }
            }
        }
    }
}

/// Whether a request still holds a [`Succession`] naming `allocation`. Check
/// this before residency: a successor leaves this list only once it is
/// resident or will not start, so the reverse order could miss it between the
/// two.
pub(in crate::host) fn in_succession(allocation: TerminalId) -> bool {
    IN_SUCCESSION
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .contains_key(&allocation)
}

pub(in crate::host) struct StartView {
    pub identity: Uuid,
    pub view: Option<crate::workspace_model::views::View>,
    pub retired: bool,
}

pub(super) fn migrate_local_drafts(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE local_pane_chat_drafts(
             pane TEXT NOT NULL REFERENCES pane_chat_starts(pane) ON DELETE CASCADE,
             candidate TEXT NOT NULL REFERENCES pane_chat_allocations(allocation) ON DELETE CASCADE,
             draft TEXT NOT NULL,
             PRIMARY KEY(pane,candidate,draft)
         ) STRICT, WITHOUT ROWID;",
    )
    .map_err(|error| error.to_string())
}

/// Each allocation an unpublished pane held before Start a new conversation
/// replaced it, with the draft that replaced it.
pub(super) fn migrate_local_replacements(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE local_pane_chat_replacements(
             allocation TEXT PRIMARY KEY REFERENCES pane_chat_allocations(allocation) ON DELETE CASCADE,
             draft TEXT NOT NULL REFERENCES pane_chat_allocations(allocation) ON DELETE CASCADE
         ) STRICT, WITHOUT ROWID;",
    )
    .map_err(|error| error.to_string())
}

pub(super) fn migrate_prepared_resumes(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE pane_chat_prepared_resumes(
            allocation TEXT PRIMARY KEY REFERENCES pane_chat_allocations(allocation) ON DELETE CASCADE,
            refused INTEGER NOT NULL DEFAULT 0 CHECK(refused IN (0,1))
        ) STRICT;",
    )
    .map_err(|error| error.to_string())
}

pub(super) fn migrate(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE pane_chat_starts(
            pane TEXT PRIMARY KEY,
            candidate TEXT NOT NULL,
            current_allocation TEXT NOT NULL
        ) STRICT;
        CREATE TABLE pane_chat_allocations(
            allocation TEXT PRIMARY KEY,
            pane TEXT NOT NULL REFERENCES pane_chat_starts(pane) ON DELETE CASCADE
        ) STRICT;",
    )
    .map_err(|error| error.to_string())
}

pub(super) fn migrate_allocation_index(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE INDEX pane_chat_allocations_by_pane ON pane_chat_allocations(pane, allocation);",
    )
    .map_err(|error| error.to_string())
}

const ALLOCATIONS_FOR_PANE: &str = "SELECT allocation FROM pane_chat_allocations WHERE pane=?1";

impl Registry {
    /// Read the live owner or a retained tombstone in one SQLite snapshot.
    pub(in crate::host) fn pane_chat_start_view(&self, pane: CardId) -> Result<StartView, String> {
        let snapshot = self.db.unchecked_transaction().map_err(|e| e.to_string())?;
        let identity = self.identity()?;
        let view = self.pane_view_in_snapshot(pane)?;
        let retired = view.is_none() && views::store::is_retired(&self.db, pane)?;
        snapshot.commit().map_err(|e| e.to_string())?;
        Ok(StartView {
            identity,
            view,
            retired,
        })
    }

    pub(in crate::host) fn pane_chat_start(&self, pane: CardId) -> Result<Option<Binding>, String> {
        let raw: Option<(String, String)> = self
            .db
            .query_row(
                "SELECT candidate,current_allocation FROM pane_chat_starts WHERE pane=?1",
                [pane.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        raw.map(|(raw, current)| {
            Ok(Binding {
                candidate: serde_json::from_str(&raw).map_err(|error| error.to_string())?,
                current: current
                    .parse()
                    .map_err(|_| "Stored pane allocation is invalid".to_owned())?,
            })
        })
        .transpose()
    }

    /// Every allocation `pane` has held: its first-send candidates and each
    /// typed successor, the current one included.
    pub(in crate::host) fn pane_chat_allocations(
        &self,
        pane: CardId,
    ) -> Result<Vec<TerminalId>, String> {
        let mut statement = self
            .db
            .prepare_cached(ALLOCATIONS_FOR_PANE)
            .map_err(|error| error.to_string())?;
        statement
            .query_map([pane.to_string()], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?
            .map(|raw| {
                raw.map_err(|error| error.to_string())?
                    .parse()
                    .map_err(|_| "Stored pane allocation is invalid".to_owned())
            })
            .collect()
    }

    pub(in crate::host) fn pane_chat_allocation(
        &self,
        allocation: TerminalId,
    ) -> Result<Option<TerminalId>, String> {
        allocation_in(&self.db, allocation)
    }

    /// A raw start may come from Start a new conversation, which keeps the
    /// stopped chat's allocation ID. The saved draft authorizes taking over
    /// an empty binding or a quiescent allocation the pane no longer shows.
    pub(in crate::host) fn admit_pane_chat_allocation(
        &mut self,
        session: &Session,
        live: impl FnOnce(TerminalId) -> bool,
    ) -> Result<bool, String> {
        // Coordinate with the execution registry's separate SQLite connection,
        // not just this workspace writer's mutex. Capacity is already reserved.
        // `live` locks the host inside the write transaction.
        let _turn = self.take_write_turn();
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let allocation = session.id;
        let prepared = prepared_resume(&tx, allocation)?;
        let binding = allocation_binding(&tx, allocation)?;
        let allowed = if prepared == Some(true) {
            false
        } else if let Some(binding) = binding {
            if binding.current == allocation {
                binding.still_presented(&tx, Some(session))?
            } else {
                binding.admit_fresh(&tx, session, live)?
            }
        } else {
            match views::store::saved_chat_pane(&tx, allocation)?.map(|pane| pane.kind) {
                Some(CardKind::Chat(saved)) if saved.is_unstarted() => same_draft(&saved, session),
                _ => true,
            }
        };
        if !allowed && prepared == Some(false) {
            refuse_prepared_resume(&tx, allocation)?;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(allowed)
    }

    /// Re-preparing from an unstarted successor must honor the same placement
    /// fence as starting it. Ordinary saved conversations have no such claim.
    pub(in crate::host) fn prepared_resume_is_stale(
        &mut self,
        allocation: TerminalId,
    ) -> Result<bool, String> {
        if prepared_resume(&self.db, allocation)?.is_none() {
            return Ok(false);
        }
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let stale = match prepared_resume(&tx, allocation)? {
            None => false,
            Some(true) => true,
            Some(false) => {
                let presented = match allocation_binding(&tx, allocation)? {
                    Some(binding) if binding.current == allocation => {
                        binding.still_presented(&tx, None)?
                    }
                    _ => false,
                };
                if !presented {
                    refuse_prepared_resume(&tx, allocation)?;
                }
                !presented
            }
        };
        tx.commit().map_err(|error| error.to_string())?;
        Ok(stale)
    }

    pub(in crate::host) fn finish_prepared_resume(
        &mut self,
        allocation: TerminalId,
    ) -> Result<(), String> {
        finish_prepared_resume(&self.db, allocation)
    }

    /// A fresh draft can replace a quiescent successor once the original
    /// first-send source is known. A migrated binding without that evidence
    /// cannot distinguish a stale copy of its first send from a new draft.
    pub(in crate::host) fn local_draft_is_fresh(
        &self,
        pane: CardId,
        previous: &Binding,
        draft: TerminalId,
        candidate: TerminalId,
    ) -> Result<bool, String> {
        let Some(previous) = &previous.candidate else {
            return Ok(false);
        };
        Ok(local_candidate_known(&self.db, pane, previous.id)?
            && self.db.prepare_cached(
                "SELECT NOT EXISTS(SELECT 1 FROM local_pane_chat_drafts WHERE pane=?1 AND draft=?2)
                    AND NOT EXISTS(SELECT 1 FROM pane_chat_allocations WHERE pane=?1 AND allocation=?2)
                    AND NOT EXISTS(SELECT 1 FROM pane_chat_allocations WHERE allocation=?3)",
            )
            .and_then(|mut statement| statement.query_row(
                params![pane.to_string(), draft.to_string(), candidate.to_string()], |row| row.get(0),
            ))
            .map_err(|error| error.to_string())?)
    }

    /// The pane `allocation` was recorded for, if any.
    pub(in crate::host) fn pane_chat_allocation_pane(
        &self,
        allocation: TerminalId,
    ) -> Result<Option<CardId>, String> {
        Ok(allocation_binding(&self.db, allocation)?.map(|binding| binding.pane))
    }

    /// The draft that replaced `source` in an unpublished pane, if any.
    pub(in crate::host) fn local_chat_replacement(
        &self,
        source: TerminalId,
    ) -> Result<Option<TerminalId>, String> {
        local_replacement_in(&self.db, source)
    }

    /// Show `draft` in an unpublished pane instead of the stopped `source`.
    /// Every allocation the pane held stays recorded but can no longer claim
    /// it, and an unstarted prepared resume is refused. The caller holds the
    /// workspace writer and has checked that none of them still runs.
    pub(in crate::host) fn replace_local_chat_draft(
        &mut self,
        pane: CardId,
        previous: Option<&Binding>,
        source: TerminalId,
        draft: &Session,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let pane_id = pane.to_string();
        let current = draft.id.to_string();
        let candidate = serde_json::to_string(draft).map_err(|error| error.to_string())?;
        let changed = match previous {
            Some(previous) => tx.execute(
                "UPDATE pane_chat_starts SET candidate=?1,current_allocation=?2
                 WHERE pane=?3 AND candidate=?4 AND current_allocation=?5",
                params![
                    candidate,
                    current,
                    pane_id,
                    serde_json::to_string(&previous.candidate).map_err(|error| error.to_string())?,
                    previous.current.to_string()
                ],
            ),
            None => tx.execute(
                "INSERT OR IGNORE INTO pane_chat_starts(pane,candidate,current_allocation) VALUES(?1,?2,?3)",
                params![pane_id, candidate, current],
            ),
        }
        .map_err(|error| error.to_string())?;
        if changed != 1 {
            return Ok(false);
        }
        if let Some(previous) = previous
            && prepared_resume(&tx, previous.current)? == Some(false)
        {
            refuse_prepared_resume(&tx, previous.current)?;
        }
        record_allocation(&tx, &current, &pane_id)?;
        // A pane that never recorded its first send still fences its source,
        // as does one showing a conversation recorded for the pane it left.
        // The daemon cannot tell whether an unpublished pane is still open,
        // so the fence holds everywhere; History still reopens the source.
        tx.execute(
            "INSERT OR IGNORE INTO pane_chat_allocations(allocation,pane) VALUES(?1,?2)",
            params![source.to_string(), pane_id],
        )
        .map_err(|error| error.to_string())?;
        tx.execute(
            "INSERT OR IGNORE INTO local_pane_chat_replacements(allocation,draft)
             SELECT allocation,?2 FROM pane_chat_allocations
             WHERE (pane=?1 AND allocation<>?2) OR allocation=?3",
            params![pane_id, current, source.to_string()],
        )
        .map_err(|error| error.to_string())?;
        // The draft's own first send may then replace it like any local draft.
        tx.execute(
            "INSERT OR IGNORE INTO local_pane_chat_drafts(pane,candidate,draft) VALUES(?1,?2,?2)",
            params![pane_id, current],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// The caller holds the workspace writer while checking the previous
    /// allocation's ownership. An independent writer cannot replace that basis.
    #[cfg(test)]
    pub(in crate::host) fn bind_pane_chat_start(
        &mut self,
        pane: CardId,
        previous: Option<&Binding>,
        candidate: &Session,
    ) -> Result<bool, String> {
        self.bind_pane_chat_draft(pane, previous, candidate, None)
    }

    pub(in crate::host) fn bind_pane_chat_draft(
        &mut self,
        pane: CardId,
        previous: Option<&Binding>,
        candidate: &Session,
        local_draft: Option<TerminalId>,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if prepared_resume(&tx, candidate.id)?.is_some() {
            return Ok(false);
        }
        if local_draft.is_some()
            && !previous.is_some_and(|binding| {
                binding.current == candidate.id && binding.candidate.as_ref() == Some(candidate)
            })
            && tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM pane_chat_allocations WHERE allocation=?1)",
                    [candidate.id.to_string()],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(|error| error.to_string())?
        {
            return Ok(false);
        }
        let current = candidate.id.to_string();
        let candidate = serde_json::to_string(candidate).map_err(|error| error.to_string())?;
        let changed = match previous {
            Some(previous) => tx.execute(
                "UPDATE pane_chat_starts SET candidate=?1,current_allocation=?4 WHERE pane=?2 AND candidate=?3 AND current_allocation=?5",
                params![
                    candidate,
                    pane.to_string(),
                    serde_json::to_string(&previous.candidate).map_err(|error| error.to_string())?,
                    current,
                    previous.current.to_string()
                ],
            ),
            None => tx.execute(
                "INSERT OR IGNORE INTO pane_chat_starts(pane,candidate,current_allocation) VALUES(?1,?2,?3)",
                params![pane.to_string(), candidate, current],
            ),
        }
        .map_err(|error| error.to_string())?;
        if changed == 1 {
            record_allocation(&tx, &current, &pane.to_string())?;
            if let Some(draft) = local_draft
                && match previous {
                    Some(previous) => match &previous.candidate {
                        Some(candidate) => local_candidate_known(&tx, pane, candidate.id)?,
                        None => false,
                    },
                    None => true,
                }
            {
                tx.execute(
                    "INSERT OR IGNORE INTO local_pane_chat_drafts(pane,candidate,draft) VALUES(?1,?2,?3)",
                    params![pane.to_string(), current, draft.to_string()],
                ).map_err(|error| error.to_string())?;
            }
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(changed == 1)
    }
}

fn local_replacement_in(db: &Connection, source: TerminalId) -> Result<Option<TerminalId>, String> {
    let draft: Option<String> = db
        .prepare_cached("SELECT draft FROM local_pane_chat_replacements WHERE allocation=?1")
        .and_then(|mut statement| {
            statement
                .query_row([source.to_string()], |row| row.get(0))
                .optional()
        })
        .map_err(|error| error.to_string())?;
    draft
        .map(|draft| {
            draft
                .parse()
                .map_err(|_| "Stored local draft allocation is invalid".to_owned())
        })
        .transpose()
}

fn local_candidate_known(
    db: &Connection,
    pane: CardId,
    candidate: TerminalId,
) -> Result<bool, String> {
    db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM local_pane_chat_drafts WHERE pane=?1 AND candidate=?2)",
    )
    .and_then(|mut statement| {
        statement.query_row(params![pane.to_string(), candidate.to_string()], |row| {
            row.get(0)
        })
    })
    .map_err(|error| error.to_string())
}

/// Whether no other pane, and no newer process of this one, holds
/// `allocation`. A pane saved without a start of its own has no binding.
pub(super) fn may_show_allocation(
    db: &Connection,
    pane: CardId,
    allocation: TerminalId,
) -> Result<bool, String> {
    let binding = AllocationBinding {
        pane,
        current: allocation,
    };
    Ok(allocation_binding(db, allocation)?.is_none_or(|held| held == binding))
}

pub(super) fn allocation_in(
    db: &Connection,
    allocation: TerminalId,
) -> Result<Option<TerminalId>, String> {
    Ok(allocation_binding(db, allocation)?
        .map(|binding| binding.current)
        .filter(|current| !current.as_uuid().is_nil()))
}

pub(super) fn allocation_pane_in(
    db: &Connection,
    allocation: TerminalId,
) -> Result<Option<CardId>, String> {
    Ok(allocation_binding(db, allocation)?.map(|binding| binding.pane))
}

pub(super) fn pane_current_allocation_in(
    db: &Connection,
    pane: CardId,
) -> Result<Option<TerminalId>, String> {
    let raw: Option<String> = db
        .prepare_cached("SELECT current_allocation FROM pane_chat_starts WHERE pane=?1")
        .and_then(|mut statement| {
            statement
                .query_row([pane.to_string()], |row| row.get(0))
                .optional()
        })
        .map_err(|error| error.to_string())?;
    let current = raw
        .map(|current| {
            current
                .parse::<TerminalId>()
                .map_err(|_| "Stored pane allocation is invalid".to_owned())
        })
        .transpose()?;
    Ok(current.filter(|current| !current.as_uuid().is_nil()))
}

pub(super) fn prepared_resume(
    db: &Connection,
    allocation: TerminalId,
) -> Result<Option<bool>, String> {
    db.prepare_cached("SELECT refused FROM pane_chat_prepared_resumes WHERE allocation=?1")
        .and_then(|mut statement| {
            statement
                .query_row([allocation.to_string()], |row| row.get(0))
                .optional()
        })
        .map_err(|error| error.to_string())
}

pub(super) fn finish_prepared_resume(
    db: &Connection,
    allocation: TerminalId,
) -> Result<(), String> {
    if prepared_resume(db, allocation)? != Some(false) {
        return Ok(());
    }
    db.prepare_cached("DELETE FROM pane_chat_prepared_resumes WHERE allocation=?1 AND refused=0")
        .and_then(|mut statement| statement.execute([allocation.to_string()]))
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub(super) fn refuse_prepared_resume(
    tx: &rusqlite::Transaction<'_>,
    allocation: TerminalId,
) -> Result<(), String> {
    let allocation = allocation.to_string();
    tx.execute(
        "UPDATE pane_chat_prepared_resumes SET refused=1 WHERE allocation=?1",
        [&allocation],
    )
    .map_err(|error| error.to_string())?;
    // Keep the allocation as a refusal receipt, but let the pane accept a
    // fresh first send. A newer owner may already have taken its place.
    tx.execute(
        "UPDATE pane_chat_starts SET current_allocation=?2
         WHERE current_allocation=?1 AND pane=(SELECT pane FROM pane_chat_allocations WHERE allocation=?1)",
        params![allocation, Uuid::nil().to_string()],
    ).map_err(|error| error.to_string())?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct AllocationBinding {
    pane: CardId,
    current: TerminalId,
}

impl AllocationBinding {
    fn admit_fresh(
        self,
        tx: &rusqlite::Transaction<'_>,
        requested: &Session,
        live: impl FnOnce(TerminalId) -> bool,
    ) -> Result<bool, String> {
        if !requested.is_unstarted()
            || !matches!(views::store::saved_pane(tx, self.pane)?.map(|pane| pane.kind),
                Some(CardKind::Chat(saved)) if same_draft(&saved, requested))
        {
            return Ok(false);
        }
        if !self.current.as_uuid().is_nil() {
            // Older registries recorded typed successors without a preparation
            // receipt. The exact published draft can take the pane from those
            // successors too, once no owner can still run.
            if in_succession(self.current) || live(self.current) || retained_owner(self.current)? {
                return Ok(false);
            }
            if prepared_resume(tx, self.current)? == Some(false) {
                refuse_prepared_resume(tx, self.current)?;
            }
        }
        tx.execute(
            "UPDATE pane_chat_starts SET current_allocation=?2 WHERE pane=?1",
            params![self.pane.to_string(), requested.id.to_string()],
        )
        .map_err(|error| error.to_string())?;
        Ok(true)
    }

    fn still_presented(self, db: &Connection, requested: Option<&Session>) -> Result<bool, String> {
        let shown = match views::store::saved_pane(db, self.pane)?.map(|pane| pane.kind) {
            // Local panes have no shared placement. A retired shared pane does.
            None => return Ok(!views::store::is_retired(db, self.pane)?),
            Some(CardKind::Chat(chat))
                if chat.id == self.current || is_saved_resume_source(&chat) =>
            {
                if chat.id == self.current
                    && chat.is_unstarted()
                    && requested.is_some_and(|session| !same_draft(&chat, session))
                {
                    return Ok(false);
                }
                chat.id
            }
            Some(CardKind::Terminal(terminal)) => terminal.id,
            // Fresh conversation can keep the stopped allocation's ID while
            // clearing its proof and conversation ID.
            Some(_) => return Ok(false),
        };
        if shown == self.current {
            return Ok(true);
        }
        let predecessors = Registry::predecessors_in(db, self.current)?;
        if !predecessors.is_empty() {
            return Ok(predecessors.contains(&shown));
        }
        // A typed start can fork its agent lineage while retaining the pane
        // allocation it succeeded.
        Ok(allocation_binding(db, shown)? == Some(self))
    }
}

fn same_draft(saved: &Session, requested: &Session) -> bool {
    crate::workspace_model::views::same_source_kind(
        &CardKind::Chat(saved.clone()),
        &CardKind::Chat(requested.clone()),
    )
}

fn resume_source_pane(db: &Connection, source: &Session) -> Result<Option<CardId>, String> {
    Ok(
        views::store::saved_chat_pane(db, source.id)?.and_then(|pane| match pane.kind {
            CardKind::Chat(session)
                if is_saved_resume_source(&session)
                    && session.launch.provider == source.launch.provider
                    && session
                        .launch
                        .session_id
                        .as_ref()
                        .zip(source.launch.session_id.as_ref())
                        .is_none_or(|(saved, requested)| saved == requested) =>
            {
                Some(pane.id)
            }
            _ => None,
        }),
    )
}

pub(in crate::host) fn is_saved_resume_source(session: &Session) -> bool {
    session.proof.is_some() || session.launch.session_id.is_some()
}

fn allocation_binding(
    db: &Connection,
    allocation: TerminalId,
) -> Result<Option<AllocationBinding>, String> {
    let raw: Option<(String, String)> = db
        .prepare_cached(
            "SELECT b.pane,b.current_allocation FROM pane_chat_starts b
             JOIN pane_chat_allocations a ON a.pane=b.pane WHERE a.allocation=?1",
        )
        .and_then(|mut statement| {
            statement
                .query_row([allocation.to_string()], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .optional()
        })
        .map_err(|error| error.to_string())?;
    raw.map(|(pane, current)| {
        Ok(AllocationBinding {
            pane: pane.parse().map_err(|_| "Stored pane ID is invalid")?,
            current: current
                .parse()
                .map_err(|_| "Stored pane allocation is invalid")?,
        })
    })
    .transpose()
}

/// A history resume inherits the conversation without claiming its former
/// pane. A shared pane must still show its source or the predecessor of an
/// earlier preparation; an unpublished local pane retains its existing claim.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ResumePane {
    pane: CardId,
    pub current: Option<TerminalId>,
}

impl ResumePane {
    fn for_card(db: &Connection, pane: CardId) -> Result<Self, String> {
        let current: Option<String> = db
            .query_row(
                "SELECT current_allocation FROM pane_chat_starts WHERE pane=?1",
                [pane.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let current = current
            .map(|current| {
                current
                    .parse()
                    .map_err(|_| "Stored pane allocation is invalid")
            })
            .transpose()?;
        Ok(Self { pane, current })
    }

    /// The pane `origin` names, while it still shows the source. An
    /// unpublished pane cannot show whether it does, so its source must not
    /// have been replaced there by Start a new conversation.
    pub(super) fn captured(
        db: &Connection,
        cookie_cache: &schema::CookieCache,
        origin: &PaneResumeOrigin,
    ) -> Result<Option<Self>, String> {
        schema::require_current_with_cache(db, cookie_cache)?;
        let identity = Registry::identity_in(db)?;
        if is_saved_resume_source(&origin.source) {
            if identity == origin.registry
                && let Some(pane) = views::store::saved_chat_pane(db, origin.source.id)?
                && pane.id == origin.card
                && crate::workspace_model::views::same_source_kind(
                    &pane.kind,
                    &CardKind::Chat(origin.source.clone()),
                )
            {
                return Self::for_card(db, pane.id).map(Some);
            }
            if (origin.registry == crate::workspace_model::NO_REGISTRY
                || identity == origin.registry)
                && views::store::owner(db, origin.card)?.is_none()
            {
                // The window may not have shown the new conversation it
                // recorded, if its reply was lost or the window closed first.
                if local_replacement_in(db, origin.source.id)?.is_some() {
                    return Err(
                        "This pane moved on to a new conversation. Reopen this one from \
                         History to continue it. Nothing was started."
                            .into(),
                    );
                }
                // Only the pane the source is recorded for, while it stays
                // open, holds the resume in place. Otherwise, as for a
                // conversation History reopened here, it resumes outside.
                let claims = !views::store::is_retired(db, origin.card)?
                    && allocation_binding(db, origin.source.id)?
                        .is_some_and(|binding| binding.pane == origin.card);
                return if claims {
                    Self::for_card(db, origin.card).map(Some)
                } else {
                    Ok(None)
                };
            }
        }
        Err("This pane moved on before the conversation could reopen. Nothing was started.".into())
    }

    pub(super) fn captured_open(
        db: &Connection,
        cookie_cache: &schema::CookieCache,
        origin: &PaneResumeOrigin,
    ) -> Result<Self, String> {
        let pane = Self::captured(db, cookie_cache, origin)?;
        if let Some(pane) = pane
            && views::store::saved_chat_pane(db, origin.source.id)?
                .is_some_and(|saved| saved.id == origin.card)
        {
            return Ok(pane);
        }
        Err("The pane closed before its conversation could reopen.".into())
    }

    pub(super) fn find(db: &Connection, source: &Session) -> Result<Option<Self>, String> {
        if let Some(pane) = resume_source_pane(db, source)? {
            return Self::for_card(db, pane).map(Some);
        }
        let Some(binding) = allocation_binding(db, source.id)? else {
            return Ok(None);
        };
        let presented = if views::store::owner(db, binding.pane)?.is_none() {
            // After Start a new conversation there, History reopens the
            // source outside the pane and leaves its new draft in place.
            !views::store::is_retired(db, binding.pane)?
                && local_replacement_in(db, source.id)?.is_none()
        } else {
            // A retry can name the earlier preparation while the stopped
            // source still shows. A draft with that same ID does not count.
            binding.current == source.id
                && views::store::chat_pane(db, source.id)?.is_none()
                && binding.still_presented(db, None)?
        };
        Ok(presented.then_some(Self {
            pane: binding.pane,
            current: Some(binding.current),
        }))
    }

    pub(super) fn record(
        self,
        tx: &rusqlite::Transaction<'_>,
        source: &Session,
        successor: TerminalId,
    ) -> Result<(), String> {
        let pane = self.pane.to_string();
        let successor = successor.to_string();
        if self.current.is_some() {
            tx.execute(
                "UPDATE pane_chat_starts SET current_allocation=?1 WHERE pane=?2",
                params![successor, pane],
            )
            .map_err(|error| error.to_string())?;
        } else {
            // A legacy pane can acquire a resume claim before it has ever
            // recorded a first send. JSON null leaves that candidate absent.
            tx.execute(
                "INSERT INTO pane_chat_starts(pane,candidate,current_allocation) VALUES(?1,'null',?2)",
                params![pane, successor],
            )
            .map_err(|error| error.to_string())?;
        }
        // A restored pane can show an allocation previously recorded for a
        // different pane. Its lineage still proves the source.
        if allocation_binding(tx, source.id)?.is_none() {
            record_allocation(tx, &source.id.to_string(), &pane)?;
        }
        record_allocation(tx, &successor, &pane)?;
        tx.execute(
            "INSERT INTO pane_chat_prepared_resumes(allocation) VALUES(?1)",
            [&successor],
        )
        .map_err(|error| error.to_string())?;
        Ok(())
    }
}

pub(super) fn retained_owner(allocation: TerminalId) -> Result<bool, String> {
    use crate::daemon::holder_registry::{self as registry, Kind};
    for kind in [Kind::Native, Kind::Terminal] {
        let directory = registry::directory(kind)?;
        if crate::host::chat::pane_start::any_retained(&directory, kind, &[allocation])? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Called in the same transaction as typed session succession. Replaying an old
/// transition cannot overwrite a newer owner, even when its lineage is known.
pub(super) fn advance(
    tx: &rusqlite::Transaction<'_>,
    predecessor: TerminalId,
    successor: TerminalId,
) -> Result<usize, String> {
    let mut statement = tx
        .prepare("SELECT pane FROM pane_chat_starts WHERE current_allocation=?1")
        .map_err(|error| error.to_string())?;
    let panes = statement
        .query_map([predecessor.to_string()], |row| row.get::<_, String>(0))
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    drop(statement);
    for pane in panes {
        record_allocation(tx, &successor.to_string(), &pane)?;
    }
    tx.execute(
        "UPDATE pane_chat_starts SET current_allocation=?1 WHERE current_allocation=?2",
        params![successor.to_string(), predecessor.to_string()],
    )
    .map_err(|error| error.to_string())
}

fn record_allocation(
    tx: &rusqlite::Transaction<'_>,
    allocation: &str,
    pane: &str,
) -> Result<(), String> {
    tx.execute(
        "INSERT OR IGNORE INTO pane_chat_allocations(allocation,pane) VALUES(?1,?2)",
        params![allocation, pane],
    )
    .map_err(|error| error.to_string())?;
    let owner: String = tx
        .query_row(
            "SELECT pane FROM pane_chat_allocations WHERE allocation=?1",
            [allocation],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if owner != pane {
        return Err("This conversation allocation already belongs to another pane".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, Registry, CardId, Session) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("model.sqlite3");
        let card = CardId::new();
        let source = crate::chat::Session {
            id: crate::model::TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Omp,
                session_id: None,
                recipe: crate::model::LaunchRecipe {
                    program: "omp".into(),
                    arguments: vec![],
                    working_directory: directory.path().into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        let mut registry = Registry::at(&path).unwrap();
        assert!(registry.bind_pane_chat_start(card, None, &source).unwrap());
        (directory, registry, card, source)
    }

    #[test]
    fn automatic_successor_cannot_start_when_its_pane_closes_during_preparation() {
        use crate::workspace_model::{
            ModelEdit,
            views::{Change, Pane, Scope},
        };

        let (directory, mut registry, card, mut source) = fixture();
        source.launch.session_id = Some("fixture-conversation".into());
        let path = directory.path().to_path_buf();
        let scope = Scope::Worktree {
            repository: path.clone(),
            path: path.clone(),
        };
        registry
            .apply(&ModelEdit::OpenProject {
                repository: path.clone(),
                name: "Fixture".into(),
                kind: Default::default(),
            })
            .unwrap();
        registry
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![Pane {
                    id: card,
                    title: "Idle pane".into(),
                    user_title: None,
                    agent_title: None,
                    pending_terminal_start: false,
                    width_fraction: 0.5,
                    kind: CardKind::Chat(source.clone()),
                    scope: None,
                }],
                closed: vec![],
            })
            .unwrap();
        let model = registry.model().unwrap();
        let origin = PaneResumeOrigin {
            registry: model.identity,
            card,
            source: source.clone(),
        };
        let view = model.views.iter().find(|view| view.scope == scope).unwrap();
        let mut other = Registry::at(&path.join("model.sqlite3")).unwrap();
        let successor = TerminalId::new();
        let mut removed = false;
        let result = registry.prepare_open_pane_chat_successor(successor, &source, &origin, |_| {
            if !removed {
                other
                    .apply(&ModelEdit::ChangeView {
                        scope: scope.clone(),
                        expected_revision: view.revision,
                        operation: uuid::Uuid::new_v4(),
                        change: Change::Remove { id: card },
                    })
                    .unwrap();
                removed = true;
            }
            false
        });
        assert!(removed);
        assert!(result.is_err());
        assert!(registry.chat_pane_descriptor(source.id).unwrap().is_none());
        assert!(registry.session_lineage(successor).unwrap().is_none());
    }

    #[test]
    fn upgrading_existing_bindings_uses_a_covering_index_for_pane_history() {
        let (directory, mut registry, pane, source) = fixture();
        let mut unrelated = source.clone();
        unrelated.id = TerminalId::new();
        assert!(
            registry
                .bind_pane_chat_start(CardId::new(), None, &unrelated)
                .unwrap()
        );
        let successor = TerminalId::new();
        drop(
            registry
                .succeed(successor, source.id, None, |_| false)
                .unwrap(),
        );
        drop(registry);

        let path = directory.path().join("model.sqlite3");
        assert_eq!(schema::downgrade(&path, 47).unwrap(), Some(SCHEMA_VERSION));
        let registry = Registry::at(&path).unwrap();
        let mut expected = [source.id, successor];
        expected.sort_unstable();
        let mut allocations = registry.pane_chat_allocations(pane).unwrap();
        allocations.sort_unstable();
        assert_eq!(allocations, expected);
        let plan: String = registry
            .db
            .query_row(
                &format!("EXPLAIN QUERY PLAN {ALLOCATIONS_FOR_PANE}"),
                [pane.to_string()],
                |row| row.get(3),
            )
            .unwrap();
        assert!(
            plan.starts_with("SEARCH ")
                && plan.contains("USING COVERING INDEX pane_chat_allocations_by_pane (pane=?)"),
            "{plan}"
        );
    }

    #[test]
    fn a_typed_successor_keeps_the_placement_of_an_unproved_candidate() {
        use crate::{
            agent_execution::Placement,
            workspace_model::{ModelEdit, views::Pane},
        };

        let (directory, mut registry, card, source) = fixture();
        let root = directory.path().to_path_buf();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: root.clone(),
                name: "First send".into(),
                kind: crate::model::ProjectKind::Folder,
            })
            .unwrap();
        assert!(source.is_unstarted());
        registry
            .apply(&ModelEdit::SeedView {
                scope: Placement::Worktree {
                    repository: root.clone(),
                    path: root,
                },
                closed: vec![],
                panes: vec![Pane {
                    id: card,
                    title: "Starting chat".into(),
                    user_title: None,
                    agent_title: None,
                    pending_terminal_start: false,
                    width_fraction: 1.0,
                    kind: CardKind::Chat(source.clone()),
                    scope: None,
                }],
            })
            .unwrap();

        let successor = TerminalId::new();
        drop(
            registry
                .succeed(successor, source.id, None, |_| false)
                .unwrap(),
        );
        let placement = registry.chat_placement(successor).unwrap();
        assert!(placement.predecessor);
        assert_eq!(placement.panes, [card].into());
        assert!(matches!(
            Registry::guard_paneless_insert(&registry.db, successor),
            Err(EditError::RevisionConflict)
        ));
    }

    #[test]
    fn downgrading_resume_receipts_keeps_first_send_bindings() {
        let (directory, mut registry, first_send, source) = fixture();
        let legacy = CardId::new();
        let prepared = TerminalId::new();
        let refused = TerminalId::new();
        let tx = registry.db.transaction().unwrap();
        ResumePane {
            pane: legacy,
            current: None,
        }
        .record(&tx, &source, prepared)
        .unwrap();
        ResumePane {
            pane: first_send,
            current: Some(source.id),
        }
        .record(&tx, &source, refused)
        .unwrap();
        refuse_prepared_resume(&tx, refused).unwrap();
        tx.commit().unwrap();
        assert!(
            registry
                .pane_chat_start(legacy)
                .unwrap()
                .unwrap()
                .candidate
                .is_none()
        );
        drop(registry);

        let path = directory.path().join("model.sqlite3");
        assert_eq!(schema::downgrade(&path, 46).unwrap(), Some(SCHEMA_VERSION));
        let registry = Registry::at(&path).unwrap();
        assert!(registry.pane_chat_start(legacy).unwrap().is_none());
        assert_eq!(
            registry.pane_chat_start(first_send).unwrap(),
            Some(Binding {
                current: source.id,
                candidate: Some(source)
            })
        );
        assert!(prepared_resume(&registry.db, prepared).unwrap().is_none());
    }

    #[test]
    fn downgrade_preserves_the_current_allocation_of_a_pending_resume() {
        let (directory, mut registry, pane, source) = fixture();
        let successor = TerminalId::new();
        let tx = registry.db.transaction().unwrap();
        ResumePane {
            pane,
            current: Some(source.id),
        }
        .record(&tx, &source, successor)
        .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            prepared_resume(&registry.db, successor).unwrap(),
            Some(false)
        );
        drop(registry);

        let path = directory.path().join("model.sqlite3");
        assert_eq!(schema::downgrade(&path, 46).unwrap(), Some(SCHEMA_VERSION));
        let registry = Registry::at(&path).unwrap();
        assert_eq!(
            registry.pane_chat_start(pane).unwrap(),
            Some(Binding {
                candidate: Some(source),
                current: successor,
            })
        );
        assert_eq!(
            registry.pane_chat_allocation(successor).unwrap(),
            Some(successor)
        );
        assert_eq!(prepared_resume(&registry.db, successor).unwrap(), None);
    }

    #[test]
    fn local_binding_survives_reopen_and_refuses_a_stale_writer() {
        let (directory, registry, card, source) = fixture();
        let path = directory.path().join("model.sqlite3");
        drop(registry);
        let mut registry = Registry::at(&path).unwrap();
        assert_eq!(
            registry.pane_chat_start(card).unwrap(),
            Some(Binding {
                candidate: Some(source.clone()),
                current: source.id
            })
        );
        assert!(
            registry.model().unwrap().views.is_empty(),
            "local ownership is not a shared view"
        );
        let mut successor = source.clone();
        successor.id = crate::model::TerminalId::new();
        assert!(
            !registry
                .bind_pane_chat_start(card, None, &successor)
                .unwrap()
        );
        assert!(
            registry
                .bind_pane_chat_start(
                    card,
                    Some(&Binding {
                        candidate: Some(source.clone()),
                        current: source.id
                    }),
                    &successor
                )
                .unwrap()
        );
        assert!(
            !registry
                .bind_pane_chat_start(
                    card,
                    Some(&Binding {
                        candidate: Some(source.clone()),
                        current: source.id
                    }),
                    &source
                )
                .unwrap()
        );
        assert_eq!(
            registry.pane_chat_start(card).unwrap(),
            Some(Binding {
                current: successor.id,
                candidate: Some(successor.clone())
            })
        );
        let other_pane = CardId::new();
        assert!(
            registry
                .bind_pane_chat_start(other_pane, None, &source)
                .is_err()
        );
        assert!(
            registry.pane_chat_start(other_pane).unwrap().is_none(),
            "allocation conflicts roll back the binding too"
        );

        let typed = TerminalId::new();
        let later = TerminalId::new();
        drop(
            registry
                .succeed(typed, successor.id, None, |_| false)
                .unwrap(),
        );
        drop(registry.succeed(later, typed, None, |_| false).unwrap());
        drop(
            registry
                .succeed(typed, successor.id, None, |_| {
                    unreachable!("already registered")
                })
                .unwrap(),
        );
        assert_eq!(
            registry.pane_chat_allocation(source.id).unwrap(),
            Some(later)
        );
        assert_eq!(registry.pane_chat_allocation(typed).unwrap(), Some(later));
        assert!(
            !registry
                .bind_pane_chat_start(
                    card,
                    Some(&Binding {
                        candidate: Some(successor),
                        current: typed
                    }),
                    &source
                )
                .unwrap()
        );
        drop(registry);
        assert_eq!(
            Registry::at(&path)
                .unwrap()
                .pane_chat_allocation(source.id)
                .unwrap(),
            Some(later)
        );
    }
    #[test]
    fn a_first_send_winning_during_typed_preflight_refuses_the_unbound_successor() {
        let (directory, mut registry, card, source) = fixture();
        let previous = registry.pane_chat_start(card).unwrap().unwrap();
        let mut winner = source.clone();
        winner.id = TerminalId::new();
        let mut competitor = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let rejected = TerminalId::new();
        let mut advanced = false;
        let result = registry.succeed(rejected, source.id, None, |_| {
            if !advanced {
                assert!(
                    competitor
                        .bind_pane_chat_start(card, Some(&previous), &winner)
                        .unwrap()
                );
                advanced = true;
            }
            false
        });
        assert!(advanced);
        assert!(
            result.is_err(),
            "a lost pane comparison must not authorize a new provider"
        );
        assert!(registry.session_lineage(rejected).unwrap().is_none());
        assert!(registry.pane_chat_allocation(rejected).unwrap().is_none());
        assert_eq!(
            registry.pane_chat_allocation(source.id).unwrap(),
            Some(winner.id)
        );
    }

    #[test]
    fn a_successor_is_starting_from_before_its_pane_moves_on_until_released() {
        let (_directory, mut registry, card, source) = fixture();
        let successor = TerminalId::new();
        let mut listed_before_commit = false;
        let succession = registry
            .succeed(successor, source.id, None, |_| {
                listed_before_commit = in_succession(successor);
                false
            })
            .unwrap();
        assert!(listed_before_commit);
        assert_eq!(
            registry.pane_chat_start(card).unwrap().unwrap().current,
            successor
        );
        assert!(in_succession(successor));
        assert!(
            registry
                .succeed(TerminalId::new(), source.id, None, |_| false)
                .is_err(),
            "a retry cannot replace a successor that may still start"
        );
        drop(succession);
        assert!(!in_succession(successor));
        let retry = TerminalId::new();
        drop(registry.succeed(retry, source.id, None, |_| false).unwrap());
        assert_eq!(
            registry.pane_chat_start(card).unwrap().unwrap().current,
            retry
        );
    }

    #[test]
    fn allocation_conflict_rolls_back_the_typed_successor_and_keeps_both_panes() {
        let (_directory, mut registry, card, source) = fixture();
        let other_card = CardId::new();
        let mut other = source.clone();
        other.id = TerminalId::new();
        assert!(
            registry
                .bind_pane_chat_start(other_card, None, &other)
                .unwrap()
        );
        assert!(
            registry
                .succeed(other.id, source.id, None, |_| false)
                .is_err()
        );
        assert!(registry.session_lineage(other.id).unwrap().is_none());
        assert!(
            !in_succession(other.id),
            "a refused succession is not starting"
        );
        assert_eq!(
            registry.pane_chat_start(card).unwrap().unwrap().current,
            source.id
        );
        assert_eq!(
            registry
                .pane_chat_start(other_card)
                .unwrap()
                .unwrap()
                .current,
            other.id
        );
    }

    /// A schema 27 daemon has no pane ownership to honor, so the rollback
    /// drops it; upgrading again starts with no pane owned, as the first
    /// upgrade did.
    #[test]
    fn rollback_drops_pane_ownership_and_a_reupgrade_starts_without_it() {
        let (directory, registry, card, source) = fixture();
        let path = directory.path().join("model.sqlite3");
        drop(registry);
        assert_eq!(
            Registry::downgrade_at(&path, 27).unwrap(),
            Some(SCHEMA_VERSION)
        );
        let db = rusqlite::Connection::open(&path).unwrap();
        assert_eq!(
            db.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap(),
            27
        );
        let tables: u32 = db
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name GLOB 'pane_chat_*'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0);
        drop(db);
        let mut registry = Registry::at(&path).unwrap();
        assert_eq!(registry.pane_chat_start(card).unwrap(), None);
        assert!(registry.bind_pane_chat_start(card, None, &source).unwrap());
    }
}
