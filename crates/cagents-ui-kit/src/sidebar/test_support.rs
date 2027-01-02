//! Fixtures the application's tests share with this module's.

use super::*;
use crate::repository::{
    ChangeArea, ChangeKind, ChangedPath, HeadState, LocalRefRecord, RemoteHead, RemoteRecord,
    RemoteRefRecord, RepoPath, WorkingFiles, WorktreeLock,
};
use uuid::Uuid;

pub fn project_id(value: u128) -> ProjectId {
    ProjectId::from_uuid(Uuid::from_u128(value))
}

pub fn repo_path(value: &str) -> RepoPath {
    RepoPath::parse(value).expect("valid repository path")
}

pub fn ref_name(value: &str) -> ValidatedRefName {
    ValidatedRefName::parse(value).expect("valid ref name")
}

pub fn oid_of(seed: u8) -> Oid {
    Oid::parse(format!("{seed:02x}").repeat(20)).expect("valid object id")
}

pub fn main_key() -> ActiveWorktreeKey {
    ActiveWorktreeKey {
        project_id: project_id(1),
        worktree_id: WorktreeId::from_uuid(Uuid::from_u128(2)),
        canonical_path: PathBuf::from("/repo/main"),
    }
}

pub fn fix_key() -> ActiveWorktreeKey {
    ActiveWorktreeKey {
        project_id: project_id(1),
        worktree_id: WorktreeId::from_uuid(Uuid::from_u128(3)),
        canonical_path: PathBuf::from("/repo/fix-sidebar"),
    }
}

pub fn changed(
    path: RepoPath,
    area: ChangeArea,
    kind: ChangeKind,
    counts: Option<(u64, u64)>,
) -> ChangedPath {
    ChangedPath {
        path,
        old_path: None,
        area,
        kind,
        conflict: None,
        submodule: false,
        added_lines: counts.map(|(added, _)| added),
        removed_lines: counts.map(|(_, removed)| removed),
        index_oid: None,
        link: Some(false),
    }
}

pub fn panel_remote(name: &str, url: &str) -> RemoteRecord {
    RemoteRecord {
        name: name.into(),
        fetch_url: Some(url.into()),
        push_url: None,
        gh_resolved: None,
    }
}

pub fn panel_remote_ref(name: &str) -> RemoteRefRecord {
    let reference = ref_name(name);
    let rest = name.strip_prefix("refs/remotes/").unwrap_or(name);
    let (remote, branch) = rest.split_once('/').unwrap_or((rest, ""));
    RemoteRefRecord {
        name: reference,
        oid: oid_of(0xaa),
        remote: remote.into(),
        branch: branch.into(),
    }
}

/// A worktree on `main`, ahead of `origin/main`, with one entry in each of
/// the four change areas and one unmeasured (binary) count.
pub fn snapshot() -> RepositorySnapshot {
    RepositorySnapshot {
        status: StatusSnapshot {
            untracked_omitted: false,
            untracked_overflow: false,
            untracked_overflow_count: 0,
            untracked_overflow_at_least: false,
            head: HeadState::Branch {
                name: "main".into(),
                oid: oid_of(0x11).to_string(),
            },
            tracking: TrackingState::Compared {
                upstream: "refs/remotes/origin/main".into(),
                ahead: 2,
                behind: 0,
            },
            dirty: DirtyState {
                staged: 1,
                unstaged: 1,
                untracked: 1,
                conflicted: 1,
                submodule: 0,
            },
            entries: vec![
                changed(
                    repo_path("src/app.rs"),
                    ChangeArea::Staged,
                    ChangeKind::Modified,
                    Some((12, 3)),
                ),
                changed(
                    repo_path("assets/logo.png"),
                    ChangeArea::Unstaged,
                    ChangeKind::Modified,
                    None,
                ),
                changed(
                    repo_path("notes.txt"),
                    ChangeArea::Untracked,
                    ChangeKind::Untracked,
                    None,
                ),
                ChangedPath {
                    conflict: Some(ConflictKind::BothModified),
                    ..changed(
                        repo_path("src/sidebar.rs"),
                        ChangeArea::Conflict,
                        ChangeKind::Unmerged,
                        None,
                    )
                },
            ],
        },
        files: WorkingFiles {
            paths: vec![
                repo_path("README.md"),
                repo_path("src/app.rs"),
                repo_path("src/sidebar.rs"),
            ],
            tracked_count: 3,
            ..WorkingFiles::default()
        },
        remotes: vec![panel_remote(
            "origin",
            "https://github.com/example/cagents.git",
        )],
        local_refs: vec![LocalRefRecord {
            name: ref_name("refs/heads/main"),
            oid: oid_of(0x11),
            upstream: Some(ref_name("refs/remotes/origin/main")),
            head: true,
        }],
        remote_refs: vec![panel_remote_ref("refs/remotes/origin/main")],
        remote_heads: vec![RemoteHead {
            remote: "origin".into(),
            target: ref_name("refs/remotes/origin/main"),
        }],
        operation: None,
        upstream_replaced: 0,
        upstream_others: None,
        created_base: None,
    }
}

pub fn source_control() -> SourceControlModel {
    SourceControlModel::ready(main_key(), &snapshot())
}

pub fn panel_worktree(key: &ActiveWorktreeKey, branch: &str) -> SidebarWorktree {
    SidebarWorktree::from_repository(
        &WorktreeRecord {
            id: key.worktree_id,
            path: key.canonical_path.clone(),
            created_at_unix_ms: None,
            head_oid: None,
            branch: Some(format!("refs/heads/{branch}")),
            detached: false,
            bare: false,
            lock: WorktreeLock::default(),
            prunable_reason: None,
        },
        None,
    )
}

