use super::super::tests::fixture_oid;
use super::*;
use crate::{
    device_folders::DeviceSession,
    device_service::{Entry, FileSaveFailure},
    repository::{
        RepositoryReply, RepositoryRequest,
        editor_file::{FileWriteOutcome, FileWriteRequest},
    },
};
use std::sync::Mutex;

const WORKTREE: &str = "/cagents-device-fixture/checkout";

/// A device whose every file was "old" and now holds its own name.
#[derive(Debug, Clone, Default)]
struct Reviewed {
    /// Each file asked for, and whether that was ahead of the person.
    asked: Arc<Mutex<Vec<(String, bool)>>>,
    /// Whether what is read ahead of the person gets no answer.
    fails_ahead: bool,
    /// The deadline of each read that was given one.
    deadlines: Arc<Mutex<Vec<Instant>>>,
}

impl Reviewed {
    fn answer(&self, request: &RepositoryRequest, ahead: bool) -> RepositoryReply {
        let RepositoryRequest::Diff(request) = request else {
            panic!("only comparisons are read here, not {request:?}");
        };
        let name = request.path.to_string();
        self.asked.lock().unwrap().push((name.clone(), ahead));
        let side = |text: String| DiffSide::Text {
            bytes: text.len() as u64,
            text,
            executable: false,
        };
        RepositoryReply::Diff(DiffContent::Comparison {
            old: side("old".into()),
            new: side(name),
            old_label: "Base".into(),
            new_label: "Head".into(),
        })
    }

    fn asked(&self) -> Vec<(String, bool)> {
        std::mem::take(&mut *self.asked.lock().unwrap())
    }
}

impl DeviceFiles for Reviewed {
    fn connect(&self) -> Result<Box<dyn DeviceSession>, String> {
        Ok(Box::new(self.clone()))
    }

    fn ahead(
        &self,
        request: &RepositoryRequest,
        cancel: &CancellationToken,
        asked: &AtomicBool,
    ) -> Option<RepositoryReply> {
        if cancel.is_cancelled() {
            return None;
        }
        asked.store(true, Ordering::SeqCst);
        let answer = self.answer(request, true);
        (!self.fails_ahead).then_some(answer)
    }

    fn save(&self, _: FileWriteRequest) -> Result<FileWriteOutcome, FileSaveFailure> {
        panic!("nothing is saved here")
    }
}

impl DeviceSession for Reviewed {
    fn answer_by(&mut self, deadline: Instant) {
        self.deadlines.lock().unwrap().push(deadline);
    }

    fn entries(&mut self, _: &Path) -> Result<(PathBuf, Vec<Entry>), String> {
        panic!("nothing is listed here")
    }

    fn repository(&mut self, request: RepositoryRequest) -> Result<RepositoryReply, String> {
        Ok(self.answer(&request, false))
    }

    fn lost(&self) -> bool {
        false
    }
}

fn pane(device: &Reviewed) -> RepositoryRuntime {
    let mut runtime = RepositoryRuntime::new(RepositoryView {
        project: crate::model::ProjectId::new(),
        repository: WORKTREE.into(),
        worktree: WORKTREE.into(),
        selected_file: None,
        reveal: None,
    });
    runtime.set_file_host(FileHost::Device(Arc::new(device.clone())));
    runtime
}

fn commit() -> DiffBasis {
    DiffBasis::CommitToParent {
        oid: fixture_oid(1),
        parent: Some(fixture_oid(2)),
    }
}

fn next(path: &str) -> NextComparison {
    NextComparison {
        path: path.into(),
        old_path: None,
        basis: commit(),
    }
}

fn step(runtime: &mut RepositoryRuntime, path: &str) -> Task<RepositoryAction> {
    runtime.update(RepositoryAction::OpenCommittedFile {
        card: CardId::new(),
        path: RepoPath::parse(path).unwrap(),
        old_path: None,
        basis: commit(),
    })
}

