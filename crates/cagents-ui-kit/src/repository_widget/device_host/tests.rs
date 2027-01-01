use super::super::*;
use super::{DeviceFiles, DeviceSave, EarlierSaves, save};
use crate::device_folders::DeviceSession;
use crate::device_service::{Entry, FileSaveFailure, Unanswered};
use crate::editor::unsaved::{self, Place};
use crate::file_watch::{Observed, Reply, device::DeviceWatches};
use crate::fs_safety::FileRevision;
use crate::repository::editor_file::{
    FILE_PART_BYTES, FileFingerprint, FileReadReply, FileWriteOutcome, FileWriteRequest,
    SaveExpectation,
};
use crate::repository::{RepositoryReply, RepositoryRequest};
use std::sync::Mutex;

/// A checkout that exists only on the fixture device: any read of it from
/// this computer's disk finds nothing.
const WORKTREE: &str = "/cagents-device-fixture/checkout";
const DEVICE: &str = "fixture";

#[derive(Debug, Default)]
struct State {
    files: BTreeMap<PathBuf, Vec<u8>>,
    /// Bumped by every change, as a file's modification time is.
    version: i64,
    /// Files whose permissions let nobody write them.
    read_only: BTreeSet<PathBuf>,
    /// Each request's kind, in order.
    asked: Vec<String>,
    /// What the next save does besides answering: lose its answer, after
    /// saving or not.
    lose_next_answer: Option<bool>,
    /// How many saves are answered before `lose_next_answer` applies.
    lose_after: usize,
    delayed_save: Option<FileWriteRequest>,
    /// The device can't be reached.
    unreachable: bool,
    /// The link goes down as the next connection is made.
    drop_at_connect: bool,
    /// Change `path` to these contents after the next part is read.
    change_after_part: Option<(PathBuf, Vec<u8>)>,
    /// The device's cagents predates file reads.
    outdated: bool,
    /// File reads are supported, but they provide no save revision.
    legacy_reads: bool,
    /// The next save's answer names no revision.
    omit_saved_revision: bool,
    /// Reports changes to its files, as a current device does.
    watches: Option<Watches>,
}

struct Watches(Arc<DeviceWatches>);

impl std::fmt::Debug for Watches {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Watches")
    }
}

/// A device answering from memory.
#[derive(Debug, Clone, Default)]
struct FixtureDevice(Arc<Mutex<State>>);

impl FixtureDevice {
    fn with(files: &[(&str, &str)]) -> Self {
        let device = Self::default();
        {
            let mut state = device.0.lock().unwrap();
            for (path, text) in files {
                state.files.insert(path.into(), text.as_bytes().to_vec());
            }
        }
        device
    }

    /// Has the device report changes to its files.
    fn watching(self) -> Self {
        let device = self.clone();
        let watches = DeviceWatches::asking(move |request, cancel| {
            loop {
                let state = device.state();
                if state.unreachable || cancel.is_cancelled() {
                    return Err(Unanswered::Unreached("the link is down".into()));
                }
                let observed: Vec<_> = request
                    .targets
                    .iter()
                    .map(|_| Observed::At(state.version.to_string()))
                    .collect();
                drop(state);
                if request
                    .targets
                    .iter()
                    .zip(&observed)
                    .any(|(watched, observed)| watched.seen.as_ref() != Some(observed))
                {
                    return Ok(Reply { observed });
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });
        self.state().watches = Some(Watches(watches));
        self
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    fn file(&self, path: &str) -> String {
        String::from_utf8(self.state().files[Path::new(path)].clone()).unwrap()
    }

    fn put(&self, path: &str, text: &str) {
        let mut state = self.state();
        state.version += 1;
        state.files.insert(path.into(), text.as_bytes().to_vec());
    }

    fn revision(&self) -> FileRevision {
        Self::file_revision(&self.state())
    }

    fn file_revision(state: &State) -> FileRevision {
        serde_json::from_value(serde_json::json!({
            "device": 1, "inode": 1,
            "changed_seconds": 0, "changed_nanoseconds": state.version
        }))
        .unwrap()
    }

    fn fingerprint(state: &State, bytes: &[u8]) -> FileFingerprint {
        FileFingerprint {
            device: 1,
            inode: 1,
            length: bytes.len() as u64,
            modified: state.version,
            changed: state.version,
        }
    }

    fn write(state: &mut State, request: &FileWriteRequest) -> FileWriteOutcome {
        assert_eq!(request.worktree, Path::new(WORKTREE));
        if request.unless_read_only && state.read_only.contains(&request.path) {
            return FileWriteOutcome::ReadOnly;
        }
        let current = state.files.get(&request.path).cloned().unwrap_or_default();
        let disk_hash = *blake3::hash(&current).as_bytes();
        let SaveExpectation::Observed {
            revision,
            content_hash,
        } = request.expected
        else {
            panic!("the pane must send a revision fence");
        };
        if revision != Self::file_revision(state)
            || content_hash.is_some_and(|hash| hash != disk_hash)
        {
            return FileWriteOutcome::Conflict { disk_hash };
        }
        state.version += 1;
        state
            .files
            .insert(request.path.clone(), request.content.as_bytes().to_vec());
        FileWriteOutcome::SavedObserved {
            revision: (!std::mem::take(&mut state.omit_saved_revision))
                .then(|| Self::file_revision(state)),
            durability_error: None,
        }
    }
}

impl DeviceFiles for FixtureDevice {
    fn connect(&self) -> Result<Box<dyn DeviceSession>, String> {
        let mut state = self.state();
        state.unreachable |= std::mem::take(&mut state.drop_at_connect);
        if state.unreachable {
            return Err("Lost the connection to the fixture device.".into());
        }
        drop(state);
        Ok(Box::new(self.clone()))
    }

    fn save(&self, request: FileWriteRequest) -> Result<FileWriteOutcome, FileSaveFailure> {
        let mut state = self.state();
        state.asked.push("WriteFile".into());
        let lose = if state.lose_after > 0 {
            state.lose_after -= 1;
            None
        } else {
            state.lose_next_answer.take()
        };
        match lose {
            Some(saved) => {
                if saved {
                    Self::write(&mut state, &request);
                } else {
                    state.delayed_save = Some(request);
                }
                Err(FileSaveFailure {
                    message: "Lost the connection to the fixture device.".into(),
                    outcome_unknown: true,
                })
            }
            None => Ok(Self::write(&mut state, &request)),
        }
    }

    fn watch(&self) -> Option<FileWatch> {
        let state = self.state();
        let Watches(watches) = state.watches.as_ref()?;
        Some(FileWatch::through(watches))
    }

    fn name(&self) -> Option<String> {
        Some(DEVICE.into())
    }
}

impl DeviceSession for FixtureDevice {
    fn entries(&mut self, path: &Path) -> Result<(PathBuf, Vec<Entry>), String> {
        let mut state = self.state();
        state.asked.push("List".into());
        let folder = path
            .strip_prefix(WORKTREE)
            .expect("a folder of the checkout");
        let entries = state
            .files
            .keys()
            .filter(|file| file.parent() == Some(folder))
            .map(|file| Entry {
                name: file.file_name().unwrap().to_string_lossy().into_owned(),
                directory: false,
                symlink: false,
            })
            .collect();
        Ok((path.to_owned(), entries))
    }

    fn repository(&mut self, request: RepositoryRequest) -> Result<RepositoryReply, String> {
        let mut state = self.state();
        if state.outdated {
            return Err(format!(
                "{}: unknown variant `ReadFile`",
                crate::repository::UNREADABLE_REQUEST
            ));
        }
        let RepositoryRequest::ReadFile(read) = request else {
            return Err(format!("the fixture answers only reads, not {request:?}"));
        };
        state.asked.push(format!("ReadFile {}", read.offset));
        assert_eq!(read.worktree, Path::new(WORKTREE));
        let Some(bytes) = state.files.get(&read.path).cloned() else {
            return Err(format!(
                "{} isn't in this checkout any more.",
                read.path.display()
            ));
        };
        let fingerprint = Self::fingerprint(&state, &bytes);
        let revision = Self::file_revision(&state);
        let read_only = state.read_only.contains(&read.path);
        if read
            .expected
            .is_some_and(|expected| expected != fingerprint)
        {
            return Ok(RepositoryReply::File(FileReadReply::Changed));
        }
        let start = read.offset as usize;
        let end = (start + FILE_PART_BYTES).min(bytes.len());
        if let Some((path, contents)) = state.change_after_part.take() {
            state.version += 1;
            state.files.insert(path, contents);
        }
        Ok(RepositoryReply::File(FileReadReply::Part {
            source: read.path,
            fingerprint,
            revision: (!state.legacy_reads).then_some(revision),
            read_only,
            total: bytes.len() as u64,
            bytes: bytes[start..end].to_vec(),
        }))
    }

    fn lost(&self) -> bool {
        false
    }
}

fn device_pane(device: &FixtureDevice) -> (RepositoryRuntime, CardId) {
    assert!(
        !Path::new(WORKTREE).exists(),
        "the fixture checkout must not exist on this computer"
    );
    let mut runtime = RepositoryRuntime::new_directory(RepositoryView {
        project: crate::model::ProjectId::new(),
        repository: WORKTREE.into(),
        worktree: WORKTREE.into(),
        selected_file: None,
        reveal: None,
    });
    runtime.set_file_host(FileHost::Device(Arc::new(device.clone())));
    (runtime, CardId::new())
}

async fn open(runtime: &mut RepositoryRuntime, card: CardId, path: &str) {
    let task = runtime.update(RepositoryAction::OpenFile {
        card,
        path: path.into(),
    });
    drop(super::super::test_support::finish(runtime, task).await);
}

async fn type_and_save(runtime: &mut RepositoryRuntime, card: CardId, overwrite: bool) {
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('!')),
    }));
    let task = runtime.request_save(card, overwrite);
    drop(super::super::test_support::finish(runtime, task).await);
}