/// A project holding both fixture worktrees, so the panel has somewhere to
/// bind and somewhere to rebind to.
pub fn panel_model() -> SidebarModel {
    SidebarModel::ready(
        SidebarMode::Expanded,
        vec![SidebarProject::new(
            project_id(1),
            RepositoryId(Uuid::from_u128(9)),
            "cagents".into(),
            "/repo/cagents".into(),
            vec![
                panel_worktree(&main_key(), "main"),
                panel_worktree(&fix_key(), "fix-sidebar"),
            ],
            Vec::new(),
        )],
    )
    .with_source_control(Some(source_control()))
}

/// A [`panel_model`] that has compared its branch and read its history, with
/// files in folders.
pub fn compared_panel_model() -> SidebarModel {
    let mut model = panel_model();
    let source = model.source_control.as_mut().expect("a bound worktree");
    source.branch_changes = BranchChanges::Ready(std::sync::Arc::new(BranchChangesModel::new(
        crate::repository::BranchComparison {
            base_ref: ref_name("refs/heads/trunk"),
            base_oid: oid_of(0x22),
            head: oid_of(0x11),
            merge_base: oid_of(0x22),
            entries: ["README.md", "src/app.rs"]
                .map(|path| crate::repository::DiffEntry {
                    path: repo_path(path),
                    old_path: None,
                    kind: ChangeKind::Modified,
                    added_lines: Some(4),
                    removed_lines: Some(1),
                })
                .into(),
        },
    )));
    let author = crate::repository::CommitIdentity {
        name: "Author".into(),
        email: "author@example.com".into(),
        timestamp: 0,
        offset_minutes: 0,
    };
    source.append_history(&[commit_by(author)]);
    model
}

/// A [`compared_panel_model`] with the commit in its history open.
pub fn open_commit_panel_model() -> SidebarModel {
    let mut model = compared_panel_model();
    let source = model.source_control.as_mut().expect("a bound worktree");
    let BranchChanges::Ready(branch) = &source.branch_changes else {
        unreachable!("it compared its branch");
    };
    source.commit_changes = Some(CommitChanges {
        commit: source.history[0].clone(),
        visible_files: 200,
        result: Some(Ok(branch
            .rows
            .iter()
            .map(|row| row.entry.clone())
            .collect())),
    });
    model
}

fn commit_by(author: crate::repository::CommitIdentity) -> crate::repository::CommitSummary {
    crate::repository::CommitSummary {
        oid: oid_of(0x11),
        parents: vec![oid_of(0x22)],
        author: author.clone(),
        committer: author,
        subject: "Draw the panel".into(),
        body: String::new(),
    }
}

pub fn focus_on(key: &ActiveWorktreeKey) -> SidebarFocus {
    SidebarFocus::Repository {
        worktree: key.canonical_path.clone(),
    }
}

/// A pane bound to `main` with every panel section open.
pub fn panel_state(model: &SidebarModel) -> SidebarState {
    let mut state = SidebarState::default();
    assert!(state.sync_active_worktree(model, &focus_on(&main_key())));
    for section in PanelSection::ALL {
        if !state.section_expanded(section) {
            state.apply(&SidebarAction::ToggleSection {
                key: main_key(),
                section,
            });
        }
    }
    state
}

/// Runs the widget operations inside `task` against a simulated Files panel
/// containing `rows` (each 24px tall) and named `controls`, returning which
/// file row or named control ended up focused.
pub fn focused_file_row_or_control<T>(
    task: cosmic::iced::Task<T>,
    key: &ActiveWorktreeKey,
    rows: &[RepoPath],
    controls: &[Id],
) -> (Option<RepoPath>, Option<Id>) {
    use cosmic::iced::advanced::widget::operation::{Focusable, Outcome};
    use cosmic::iced::futures::{FutureExt, StreamExt};
    struct Control(bool);
    impl Focusable for Control {
        fn is_focused(&self) -> bool {
            self.0
        }
        fn focus(&mut self) {
            self.0 = true;
        }
        fn unfocus(&mut self) {
            self.0 = false;
        }
    }
    let Some(mut stream) = cosmic::iced::runtime::task::into_stream(task) else {
        return (None, None);
    };
    let mut row_states: Vec<Control> = rows.iter().map(|_| Control(false)).collect();
    let mut control_states: Vec<Control> = controls.iter().map(|_| Control(false)).collect();
    while let Some(Some(action)) = stream.next().now_or_never() {
        let cosmic::iced::runtime::Action::Widget(mut operation) = action else {
            continue;
        };
        loop {
            for (index, path) in rows.iter().enumerate() {
                let bounds = cosmic::iced::Rectangle::new(
                    cosmic::iced::Point::new(0.0, index as f32 * 24.0),
                    cosmic::iced::Size::new(240.0, 24.0),
                );
                let mut enter = worktree_panel::FileRowMarker::Enter {
                    worktree_id: key.worktree_id,
                    path: path.clone(),
                };
                operation.custom(None, bounds, &mut enter);
                operation.focusable(None, bounds, &mut row_states[index]);
                let mut exit = worktree_panel::FileRowMarker::Exit;
                operation.custom(None, bounds, &mut exit);
            }
            for (index, id) in controls.iter().enumerate() {
                operation.focusable(
                    Some(id),
                    cosmic::iced::Rectangle::default(),
                    &mut control_states[index],
                );
            }
            match operation.finish() {
                Outcome::Chain(next) => operation = next,
                _ => break,
            }
        }
    }
    let focused_row = row_states
        .iter()
        .position(|state| state.0)
        .map(|index| rows[index].clone());
    let focused_control = control_states
        .iter()
        .position(|state| state.0)
        .map(|index| controls[index].clone());
    (focused_row, focused_control)
}
