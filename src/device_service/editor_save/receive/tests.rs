use super::*;
use crate::fs_safety::FileRevision;

fn start(total: usize, digest: blake3::Hash) -> Start {
    Start {
        worktree: "/device/project".into(),
        path: "notes.txt".into(),
        revision: serde_json::from_str::<FileRevision>(
            r#"{"device":1,"inode":2,"changed_seconds":3,"changed_nanoseconds":4}"#,
        )
        .unwrap(),
        content_hash: None,
        total: total as u32,
        digest: *digest.as_bytes(),
    }
}

#[test]
fn uploads_are_bounded_per_save_and_in_total_and_expire_when_idle() {
    let now = Instant::now();
    let max = MAX_EDITABLE_FILE_BYTES as usize;
    let mut uploads = Uploads::default();
    let begin = |total| Request::Begin(start(total, blake3::hash(b"")));
    assert!(uploads.receive(1, begin(max + 1), now).is_err());
    assert!(uploads.receive(1, begin(max), now).is_ok());
    assert!(uploads.receive(1, begin(1), now).is_err());
    assert!(uploads.receive(2, begin(max), now).is_ok());
    assert!(uploads.receive(3, begin(1), now).is_err());

    let append = Request::Append {
        offset: 0,
        bytes: vec![b'x'],
    };
    assert!(uploads.receive(1, append, now + IDLE / 2).is_ok());
    assert_eq!(uploads.expire(now + IDLE), Some(now + IDLE + IDLE / 2));
    assert!(uploads.receive(2, Request::Finish, now + IDLE).is_err());
    assert!(uploads.receive(3, begin(max), now + IDLE).is_ok());
    assert_eq!(uploads.expire(now + IDLE * 2), None);

    for connection in 1..=MAX_UPLOADS as u64 {
        assert!(
            uploads
                .receive(connection, begin(1), now + IDLE * 2)
                .is_ok()
        );
    }
    assert!(uploads.receive(0, begin(1), now + IDLE * 2).is_err());
}

#[test]
fn incomplete_out_of_order_or_corrupt_saves_do_not_produce_a_write() {
    let now = Instant::now();
    let mut uploads = Uploads::default();
    let begin = Request::Begin(start(3, blake3::hash(b"abc")));
    let finish = |uploads: &mut Uploads| {
        uploads
            .receive(1, Request::Finish, now)
            .unwrap()
            .unwrap()
            .finish()
    };
    assert!(uploads.receive(1, begin.clone(), now).is_ok());
    assert!(finish(&mut uploads).is_err());

    assert!(uploads.receive(1, begin.clone(), now).is_ok());
    let part = Request::Append {
        offset: 1,
        bytes: b"bc".to_vec(),
    };
    assert!(uploads.receive(2, part.clone(), now).is_err());
    assert!(uploads.receive(1, part, now).is_err());
    assert!(uploads.receive(1, Request::Finish, now).is_err());

    assert!(uploads.receive(1, begin, now).is_ok());
    let part = Request::Append {
        offset: 0,
        bytes: b"abd".to_vec(),
    };
    assert!(uploads.receive(1, part, now).is_ok());
    assert!(
        finish(&mut uploads)
            .unwrap_err()
            .contains("changed on its way")
    );
}