/// Runs `task` and everything its actions start, as the shell does, until
/// the pane is idle. `finish` drops a save's followups, such as the read of
/// a newer file after a conflict.
async fn settle(runtime: &mut RepositoryRuntime, task: Task<RepositoryAction>) {
    use iced::futures::StreamExt as _;
    let mut tasks = vec![task];
    let mut actions = 0;
    while let Some(task) = tasks.pop() {
        let Some(mut stream) = iced::runtime::task::into_stream(task) else {
            continue;
        };
        while let Some(action) = stream.next().await {
            if let iced::runtime::Action::Output(action) = action {
                actions += 1;
                assert!(actions <= 256, "the pane kept starting work");
                tasks.push(runtime.update(action));
            }
        }
    }
}

fn text(runtime: &RepositoryRuntime) -> String {
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("an editable document");
    };
    document.content.text()
}

/// On a device that can't watch its files, the pane reads its file again when
/// it is told the checkout changed, and never over what was typed into it.
#[tokio::test]
async fn a_file_that_changed_on_the_device_is_read_again() {
    let device = FixtureDevice::with(&[("notes.md", "# Plan\n")]);
    let (mut runtime, card) = device_pane(&device);
    open(&mut runtime, card, "notes.md").await;

    device.put("notes.md", "# Agreed plan\n");
    let changed = runtime.refresh_changed(card);
    settle(&mut runtime, changed).await;
    assert_eq!(text(&runtime), "# Agreed plan\n");
    assert!(!runtime.is_dirty());

    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('!')),
    }));
    let typed = text(&runtime);
    device.put("notes.md", "# Another plan\n");
    let changed = runtime.refresh_changed(card);
    settle(&mut runtime, changed).await;
    assert_eq!(text(&runtime), typed);
    assert!(runtime.is_dirty());
}

/// A device pane reads and saves its file on the device, and takes none
/// of what only this computer's files have: no directory lease, no
/// filesystem watch and no language server.
#[tokio::test]
async fn a_device_pane_reads_and_saves_on_the_device() {
    let device = FixtureDevice::with(&[("notes.md", "# Plan\n")]);
    let (mut runtime, card) = device_pane(&device);
    assert!(runtime.files_on_device());
    open(&mut runtime, card, "notes.md").await;
    assert_eq!(text(&runtime), "# Plan\n");
    assert!(runtime.document_watch.is_none());
    assert!(runtime.worktree_protection.is_none());

    type_and_save(&mut runtime, card, false).await;
    assert_eq!(device.file("notes.md"), "!# Plan\n");
    assert!(!runtime.is_dirty());
    assert_eq!(runtime.save_error(), None);
    assert!(runtime.take_lsp_intents().is_empty());
}

/// A file changed on the device since it was read is not saved over
/// unasked: the pane says so and reads the newer file, and Overwrite saves.
#[tokio::test]
async fn a_save_over_a_file_changed_on_the_device_is_a_conflict() {
    let device = FixtureDevice::with(&[("notes.md", "first\n")]);
    let (mut runtime, card) = device_pane(&device);
    open(&mut runtime, card, "notes.md").await;
    device.put("notes.md", "changed on the device\n");

    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('!')),
    }));
    let task = runtime.request_save(card, false);
    settle(&mut runtime, task).await;
    assert_eq!(device.file("notes.md"), "changed on the device\n");
    assert_eq!(runtime.save_error(), Some(DEVICE_SAVE_CONFLICT));
    // The pane read the newer file, to compare it or keep the edits over it.
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("the buffer stays open");
    };
    assert_eq!(
        document
            .disk_version
            .as_ref()
            .map(|version| version.text.as_str()),
        Some("changed on the device\n")
    );

    let task = runtime.request_save(card, true);
    drop(super::super::test_support::finish(&mut runtime, task).await);
    assert_eq!(device.file("notes.md"), "!first\n");
    assert!(!runtime.is_dirty());
}

