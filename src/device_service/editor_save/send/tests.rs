use super::*;
use crate::fs_safety::FileRevision;

fn write(content: String) -> FileWriteRequest {
    FileWriteRequest {
        worktree: "/device/project".into(),
        path: "notes.txt".into(),
        expected: SaveExpectation::Observed {
            revision: serde_json::from_str::<FileRevision>(
                r#"{"device":1,"inode":2,"changed_seconds":3,"changed_nanoseconds":4}"#,
            )
            .unwrap(),
            content_hash: None,
        },
        unless_read_only: false,
        content,
    }
}

fn saved() -> Reply {
    Reply::Repository(
        serde_json::to_string(&RepositoryReply::FileWritten(FileWriteOutcome::Saved)).unwrap(),
    )
}

#[test]
fn small_saves_use_one_request_even_on_an_older_device() {
    let request = write("small save\n".into());
    let result = send(request.clone(), false, |operation| {
        let Operation::Repository(text) = operation else {
            panic!("an older device only understands the one-frame save");
        };
        assert_eq!(
            serde_json::from_str::<RepositoryRequest>(&text).unwrap(),
            RepositoryRequest::WriteFile(request.clone()),
        );
        Ok(saved())
    })
    .unwrap();
    assert_eq!(result, FileWriteOutcome::Saved);
}

#[test]
fn the_same_escape_heavy_text_is_chunked_or_refused_by_capability() {
    // Each code point fits in one byte but needs six in the JSON request.
    let mut text = "\u{1}".repeat(PART_BYTES - 1);
    // Split a UTF-8 character across parts to exercise byte-wise framing.
    text.push('é');
    assert!(text.len() < MAX_SAVE_REQUEST_BYTES);
    let error = send(write(text.clone()), false, |_| {
        panic!("nothing should be sent")
    })
    .unwrap_err();
    assert!(!error.outcome_unknown);
    assert!(error.message.contains("too large to save to the device"));

    let mut received = Vec::new();
    let mut started = false;
    let mut finished = false;
    let result = send(write(text.clone()), true, |operation| {
        match operation {
            Operation::RepositorySave(Request::Begin(start)) => {
                assert!(!started);
                started = true;
                assert_eq!(start.total as usize, text.len());
                assert_eq!(start.digest, *blake3::hash(text.as_bytes()).as_bytes());
            }
            Operation::RepositorySave(Request::Append { offset, bytes }) => {
                assert!(started);
                assert_eq!(offset as usize, received.len());
                assert!(bytes.len() <= PART_BYTES);
                received.extend(bytes);
            }
            Operation::RepositorySave(Request::Finish) => {
                finished = true;
                return Ok(saved());
            }
            _ => panic!("the JSON frame cannot hold this text"),
        }
        Ok(Reply::RepositorySavePending)
    })
    .unwrap();
    assert!(finished);
    assert!(received == text.as_bytes());
    assert_eq!(result, FileWriteOutcome::Saved);
    assert_eq!(
        json_string_len("a\"\n\u{1}"),
        serde_json::to_string("a\"\n\u{1}").unwrap().len()
    );
}

#[test]
fn a_save_in_parts_asks_about_a_read_only_file_before_the_first_part() {
    use crate::repository::editor_file::FileFingerprint;
    for read_only in [false, true] {
        let mut request = write("x".repeat(3 * PART_BYTES));
        request.unless_read_only = true;
        let mut parts = 0;
        let outcome = send(request, true, |operation| match operation {
            Operation::Repository(_) => {
                assert_eq!(parts, 0);
                Ok(Reply::Repository(
                    serde_json::to_string(&RepositoryReply::File(FileReadReply::Part {
                        source: "notes.txt".into(),
                        fingerprint: FileFingerprint {
                            device: 1,
                            inode: 2,
                            length: 1,
                            modified: 3,
                            changed: 4,
                        },
                        revision: None,
                        read_only,
                        total: 1,
                        bytes: vec![b'x'],
                    }))
                    .unwrap(),
                ))
            }
            Operation::RepositorySave(Request::Finish) => Ok(saved()),
            Operation::RepositorySave(_) => {
                parts += 1;
                Ok(Reply::RepositorySavePending)
            }
            _ => panic!("expected a save"),
        })
        .unwrap();
        if read_only {
            assert_eq!((outcome, parts), (FileWriteOutcome::ReadOnly, 0));
        } else {
            assert_eq!((outcome, parts), (FileWriteOutcome::Saved, 4));
        }
    }
}

#[test]
fn only_a_lost_publication_reply_leaves_the_outcome_unknown() {
    for lose_at_finish in [false, true] {
        let error = send(
            write("x".repeat(3 * PART_BYTES)),
            true,
            |operation| match operation {
                Operation::RepositorySave(Request::Begin(_)) => Ok(Reply::RepositorySavePending),
                Operation::RepositorySave(Request::Append { .. }) if lose_at_finish => {
                    Ok(Reply::RepositorySavePending)
                }
                Operation::RepositorySave(Request::Append { .. } | Request::Finish) => {
                    Err(ControlError::ConnectionClosed)
                }
                _ => panic!("expected a multipart save"),
            },
        )
        .unwrap_err();
        assert_eq!(error.outcome_unknown, lose_at_finish);
    }
}
