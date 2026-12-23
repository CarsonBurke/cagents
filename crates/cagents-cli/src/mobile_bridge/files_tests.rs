//! Staging files against a store in a folder of the test's own.

use super::*;

/// A store that keeps whole files as the daemon's does.
struct Store {
    root: tempfile::TempDir,
    arriving: Vec<u8>,
}

impl Store {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().unwrap(),
            arriving: Vec::new(),
        }
    }

    /// A connection's files, kept in this store.
    fn ledger(&self) -> Ledger {
        Ledger {
            held: Mutex::default(),
            store: Some(self.root.path().into()),
        }
    }

    fn receive(&mut self, operation: Operation) -> Reply {
        let Operation::StageFilePart(part) = operation else {
            panic!("a file is staged in parts");
        };
        assert_eq!(part.offset, self.arriving.len() as u64);
        self.arriving.extend(part.bytes);
        let received = self.arriving.len() as u64;
        let attachment = (received == part.total).then(|| {
            // Not named after the transfer, which only the phone's bridge knows.
            let folder = self.root.path().join(Uuid::new_v4().simple().to_string());
            std::fs::create_dir(&folder).unwrap();
            let path = folder.join("file");
            std::fs::write(&path, std::mem::take(&mut self.arriving)).unwrap();
            chat::Attachment::file(path)
        });
        Reply::FileStaging {
            received,
            attachment,
        }
    }

    fn files(&self) -> usize {
        std::fs::read_dir(self.root.path()).unwrap().count()
    }
}

fn part(upload: Uuid, total: u64, offset: u64, bytes: &[u8]) -> api::FilePart {
    api::FilePart {
        upload: upload.to_string(),
        name: "build.log".into(),
        total,
        sha256: "0".repeat(64),
        offset,
        base64: STANDARD.encode(bytes),
    }
}

/// Stages a whole file of three bytes.
fn stage(ledger: &Ledger, store: &mut Store) -> Uuid {
    let upload = Uuid::new_v4();
    store_part(part(upload, 3, 0, b"abc"), ledger, |operation| {
        Ok(store.receive(operation))
    })
    .unwrap();
    upload
}

fn refused(result: Result<(), api::Error>) -> String {
    result.unwrap_err().message
}

#[test]
fn a_file_goes_with_one_message() {
    let mut store = Store::new();
    let ledger = Arc::new(store.ledger());
    let upload = Uuid::new_v4();
    for (offset, bytes) in [(0, b"abc"), (3, b"def")] {
        // Half a file goes with none.
        assert!(ledger.take(&[upload.to_string()]).is_err());
        store_part(part(upload, 6, offset, bytes), &ledger, |operation| {
            Ok(store.receive(operation))
        })
        .unwrap();
    }
    let ids = [upload.to_string()];
    // A message refused before it went leaves the file to go with another.
    drop(ledger.take(&ids).unwrap());
    let taken = ledger.take(&ids).unwrap();
    let [attachment] = taken.attachments().try_into().unwrap();
    assert_eq!(std::fs::read(&attachment.path).unwrap(), b"abcdef");
    assert!(ledger.take(&ids).is_err());
    drop(taken.sent());
    assert!(ledger.take(&ids).is_err());
    ledger.close();
    assert_eq!(store.files(), 1, "a sent file is the conversation's");
}

/// Until the daemon answers, a file may be the conversation's. Refused, it is
/// the phone's to send again or drop.
#[test]
fn a_refused_message_leaves_its_files_to_be_dropped() {
    let mut store = Store::new();
    let ledger = Arc::new(store.ledger());
    let upload = stage(&ledger, &mut store);
    let sent = ledger.take(&[upload.to_string()]).unwrap().sent();
    ledger.discard(upload);
    assert_eq!(store.files(), 1);
    sent.refused();
    ledger.discard(upload);
    assert_eq!(store.files(), 0);
}

#[test]
fn naming_a_file_twice_or_one_unknown_takes_none() {
    let mut store = Store::new();
    let ledger = Arc::new(store.ledger());
    let known = stage(&ledger, &mut store).to_string();
    assert!(ledger.take(&[known.clone(), known.clone()]).is_err());
    assert!(
        ledger
            .take(&[known.clone(), Uuid::new_v4().to_string()])
            .is_err()
    );
    assert!(ledger.take(&[]).is_err());
    assert_eq!(ledger.take(&[known]).unwrap().attachments().len(), 1);
}

