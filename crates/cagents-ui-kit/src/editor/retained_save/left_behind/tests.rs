use super::*;
use crate::{editor::unsaved::Store, filesystem_recovery_context::fixtures::fixture_context};
use std::{
    os::unix::fs::symlink,
    panic::{AssertUnwindSafe, catch_unwind},
};

/// A save of `file` from `base` to `mine` that stopped with its process.
struct Stopped {
    checkout: tempfile::TempDir,
    copies: tempfile::TempDir,
    _context: FilesystemRecoveryContext,
    process: &'static Store,
    holding: PathBuf,
}

impl Stopped {
    /// Runs `save`, which has to panic where the app stops. A panic removes
    /// no more of what the save made than the end of the process does.
    fn during<T>(save: impl FnOnce(&Root, &FilesystemRecoveryContext) -> T) -> Self {
        let checkout = tempfile::tempdir().unwrap();
        let copies = tempfile::tempdir().unwrap();
        fs::write(checkout.path().join("file"), "base").unwrap();
        let root = Root::open(checkout.path()).unwrap();
        let context = fixture_context(&root).unwrap();
        let process = Store::for_test(copies.path().join("unsaved"));
        let _records = process.keep_this_threads_records();
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            save(&root, &context);
        }));
        assert!(outcome.is_err(), "the save has to stop");
        let above = context.placement().directory().path().to_owned();
        let holdings: Vec<_> = fs::read_dir(above).unwrap().map(Result::unwrap).collect();
        assert_eq!(holdings.len(), 1);
        Self {
            checkout,
            copies,
            holding: holdings[0].path().canonicalize().unwrap(),
            _context: context,
            process,
        }
    }

    fn at(step: Step) -> Self {
        let stopped = Self::during(|root, context| {
            AT_STEP.set(Some(Box::new(move |reached| {
                assert_ne!(reached, step, "the app stops here");
            })));
            save(root, context)
        });
        stopped.process.end();
        stopped
    }

    fn file(&self) -> PathBuf {
        self.checkout.path().join("file")
    }

    /// The only file in the folder.
    fn version(&self) -> PathBuf {
        let mut versions = fs::read_dir(&self.holding).unwrap();
        let version = versions.next().unwrap().unwrap().path();
        assert!(versions.next().is_none());
        version
    }

    fn records(&self) -> Vec<PathBuf> {
        Store::for_test(self.copies.path().join("unsaved")).records()
    }

    /// What the next start says.
    fn next_start(&self) -> Vec<String> {
        settle(&self.records())
    }

    fn tells(&self, told: &[String]) -> bool {
        let holding = crate::ui_controls::display_path(&self.holding);
        told.len() == 1 && told[0].contains(&*holding)
    }
}

fn save(
    root: &Root,
    context: &FilesystemRecoveryContext,
) -> Result<RetainedSaveOutcome, RetainedSaveError> {
    save_file_at(
        root,
        Path::new("file"),
        "mine",
        blake3::hash(b"base"),
        false,
        context,
    )
}

/// The names in `folder`, and what the files hold.
fn contents(folder: &Path) -> Vec<(OsString, Vec<u8>)> {
    let mut contents: Vec<_> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (entry.file_name(), fs::read(entry.path()).unwrap())
        })
        .collect();
    contents.sort();
    contents
}

#[test]
fn an_old_version_goes_once_the_file_holds_the_new_one() {
    let stopped = Stopped::at(Step::Exchanged);
    assert_eq!(fs::read(stopped.file()).unwrap(), b"mine");
    assert_eq!(fs::read(stopped.version()).unwrap(), b"base");

    assert_eq!(stopped.next_start(), [""; 0]);
    assert!(!stopped.holding.exists());
    assert_eq!(fs::read(stopped.file()).unwrap(), b"mine");
    assert!(stopped.records().is_empty());
}

/// Where two names can't be exchanged, the old version has a name of its own.
#[test]
fn an_old_version_moved_aside_goes_as_well() {
    let stopped = Stopped::during(|root, context| {
        let _two_steps = fs_safety::fixture_no_exchange();
        save_file_with_cleanup_warning_at(
            root,
            Path::new("file"),
            "mine",
            blake3::hash(b"base"),
            false,
            context,
            |_, _| panic!("the app stops here"),
        )
    });
    stopped.process.end();
    assert_eq!(stopped.version().file_name(), Some(OsStr::new(PREVIOUS)));

    assert_eq!(stopped.next_start(), [""; 0]);
    assert!(!stopped.holding.exists());
    assert_eq!(fs::read(stopped.file()).unwrap(), b"mine");
}

#[test]
fn text_that_was_never_saved_stays_and_is_told_until_the_file_holds_it() {
    let stopped = Stopped::at(Step::Exchange);
    assert_eq!(fs::read(stopped.file()).unwrap(), b"base");
    for _ in 0..2 {
        let told = stopped.next_start();
        assert!(stopped.tells(&told), "{told:?}");
        assert_eq!(fs::read(stopped.version()).unwrap(), b"mine");
    }

    fs::write(stopped.file(), "mine").unwrap();
    assert_eq!(stopped.next_start(), [""; 0]);
    assert!(!stopped.holding.exists());
}

