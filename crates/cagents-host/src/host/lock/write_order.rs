//! Debug-build check of the lock order between database writes and the host
//! mutex.
//!
//! The order is documented in [`super`]. Watching each connection's
//! statements finds a violation on every run of the offending path, not only
//! when another writer happens to make it wait. Without the database's write
//! turn, a thread must not:
//!
//! - take the write lock while it holds the host mutex: with `BEGIN
//!   IMMEDIATE` or `BEGIN EXCLUSIVE`, or a writing statement outside a
//!   transaction or first in a deferred one;
//! - run any statement on a connection that holds the write lock while it
//!   holds the host mutex;
//! - lock the host mutex while one of its connections holds the write lock.
//!
//! A violation is reported when the host hold that saw it ends: tests panic,
//! and other debug builds log it so a development daemon keeps serving.

use std::{
    cell::RefCell,
    collections::BTreeMap,
    ffi::{CStr, c_char, c_int, c_uint, c_void},
    panic::Location,
    sync::{Mutex, PoisonError},
};

use rusqlite::{Connection, ffi};

thread_local! {
    /// The first violation seen during the current host hold.
    static VIOLATION: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Watched connections holding the write lock after their last statement, by
/// handle: the thread that ran it and the database file.
static WRITING: Mutex<BTreeMap<usize, (u64, String)>> = Mutex::new(BTreeMap::new());

/// Records a violation, to report when the current host hold ends.
pub(super) fn report(violation: String) {
    VIOLATION.with_borrow_mut(|first| {
        first.get_or_insert(violation);
    });
}

/// Checks a host hold beginning at `site` on this thread.
pub(super) fn acquired(site: &'static Location<'static>) {
    if super::holds_turn() {
        return;
    }
    let thread = super::current_thread();
    let writing = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, file)) = writing.values().find(|(writer, _)| *writer == thread) {
        report(format!(
            "the host mutex was locked at {site} inside a write transaction on {file}, without \
             the write turn. Take the turn before beginning the write"
        ));
    }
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
    // a context nor outlives the connection, which reports its close to it.
    unsafe {
        ffi::sqlite3_trace_v2(
            db.handle(),
            ffi::SQLITE_TRACE_STMT | ffi::SQLITE_TRACE_PROFILE | ffi::SQLITE_TRACE_CLOSE,
            Some(traced),
            std::ptr::null_mut(),
        );
    }
}

unsafe extern "C" fn traced(
    event: c_uint,
    _context: *mut c_void,
    subject: *mut c_void,
    detail: *mut c_void,
) -> c_int {
    // SAFETY: SQLite passes, for each event, the live subject it names.
    unsafe {
        match event {
            ffi::SQLITE_TRACE_STMT => starting(subject.cast(), detail.cast()),
            ffi::SQLITE_TRACE_PROFILE => finished(ffi::sqlite3_db_handle(subject.cast())),
            ffi::SQLITE_TRACE_CLOSE => {
                WRITING
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&(subject as usize));
            }
            _ => {}
        }
    }
    0
}

/// Whether `db`'s main database is in a write transaction.
///
/// # Safety
///
/// `db` must be a live connection used by the calling thread.
unsafe fn write_locked(db: *mut ffi::sqlite3) -> bool {
    // SAFETY: as the caller guarantees; "main" is NUL-terminated.
    unsafe { ffi::sqlite3_txn_state(db, c"main".as_ptr()) == ffi::SQLITE_TXN_WRITE }
}

/// The file of `db`'s main database.
///
/// # Safety
///
/// `db` must be a live connection.
unsafe fn file(db: *mut ffi::sqlite3) -> String {
    // SAFETY: as the caller guarantees; "main" is NUL-terminated.
    let file = unsafe { ffi::sqlite3_db_filename(db, c"main".as_ptr()) };
    if file.is_null() {
        "the database".into()
    } else {
        // SAFETY: a non-null filename is NUL-terminated and lives with `db`.
        unsafe { CStr::from_ptr(file) }
            .to_string_lossy()
            .into_owned()
    }
}

/// Tracks whether `db` holds the write lock after a statement.
///
/// # Safety
///
/// `db` must be the connection of the statement that just finished on this
/// thread.
unsafe fn finished(db: *mut ffi::sqlite3) {
    // SAFETY: as the caller guarantees.
    let holds = unsafe { write_locked(db) };
    let mut writing = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    if !holds {
        writing.remove(&(db as usize));
        return;
    }
    let thread = super::current_thread();
    writing
        .entry(db as usize)
        .and_modify(|(writer, _)| *writer = thread)
        // SAFETY: as above.
        .or_insert_with(|| (thread, unsafe { file(db) }));
}

/// Checks a statement starting on this thread.
///
/// # Safety
///
/// `statement` must be the starting statement and `sql` its NUL-terminated
/// text, as SQLite passes them for `SQLITE_TRACE_STMT`.
unsafe fn starting(statement: *mut ffi::sqlite3_stmt, sql: *const c_char) {
    let Some(site) = super::HELD.get() else {
        return;
    };
    if super::holds_turn() || VIOLATION.with_borrow(Option::is_some) {
        return;
    }
    // SAFETY: as the caller guarantees.
    let (db, sql, read_only) = unsafe {
        (
            ffi::sqlite3_db_handle(statement),
            CStr::from_ptr(sql).to_string_lossy(),
            ffi::sqlite3_stmt_readonly(statement) != 0,
        )
    };
    // SAFETY: the statement's connection is live and running it here.
    let violation = if unsafe { write_locked(db) } {
        "used a write transaction it began before"
    } else if begins_write(&sql) || !read_only {
        "took the write lock"
    } else {
        return;
    };
    // SAFETY: as above.
    let file = unsafe { file(db) };
    report(format!(
        "`{}` {violation} on {file} while this thread held the host mutex taken at {site}, \
         without the write turn. Take the turn before locking the host or beginning the write",
        sql.trim()
    ));
}

