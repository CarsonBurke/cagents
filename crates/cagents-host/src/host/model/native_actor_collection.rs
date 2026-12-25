//! Collect retained actor census rows that nothing can ask about again.
//!
//! An ownership row, with its retirement and semantic cursor, is evidence
//! about one helper. Once that helper's processes have certainly ended (a
//! kernel boot change, or a committed retirement in this boot) and no saved
//! pane, agent or update record names its allocation, every reader that could
//! consult the row asks by an allocation nothing will present again, or skips
//! ended owners. The row is then collected.
use super::{Registry, schema};
use crate::model::{BootId, TerminalId};
use rusqlite::params;
use std::collections::BTreeSet;
use uuid::Uuid;

/// At most this many actors are collected in one transaction, so a backlog
/// drains over a few passes instead of holding the writer.
pub(in crate::host) const BATCH: usize = 512;

/// One census row whose owner has ended and that no console relaunch holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::host) struct Ended {
    pub(in crate::host) actor: Uuid,
    pub(in crate::host) allocation: TerminalId,
    /// The owner ran in the current boot, so its runtime receipts may still
    /// exist; earlier boots' receipts went with their runtime directory.
    pub(in crate::host) owner: Option<super::NativeActorOwnership>,
}

impl Registry {
    /// Census rows whose owner certainly ended: every row of an earlier
    /// kernel boot, and this boot's rows with a committed retirement. A
    /// console relaunch still names its actor, so that row stays.
    pub(in crate::host) fn ended_native_actors(&self, boot: &BootId) -> Result<Vec<Ended>, String> {
        let mut statement = self
            .db
            .prepare(
                "SELECT o.actor, o.allocation, o.boot = ?1, CASE WHEN o.boot = ?1 THEN o.ownership END
                 FROM native_actor_ownerships o
                 WHERE o.allocation IS NOT NULL AND o.boot IS NOT NULL
                   AND (o.boot <> ?1
                        OR EXISTS(SELECT 1 FROM native_actor_retirements r WHERE r.actor = o.actor))
                   AND NOT EXISTS(SELECT 1 FROM console_relaunches c WHERE c.actor = o.actor)
                 ORDER BY o.actor",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([boot.as_str()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .map_err(|error| error.to_string())?;
        let mut ended = Vec::new();
        for row in rows {
            let (actor, allocation, current, ownership) = row.map_err(|error| error.to_string())?;
            // A row this pass cannot read is left for the readers that refuse it.
            let (Ok(actor), Ok(allocation)) = (Uuid::parse_str(&actor), allocation.parse()) else {
                continue;
            };
            let owner = match ownership.filter(|_| current) {
                Some(encoded) => {
                    match serde_json::from_str::<super::NativeActorOwnership>(&encoded) {
                        Ok(owner) if owner.actor() == actor => Some(owner),
                        _ => continue,
                    }
                }
                None if current => continue,
                None => None,
            };
            ended.push(Ended {
                actor,
                allocation,
                owner,
            });
        }
        Ok(ended)
    }

    /// Deletes these ended actors' census rows, retirements and cursors in
    /// one transaction, unless the model changed since `sequence`, when the
    /// caller read the saved session inventory that cleared them. Each row is
    /// checked again here, so a row that gained a console relaunch, or one
    /// that never ended, stays. Returns the actors whose rows it removed.
    pub(in crate::host) fn collect_native_actors(
        &self,
        boot: &BootId,
        sequence: u64,
        actors: &[Uuid],
    ) -> Result<Vec<Uuid>, String> {
        if actors.is_empty() {
            return Ok(Vec::new());
        }
        let tx = rusqlite::Transaction::new_unchecked(
            &self.db,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(|error| error.to_string())?;
        schema::require_current_with_cache(&tx, &self.validated_schema_cookie)?;
        if self.saved_session_inventory_sequence()? != sequence {
            return Ok(Vec::new());
        }
        let mut removed = Vec::new();
        {
            let mut ended = tx
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM native_actor_ownerships o
                     WHERE o.actor = ?1 AND o.allocation IS NOT NULL AND o.boot IS NOT NULL
                       AND (o.boot <> ?2
                            OR EXISTS(SELECT 1 FROM native_actor_retirements r WHERE r.actor = o.actor))
                       AND NOT EXISTS(SELECT 1 FROM console_relaunches c WHERE c.actor = o.actor))",
                )
                .map_err(|error| error.to_string())?;
            for &id in actors.iter().take(BATCH) {
                let actor = id.to_string();
                if !ended
                    .query_row(params![actor, boot.as_str()], |row| row.get::<_, bool>(0))
                    .map_err(|error| error.to_string())?
                {
                    continue;
                }
                tx.execute(
                    "DELETE FROM native_actor_retirements WHERE actor = ?1",
                    [&actor],
                )
                .map_err(|error| error.to_string())?;
                tx.execute(
                    "DELETE FROM native_actor_cursors WHERE actor = ?1",
                    [&actor],
                )
                .map_err(|error| error.to_string())?;
                if tx
                    .execute(
                        "DELETE FROM native_actor_ownerships WHERE actor = ?1",
                        [&actor],
                    )
                    .map_err(|error| error.to_string())?
                    == 1
                {
                    removed.push(id);
                }
            }
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(removed)
    }
}

/// The ended actors a pass may collect: those whose allocation `referenced`
/// does not contain, and that an earlier pass also found unreferenced, so an
/// allocation a window has only just stopped naming is not collected in the
/// same pass. `unreferenced` carries those actors from one pass to the next.
/// At most [`BATCH`] are returned; the rest wait in `unreferenced`.
pub(in crate::host) fn collectable(
    ended: Vec<Ended>,
    referenced: &BTreeSet<TerminalId>,
    unreferenced: &mut BTreeSet<Uuid>,
) -> Vec<Ended> {
    let earlier = std::mem::take(unreferenced);
    let mut collectable = Vec::new();
    for actor in ended {
        if referenced.contains(&actor.allocation) {
            continue;
        }
        unreferenced.insert(actor.actor);
        if earlier.contains(&actor.actor) && collectable.len() < BATCH {
            collectable.push(actor);
        }
    }
    collectable
}

#[cfg(test)]
mod tests {
    use super::super::{ActorCensus, SCHEMA_VERSION, native_actor_retirement::tests::fixture};
    use super::*;

