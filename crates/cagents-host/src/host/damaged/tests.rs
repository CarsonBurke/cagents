use std::path::Path;

use rusqlite::Connection;

use super::{look, open_or_copy, open_or_repair};
use crate::damaged_database;

/// Gives `check` a copy of the closed store at `saved` for each thing in it,
/// with the first page of that thing as a bad sector would leave it and the
/// damage found by an earlier [`look`]. `check` opens it. The list of tables is
/// one of these things.
pub(in crate::host) fn with_each_part_damaged(saved: &Path, mut check: impl FnMut(&str, &Path)) {
    let db = Connection::open(saved).unwrap();
    db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    let mut parts = db
        .prepare("SELECT name, rootpage FROM sqlite_schema WHERE rootpage > 0")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<(String, usize)>>>()
        .unwrap();
    db.close().unwrap();
    parts.push(("sqlite_schema".into(), 1));

    let whole = std::fs::read(saved).unwrap();
    let size = usize::from(u16::from_be_bytes([whole[16], whole[17]]));
    for (part, page) in parts {
        let mut bytes = whole.clone();
        let start = (page - 1) * size;
        // The first page begins with the header, which names the file as
        // SQLite's.
        let skipped = if page == 1 { 100 } else { 0 };
        bytes[start + skipped..start + 512].fill(0xff);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(saved.file_name().unwrap());
        std::fs::write(&path, &bytes).unwrap();
        look(&path).unwrap();
        check(&part, &path);
        assert_eq!(damaged_database::find(&path).unwrap(), None, "{part}");
        let mut kept = path.into_os_string();
        kept.push(".damaged");
        assert_eq!(std::fs::read(kept).unwrap(), bytes, "{part}");
    }
}

fn open(path: &Path) -> Result<(Connection, Vec<String>), String> {
    let read = || -> rusqlite::Result<_> {
        let db = Connection::open(path)?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS lines(line TEXT NOT NULL) STRICT")?;
        let lines = db
            .prepare("SELECT line FROM lines ORDER BY rowid")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        Ok((db, lines))
    };
    read().map_err(|error| error.to_string())
}

/// Damage nobody looked for shows only once a row on that page is read. The
/// rows on the pages around it come back.
#[test]
fn a_store_that_opens_but_cannot_be_read_keeps_its_other_rows() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("store.sqlite3");
    let (db, _) = open(&path).unwrap();
    let saved = (0..64)
        .map(|line| format!("{line:01000}"))
        .collect::<Vec<_>>();
    for line in &saved {
        db.execute("INSERT INTO lines(line) VALUES (?1)", [line])
            .unwrap();
    }
    db.close().unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    let middle = bytes
        .windows(1_000)
        .position(|window| window == saved[32].as_bytes())
        .unwrap();
    let page = middle / 4_096 * 4_096;
    bytes[page..page + 512].fill(0xff);
    std::fs::write(&path, bytes).unwrap();
    assert!(open(&path).is_err());

    let (db, lines) = open_or_repair(&path, |_, _| Ok(()), open).unwrap();
    assert!((56..64).contains(&lines.len()), "{}", lines.len());
    assert!(lines.iter().all(|line| saved.contains(line)));
    assert_eq!((&lines[0], lines.last()), (&saved[0], saved.last()));
    db.execute("INSERT INTO lines(line) VALUES ('more')", [])
        .unwrap();
}

/// A store that can't be opened for another reason stays as it is.
#[test]
fn a_store_that_is_not_damaged_is_never_replaced() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("store.sqlite3");
    drop(open(&path).unwrap());
    let bytes = std::fs::read(&path).unwrap();
    look(&path).unwrap();
    let refused = open_or_repair(
        &path,
        |_, _| Ok(()),
        |_| Err::<(), _>("made by a newer version".to_owned()),
    );
    assert_eq!(refused.unwrap_err(), "made by a newer version");
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
}

/// A message the ledger says was taken isn't sent again because the disk lost
/// something else of it, and what was lost is never said not to be sent.
#[test]
fn a_damaged_delivery_ledger_opens_with_the_keys_that_can_be_read() {
    use crate::chat::{DeliveryKey, runtime::Deliveries, sent::Became};

    let directory = tempfile::tempdir().unwrap();
    let saved = directory.path().join(Deliveries::FILE_NAME);
    drop(Deliveries::open(&saved, open_or_copy).unwrap());
    let key = DeliveryKey::new_v4();
    let db = Connection::open(&saved).unwrap();
    db.execute(
        "INSERT INTO chat_deliveries(chat, key, settled) VALUES ('chat', ?1, 1)",
        [key.to_string()],
    )
    .unwrap();
    db.close().unwrap();
    with_each_part_damaged(&saved, |part, path| {
        let deliveries = Deliveries::open(path, open_or_copy).unwrap();
        let expected = match part {
            "chat_deliveries" | "sqlite_schema" => Became::Unknown,
            _ => Became::Taken,
        };
        assert_eq!(deliveries.became(key, false), expected, "{part}");
    });
}
