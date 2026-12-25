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
    /// Adds this many bytes to each file.
    padding: usize,
}

impl Reviewed {
    fn answer(&self, request: &RepositoryRequest, ahead: bool) -> RepositoryReply {
        let RepositoryRequest::Diff(request) = request else {
            panic!("only comparisons are read here, not {request:?}");
        };
        let name = request.path.to_string();
        let text = format!("{name}{}", "x".repeat(self.padding));
        self.asked.lock().unwrap().push((name, ahead));
        let side = |text: String| DiffSide::Text {
            bytes: text.len() as u64,
            text,
            executable: false,
        };
        RepositoryReply::Diff(DiffContent::Comparison {
            old: side("old".into()),
            new: side(text),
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
    ) -> Option<RepositoryReply> {
        (!cancel.is_cancelled()).then(|| self.answer(request, true))
    }

    fn save(&self, _: FileWriteRequest) -> Result<FileWriteOutcome, FileSaveFailure> {
        panic!("nothing is saved here")
    }
}

impl DeviceSession for Reviewed {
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

/// The person's step neither waits for the read ahead nor shares the link
/// with it, and its answer, should it still come, is not kept.
#[tokio::test]
async fn a_step_made_before_the_next_file_is_here_ends_that_read() {
    let device = Reviewed::default();
    let mut runtime = pane(&device);
    let task = step(&mut runtime, "a.rs");
    let due = settle(&mut runtime, task).await.unwrap();
    let ahead = runtime.read_ahead(due.clone(), next("b.rs"));
    let cancellation = runtime.read_ahead.as_ref().unwrap().cancellation.clone();
    let task = step(&mut runtime, "b.rs");
    assert!(cancellation.is_cancelled());
    settle(&mut runtime, ahead).await;
    assert!(runtime.read_ahead.is_none());
    settle(&mut runtime, task).await;
    assert_eq!(device.asked(), asked(&[("a.rs", false), ("b.rs", false)]));

    // A question that comes after the person has gone on asks nothing.
    let task = runtime.read_ahead(due, next("c.rs"));
    settle(&mut runtime, task).await;
    assert!(device.asked().is_empty());
}

#[tokio::test]
async fn closing_the_pane_ends_the_read() {
    let device = Reviewed::default();
    let mut runtime = pane(&device);
    let task = step(&mut runtime, "a.rs");
    let due = settle(&mut runtime, task).await.unwrap();
    drop(runtime.read_ahead(due, next("b.rs")));
    let cancellation = runtime.read_ahead.as_ref().unwrap().cancellation.clone();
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

#[tokio::test]
async fn a_large_file_is_not_held() {
    let device = Reviewed {
        padding: MOST_HELD,
        ..Reviewed::default()
    };
    let mut runtime = pane(&device);
    runtime.generation = 1;
    runtime.selected = Some(RepositoryFile {
        path: "a.rs".into(),
        ..RepositoryFile::default()
    });
    runtime.source_surface = SourceSurface::Diff;
    runtime.diff_basis = commit();
    super::super::test_support::finish_comparison(&mut runtime, "old", "new");
    let due = runtime.current_identity(CardId::new(), "a.rs".into());
    let task = runtime.read_ahead(due, next("b.rs"));
    settle(&mut runtime, task).await;
    assert_eq!(device.asked(), asked(&[("b.rs", true)]));
    assert!(runtime.read_ahead.as_ref().unwrap().held.is_none());
}
