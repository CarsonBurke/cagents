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
    let finish = |uploads: &mut Uploads, connection| {
        uploads
            .receive(connection, Request::Finish, now)
            .unwrap()
            .unwrap()
            .finish()
    };
    assert!(uploads.receive(1, begin.clone(), now).is_ok());
    assert!(finish(&mut uploads, 1).is_err());

    assert!(uploads.receive(2, begin.clone(), now).is_ok());
    let part = Request::Append {
        offset: 1,
        bytes: b"bc".to_vec(),
    };
    assert!(uploads.receive(3, part.clone(), now).is_err());
    assert!(uploads.receive(2, part, now).is_err());
    assert!(uploads.receive(2, Request::Finish, now).is_err());

    assert!(uploads.receive(3, begin, now).is_ok());
    let part = Request::Append {
        offset: 0,
        bytes: b"abd".to_vec(),
    };
    assert!(uploads.receive(3, part, now).is_ok());
    assert!(
        finish(&mut uploads, 3)
            .unwrap_err()
            .contains("changed on its way")
    );
}

#[test]
fn completed_buffer_keeps_its_reservation_through_publication() {
    let digest = blake3::hash(b"x");
    let begin = |total| Request::Begin(start(total, digest));
    let unpublished = |_| -> Result<(), String> { panic!("only Finish can publish") };
    let max = MAX_EDITABLE_FILE_BYTES as usize;
    assert_eq!(receive(101, begin(1), unpublished).unwrap(), None);
    assert_eq!(receive(102, begin(max), unpublished).unwrap(), None);
    assert_eq!(receive(103, begin(max - 1), unpublished).unwrap(), None);
    let part = Request::Append {
        offset: 0,
        bytes: b"x".to_vec(),
    };
    assert_eq!(receive(101, part, unpublished).unwrap(), None);

    let result: Result<Option<()>, _> = receive(101, Request::Finish, |write| {
        assert_eq!(write.content, "x");
        let refusal = receive(104, begin(1), unpublished).unwrap_err();
        assert!(refusal.contains("receiving other saves"));
        Err("publication failed".into())
    });

    assert_eq!(result.unwrap_err(), "publication failed");
    assert_eq!(receive(104, begin(1), unpublished).unwrap(), None);
    for connection in [102, 103, 104] {
        forget_connection(connection);
    }
}
