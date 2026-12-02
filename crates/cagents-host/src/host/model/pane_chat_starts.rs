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
/// (`validate_known_allocation`), so it is refused once a source edit or
/// first send has moved the pane on. A new daemon starts with none listed.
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

pub(super) fn migrate_resume_claims(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "ALTER TABLE pane_chat_starts ADD COLUMN local_source_known INTEGER NOT NULL
             DEFAULT 0 CHECK(local_source_known IN (0, 1));
         ALTER TABLE pane_chat_allocations ADD COLUMN first_send TEXT;
         CREATE TABLE prepared_pane_chat_resumes(
             allocation TEXT PRIMARY KEY REFERENCES pane_chat_allocations(allocation) ON DELETE CASCADE,
             pane TEXT NOT NULL REFERENCES pane_chat_starts(pane) ON DELETE CASCADE,
             revoked INTEGER NOT NULL DEFAULT 0 CHECK(revoked IN (0, 1))
         ) STRICT;
         CREATE INDEX prepared_pane_chat_resumes_by_pane
             ON prepared_pane_chat_resumes(pane) WHERE revoked=0;
         CREATE TRIGGER revoke_prepared_pane_chat_resume_on_update
         AFTER UPDATE OF kind, resource, descriptor ON panes
         WHEN OLD.kind IS NOT NEW.kind OR OLD.resource IS NOT NEW.resource
             OR (OLD.kind='chat' AND NEW.kind='chat' AND (
                 OLD.provider IS NOT NEW.provider OR
                 json_extract(OLD.descriptor, '$.launch.recipe')
                     IS NOT json_extract(NEW.descriptor, '$.launch.recipe')
             ))
         BEGIN
             UPDATE prepared_pane_chat_resumes SET revoked=1
             WHERE pane=OLD.id AND revoked=0 AND (
                 allocation IS NOT NEW.resource OR (
                     OLD.resource IS NEW.resource AND OLD.kind='chat' AND NEW.kind='chat'
                     AND (OLD.provider IS NOT NEW.provider
                         OR json_extract(NEW.descriptor, '$.proof') IS NULL)
                 )
             );
         END;
         CREATE TRIGGER revoke_prepared_pane_chat_resume_on_delete
         AFTER DELETE ON panes
         BEGIN
             UPDATE prepared_pane_chat_resumes SET revoked=1 WHERE pane=OLD.id AND revoked=0;
         END;",
    )
    .map_err(|error| error.to_string())
}

