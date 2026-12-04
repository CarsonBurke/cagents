//! Private pane allocation bindings survive requests, view removal and daemon
//! replacement. Local panes need no public shared view to retain their owner.
use super::*;
use crate::{
    chat::Session,
    model::{CardId, TerminalId},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::host) struct Binding {
    pub candidate: Session,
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
/// workspace writer that its allocation is still its pane's current one
/// (`validate_known_allocation`), so it is refused once a first send has
/// rebound the pane. A new daemon therefore starts with none listed.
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

pub(super) fn migrate_local_replacements(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE local_pane_chat_replacements(
             allocation TEXT PRIMARY KEY REFERENCES pane_chat_allocations(allocation) ON DELETE CASCADE,
             draft TEXT NOT NULL REFERENCES pane_chat_allocations(allocation) ON DELETE CASCADE
         ) STRICT, WITHOUT ROWID;
         CREATE INDEX pane_chat_allocations_by_pane ON pane_chat_allocations(pane, allocation);",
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

    /// Allocations that can still own work for this pane. A local source
    /// replacement fences earlier allocations and keeps their records.
    pub(in crate::host) fn pane_chat_allocations(
        &self,
        pane: CardId,
    ) -> Result<Vec<TerminalId>, String> {
        let mut statement = self
            .db
            .prepare_cached(
                "SELECT allocation FROM pane_chat_allocations WHERE pane=?1
                 AND allocation NOT IN (SELECT allocation FROM local_pane_chat_replacements)",
            )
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

    pub(in crate::host) fn local_chat_replacement(
        &self,
        source: TerminalId,
    ) -> Result<Option<TerminalId>, String> {
        local_replacement_in(&self.db, source)
    }

    pub(in crate::host) fn pane_chat_allocation_is_current(
        &mut self,
        allocation: TerminalId,
    ) -> Result<bool, String> {
        // Coordinate with the execution registry's separate SQLite connection,
        // not just this workspace writer's mutex. Capacity is already reserved.
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let current = allocation_in(&tx, allocation)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(current.is_none_or(|current| current == allocation))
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
        Ok(local_candidate_known(&self.db, pane, previous.candidate.id)?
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
        self.bind_allocation(pane, previous, candidate, local_draft, None)
    }

    pub(in crate::host) fn replace_local_chat_draft(
        &mut self,
        pane: CardId,
        previous: Option<&Binding>,
        source: TerminalId,
        draft: &Session,
    ) -> Result<bool, String> {
        self.bind_allocation(pane, previous, draft, Some(draft.id), Some(source))
    }

    fn bind_allocation(
        &mut self,
        pane: CardId,
        previous: Option<&Binding>,
        candidate: &Session,
        local_draft: Option<TerminalId>,
        replacing: Option<TerminalId>,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if local_draft.is_some()
            && !previous.is_some_and(|binding| {
                binding.current == candidate.id && binding.candidate == *candidate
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
            if let Some(source) = replacing {
                record_allocation(&tx, &source.to_string(), &pane.to_string())?;
                tx.execute(
                    "INSERT OR IGNORE INTO local_pane_chat_replacements(allocation, draft)
                     SELECT allocation, ?2 FROM pane_chat_allocations WHERE pane=?1 AND allocation<>?2",
                    params![pane.to_string(), current],
                )
                .map_err(|error| error.to_string())?;
            }
            if let Some(draft) = local_draft
                && match previous {
                    Some(previous) => local_candidate_known(&tx, pane, previous.candidate.id)?,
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

pub(super) fn local_replacement_in(
    db: &Connection,
    source: TerminalId,
) -> Result<Option<TerminalId>, String> {
    let draft: Option<String> = db
        .prepare_cached("SELECT draft FROM local_pane_chat_replacements WHERE allocation=?1")
        .and_then(|mut statement| statement.query_row([source.to_string()], |row| row.get(0)))
        .optional()
        .map_err(|error| error.to_string())?;
    draft
        .map(|draft| {
            draft
                .parse()
                .map_err(|_| "Stored local draft allocation is invalid".into())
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

pub(super) fn allocation_in(
    db: &Connection,
    allocation: TerminalId,
) -> Result<Option<TerminalId>, String> {
    let raw: Option<String> = db
        .query_row(
            "SELECT b.current_allocation FROM pane_chat_starts b
         JOIN pane_chat_allocations a ON a.pane=b.pane WHERE a.allocation=?1",
            [allocation.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    raw.map(|raw| {
        raw.parse()
            .map_err(|_| "Stored pane allocation is invalid".to_owned())
    })
    .transpose()
}

/// History opens a separate pane when the source is private or its local
/// pane already changed drafts. In-place succession needs that pane's owner.
pub(super) fn succession_owner_in(
    db: &Connection,
    source: TerminalId,
    from_history: bool,
) -> Result<Option<TerminalId>, String> {
    let owner: Option<(String, bool, bool)> = db
        .prepare_cached(
            "SELECT b.current_allocation,
                    EXISTS(SELECT 1 FROM local_pane_chat_replacements r WHERE r.allocation=a.allocation),
                    CASE WHEN ?2 THEN NOT EXISTS(SELECT 1 FROM panes p WHERE p.id=a.pane) ELSE 0 END
             FROM pane_chat_allocations a JOIN pane_chat_starts b ON b.pane=a.pane
             WHERE a.allocation=?1",
        )
        .and_then(|mut statement| {
            statement.query_row(params![source.to_string(), from_history], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
        })
        .optional()
        .map_err(|error| error.to_string())?;
    match owner {
        Some((_, true, _)) if !from_history => {
            Err("This pane moved on to another conversation. Nothing was started.".into())
        }
        Some((current, false, false)) => current
            .parse()
            .map(Some)
            .map_err(|_| "Stored pane allocation is invalid".into()),
        _ => Ok(None),
    }
}

pub(super) fn retained_owner(allocation: TerminalId) -> Result<bool, String> {
    use crate::daemon::holder_registry::{self as registry, Kind};
    for kind in [Kind::Native, Kind::Terminal] {
        let directory = registry::directory(kind)?;
        if registry::recovery_candidate(&registry::socket(&directory, allocation), kind)
            .map_err(|error| error.to_string())?
            .is_some()
        {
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
    fn local_binding_survives_reopen_and_refuses_a_stale_writer() {
        let (directory, registry, card, source) = fixture();
        let path = directory.path().join("model.sqlite3");
        drop(registry);
        let mut registry = Registry::at(&path).unwrap();
        assert_eq!(
            registry.pane_chat_start(card).unwrap(),
            Some(Binding {
                candidate: source.clone(),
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
                        candidate: source.clone(),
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
                        candidate: source.clone(),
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
                candidate: successor.clone()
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
                        candidate: successor,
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