    /// Registers one installed actor whose owner ran in `boot`, optionally
    /// retired, and returns it with its allocation.
    fn actor(
        registry: &mut Registry,
        root: &std::path::Path,
        boot: &str,
        retired: bool,
    ) -> (Uuid, TerminalId) {
        let (actor, mut owner, mut source, scope) = fixture(root);
        owner.boot = boot.into();
        source.proof.as_mut().unwrap().boot_id = boot.into();
        registry
            .register_native_actor_ownership(actor, &owner, &source, Ok(&scope))
            .unwrap();
        if retired {
            registry
                .commit_native_actor_retirement(actor, &owner, &source, Ok(&scope), None)
                .unwrap();
        }
        (actor, source.id)
    }

    fn count(registry: &Registry, table: &str, actor: Uuid) -> u32 {
        registry
            .db
            .query_row(
                &format!("SELECT count(*) FROM {table} WHERE actor=?1"),
                [actor.to_string()],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn relaunch(registry: &Registry, actor: Uuid) {
        let agent = Uuid::new_v4().to_string();
        registry
            .db
            .execute(
                "INSERT INTO agents(id,origin,record,session_id,closed) VALUES(?1,'test','{}',NULL,0)",
                [&agent],
            )
            .unwrap();
        registry
            .db
            .execute(
                "INSERT INTO console_relaunches(actor,agent,record) VALUES(?1,?2,'{}')",
                [actor.to_string(), agent],
            )
            .unwrap();
    }

    #[test]
    fn ended_actors_are_earlier_boots_and_this_boots_retirements() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let mut registry = Registry::at(&directory.path().join("registry")).unwrap();
        let root = directory.path();
        let (earlier, earlier_allocation) = actor(&mut registry, root, "earlier", false);
        let (retired, retired_allocation) = actor(&mut registry, root, "boot", true);
        let (running, _) = actor(&mut registry, root, "boot", false);
        let (relaunching, _) = actor(&mut registry, root, "earlier", true);
        relaunch(&registry, relaunching);

        let mut ended = registry.ended_native_actors(&"boot".into()).unwrap();
        ended.sort_by_key(|ended| ended.actor);
        let mut expected = vec![
            (earlier, earlier_allocation, false),
            (retired, retired_allocation, true),
        ];
        expected.sort_by_key(|expected| expected.0);
        assert_eq!(
            ended
                .iter()
                .map(|ended| (ended.actor, ended.allocation, ended.owner.is_some()))
                .collect::<Vec<_>>(),
            expected
        );
        assert!(!ended.iter().any(|ended| ended.actor == running));
    }

    #[test]
    fn only_actors_unreferenced_in_two_passes_are_collectable() {
        let ended = |actor: Uuid, allocation: TerminalId| Ended {
            actor,
            allocation,
            owner: None,
        };
        let (saved, unsaved) = (TerminalId::new(), TerminalId::new());
        let (kept, collected) = (Uuid::new_v4(), Uuid::new_v4());
        let referenced = BTreeSet::from([saved]);
        let mut unreferenced = BTreeSet::new();
        let pass = || vec![ended(kept, saved), ended(collected, unsaved)];
        assert!(collectable(pass(), &referenced, &mut unreferenced).is_empty());
        assert_eq!(unreferenced, BTreeSet::from([collected]));
        assert_eq!(
            collectable(pass(), &referenced, &mut unreferenced),
            vec![ended(collected, unsaved)]
        );
        // A window that names the allocation again restarts the wait.
        let referenced = BTreeSet::from([saved, unsaved]);
        assert!(collectable(pass(), &referenced, &mut unreferenced).is_empty());
        assert!(unreferenced.is_empty());
        // A backlog is collected a batch at a time; the rest stay remembered.
        let backlog = (0..BATCH + 3)
            .map(|_| ended(Uuid::new_v4(), TerminalId::new()))
            .collect::<Vec<_>>();
        let mut unreferenced = BTreeSet::new();
        collectable(backlog.clone(), &BTreeSet::new(), &mut unreferenced);
        assert_eq!(
            collectable(backlog, &BTreeSet::new(), &mut unreferenced).len(),
            BATCH
        );
        assert_eq!(unreferenced.len(), BATCH + 3);
    }

    #[test]
    fn collection_removes_each_ended_actors_rows_unless_the_model_changed() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let mut registry = Registry::at(&directory.path().join("registry")).unwrap();
        let root = directory.path();
        let (earlier, _) = actor(&mut registry, root, "earlier", true);
        let (retired, _) = actor(&mut registry, root, "boot", true);
        let (running, _) = actor(&mut registry, root, "boot", false);
        let (relaunching, _) = actor(&mut registry, root, "earlier", true);
        registry
            .db
            .execute(
                "INSERT INTO native_actor_cursors(actor,owner,sequence,digest) VALUES(?1,'owner',3,x'00')",
                [earlier.to_string()],
            )
            .unwrap();
        let boot = "boot".into();
        let sequence = registry.saved_session_inventory_sequence().unwrap();
        // The inventory read before this edit no longer describes the model.
        registry
            .db
            .execute("UPDATE metadata SET sequence=sequence+1", [])
            .unwrap();
        let all = [earlier, retired, running, relaunching];
        assert_eq!(
            registry
                .collect_native_actors(&boot, sequence, &all)
                .unwrap(),
            Vec::<Uuid>::new()
        );
        assert_eq!(count(&registry, "native_actor_ownerships", earlier), 1);

        // A relaunch recorded after the candidates were chosen keeps its actor.
        relaunch(&registry, relaunching);
        let sequence = registry.saved_session_inventory_sequence().unwrap();
        assert_eq!(
            registry
                .collect_native_actors(&boot, sequence, &all)
                .unwrap(),
            [earlier, retired]
        );
        for gone in [earlier, retired] {
            for table in [
                "native_actor_ownerships",
                "native_actor_retirements",
                "native_actor_cursors",
            ] {
                assert_eq!(count(&registry, table, gone), 0, "{table}");
            }
        }
        assert_eq!(count(&registry, "native_actor_ownerships", running), 1);
        assert_eq!(count(&registry, "native_actor_ownerships", relaunching), 1);
        assert_eq!(count(&registry, "native_actor_retirements", relaunching), 1);
    }