pub(super) fn downgrade_resume_claims(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "DROP TRIGGER revoke_prepared_pane_chat_resume_on_update;
         DROP TRIGGER revoke_prepared_pane_chat_resume_on_delete;
         DROP TABLE prepared_pane_chat_resumes;
         ALTER TABLE pane_chat_allocations DROP COLUMN first_send;
         ALTER TABLE pane_chat_starts DROP COLUMN local_source_known;",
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

    /// Every allocation `pane` has held: its first-send candidates and each
    /// typed successor, the current one included.
    pub(in crate::host) fn pane_chat_allocations(
        &self,
        pane: CardId,
    ) -> Result<Vec<TerminalId>, String> {
        let mut statement = self
            .db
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

    #[cfg(test)]
    fn pane_chat_allocation(&self, allocation: TerminalId) -> Result<Option<TerminalId>, String> {
        allocation_in(&self.db, allocation)
    }

    pub(in crate::host) fn pane_chat_allocation_is_current(
        &mut self,
        allocation: TerminalId,
        proofless: bool,
    ) -> Result<bool, String> {
        // Coordinate with the execution registry's separate SQLite connection,
        // not just this workspace writer's mutex. Capacity is already reserved.
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let current = allocation_in(&tx, allocation)?;
        let allowed = match current {
            None => true,
            Some(current) if current != allocation => false,
            Some(_) => match prepared_revoked(&tx, allocation)? {
                Some(revoked) => !revoked,
                // An older daemon did not record its pending requests.
                None if proofless => !matches!(placement_in(&tx, allocation)?, Placement::Detached),
                None => true,
            },
        };
        tx.commit().map_err(|error| error.to_string())?;
        Ok(allowed)
    }

    pub(in crate::host) fn has_prepared_pane_chat_resume(
        &self,
        allocation: TerminalId,
    ) -> Result<bool, String> {
        Ok(prepared_revoked(&self.db, allocation)? == Some(false))
    }

    /// Older local bindings lack the original draft ID. They cannot tell a
    /// fresh draft from a copy of the first send that made the binding.
    pub(in crate::host) fn can_replace_local_draft(
        &self,
        pane: CardId,
        source: TerminalId,
    ) -> Result<bool, String> {
        self.db
            .prepare_cached(
                "SELECT local_source_known AND NOT EXISTS (
                     SELECT 1 FROM pane_chat_allocations WHERE allocation=?2
                 ) FROM pane_chat_starts WHERE pane=?1",
            )
            .and_then(|mut statement| {
                statement.query_row(params![pane.to_string(), source.to_string()], |row| {
                    row.get(0)
                })
            })
            .map_err(|error| error.to_string())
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
        local_source: Option<TerminalId>,
    ) -> Result<bool, String> {
        let current = candidate.id.to_string();
        let candidate = serde_json::to_string(candidate).map_err(|error| error.to_string())?;
        let tx = self.db.transaction().map_err(|error| error.to_string())?;
        let changed = match previous {
            Some(previous) => tx.execute(
                "UPDATE pane_chat_starts SET candidate=?1,current_allocation=?4,
                 local_source_known=local_source_known AND ?6
                 WHERE pane=?2 AND candidate=?3 AND current_allocation=?5",
                params![
                    candidate,
                    pane.to_string(),
                    serde_json::to_string(&previous.candidate).map_err(|error| error.to_string())?,
                    current,
                    previous.current.to_string(),
                    local_source.is_some()
                ],
            ),
            None => tx.execute(
                "INSERT OR IGNORE INTO pane_chat_starts(pane,candidate,current_allocation,local_source_known)
                 VALUES(?1,?2,?3,?4)",
                params![pane.to_string(), candidate, current, local_source.is_some()],
            ),
        }
        .map_err(|error| error.to_string())?;
        if changed == 1 {
            let pane = pane.to_string();
            record_allocation(&tx, &current, &pane, Some(&current))?;
            if let Some(source) = local_source {
                // Remember the consumed draft, including copies waiting to send.
                record_allocation(&tx, &source.to_string(), &pane, Some(&current))?;
            }
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(changed == 1)
    }
}

enum Placement {
    Unbound,
    Local(TerminalId),
    Published {
        current: TerminalId,
        shown: TerminalId,
    },
    Detached,
}

fn placement_in(db: &Connection, allocation: TerminalId) -> Result<Placement, String> {
    let stored = db
        .prepare_cached(
            "SELECT b.pane, b.current_allocation, p.id, shown.allocation
             FROM pane_chat_allocations a JOIN pane_chat_starts b ON b.pane=a.pane
             LEFT JOIN panes p ON p.id=b.pane
             LEFT JOIN pane_chat_allocations shown
               ON shown.pane=p.id AND shown.allocation=p.resource AND p.kind IN ('chat', 'terminal')
             WHERE a.allocation=?1",
        )
        .and_then(|mut statement| {
            statement
                .query_row([allocation.to_string()], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?.is_some(),
                        row.get::<_, Option<String>>(3)?,
                    ))
                })
                .optional()
        })
        .map_err(|error| error.to_string())?;
    let Some((pane, current, published, shown)) = stored else {
        return Ok(Placement::Unbound);
    };
    let current = current
        .parse()
        .map_err(|_| "Stored pane allocation is invalid")?;
    if let Some(shown) = shown {
        return Ok(Placement::Published {
            current,
            shown: shown
                .parse()
                .map_err(|_| "Stored pane allocation is invalid")?,
        });
    }
    let pane = pane.parse().map_err(|_| "Stored pane ID is invalid")?;
    if published || views::store::is_retired(db, pane)? {
        Ok(Placement::Detached)
    } else {
        Ok(Placement::Local(current))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Advancement {
    Independent,
    Bound(TerminalId),
    FirstBinding(CardId),
}

impl Advancement {
    pub(super) fn current(self, predecessor: TerminalId) -> TerminalId {
        match self {
            Self::Bound(current) => current,
            _ => predecessor,
        }
    }

    pub(super) fn apply(
        self,
        tx: &rusqlite::Transaction<'_>,
        predecessor: TerminalId,
        successor: TerminalId,
    ) -> Result<(), String> {
        match self {
            Self::Independent => return Ok(()),
            Self::Bound(current) => {
                if advance(tx, current, successor)? == 1 {
                    return Ok(());
                }
            }
            Self::FirstBinding(pane) => {
                let saved = views::store::saved_chat_pane(tx, predecessor)?;
                if let Some(crate::workspace_model::views::Pane {
                    kind: crate::model::CardKind::Chat(source),
                    ..
                }) = saved.filter(|saved| saved.id == pane)
                {
                    let pane = pane.to_string();
                    let successor = successor.to_string();
                    tx.execute(
                        "INSERT INTO pane_chat_starts(pane,candidate,current_allocation)
                         VALUES(?1,?2,?3)",
                        params![
                            pane,
                            serde_json::to_string(&source).map_err(|e| e.to_string())?,
                            successor
                        ],
                    )
                    .map_err(|error| error.to_string())?;
                    let first = source.id.to_string();
                    record_allocation(tx, &first, &pane, Some(&first))?;
                    record_allocation(tx, &successor, &pane, Some(&first))?;
                    return Ok(());
                }
            }
        }
        Err("This pane changed while its successor was being prepared".into())
    }
}

pub(super) fn existing_binding(
    db: &Connection,
    predecessor: TerminalId,
) -> Result<Advancement, String> {
    Ok(allocation_in(db, predecessor)?.map_or(Advancement::Independent, Advancement::Bound))
}

/// A history resume must leave the pane's newer conversation alone. A pane
/// imported without a first send still owns the exact chat it presents.
pub(super) fn resume_binding(
    db: &Connection,
    predecessor: TerminalId,
) -> Result<Advancement, String> {
    match placement_in(db, predecessor)? {
        Placement::Local(current) if same_binding(db, predecessor, current)? != Some(false) => {
            Ok(Advancement::Bound(current))
        }
        Placement::Published { current, shown }
            if same_binding(db, current, shown)? != Some(false)
                && match same_binding(db, predecessor, current)? {
                    Some(same) => same,
                    None => {
                        predecessor == shown
                            || predecessor == current
                            || Registry::predecessors_in(db, current)?.contains(&predecessor)
                    }
                } =>
        {
            Ok(Advancement::Bound(current))
        }
        Placement::Unbound => {
            let pane = views::store::chat_pane(db, predecessor)?;
            if let Some(pane) = pane {
                let bound: bool = db
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM pane_chat_starts WHERE pane=?1)",
                        [pane.to_string()],
                        |row| row.get(0),
                    )
                    .map_err(|error| error.to_string())?;
                if !bound {
                    return Ok(Advancement::FirstBinding(pane));
                }
            }
            Ok(Advancement::Independent)
        }
        _ => Ok(Advancement::Independent),
    }
}