/// A file nobody may write is saved over only once the reader says so, as on
/// this computer, and newer text in it is still a conflict then.
#[tokio::test]
async fn a_read_only_file_on_the_device_is_saved_only_when_told_to() {
    let device = FixtureDevice::with(&[("notes.md", "first\n")]);
    device.state().read_only.insert("notes.md".into());
    let (mut runtime, card) = device_pane(&device);
    open(&mut runtime, card, "notes.md").await;
    let protection = |runtime: &RepositoryRuntime| {
        let DocumentState::Editable(document) = &runtime.document else {
            panic!("the buffer stays open");
        };
        document.write_protection
    };

    type_and_save(&mut runtime, card, false).await;
    assert_eq!(device.file("notes.md"), "first\n");
    assert_eq!(text(&runtime), "!first\n");
    assert!(runtime.is_dirty());
    assert_eq!(protection(&runtime), WriteProtection::Refused);

    device.put("notes.md", "theirs\n");
    let task = runtime.request_save(card, true);
    settle(&mut runtime, task).await;
    assert_eq!(device.file("notes.md"), "theirs\n");
    assert_eq!(runtime.save_error(), Some(DEVICE_SAVE_CONFLICT));

    let task = runtime.request_save(card, true);
    settle(&mut runtime, task).await;
    assert_eq!(device.file("notes.md"), "!first\n");

    // The answer holds for as long as the file stays open.
    type_and_save(&mut runtime, card, false).await;
    assert_eq!(device.file("notes.md"), "!!first\n");
    assert_eq!(protection(&runtime), WriteProtection::Allowed);
}

/// A save whose answer was lost is read back: one the device made is
/// saved, and one it may or may not have made retains the buffer's
/// revision until the reader sees a newer file.
#[tokio::test]
async fn a_save_whose_answer_was_lost_is_read_back() {
    let device = FixtureDevice::with(&[("notes.md", "first\n")]);
    let (mut runtime, card) = device_pane(&device);
    open(&mut runtime, card, "notes.md").await;

    device.state().lose_next_answer = Some(true);
    type_and_save(&mut runtime, card, false).await;
    assert_eq!(device.file("notes.md"), "!first\n");
    assert!(!runtime.is_dirty());
    assert!(
        runtime
            .save_error()
            .is_some_and(|warning| warning.contains("might not survive a power cut")),
        "{:?}",
        runtime.save_error()
    );

    // Saved, with its answer lost, by a save the buffer didn't start.
    device.state().lose_next_answer = Some(true);
    let saved = save(
        &device,
        DeviceSave {
            worktree: WORKTREE.into(),
            destination: "notes.md".into(),
            text: "?!first\n".into(),
            disk_hash: blake3::hash(b"!first\n"),
            disk_revision: Some(device.revision()),
            unconfirmed: Vec::new(),
            overwrite: false,
            ask_if_read_only: true,
        },
    );
    assert_eq!(
        saved.earlier,
        EarlierSaves::Settled {
            current: Some(device.revision())
        }
    );
    assert!(matches!(
        saved.result,
        Ok(SaveOutcome::Saved {
            durability: SaveDurability::Unconfirmed { .. },
            ..
        })
    ));

    let old_revision = device.revision();
    device.state().unreachable = true;
    device.state().lose_next_answer = Some(true);
    let unknown = save(
        &device,
        DeviceSave {
            worktree: WORKTREE.into(),
            destination: "notes.md".into(),
            text: "again\n".into(),
            disk_hash: blake3::hash(b"?!first\n"),
            disk_revision: Some(device.revision()),
            unconfirmed: Vec::new(),
            overwrite: false,
            ask_if_read_only: true,
        },
    );
    assert_eq!(
        unknown.earlier,
        EarlierSaves::Joined {
            held_to: old_revision
        }
    );
    assert!(
        matches!(&unknown.result, Err(FileIoError::Device(message)) if message.contains("may or may not have saved notes.md")),
        "{:?}",
        unknown.result
    );
    // The unconfirmed save made a new revision while the device was
    // unreachable. That version is the buffer's own, so the next save goes
    // over it rather than calling it someone else's change.
    device.state().unreachable = false;
    let again = save(
        &device,
        DeviceSave {
            worktree: WORKTREE.into(),
            destination: "notes.md".into(),
            text: "again and more\n".into(),
            disk_hash: blake3::hash(b"?!first\n"),
            disk_revision: Some(old_revision),
            unconfirmed: vec![(old_revision, blake3::hash(b"again\n"))],
            overwrite: false,
            ask_if_read_only: true,
        },
    );
    assert!(
        matches!(
            again.result,
            Ok(SaveOutcome::Saved {
                durability: SaveDurability::Durable,
                ..
            })
        ),
        "{:?}",
        again.result
    );
    assert_eq!(again.earlier, EarlierSaves::Settled { current: None });
    assert_eq!(again.revision, Some(device.revision()));
    assert_eq!(device.file("notes.md"), "again and more\n");

    // Text the buffer never saved is still someone else's change.
    device.put("notes.md", "edited on the device\n");
    let refused = save(
        &device,
        DeviceSave {
            worktree: WORKTREE.into(),
            destination: "notes.md".into(),
            text: "mine\n".into(),
            disk_hash: blake3::hash(b"again and more\n"),
            disk_revision: again.revision,
            unconfirmed: vec![(old_revision, blake3::hash(b"again\n"))],
            overwrite: false,
            ask_if_read_only: true,
        },
    );
    assert!(matches!(refused.result, Ok(SaveOutcome::Conflict { .. })));
    assert_eq!(device.file("notes.md"), "edited on the device\n");
}

#[tokio::test]
async fn returning_to_saved_text_can_fence_an_unconfirmed_write() {
    let device = FixtureDevice::with(&[("notes.md", "first\n")]);
    let (mut runtime, card) = device_pane(&device);
    open(&mut runtime, card, "notes.md").await;
    let baseline = device.revision();
    device.state().lose_next_answer = Some(false);
    type_and_save(&mut runtime, card, false).await;
    assert!(
        runtime
            .save_error()
            .unwrap()
            .contains("hasn't saved notes.md yet")
    );

    drop(runtime.update(RepositoryAction::Undo { card }));
    assert_eq!(text(&runtime), "first\n");
    assert!(!runtime.is_dirty());
    assert!(runtime.can_save());
    let task = runtime.request_save(card, false);
    settle(&mut runtime, task).await;
    assert_eq!(runtime.save_error(), None);
    assert_ne!(device.revision(), baseline);

    let mut state = device.state();
    let delayed = state
        .delayed_save
        .take()
        .expect("the earlier request is still waiting");
    assert!(matches!(
        FixtureDevice::write(&mut state, &delayed),
        FileWriteOutcome::Conflict { .. }
    ));
    drop(state);
    assert_eq!(device.file("notes.md"), "first\n");
}

