//! Writes conversations as Antigravity saves them.
use rusqlite::{Connection, params};
use serde_json::json;
use std::path::Path;

/// The database at `path`, open as its agent has it: nothing leaves the log
/// by itself.
pub(in crate::chat) fn agent(path: &Path) -> Connection {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let agent = Connection::open(path).unwrap();
    agent
        .execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
             CREATE TABLE IF NOT EXISTS steps (idx integer, step_type integer,
             status integer, metadata blob, step_payload blob,
             step_format integer NOT NULL DEFAULT 0, PRIMARY KEY (idx));",
        )
        .unwrap();
    agent
}
pub(in crate::chat) fn write(
    agent: &Connection,
    steps: impl IntoIterator<Item = (i64, i64, Vec<u8>)>,
) {
    agent.execute_batch("BEGIN").unwrap();
    for (index, kind, payload) in steps {
        agent
            .execute(
                "INSERT INTO steps (idx, step_type, status, step_payload) VALUES (?1, ?2, 3, ?3)",
                params![index, kind, payload],
            )
            .unwrap();
    }
    agent.execute_batch("COMMIT").unwrap();
}
pub(in crate::chat) fn numbered(
    steps: impl IntoIterator<Item = (i64, Vec<u8>)>,
) -> impl Iterator<Item = (i64, i64, Vec<u8>)> {
    let steps = steps.into_iter().enumerate();
    steps.map(|(index, (kind, payload))| (index as i64, kind, payload))
}
pub(in crate::chat) fn exchanges(turns: usize) -> Vec<(i64, i64, Vec<u8>)> {
    let steps = (0..turns).flat_map(|turn| {
        [
            asks(&format!("Question {turn}")),
            answers(&format!("Looking {turn}")),
            runs(&format!("call-{turn}"), "echo plum", "plum", 3),
            answers(&format!("Answer {turn}")),
        ]
    });
    numbered(steps).collect()
}

pub(in crate::chat) fn varint(mut value: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    while value > 0x7f {
        bytes.push(value as u8 | 0x80);
        value >>= 7;
    }
    bytes.push(value as u8);
    bytes
}
pub(in crate::chat) fn count(field: u64, value: u64) -> Vec<u8> {
    [varint(field << 3), varint(value)].concat()
}
pub(in crate::chat) fn bytes(field: u64, value: impl AsRef<[u8]>) -> Vec<u8> {
    let value = value.as_ref();
    [
        varint(field << 3 | 2),
        varint(value.len() as u64),
        value.into(),
    ]
    .concat()
}
pub(in crate::chat) fn asks(said: &str) -> (i64, Vec<u8>) {
    let input = bytes(3, bytes(1, said));
    (14, [count(4, 3), bytes(19, input)].concat())
}
pub(in crate::chat) fn answers(said: &str) -> (i64, Vec<u8>) {
    (15, [count(4, 3), bytes(20, bytes(1, said))].concat())
}
pub(in crate::chat) fn runs(id: &str, command: &str, output: &str, status: u64) -> (i64, Vec<u8>) {
    let input = json!({ "CommandLine": command }).to_string();
    let call = [bytes(1, id), bytes(2, "run_command"), bytes(3, input)].concat();
    let result = [bytes(1, output), bytes(6, bytes(2, count(1, 0)))].concat();
    (
        132,
        [
            count(4, status),
            bytes(5, bytes(4, call)),
            bytes(140, bytes(2, result)),
        ]
        .concat(),
    )
}