#[test]
fn what_no_message_took_goes_with_the_connection() {
    let mut store = Store::new();
    let ledger = Arc::new(store.ledger());
    let dropped = stage(&ledger, &mut store);
    let taken = stage(&ledger, &mut store).to_string();
    stage(&ledger, &mut store);
    assert_eq!(store.files(), 3);
    ledger.discard(dropped);
    assert_eq!(store.files(), 2);
    let taken = ledger.take(&[taken]).unwrap();
    ledger.close();
    assert_eq!(store.files(), 1);
    // Its message never went, and there is no connection to stage it on.
    drop(taken);
    assert_eq!(store.files(), 0);
    let late = store_part(part(Uuid::new_v4(), 3, 0, b"abc"), &ledger, |_| {
        panic!("nothing is stored once the connection ended")
    });
    assert_eq!(refused(late), INTERRUPTED);
}

#[test]
fn a_file_dropped_while_its_last_part_is_stored_is_removed() {
    let mut store = Store::new();
    let ledger = store.ledger();
    let upload = Uuid::new_v4();
    let stored = store_part(part(upload, 3, 0, b"abc"), &ledger, |operation| {
        let reply = store.receive(operation);
        ledger.discard(upload);
        Ok(reply)
    });
    assert_eq!(refused(stored), INTERRUPTED);
    assert_eq!(store.files(), 0);
}

#[test]
fn a_part_out_of_place_ends_its_file() {
    let mut store = Store::new();
    let ledger = store.ledger();
    let upload = Uuid::new_v4();
    let mut send = |part| store_part(part, &ledger, |operation| Ok(store.receive(operation)));
    send(part(upload, 9, 0, b"abc")).unwrap();
    assert!(ledger.arriving());
    assert_eq!(refused(send(part(upload, 9, 6, b"ghi"))), INTERRUPTED);
    assert!(!ledger.arriving());
    assert_eq!(refused(send(part(upload, 9, 3, b"def"))), INTERRUPTED);
}

#[test]
fn a_file_too_large_or_one_too_many_is_refused_before_it_is_stored() {
    let ledger = Ledger::default();
    let refuse = |part| refused(store_part(part, &ledger, |_| panic!("nothing is stored")));
    let new = |total| part(Uuid::new_v4(), total, 0, b"abc");
    assert_eq!(refuse(new(0)), "build.log is empty.");
    assert_eq!(
        refuse(new(api::MAX_UPLOAD_FILE_BYTES + 1)),
        "build.log is over 32 MB, the most a phone can send."
    );
    // More than the file says it holds, and more than a part may.
    refuse(new(2));
    refuse(part(
        Uuid::new_v4(),
        api::MAX_UPLOAD_FILE_BYTES,
        0,
        &vec![0; api::MAX_FILE_PART_BYTES + 1],
    ));

    let begin = |total: u64| {
        store_part(new(total), &ledger, |_| {
            Ok(Reply::FileStaging {
                received: 3,
                attachment: None,
            })
        })
    };
    begin(api::MAX_UPLOAD_FILE_BYTES).unwrap();
    begin(api::MAX_UPLOAD_FILE_BYTES - 40).unwrap();
    assert_eq!(refuse(new(41)), "The files are over 64 MB together.");
    for _ in 0..3 {
        begin(10).unwrap();
    }
    assert_eq!(refuse(new(10)), "Up to 5 files go with one message.");
}

#[test]
fn the_store_speaks_of_the_computer() {
    let refusal = refusal(ControlError::Remote {
        code: cagents::terminal::ipc::ProtocolErrorCode::InvalidRequest,
        message: "The device doesn't have room for build.log (9 MB needed, 1 MB free). Free some \
                  space on the device. Attach the file again."
            .into(),
        retryable: false,
    });
    assert_eq!(refusal.code, api::ErrorCode::BadRequest);
    assert_eq!(
        refusal.message,
        "The computer doesn't have room for build.log (9 MB needed, 1 MB free). Free some space \
         on the computer. Attach the file again."
    );
}