/// A file larger than one part is read in parts of one version, starting
/// over when it changes between them.
#[test]
fn a_file_that_changes_between_parts_is_read_again() {
    let large = "a".repeat(FILE_PART_BYTES + 10);
    let device = FixtureDevice::with(&[("large.txt", &large)]);
    device.state().change_after_part = Some(("large.txt".into(), "small\n".into()));
    let read = FileHost::Device(Arc::new(device.clone()))
        .read(
            Path::new(WORKTREE),
            Path::new("large.txt"),
            crate::editor::PdfTone::Original,
            None,
            None,
        )
        .unwrap();
    let (origin, loaded) = read.into_parts();
    assert!(matches!(
        origin,
        crate::editor::ReadOrigin::Device { revision: Some(_) }
    ));
    assert!(matches!(
        loaded.unwrap().content,
        FileContent::Editable { ref text, .. } if text == "small\n"
    ));
    assert_eq!(
        device.state().asked,
        ["ReadFile 0", "ReadFile 4194304", "ReadFile 0"]
    );
}

/// A device whose cagents predates file reads is named, with what to do.
#[test]
fn an_outdated_device_says_to_update_it() {
    let device = FixtureDevice::with(&[("notes.md", "text\n")]);
    device.state().outdated = true;
    let read = FileHost::Device(Arc::new(device))
        .read(
            Path::new(WORKTREE),
            Path::new("notes.md"),
            crate::editor::PdfTone::Original,
            None,
            None,
        )
        .unwrap();
    let error = read.into_parts().1.unwrap_err().to_string();
    assert!(error.contains("older cagents"), "{error}");
    assert!(error.contains("Update"), "{error}");
}

#[tokio::test]
async fn an_older_device_can_read_without_accepting_an_unfenced_save() {
    let device = FixtureDevice::with(&[("notes.md", "first\n")]);
    device.state().legacy_reads = true;
    let (mut runtime, card) = device_pane(&device);
    open(&mut runtime, card, "notes.md").await;
    type_and_save(&mut runtime, card, false).await;
    assert_eq!(device.file("notes.md"), "first\n");
    assert_eq!(text(&runtime), "!first\n");
    assert!(runtime.is_dirty());
    assert!(
        runtime
            .save_error()
            .unwrap()
            .contains("older cagents that can't save files"),
        "{:?}",
        runtime.save_error()
    );
    assert!(
        !device
            .state()
            .asked
            .iter()
            .any(|request| request == "WriteFile")
    );
}

/// A folder tab on the device lists the device's folder.
#[test]
fn a_device_folder_tab_lists_the_devices_folder() {
    let device = FixtureDevice::with(&[("notes.md", "a"), ("todo.md", "b")]);
    let host = FileHost::Device(Arc::new(device.clone()));
    let Ok(FileListRead::Listed(None, files)) =
        host.list_files(Path::new(WORKTREE), true, None, &CancellationToken::new())
    else {
        panic!("a folder tab lists its top level");
    };
    assert_eq!(
        files
            .iter()
            .map(|file| file.path.clone())
            .collect::<Vec<_>>(),
        [PathBuf::from("notes.md"), PathBuf::from("todo.md")]
    );
    assert_eq!(device.state().asked, ["List"]);
}

/// A retried save with no receipt keeps the draft. If a held request
/// later writes, the next save goes over that version, the buffer's own,
/// without a conflict.
#[tokio::test]
async fn a_pane_saves_over_its_own_unconfirmed_save_once_it_lands() {
    let device = FixtureDevice::with(&[("notes.md", "first\n")]);
    let (mut runtime, card) = device_pane(&device);
    open(&mut runtime, card, "notes.md").await;

    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('!')),
    }));
    // Saved again while the first may still be waiting on the device.
    for _ in 0..2 {
        device.state().lose_next_answer = Some(false);
        let task = runtime.request_save(card, false);
        drop(super::super::test_support::finish(&mut runtime, task).await);
    }
    assert!(runtime.is_dirty());
    assert!(
        runtime
            .save_error()
            .is_some_and(|error| error.contains("hasn't saved notes.md yet")),
        "{:?}",
        runtime.save_error()
    );
    {
        let mut state = device.state();
        let delayed = state.delayed_save.take().expect("a held save");
        assert!(matches!(
            FixtureDevice::write(&mut state, &delayed),
            FileWriteOutcome::SavedObserved { .. }
        ));
    }
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('!')),
    }));
    let task = runtime.request_save(card, false);
    settle(&mut runtime, task).await;
    assert_eq!(runtime.save_error(), None);
    assert_eq!(device.file("notes.md"), "!!first\n");
    assert!(!runtime.is_dirty());
    assert!(!runtime.can_save());
}

/// Overwrite replaces the version the reader was shown. One that arrived
/// after they looked is shown in its place rather than replaced unseen.
#[tokio::test]
async fn overwrite_replaces_only_the_version_the_reader_saw() {
    let device = FixtureDevice::with(&[("notes.md", "first\n")]);
    let (mut runtime, card) = device_pane(&device);
    open(&mut runtime, card, "notes.md").await;
    device.put("notes.md", "seen\n");
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('!')),
    }));
    let task = runtime.request_save(card, false);
    settle(&mut runtime, task).await;
    assert_eq!(runtime.save_error(), Some(DEVICE_SAVE_CONFLICT));

    device.put("notes.md", "unseen\n");
    let task = runtime.request_save(card, true);
    settle(&mut runtime, task).await;
    assert_eq!(device.file("notes.md"), "unseen\n");
    assert_eq!(runtime.save_error(), Some(DEVICE_SAVE_CONFLICT));
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("the buffer stays open");
    };
    assert_eq!(
        document
            .disk_version
            .as_ref()
            .map(|version| version.text.as_str()),
        Some("unseen\n")
    );

    let task = runtime.request_save(card, true);
    settle(&mut runtime, task).await;
    assert_eq!(device.file("notes.md"), "!first\n");
    assert!(!runtime.is_dirty());
}

/// A save whose answer named no revision leaves the next save to find the
/// file's version, which it takes only while the file holds that save.
#[tokio::test]
async fn a_save_answered_without_a_revision_finds_it_before_saving_again() {
    let device = FixtureDevice::with(&[("notes.md", "first\n")]);
    let (mut runtime, card) = device_pane(&device);
    open(&mut runtime, card, "notes.md").await;
    device.state().omit_saved_revision = true;
    type_and_save(&mut runtime, card, false).await;
    assert_eq!(device.file("notes.md"), "!first\n");
    assert!(!runtime.is_dirty());

    type_and_save(&mut runtime, card, false).await;
    assert_eq!(runtime.save_error(), None);
    assert_eq!(device.file("notes.md"), "!!first\n");

    device.state().omit_saved_revision = true;
    type_and_save(&mut runtime, card, false).await;
    device.put("notes.md", "edited on the device\n");
    let task = {
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Edit(text_editor::Edit::Insert('!')),
        }));
        runtime.request_save(card, false)
    };
    settle(&mut runtime, task).await;
    assert_eq!(device.file("notes.md"), "edited on the device\n");
    assert_eq!(runtime.save_error(), Some(DEVICE_SAVE_CONFLICT));
}

