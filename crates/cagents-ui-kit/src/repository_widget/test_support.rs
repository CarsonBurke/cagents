//! Fixtures the application's tests share with this module's.

use super::*;
use cosmic::iced::futures::StreamExt;

/// Re-executes exactly one owning test with private filesystem identity. No
/// environment variable is changed in the parallel parent test process.
pub fn isolated_test(name: &str) -> bool {
    isolated_test_inner(name, false)
}

pub fn isolated_test_inner(name: &str, ignored: bool) -> bool {
    const MARKER: &str = "CAGENTS_ROOTED_SAVE_TEST_CHILD";
    const RECEIPT: &str = "CAGENTS_ROOTED_SAVE_TEST_RECEIPT";
    if std::env::var(MARKER).as_deref() == Ok(name) {
        std::fs::write(
            std::env::var_os(RECEIPT).expect("isolated child receipt"),
            name,
        )
        .unwrap();
        return false;
    }
    let directory = tempfile::tempdir().unwrap();
    let receipt = directory.path().join("entered-test");
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .arg(name)
        .arg("--exact")
        .arg("--nocapture")
        .arg("--test-threads=1")
        .env(MARKER, name)
        .env(RECEIPT, &receipt);
    if ignored {
        command.arg("--ignored");
    }
    for (key, leaf) in [
        ("HOME", "home"),
        ("XDG_RUNTIME_DIR", "runtime"),
        ("XDG_STATE_HOME", "state"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_CACHE_HOME", "cache"),
    ] {
        let path = directory.path().join(leaf);
        std::fs::create_dir(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        command.env(key, path);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "isolated {name} failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(receipt).unwrap(),
        name,
        "the exact owning test must have executed"
    );
    true
}

/// Gives the comparison's text the keyboard, as pressing Tab to it would.
pub fn hold_diff_keyboard(runtime: &RepositoryRuntime) {
    crate::text_selection::document::Document::set_keyboard(runtime, true);
}

/// Positions the open editable document's caret and scroll offset.
pub fn set_editor_cursor_and_scroll(
    runtime: &mut RepositoryRuntime,
    cursor: text_editor::Cursor,
    scroll: text_editor::ScrollPosition,
) {
    let DocumentState::Editable(document) = &mut runtime.document else {
        panic!("editable file");
    };
    document.content.set_cursor(cursor);
    document.content.restore_scroll_position(scroll);
}

/// Answers the comparison `runtime` is waiting on with one of two texts, as
/// its worker would.
pub fn finish_comparison(runtime: &mut RepositoryRuntime, before: &str, after: &str) {
    let comparison = RenderedDiff::Text {
        model: Arc::new(crate::diff_view::build_diff(before, after)),
        old_label: "Base".into(),
        new_label: "Head".into(),
    };
    runtime.set_diff_state(runtime.diff_basis.clone(), DiffState::ready(comparison));
    if runtime.editable_working_diff() {
        runtime.working_diff.applied = runtime.wanted_working_diff();
        runtime.working_diff.error = None;
    }
}

/// Puts `runtime` on the comparison of a commit it followed a change to, with
/// `HEAD` at that commit.
pub fn follow_commit(runtime: &mut RepositoryRuntime) {
    let oid = |digit: &str| crate::repository::Oid::parse(digit.repeat(40)).unwrap();
    let path = PathBuf::from("notes.md");
    runtime.selected = Some(RepositoryFile {
        path: path.clone(),
        ..RepositoryFile::default()
    });
    runtime.source_surface = SourceSurface::Diff;
    runtime.diff_basis = DiffBasis::CommitToParent {
        oid: oid("1"),
        parent: Some(oid("2")),
    };
    finish_comparison(runtime, "before\n", "after\n");
    move_head(runtime, "1");
    runtime.followed = Some(Followed {
        path,
        basis: runtime.diff_basis.clone(),
        reviewed: DiffBasis::IndexToWorktree,
        old_path: None,
        commit: Some(oid("1")),
        head: runtime.list_head.clone().flatten(),
        failures: 0,
        gone: false,
    });
}

/// Has the last list name a `HEAD` whose every digit is `digit`.
pub fn move_head(runtime: &mut RepositoryRuntime, digit: &str) {
    runtime.list_head = Some(Some(digit.repeat(40)));
}

/// What a search for the commit on screen answers: that `HEAD` has it, or with
/// `found` false that Git couldn't be asked.
pub fn search_answer(runtime: &RepositoryRuntime, card: CardId, found: bool) -> RepositoryAction {
    let previous = runtime.diff_basis.clone();
    RepositoryAction::DiffBasisRefreshed {
        identity: runtime.current_identity(card, runtime.selected_path().unwrap().to_path_buf()),
        result: if found {
            Ok(ResolvedBasis::Ready(previous.clone()))
        } else {
            Err("Git didn't answer".into())
        },
        previous,
    }
}

/// Answers the comparison `runtime` is waiting on with why it couldn't be
/// read.
pub fn fail_comparison(runtime: &mut RepositoryRuntime, why: &str) {
    let failed = DiffState::ready(RenderedDiff::Error(why.into()));
    runtime.set_diff_state(runtime.diff_basis.clone(), failed);
}

/// Scrolls the comparison so that new-side `line` is the first row, as the
/// reader would.
pub fn read_line(runtime: &mut RepositoryRuntime, card: CardId, line: u32) {
    let row = runtime
        .diff_model()
        .unwrap()
        .inline_rows
        .iter()
        .position(|row| row.new_line == Some(line))
        .unwrap();
    runtime.reveal_diff_row(row);
    let layout = runtime.diff_layout().unwrap();
    let offset = layout
        .rows(DiffMode::Inline)
        .offset(layout.folded(DiffMode::Inline).display(row));
    drop(runtime.update(RepositoryAction::DiffViewport {
        card,
        offset,
        height: 100.0,
        horizontal: 0.0,
        user_initiated: true,
    }));
}

/// The new-side line of the first row on screen that has one.
pub fn top_line(runtime: &RepositoryRuntime) -> Option<u32> {
    let Some(diff_layout::Anchor::Row { row, .. }) = runtime.current_diff_viewport().row else {
        return None;
    };
    runtime.diff_model()?.inline_rows[row..]
        .iter()
        .find_map(|row| row.new_line)
}

/// Which of the comparison's changes the reader is at, from zero.
pub fn current_change(runtime: &RepositoryRuntime) -> usize {
    runtime.diff_change
}

/// The diff font size and laid-out row height currently applied to `runtime`.
pub fn diff_font_and_row_height(runtime: &RepositoryRuntime) -> (f32, f32) {
    let typography = runtime.diff_typography();
    let row_height = runtime
        .diff_layout()
        .map_or(typography.line_height, |layout| layout.row_height());
    (typography.size, row_height)
}

#[derive(Debug)]
pub struct LoadCompletion {
    pub action: &'static str,
    pub accepted: bool,
    pub stale: bool,
    pub loading: bool,
    pub reading: bool,
    pub attested: bool,
    pub followup_units: usize,
}

#[derive(Debug, Default)]
pub struct TaskTrace {
    pub reads: Vec<LoadCompletion>,
    pub details: Vec<String>,
}

impl TaskTrace {
    /// Whether an actual file-worker completion for the selected document
    /// reached the runtime.
    pub fn answered(&self) -> bool {
        self.reads.iter().any(|read| read.accepted)
    }
}

pub fn load_state(runtime: &RepositoryRuntime) -> String {
    let document = match &runtime.document {
        DocumentState::None => "None".to_owned(),
        DocumentState::Loading { predecessor } => {
            format!("Loading(predecessor={})", predecessor.is_some())
        }
        DocumentState::Editable(_) => "Editable".to_owned(),
        DocumentState::Image { .. } => "Image".to_owned(),
        DocumentState::Pdf { .. } => "Pdf".to_owned(),
        DocumentState::ReadOnly { path, reason } => format!("ReadOnly({path:?}, {reason:?})"),
        DocumentState::Failed { path, message } => format!("Failed({path:?}, {message:?})"),
    };
    format!(
        "document={document}; reading={}; reload_pending={}; attested={}; watch={:?}",
        runtime.document_reading,
        runtime.document_reload_pending,
        runtime.original_read_attested,
        runtime
            .document_watch
            .as_ref()
            .map(|watch| (watch.id(), watch.revision(), watch.error()))
    )
}

/// How long [`finish`] waits before calling the tasks hung. It only guards
/// against a hang; the action limit catches a task that keeps rescheduling
/// itself. The work it waits for can take iced's process-wide font lock,
/// which other tests in the lane hold for up to seconds each while they shape
/// long lines in the unoptimized test profile. In a full `test:ui` run a diff
/// rebuild has taken 8 s, 3.4 s of it in a single wait for that lock; the
/// whole test takes about 0.1 s on its own.
pub const SETTLE_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

pub async fn finish(runtime: &mut RepositoryRuntime, task: Task<RepositoryAction>) -> TaskTrace {
    let mut trace = TaskTrace::default();
    let settled = tokio::time::timeout(SETTLE_LIMIT, async {
        let mut tasks = vec![task];
        let mut actions = 0;
        while let Some(task) = tasks.pop() {
            if let Some(mut stream) = iced::runtime::task::into_stream(task) {
                // initial_load batches listing and reading. Preserve the whole
                // original stream before driving any queued replacement read.
                while let Some(action) = stream.next().await {
                    actions += 1;
                    assert!(
                        actions <= 256,
                        "repository task action limit; trace={:?}; {}",
                        trace.details,
                        load_state(runtime)
                    );
                    if let iced::runtime::Action::Output(action) = action {
                        let read = match &action {
                            RepositoryAction::FileLoadedAt { identity, result }
                            | RepositoryAction::DocumentReloaded { identity, result } => {
                                let kind = if matches!(&action, RepositoryAction::FileLoadedAt { .. }) {
                                    "FileLoadedAt"
                                } else {
                                    "DocumentReloaded"
                                };
                                let accepted = runtime.accepts_selected(identity);
                                let revision = runtime.document_watch.as_ref().map(FileWatch::revision);
                                let read_revision = result.as_ref().ok().and_then(|read| read.watch_revision);
                                let stale = read_revision.zip(revision).is_some_and(|(read, now)| read != now);
                                // These fixtures read their own synthetic files.
                                // Preserve typed outer/inner errors before update.
                                trace.details.push(format!(
                                    "{kind}; path={:?}; identity={identity:?}; accepted={accepted}; result={result:?}; before={}",
                                    identity.worktree.join(&identity.path),
                                    load_state(runtime)
                                ));
                                Some((kind, accepted, stale))
                            }
                            _ => None,
                        };
                        let followup = runtime.update(action);
                        let mut reread = false;
                        if let Some((kind, accepted, stale)) = read {
                            let completion = LoadCompletion {
                                action: kind,
                                accepted,
                                stale,
                                loading: matches!(runtime.document, DocumentState::Loading { .. }),
                                reading: runtime.document_reading,
                                attested: runtime.original_read_attested,
                                followup_units: followup.units(),
                            };
                            reread = accepted && completion.loading && completion.reading;
                            trace.details.push(format!(
                                "{kind}; after={}; followup_units={}",
                                load_state(runtime),
                                completion.followup_units
                            ));
                            trace.reads.push(completion);
                        }
                        if reread {
                            assert!(
                                followup.units() > 0,
                                "accepted read is loading without a reread; trace={:?}",
                                trace.details
                            );
                            tasks.push(followup);
                        } else {
                            // Save, directory refresh, focus/scroll and other
                            // terminal followups keep their original explicit
                            // drivers. In particular, never list Root `/` here.
                            drop(followup);
                        }
                    }
                }
            }
        }
    })
    .await;
    assert!(
        settled.is_ok(),
        "repository tasks did not settle within {SETTLE_LIMIT:?}; trace={:?}; {}",
        trace.details,
        load_state(runtime)
    );
    trace
}

/// A repository runtime positioned on a diff of `notes.txt`, for review
/// integration tests in `cagents-ui-review`.
pub fn diff_runtime(card: CardId) -> (RepositoryRuntime, AsyncIdentity) {
    let mut runtime = RepositoryRuntime::new(RepositoryView {
        project: crate::model::ProjectId::new(),
        repository: PathBuf::from("/repo"),
        worktree: PathBuf::from("/repo"),
        selected_file: None,
        reveal: None,
    });
    let file = RepositoryFile {
        path: PathBuf::from("notes.txt"),
        unstaged: true,
        status: Some(" M".into()),
        ..RepositoryFile::default()
    };
    runtime.files = FileListState::Ready(vec![file.clone()]);
    runtime.selected = Some(file);
    runtime.source_surface = SourceSurface::Diff;
    runtime.diff_basis = DiffBasis::IndexToWorktree;
    let identity = runtime.current_identity(card, PathBuf::from("notes.txt"));
    (runtime, identity)
}

/// Marks the currently open editable document dirty or clean.
pub fn set_document_dirty(runtime: &mut RepositoryRuntime, dirty: bool) {
    let DocumentState::Editable(document) = &mut runtime.document else {
        panic!("the fixture opens a text file");
    };
    document.dirty = dirty;
}

/// Delivers a committed diff result for `path` at `basis`.
pub fn read_committed_diff(
    runtime: &mut RepositoryRuntime,
    card: CardId,
    path: &str,
    basis: &DiffBasis,
    old: &str,
    new: &str,
) {
    drop(runtime.update(RepositoryAction::OpenCommittedFile {
        card,
        path: RepoPath::parse(path).unwrap(),
        old_path: None,
        basis: basis.clone(),
    }));
    let model = crate::diff_view::build_diff(old, new);
    runtime.set_diff_state(
        basis.clone(),
        DiffState::ready(RenderedDiff::Text {
            model: Arc::new(model),
            old_label: "HEAD".into(),
            new_label: "Index".into(),
        }),
    );
}

/// Installs an empty added file comparison on `runtime`.
pub fn show_empty_added_diff(runtime: &mut RepositoryRuntime) {
    let rendered = RenderedDiff::from_content(
        crate::repository::DiffContent::Comparison {
            old: crate::repository::DiffSide::Absent,
            new: crate::repository::DiffSide::Text {
                text: String::new(),
                bytes: 0,
                executable: false,
            },
            old_label: "HEAD".into(),
            new_label: "Index".into(),
        },
        Path::new("notes.txt"),
        crate::settings::SyntaxTheme::Auto,
        Font::MONOSPACE,
        &CancellationToken::new(),
    );
    let basis = runtime.diff_basis.clone();
    runtime.set_diff_state(basis, DiffState::ready(rendered));
}

/// Installs a whitespace-ignored diff model on `runtime`'s current basis.
pub fn set_unspaced_diff(runtime: &mut RepositoryRuntime, old: &str, new: &str) {
    let model = build_working_diff(
        Arc::from(old),
        Arc::from(new),
        Path::new("notes.txt"),
        crate::settings::SyntaxTheme::Auto,
        Font::MONOSPACE,
        true,
        &CancellationToken::new(),
    )
    .expect("not cancelled");
    let basis = runtime.diff_basis.clone();
    runtime.set_diff_state(
        basis,
        DiffState::ready(RenderedDiff::Text {
            model: Arc::new(model),
            old_label: "Base".into(),
            new_label: "Head".into(),
        }),
    );
}

/// Whether `runtime` currently holds a Shift-click review-line anchor.
pub fn has_review_line_anchor(runtime: &RepositoryRuntime) -> bool {
    runtime.review_line_anchor.is_some()
}

/// Builds the current async identity for `(card, path)` on `runtime`.
pub fn current_identity(runtime: &RepositoryRuntime, card: CardId, path: PathBuf) -> AsyncIdentity {
    runtime.current_identity(card, path)
}

/// Whether `runtime` currently renders diff text rows on screen.
pub fn diff_text_visible(runtime: &RepositoryRuntime) -> bool {
    runtime.diff_text_visible()
}

/// The gutter line-comment action `DiffReviewContext` offers for `(old, new)`.
pub fn review_line_action<R: DiffReviewHost>(
    card: CardId,
    runtime: &RepositoryRuntime,
    review: &R,
    path: &str,
    model: &DiffModel,
    old: Option<u32>,
    new: Option<u32>,
) -> Option<RepositoryAction> {
    DiffReviewContext::new(card, runtime, review, path, model).line_action(old, new)
}

/// `(has_annotation(old, new), has_leading_annotation)` from `DiffReviewContext`.
pub fn review_annotation_slots<R: DiffReviewHost>(
    card: CardId,
    runtime: &RepositoryRuntime,
    review: &R,
    path: &str,
    model: &DiffModel,
    old: Option<u32>,
    new: Option<u32>,
) -> (bool, bool) {
    let context = DiffReviewContext::new(card, runtime, review, path, model);
    (
        context.has_annotation(old, new),
        context.has_leading_annotation(),
    )
}

/// Accessibility labels rendered by `view_with_review` for `runtime` and `review`.
pub fn review_view_labels<R: DiffReviewHost>(
    card: CardId,
    runtime: &RepositoryRuntime,
    review: Option<&R>,
) -> Vec<String> {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    let mut element = view_with_review(card, runtime, review, TabFocus::default());
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(1200.0, 800.0)),
    );
    let nodes =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    nodes
        .root()
        .iter()
        .chain(nodes.children())
        .filter_map(|node| node.node().label().map(str::to_owned))
        .collect()
}