/// Runs `task` and all it starts, up to the question of what to read next,
/// which is returned.
async fn settle(
    runtime: &mut RepositoryRuntime,
    task: Task<RepositoryAction>,
) -> Option<AsyncIdentity> {
    use iced::futures::StreamExt as _;
    let mut tasks = vec![task];
    let mut due = None;
    while let Some(task) = tasks.pop() {
        let Some(mut stream) = iced::runtime::task::into_stream(task) else {
            continue;
        };
        while let Some(action) = stream.next().await {
            match action {
                iced::runtime::Action::Output(RepositoryAction::ReadAheadDue { identity }) => {
                    due = Some(identity);
                }
                iced::runtime::Action::Output(action) => tasks.push(runtime.update(action)),
                _ => {}
            }
        }
    }
    due
}

fn shown(runtime: &RepositoryRuntime) -> bool {
    matches!(
        runtime.diff_state(&runtime.diff_basis),
        Some(DiffState::Ready(RenderedDiff::Text { .. }, _))
    )
}

fn asked(files: &[(&str, bool)]) -> Vec<(String, bool)> {
    files
        .iter()
        .map(|(name, ahead)| ((*name).to_owned(), *ahead))
        .collect()
}

#[tokio::test]
async fn the_next_file_is_read_once_ahead_and_shown_without_asking_again() {
    let device = Reviewed::default();
    let mut runtime = pane(&device);
    let task = step(&mut runtime, "a.rs");
    let due = settle(&mut runtime, task).await.unwrap();
    let task = runtime.read_ahead(due.clone(), next("b.rs"));
    settle(&mut runtime, task).await;
    // One for each file on screen.
    let task = runtime.read_ahead(due, next("c.rs"));
    settle(&mut runtime, task).await;
    assert_eq!(device.asked(), asked(&[("a.rs", false), ("b.rs", true)]));

    let task = step(&mut runtime, "b.rs");
    let due = settle(&mut runtime, task).await.unwrap();
    assert!(shown(&runtime));
    assert!(device.asked().is_empty(), "it was here already");

    // Another file than the expected one is asked for, and the one read ahead
    // is gone with it.
    let task = runtime.read_ahead(due, next("c.rs"));
    settle(&mut runtime, task).await;
    for path in ["d.rs", "c.rs"] {
        let task = step(&mut runtime, path);
        settle(&mut runtime, task).await;
        assert!(shown(&runtime));
    }
    assert_eq!(
        device.asked(),
        asked(&[("c.rs", true), ("d.rs", false), ("c.rs", false)])
    );
}

/// A pane that shows a.rs and has begun to read b.rs, with that read's task
/// and token. The device is being asked already if `asked_already` says so.
async fn reading_ahead(
    device: &Reviewed,
    asked_already: bool,
) -> (RepositoryRuntime, Task<RepositoryAction>, CancellationToken) {
    let mut runtime = pane(device);
    let task = step(&mut runtime, "a.rs");
    let due = settle(&mut runtime, task).await.unwrap();
    let ahead = runtime.read_ahead(due, next("b.rs"));
    let reading = runtime.read_ahead.as_ref().unwrap().reading.as_ref();
    let reading = reading.unwrap();
    reading.asked.store(asked_already, Ordering::SeqCst);
    let cancellation = reading.cancellation.clone();
    assert_eq!(device.asked(), asked(&[("a.rs", false)]));
    (runtime, ahead, cancellation)
}

/// Asking again would put a second answer behind the one on its way.
#[tokio::test]
async fn a_step_made_before_the_next_file_is_here_takes_that_read_over() {
    let device = Reviewed::default();
    let (mut runtime, ahead, cancellation) = reading_ahead(&device, true).await;
    let task = step(&mut runtime, "b.rs");
    assert!(runtime.read_ahead.is_none());
    assert!(!cancellation.is_cancelled());
    settle(&mut runtime, ahead).await;
    settle(&mut runtime, task).await;
    assert!(shown(&runtime));
    assert_eq!(device.asked(), asked(&[("b.rs", true)]));
}