    #[test]
    fn census_reads_use_the_allocation_and_boot_indexes_and_still_see_damaged_rows() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let mut registry = Registry::at(&directory.path().join("registry")).unwrap();
        let root = directory.path();
        let (_, allocation) = actor(&mut registry, root, "boot", false);
        let (other, _) = actor(&mut registry, root, "earlier", false);
        let boot = "boot".into();
        let plan = |sql: &str| -> String {
            let mut statement = registry
                .db
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap();
            statement
                .query_map(params!["", 128, "key"], |row| row.get::<_, String>(3))
                .unwrap()
                .map(Result::unwrap)
                .collect::<Vec<_>>()
                .join("; ")
        };
        // The pages, not a simpler query: ordering by actor must not lead
        // SQLite to walk the primary key and evaluate every row's JSON.
        use super::super::native_actor_retirement::{
            CENSUS_PAGE_BY_ALLOCATION, CENSUS_PAGE_BY_BOOT,
        };
        for (sql, index) in [
            (
                CENSUS_PAGE_BY_ALLOCATION,
                "native_actor_ownerships_by_allocation",
            ),
            (CENSUS_PAGE_BY_BOOT, "native_actor_ownerships_by_boot"),
        ] {
            let plan = plan(sql);
            assert!(plan.contains(index), "{plan}");
        }
        assert_eq!(
            registry
                .native_actor_ownership_page(None, 128, ActorCensus::Allocation(allocation))
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            registry
                .native_actor_ownership_page(None, 128, ActorCensus::Boot(&boot))
                .unwrap()
                .len(),
            1
        );
        // A row that is not JSON names no allocation or boot, and every
        // filtered read still refuses it.
        registry
            .db
            .execute(
                "UPDATE native_actor_ownerships SET ownership='{' WHERE actor=?1",
                [other.to_string()],
            )
            .unwrap();
        assert!(
            registry
                .native_actor_ownership_page(None, 128, ActorCensus::Allocation(allocation))
                .is_err()
        );
        assert!(
            registry
                .native_actor_ownership_page(None, 128, ActorCensus::Boot(&boot))
                .is_err()
        );
        assert!(registry.ended_native_actors(&boot).unwrap().is_empty());
    }

    #[test]
    fn schema_50_converts_back_to_49_keeping_the_census() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let path = directory.path().join("registry");
        let mut registry = Registry::at(&path).unwrap();
        let (kept, allocation) = actor(&mut registry, directory.path(), "earlier", true);
        drop(registry);
        assert_eq!(schema::downgrade(&path, 49).unwrap(), Some(SCHEMA_VERSION));
        let db = rusqlite::Connection::open(&path).unwrap();
        let columns: u32 = db
            .query_row(
                "SELECT count(*) FROM pragma_table_xinfo('native_actor_ownerships')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(columns, 2);
        drop(db);
        let registry = Registry::at(&path).unwrap();
        let page = registry
            .native_actor_ownership_page(None, 128, ActorCensus::Allocation(allocation))
            .unwrap();
        assert_eq!(
            page.iter().map(|owner| owner.actor()).collect::<Vec<_>>(),
            [kept]
        );
        assert_eq!(count(&registry, "native_actor_retirements", kept), 1);
    }
}
