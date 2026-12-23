//! Staging files against a store in a folder of the test's own.

use super::*;

/// A store that keeps whole files as the daemon's does.
struct Store {
    root: tempfile::TempDir,
    /// What is kept of files to resume, whichever connection they came on.
    copies: tempfile::TempDir,
    arriving: Vec<u8>,
}

impl Store {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().unwrap(),
            copies: tempfile::tempdir().unwrap(),
            arriving: Vec::new(),
        }
    }

    /// A connection's files, kept in this store.
    fn ledger(&self) -> Ledger {
        Ledger {
            held: Mutex::default(),
            store: Some(self.root.path().into()),
            partials: Partials::at(self.copies.path().join("phone-uploads")),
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

#[test]
fn a_phone_that_connects_clears_what_another_left_a_day_ago() {
    let store = Store::new();
    let copies = store.copies.path().join("phone-uploads");
    let digest = "a".repeat(64);
    let [old, new] =
        [Uuid::new_v4(), Uuid::new_v4()].map(|upload| Partial::new(upload, 6, &digest).unwrap());
    let left = store.ledger();
    left.partials.keep(&old, 0, b"abc");
    for entry in std::fs::read_dir(&copies).unwrap() {
        std::fs::File::options()
            .write(true)
            .open(entry.unwrap().path())
            .unwrap()
            .set_modified(
                std::time::SystemTime::now() - std::time::Duration::from_secs(25 * 60 * 60),
            )
            .unwrap();
    }
    left.partials.keep(&new, 0, b"abc");
    drop(left);

    // It sends no file.
    let connected = store.ledger();
    connected.forget_abandoned();
    assert_eq!(connected.partials.held(&old), 0);
    assert_eq!(connected.partials.held(&new), 3);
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
    let ledger = Store::new().ledger();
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

fn to_resume(upload: Uuid, total: u64) -> api::FileToResume {
    let api::FilePart {
        upload,
        name,
        total,
        sha256,
        ..
    } = part(upload, total, 0, b"");
    api::FileToResume {
        upload,
        name,
        total,
        sha256,
    }
}

/// Asks how much of a file there is, against `store`.
fn resume(ledger: &Ledger, store: &mut Store, upload: Uuid, total: u64) -> u64 {
    resume_file(to_resume(upload, total), ledger, |operation| {
        Ok(store.receive(operation))
    })
    .unwrap()
}

#[test]
fn a_file_goes_on_where_the_last_connection_left_it() {
    let mut store = Store::new();
    let upload = Uuid::new_v4();
    let first = store.ledger();
    assert_eq!(resume(&first, &mut store, upload, 9), 0);
    for (offset, bytes) in [(0, b"abc"), (3, b"def")] {
        store_part(part(upload, 9, offset, bytes), &first, |operation| {
            Ok(store.receive(operation))
        })
        .unwrap();
    }
    // The store forgets an unfinished file with its connection.
    first.close();
    store.arriving.clear();

    let second = Arc::new(store.ledger());
    assert_eq!(resume(&second, &mut store, upload, 9), 6);
    assert_eq!(resume(&second, &mut store, upload, 9), 6, "asked again");
    store_part(part(upload, 9, 6, b"ghi"), &second, |operation| {
        Ok(store.receive(operation))
    })
    .unwrap();
    second.close();

    // Whole, but the connection went before the message did.
    let third = Arc::new(store.ledger());
    assert_eq!(resume(&third, &mut store, upload, 9), 9);
    let sent = third.take(&[upload.to_string()]).unwrap();
    let [attachment] = sent.attachments().try_into().unwrap();
    assert_eq!(std::fs::read(&attachment.path).unwrap(), b"abcdefghi");
    sent.sent().delivered();
    assert_eq!(resume(&store.ledger(), &mut store, upload, 9), 0);
}

/// Its uploads have a new name each time, so a copy would never be read.
#[test]
fn a_phone_that_doesnt_resume_leaves_no_copy() {
    let mut store = Store::new();
    let ledger = store.ledger();
    let upload = Uuid::new_v4();
    store_part(part(upload, 9, 0, b"abc"), &ledger, |operation| {
        Ok(store.receive(operation))
    })
    .unwrap();
    ledger.close();
    store.arriving.clear();
    assert_eq!(resume(&store.ledger(), &mut store, upload, 9), 0);
}

#[test]
fn a_file_dropped_or_refused_starts_over() {
    let mut store = Store::new();
    let dropped = Uuid::new_v4();
    let ledger = store.ledger();
    resume(&ledger, &mut store, dropped, 9);
    store_part(part(dropped, 9, 0, b"abc"), &ledger, |operation| {
        Ok(store.receive(operation))
    })
    .unwrap();
    ledger.discard(dropped);
    store.arriving.clear();
    assert_eq!(resume(&store.ledger(), &mut store, dropped, 9), 0);

    // Whole and not what its digest says.
    let ledger = store.ledger();
    let refused = Uuid::new_v4();
    resume(&ledger, &mut store, refused, 6);
    store_part(part(refused, 6, 0, b"abc"), &ledger, |operation| {
        Ok(store.receive(operation))
    })
    .unwrap();
    store_part(part(refused, 6, 3, b"xyz"), &ledger, |_| {
        Err(bad_request("The file didn't arrive whole."))
    })
    .unwrap_err();
    store.arriving.clear();
    assert_eq!(resume(&store.ledger(), &mut store, refused, 6), 0);
}

/// Another connection finds the rest, once the daemon is back.
#[test]
fn a_copy_outlasts_the_daemon_being_away() {
    let mut store = Store::new();
    let ledger = store.ledger();
    let upload = Uuid::new_v4();
    resume(&ledger, &mut store, upload, 9);
    store_part(part(upload, 9, 0, b"abc"), &ledger, |operation| {
        Ok(store.receive(operation))
    })
    .unwrap();
    let away = || Err(error(api::ErrorCode::Unavailable, "restarting"));
    store_part(part(upload, 9, 3, b"def"), &ledger, |_| away()).unwrap_err();
    store.arriving.clear();
    let next = store.ledger();
    let asked = resume_file(to_resume(upload, 9), &next, |_| away());
    assert_eq!(asked.unwrap_err().code, api::ErrorCode::Unavailable);
    assert_eq!(resume(&next, &mut store, upload, 9), 3);
}
