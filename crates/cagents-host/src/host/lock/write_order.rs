//! Debug-build check of the lock order between registry writes and the host
//! mutex.
//!
//! The order is documented in [`super`]. Watching each registry connection's
//! statements finds a violation on every run of the offending path, not only
//! when another writer happens to make it wait. While a thread holds the host
//! mutex without its registry's write turn, it must neither take the write
//! lock (with `BEGIN IMMEDIATE` or `BEGIN EXCLUSIVE`, or by writing outside a
//! transaction or first in a deferred one) nor use a connection that already
//! holds it.
//!
//! A violation is reported when the host hold that saw it ends: tests panic,
//! and other debug builds log it so a development daemon keeps serving.

use std::{
    cell::RefCell,
    ffi::{CStr, c_char, c_int, c_uint, c_void},
};

use rusqlite::{Connection, ffi};

thread_local! {
    /// The first violation seen during the current host hold.
    static VIOLATION: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Records a violation, to report when the current host hold ends.
pub(super) fn report(violation: String) {
    VIOLATION.with_borrow_mut(|first| {
        first.get_or_insert(violation);
    });
}

/// Ends a host hold, reporting the first violation seen during it.
pub(super) fn released() {
    let Some(violation) = VIOLATION.take() else {
        return;
    };
    if cfg!(test) && !std::thread::panicking() {
        panic!("{violation}");
    }
    tracing::error!("{violation}");
}

/// Checks the lock order on every statement `db` runs.
pub(in crate::host) fn watch(db: &Connection) {
    // SAFETY: the handle is live for the call, and the callback neither keeps
    // a context nor outlives the connection, which clears it on close.
    unsafe {
        ffi::sqlite3_trace_v2(
            db.handle(),
            ffi::SQLITE_TRACE_STMT,
            Some(statement),
            std::ptr::null_mut(),
        );
    }
}

unsafe extern "C" fn statement(
    _event: c_uint,
    _context: *mut c_void,
    statement: *mut c_void,
    sql: *mut c_void,
) -> c_int {
    let Some(site) = super::HELD.get() else {
        return 0;
    };
    // SAFETY: for SQLITE_TRACE_STMT, SQLite passes the starting statement and
    // its NUL-terminated text, both live for this call.
    let (sql, db) = unsafe {
        (
            CStr::from_ptr(sql.cast::<c_char>()).to_string_lossy(),
            ffi::sqlite3_db_handle(statement.cast()),
        )
    };
    if super::holds_turn() || VIOLATION.with_borrow(Option::is_some) {
        return 0;
    }
    // SAFETY: `db` is the statement's live connection; "main" is NUL-terminated.
    let write_locked =
        unsafe { ffi::sqlite3_txn_state(db, c"main".as_ptr()) } == ffi::SQLITE_TXN_WRITE;
    let violation = match Kind::of(&sql) {
        _ if write_locked => "used a write transaction it began before",
        Kind::Begin { write: true } | Kind::Write => "took the write lock",
        Kind::Begin { write: false } | Kind::Other => return 0,
    };
    // SAFETY: as above.
    let file = unsafe { ffi::sqlite3_db_filename(db, c"main".as_ptr()) };
    let file = if file.is_null() {
        "the database".into()
    } else {
        // SAFETY: a non-null filename is NUL-terminated and lives with `db`.
        unsafe { CStr::from_ptr(file) }.to_string_lossy()
    };
    report(format!(
        "`{}` {violation} on {file} while this thread held the host mutex taken at {site}, \
         without the registry's write turn. Take the turn before locking the host or beginning \
         the write",
        sql.trim()
    ));
    0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// Opens a transaction; `write` when it takes the write lock at once.
    Begin {
        write: bool,
    },
    Write,
    Other,
}

impl Kind {
    fn of(sql: &str) -> Self {
        let mut words = sql
            .split(|c: char| c.is_ascii_whitespace() || c == ';' || c == '(')
            .filter(|word| !word.is_empty());
        let Some(first) = words.next() else {
            return Self::Other;
        };
        let is = |word: &str, keyword: &str| word.eq_ignore_ascii_case(keyword);
        if is(first, "BEGIN") {
            let write = words
                .next()
                .is_some_and(|mode| is(mode, "IMMEDIATE") || is(mode, "EXCLUSIVE"));
            Self::Begin { write }
        } else if [
            "INSERT", "UPDATE", "DELETE", "REPLACE", "CREATE", "DROP", "ALTER",
        ]
        .iter()
        .any(|keyword| is(first, keyword))
        {
            Self::Write
        } else {
            Self::Other
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        panic::{AssertUnwindSafe, catch_unwind},
        thread,
    };

    use rusqlite::TransactionBehavior;

    use super::super::{HostMutex, WriteTurn};
    use super::*;

    fn database() -> (tempfile::TempDir, Connection) {
        let directory = tempfile::tempdir().unwrap();
        let db = Connection::open(directory.path().join("order.sqlite3")).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t(v INTEGER);")
            .unwrap();
        watch(&db);
        (directory, db)
    }

    /// Runs `body` on a fresh thread, so no hold or violation leaks between cases.
    fn violates(
        body: impl FnOnce(&HostMutex<()>, &std::sync::Arc<WriteTurn>, &mut Connection) + Send,
    ) -> bool {
        thread::scope(|scope| {
            scope
                .spawn(|| {
                    let (_directory, mut db) = database();
                    let host = HostMutex::new(());
                    let turn = std::sync::Arc::new(WriteTurn::default());
                    catch_unwind(AssertUnwindSafe(|| body(&host, &turn, &mut db))).is_err()
                })
                .join()
                .unwrap()
        })
    }

    #[test]
    fn reads_under_the_host_need_no_turn() {
        assert!(!violates(|host, _, db| {
            let _held = host.lock().unwrap();
            let tx = db.transaction().unwrap();
            let _: i64 = tx
                .query_row("SELECT count(*) FROM t", [], |row| row.get(0))
                .unwrap();
            tx.commit().unwrap();
        }));
    }

    #[test]
    fn writing_under_the_host_needs_the_turn_taken_first() {
        let write = |host: &HostMutex<()>, db: &mut Connection| {
            let _held = host.lock().unwrap();
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            tx.execute("INSERT INTO t VALUES (1)", []).unwrap();
            tx.commit().unwrap();
        };
        assert!(violates(|host, _, db| write(host, db)));
        assert!(!violates(|host, turn, db| {
            let _turn = turn.take();
            write(host, db);
        }));
    }

    #[test]
    fn locking_the_host_inside_a_write_needs_the_turn_taken_first() {
        let write = |host: &HostMutex<()>, db: &mut Connection| {
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            let held = host.lock().unwrap();
            tx.execute("INSERT INTO t VALUES (1)", []).unwrap();
            tx.commit().unwrap();
            drop(held);
        };
        assert!(violates(|host, _, db| write(host, db)));
        assert!(!violates(|host, turn, db| {
            let _turn = turn.take();
            write(host, db);
        }));
    }

    #[test]
    fn a_write_outside_a_transaction_under_the_host_is_reported() {
        assert!(violates(|host, _, db| {
            let _held = host.lock().unwrap();
            db.execute("UPDATE t SET v = 2", []).unwrap();
        }));
    }

    #[test]
    fn the_first_write_of_a_deferred_transaction_under_the_host_is_reported() {
        assert!(violates(|host, _, db| {
            let tx = db.transaction().unwrap();
            let _held = host.lock().unwrap();
            tx.execute("INSERT INTO t VALUES (1)", []).unwrap();
        }));
    }

    #[test]
    fn a_turn_can_be_taken_again_by_its_holder_and_then_by_another_thread() {
        let turn = std::sync::Arc::new(WriteTurn::default());
        let outer = turn.take();
        let inner = turn.take();
        drop(inner);
        thread::scope(|scope| {
            let other = scope.spawn(|| drop(turn.take()));
            // The other thread waits for the outer take, not the inner one.
            thread::sleep(std::time::Duration::from_millis(20));
            assert!(!other.is_finished());
            drop(outer);
            other.join().unwrap();
        });
    }

    #[test]
    fn taking_the_turn_after_the_host_is_reported() {
        assert!(violates(|host, turn, _| {
            let _held = host.lock().unwrap();
            drop(turn.take());
        }));
    }

    #[test]
    fn a_turn_held_elsewhere_is_not_awaited_under_the_host() {
        assert!(violates(|host, turn, _| {
            let (taken, taking) = std::sync::mpsc::channel();
            let (done, finishing) = std::sync::mpsc::channel::<()>();
            thread::scope(|scope| {
                scope.spawn(move || {
                    let _turn = turn.take();
                    taken.send(()).unwrap();
                    finishing.recv().unwrap();
                });
                taking.recv().unwrap();
                let held = host.lock().unwrap();
                // Waiting here could deadlock with a holder that locks the host.
                drop(turn.take());
                done.send(()).unwrap();
                drop(held);
            });
        }));
    }

    #[test]
    fn statements_are_classified_by_their_leading_keywords() {
        assert_eq!(Kind::of("BEGIN IMMEDIATE"), Kind::Begin { write: true });
        assert_eq!(Kind::of("begin exclusive;"), Kind::Begin { write: true });
        assert_eq!(Kind::of("BEGIN DEFERRED"), Kind::Begin { write: false });
        assert_eq!(Kind::of("BEGIN"), Kind::Begin { write: false });
        assert_eq!(Kind::of("COMMIT"), Kind::Other);
        assert_eq!(Kind::of("\n  INSERT INTO t VALUES (1)"), Kind::Write);
        assert_eq!(Kind::of("SELECT 1"), Kind::Other);
        assert_eq!(Kind::of("-- TRIGGER t_after"), Kind::Other);
    }
}
