//! Private pane allocation bindings survive requests, view removal and daemon
//! replacement. Local panes need no public shared view to retain their owner.
use super::*;
use crate::{
    chat::Session,
    model::{CardId, TerminalId},
};

// No allocator issues the nil UUID. Keep the allocation history (including
// retained holders) after removing the shared view and its tombstones.
const RETIRED: TerminalId = TerminalId::from_uuid(Uuid::nil());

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
        binding_in(&self.db, pane)
    }

    /// Every allocation `pane` has held: its first-send candidates and each
    /// typed successor, the current one included.
    pub(in crate::host) fn pane_chat_allocations(
        &self,
        pane: CardId,
    ) -> Result<Vec<TerminalId>, String> {
        pane_allocations(&self.db, pane)
    }

    pub(in crate::host) fn pane_chat_allocation(
        &self,
        allocation: TerminalId,
    ) -> Result<Option<TerminalId>, String> {
        allocation_in(&self.db, allocation)
    }

    pub(in crate::host) fn pane_chat_allocation_is_current(
        &mut self,
        session: &Session,
        account_source: Option<(&Session, Option<&crate::daemon::holder_registry::Record>)>,
        may_start: bool,
        live: impl FnOnce(&[TerminalId]) -> bool,
    ) -> Result<bool, String> {
        // Coordinate with the execution registry's separate SQLite connection.
        // The caller already reserved capacity under the exact conversation.
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let binding = allocation_binding(&tx, session.id)?;
        if binding.is_some_and(|(_, current)| {
            current != session.id && !(current == RETIRED && session.proof.is_some())
        }) {
            return Ok(false);
        }
        if !may_start {
            return Ok(true);
        }
        let latest_only = session.proof.is_none();
        let predecessors = Self::predecessors_in(&tx, session.id)?;
        if latest_only && let Some((pane, _)) = binding {
            let typed = !predecessors.is_empty()
                || binding_in(&tx, pane)?.is_some_and(|binding| binding.candidate.id != session.id);
            if typed
                && !pane_accepts_resume(
                    &tx,
                    pane,
                    session,
                    &predecessors,
                    account_source.map(|(source, _)| source),
                )?
            {
                return Ok(false);
            }
        }
        if session.launch.session_id.is_some() || !predecessors.is_empty() || binding.is_some() {
            super::lineage::admit_chat_resume(
                &tx,
                session.id,
                account_source.and_then(|(_, closed_actor)| closed_actor),
                live,
            )?;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// The caller holds the workspace writer while checking the previous
    /// allocation's ownership. An independent writer cannot replace that basis.
    pub(in crate::host) fn bind_pane_chat_start(
        &mut self,
        pane: CardId,
        previous: Option<&Binding>,
        candidate: &Session,
    ) -> Result<bool, String> {
        let current = candidate.id.to_string();
        let candidate = serde_json::to_string(candidate).map_err(|error| error.to_string())?;
        let tx = self.db.transaction().map_err(|error| error.to_string())?;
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
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(changed == 1)
    }
}

fn binding_in(db: &Connection, pane: CardId) -> Result<Option<Binding>, String> {
    let raw: Option<(String, String)> = db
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

pub(super) fn retire_pane(db: &Connection, pane: CardId) -> Result<(), String> {
    db.prepare_cached("UPDATE pane_chat_starts SET current_allocation=?2 WHERE pane=?1")
        .and_then(|mut statement| statement.execute(params![pane.to_string(), RETIRED.to_string()]))
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn pane_accepts_resume(
    db: &Connection,
    pane: CardId,
    session: &Session,
    predecessors: &std::collections::BTreeSet<TerminalId>,
    account_source: Option<&Session>,
) -> Result<bool, String> {
    let shown = match published_resource(db, pane)? {
        Some(Some(shown)) => shown,
        Some(None) => return Ok(false),
        None => return Ok(!views::store::is_retired(db, pane)?),
    };
    let recorded = shown == session.id || predecessors.contains(&shown);
    let saved = views::store::saved_chat_pane(db, shown)?.filter(|saved| saved.id == pane);
    let Some(crate::workspace_model::views::Pane {
        kind: crate::model::CardKind::Chat(mut saved),
        ..
    }) = saved
    else {
        return Ok(recorded);
    };
    // Legacy forks have no recorded predecessor. Accept an older allocation
    // of this pane only when it still shows the same named conversation.
    let legacy = predecessors.is_empty()
        && session.launch.session_id.is_some()
        && saved.launch.session_id == session.launch.session_id
        && allocation_binding(db, shown)?.is_some_and(|(owner, _)| owner == pane);
    if !recorded && !legacy {
        return Ok(false);
    }
    let unnamed = saved.has_unnamed_retained_claude_actor();
    saved.reset_owned_codex_listener();
    let mut expected = account_source
        .filter(|source| source.id == shown)
        .unwrap_or(session)
        .clone();
    expected.reset_owned_codex_listener();
    Ok(saved.launch.provider == expected.launch.provider
        && saved.launch.recipe == expected.launch.recipe
        && (unnamed || saved.launch.session_id == expected.launch.session_id))
}

/// Prefer the actual published chat, including a legacy pane or a pane
/// that reopened a descriptor previously allocated to another pane.
pub(super) fn resume_pane(
    db: &Connection,
    source: TerminalId,
    members: &[TerminalId],
) -> Result<Option<CardId>, String> {
    if let Some(pane) = views::store::chat_pane(db, source)? {
        return Ok(Some(pane));
    }
    let Some((pane, current)) = allocation_binding(db, source)? else {
        return Ok(None);
    };
    let attached = match published_resource(db, pane)? {
        Some(Some(shown)) => Registry::predecessors_in(db, source)?.contains(&shown),
        Some(None) => false,
        None => members.contains(&current) && !views::store::is_retired(db, pane)?,
    };
    Ok(attached.then_some(pane))
}

/// Publish the successor atomically with its lineage. A pane can present
/// a predecessor that the allocation table must still associate elsewhere.
pub(super) fn bind_resume(
    tx: &rusqlite::Transaction<'_>,
    pane: CardId,
    source: &Session,
    successor: TerminalId,
) -> Result<(), String> {
    let pane = pane.to_string();
    let successor = successor.to_string();
    tx.execute(
        "INSERT INTO pane_chat_starts(pane,candidate,current_allocation) VALUES(?1,?2,?3)
         ON CONFLICT(pane) DO UPDATE SET current_allocation=excluded.current_allocation",
        params![
            pane,
            serde_json::to_string(source).map_err(|error| error.to_string())?,
            successor
        ],
    )
    .map_err(|error| error.to_string())?;
    if allocation_binding(tx, source.id)?.is_none() {
        record_allocation(tx, &source.id.to_string(), &pane)?;
    }
    record_allocation(tx, &successor, &pane)
}

pub(super) fn current_for_pane(
    db: &Connection,
    pane: CardId,
) -> Result<Option<TerminalId>, String> {
    db.prepare_cached("SELECT current_allocation FROM pane_chat_starts WHERE pane=?1")
        .and_then(|mut statement| {
            statement
                .query_row([pane.to_string()], |row| row.get::<_, String>(0))
                .optional()
        })
        .map_err(|error| error.to_string())?
        .map(|raw| {
            raw.parse()
                .map_err(|_| "Stored pane allocation is invalid".to_owned())
        })
        .transpose()
}

/// An absent row is a local or closed pane. A row without a chat or
/// terminal resource is a published pane that no longer shows the conversation.
fn published_resource(db: &Connection, pane: CardId) -> Result<Option<Option<TerminalId>>, String> {
    db.prepare_cached(
        "SELECT CASE WHEN kind IN ('chat', 'terminal') THEN resource END FROM panes WHERE id=?1",
    )
    .and_then(|mut statement| {
        statement
            .query_row([pane.to_string()], |row| row.get::<_, Option<String>>(0))
            .optional()
    })
    .map_err(|error| error.to_string())?
    .map(|raw| {
        raw.map(|raw| {
            raw.parse()
                .map_err(|_| "Stored pane source is invalid".to_owned())
        })
        .transpose()
    })
    .transpose()
}

pub(super) fn allocation_in(
    db: &Connection,
    allocation: TerminalId,
) -> Result<Option<TerminalId>, String> {
    Ok(allocation_binding(db, allocation)?
        .map(|(_, current)| current)
        .filter(|current| *current != RETIRED))
}

fn allocation_binding(
    db: &Connection,
    allocation: TerminalId,
) -> Result<Option<(CardId, TerminalId)>, String> {
    db.prepare_cached(
        "SELECT b.pane,b.current_allocation FROM pane_chat_starts b
         JOIN pane_chat_allocations a ON a.pane=b.pane WHERE a.allocation=?1",
    )
    .and_then(|mut statement| {
        statement
            .query_row([allocation.to_string()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .optional()
    })
    .map_err(|error| error.to_string())?
    .map(|(pane, current)| {
        Ok((
            pane.parse().map_err(|_| "Stored pane ID is invalid")?,
            current
                .parse()
                .map_err(|_| "Stored pane allocation is invalid")?,
        ))
    })
    .transpose()
}

fn pane_allocations(db: &Connection, pane: CardId) -> Result<Vec<TerminalId>, String> {
    let mut statement = db
        .prepare_cached("SELECT allocation FROM pane_chat_allocations WHERE pane=?1")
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

/// A late start can outlive the daemon that prepared it. Verify the
/// record's boot, and use the retained actor's full survivor census when
/// its helper exited without clearing the discovery record.
pub(super) fn resume_retained_owner(
    allocation: TerminalId,
    closed_actor: Option<&crate::daemon::holder_registry::Record>,
) -> Result<bool, String> {
    use crate::daemon::holder_registry::{self as registry, Kind};
    for kind in [Kind::Native, Kind::Terminal] {
        let directory = registry::directory(kind)?;
        let socket = registry::socket(&directory, allocation);
        let Some(record) =
            registry::execution_record(&socket).map_err(|error| error.to_string())?
        else {
            continue;
        };
        let boot = crate::daemon::read_boot_id().map_err(|error| error.to_string())?;
        if !record.boot.as_str().is_empty() && record.boot != boot {
            continue;
        }
        let Some(record) = registry::recovery_candidate(&socket, kind)? else {
            continue;
        };
        if kind == Kind::Native {
            // An idle account switch may leave its exact closed helper
            // available to serve the final snapshot.
            if Some(&record) == closed_actor {
                continue;
            }
            // Use the same survivor census as native-holder retirement.
            // A missing PID alone is insufficient on either provider.
            if crate::chat::runtime::retained_actor_abandoned(&record.holder, &record.root)? {
                continue;
            }
        }
        return Ok(true);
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
    if predecessor == RETIRED || successor == RETIRED {
        return Err("A nil allocation cannot succeed a pane chat".into());
    }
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
    if allocation == RETIRED.to_string() {
        return Err("A nil allocation cannot own a pane chat".into());
    }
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