/// Allocations from the same first send share a pane even if a typed
/// succession had to split their execution lineages. Old rows lack this
/// boundary, so callers preserve their pre-upgrade ownership checks.
fn same_binding(db: &Connection, a: TerminalId, b: TerminalId) -> Result<Option<bool>, String> {
    db.prepare_cached(
        "SELECT CASE WHEN a.first_send IS NULL AND b.first_send IS NULL THEN NULL
                     ELSE a.first_send IS b.first_send END
         FROM pane_chat_allocations a, pane_chat_allocations b
         WHERE a.allocation=?1 AND b.allocation=?2",
    )
    .and_then(|mut statement| {
        statement.query_row(params![a.to_string(), b.to_string()], |row| row.get(0))
    })
    .map_err(|error| error.to_string())
}

fn prepared_revoked(db: &Connection, allocation: TerminalId) -> Result<Option<bool>, String> {
    db.prepare_cached("SELECT revoked FROM prepared_pane_chat_resumes WHERE allocation=?1")
        .and_then(|mut statement| {
            statement
                .query_row([allocation.to_string()], |row| row.get(0))
                .optional()
        })
        .map_err(|error| error.to_string())
}

/// Persist a published preparation before its daemon request returns. A
/// later pane edit revokes it even if the pane returns to the original source.
pub(super) fn record_prepared_resume(
    tx: &rusqlite::Transaction<'_>,
    successor: TerminalId,
) -> Result<(), String> {
    tx.execute(
        "INSERT INTO prepared_pane_chat_resumes(allocation,pane)
         SELECT a.allocation,a.pane FROM pane_chat_allocations a
         JOIN panes p ON p.id=a.pane WHERE a.allocation=?1",
        [successor.to_string()],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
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
        let first_send: Option<String> = tx
            .query_row(
                "SELECT first_send FROM pane_chat_allocations WHERE allocation=?1",
                [predecessor.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        record_allocation(tx, &successor.to_string(), &pane, first_send.as_deref())?;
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
    first_send: Option<&str>,
) -> Result<(), String> {
    tx.execute(
        "INSERT OR IGNORE INTO pane_chat_allocations(allocation,pane,first_send) VALUES(?1,?2,?3)",
        params![allocation, pane, first_send],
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