#[test]
fn a_folder_that_is_not_as_the_save_left_it_stays_and_is_told() {
    type Change = fn(&Stopped);
    let changes: [(&str, Change); 9] = [
        ("the file was edited", |stopped| {
            fs::write(stopped.file(), "newer").unwrap();
        }),
        ("the file is gone", |stopped| {
            fs::remove_file(stopped.file()).unwrap();
        }),
        ("the file is a link", |stopped| {
            let moved = stopped.checkout.path().join("moved");
            fs::rename(stopped.file(), &moved).unwrap();
            symlink(moved, stopped.file()).unwrap();
        }),
        ("the version is another", |stopped| {
            fs::write(stopped.version(), "another").unwrap();
        }),
        ("the version is a link", |stopped| {
            let (version, moved) = (stopped.version(), stopped.checkout.path().join("moved"));
            fs::rename(&version, &moved).unwrap();
            symlink(moved, version).unwrap();
        }),
        ("a file arrived", |stopped| {
            fs::write(stopped.holding.join("notes"), "base").unwrap();
        }),
        ("others can write to it", |stopped| {
            fs::set_permissions(&stopped.holding, Permissions::from_mode(0o777)).unwrap();
        }),
        ("it is a link", |stopped| {
            let moved = stopped.checkout.path().join("moved");
            fs::rename(&stopped.holding, &moved).unwrap();
            symlink(moved, &stopped.holding).unwrap();
        }),
        ("it is another folder", |stopped| {
            let version = stopped.version();
            let moved = stopped.checkout.path().join("moved");
            fs::rename(&stopped.holding, moved).unwrap();
            fs::create_dir(&stopped.holding).unwrap();
            fs::set_permissions(&stopped.holding, Permissions::from_mode(0o700)).unwrap();
            fs::write(version, "base").unwrap();
        }),
    ];
    for (case, change) in changes {
        let stopped = Stopped::at(Step::Exchanged);
        change(&stopped);
        let before = (contents(&stopped.holding), fs::read(stopped.file()).ok());
        let told = stopped.next_start();
        assert!(stopped.tells(&told), "{case}: {told:?}");
        let after = (contents(&stopped.holding), fs::read(stopped.file()).ok());
        assert_eq!(after, before, "{case}");
        assert_eq!(stopped.records().len(), 1, "{case}");
    }
}

#[test]
fn a_record_that_is_not_this_starts_to_act_on_is_left_alone() {
    let untouched = |stopped: &Stopped, case: &str| {
        let records = stopped.records();
        assert_eq!(settle(&records), [""; 0], "{case}");
        assert_eq!(fs::read(stopped.version()).unwrap(), b"base", "{case}");
        assert!(records.iter().all(|record| record.exists()), "{case}");
    };

    let running = Stopped::during(|root, context| {
        AT_STEP.set(Some(Box::new(|step| assert_ne!(step, Step::Exchanged))));
        save(root, context)
    });
    assert_eq!(running.records().len(), 0, "its process still runs");
    untouched(&running, "running");
    running.process.end();
    let record = running.records().remove(0);
    let other_start = File::open(&record).unwrap();
    other_start.try_lock().unwrap();
    untouched(&running, "another start acts on it");
    other_start.unlock().unwrap();

    let bytes = fs::read(&record).unwrap();
    fs::write(&record, &bytes[..bytes.len() - 1]).unwrap();
    untouched(&running, "cut short");
    let mut damaged = bytes.clone();
    *damaged.last_mut().unwrap() ^= 1;
    fs::write(&record, damaged).unwrap();
    untouched(&running, "damaged");
    let others: [(&str, fn(&mut Record)); 2] = [
        ("another computer's", |record| record.machine.push('0')),
        ("a newer cagents'", |record| record.format += 1),
    ];
    for (case, change) in others {
        let mut changed = Record::decode(&bytes).unwrap();
        change(&mut changed);
        fs::write(&record, changed.encode().unwrap()).unwrap();
        untouched(&running, case);
    }

    fs::write(&record, bytes).unwrap();
    assert_eq!(settle(&[record]), [""; 0]);
    assert!(!running.holding.exists());
}

#[test]
fn a_removal_that_was_cut_short_is_finished() {
    let emptied = Stopped::at(Step::Exchanged);
    fs::remove_file(emptied.version()).unwrap();
    // Nothing in the folder depends on what the file holds any more.
    fs::write(emptied.file(), "newer").unwrap();
    assert_eq!(emptied.next_start(), [""; 0]);
    assert!(!emptied.holding.exists());
    assert_eq!(emptied.records().len(), 0);
    assert_eq!(fs::read(emptied.file()).unwrap(), b"newer");

    let removed = Stopped::at(Step::Exchanged);
    fs::remove_dir_all(&removed.holding).unwrap();
    assert_eq!(removed.next_start(), [""; 0]);
    assert_eq!(removed.records().len(), 0);
}

#[test]
fn a_save_is_on_record_only_while_its_folder_is_there() {
    let checkout = tempfile::tempdir().unwrap();
    let copies = tempfile::tempdir().unwrap();
    fs::write(checkout.path().join("file"), "base").unwrap();
    let root = Root::open(checkout.path()).unwrap();
    let context = fixture_context(&root).unwrap();
    let process = Store::for_test(copies.path().to_owned());
    let _records = process.keep_this_threads_records();
    // The process's lock stands beside its records.
    let kept = |copies: &Path| {
        let process = fs::read_dir(copies).unwrap().next().unwrap().unwrap();
        fs::read_dir(process.path()).unwrap().count() - 1
    };
    let seen = std::rc::Rc::new(std::cell::Cell::new(0));
    let (at, during) = (copies.path().to_owned(), seen.clone());
    AT_STEP.set(Some(Box::new(move |step| {
        if step == Step::Exchange {
            during.set(kept(&at));
        }
    })));
    let saved = save(&root, &context);
    AT_STEP.set(None);
    assert!(saved.unwrap().recovery_authority().is_none());
    assert_eq!(seen.get(), 1);
    assert_eq!(kept(copies.path()), 0);
}
