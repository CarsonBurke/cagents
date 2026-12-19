//! Notices commits that change what the Automations pane shows, from
//! whichever connection writes them, so the daemon can tell watching windows
//! instead of each window asking every few seconds.
//!
//! The service, the broker, precheck and the workspace writer all write
//! automation rows, on connections of their own. Rather than have each write
//! path remember to announce itself, every registry connection marks a
//! transaction that touches an automation table, or an agent or agent run an
//! automation started, and counts it once it commits. A rolled-back
//! transaction counts nothing, and neither do the agents people start, which
//! change far more often. Connections to the same file share one count, the
//! way they share a [`WriteTurn`](crate::host::lock::WriteTurn).
//!
//! SQLite calls the commit hook just before the commit lands, so a reader
//! woken by the count could still miss it; the notifier waits for the
//! database's write lock before telling windows, which the committing
//! connection holds until its commit has landed.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, PoisonError, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use rusqlite::Connection;

/// Counts the commits that changed automations, through any connection
/// sharing it, so a thread can wait for the next.
#[derive(Default)]
pub(crate) struct AutomationsChanged {
    generation: Mutex<u64>,
    changed: Condvar,
}

impl AutomationsChanged {
    /// The count every connection to the database at `path` adds to.
    pub(crate) fn for_database(path: &Path) -> Arc<Self> {
        static BY_FILE: Mutex<BTreeMap<PathBuf, Weak<AutomationsChanged>>> =
            Mutex::new(BTreeMap::new());
        let file = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        let mut counts = BY_FILE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = counts.get(&file).and_then(Weak::upgrade) {
            return count;
        }
        counts.retain(|_, count| count.strong_count() != 0);
        let count = Arc::new(Self::default());
        counts.insert(file, Arc::downgrade(&count));
        count
    }

    /// Counts a committed change. The connections' hooks call this.
    pub(in crate::host) fn notify(&self) {
        *self
            .generation
            .lock()
            .unwrap_or_else(PoisonError::into_inner) += 1;
        self.changed.notify_all();
    }