/// A save held to a version it adopted, whose answer was lost, may still
/// land on that version. Saving the same text the file already holds there
/// must move the file past it, or the held save would replace what the
/// pane reported saved.
#[tokio::test]
async fn an_adopted_save_that_was_lost_cannot_replace_a_later_one() {
    let device = FixtureDevice::with(&[("notes.md", "first\n")]);
    let (mut runtime, card) = device_pane(&device);
    open(&mut runtime, card, "notes.md").await;

    // B, held to the first version, waits on the device and then lands.
    device.state().lose_next_answer = Some(false);
    type_and_save(&mut runtime, card, false).await;
    {
        let mut state = device.state();
        let delayed = state.delayed_save.take().expect("a held save");
        assert!(matches!(
            FixtureDevice::write(&mut state, &delayed),
            FileWriteOutcome::SavedObserved { .. }
        ));
    }
    assert_eq!(device.file("notes.md"), "!first\n");

    // C is refused at the first version, sent again held to B's, and that
    // answer is lost while it waits.
    {
        let mut state = device.state();
        state.lose_after = 1;
        state.lose_next_answer = Some(false);
    }
    type_and_save(&mut runtime, card, false).await;
    assert_eq!(device.file("notes.md"), "!first\n");
    assert!(
        runtime
            .save_error()
            .is_some_and(|error| error.contains("hasn't saved notes.md yet")),
        "{:?}",
        runtime.save_error()
    );

    // Back to B, which the file already holds; its answer is lost too.
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Backspace),
    }));
    assert_eq!(text(&runtime), "!first\n");
    assert!(runtime.can_save());
    let held_c = device.state().delayed_save.take().expect("C waits");
    device.state().lose_next_answer = Some(true);
    let task = runtime.request_save(card, false);
    settle(&mut runtime, task).await;

    // C finally reaches the device, and must find the file moved on.
    let mut state = device.state();
    assert!(matches!(
        FixtureDevice::write(&mut state, &held_c),
        FileWriteOutcome::Conflict { .. }
    ));
    drop(state);
    assert_eq!(device.file("notes.md"), "!first\n");
    assert!(!runtime.is_dirty());
    assert_eq!(text(&runtime), "!first\n");
}

#[tokio::test]
async fn device_images_above_8mib_use_the_dedicated_image_limit() {
    use crate::editor::{MAX_EDITABLE_FILE_BYTES, MAX_IMAGE_FILE_BYTES, OversizeKind};
    use std::io::Cursor;

    let mut png = Vec::new();
    image::RgbaImage::from_pixel(4, 4, image::Rgba([20, 40, 60, 255]))
        .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    let iend_offset = png.len() - 12;
    let pad_len = (MAX_EDITABLE_FILE_BYTES as usize) + 1024;
    let mut big_png = Vec::with_capacity(png.len() + pad_len + 12);
    big_png.extend_from_slice(&png[..iend_offset]);
    big_png.extend_from_slice(&(pad_len as u32).to_be_bytes());
    big_png.extend_from_slice(b"tESt");
    big_png.extend(std::iter::repeat_n(b'a', pad_len));
    big_png.extend_from_slice(&0u32.to_be_bytes());
    big_png.extend_from_slice(&png[iend_offset..]);

    let device = FixtureDevice::default();
    device.state().files.insert("large.png".into(), big_png);
    let (mut runtime, card) = device_pane(&device);
    open(&mut runtime, card, "large.png").await;
    assert!(matches!(
        runtime.document,
        DocumentState::Image { ref image, .. } if image.width == 4 && image.height == 4
    ));

    // A PNG header reporting a file larger than MAX_IMAGE_FILE_BYTES is refused
    // under OversizeKind::Image without downloading the body.
    struct OversizePngSession;
    impl DeviceSession for OversizePngSession {
        fn entries(&mut self, path: &Path) -> Result<(PathBuf, Vec<Entry>), String> {
            Ok((path.to_owned(), Vec::new()))
        }

        fn repository(&mut self, request: RepositoryRequest) -> Result<RepositoryReply, String> {
            match request {
                RepositoryRequest::ReadFile(read) => {
                    Ok(RepositoryReply::File(FileReadReply::Part {
                        source: read.path,
                        fingerprint: FileFingerprint {
                            device: 1,
                            inode: 2,
                            length: MAX_IMAGE_FILE_BYTES + 1,
                            modified: 1,
                            changed: 1,
                        },
                        revision: None,
                        read_only: false,
                        total: MAX_IMAGE_FILE_BYTES + 1,
                        bytes: b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec(),
                    }))
                }
                other => Err(format!("unexpected request: {other:?}")),
            }
        }

        fn lost(&self) -> bool {
            false
        }
    }
    let mut session = OversizePngSession;
    let (loaded, _revision) = super::read(
        &mut session,
        Path::new(WORKTREE),
        Path::new("too-big.png"),
        crate::editor::PdfTone::Original,
        |_| false,
    )
    .unwrap();
    assert!(matches!(
        loaded.content,
        FileContent::ReadOnly(ReadOnlyReason::Oversize {
            limit: MAX_IMAGE_FILE_BYTES,
            kind: OversizeKind::Image,
            ..
        })
    ));
}

/// Waits for the device to report a change and reads it, as the shell does.
async fn hear(runtime: &mut RepositoryRuntime, card: CardId) {
    let watch = runtime.document_watch.as_ref().unwrap().clone();
    tokio::time::timeout(
        super::super::test_support::SETTLE_LIMIT,
        watch.receiver().recv(),
    )
    .await
    .expect("the device reports the change")
    .unwrap();
    let task = runtime.update(RepositoryAction::DocumentChanged {
        card,
        watch: watch.id(),
    });
    settle(runtime, task).await;
}