/// The person's own read has a connection waiting for it.
#[tokio::test]
async fn a_step_made_before_the_device_is_asked_asks_at_once() {
    let device = Reviewed::default();
    let (mut runtime, ahead, cancellation) = reading_ahead(&device, false).await;
    let task = step(&mut runtime, "b.rs");
    assert!(cancellation.is_cancelled());
    settle(&mut runtime, task).await;
    assert!(shown(&runtime));
    settle(&mut runtime, ahead).await;
    assert_eq!(device.asked(), asked(&[("b.rs", false)]));
    assert!(device.deadlines.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_step_to_another_file_ends_the_read() {
    let device = Reviewed::default();
    let (mut runtime, ahead, cancellation) = reading_ahead(&device, true).await;
    let task = step(&mut runtime, "c.rs");
    assert!(cancellation.is_cancelled());
    settle(&mut runtime, ahead).await;
    settle(&mut runtime, task).await;
    assert!(shown(&runtime));
    assert_eq!(device.asked(), asked(&[("c.rs", false)]));
}

#[tokio::test]
async fn a_read_taken_over_ends_when_the_person_goes_on() {
    let device = Reviewed::default();
    let (mut runtime, ahead, cancellation) = reading_ahead(&device, true).await;
    let left = step(&mut runtime, "b.rs");
    let task = step(&mut runtime, "c.rs");
    assert!(cancellation.is_cancelled());
    for task in [ahead, left, task] {
        settle(&mut runtime, task).await;
    }
    assert_eq!(runtime.selected_path(), Some(Path::new("c.rs")));
    assert!(shown(&runtime));
    assert_eq!(device.asked(), asked(&[("c.rs", false)]));
}

/// Whether the read fails or its task never ran, the step asks for itself, by
/// when a read begun at the step would have ended.
#[tokio::test]
async fn a_read_that_gives_nothing_after_the_step_is_made_again() {
    let device = Reviewed {
        fails_ahead: true,
        ..Reviewed::default()
    };
    let (mut runtime, ahead, _) = reading_ahead(&device, true).await;
    let before = crate::device_service::read_deadline();
    let task = step(&mut runtime, "b.rs");
    let after = crate::device_service::read_deadline();
    settle(&mut runtime, ahead).await;
    settle(&mut runtime, task).await;
    assert!(shown(&runtime));
    assert_eq!(device.asked(), asked(&[("b.rs", true), ("b.rs", false)]));
    let deadlines = std::mem::take(&mut *device.deadlines.lock().unwrap());
    assert!(matches!(deadlines[..], [by] if before <= by && by <= after));

    let (mut runtime, ahead, _) = reading_ahead(&device, true).await;
    let task = step(&mut runtime, "b.rs");
    drop(ahead);
    settle(&mut runtime, task).await;
    assert!(shown(&runtime));
    assert_eq!(device.asked(), asked(&[("b.rs", false)]));
}

#[tokio::test]
async fn a_question_that_comes_after_the_person_has_gone_on_asks_nothing() {
    let device = Reviewed::default();
    let mut runtime = pane(&device);
    let task = step(&mut runtime, "a.rs");
    let due = settle(&mut runtime, task).await.unwrap();
    let task = step(&mut runtime, "b.rs");
    settle(&mut runtime, task).await;
    device.asked();
    let task = runtime.read_ahead(due, next("c.rs"));
    settle(&mut runtime, task).await;
    assert!(device.asked().is_empty());
}

#[tokio::test]
async fn closing_the_pane_ends_the_read() {
    let (runtime, _ahead, cancellation) = reading_ahead(&Reviewed::default(), true).await;
    drop(runtime);
    assert!(cancellation.is_cancelled());
}

/// What isn't committed can change before the person gets to it.
#[tokio::test]
async fn only_named_commits_are_read_ahead() {
    let device = Reviewed::default();
    let mut runtime = pane(&device);
    let task = step(&mut runtime, "a.rs");
    let due = settle(&mut runtime, task).await.unwrap();
    device.asked();
    for basis in [DiffBasis::IndexToWorktree, DiffBasis::HeadToIndex] {
        let uncommitted = NextComparison {
            basis,
            ..next("b.rs")
        };
        let task = runtime.read_ahead(due.clone(), uncommitted);
        settle(&mut runtime, task).await;
    }
    assert!(device.asked().is_empty());
}