    pub(crate) fn generation(&self) -> u64 {
        *self
            .generation
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until a commit after `seen`, or `timeout`, and returns the
    /// generation then.
    pub(crate) fn wait_past(&self, seen: u64, timeout: std::time::Duration) -> u64 {
        let generation = self
            .generation
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *self
            .changed
            .wait_timeout_while(generation, timeout, |generation| *generation == seen)
            .unwrap_or_else(PoisonError::into_inner)
            .0
    }
}

/// Whether a change to `table` can change what the Automations pane shows:
/// definitions, revisions, runs, receipts, decisions and requests, and
/// [`AGENT_CHANGES`], which marks the agents and agent runs a run's page
/// follows.
fn shown(table: &str) -> bool {
    table.starts_with("automation")
}

/// A connection's own row that its triggers touch when an agent or agent run
/// an automation started changes, so the update hook, which sees only table
/// names, can tell those from every other agent's. The stored origin is
/// serde's encoding of `Origin::Automation { id }`.
const AGENT_CHANGES: &str = r#"
    CREATE TEMP TABLE automation_agent_changes(
        id INTEGER PRIMARY KEY CHECK(id = 1), count INTEGER NOT NULL
    ) STRICT;
    INSERT INTO automation_agent_changes VALUES(1, 0);
    CREATE TEMP TRIGGER automation_agent_insert AFTER INSERT ON main.agents
    WHEN NEW.origin LIKE '{"Automation":%' BEGIN
        UPDATE automation_agent_changes SET count = count + 1;
    END;
    CREATE TEMP TRIGGER automation_agent_update AFTER UPDATE ON main.agents
    WHEN NEW.origin LIKE '{"Automation":%' BEGIN
        UPDATE automation_agent_changes SET count = count + 1;
    END;
    CREATE TEMP TRIGGER automation_run_insert AFTER INSERT ON main.agent_runs
    WHEN EXISTS(SELECT 1 FROM main.agents
                WHERE id = NEW.agent AND origin LIKE '{"Automation":%') BEGIN
        UPDATE automation_agent_changes SET count = count + 1;
    END;
    CREATE TEMP TRIGGER automation_run_update AFTER UPDATE ON main.agent_runs
    WHEN EXISTS(SELECT 1 FROM main.agents
                WHERE id = NEW.agent AND origin LIKE '{"Automation":%') BEGIN
        UPDATE automation_agent_changes SET count = count + 1;
    END;
    CREATE TEMP TRIGGER automation_run_delete AFTER DELETE ON main.agent_runs
    WHEN EXISTS(SELECT 1 FROM main.agents
                WHERE id = OLD.agent AND origin LIKE '{"Automation":%') BEGIN
        UPDATE automation_agent_changes SET count = count + 1;
    END;
    CREATE TEMP TRIGGER automation_agent_delete AFTER DELETE ON main.agents
    WHEN OLD.origin LIKE '{"Automation":%' BEGIN
        UPDATE automation_agent_changes SET count = count + 1;
    END;
"#;

/// Counts `db`'s commits that change automations in `signal`.
pub(super) fn watch(db: &Connection, signal: Arc<AutomationsChanged>) -> Result<(), String> {
    // Created before the hooks, so creating it counts nothing.
    db.execute_batch(AGENT_CHANGES)
        .map_err(|error| error.to_string())?;
    // Set by a change inside the transaction, read when it ends. SQLite runs
    // the hooks on the thread using the connection, which holds it for the
    // whole transaction.
    let touched = Arc::new(AtomicBool::new(false));
    let marked = Arc::clone(&touched);
    db.update_hook(Some(move |_, _: &str, table: &str, _| {
        if shown(table) {
            marked.store(true, Ordering::Relaxed);
        }
    }));
    let committed = Arc::clone(&touched);
    db.commit_hook(Some(move || {
        if committed.swap(false, Ordering::Relaxed) {
            signal.notify();
        }
        // Never turn the commit into a rollback.
        false
    }));
    db.rollback_hook(Some(move || touched.store(false, Ordering::Relaxed)));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection() -> (Connection, Arc<AutomationsChanged>) {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE automations (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE agents (id TEXT PRIMARY KEY, origin TEXT NOT NULL, record TEXT);
             CREATE TABLE agent_runs (id TEXT PRIMARY KEY, agent TEXT, state TEXT);
             CREATE TABLE messages (id INTEGER PRIMARY KEY, body TEXT);",
        )
        .unwrap();
        let signal = Arc::new(AutomationsChanged::default());
        watch(&db, Arc::clone(&signal)).unwrap();
        (db, signal)
    }

    #[test]
    fn a_commit_touching_automations_counts_once() {
        let (mut db, signal) = connection();
        let transaction = db.transaction().unwrap();
        transaction
            .execute("INSERT INTO automations (name) VALUES ('triage')", [])
            .unwrap();
        transaction
            .execute("UPDATE automations SET name = 'triage!'", [])
            .unwrap();
        assert_eq!(signal.generation(), 0, "nothing counts before the commit");
        transaction.commit().unwrap();
        assert_eq!(signal.generation(), 1);

        // A statement outside a transaction commits by itself.
        db.execute("UPDATE automations SET name = 'triage'", [])
            .unwrap();
        assert_eq!(signal.generation(), 2);
    }

    /// An automation's agent and its runs count; anyone else's don't.
    #[test]
    fn only_the_agents_automations_started_count() {
        let (db, signal) = connection();
        let automation = serde_json::to_string(&crate::agent_execution::Origin::Automation {
            id: uuid::Uuid::from_u128(1),
        })
        .unwrap();
        let user = serde_json::to_string(&crate::agent_execution::Origin::User).unwrap();
        db.execute(
            "INSERT INTO agents (id, origin) VALUES ('started', ?1), ('person', ?2)",
            [&automation, &user],
        )
        .unwrap();
        assert_eq!(signal.generation(), 1, "the automation's agent");
        for agent in ["person", "started"] {
            db.execute(
                "INSERT INTO agent_runs (id, agent, state) VALUES (?1, ?1, 'running')",
                [agent],
            )
            .unwrap();
            db.execute(
                "UPDATE agent_runs SET state = 'succeeded' WHERE agent = ?1",
                [agent],
            )
            .unwrap();
            db.execute("UPDATE agents SET record = 'closed' WHERE id = ?1", [agent])
                .unwrap();
        }
        assert_eq!(
            signal.generation(),
            4,
            "only the automation's run and agent"
        );
        db.execute("DELETE FROM agent_runs", []).unwrap();
        assert_eq!(signal.generation(), 5, "its run, expired");
        // A stored origin that isn't JSON fails no write.
        db.execute("INSERT INTO agents (id, origin) VALUES ('old', 'user')", [])
            .unwrap();
        assert_eq!(signal.generation(), 5);
    }

    #[test]
    fn rolled_back_and_unrelated_writes_count_nothing() {
        let (mut db, signal) = connection();
        let transaction = db.transaction().unwrap();
        transaction
            .execute("INSERT INTO automations (name) VALUES ('triage')", [])
            .unwrap();
        transaction.rollback().unwrap();
        db.execute("INSERT INTO messages (body) VALUES ('hello')", [])
            .unwrap();
        assert_eq!(signal.generation(), 0);

        // The rollback left nothing marked for the next commit.
        db.execute("INSERT INTO messages (body) VALUES ('again')", [])
            .unwrap();
        assert_eq!(signal.generation(), 0);
    }

    #[test]
    fn a_waiter_wakes_for_the_next_commit() {
        let (db, signal) = connection();
        let waiter = {
            let signal = Arc::clone(&signal);
            std::thread::spawn(move || signal.wait_past(0, std::time::Duration::from_secs(30)))
        };
        db.execute("INSERT INTO automations (name) VALUES ('triage')", [])
            .unwrap();
        assert_eq!(waiter.join().unwrap(), 1);
    }

    #[test]
    fn connections_to_one_file_share_a_count() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("model.sqlite3");
        let other = directory.path().join("other.sqlite3");
        let shared = AutomationsChanged::for_database(&path);
        assert!(Arc::ptr_eq(
            &shared,
            &AutomationsChanged::for_database(&path)
        ));
        assert!(!Arc::ptr_eq(
            &shared,
            &AutomationsChanged::for_database(&other)
        ));
    }
}