/// A file an agent edits on the device changes in front of the reader, whose
/// own edits stay and whose lost link leaves the text alone until it is back.
#[tokio::test(flavor = "multi_thread")]
async fn an_open_device_file_follows_changes_on_the_device() {
    let device = FixtureDevice::with(&[("notes.md", "first\n")]).watching();
    let (mut runtime, card) = device_pane(&device);
    open(&mut runtime, card, "notes.md").await;
    assert_eq!(text(&runtime), "first\n");
    let reads = device.state().asked.len();

    device.put("notes.md", "second\n");
    hear(&mut runtime, card).await;
    assert_eq!(text(&runtime), "second\n");
    assert!(!runtime.is_dirty());
    assert_eq!(
        device.state().asked.len(),
        reads + 1,
        "one read for one change"
    );
    drop(runtime.refresh_changed(card));
    assert!(
        !runtime.document_reload_pending && !runtime.document_reading,
        "hearing of the checkout as well does not read it again"
    );

    // The link drops as the change is read.
    {
        let mut state = device.state();
        state.version += 1;
        state.files.insert("notes.md".into(), b"third\n".to_vec());
    }
    let watch = runtime.document_watch.as_ref().unwrap().clone();
    watch.receiver().recv().await.unwrap();
    device.state().unreachable = true;
    let task = runtime.update(RepositoryAction::DocumentChanged {
        card,
        watch: watch.id(),
    });
    settle(&mut runtime, task).await;
    assert_eq!(text(&runtime), "second\n");
    assert_eq!(runtime.save_error(), None);
    device.state().unreachable = false;
    hear(&mut runtime, card).await;
    assert_eq!(text(&runtime), "third\n");

    // Edits the reader has not saved are theirs to keep or give up.
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: text_editor::Action::Edit(text_editor::Edit::Insert('!')),
    }));
    device.put("notes.md", "fourth\n");
    hear(&mut runtime, card).await;
    assert_eq!(text(&runtime), "!third\n");
    assert!(runtime.save_error().is_some());
}

/// Runs `task`, and answers what its read of the file brought rather than
/// give it to the pane.
async fn read_brought(
    runtime: &mut RepositoryRuntime,
    task: Task<RepositoryAction>,
) -> RepositoryAction {
    use iced::futures::StreamExt as _;
    let mut stream = iced::runtime::task::into_stream(task).expect("a read began");
    while let Some(action) = stream.next().await {
        if let iced::runtime::Action::Output(action) = action
            && runtime.accepts_document_read(&action)
        {
            return action;
        }
    }
    panic!("the read brought nothing");
}

/// A log on a slow link has moved on by the time each read of it arrives:
/// what arrived is shown, and what came since is read next.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_file_that_changes_during_its_read_is_shown() {
    let device = FixtureDevice::with(&[("log.txt", "one\n")]).watching();
    let (mut runtime, card) = device_pane(&device);
    let opening = runtime.update(RepositoryAction::OpenFile {
        card,
        path: "log.txt".into(),
    });
    let read = read_brought(&mut runtime, opening).await;
    device.put("log.txt", "one\ntwo\n");
    let watch = runtime.document_watch.as_ref().unwrap().clone();
    watch.receiver().recv().await.unwrap();

    let next = runtime.update(read);
    assert_eq!(text(&runtime), "one\n");
    settle(&mut runtime, next).await;
    assert_eq!(text(&runtime), "one\ntwo\n");
    assert!(!runtime.is_dirty());
}

/// A read that began before a save brings text from before it, which must
/// not take the place of what was saved.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_that_a_save_overtook_is_not_shown() {
    let device = FixtureDevice::with(&[("notes.md", "first\n")]).watching();
    let (mut runtime, card) = device_pane(&device);
    open(&mut runtime, card, "notes.md").await;
    let again = runtime.update(RepositoryAction::ReadAgain { card });
    let read = read_brought(&mut runtime, again).await;
    type_and_save(&mut runtime, card, false).await;
    assert_eq!(device.file("notes.md"), "!first\n");

    let next = runtime.update(read);
    assert_eq!(text(&runtime), "!first\n");
    settle(&mut runtime, next).await;
    assert_eq!(text(&runtime), "!first\n");
    assert_eq!(runtime.save_error(), None);
}

fn type_text(runtime: &mut RepositoryRuntime, card: CardId, text: &str) {
    for character in text.chars() {
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Edit(text_editor::Edit::Insert(character)),
        }));
    }
}

/// Types `!` and saves it over a link that drops before the answer, after the
/// device saved it or, unless it `lands`, before.
async fn save_unanswered(
    device: &FixtureDevice,
    runtime: &mut RepositoryRuntime,
    card: CardId,
    lands: bool,
) {
    {
        let mut state = device.state();
        state.lose_next_answer = Some(lands);
        state.unreachable = true;
    }
    type_and_save(runtime, card, false).await;
    device.state().unreachable = false;
    assert!(
        runtime
            .save_error()
            .is_some_and(|error| error.contains("may or may not have saved notes.md")),
        "{:?}",
        runtime.save_error()
    );
}

/// Reads the open file again in the background, as its watch has it read.
async fn read_again(runtime: &mut RepositoryRuntime, card: CardId) {
    let task = runtime.update(RepositoryAction::ReadAgain { card });
    settle(runtime, task).await;
}

/// The version on disk the reader is asked about.
fn asked_about(runtime: &RepositoryRuntime) -> Option<&str> {
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("an editable document");
    };
    document
        .disk_version
        .as_ref()
        .map(|version| version.text.as_str())
}

/// A save the device made, whose answer was lost, is the buffer's own when
/// the file is read again, however often that is.
#[tokio::test]
async fn a_save_that_landed_unanswered_is_not_someone_elses_change() {
    let device = FixtureDevice::with(&[("notes.md", "first\n")]);
    let (mut runtime, card) = device_pane(&device);
    open(&mut runtime, card, "notes.md").await;
    save_unanswered(&device, &mut runtime, card, true).await;
    assert_eq!(device.file("notes.md"), "!first\n");

    for _ in 0..2 {
        read_again(&mut runtime, card).await;
        assert_eq!(asked_about(&runtime), None);
        assert_eq!(runtime.save_error(), None);
        assert!(!runtime.has_save_conflict());
        assert!(!runtime.is_dirty());
        assert!(!runtime.can_save());
        assert_eq!(text(&runtime), "!first\n");
    }

    // The file is followed again as any other.
    device.put("notes.md", "an agent's\n");
    read_again(&mut runtime, card).await;
    assert_eq!(text(&runtime), "an agent's\n");
    assert_eq!(runtime.save_error(), None);
}

/// What was typed after a save whose answer was lost stays, unsaved, and
/// autosave goes on from the version that save made.
#[tokio::test]
async fn typing_after_an_unanswered_save_is_kept_and_saved() {
    let device = FixtureDevice::with(&[("notes.md", "first\n")]);
    let (mut runtime, card) = device_pane(&device);
    runtime.set_auto_save(true);
    open(&mut runtime, card, "notes.md").await;
    save_unanswered(&device, &mut runtime, card, true).await;
    type_text(&mut runtime, card, "?");

    read_again(&mut runtime, card).await;
    assert_eq!(text(&runtime), "!?first\n");
    assert_eq!(asked_about(&runtime), None);
    assert_eq!(runtime.save_error(), None);
    assert!(runtime.is_dirty());
    assert_eq!(device.file("notes.md"), "!first\n");

    let saving = runtime.auto_save_task(card);
    settle(&mut runtime, saving).await;
    assert_eq!(device.file("notes.md"), "!?first\n");
    assert_eq!(text(&runtime), "!?first\n");
    assert_eq!(runtime.save_error(), None);
    assert!(!runtime.is_dirty());
}