/// Whether `sql` opens a transaction that takes the write lock at once, which
/// SQLite counts as read-only.
fn begins_write(sql: &str) -> bool {
    let mut words = sql
        .split(|c: char| c.is_ascii_whitespace() || c == ';')
        .filter(|word| !word.is_empty());
    words
        .next()
        .is_some_and(|word| word.eq_ignore_ascii_case("BEGIN"))
        && words.next().is_some_and(|mode| {
            mode.eq_ignore_ascii_case("IMMEDIATE") || mode.eq_ignore_ascii_case("EXCLUSIVE")
        })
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

    const WAIT: std::time::Duration = std::time::Duration::from_secs(5);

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
            let _turn = turn.take(WAIT);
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
            let _turn = turn.take(WAIT);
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
        let outer = turn.take(WAIT);
        let inner = turn.take(WAIT);
        drop(inner);
        thread::scope(|scope| {
            let other = scope.spawn(|| drop(turn.take(WAIT)));
            // The other thread waits for the outer take, not the inner one.
            while turn.waiting() == 0 {
                thread::yield_now();
            }
            drop(outer);
            other.join().unwrap();
        });
    }

    #[test]
    fn a_turn_is_kept_until_its_last_take_is_dropped_in_any_order() {
        let turn = std::sync::Arc::new(WriteTurn::default());
        let outer = turn.take(WAIT);
        let inner = turn.take(WAIT);
        drop(outer);
        thread::scope(|scope| {
            let other = scope.spawn(|| drop(turn.take(WAIT)));
            // The other thread waits for the inner take, still outstanding.
            while turn.waiting() == 0 {
                thread::yield_now();
            }
            assert!(super::super::holds_turn());
            drop(inner);
            other.join().unwrap();
        });
        assert!(!super::super::holds_turn());
    }

    #[test]
    fn a_turn_kept_past_the_wait_is_given_up_on() {
        let turn = std::sync::Arc::new(WriteTurn::default());
        let kept = turn.take(WAIT);
        thread::scope(|scope| {
            scope
                .spawn(|| {
                    drop(turn.take(std::time::Duration::from_millis(1)));
                    assert!(!super::super::holds_turn());
                })
                .join()
                .unwrap();
        });
        drop(kept);
        assert!(!super::super::holds_turn());
        drop(turn.take(WAIT));
    }

    #[test]
    fn connections_to_one_file_share_a_turn() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("shared.sqlite3");
        std::fs::write(&file, b"").unwrap();
        let first = WriteTurn::for_database(&file);
        let second = WriteTurn::for_database(&directory.path().join(".").join("shared.sqlite3"));
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        let other = WriteTurn::for_database(&directory.path().join("other.sqlite3"));
        assert!(!std::sync::Arc::ptr_eq(&first, &other));
    }

    #[test]
    fn taking_the_turn_after_the_host_is_reported() {
        assert!(violates(|host, turn, _| {
            let _held = host.lock().unwrap();
            drop(turn.take(WAIT));
        }));
    }

    #[test]
    fn a_turn_held_elsewhere_is_not_awaited_under_the_host() {
        assert!(violates(|host, turn, _| {
            let (taken, taking) = std::sync::mpsc::channel();
            let (done, finishing) = std::sync::mpsc::channel::<()>();
            thread::scope(|scope| {
                scope.spawn(move || {
                    let _turn = turn.take(WAIT);
                    taken.send(()).unwrap();
                    finishing.recv().unwrap();
                });
                taking.recv().unwrap();
                let held = host.lock().unwrap();
                // Waiting here could deadlock with a holder that locks the host.
                drop(turn.take(WAIT));
                done.send(()).unwrap();
                drop(held);
            });
        }));
    }

    #[test]
    fn locking_the_host_inside_a_write_is_reported_without_a_statement_under_it() {
        let write = |host: &HostMutex<()>, db: &mut Connection| {
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            drop(host.lock().unwrap());
            tx.commit().unwrap();
        };
        assert!(violates(|host, _, db| write(host, db)));
        assert!(!violates(|host, turn, db| {
            let _turn = turn.take(WAIT);
            write(host, db);
        }));
        // A finished write leaves nothing to report.
        assert!(!violates(|host, _, db| {
            db.execute("INSERT INTO t VALUES (1)", []).unwrap();
            drop(host.lock().unwrap());
        }));
    }

    #[test]
    fn a_failed_write_lock_leaves_nothing_to_report() {
        assert!(!violates(|host, _, db| {
            let path = db.path().unwrap().to_owned();
            let other = Connection::open(path).unwrap();
            other.execute_batch("BEGIN IMMEDIATE").unwrap();
            db.busy_timeout(std::time::Duration::ZERO).unwrap();
            assert!(db.execute_batch("BEGIN IMMEDIATE").is_err());
            drop(host.lock().unwrap());
            other.execute_batch("COMMIT").unwrap();
        }));
    }

    #[test]
    fn a_write_starting_with_a_common_table_is_a_write() {
        assert!(violates(|host, _, db| {
            let _held = host.lock().unwrap();
            db.execute("WITH v(x) AS (SELECT 1) INSERT INTO t SELECT x FROM v", [])
                .unwrap();
        }));
    }

    #[test]
    fn write_transactions_are_recognized_by_their_mode() {
        assert!(begins_write("BEGIN IMMEDIATE"));
        assert!(begins_write("begin exclusive;"));
        assert!(!begins_write("BEGIN DEFERRED"));
        assert!(!begins_write("BEGIN"));
        assert!(!begins_write("COMMIT"));
        assert!(!begins_write("SELECT 1"));
    }
}