/// Two saves went unanswered and the file holds the first: that one is the
/// buffer's own too, and the text of the second is still to be saved.
#[tokio::test]
async fn the_older_of_two_unanswered_saves_leaves_the_newer_text_unsaved() {
    let device = FixtureDevice::with(&[("notes.md", "first\n")]);
    let (mut runtime, card) = device_pane(&device);
    open(&mut runtime, card, "notes.md").await;
    save_unanswered(&device, &mut runtime, card, true).await;
    save_unanswered(&device, &mut runtime, card, false).await;
    assert_eq!(device.file("notes.md"), "!first\n");

    read_again(&mut runtime, card).await;
    assert_eq!(text(&runtime), "!!first\n");
    assert_eq!(asked_about(&runtime), None);
    assert_eq!(runtime.save_error(), None);
    assert!(runtime.is_dirty());

    let task = runtime.request_save(card, false);
    settle(&mut runtime, task).await;
    assert_eq!(device.file("notes.md"), "!!first\n");
    assert_eq!(runtime.save_error(), None);
    assert!(!runtime.is_dirty());
}

/// An agent's edit is the reader's to decide about, also when it was made to
/// a save whose answer was lost, and also when the agent puts that save's
/// text back later.
#[tokio::test]
async fn an_agents_edit_over_an_unanswered_save_is_still_a_conflict() {
    let device = FixtureDevice::with(&[("notes.md", "first\n")]);
    let (mut runtime, card) = device_pane(&device);
    runtime.set_auto_save(true);
    open(&mut runtime, card, "notes.md").await;
    let opened = device.revision();
    save_unanswered(&device, &mut runtime, card, true).await;
    let landed = device.revision();
    type_text(&mut runtime, card, "?");

    for version in ["!first\nan agent's line\n", "!first\n"] {
        device.put("notes.md", version);
        read_again(&mut runtime, card).await;
        assert_eq!(asked_about(&runtime), Some(version));
        assert!(runtime.has_save_conflict());
        assert_eq!(text(&runtime), "!?first\n");
        assert_eq!(runtime.auto_save_revision(), None);
        assert_eq!(device.file("notes.md"), version);
    }

    // The same without the agent's edit read in between: a later save was
    // held to the version the first one made, and the file has left both.
    let DocumentState::Editable(document) = &mut runtime.document else {
        panic!("the buffer stays open");
    };
    document.resolve_disk_state();
    document.device_unconfirmed = vec![
        (opened, blake3::hash(b"!first\n")),
        (landed, blake3::hash(b"!!first\n")),
    ];
    read_again(&mut runtime, card).await;
    assert_eq!(asked_about(&runtime), Some("!first\n"));
    assert_eq!(text(&runtime), "!?first\n");
}

/// A file whose first read lost the device says so, and opens by itself, on
/// the line asked for, once the device answers again.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_opened_as_the_link_drops_opens_once_it_is_back() {
    let device = FixtureDevice::with(&[("notes.md", "first\nsecond\nthird\n")]).watching();
    let (mut runtime, card) = device_pane(&device);
    device.state().drop_at_connect = true;
    let task = runtime.update(RepositoryAction::OpenFile {
        card,
        path: "notes.md".into(),
    });
    runtime.go_to_line_on_open(3, None);
    settle(&mut runtime, task).await;
    assert!(
        matches!(&runtime.document, DocumentState::Failed { message, .. }
        if message.contains("Lost the connection"))
    );

    device.state().unreachable = false;
    hear(&mut runtime, card).await;
    assert_eq!(text(&runtime), "first\nsecond\nthird\n");
    let DocumentState::Editable(document) = &runtime.document else {
        panic!("the file is open");
    };
    assert_eq!(document.content.cursor().position.line, 2);
    assert_eq!(runtime.save_error(), None);
}

/// `path` in the checkout on `device`, or on this computer.
fn place(device: Option<&str>, path: &str) -> Place {
    Place::new(device.map(str::to_owned), Path::new(WORKTREE).join(path))
}

/// Text typed into a device's file is there again after the window was
/// killed while its save was stuck behind a dead link.
#[tokio::test]
async fn edits_of_a_devices_file_survive_a_kill() {
    const NAME: &str =
        "repository_widget::device_host::tests::edits_of_a_devices_file_survive_a_kill";
    const TYPES_IN: &str = "CAGENTS_TEST_UNSAVED_DEVICE_EDITS";
    if let Some(copies) = std::env::var_os(TYPES_IN) {
        unsaved::keep_in(copies.into());
        let device = FixtureDevice::with(&[("notes.md", "first\n")]);
        let (mut runtime, card) = device_pane(&device);
        open(&mut runtime, card, "notes.md").await;
        type_text(&mut runtime, card, "typed ");
        // Its answer never comes.
        let _save = runtime.request_save(card, false);
        type_text(&mut runtime, card, "on ");
        assert!(runtime.is_saving());
        let kept = runtime.auto_save_task(card);
        tokio::time::pause();
        settle(&mut runtime, kept).await;
        // SAFETY: a signal to this process, which nothing runs after.
        unsafe { libc::raise(libc::SIGKILL) };
        unreachable!("the window was killed");
    }
    if test_support::isolated_test(NAME) {
        return;
    }
    let copies = tempfile::tempdir().unwrap();
    unsaved::keep_in(copies.path().to_owned());
    // Whether that save reached the device or not, what is there is what the
    // text was typed on.
    for on_device in ["first\n", "typed first\n"] {
        let typed = std::process::Command::new(std::env::current_exe().unwrap())
            .args([NAME, "--exact", "--nocapture"])
            .env(TYPES_IN, copies.path())
            .output()
            .unwrap();
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&typed.status),
            Some(libc::SIGKILL),
            "{}",
            String::from_utf8_lossy(&typed.stderr)
        );

        let device = FixtureDevice::with(&[("notes.md", on_device)]);
        let (mut runtime, card) = device_pane(&device);
        open(&mut runtime, card, "notes.md").await;
        assert_eq!(text(&runtime), "typed on first\n");
        assert!(runtime.is_dirty());
        assert_eq!(asked_about(&runtime), None);
        assert_eq!(device.file("notes.md"), on_device);
        let task = runtime.request_save(card, false);
        settle(&mut runtime, task).await;
        assert_eq!(device.file("notes.md"), "typed on first\n");
        assert!(!runtime.is_dirty());
        // Saved, they are nobody's edits any more.
        assert_eq!(unsaved::find(&place(Some(DEVICE), "notes.md")), None);
    }
}

/// Edits to an SVG's text, which the Files dialog took, come back to an
/// editor and stay in it until the file is opened again. Without any, an SVG
/// is a picture.
#[tokio::test]
async fn edits_left_of_a_devices_svg_come_back_as_text() {
    if test_support::isolated_test(
        "repository_widget::device_host::tests::edits_left_of_a_devices_svg_come_back_as_text",
    ) {
        return;
    }
    let drawing = |width: u32| {
        format!("<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"4\"/>\n")
    };
    let copies = tempfile::tempdir().unwrap();
    unsaved::keep_in(copies.path().to_owned());
    let (first, mine) = (drawing(4), drawing(8));
    let device = FixtureDevice::with(&[("plain.svg", &first), ("logo.SVG", &first)]);
    let logo = place(Some(DEVICE), "logo.SVG");
    unsaved::leave_for_test(copies.path(), &logo, &first, &mine);

    let (mut runtime, card) = device_pane(&device);
    open(&mut runtime, card, "plain.svg").await;
    assert!(matches!(runtime.document, DocumentState::Image { .. }));

    let (mut runtime, card) = device_pane(&device);
    open(&mut runtime, card, "logo.SVG").await;
    assert_eq!(text(&runtime), mine);
    assert!(runtime.is_dirty());

    // The pane has the edits now, and no copy of them is there to find.
    read_again(&mut runtime, card).await;
    assert_eq!(text(&runtime), mine);
    assert!(runtime.is_dirty());
    assert_eq!(asked_about(&runtime), None);

    let task = runtime.request_save(card, false);
    settle(&mut runtime, task).await;
    assert_eq!(device.file("logo.SVG"), mine);
    assert!(!runtime.is_dirty());
    read_again(&mut runtime, card).await;
    assert_eq!(text(&runtime), mine);

    let (mut runtime, card) = device_pane(&device);
    open(&mut runtime, card, "logo.SVG").await;
    assert!(matches!(runtime.document, DocumentState::Image { .. }));
}

/// Edits left of a device's file go over that file only, and never over what
/// it holds since without being chosen.
#[tokio::test]
async fn edits_left_of_a_devices_file_come_back_over_that_file() {
    if test_support::isolated_test(
        "repository_widget::device_host::tests::edits_left_of_a_devices_file_come_back_over_that_file",
    ) {
        return;
    }
    let copies = tempfile::tempdir().unwrap();
    unsaved::keep_in(copies.path().to_owned());
    let left = |path: &str| unsaved::find(&place(Some(DEVICE), path)).map(|found| found.text);
    let device = FixtureDevice::with(&[
        ("kept.txt", "first\n"),
        ("given up.txt", "first\n"),
        ("already there.txt", "mine\n"),
        ("newer.txt", "theirs\n"),
        ("elsewhere.txt", "first\n"),
    ]);
    for path in [
        "kept.txt",
        "given up.txt",
        "already there.txt",
        "newer.txt",
        "gone.txt",
    ] {
        unsaved::leave_for_test(
            copies.path(),
            &place(Some(DEVICE), path),
            "first\n",
            "mine\n",
        );
    }
    for other in [None, Some("another")] {
        unsaved::leave_for_test(
            copies.path(),
            &place(other, "elsewhere.txt"),
            "first\n",
            "not here\n",
        );
    }

    // Each opens in a window of its own.
    let opened = async |path: &str| {
        let (mut runtime, card) = device_pane(&device);
        open(&mut runtime, card, path).await;
        (runtime, card)
    };
    let (runtime, _) = opened("elsewhere.txt").await;
    assert_eq!(text(&runtime), "first\n");
    let (runtime, _) = opened("already there.txt").await;
    assert!(!runtime.is_dirty());
    assert_eq!(left("already there.txt"), None);

    let (mut runtime, card) = opened("kept.txt").await;
    assert_eq!(text(&runtime), "mine\n");
    assert!(runtime.is_dirty());
    let task = runtime.request_save(card, false);
    settle(&mut runtime, task).await;
    assert_eq!(device.file("kept.txt"), "mine\n");
    assert_eq!(left("kept.txt"), None);

    let (mut runtime, card) = opened("given up.txt").await;
    assert_eq!(text(&runtime), "mine\n");
    drop(runtime.update(RepositoryAction::DiscardEdits { card }));
    let (runtime, _) = opened("given up.txt").await;
    assert_eq!(text(&runtime), "first\n");
    assert!(!runtime.is_dirty());

    // The device's text was written since, so which to keep is a choice.
    let (mut runtime, card) = opened("newer.txt").await;
    assert_eq!(text(&runtime), "mine\n");
    assert_eq!(asked_about(&runtime), Some("theirs\n"));
    let task = runtime.request_save(card, false);
    settle(&mut runtime, task).await;
    assert_eq!(device.file("newer.txt"), "theirs\n");
    assert_eq!(left("newer.txt").as_deref(), Some("mine\n"));
    drop(runtime.update(RepositoryAction::KeepBufferVersion { card }));
    let task = runtime.request_save(card, false);
    settle(&mut runtime, task).await;
    assert_eq!(device.file("newer.txt"), "mine\n");
    assert_eq!(left("newer.txt"), None);

    // With no file to go over, the text is still there to take.
    let (mut runtime, card) = opened("gone.txt").await;
    assert_eq!(text(&runtime), "mine\n");
    assert!(runtime.is_dirty());
    let task = runtime.request_save(card, false);
    settle(&mut runtime, task).await;
    assert!(
        runtime
            .save_error()
            .is_some_and(|error| error.contains("isn't in this checkout")),
        "{:?}",
        runtime.save_error()
    );
    assert_eq!(left("gone.txt").as_deref(), Some("mine\n"));
    device.put("gone.txt", "back\n");
    read_again(&mut runtime, card).await;
    assert_eq!(text(&runtime), "mine\n");
    assert_eq!(asked_about(&runtime), Some("back\n"));
    assert_eq!(device.file("gone.txt"), "back\n");
}

/// They are there also where the first read lost the device, as when a window
/// comes back before the network does.
#[tokio::test(flavor = "multi_thread")]
async fn edits_left_of_a_devices_file_wait_for_the_link() {
    if test_support::isolated_test(
        "repository_widget::device_host::tests::edits_left_of_a_devices_file_wait_for_the_link",
    ) {
        return;
    }
    let copies = tempfile::tempdir().unwrap();
    unsaved::keep_in(copies.path().to_owned());
    unsaved::leave_for_test(
        copies.path(),
        &place(Some(DEVICE), "notes.md"),
        "first\n",
        "mine\n",
    );
    let device = FixtureDevice::with(&[("notes.md", "first\n")]).watching();
    let (mut runtime, card) = device_pane(&device);
    device.state().drop_at_connect = true;
    open(&mut runtime, card, "notes.md").await;
    assert!(matches!(&runtime.document, DocumentState::Failed { .. }));

    device.state().unreachable = false;
    hear(&mut runtime, card).await;
    assert_eq!(text(&runtime), "mine\n");
    assert!(runtime.is_dirty());
    assert_eq!(asked_about(&runtime), None);
}
