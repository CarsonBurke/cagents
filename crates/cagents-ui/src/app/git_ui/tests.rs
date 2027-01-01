use super::*;
use std::{fs, os::unix::fs::PermissionsExt, process::Command};

impl From<(Snapshot, Option<git_watch::Project>)> for LocalRead {
    fn from((snapshot, plan): (Snapshot, Option<git_watch::Project>)) -> Self {
        Self {
            snapshot: Box::new(snapshot),
            plan,
            plan_retry: None,
            error: None,
            failed_worktrees: BTreeSet::new(),
        }
    }
}

fn git(directory: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(directory)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn fixture(directory: &Path) -> Snapshot {
    fs::create_dir_all(directory).unwrap();
    git(directory, &["init", "-b", "main"]);
    git(directory, &["config", "user.name", "Fixture"]);
    git(
        directory,
        &["config", "user.email", "fixture@example.invalid"],
    );
    fs::write(directory.join("tracked.txt"), "original\n").unwrap();
    git(directory, &["add", "tracked.txt"]);
    git(directory, &["commit", "-m", "fixture"]);
    let service = RepositoryService::system("git");
    let cancellation = CancellationToken::default();
    let repository = service.discover(directory, &cancellation).unwrap();
    let mut status_reads = HashMap::new();
    let worktrees = service
        .list_worktrees(&repository.common_dir, &cancellation)
        .unwrap()
        .into_iter()
        .map(|record| {
            let (status, read) = git_watch::StatusRead::read(&record.path, || {
                service.status_with_untracked(&record.path, false, &cancellation)
            })
            .unwrap();
            status_reads.insert(record.id, read);
            (record, Some(status))
        })
        .collect();
    Snapshot {
        repository,
        primary: None,
        worktrees,
        unavailable_checkouts: BTreeSet::new(),
        status_reads,
        heads: HashMap::new(),
        tracks: HashMap::new(),
        pushed: None,
        archived: Arc::default(),
    }
}

#[test]
fn hidden_checkout_keeps_its_recovery_watch() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repo");
    let snapshot = fixture(&root);
    let other_parent = root.join("nested/worktrees");
    fs::create_dir_all(&other_parent).unwrap();
    let topic = other_parent.join("topic");
    git(
        &root,
        &["worktree", "add", "-b", "topic", topic.to_str().unwrap()],
    );
    let topic = topic.canonicalize().unwrap();
    let project = ProjectId::new();
    let topology = || git_watch::Change {
        topology: true,
        ..Default::default()
    };
    let cancellation = CancellationToken::new();
    let (present, _) = read_local(project, snapshot, topology(), cancellation.clone()).unwrap();
    assert!(
        present
            .worktrees
            .iter()
            .any(|(record, _)| record.path == topic)
    );

    let away = topic.with_file_name("temporarily-away");
    fs::rename(&topic, &away).unwrap();
    let (absent, plan) = read_local(project, present, topology(), cancellation.clone()).unwrap();
    assert!(
        !absent
            .worktrees
            .iter()
            .any(|(record, _)| record.path == topic)
    );
    let (wake, changed) = std::sync::mpsc::sync_channel(1);
    let monitor = git_watch::Monitor::start(move || {
        let _ = wake.try_send(());
    })
    .unwrap();
    let next = || {
        changed.recv_timeout(Duration::from_secs(5)).unwrap();
        monitor.drain().remove(&project).unwrap()
    };
    monitor.configure(vec![Arc::new(plan.unwrap())]);
    assert!(next().coverage.is_some());
    fs::create_dir(&topic).unwrap();
    let change = next();
    assert!(change.topology && change.membership);
    let (empty, plan) = read_local(project, absent, change, cancellation.clone()).unwrap();
    assert!(
        !empty
            .worktrees
            .iter()
            .any(|(record, _)| record.path == topic)
    );
    monitor.configure(vec![Arc::new(plan.unwrap())]);
    assert!(next().coverage.is_some());
    fs::rename(away.join(".git"), topic.join(".git")).unwrap();
    let change = next();
    assert!(change.topology && change.membership);
    let (restored, _) = read_local(project, empty, change, cancellation).unwrap();
    let (record, _) = restored
        .worktrees
        .iter()
        .find(|(record, _)| record.path == topic)
        .unwrap();
    assert_eq!(record.branch.as_deref(), Some("refs/heads/topic"));
}

#[test]
fn reordered_catalog_membership_preserves_closure_order_and_surviving_heads() {
    let project = ProjectId::new();
    let root = PathBuf::from("/fixture/catalog-membership-only");
    let records = (0..2048)
        .map(|index| {
            (
                WorktreeRecord {
                    id: WorktreeId::new(),
                    path: root.join(format!("worktree-{index}")),
                    created_at_unix_ms: None,
                    head_oid: None,
                    branch: Some(format!("refs/heads/branch-{index}")),
                    detached: false,
                    bare: false,
                    lock: Default::default(),
                    prunable_reason: None,
                },
                None,
            )
        })
        .collect::<Vec<_>>();
    let head = GitHubRepoKey::new("github.com", None, "fixture", "project").unwrap();
    let previous = Snapshot {
        repository: RepositoryInfo {
            id: crate::repository::RepositoryId::new(),
            selected_path: root.clone(),
            common_dir: root.join(".git"),
            git_dir: root.join(".git"),
            worktree_root: Some(root),
            is_bare: false,
        },
        primary: None,
        heads: records
            .iter()
            .map(|(record, _)| (record.id, head.clone()))
            .collect(),
        worktrees: records,
        unavailable_checkouts: BTreeSet::new(),
        status_reads: HashMap::new(),
        tracks: HashMap::new(),
        pushed: None,
        archived: Arc::default(),
    };
    let mut listed = previous
        .worktrees
        .iter()
        .enumerate()
        .filter(|(index, _)| index % 3 != 0)
        .map(|(_, record)| record.clone())
        .rev()
        .collect::<Vec<_>>();
    // Identity survives both a reordered listing and changed durable fields.
    listed[0].0.path = PathBuf::from("/fixture/moved-checkout");
    listed[0].0.branch = Some("refs/heads/renamed".into());
    let removed = records_removed_outside(project, &previous, None, &listed);
    assert_eq!(
        removed.iter().map(|record| record.id).collect::<Vec<_>>(),
        previous
            .worktrees
            .iter()
            .step_by(3)
            .map(|(record, _)| record.id)
            .collect::<Vec<_>>()
    );
    assert!(removed.iter().all(|record| {
        record.project_id == project && matches!(record.existence, Existence::Closed { .. })
    }));
    let changes = catalog_changes(project, &previous, &listed, removed.clone(), false);
    assert_eq!(changes[..removed.len()], removed);
    assert_eq!(changes.len(), removed.len() + 1);
    assert_eq!(changes.last().unwrap().id, listed[0].0.id);
    assert_eq!(changes.last().unwrap().branch.as_deref(), Some("renamed"));
    assert_eq!(changes.last().unwrap().path, listed[0].0.path);

    // No changed worktree or topology means this read performs no Git or
    // watch discovery. It still prunes stale heads by surviving identity.
    let expected_heads = listed
        .iter()
        .map(|(record, _)| (record.id, head.clone()))
        .collect::<HashMap<_, _>>();
    let (updated, plan) = read_local_with_plan(
        project,
        Snapshot {
            worktrees: listed.clone(),
            ..previous
        },
        Default::default(),
        CancellationToken::default(),
        None,
        &HashMap::new(),
    )
    .unwrap();
    assert!(plan.is_none());
    assert_eq!(updated.worktrees, listed);
    assert_eq!(updated.heads, expected_heads);
    assert!(records_removed_outside(project, &updated, None, &updated.worktrees).is_empty());
}

#[test]
fn local_reads_target_changed_worktrees_and_never_invoke_github() {
    const CHILD: &str = "CAGENTS_LOCAL_GIT_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("gh");
        fs::write(&executable, "#!/bin/sh\n: > \"$HOME/gh-called\"\nexit 19\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        // Keep the configured Git toolchain while intercepting every gh
        // lookup. The distro Git can be older than our required version.
        let configured_path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
        let isolated_path = std::env::join_paths(
            std::iter::once(directory.path().to_path_buf())
                .chain(std::env::split_paths(&configured_path)),
        )
        .unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::git_ui::tests::local_reads_target_changed_worktrees_and_never_invoke_github",
                "--nocapture",
            ])
            .env_clear()
            .env(CHILD, "1")
            .env("HOME", directory.path())
            .env("TMPDIR", directory.path())
            .env("PATH", isolated_path)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(
            directory.path().join("local-git-tested").exists(),
            "isolated test body did not execute"
        );
        assert!(
            !directory.path().join("gh-called").exists(),
            "a local event invoked gh"
        );
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let first = root.join("first");
    let second = root.join("second");
    let mut snapshot = fixture(&first);
    git(
        &first,
        &["worktree", "add", "-b", "second", second.to_str().unwrap()],
    );
    let project = ProjectId::new();
    snapshot = read_local(
        project,
        snapshot,
        git_watch::Change {
            topology: true,
            ..Default::default()
        },
        CancellationToken::default(),
    )
    .unwrap()
    .0;
    let first_id = snapshot
        .worktrees
        .iter()
        .find(|(record, _)| record.path == first)
        .unwrap()
        .0
        .id;
    fs::write(first.join("tracked.txt"), "first edit\n").unwrap();
    fs::write(second.join("tracked.txt"), "second edit\n").unwrap();
    let change = git_watch::Change {
        worktrees: [first_id].into(),
        ..Default::default()
    };
    let (updated, plan) = read_local(
        project,
        snapshot,
        change.clone(),
        CancellationToken::default(),
    )
    .unwrap();
    assert!(
        plan.is_none(),
        "ordinary edits must not re-enumerate watch membership"
    );
    for (record, status) in &updated.worktrees {
        assert_eq!(
            status.as_ref().unwrap().dirty.is_dirty(),
            record.id == first_id,
            "only the changed worktree is reread"
        );
    }
    git(&first, &["switch", "-c", "renamed"]);
    let (updated, _) = read_local(project, updated, change, CancellationToken::default()).unwrap();
    assert_eq!(
        updated
            .worktrees
            .iter()
            .find(|(record, _)| record.id == first_id)
            .unwrap()
            .0
            .branch
            .as_deref(),
        Some("refs/heads/renamed")
    );
    git(
        &first,
        &["worktree", "remove", "--force", second.to_str().unwrap()],
    );
    let (updated, _) = read_local(
        project,
        updated,
        git_watch::Change {
            topology: true,
            ..Default::default()
        },
        CancellationToken::default(),
    )
    .unwrap();
    assert_eq!(updated.worktrees.len(), 1);
    assert_eq!(updated.worktrees[0].0.id, first_id);
    fs::write(
        PathBuf::from(std::env::var_os("HOME").unwrap()).join("local-git-tested"),
        "passed",
    )
    .unwrap();
}

/// A clone with two worktrees, `main` and `feature`, both tracking
/// their `origin` counterparts: (snapshot, seed, work, feature worktree).
fn two_worktree_clone(root: &Path) -> (Snapshot, PathBuf, PathBuf, PathBuf) {
    let seed = root.join("seed");
    fs::create_dir_all(&seed).unwrap();
    git(&seed, &["init", "-b", "main"]);
    git(&seed, &["config", "user.name", "Fixture"]);
    git(&seed, &["config", "user.email", "fixture@example.invalid"]);
    fs::write(seed.join("tracked.txt"), "original\n").unwrap();
    git(&seed, &["add", "tracked.txt"]);
    git(&seed, &["commit", "-m", "fixture"]);
    git(&seed, &["branch", "feature"]);
    let origin = root.join("origin.git");
    git(
        root,
        &[
            "clone",
            "--bare",
            seed.to_str().unwrap(),
            origin.to_str().unwrap(),
        ],
    );
    let work = root.join("work");
    git(
        root,
        &["clone", origin.to_str().unwrap(), work.to_str().unwrap()],
    );
    git(&work, &["config", "user.name", "Fixture"]);
    git(&work, &["config", "user.email", "fixture@example.invalid"]);
    let feature_worktree = root.join("wt-feature");
    git(
        &work,
        &[
            "worktree",
            "add",
            "--track",
            "-b",
            "feature",
            feature_worktree.to_str().unwrap(),
            "origin/feature",
        ],
    );
    let service = RepositoryService::system("git");
    let cancellation = CancellationToken::default();
    let repository = service.discover(&work, &cancellation).unwrap();
    let mut status_reads = HashMap::new();
    let worktrees = service
        .list_worktrees(&repository.common_dir, &cancellation)
        .unwrap()
        .into_iter()
        .map(|record| {
            let (status, read) = git_watch::StatusRead::read(&record.path, || {
                service.status_with_untracked(&record.path, false, &cancellation)
            })
            .unwrap();
            status_reads.insert(record.id, read);
            (record, Some(status))
        })
        .collect::<Vec<_>>();
    assert_eq!(worktrees.len(), 2);
    (
        Snapshot {
            repository,
            primary: None,
            worktrees,
            unavailable_checkouts: BTreeSet::new(),
            status_reads,
            heads: HashMap::new(),
            tracks: HashMap::new(),
            pushed: None,
            archived: Arc::default(),
        },
        seed,
        work,
        feature_worktree,
    )
}

fn status_of(snapshot: &Snapshot, branch: &str) -> StatusSnapshot {
    snapshot
        .worktrees
        .iter()
        .find(|(record, _)| record.branch.as_deref() == Some(branch))
        .and_then(|(_, status)| status.clone())
        .unwrap()
}

#[test]
fn reference_change_recounts_moved_upstreams_without_rereading_status() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let (snapshot, seed, work, feature_worktree) = two_worktree_clone(root);
    let before = snapshot.clone();
    // Advance only feature on the remote, then fetch so that nothing but
    // shared refs moves in the working clone.
    git(&seed, &["checkout", "feature"]);
    fs::write(seed.join("tracked.txt"), "advanced\n").unwrap();
    git(&seed, &["commit", "-a", "-m", "advance feature"]);
    git(&seed, &["checkout", "main"]);
    git(
        &seed,
        &["push", root.join("origin.git").to_str().unwrap(), "feature"],
    );
    git(&work, &["fetch", "origin"]);
    // Uncommitted edits a status re-read would report; a reference-only
    // read must leave both recorded statuses alone, because a worktree's
    // own change event carries that news separately.
    fs::write(work.join("tracked.txt"), "dirty\n").unwrap();
    fs::write(feature_worktree.join("tracked.txt"), "dirty\n").unwrap();
    let updated = read_moved_refs(snapshot);
    // The worktree whose upstream stayed put keeps its recorded status
    // exactly: no status ran again to notice the dirty edit.
    assert_eq!(
        status_of(&updated, "refs/heads/main"),
        status_of(&before, "refs/heads/main")
    );
    // The worktree whose upstream moved is recounted against the new
    // tip, with its recorded changes left as they were.
    let feature = status_of(&updated, "refs/heads/feature");
    assert_eq!(
        feature.tracking,
        TrackingState::Compared {
            upstream: "origin/feature".into(),
            ahead: 0,
            behind: 1,
        }
    );
    assert_eq!(
        feature.entries,
        status_of(&before, "refs/heads/feature").entries
    );
    assert_eq!(
        feature.dirty,
        status_of(&before, "refs/heads/feature").dirty
    );
    // A second identical change reuses the counted pair: the same
    // result, still without re-reading either status.
    let updated = read_moved_refs(updated);
    assert_eq!(
        status_of(&updated, "refs/heads/main"),
        status_of(&before, "refs/heads/main")
    );
    assert_eq!(status_of(&updated, "refs/heads/feature"), feature);
}

/// Reads what a change of shared refs alone calls for.
fn read_moved_refs(snapshot: Snapshot) -> Snapshot {
    read_local_with_plan(
        ProjectId::new(),
        snapshot,
        git_watch::Change {
            references: true,
            ..Default::default()
        },
        CancellationToken::default(),
        None,
        &HashMap::new(),
    )
    .unwrap()
    .0
}

/// As every worktree is whose pull request merged and whose branch the
/// remote then deleted: a commit anywhere must not read all of them again.
#[test]
fn reference_change_does_not_reread_a_worktree_whose_upstream_is_gone() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let (snapshot, seed, work, feature_worktree) = two_worktree_clone(root);
    let before = status_of(&snapshot, "refs/heads/feature");
    let origin = root.join("origin.git");
    git(&origin, &["update-ref", "-d", "refs/heads/feature"]);
    git(&work, &["fetch", "--prune", "origin"]);
    // An edit that only a status would report.
    fs::write(feature_worktree.join("tracked.txt"), "dirty\n").unwrap();
    let gone = TrackingState::Unknown {
        upstream: Some("origin/feature".into()),
    };
    let actual = RepositoryService::system("git")
        .status_with_untracked(&feature_worktree, false, &CancellationToken::default())
        .unwrap();
    assert_eq!(actual.tracking, gone, "what a status says of it");

    let mut updated = read_moved_refs(snapshot);
    for _ in 0..2 {
        let feature = status_of(&updated, "refs/heads/feature");
        assert_eq!(feature.tracking, gone);
        assert_eq!(feature.dirty, before.dirty, "no status ran");
        updated = read_moved_refs(updated);
    }

    // The branch is pushed again with one commit more.
    git(&seed, &["checkout", "feature"]);
    git(&seed, &["commit", "--allow-empty", "-m", "advance feature"]);
    git(&seed, &["push", origin.to_str().unwrap(), "feature"]);
    git(&work, &["fetch", "origin"]);
    let feature = status_of(&read_moved_refs(updated), "refs/heads/feature");
    assert_eq!(
        feature.tracking,
        TrackingState::Compared {
            upstream: "origin/feature".into(),
            ahead: 0,
            behind: 1,
        }
    );
    assert_eq!(feature.dirty, before.dirty, "no status ran");
}

/// A branch can follow a local one, a name that stands for another ref, as
/// after a remote renamed its default branch, or a ref with no remote in its
/// name. The listing covers all of these, but no tags.
#[test]
fn reference_change_recounts_against_every_upstream_the_refs_tell_of() {
    let service = RepositoryService::system("git");
    for (remote, merge, moves, takes_status) in [
        (".", "refs/heads/main", "refs/heads/main", false),
        (
            "origin",
            "refs/heads/renamed",
            "refs/remotes/origin/main",
            false,
        ),
        (".", "refs/remotes/plain", "refs/remotes/plain", false),
        (".", "refs/tags/moving", "refs/tags/moving", true),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let (mut snapshot, _seed, work, feature_worktree) = two_worktree_clone(root);
        git(
            &work,
            &[
                "symbolic-ref",
                "refs/remotes/origin/renamed",
                "refs/remotes/origin/main",
            ],
        );
        git(&work, &["update-ref", "refs/remotes/plain", "main"]);
        git(&work, &["update-ref", "refs/tags/moving", "main"]);
        git(&work, &["config", "branch.feature.remote", remote]);
        git(&work, &["config", "branch.feature.merge", merge]);
        let status = || {
            service
                .status_with_untracked(&feature_worktree, false, &CancellationToken::default())
                .unwrap()
        };
        let before = status();
        for (record, status) in &mut snapshot.worktrees {
            if record.branch.as_deref() == Some("refs/heads/feature") {
                *status = Some(before.clone());
            }
        }
        git(&work, &["commit", "--allow-empty", "-m", "advance main"]);
        git(&work, &["update-ref", moves, "main"]);
        fs::write(feature_worktree.join("tracked.txt"), "dirty\n").unwrap();
        let actual = status();
        assert_ne!(actual.tracking, before.tracking, "{merge}");
        assert_ne!(actual.dirty, before.dirty);

        let feature = status_of(&read_moved_refs(snapshot), "refs/heads/feature");
        assert_eq!(feature.tracking, actual.tracking, "{merge}");
        let expected = if takes_status { &actual } else { &before };
        assert_eq!(feature.dirty, expected.dirty, "{merge}");
    }
}

#[test]
fn reference_change_rereads_status_where_a_head_moved() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let (snapshot, seed, work, _feature_worktree) = two_worktree_clone(root);
    let before = snapshot.clone();
    // Advance main on the remote, fetch, then move the local branch to
    // the fetched tip the way a branch update made elsewhere does.
    fs::write(seed.join("tracked.txt"), "advanced\n").unwrap();
    git(&seed, &["commit", "-a", "-m", "advance main"]);
    git(
        &seed,
        &["push", root.join("origin.git").to_str().unwrap(), "main"],
    );
    git(&work, &["fetch", "origin"]);
    git(&work, &["update-ref", "refs/heads/main", "origin/main"]);
    let (updated, _) = read_local_with_plan(
        ProjectId::new(),
        snapshot,
        git_watch::Change {
            references: true,
            ..Default::default()
        },
        CancellationToken::default(),
        None,
        &HashMap::new(),
    )
    .unwrap();
    // Only a status read can report the new head, so it must have run.
    assert_ne!(
        status_of(&updated, "refs/heads/main").head,
        status_of(&before, "refs/heads/main").head
    );
    assert_eq!(
        status_of(&updated, "refs/heads/main").tracking,
        TrackingState::Compared {
            upstream: "origin/main".into(),
            ahead: 0,
            behind: 0,
        }
    );
}

#[test]
fn configuration_change_reresolves_head_repositories() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let (snapshot, _seed, work, _feature_worktree) = two_worktree_clone(root);
    let before = snapshot.clone();
    assert!(snapshot.heads.is_empty());
    git(
        &work,
        &[
            "config",
            "remote.origin.url",
            "https://github.com/fixture/project.git",
        ],
    );
    let (updated, _) = read_local_with_plan(
        ProjectId::new(),
        snapshot,
        git_watch::Change {
            references: true,
            configuration: true,
            ..Default::default()
        },
        CancellationToken::default(),
        None,
        &HashMap::new(),
    )
    .unwrap();
    // No status re-ran — the recorded statuses are untouched — but the
    // head repositories follow the URLs the configuration now names.
    assert_eq!(
        status_of(&updated, "refs/heads/main"),
        status_of(&before, "refs/heads/main")
    );
    let expected = GitHubRepoKey::new("github.com", None, "fixture", "project").unwrap();
    assert_eq!(updated.heads.len(), 2);
    assert!(updated.heads.values().all(|head| *head == expected));
}

#[test]
fn local_apply_preserves_project_and_pending_row_state() {
    let directory = tempfile::tempdir().unwrap();
    let mut snapshot = fixture(&directory.path().join("repo"));
    let (record, status) = &snapshot.worktrees[0];
    let mut row = SidebarWorktree::from_repository(record, status.as_ref());
    row.deletion = Some(sidebar::RowDeletion::Deleting);
    let mut project = SidebarProject::new(
        ProjectId::new(),
        snapshot.repository.id,
        "Stable project".into(),
        snapshot.repository.common_dir.clone(),
        vec![row],
        Vec::new(),
    );
    project.github_status = "Remote authority unchanged".into();
    project.github_ready = true;
    snapshot.worktrees[0].0.branch = Some("refs/heads/changed".into());
    apply_local(&mut project, &snapshot, None);
    assert_eq!(project.name, "Stable project");
    assert_eq!(project.github_status, "Remote authority unchanged");
    assert!(project.github_ready);
    assert_eq!(
        project.worktrees[0].deletion,
        Some(sidebar::RowDeletion::Deleting)
    );
    assert_eq!(project.worktrees[0].branch.as_deref(), Some("changed"));
}

#[test]
fn sidebar_status_does_not_replace_the_open_panels_change_count() {
    let directory = tempfile::tempdir().unwrap();
    let mut snapshot = fixture(&directory.path().join("repo"));
    let mut app = super::super::tests::context_inspector_test_app(true);
    let project = install_git_project(&mut app, &snapshot).id;
    let card = app.workspace.focused().unwrap();
    app.active_workspace = Some(snapshot.worktrees[0].0.path.clone());
    app.open_pane_inspector_now(card);
    app.context_sections
        .set_open(context_sections::Section::Workspace, true);
    drop(app.project_workspace(false));
    assert!(app.workspace_view_shown().is_some());
    let key = app.sidebar_state.active_worktree().unwrap().clone();
    let mut panel = sidebar::test_support::snapshot();
    let deliver_panel = |app: &mut Cagents, panel: &crate::repository::RepositorySnapshot| {
        drop(app.update(Message::SourceControlLoaded {
            key: key.clone(),
            request: app.refresh_ui.source_generation,
            result: Ok(source_control_ui::source_control_read(
                key.clone(),
                None,
                panel.clone(),
                None,
                FileTree::Deferred,
            )),
        }));
    };
    deliver_panel(&mut app, &panel);
    assert_eq!(app.context_rail_indicators().dirty_count, Some(4));

    let status = snapshot.worktrees[0].1.as_mut().unwrap();
    assert!(status.untracked_omitted);
    status.dirty.unstaged = 3;
    status.tracking = TrackingState::Compared {
        upstream: "refs/remotes/origin/main".into(),
        ahead: 5,
        behind: 1,
    };
    let deliver_sidebar = |app: &mut Cagents| {
        drop(app.update(Message::GitUi(Action::Read {
            project,
            generation: 1,
            result: Ok(Box::new((snapshot.clone(), None).into())),
        })));
    };
    deliver_sidebar(&mut app);
    assert_eq!(app.context_rail_indicators().dirty_count, Some(4));
    let row = &app.sidebar_model.project(project).unwrap().worktrees[0];
    assert_eq!((row.ahead, row.behind), (Some(5), Some(1)));

    // A complete read can clear the count once the checkout is clean.
    panel.status = StatusSnapshot::default();
    deliver_panel(&mut app, &panel);
    deliver_sidebar(&mut app);
    assert_eq!(app.context_rail_indicators().dirty_count, None);

    drop(app.update(Message::Sidebar(SidebarAction::ToggleSection {
        key: key.clone(),
        section: PanelSection::Untracked,
    })));
    deliver_sidebar(&mut app);
    assert_eq!(app.context_rail_indicators().dirty_count, Some(3));
}

#[test]
fn a_worktree_gone_from_the_listing_is_closed_unless_the_application_deleted_it() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let first = root.as_path().join("first");
    let snapshot = fixture(&first);
    for name in ["outside", "inside"] {
        let path = root.as_path().join(name);
        git(
            &first,
            &["worktree", "add", "-b", name, path.to_str().unwrap()],
        );
    }
    let project = ProjectId::new();
    let read = |snapshot| {
        read_local(
            project,
            snapshot,
            git_watch::Change {
                topology: true,
                ..Default::default()
            },
            CancellationToken::default(),
        )
        .unwrap()
        .0
    };
    let previous = read(snapshot);
    let inside = previous
        .worktrees
        .iter()
        .find(|(record, _)| record.path.ends_with("inside"))
        .unwrap()
        .0
        .id;
    let mut state = State::default();
    state
        .entries
        .insert(project, Entry::new(previous.clone(), 1, None));
    for name in ["outside", "inside"] {
        git(&first, &["worktree", "remove", "--force", name]);
    }
    state.forget_worktree(project, inside);
    let listed = read(previous).worktrees;
    assert_eq!(listed.len(), 1);
    let closed = records_removed_outside(project, &state.entries[&project].snapshot, None, &listed);
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].project_id, project);
    assert_eq!(closed[0].path, root.as_path().join("outside"));
    assert_eq!(closed[0].branch.as_deref(), Some("outside"));
    assert!(!closed[0].existence.is_open());
}

#[test]
fn stale_local_completion_cannot_resurrect_a_closed_project() {
    let directory = tempfile::tempdir().unwrap();
    let snapshot = fixture(&directory.path().join("repo"));
    let mut app = super::super::tests::context_inspector_test_app(false);
    let project = ProjectId::new();
    app.refresh_ui
        .git
        .entries
        .insert(project, Entry::new(snapshot.clone(), 2, None));
    app.repository_load.generations.insert(project, 2);
    app.refresh_ui.git.forget(project);
    drop(app.update_git(Action::Read {
        project,
        generation: 2,
        result: Ok(Box::new((snapshot, None).into())),
    }));
    assert!(!app.refresh_ui.git.entries.contains_key(&project));
    assert!(app.sidebar_model.project(project).is_none());
}

#[test]
fn failed_status_read_keeps_its_freshness_and_retries_without_spinning() {
    let directory = tempfile::tempdir().unwrap();
    let mut snapshot = fixture(&directory.path().join("repo"));
    let worktree = snapshot.worktrees[0].0.id;
    let last_read = Instant::now() - FALLBACK_INTERVAL;
    snapshot
        .status_reads
        .get_mut(&worktree)
        .unwrap()
        .completed_at = last_read;
    let (mut app, project) = catalog_app(&snapshot);
    let state = &mut app.refresh_ui.git;
    state.entries.get_mut(&project.id).unwrap().plan =
        Some(Arc::new(catalog_plan(project.id, &snapshot)));
    state
        .work
        .insert((project.id, worktree), git_watch::Interest::Active);
    state.changed(
        project.id,
        git_watch::Change {
            worktrees: [worktree].into(),
            ..Default::default()
        },
    );
    drop(app.start_git_reads());
    assert_eq!(
        app.refresh_ui.git.entries[&project.id].read_at(worktree),
        Some(last_read)
    );
    assert!(
        app.refresh_ui
            .git
            .due(&HashSet::new(), Instant::now())
            .is_empty()
    );

    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new(LocalRead {
            snapshot: Box::new(snapshot),
            plan: None,
            plan_retry: None,
            error: Some("temporary Git error".into()),
            failed_worktrees: [worktree].into(),
        })),
    }));
    app.refresh_ui.git.work.clear();
    let state = &app.refresh_ui.git;
    let entry = &state.entries[&project.id];
    let now = Instant::now();
    let retry = entry.read_retry_at.unwrap();
    assert_eq!(entry.read_at(worktree), Some(last_read));
    assert!(retry > now && retry < now + FALLBACK_INTERVAL);
    assert!(state.due(&HashSet::new(), now).is_empty());
    assert_eq!(
        state.due(&HashSet::new(), retry)[0].1.worktrees,
        [worktree].into()
    );
}

/// What a whole read of `project`'s checkouts answers, once it has run.
fn finished_read(app: &mut Cagents, project: ProjectId) -> Action {
    app.refresh_ui.git.changed(
        project,
        git_watch::Change {
            topology: true,
            ..Default::default()
        },
    );
    let task = app.start_git_reads();
    let Message::GitUi(action) = super::super::tests::task_app_message(task) else {
        panic!("expected a Git read result");
    };
    action
}

/// A project moved while the app runs says so on its row, once, and nothing
/// goes on reading or watching the folder it left (#1114).
#[test]
fn a_moved_project_says_so_on_its_row_and_is_read_no_more() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repo");
    let snapshot = fixture(&root);
    let (mut app, project) = catalog_app(&snapshot);
    // The watcher noticed first, and the window said what it could.
    app.status = Some(git_watch_unavailable(
        project.id,
        &project.name,
        "watch lost",
    ));
    fs::rename(&root, directory.path().join("moved")).unwrap();

    let action = finished_read(&mut app, project.id);
    assert!(matches!(action, Action::Gone { .. }), "{action:?}");
    drop(app.update_git(action));

    let row = app.sidebar_model.project(project.id).unwrap();
    let reason = row.unreachable.as_deref().unwrap();
    assert!(reason.contains(" isn't there. "), "{reason}");
    let detail = row.unreachable_detail.as_deref().unwrap();
    assert!(
        detail.contains(&root.display().to_string()),
        "raw path stays in details: {detail}"
    );
    assert_eq!(row.worktrees.len(), 1, "its checkouts are not forgotten");
    assert!(app.status.is_none(), "a notice repeats the row");
    assert!(app.refresh_ui.gone.contains_key(&project.id));
    assert!(!app.refresh_ui.git.entries.contains_key(&project.id));
    app.refresh_ui.git.changed(
        project.id,
        git_watch::Change {
            topology: true,
            ..Default::default()
        },
    );
    assert_eq!(app.start_git_reads().units(), 0, "it is still read");
}

/// What was said about a project before its folder was found gone is taken
/// back from the notices, where earlier updates filed it. What was said
/// about another project stands, even one of the same name.
#[test]
fn a_gone_projects_filed_git_notices_are_withdrawn() {
    let directory = tempfile::tempdir().unwrap();
    let (mut app, gone) = catalog_app(&fixture(&directory.path().join("gone")));
    let other = install_git_project(&mut app, &fixture(&directory.path().join("other")));
    assert_eq!(gone.name, other.name);
    for project in [gone.id, other.id] {
        app.apply_git_changes([(
            project,
            git_watch::Change {
                error: Some("watch lost".into()),
                ..Default::default()
            },
        )]);
        app.report_status_notice();
        drop(app.update(Message::GitUi(Action::Read {
            project,
            generation: 1,
            result: Err("temporary Git error".into()),
        })));
    }
    let filed = |app: &Cagents| {
        [
            NoticeKey::GitWatch(gone.id),
            NoticeKey::GitStatus(gone.id),
            NoticeKey::GitWatch(other.id),
            NoticeKey::GitStatus(other.id),
        ]
        .map(|key| app.notices.has(key))
    };
    assert_eq!(filed(&app), [true; 4]);

    drop(app.update(Message::GitUi(Action::Gone {
        project: gone.id,
        generation: 1,
        error: "No folder found at /gone".into(),
    })));
    assert_eq!(filed(&app), [false, false, true, true]);
    assert!(app.status.is_none(), "{:?}", app.status);
}

/// What was said about a project that couldn't be followed or read goes once
/// it can be, each by itself.
#[test]
fn git_notices_are_withdrawn_once_the_project_is_followed_and_read_again() {
    let directory = tempfile::tempdir().unwrap();
    let (mut app, project) = catalog_app(&fixture(&directory.path().join("repo")));
    app.apply_git_changes([(
        project.id,
        git_watch::Change {
            error: Some("watch lost".into()),
            ..Default::default()
        },
    )]);
    app.report_status_notice();
    drop(app.update(Message::GitUi(Action::Read {
        project: project.id,
        generation: 1,
        result: Err("temporary Git error".into()),
    })));
    let filed = |app: &Cagents| {
        [
            NoticeKey::GitWatch(project.id),
            NoticeKey::GitStatus(project.id),
        ]
        .map(|key| app.notices.has(key))
    };
    assert_eq!(filed(&app), [true; 2]);

    app.apply_git_changes([(
        project.id,
        git_watch::Change {
            coverage: Some(true),
            ..Default::default()
        },
    )]);
    app.resolve_card_notices();
    assert_eq!(filed(&app), [false, true]);

    // The read that the failed one asked for was dropped with its task.
    let entry = app.refresh_ui.git.entries.get_mut(&project.id).unwrap();
    entry.cancellation = None;
    let action = finished_read(&mut app, project.id);
    assert!(
        matches!(&action, Action::Read { result: Ok(_), .. }),
        "{action:?}"
    );
    drop(app.update(Message::GitUi(action)));
    assert_eq!(filed(&app), [false; 2]);
}

/// A read that fails while the folder is there is tried again as ever, and
/// so is one of a folder that cannot be looked at.
#[test]
fn a_failed_read_of_a_folder_still_there_leaves_its_row_alone() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repo");
    let snapshot = fixture(&root);
    let (mut app, project) = catalog_app(&snapshot);
    fs::remove_file(root.join(".git/HEAD")).unwrap();

    let action = finished_read(&mut app, project.id);
    assert!(matches!(action, Action::Read { .. }), "{action:?}");
    drop(app.update_git(action));

    let row = app.sidebar_model.project(project.id).unwrap();
    assert_eq!(row.unreachable, None);
    assert!(app.refresh_ui.gone.is_empty());
    let entry = &app.refresh_ui.git.entries[&project.id];
    assert!(entry.read_failure.is_some() && entry.read_retry_at.is_some());

    let missing = |path: PathBuf| repository_load::missing_root(&path, None).is_some();
    assert!(missing(directory.path().join("nothing")));
    assert!(!missing(root.join(".git")));
    // Not a folder to look in, which is no answer to whether it is there.
    assert!(!missing(root.join("tracked.txt").join("repo")));
}

/// A main checkout kept apart from its Git directory can go while that stays.
/// The project says so, unless it has linked worktrees, which still work.
#[test]
fn a_moved_checkout_kept_apart_from_its_git_directory_is_gone() {
    for has_linked in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().canonicalize().unwrap();
        let [root, metadata, linked] = ["repo", "metadata", "linked"].map(|name| parent.join(name));
        let mut snapshot = fixture(&root);
        git(
            &root,
            &["init", "--separate-git-dir", metadata.to_str().unwrap()],
        );
        if has_linked {
            git(
                &root,
                &["worktree", "add", "--detach", linked.to_str().unwrap()],
            );
        }
        snapshot.repository = RepositoryService::system("git")
            .discover(&root, &CancellationToken::default())
            .unwrap();
        assert_eq!(snapshot.repository.common_dir, metadata);
        snapshot.primary = Some(root.clone());
        let (mut app, project) = catalog_app(&snapshot);
        app.sidebar_model.projects[0].primary = Some(root.clone());
        fs::rename(&root, parent.join("moved")).unwrap();

        let action = finished_read(&mut app, project.id);
        assert_eq!(
            matches!(action, Action::Gone { .. }),
            !has_linked,
            "{action:?}"
        );
        drop(app.update_git(action));
        let row = app.sidebar_model.project(project.id).unwrap();
        assert_eq!(row.unreachable.is_some(), !has_linked);
        if let Some(reason) = &row.unreachable {
            assert!(reason.contains("repo isn't there. "), "{reason}");
            // Nor does the look for its folder take the Git directory for it.
            let look = app.look_for_unread_project(project.id);
            let Message::RefreshUi(action) = super::super::tests::task_app_message(look) else {
                panic!("expected a look for the folder");
            };
            assert!(
                matches!(
                    action,
                    refresh_ui::Action::RootChecked { present: false, .. }
                ),
                "{action:?}"
            );
        }
    }
}

/// While a separate main checkout is missing, its record stays open beside the
/// linked worktree's, so that one is not taken for it once it is gone too.
#[test]
fn a_missing_main_checkout_leaves_no_linked_worktree_to_pass_for_it() {
    let directory = tempfile::tempdir().unwrap();
    let parent = directory.path().canonicalize().unwrap();
    let [root, metadata, linked] = ["repo", "metadata", "linked"].map(|name| parent.join(name));
    fixture(&root);
    git(
        &root,
        &["init", "--separate-git-dir", metadata.to_str().unwrap()],
    );
    git(
        &root,
        &["worktree", "add", "--detach", linked.to_str().unwrap()],
    );
    let cancellation = CancellationToken::default();
    let loaded = super::super::load_repository_checkout(&root, None, &cancellation).unwrap();
    assert_eq!(loaded.primary.as_ref(), Some(&root));
    let snapshot = Snapshot {
        repository: loaded.repository.unwrap(),
        primary: loaded.primary,
        worktrees: loaded.worktrees,
        unavailable_checkouts: BTreeSet::new(),
        status_reads: HashMap::new(),
        heads: HashMap::new(),
        tracks: HashMap::new(),
        pushed: None,
        archived: Arc::default(),
    };
    let (mut app, project) = catalog_app(&snapshot);
    app.sidebar_model.projects[0].primary = Some(root.clone());
    let (writer, _) = SessionRuntime::open(
        parent.join("window.sqlite3"),
        crate::model::BootId::new("missing-main-checkout"),
    )
    .unwrap();
    let store = writer.operation_store();
    writer.save_project(project.clone());
    writer.save_worktrees(
        snapshot
            .worktrees
            .iter()
            .map(|(record, _)| worktree_ui::worktree_state(project.id, record, Existence::Open)),
    );
    app.session = Some(writer);
    fs::rename(&root, parent.join("moved")).unwrap();

    let action = finished_read(&mut app, project.id);
    drop(app.update_git(action));
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    // The project goes on through its linked worktree, and lists only that.
    let row = app.sidebar_model.project(project.id).unwrap();
    assert_eq!(row.unreachable, None);
    let listed = row.worktrees.iter().map(|row| &row.path);
    assert_eq!(listed.collect::<Vec<_>>(), [&linked]);

    let saved = |path: &Path| {
        store
            .load_worktree(crate::repository::stable_worktree_id(path))
            .unwrap()
            .unwrap()
    };
    let mut rows = [&root, &linked].map(|path| saved(path));
    assert!(rows.iter().all(|row| row.existence.is_open()));
    fs::remove_dir_all(&linked).unwrap();
    let projects = std::slice::from_ref(&project);
    worktree_ui::retire_missing_worktrees(projects, &mut rows);
    assert_eq!(worktree_ui::restored_primary(&project, &rows), None);
}

/// A read that began before the project was read anew says nothing about it.
#[test]
fn a_stale_report_of_a_gone_folder_is_ignored() {
    let directory = tempfile::tempdir().unwrap();
    let snapshot = fixture(&directory.path().join("repo"));
    let (mut app, project) = catalog_app(&snapshot);
    app.repository_load.generations.insert(project.id, 2);
    drop(app.update_git(Action::Gone {
        project: project.id,
        generation: 1,
        error: "No folder found at /repo".into(),
    }));
    let row = app.sidebar_model.project(project.id).unwrap();
    assert_eq!(row.unreachable, None);
    assert!(app.refresh_ui.gone.is_empty());
}

#[test]
fn stale_remote_completion_preserves_the_current_poll_fence() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let project = ProjectId::new();
    app.repository_load.generations.insert(project, 2);
    app.refresh_ui
        .projects
        .insert(project, CancellationToken::new());

    drop(app.update_git(Action::Remote {
        project,
        generation: 1,
        result: Err("late reply".into()),
    }));

    assert!(app.refresh_ui.projects.contains_key(&project));
}
#[test]
fn fallback_local_reads_are_bounded_and_do_not_schedule_remote_reads() {
    let directory = tempfile::tempdir().unwrap();
    let snapshot = fixture(&directory.path().join("repo"));
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.sidebar_model.projects.clear();
    for _ in 0..4 {
        let project = ProjectId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            snapshot.repository.id,
            "Fallback".into(),
            snapshot.repository.common_dir.clone(),
            Vec::new(),
            Vec::new(),
        ));
        app.repository_load.generations.insert(project, 1);
        app.refresh_ui.git.entries.insert(
            project,
            Entry {
                last_full_scan: Instant::now() - FALLBACK_INTERVAL,
                ..Entry::new(snapshot.clone(), 1, Some("watch limit".into()))
            },
        );
    }
    drop(app.git_fallback_tick());
    assert_eq!(
        app.refresh_ui
            .git
            .entries
            .values()
            .filter(|entry| entry.cancellation.is_some())
            .count(),
        LOCAL_WORKERS
    );
    assert_eq!(app.refresh_ui.git.queue.len(), 4 - LOCAL_WORKERS);
    assert!(
        app.refresh_ui.projects.is_empty(),
        "fallback never schedules gh"
    );
}

#[test]
fn failed_watcher_arms_its_exact_retry_deadline() {
    let directory = tempfile::tempdir().unwrap();
    let snapshot = fixture(&directory.path().join("repo"));
    let now = Instant::now();
    let mut state = State::default();
    state.watch_retry_at = Some(now + WATCH_RETRY_INTERVAL);
    state.entries.insert(
        ProjectId::new(),
        Entry {
            cancellation: None,
            read_failure: None,
            last_full_scan: now,
            ..Entry::new(snapshot, 1, Some("watch setup failed".into()))
        },
    );

    assert_eq!(
        state.fallback_refresh_deadline(now),
        Some(now + WATCH_RETRY_INTERVAL)
    );
}

#[test]
fn queued_or_running_fallback_scan_cannot_hold_a_past_deadline() {
    let directory = tempfile::tempdir().unwrap();
    let snapshot = fixture(&directory.path().join("repo"));
    let now = Instant::now();
    let project = ProjectId::new();
    let mut state = State::default();
    state.watch_retry_at = Some(now + WATCH_RETRY_INTERVAL);
    state.entries.insert(
        project,
        Entry {
            cancellation: Some(CancellationToken::new()),
            read_failure: Some("dead mount".into()),
            last_full_scan: now.checked_sub(FALLBACK_INTERVAL).unwrap(),
            ..Entry::new(snapshot, 1, None)
        },
    );

    assert_eq!(
        state.fallback_refresh_deadline(now),
        Some(now + WATCH_RETRY_INTERVAL),
        "a running fallback read must not mask another actionable deadline"
    );
    state.entries.get_mut(&project).unwrap().cancellation = None;
    state.queue.push_back(project);
    assert_eq!(
        state.fallback_refresh_deadline(now),
        Some(now + WATCH_RETRY_INTERVAL),
        "a queued fallback read must likewise not retain its old past id"
    );
}

#[test]
fn fallback_tick_does_not_retry_a_watcher_before_its_deadline() {
    let directory = tempfile::tempdir().unwrap();
    let snapshot = fixture(&directory.path().join("repo"));
    let project = ProjectId::new();
    let retry = Instant::now() + WATCH_RETRY_INTERVAL;
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        snapshot.repository.id,
        "Watched later".into(),
        snapshot.repository.common_dir.clone(),
        Vec::new(),
        Vec::new(),
    ));
    app.refresh_ui.git.watch_retry_at = Some(retry);
    app.refresh_ui.git.entries.insert(
        project,
        Entry {
            cancellation: None,
            read_failure: None,
            last_full_scan: Instant::now(),
            ..Entry::new(snapshot, 1, Some("watch setup failed".into()))
        },
    );

    drop(app.git_fallback_tick());

    assert!(app.refresh_ui.git.watch.is_none());
    assert_eq!(app.refresh_ui.git.watch_retry_at, Some(retry));
}

#[test]
fn fallback_rescans_the_worktree_list_while_watched_edits_keep_arriving() {
    let directory = tempfile::tempdir().unwrap();
    let snapshot = fixture(&directory.path().join("repo"));
    let worktree = snapshot.worktrees[0].0.id;
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.sidebar_model.projects.clear();
    let project = ProjectId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        snapshot.repository.id,
        "Partly watched".into(),
        snapshot.repository.common_dir.clone(),
        Vec::new(),
        Vec::new(),
    ));
    app.repository_load.generations.insert(project, 1);
    app.refresh_ui.git.entries.insert(
        project,
        Entry {
            last_full_scan: Instant::now() - FALLBACK_INTERVAL,
            ..Entry::new(
                snapshot.clone(),
                1,
                Some("directory watch limit reached".into()),
            )
        },
    );
    // An edit in a directory that is still watched is read on its own.
    app.refresh_ui.git.changed(
        project,
        git_watch::Change {
            worktrees: [worktree].into(),
            ..Default::default()
        },
    );
    drop(app.start_git_reads());
    assert!(!app.refresh_ui.git.entries[&project].read_full_scan);
    drop(app.update_git(Action::Read {
        project,
        generation: 1,
        result: Ok(Box::new((snapshot, None).into())),
    }));
    drop(app.git_fallback_tick());
    let entry = &app.refresh_ui.git.entries[&project];
    assert!(
        entry.cancellation.is_some() && entry.read_full_scan,
        "a targeted read must not stand in for the overdue worktree scan"
    );
    assert!(entry.last_full_scan.elapsed() < FALLBACK_INTERVAL);
}

/// Hundreds of worktrees cost nothing while idle: the metadata watch
/// stands in for a timer everywhere but where someone works or looks.
#[test]
fn periodic_reads_follow_interest_not_the_worktree_count() {
    let directory = tempfile::tempdir().unwrap();
    let mut snapshot = fixture(&directory.path().join("repo"));
    let template = snapshot.worktrees[0].clone();
    for index in 0..800 {
        let mut record = template.0.clone();
        record.id = WorktreeId::new();
        record.path = directory.path().join(format!("worktree-{index}"));
        snapshot.worktrees.push((record, template.1.clone()));
    }
    let ids = snapshot
        .worktrees
        .iter()
        .map(|(record, _)| record.id)
        .collect::<Vec<_>>();
    let (own, worked, looked_at, idle, out_of_sight) = (ids[0], ids[1], ids[2], ids[3], ids[4]);
    let project = ProjectId::new();
    let mut state = State::default();
    let mut entry = Entry::new(snapshot, 1, None);
    let start = entry.last_full_scan;
    let mut read = entry.snapshot.status_reads[&own].clone();
    read.completed_at = start;
    entry.snapshot.status_reads = ids.iter().map(|id| (*id, read.clone())).collect();
    state.entries.insert(project, entry);
    state.set_work(
        [
            ((project, worked), git_watch::Interest::Active),
            ((project, out_of_sight), git_watch::Interest::Shown),
        ]
        .into(),
    );
    let interest = state.entries[&project].interest(project, &state.work);
    assert_eq!(interest[&worked], git_watch::Interest::Active);
    assert_eq!(interest[&own], git_watch::Interest::Shown);
    assert_eq!(interest[&out_of_sight], git_watch::Interest::Shown);
    assert_eq!(interest[&idle], git_watch::Interest::Metadata);

    // The budget covered the project's own checkout alone.
    state.changed(
        project,
        git_watch::Change {
            coverage: Some(false),
            error: Some("directory watch limit reached".into()),
            unwatched: Some(ids[1..].iter().copied().collect()),
            ..Default::default()
        },
    );
    let entry = &state.entries[&project];
    assert!(entry.fallback.is_none(), "the metadata is still watched");
    let shown = HashSet::from([(project, own), (project, looked_at)]);

    // The refresh deadline names the first of those reads, and nothing
    // while only the watcher's retry is left. A queued read has its own
    // completion to wake on.
    let retry = start + 2 * SHOWN_STALE;
    state.watch_retry_at = Some(retry);
    // Re-planning the watches queued a read; it has finished.
    state.queue.clear();
    let deadline = |state: &State| state.fallback_refresh_deadline(start);
    assert_eq!(deadline(&state), Some(start + FALLBACK_INTERVAL));
    let work = state.work.clone();
    state.work.remove(&(project, worked));
    assert_eq!(deadline(&state), Some(start + SHOWN_STALE));
    state.work.clear();
    assert_eq!(deadline(&state), Some(retry), "rows already seen wait");
    state.note_shown(shown.clone(), start + SHOWN_STALE);
    assert_eq!(
        state.newly_shown,
        HashSet::from([(project, looked_at)]),
        "only the unwatched row come into view with an old status waits"
    );
    assert_eq!(deadline(&state), Some(start + SHOWN_STALE));
    state.queue.push_back(project);
    assert_eq!(deadline(&state), Some(retry));
    state.queue.clear();
    state.note_shown(shown.clone(), start);
    assert!(
        state.newly_shown.is_empty() && state.shown == shown,
        "a row whose status is recent counts as seen at once"
    );
    state.shown.clear();
    state.work = work;
    let reads = |state: &State, after: Duration| {
        state
            .due(&shown, start + after)
            .into_iter()
            .map(|(id, change)| {
                assert_eq!(id, project);
                (change.topology, change.worktrees)
            })
            .collect::<Vec<_>>()
    };
    assert!(reads(&state, FALLBACK_INTERVAL - Duration::from_secs(1)).is_empty());
    assert_eq!(
        reads(&state, FALLBACK_INTERVAL),
        [(false, BTreeSet::from([worked]))],
        "only the checkout someone works in on screen is polled"
    );
    assert_eq!(
        reads(&state, SHOWN_STALE),
        [(false, BTreeSet::from([worked, looked_at, out_of_sight]))],
        "a row come into view, or a checkout worked in out of sight, is \
             read once its status is old; the watched one and the 797 neither \
             shown nor worked in never are"
    );
    // A row that stays in view is not read again on a timer.
    state.shown = shown.clone();
    assert_eq!(
        reads(&state, SHOWN_STALE),
        [(false, BTreeSet::from([worked, out_of_sight]))]
    );
    state.shown.clear();

    // Metadata the watcher cannot see brings back the worktree list,
    // still without reading every checkout.
    state.changed(
        project,
        git_watch::Change {
            coverage: Some(false),
            error: Some("network filesystem".into()),
            ..Default::default()
        },
    );
    assert!(state.entries[&project].fallback.is_some());
    assert_eq!(
        reads(&state, FALLBACK_INTERVAL),
        [(true, BTreeSet::from([worked]))]
    );
}

#[test]
fn projection_moves_untracked_interest_with_the_panel_binding() {
    use git_watch::Interest::Inspected;

    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.sidebar_model = sidebar::test_support::panel_model();
    app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
    let main = app.sidebar_state.active_worktree().unwrap().clone();
    let linked = app
        .sidebar_model
        .worktree_at(Path::new("/repo/fix-sidebar"))
        .unwrap();
    app.active_workspace = Some(main.canonical_path.clone());
    app.open_pane_inspector_now(card);
    app.context_sections
        .set_open(context_sections::Section::Workspace, true);
    let interest = |app: &Cagents, key: &ActiveWorktreeKey| {
        app.refresh_ui
            .git
            .work
            .get(&(key.project_id, key.worktree_id))
            .copied()
    };
    drop(app.project_workspace(false));
    assert_eq!(interest(&app, &main), Some(Inspected));

    app.active_workspace = Some(linked.canonical_path.clone());
    drop(app.project_workspace(false));
    assert_eq!(app.sidebar_state.active_worktree(), Some(&linked));
    assert_eq!(interest(&app, &linked), Some(Inspected));
    assert_ne!(interest(&app, &main), Some(Inspected));

    drop(app.update(Message::Sidebar(SidebarAction::ToggleSection {
        key: linked.clone(),
        section: PanelSection::Untracked,
    })));
    assert_ne!(interest(&app, &linked), Some(Inspected));
    app.active_workspace = Some(main.canonical_path.clone());
    drop(app.project_workspace(false));
    assert_eq!(interest(&app, &main), Some(Inspected));
}

/// Panes come into and out of view all the time; that re-plans watches
/// only when it can change which checkouts' files are watched.
#[test]
fn work_moving_on_and_off_screen_replans_only_when_coverage_can_change() {
    let directory = tempfile::tempdir().unwrap();
    let mut snapshot = fixture(&directory.path().join("repo"));
    let template = snapshot.worktrees[0].clone();
    for index in 0..2 {
        let mut record = template.0.clone();
        record.id = WorktreeId::new();
        record.path = directory.path().join(format!("worktree-{index}"));
        snapshot.worktrees.push((record, template.1.clone()));
    }
    let (worked, other) = (snapshot.worktrees[1].0.id, snapshot.worktrees[2].0.id);
    let project = ProjectId::new();
    let mut state = State::default();
    state.entries.insert(project, Entry::new(snapshot, 1, None));
    let replans = |state: &mut State, work: &[(WorktreeId, git_watch::Interest)]| {
        state.queue.clear();
        state.entries.get_mut(&project).unwrap().pending = Default::default();
        state.set_work(
            work.iter()
                .map(|(id, interest)| ((project, *id), *interest))
                .collect(),
        );
        state.queue.contains(&project)
    };
    use git_watch::Interest::{Active, Inspected, Shown};
    assert!(
        replans(&mut state, &[(worked, Active)]),
        "it gains file watches"
    );
    assert!(
        !replans(&mut state, &[(worked, Shown)]),
        "out of sight it keeps them, and the budget covers everything"
    );
    // Untracked paths are reported from the watcher's plan.
    assert!(
        replans(&mut state, &[(worked, Inspected)]),
        "the Changes panel's checkout reports untracked paths"
    );
    assert!(
        replans(&mut state, &[(worked, Shown)]),
        "and stops when the panel leaves it"
    );
    // The budget falls short of the other checkout someone works in.
    state.entries.get_mut(&project).unwrap().unwatched = BTreeSet::from([other]);
    assert!(replans(&mut state, &[(worked, Shown), (other, Active)]));
    assert!(
        replans(&mut state, &[(worked, Active), (other, Shown)]),
        "the order decides which of them the budget covers"
    );
    state.entries.get_mut(&project).unwrap().unwatched.clear();
    assert!(replans(&mut state, &[]), "both lose their watches");

    // The budget is shared: another project's own checkout going without
    // makes this project's order matter too.
    assert!(replans(&mut state, &[(worked, Active)]));
    let elsewhere = fixture(&directory.path().join("elsewhere"));
    let own = elsewhere.worktrees[0].0.id;
    let mut entry = Entry::new(elsewhere, 1, None);
    entry.unwatched = BTreeSet::from([own]);
    state.entries.insert(ProjectId::new(), entry);
    assert!(replans(&mut state, &[(worked, Shown)]));
}

#[test]
fn a_new_worktree_reads_only_itself() {
    let directory = tempfile::tempdir().unwrap();
    let first = directory.path().join("first");
    let snapshot = fixture(&first);
    // Edited outside any watch: only a read of this checkout would see it.
    fs::write(first.join("tracked.txt"), "edited\n").unwrap();
    let second = directory.path().join("second");
    git(
        &first,
        &["worktree", "add", "-b", "second", second.to_str().unwrap()],
    );
    let (updated, _) = read_local(
        ProjectId::new(),
        snapshot,
        git_watch::Change {
            topology: true,
            membership: true,
            ..Default::default()
        },
        CancellationToken::default(),
    )
    .unwrap();
    assert_eq!(updated.worktrees.len(), 2);
    assert!(
        !status_of(&updated, "refs/heads/main").dirty.is_dirty(),
        "the existing checkout keeps the status it had"
    );
    assert!(updated.worktrees[1].1.is_some(), "the new one is read");
}

#[test]
fn a_removed_worktree_leaves_without_failing_its_siblings() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let first = root.as_path().join("first");
    let second = root.as_path().join("second");
    let snapshot = fixture(&first);
    git(
        &first,
        &["worktree", "add", "-b", "second", second.to_str().unwrap()],
    );
    let project = ProjectId::new();
    let (snapshot, _) = read_local(
        project,
        snapshot,
        git_watch::Change {
            topology: true,
            ..Default::default()
        },
        CancellationToken::default(),
    )
    .unwrap();
    assert_eq!(snapshot.worktrees.len(), 2);
    let ids = snapshot
        .worktrees
        .iter()
        .map(|(record, _)| record.id)
        .collect();
    // Removed outside the application; Git still lists it as prunable.
    fs::remove_dir_all(&second).unwrap();
    let (updated, plan) = read_local(
        project,
        snapshot,
        git_watch::Change {
            worktrees: ids,
            ..Default::default()
        },
        CancellationToken::default(),
    )
    .unwrap();
    assert_eq!(
        updated
            .worktrees
            .iter()
            .map(|(record, _)| record.path.as_path())
            .collect::<Vec<_>>(),
        [first.as_path()]
    );
    assert!(updated.worktrees[0].1.is_some());
    assert_eq!(
        plan.expect("watches follow the surviving worktrees")
            .worktrees
            .len(),
        1
    );
    // `git worktree remove` takes `.git` first; a large checkout is still
    // on disk, and still listed, while its files go.
    let third = root.as_path().join("third");
    git(
        &first,
        &["worktree", "add", "-b", "third", third.to_str().unwrap()],
    );
    fs::remove_file(third.join(".git")).unwrap();
    fs::create_dir(third.join(".git")).unwrap();
    let (updated, _) = read_local(
        project,
        updated,
        git_watch::Change {
            topology: true,
            ..Default::default()
        },
        CancellationToken::default(),
    )
    .unwrap();
    assert_eq!(updated.worktrees.len(), 1);
    assert_eq!(updated.worktrees[0].0.path, first);
}

#[test]
fn local_edit_retains_archived_pr_authority_but_checkout_to_other_fork_drops_it() {
    let directory = tempfile::tempdir().unwrap();
    let mut snapshot = fixture(&directory.path().join("repo"));
    let project = ProjectId::new();
    let id = snapshot.worktrees[0].0.id;
    let key = GitHubRepoKey::new("github.com", None, "acme", "repo").unwrap();
    snapshot.heads.insert(id, key.clone());
    let pr: crate::github::PullRequest = serde_json::from_value(serde_json::json!({
        "number":7,"title":"Archived feature","state":"MERGED","headRepository":{"name":"repo"},"headRepositoryOwner":{"login":"acme"},"headRefName":"main","headRefOid":"older-commit","baseRefName":"main","updatedAt":"2026-01-01T00:00:00Z","url":"https://github.com/acme/repo/pull/7"
    })).unwrap();
    let (record, status) = &snapshot.worktrees[0];
    let mut row = SidebarWorktree::from_repository(record, status.as_ref());
    row.head_repository = Some(key.clone());
    let mut sidebar_project = SidebarProject::new(
        project,
        snapshot.repository.id,
        "Project".into(),
        snapshot.repository.common_dir.clone(),
        vec![row],
        Vec::new(),
    );
    sidebar_project.github_ready = true;
    sidebar_project.worktrees[0].set_pull_request(SidebarPullRequest::from_github(project, &pr));
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.sidebar_model.projects.push(sidebar_project);
    app.repository_load.generations.insert(project, 2);
    app.repository_load.github_availability.insert(
        project,
        GitHubAvailability::Ready {
            repository_key: key,
            pull_requests: Vec::new(),
            read: None,
        },
    );
    snapshot.archived = Arc::new(ArchivedPrs {
        associations: vec![ArchivedWorktreePr {
            pull_request: pr,
            worktree: snapshot.worktrees[0].0.id,
            validated_head: snapshot.worktrees[0].0.head_oid.clone().unwrap(),
            read: None,
        }],
        revision: 0,
    });
    app.refresh_ui
        .git
        .entries
        .insert(project, Entry::new(snapshot.clone(), 2, None));
    snapshot.worktrees[0].1.as_mut().unwrap().dirty.unstaged = 1;
    drop(app.update_git(Action::Read {
        project,
        generation: 2,
        result: Ok(Box::new((snapshot.clone(), None).into())),
    }));
    assert_eq!(
        app.sidebar_model.project(project).unwrap().worktrees[0]
            .pull_request()
            .map(|pr| pr.number),
        Some(7)
    );
    snapshot.heads.insert(
        id,
        GitHubRepoKey::new("github.com", None, "another", "repo").unwrap(),
    );
    drop(app.update_git(Action::Read {
        project,
        generation: 2,
        result: Ok(Box::new((snapshot, None).into())),
    }));
    assert!(
        app.sidebar_model.project(project).unwrap().worktrees[0]
            .pull_request()
            .is_none()
    );
}

#[test]
fn successful_watch_rearm_stops_fallback_without_requesting_a_read() {
    let directory = tempfile::tempdir().unwrap();
    let snapshot = fixture(&directory.path().join("repo"));
    let project = ProjectId::new();
    let mut state = State::default();
    state
        .entries
        .insert(project, Entry::new(snapshot, 1, Some("watch limit".into())));
    state.changed(
        project,
        git_watch::Change {
            coverage: Some(true),
            ..Default::default()
        },
    );
    assert!(state.entries[&project].fallback.is_none());
    assert!(state.queue.is_empty());
    state.entries.get_mut(&project).unwrap().read_failure = Some("index unreadable".into());
    state.changed(
        project,
        git_watch::Change {
            coverage: Some(true),
            ..Default::default()
        },
    );
    assert!(
        state.entries[&project].read_failure.is_some(),
        "another project reconfiguring watches cannot settle a failed Git read"
    );
}

fn install_git_project(app: &mut Cagents, snapshot: &Snapshot) -> ProjectState {
    let project = ProjectState {
        id: ProjectId::new(),
        generation: 0,
        name: "Catalog fixture".into(),
        repository: snapshot.repository.common_dir.clone(),
        kind: ProjectKind::Git,
        existence: Existence::Open,
    };
    app.sidebar_model.projects.push(SidebarProject::new(
        project.id,
        snapshot.repository.id,
        project.name.clone(),
        project.repository.clone(),
        snapshot
            .worktrees
            .iter()
            .map(|(record, status)| SidebarWorktree::from_repository(record, status.as_ref()))
            .collect(),
        Vec::new(),
    ));
    app.repository_load.generations.insert(project.id, 1);
    app.refresh_ui
        .git
        .entries
        .insert(project.id, Entry::new(snapshot.clone(), 1, None));
    project
}

fn catalog_app(snapshot: &Snapshot) -> (Cagents, ProjectState) {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let project = install_git_project(&mut app, snapshot);
    (app, project)
}

#[test]
fn resetting_same_branch_drops_its_archived_merged_pr() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repo");
    let snapshot = fixture(&root);
    let repository_name = format!("reset-{}", snapshot.worktrees[0].0.id);
    let key = GitHubRepoKey::new("github.com", None, "acme", &repository_name).unwrap();
    git(
        &root,
        &[
            "remote",
            "add",
            "origin",
            &format!("https://github.com/acme/{repository_name}.git"),
        ],
    );
    git(&root, &["checkout", "-b", "feature"]);
    fs::write(root.join("tracked.txt"), "feature\n").unwrap();
    git(&root, &["commit", "-am", "feature"]);
    git(&root, &["checkout", "main"]);
    git(&root, &["merge", "--squash", "feature"]);
    git(&root, &["commit", "-m", "squashed feature"]);
    git(&root, &["checkout", "feature"]);
    let (snapshot, _) = read_local(
        ProjectId::new(),
        snapshot,
        git_watch::Change {
            topology: true,
            ..Default::default()
        },
        CancellationToken::default(),
    )
    .unwrap();
    let old_head = snapshot.worktrees[0].0.head_oid.clone().unwrap();
    // GitHub's answer to the batched branch lookup.
    let pr = serde_json::json!({
        "number":7,"title":"Previous feature","state":"MERGED",
        "headRepository":{"name":repository_name,"owner":{"login":"acme"}},
        "headRefName":"feature","headRefOid":old_head,"baseRefName":"main",
        "updatedAt":"2026-01-01T00:00:00Z",
        "url":format!("https://github.com/acme/{repository_name}/pull/7")
    });
    // Only the external GitHub response is a fixture. Historical lookup,
    // local Git reads and the application's result handlers are real.
    fs::write(
        directory.path().join("prs.json"),
        serde_json::to_vec(&serde_json::json!({
            "data": {"repository": {"b0": {"nodes": [pr]}}}
        }))
        .unwrap(),
    )
    .unwrap();
    let executable = directory.path().join("gh");
    fs::write(
        &executable,
        "#!/bin/sh\ncat \"$(dirname \"$0\")/prs.json\"\n",
    )
    .unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let archived = attached_worktree_pull_requests(
        &GitHubService::system(&executable),
        &key,
        &snapshot.worktrees,
        &[],
        &snapshot.heads,
        &CancellationToken::default(),
    );
    assert_eq!(archived.associations.len(), 1);
    // A merged pull request stays its commit's: however much later, a
    // refresh proves it again without asking GitHub.
    fs::write(&executable, "#!/bin/sh\nexit 1\n").unwrap();
    for ((repository, ..), lookup) in super::super::WORKTREE_PR_CACHE.lock().unwrap().iter_mut() {
        if *repository == key {
            lookup.answered = lookup
                .answered
                .checked_sub(super::super::WORKTREE_PR_CLOSED_TTL)
                .unwrap_or(lookup.answered);
        }
    }
    let again = attached_worktree_pull_requests(
        &GitHubService::system(&executable),
        &key,
        &snapshot.worktrees,
        &[],
        &snapshot.heads,
        &CancellationToken::default(),
    );
    assert_eq!(again.associations.len(), 1);
    assert!(again.unanswered.is_empty());
    let (mut app, project) = catalog_app(&snapshot);
    app.sidebar_model.projects[0].worktrees[0].head_repository = Some(key.clone());
    drop(app.update_git(Action::Remote {
        project: project.id,
        generation: 1,
        result: Ok(RemoteRead {
            availability: GitHubAvailability::Ready {
                repository_key: key,
                pull_requests: Vec::new(),
                read: None,
            },
            archived,
            binding: None,
        }),
    }));
    assert_eq!(
        app.sidebar_model.projects[0].worktrees[0]
            .pull_request()
            .map(|pr| pr.number),
        Some(7)
    );

    git(&root, &["reset", "--hard", "main"]);
    let (reset, plan) = read_local(
        project.id,
        app.refresh_ui.git.entries[&project.id].snapshot.clone(),
        git_watch::Change {
            worktrees: [snapshot.worktrees[0].0.id].into_iter().collect(),
            ..Default::default()
        },
        CancellationToken::default(),
    )
    .unwrap();
    assert_eq!(reset.worktrees[0].0.branch, snapshot.worktrees[0].0.branch);
    assert!(!pr_head_is_ancestor(
        &root,
        &old_head,
        reset.worktrees[0].0.head_oid.as_deref().unwrap()
    ));
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new((reset, plan).into())),
    }));
    assert!(
        app.sidebar_model.projects[0].worktrees[0]
            .pull_request()
            .is_none(),
        "a reset branch must not retain the archived PR proved against its previous head; got {:?}",
        app.sidebar_model.projects[0].worktrees[0]
            .pull_request()
            .map(|pr| (pr.number, pr.state))
    );
}

fn archived_fixture(root: &Path) -> (Snapshot, GitHubRepoKey, ArchivedWorktreePr) {
    let snapshot = fixture(root);
    git(
        root,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/repo.git",
        ],
    );
    git(root, &["checkout", "-b", "feature"]);
    git(root, &["commit", "--allow-empty", "-m", "old feature"]);
    let (snapshot, _) = read_local(
        ProjectId::new(),
        snapshot,
        git_watch::Change {
            topology: true,
            ..Default::default()
        },
        CancellationToken::default(),
    )
    .unwrap();
    let key = GitHubRepoKey::new("github.com", None, "acme", "repo").unwrap();
    let worktree = snapshot.worktrees[0].0.id;
    let oid = snapshot.worktrees[0].0.head_oid.clone().unwrap();
    let pr = serde_json::from_value(serde_json::json!({
        "number":7,"title":"Archived feature","state":"MERGED",
        "headRepository":{"name":"repo"},"headRepositoryOwner":{"login":"acme"},
        "headRefName":"feature","headRefOid":oid,"baseRefName":"main",
        "updatedAt":"2026-01-01T00:00:00Z","url":"https://github.com/acme/repo/pull/7"
    }))
    .unwrap();
    (
        snapshot,
        key,
        ArchivedWorktreePr {
            pull_request: pr,
            worktree,
            validated_head: oid,
            read: None,
        },
    )
}

fn start_initial_archive(app: &mut Cagents, project: ProjectId, key: &GitHubRepoKey) {
    app.refresh_ui
        .git
        .entries
        .get_mut(&project)
        .unwrap()
        .pending_initial_archive = Some(PendingInitialArchivedPrs::new(key.clone()));
}

fn archived_remote(
    app: &mut Cagents,
    project: ProjectId,
    key: &GitHubRepoKey,
    archived: Vec<ArchivedWorktreePr>,
) {
    drop(archived_remote_result(
        app,
        project,
        key,
        ArchivedPrRefresh {
            associations: archived,
            ..Default::default()
        },
    ));
}

fn archived_remote_result(
    app: &mut Cagents,
    project: ProjectId,
    key: &GitHubRepoKey,
    archived: ArchivedPrRefresh,
) -> Task<Message> {
    app.update_git(Action::Remote {
        project,
        generation: 1,
        result: Ok(RemoteRead {
            availability: GitHubAvailability::Ready {
                repository_key: key.clone(),
                pull_requests: Vec::new(),
                read: None,
            },
            archived,
            binding: None,
        }),
    })
}

#[test]
fn a_branch_s_pull_request_shows_its_newest_read() {
    use crate::{sidebar::WorktreePullRequestState as Shown, work::Read};
    let directory = tempfile::tempdir().unwrap();
    let (snapshot, key, merged) = archived_fixture(directory.path());
    let shown = |account: &str| {
        let (mut app, project) = catalog_app(&snapshot);
        apply_local(&mut app.sidebar_model.projects[0], &snapshot, None);
        // An earlier poll listed it open; the branch's own read finds it
        // merged once newer pull requests push it out of the listing.
        let mut open = merged.pull_request.clone();
        open.state.0 = "OPEN".into();
        open.updated_at = "2025-12-31T00:00:00Z".into();
        app.observe_pull_requests(|seen| seen.take_listed([(&open, Some(Read::new("me", 1)))]));
        let archived = ArchivedWorktreePr {
            read: Some(Read::new(account, 2)),
            ..merged.clone()
        };
        archived_remote(&mut app, project.id, &key, vec![archived]);
        let badge = |app: &Cagents| {
            let row = &app.sidebar_model.projects[0].worktrees[0];
            row.pull_request().and_then(|row| row.state)
        };
        let found = badge(&app);
        // It reopens, as the daemon sees before any poll.
        let mut reopened = merged.pull_request.clone();
        reopened.state.0 = "OPEN".into();
        reopened.updated_at = "2026-01-02T00:00:00Z".into();
        app.observe_pull_requests(|seen| seen.take_listed([(&reopened, Some(Read::new("me", 3)))]));
        [found, badge(&app)]
    };
    assert_eq!(shown("me"), [Some(Shown::Merged), Some(Shown::Open)]);
    // Another account's read is its own.
    assert_eq!(shown("other"), [Some(Shown::Merged); 2]);
}

/// Its row offers to open it, not to create another, before GitHub is read
/// again.
#[test]
fn a_created_pull_request_shows_at_once() {
    use super::super::tests::{pull_request_completion, pull_request_test_dialog};
    let directory = tempfile::tempdir().unwrap();
    let (snapshot, key, found) = archived_fixture(directory.path());
    let mut created = found.pull_request;
    created.state.0 = "OPEN".into();
    let create = |reading: bool, read_back: bool| {
        let (mut app, project) = catalog_app(&snapshot);
        apply_local(&mut app.sidebar_model.projects[0], &snapshot, None);
        archived_remote(&mut app, project.id, &key, Vec::new());
        assert_eq!(attached_number(&app), None);
        if reading {
            // The future is never polled.
            drop(app.github_read_task(project.id));
        }
        let mut dialog = pull_request_test_dialog();
        dialog.project_id = project.id;
        let answer = pull_request_completion(
            &app,
            &dialog,
            Ok(PullRequestCreationOutcome::Created {
                key: crate::github::PullRequestKey::new(key.clone(), created.number).unwrap(),
                url: created.url.clone(),
                pull_request: read_back.then(|| Box::new(created.clone())),
                normalization_warning: None,
            }),
        );
        drop(app.update(answer));
        (app, project.id)
    };

    let (mut app, project) = create(false, true);
    assert_eq!(attached_number(&app), Some(7));
    assert_eq!(
        app.sidebar_model.projects[0].display_pull_requests().len(),
        1
    );
    assert!(app.pull_request_target(project, 7).is_some(), "it opens");
    assert!(!app.refresh_ui.is_stale(project), "GitHub isn't asked");
    // The next read of the checkout keeps it.
    let read = read_worktree(&app, project);
    drop(app.update_git(Action::Read {
        project,
        generation: 1,
        result: Ok(Box::new(read.into())),
    }));
    assert_eq!(attached_number(&app), Some(7));

    // A read that began before it existed answers without it.
    let (app, project) = create(true, true);
    assert_eq!(attached_number(&app), Some(7));
    assert!(app.refresh_ui.is_stale(project));

    // Created, but not read back.
    let (app, project) = create(false, false);
    assert_eq!(attached_number(&app), None);
    assert!(app.refresh_ui.is_stale(project));
}

/// It is a row like the ones GitHub listed: what is seen of it since shows.
#[test]
fn a_created_pull_request_shows_that_it_merged() {
    use crate::{sidebar::WorktreePullRequestState as Shown, work::Read};
    let directory = tempfile::tempdir().unwrap();
    let (snapshot, key, found) = archived_fixture(directory.path());
    let mut created = found.pull_request;
    created.state.0 = "OPEN".into();
    let (mut app, project) = catalog_app(&snapshot);
    apply_local(&mut app.sidebar_model.projects[0], &snapshot, None);
    drop(app.update_git(Action::Remote {
        project: project.id,
        generation: 1,
        result: Ok(RemoteRead {
            availability: GitHubAvailability::Ready {
                repository_key: key,
                pull_requests: Vec::new(),
                read: Some(Read::new("me", 1)),
            },
            archived: ArchivedPrRefresh::default(),
            binding: None,
        }),
    }));
    let badge = |app: &Cagents| {
        let row = &app.sidebar_model.projects[0].worktrees[0];
        row.pull_request().and_then(|row| row.state)
    };
    drop(app.show_created_pull_request(project.id, Some(&created)));
    assert_eq!(badge(&app), Some(Shown::Open));

    let mut merged = created;
    merged.state.0 = "MERGED".into();
    merged.updated_at = "2026-01-02T00:00:00Z".into();
    app.observe_pull_requests(|seen| seen.take_listed([(&merged, Some(Read::new("me", 2)))]));
    assert_eq!(badge(&app), Some(Shown::Merged));
}

#[test]
fn descendant_commit_revalidates_archived_pr_in_local_worker() {
    let directory = tempfile::tempdir().unwrap();
    let (snapshot, key, archived) = archived_fixture(directory.path());
    let (mut app, project) = catalog_app(&snapshot);
    apply_local(&mut app.sidebar_model.projects[0], &snapshot, None);
    archived_remote(&mut app, project.id, &key, vec![archived]);
    git(
        directory.path(),
        &["commit", "--allow-empty", "-m", "later local work"],
    );
    let (updated, plan) = read_local(
        project.id,
        app.refresh_ui.git.entries[&project.id].snapshot.clone(),
        git_watch::Change {
            worktrees: [snapshot.worktrees[0].0.id].into_iter().collect(),
            ..Default::default()
        },
        CancellationToken::default(),
    )
    .unwrap();
    assert_eq!(updated.archived.associations.len(), 1);
    assert_eq!(
        updated.archived.associations[0].validated_head,
        updated.worktrees[0].0.head_oid.as_deref().unwrap()
    );
    assert_ne!(
        updated.archived.associations[0].validated_head,
        snapshot.worktrees[0].0.head_oid.as_deref().unwrap()
    );
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new((updated, plan).into())),
    }));
    assert_eq!(
        app.sidebar_model.projects[0].worktrees[0]
            .pull_request()
            .map(|pr| pr.number),
        Some(7)
    );
}

fn read_worktree(app: &Cagents, project: ProjectId) -> (Snapshot, Option<git_watch::Project>) {
    let snapshot = app.refresh_ui.git.entries[&project].snapshot.clone();
    let change = git_watch::Change {
        worktrees: [snapshot.worktrees[0].0.id].into_iter().collect(),
        ..Default::default()
    };
    read_local(project, snapshot, change, CancellationToken::default()).unwrap()
}

fn attached_number(app: &Cagents) -> Option<u64> {
    app.sidebar_model.projects[0].worktrees[0]
        .pull_request()
        .map(|pr| pr.number)
}

#[test]
fn leaving_and_returning_to_proved_head_restores_open_archive_offline() {
    let directory = tempfile::tempdir().unwrap();
    let (snapshot, key, mut archived) = archived_fixture(directory.path());
    archived.pull_request.state.0 = "OPEN".into();
    let (mut app, project) = catalog_app(&snapshot);
    apply_local(&mut app.sidebar_model.projects[0], &snapshot, None);
    archived_remote(&mut app, project.id, &key, vec![archived]);
    assert_eq!(attached_number(&app), Some(7));
    drop(app.update_git(Action::Remote {
        project: project.id,
        generation: 1,
        result: Err("fixture remote unavailable".into()),
    }));
    for (step, expected) in [
        (&["checkout", "main"][..], None),
        (&["checkout", "feature"][..], Some(7)),
    ] {
        git(directory.path(), step);
        let (updated, plan) = read_worktree(&app, project.id);
        drop(app.update_git(Action::Read {
            project: project.id,
            generation: 1,
            result: Ok(Box::new((updated, plan).into())),
        }));
        assert_eq!(attached_number(&app), expected, "after git {step:?}");
    }
}

#[test]
fn remote_proof_from_before_local_commit_keeps_pr_until_recheck() {
    let directory = tempfile::tempdir().unwrap();
    let (snapshot, key, mut archived) = archived_fixture(directory.path());
    archived.pull_request.state.0 = "OPEN".into();
    let (mut app, project) = catalog_app(&snapshot);
    apply_local(&mut app.sidebar_model.projects[0], &snapshot, None);
    archived_remote(&mut app, project.id, &key, vec![archived.clone()]);
    git(
        directory.path(),
        &["commit", "--allow-empty", "-m", "later local work"],
    );
    let (updated, plan) = read_worktree(&app, project.id);
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new((updated, plan).into())),
    }));
    assert_eq!(attached_number(&app), Some(7));
    // A refresh started before the commit returns its older proof.
    archived_remote(&mut app, project.id, &key, vec![archived]);
    assert_eq!(attached_number(&app), Some(7));
    let (rechecked, plan) = read_worktree(&app, project.id);
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new((rechecked, plan).into())),
    }));
    assert_eq!(attached_number(&app), Some(7));
}

#[test]
fn older_remote_proof_during_local_read_keeps_pr_until_recheck() {
    let directory = tempfile::tempdir().unwrap();
    let (snapshot, key, mut archived) = archived_fixture(directory.path());
    archived.pull_request.state.0 = "OPEN".into();
    let (mut app, project) = catalog_app(&snapshot);
    apply_local(&mut app.sidebar_model.projects[0], &snapshot, None);
    archived_remote(&mut app, project.id, &key, vec![archived.clone()]);
    git(
        directory.path(),
        &["commit", "--allow-empty", "-m", "later local work"],
    );
    let in_flight = read_worktree(&app, project.id);
    // A refresh started before the commit finishes before the read.
    archived_remote(&mut app, project.id, &key, vec![archived]);
    assert_eq!(attached_number(&app), Some(7));
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new(in_flight.into())),
    }));
    assert_eq!(attached_number(&app), Some(7));
    let (rechecked, plan) = read_worktree(&app, project.id);
    assert_eq!(
        rechecked.archived.associations[0].validated_head,
        rechecked.worktrees[0].0.head_oid.as_deref().unwrap()
    );
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new((rechecked, plan).into())),
    }));
    assert_eq!(attached_number(&app), Some(7));
}

#[test]
fn another_checkout_of_branch_does_not_requeue_its_proof_check() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repo");
    let (mut snapshot, _, archived) = archived_fixture(&root);
    let second = directory.path().join("second");
    git(
        &root,
        &[
            "worktree",
            "add",
            "--force",
            second.to_str().unwrap(),
            "feature",
        ],
    );
    snapshot.archived = Arc::new(ArchivedPrs {
        associations: vec![archived.clone()],
        revision: 0,
    });
    let (listed, _) = read_local(
        ProjectId::new(),
        snapshot,
        git_watch::Change {
            membership: true,
            topology: true,
            ..Default::default()
        },
        CancellationToken::default(),
    )
    .unwrap();
    assert_eq!(listed.heads.len(), 2);
    let second_id = listed
        .worktrees
        .iter()
        .map(|(record, _)| record.id)
        .find(|id| *id != archived.worktree)
        .unwrap();
    // The shared branch moves, but only the second checkout is reread
    // before the first checkout's own change arrives.
    git(&second, &["reset", "--hard", "main"]);
    let (updated, _) = read_local(
        ProjectId::new(),
        listed,
        git_watch::Change {
            worktrees: [second_id].into_iter().collect(),
            ..Default::default()
        },
        CancellationToken::default(),
    )
    .unwrap();
    assert!(
        !updated
            .worktrees
            .iter()
            .any(|(record, _)| updated.awaits_archived_proof(record)),
        "the second checkout must not wait on the first checkout's proof"
    );
    assert!(
        updated
            .archived
            .associations
            .iter()
            .all(|association| association.worktree == archived.worktree)
    );
}

#[test]
fn delayed_initial_and_remote_archives_cannot_restore_pr_after_reset() {
    let directory = tempfile::tempdir().unwrap();
    let (snapshot, key, archived) = archived_fixture(directory.path());
    let (mut app, project) = catalog_app(&snapshot);
    start_initial_archive(&mut app, project.id, &key);
    apply_local(&mut app.sidebar_model.projects[0], &snapshot, None);
    git(directory.path(), &["reset", "--hard", "main"]);
    let (reset, plan) = read_local(
        project.id,
        snapshot.clone(),
        git_watch::Change {
            worktrees: [snapshot.worktrees[0].0.id].into_iter().collect(),
            ..Default::default()
        },
        CancellationToken::default(),
    )
    .unwrap();
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new((reset, plan).into())),
    }));
    drop(app.update(Message::AttachedWorktreePrsResolved {
        project_id: project.id,
        generation: 1,
        worktrees: snapshot.worktrees.clone(),
        recent: Vec::new(),
        archived: vec![archived.clone()],
        expected: [(snapshot.worktrees[0].0.id, None)].into_iter().collect(),
    }));
    assert!(
        app.sidebar_model.projects[0].worktrees[0]
            .pull_request()
            .is_none()
    );
    archived_remote(&mut app, project.id, &key, vec![archived]);
    assert!(
        app.sidebar_model.projects[0].worktrees[0]
            .pull_request()
            .is_none()
    );
    let (checked, plan) = read_local(
        project.id,
        app.refresh_ui.git.entries[&project.id].snapshot.clone(),
        Default::default(),
        CancellationToken::default(),
    )
    .unwrap();
    assert!(
        checked.archived.associations.is_empty(),
        "a stale proof must be checked even when HEAD did not move again"
    );
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new((checked, plan).into())),
    }));
    assert!(
        app.sidebar_model.projects[0].worktrees[0]
            .pull_request()
            .is_none()
    );
}

#[test]
fn initial_archive_yields_only_to_successful_remote_refresh() {
    for refreshed in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let (snapshot, key, mut archived) = archived_fixture(directory.path());
        archived.pull_request.state.0 = "OPEN".into();
        let (mut app, project) = catalog_app(&snapshot);
        start_initial_archive(&mut app, project.id, &key);
        apply_local(&mut app.sidebar_model.projects[0], &snapshot, None);
        // The future is never polled. Deliver its result explicitly.
        drop(app.github_read_task(project.id));
        if refreshed {
            archived_remote(&mut app, project.id, &key, Vec::new());
        }
        drop(app.update(Message::AttachedWorktreePrsResolved {
            project_id: project.id,
            generation: 1,
            worktrees: snapshot.worktrees.clone(),
            recent: Vec::new(),
            archived: vec![archived],
            expected: [(snapshot.worktrees[0].0.id, None)].into_iter().collect(),
        }));
        let expected = (!refreshed).then_some(7);
        assert_eq!(attached_number(&app), expected);
        if !refreshed {
            drop(app.update_git(Action::Remote {
                project: project.id,
                generation: 1,
                result: Err("fixture remote unavailable".into()),
            }));
        }
        let read = read_worktree(&app, project.id);
        drop(app.update_git(Action::Read {
            project: project.id,
            generation: 1,
            result: Ok(Box::new(read.into())),
        }));
        assert_eq!(attached_number(&app), expected);
    }
}

#[test]
fn late_initial_archive_fills_only_an_unanswered_exact_checkout() {
    #[derive(PartialEq)]
    enum Case {
        Unanswered,
        OtherHead,
        OtherSource,
        OtherTarget,
        Answered,
        RemovedTarget,
        TransientFailure,
        NoInitialLookup,
    }
    for case in [
        Case::Unanswered,
        Case::OtherHead,
        Case::OtherSource,
        Case::OtherTarget,
        Case::Answered,
        Case::RemovedTarget,
        Case::TransientFailure,
        Case::NoInitialLookup,
    ] {
        let directory = tempfile::tempdir().unwrap();
        let (snapshot, key, mut archived) = archived_fixture(directory.path());
        let other = GitHubRepoKey::new("github.com", None, "acme", "other").unwrap();
        archived.pull_request.state.0 = "OPEN".into();
        let (mut app, project) = catalog_app(&snapshot);
        if case != Case::NoInitialLookup {
            start_initial_archive(&mut app, project.id, &key);
        }
        apply_local(&mut app.sidebar_model.projects[0], &snapshot, None);
        if case == Case::Answered {
            archived_remote(&mut app, project.id, &key, Vec::new());
        }
        let head = if case == Case::OtherHead {
            "f".repeat(40)
        } else {
            archived.validated_head.clone()
        };
        let read = ArchivedPrRefresh {
            associations: Vec::new(),
            unanswered: [(
                archived.worktree,
                ArchivedPrLookup {
                    source: if case == Case::OtherSource {
                        other.clone()
                    } else {
                        key.clone()
                    },
                    branch: "feature".into(),
                    head,
                },
            )]
            .into(),
        };
        let target = if case == Case::OtherTarget {
            &other
        } else {
            &key
        };
        drop(archived_remote_result(&mut app, project.id, target, read));
        assert_eq!(attached_number(&app), None);
        let failure = match case {
            Case::RemovedTarget => Some(Ok(RemoteRead {
                availability: GitHubAvailability::NotAssociated,
                archived: ArchivedPrRefresh::default(),
                binding: None,
            })),
            Case::TransientFailure => Some(Err("fixture remote unavailable".into())),
            _ => None,
        };
        if let Some(result) = failure {
            drop(app.update_git(Action::Remote {
                project: project.id,
                generation: 1,
                result,
            }));
        }

        drop(app.update(Message::AttachedWorktreePrsResolved {
            project_id: project.id,
            generation: 1,
            worktrees: snapshot.worktrees,
            recent: Vec::new(),
            expected: [(archived.worktree, None)].into(),
            archived: vec![archived],
        }));
        let expected = matches!(case, Case::Unanswered | Case::TransientFailure).then_some(7);
        assert_eq!(attached_number(&app), expected);
        let read = read_worktree(&app, project.id);
        drop(app.update_git(Action::Read {
            project: project.id,
            generation: 1,
            result: Ok(Box::new(read.into())),
        }));
        assert_eq!(attached_number(&app), expected);
    }
}

/// A push, or a change the listing shows to a pull request from the
/// branch at another commit, asks GitHub about that branch at its next
/// refresh rather than when its answer ages out, and about no other.
#[test]
fn a_push_or_a_listed_change_asks_about_that_branch_alone() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let (snapshot, _, work, feature_worktree) = two_worktree_clone(root);
    // A commit the feature branch has not pushed yet.
    fs::write(feature_worktree.join("tracked.txt"), "local\n").unwrap();
    git(&feature_worktree, &["commit", "-am", "local"]);
    let key = GitHubRepoKey::new(
        "github.com",
        None,
        "acme",
        format!("pushed-{}", snapshot.worktrees[0].0.id),
    )
    .unwrap();
    let read = |snapshot: Snapshot, references| {
        let mut snapshot = read_local(
            ProjectId::new(),
            snapshot,
            git_watch::Change {
                topology: true,
                references,
                ..Default::default()
            },
            CancellationToken::default(),
        )
        .unwrap()
        .0;
        // Both branches come from the repository GitHub knows, which a
        // local path remote cannot name.
        snapshot.heads = snapshot
            .worktrees
            .iter()
            .map(|(record, _)| (record.id, key.clone()))
            .collect();
        snapshot
    };
    // The first read learns where the branches stand on the remotes,
    // though no ref moved.
    let snapshot = read(snapshot, false);
    let asked = root.join("asked");
    let executable = root.join("gh");
    fs::write(
        &executable,
        // GitHub's batched branch lookup, finding nothing, with each
        // request's branches noted on a line.
        r#"#!/bin/sh
out= branches=
for arg do
    case $arg in
        b[0-9]*=*)
            out="$out\"${arg%%=*}\":{\"nodes\":[]},"
            branches="$branches ${arg#*=}"
            ;;
    esac
done
[ -z "$branches" ] || echo "${branches# }" >> "$(dirname "$0")/asked"
printf '{"data":{"repository":{%s}}}\n' "${out%,}"
"#,
    )
    .unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let resolve = |snapshot: &Snapshot, recent: &[crate::github::PullRequest]| {
        attached_worktree_pull_requests(
            &GitHubService::system(&executable),
            &key,
            &snapshot.worktrees,
            recent,
            &snapshot.heads,
            &CancellationToken::default(),
        );
        let requests = fs::read_to_string(&asked).unwrap_or_default();
        let _ = fs::remove_file(&asked);
        requests
            .lines()
            .map(|line| {
                let mut branches = line.split(' ').map(str::to_owned).collect::<Vec<_>>();
                branches.sort();
                branches
            })
            .collect::<Vec<_>>()
    };

    assert_eq!(resolve(&snapshot, &[]), [["feature", "main"]]);
    assert!(resolve(&snapshot, &[]).is_empty());
    // The feature branch is pushed: its head stays, its remote-tracking
    // branch catches up.
    git(&feature_worktree, &["push", "origin", "feature"]);
    let snapshot = read(snapshot, true);
    assert_eq!(resolve(&snapshot, &[]), [["feature"]]);
    assert!(resolve(&snapshot, &[]).is_empty());
    // Fetching what the remotes already had is no push.
    git(&work, &["fetch", "origin"]);
    let snapshot = read(snapshot, true);
    assert!(resolve(&snapshot, &[]).is_empty());

    // Someone changes a pull request from main at another commit than
    // the checkout's after main was last asked about.
    let opened = crate::github::PullRequest {
        head_ref_name: "main".into(),
        head_ref_oid: "b".repeat(40),
        updated_at: jiff::Timestamp::now().to_string(),
        head_repository: Some(crate::github::GitHubHeadRepository {
            name: key.name.clone(),
        }),
        head_repository_owner: Some(crate::github::GitHubActor {
            login: "acme".into(),
            name: None,
            is_bot: false,
        }),
        ..crate::github::fixture_pull_request(9)
    };
    let recent = [opened];
    assert_eq!(resolve(&snapshot, &recent), [["main"]]);
    // Answered since it changed, it stands.
    assert!(resolve(&snapshot, &recent).is_empty());
}

/// A branch's answer only says its pull request's checks fail, which stays so
/// over a cancelled check that a later run replaced.
#[test]
fn a_worktrees_pull_request_passes_once_its_cancelled_check_is_replaced() {
    let directory = tempfile::tempdir().unwrap();
    let (mut snapshot, _, archived) = archived_fixture(&directory.path().join("repo"));
    // Answers are kept by repository for the whole process.
    let name = format!("replaced-{}", archived.worktree);
    let key = GitHubRepoKey::new("github.com", None, "acme", &name).unwrap();
    snapshot.heads.insert(archived.worktree, key.clone());
    let row = serde_json::json!({
        "__typename":"PullRequest","number":7,"title":"Feature","state":"OPEN",
        "headRepository":{"name":name,"owner":{"login":"acme"}},
        "headRefName":"feature","headRefOid":archived.validated_head,"baseRefName":"main",
        "updatedAt":"2026-12-01T10:00:00Z","mergeStateStatus":"UNSTABLE",
        "url":format!("https://github.com/acme/{name}/pull/7")
    });
    let mut summed = row.clone();
    summed["headRef"] = serde_json::json!({"target":{
        "oid":archived.validated_head,"statusCheckRollup":{"state":"FAILURE"}
    }});
    let run = |conclusion: &str, at: &str| {
        serde_json::json!({
            "__typename":"CheckRun","name":"test","status":"COMPLETED","conclusion":conclusion,
            "detailsUrl":null,"startedAt":at,"completedAt":at,
            "checkSuite":{"workflowRun":{"event":"push","workflow":{"name":"CI"}}}
        })
    };
    let mut listed = row;
    listed["commits"] = serde_json::json!({"nodes":[{"commit":{"statusCheckRollup":{
        "state":"FAILURE","contexts":{
            "totalCount":2,"pageInfo":{"hasNextPage":false,"endCursor":null},
            "nodes":[
                run("CANCELLED", "2026-12-01T10:01:00Z"),
                run("SUCCESS", "2026-12-01T10:05:00Z"),
            ]
        }
    }}}]});
    for (file, repository) in [
        (
            "branches.json",
            serde_json::json!({"b0":{"nodes":[summed]}}),
        ),
        ("checks.json", serde_json::json!({"p0":listed})),
    ] {
        fs::write(
            directory.path().join(file),
            serde_json::json!({"data":{"repository":repository}}).to_string(),
        )
        .unwrap();
    }
    let executable = directory.path().join("gh");
    let resolve = |script: &str| {
        fs::write(&executable, script).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let refresh = attached_worktree_pull_requests(
            &GitHubService::system(&executable),
            &key,
            &snapshot.worktrees,
            &[],
            &snapshot.heads,
            &CancellationToken::default(),
        );
        refresh
            .associations
            .iter()
            .map(|found| found.pull_request.check_outcome())
            .collect::<Vec<_>>()
    };
    let passing = [Some(crate::work::CheckOutcome::Passing)];
    assert_eq!(
        resolve(
            r#"#!/bin/sh
case "$*" in
    *CagentsNumbered*) cat "$(dirname "$0")/checks.json" ;;
    *) cat "$(dirname "$0")/branches.json" ;;
esac
"#
        ),
        passing
    );
    // The answer kept for the branch has its checks, so it isn't asked again.
    assert_eq!(resolve("#!/bin/sh\nexit 1\n"), passing);
}

/// GitHub confirming its list doesn't make the list's checks newer than those
/// the branch's own lookup read.
#[test]
fn an_unanswered_branch_keeps_checks_read_after_the_listings() {
    use crate::work::{CheckOutcome, Read};
    let directory = tempfile::tempdir().unwrap();
    let (_, key, mut own) = archived_fixture(directory.path());
    let checks = |state: &str| {
        serde_json::from_value(serde_json::json!([
            {"__typename": "StatusContext", "context": "All checks", "state": state},
        ]))
        .unwrap()
    };
    own.pull_request.state.0 = "OPEN".into();
    let mut listed = own.pull_request.clone();
    listed.status_check_rollup = Some(checks("SUCCESS"));
    own.pull_request.status_check_rollup = Some(checks("FAILURE"));
    own.read = Some(Read::new("me", 1_000));
    let lookup = ArchivedPrLookup {
        source: key.clone(),
        branch: "feature".into(),
        head: own.validated_head.clone(),
    };
    let shown = |checks_at_unix_ms| {
        let confirmed = Read {
            checks_at_unix_ms,
            ..Read::new("me", 2_000)
        };
        retain_archived_pr(&own, &key, &lookup, Some((&listed, Some(confirmed))))
            .and_then(|kept| kept.pull_request.check_outcome())
    };
    assert_eq!(shown(500), Some(CheckOutcome::Failing));
    assert_eq!(shown(1_500), Some(CheckOutcome::Passing));
}

#[test]
fn periodic_archive_refresh_keeps_only_unanswered_proofs() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repo");
    let (snapshot, key, archived) = archived_fixture(&root);
    let other = directory.path().join("other");
    git(
        &root,
        &[
            "worktree",
            "add",
            "-b",
            "other",
            other.to_str().unwrap(),
            "main",
        ],
    );
    let (snapshot, _) = read_local(
        ProjectId::new(),
        snapshot,
        git_watch::Change {
            topology: true,
            ..Default::default()
        },
        CancellationToken::default(),
    )
    .unwrap();
    let other = snapshot
        .worktrees
        .iter()
        .find(|(record, _)| record.path == other)
        .unwrap();
    let mut removed = archived.clone();
    removed.worktree = other.0.id;
    removed.validated_head = other.0.head_oid.clone().unwrap();
    removed.pull_request.number = 8;
    removed.pull_request.head_ref_name = "other".into();
    removed.pull_request.head_ref_oid = removed.validated_head.clone();
    removed.pull_request.url = "https://github.com/acme/repo/pull/8".parse().unwrap();

    let executable = directory.path().join("gh");
    fs::write(
        &executable,
        // GitHub's batched branch lookup, which leaves `feature`
        // unanswered until its answer is written.
        r#"#!/bin/sh
out=
for arg do
    case $arg in
        b[0-9]*=feature)
            result="$(dirname "$0")/feature.json"
            [ -f "$result" ] || continue
            out="$out\"${arg%%=*}\":{\"nodes\":$(cat "$result")},"
            ;;
        b[0-9]*=*) out="$out\"${arg%%=*}\":{\"nodes\":[]}," ;;
    esac
done
printf '{"data":{"repository":{%s}}}\n' "${out%,}"
"#,
    )
    .unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let resolve = || {
        attached_worktree_pull_requests(
            &GitHubService::system(&executable),
            &key,
            &snapshot.worktrees,
            &[],
            &snapshot.heads,
            &CancellationToken::default(),
        )
    };
    let (mut app, project) = catalog_app(&snapshot);
    apply_local(&mut app.sidebar_model.projects[0], &snapshot, None);
    archived_remote(&mut app, project.id, &key, vec![archived.clone(), removed]);
    let attached = |app: &Cagents| {
        app.sidebar_model.projects[0]
            .worktrees
            .iter()
            .filter_map(|row| row.pull_request().map(|pr| pr.number))
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(attached(&app), [7, 8].into());

    let partial = resolve();
    assert_eq!(
        partial.unanswered.keys().copied().collect::<Vec<_>>(),
        [archived.worktree]
    );
    drop(archived_remote_result(&mut app, project.id, &key, partial));
    assert_eq!(attached(&app), [7].into());

    let mut ambiguous = archived.pull_request.clone();
    ambiguous.number = 9;
    ambiguous.url = "https://github.com/acme/repo/pull/9".parse().unwrap();
    fs::write(
        directory.path().join("feature.json"),
        serde_json::to_vec(&[archived.pull_request, ambiguous]).unwrap(),
    )
    .unwrap();
    drop(archived_remote_result(
        &mut app,
        project.id,
        &key,
        resolve(),
    ));
    assert!(attached(&app).is_empty());
}

#[test]
fn periodic_merge_notice_survives_a_late_initial_archive_result() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repo");
    let (snapshot, key, mut archived) = archived_fixture(&root);
    let linked = directory.path().join("linked");
    git(&root, &["switch", "main"]);
    git(
        &root,
        &["worktree", "add", linked.to_str().unwrap(), "feature"],
    );
    let (snapshot, _) = read_local(
        ProjectId::new(),
        snapshot,
        git_watch::Change {
            topology: true,
            ..Default::default()
        },
        CancellationToken::default(),
    )
    .unwrap();
    archived.worktree = snapshot
        .worktrees
        .iter()
        .find(|(record, _)| record.path == linked)
        .unwrap()
        .0
        .id;
    let (mut app, project) = catalog_app(&snapshot);
    start_initial_archive(&mut app, project.id, &key);
    apply_local(&mut app.sidebar_model.projects[0], &snapshot, None);
    let (session, _) = SessionRuntime::open(
        directory.path().join("window.sqlite3"),
        crate::model::BootId::new("periodic-merge-notice"),
    )
    .unwrap();
    app.session = Some(session);
    app.settings.notify_merged_worktrees = true;
    app.repository_load
        .review_repositories
        .insert(project.id, key.clone());

    archived_remote(&mut app, project.id, &key, vec![archived.clone()]);
    let initial_worktree = archived.worktree;
    archived.pull_request.state.0 = "OPEN".into();
    drop(app.update(Message::AttachedWorktreePrsResolved {
        project_id: project.id,
        generation: 1,
        worktrees: snapshot.worktrees,
        recent: Vec::new(),
        archived: vec![archived],
        expected: [(initial_worktree, None)].into(),
    }));
    let row = app.sidebar_model.projects[0]
        .worktrees
        .iter()
        .find(|row| row.id == initial_worktree)
        .unwrap();
    assert!(row.pull_request().unwrap().is_terminal());

    git(
        &linked,
        &["commit", "--allow-empty", "-m", "more local work"],
    );
    let entry = &app.refresh_ui.git.entries[&project.id];
    let (advanced, plan) = read_local(
        project.id,
        entry.snapshot.clone(),
        git_watch::Change {
            worktrees: [initial_worktree].into(),
            ..Default::default()
        },
        CancellationToken::default(),
    )
    .unwrap();
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new((advanced, plan).into())),
    }));
}

#[test]
fn a_late_archive_preserves_other_merge_notices_and_respects_ambiguity() {
    for (ambiguous, lose_listing) in [(false, false), (true, false), (true, true)] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("repo");
        let (snapshot, key, mut merged) = archived_fixture(&root);
        let feature = directory.path().join("feature");
        let other = directory.path().join("other");
        git(&root, &["switch", "main"]);
        git(
            &root,
            &["worktree", "add", feature.to_str().unwrap(), "feature"],
        );
        git(
            &root,
            &[
                "worktree",
                "add",
                "-b",
                "other",
                other.to_str().unwrap(),
                "main",
            ],
        );
        let (snapshot, _) = read_local(
            ProjectId::new(),
            snapshot,
            git_watch::Change {
                topology: true,
                ..Default::default()
            },
            CancellationToken::default(),
        )
        .unwrap();
        let record = |path| {
            &snapshot
                .worktrees
                .iter()
                .find(|(record, _)| record.path == path)
                .unwrap()
                .0
        };
        merged.worktree = record(feature).id;
        let other = record(other);
        let mut late = merged.clone();
        late.worktree = other.id;
        late.validated_head = other.head_oid.clone().unwrap();
        late.pull_request.number = 8;
        late.pull_request.head_ref_name = "other".into();
        late.pull_request.head_ref_oid = late.validated_head.clone();
        late.pull_request.url = "https://github.com/acme/repo/pull/8".parse().unwrap();
        let mut recent = Vec::new();
        if ambiguous {
            let mut duplicate = late.pull_request.clone();
            duplicate.number = 9;
            duplicate.url = "https://github.com/acme/repo/pull/9".parse().unwrap();
            recent.extend([
                (late.pull_request.clone(), Vec::new()),
                (duplicate, Vec::new()),
            ]);
        }
        let (mut app, project) = catalog_app(&snapshot);
        start_initial_archive(&mut app, project.id, &key);
        apply_local(&mut app.sidebar_model.projects[0], &snapshot, None);
        let (session, _) = SessionRuntime::open(
            directory.path().join("window.sqlite3"),
            crate::model::BootId::new("late-merge-notice"),
        )
        .unwrap();
        app.session = Some(session);
        app.settings.notify_merged_worktrees = true;
        app.repository_load
            .review_repositories
            .insert(project.id, key.clone());

        drop(
            app.update_git(Action::Remote {
                project: project.id,
                generation: 1,
                result: Ok(RemoteRead {
                    availability: GitHubAvailability::Ready {
                        repository_key: key.clone(),
                        pull_requests: recent,
                        read: None,
                    },
                    archived: ArchivedPrRefresh {
                        associations: vec![merged.clone()],
                        unanswered: [(
                            late.worktree,
                            ArchivedPrLookup {
                                source: key,
                                branch: "other".into(),
                                head: late.validated_head.clone(),
                            },
                        )]
                        .into(),
                    },
                    binding: None,
                }),
            }),
        );
        if lose_listing {
            drop(app.update_git(Action::Remote {
                project: project.id,
                generation: 1,
                result: Err("fixture remote unavailable".into()),
            }));
        }
        let late_id = late.worktree;
        drop(app.update(Message::AttachedWorktreePrsResolved {
            project_id: project.id,
            generation: 1,
            worktrees: snapshot.worktrees,
            recent: Vec::new(),
            archived: vec![late],
            expected: [(late_id, None)].into(),
        }));
        let late_badge = app.sidebar_model.projects[0]
            .worktrees
            .iter()
            .find(|row| row.id == late_id)
            .unwrap()
            .pull_request();
        assert_eq!(late_badge.map(|pr| pr.number), (!ambiguous).then_some(8));
    }
}

#[test]
fn local_completion_preserves_newer_remote_archive_candidates_and_metadata() {
    let directory = tempfile::tempdir().unwrap();
    let (snapshot, key, archived) = archived_fixture(directory.path());
    let (mut app, project) = catalog_app(&snapshot);
    apply_local(&mut app.sidebar_model.projects[0], &snapshot, None);
    archived_remote(&mut app, project.id, &key, vec![archived.clone()]);
    let old_read = read_local(
        project.id,
        app.refresh_ui.git.entries[&project.id].snapshot.clone(),
        Default::default(),
        CancellationToken::default(),
    )
    .unwrap();
    archived_remote(&mut app, project.id, &key, Vec::new());
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new(old_read.clone().into())),
    }));
    assert!(
        app.refresh_ui.git.entries[&project.id]
            .snapshot
            .archived
            .associations
            .is_empty()
    );
    assert!(
        app.sidebar_model.projects[0].worktrees[0]
            .pull_request()
            .is_none()
    );
    let mut updated = archived;
    updated.pull_request.title = "Updated remote title".into();
    archived_remote(&mut app, project.id, &key, vec![updated]);
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new(old_read.into())),
    }));
    assert_eq!(
        app.sidebar_model.projects[0].worktrees[0]
            .pull_request()
            .unwrap()
            .title,
        "Updated remote title"
    );
}

#[test]
fn failed_remote_refresh_keeps_open_archive_until_local_reset() {
    let directory = tempfile::tempdir().unwrap();
    let (snapshot, key, mut archived) = archived_fixture(directory.path());
    archived.pull_request.state.0 = "OPEN".into();
    let (mut app, project) = catalog_app(&snapshot);
    apply_local(&mut app.sidebar_model.projects[0], &snapshot, None);
    archived_remote(&mut app, project.id, &key, vec![archived.clone()]);
    let mut recent = archived.pull_request;
    recent.number = 8;
    recent.head_ref_name = "another-feature".into();
    app.sidebar_model.projects[0]
        .replace_pull_requests(vec![SidebarPullRequest::from_github(project.id, &recent)]);
    drop(app.update_git(Action::Remote {
        project: project.id,
        generation: 1,
        result: Err("fixture remote unavailable".into()),
    }));
    fs::write(directory.path().join("tracked.txt"), "ordinary edit\n").unwrap();
    let change = git_watch::Change {
        worktrees: [snapshot.worktrees[0].0.id].into_iter().collect(),
        ..Default::default()
    };
    let read = read_local(
        project.id,
        app.refresh_ui.git.entries[&project.id].snapshot.clone(),
        change.clone(),
        CancellationToken::default(),
    )
    .unwrap();
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new(read.into())),
    }));
    assert_eq!(
        app.sidebar_model.projects[0].worktrees[0]
            .pull_request()
            .map(|pr| pr.number),
        Some(7)
    );

    git(directory.path(), &["reset", "--hard", "main"]);
    let read = read_local(
        project.id,
        app.refresh_ui.git.entries[&project.id].snapshot.clone(),
        change,
        CancellationToken::default(),
    )
    .unwrap();
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new(read.into())),
    }));
    assert!(
        app.sidebar_model.projects[0].worktrees[0]
            .pull_request()
            .is_none()
    );
    assert_eq!(
        app.sidebar_model.projects[0]
            .display_pull_requests()
            .iter()
            .map(|pr| pr.number)
            .collect::<Vec<_>>(),
        vec![8]
    );
    assert!(!app.sidebar_model.projects[0].github_ready);
}

/// An app whose checkout has a commit its open pull request doesn't, whose
/// lookup found checks running before the listing saw them fail. GitHub then
/// can't be read.
fn failed_refresh_after_listing(root: &Path) -> (Cagents, ProjectState) {
    use crate::{sidebar::CheckStatus, work::Read};
    let (snapshot, key, mut archived) = archived_fixture(root);
    git(root, &["commit", "--allow-empty", "-m", "not pushed"]);
    let (snapshot, _) = read_local(
        ProjectId::new(),
        snapshot,
        git_watch::Change {
            topology: true,
            ..Default::default()
        },
        CancellationToken::default(),
    )
    .unwrap();
    archived.validated_head = snapshot.worktrees[0].0.head_oid.clone().unwrap();
    assert_ne!(archived.validated_head, archived.pull_request.head_ref_oid);
    let with_checks = |state: &str| {
        let mut pr = archived.pull_request.clone();
        pr.state.0 = "OPEN".into();
        pr.status_check_rollup = Some(
            serde_json::from_value(serde_json::json!([
                {"__typename": "StatusContext", "context": "All checks", "state": state},
            ]))
            .unwrap(),
        );
        pr
    };
    let listed = with_checks("FAILURE");
    let association = ArchivedWorktreePr {
        pull_request: with_checks("PENDING"),
        read: Some(Read::new("me", 1_000)),
        ..archived.clone()
    };
    let (mut app, project) = catalog_app(&snapshot);
    apply_local(&mut app.sidebar_model.projects[0], &snapshot, None);
    for result in [
        Ok(RemoteRead {
            availability: GitHubAvailability::Ready {
                repository_key: key,
                pull_requests: vec![(listed, Vec::new())],
                read: Some(Read::new("me", 2_000)),
            },
            archived: ArchivedPrRefresh {
                associations: vec![association],
                ..Default::default()
            },
            binding: None,
        }),
        Err("fixture remote unavailable".into()),
    ] {
        drop(app.update_git(Action::Remote {
            project: project.id,
            generation: 1,
            result,
        }));
        assert_eq!(
            attached_checks(&app),
            Some((CheckStatus::Failing, Some(2_000)))
        );
    }
    (app, project)
}

fn attached_checks(app: &Cagents) -> Option<(crate::sidebar::CheckStatus, Option<u64>)> {
    app.sidebar_model.projects[0].worktrees[0]
        .pull_request()
        .map(|pr| (pr.checks, pr.read_at))
}

#[test]
fn a_local_read_keeps_the_listings_checks_after_a_failed_refresh() {
    let directory = tempfile::tempdir().unwrap();
    let (mut app, project) = failed_refresh_after_listing(directory.path());
    fs::write(directory.path().join("tracked.txt"), "ordinary edit\n").unwrap();
    let read = read_worktree(&app, project.id);
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new(read.into())),
    }));
    assert!(!app.sidebar_model.projects[0].github_ready);
    assert_eq!(
        attached_checks(&app),
        Some((crate::sidebar::CheckStatus::Failing, Some(2_000)))
    );
}

#[test]
fn a_reset_after_a_failed_refresh_drops_a_listed_pull_request() {
    let directory = tempfile::tempdir().unwrap();
    let (mut app, project) = failed_refresh_after_listing(directory.path());
    git(directory.path(), &["reset", "--hard", "main"]);
    let read = read_worktree(&app, project.id);
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new(read.into())),
    }));
    assert_eq!(attached_checks(&app), None);
}

fn catalog_plan(project: ProjectId, snapshot: &Snapshot) -> git_watch::Project {
    git_watch::Project::read_changed(
        project,
        snapshot.repository.common_dir.clone(),
        &snapshot
            .worktrees
            .iter()
            .map(|(record, _)| record.clone())
            .collect::<Vec<_>>(),
        &CancellationToken::default(),
        None,
        &Default::default(),
    )
    .unwrap()
}

#[test]
fn catalog_deltas_preserve_the_final_duplicate_identity_through_the_session_writer() {
    let directory = tempfile::tempdir().unwrap();
    let mut snapshot = fixture(&directory.path().join("repo"));
    let mut winner = snapshot.worktrees[0].clone();
    winner.0.branch = Some("refs/heads/winner".into());
    snapshot.worktrees.push(winner);
    let (mut app, project) = catalog_app(&snapshot);
    let id = snapshot.worktrees[0].0.id;
    let (writer, _) = SessionRuntime::open(
        directory.path().join("window.sqlite3"),
        crate::model::BootId::new("catalog-duplicate-winner"),
    )
    .unwrap();
    let store = writer.operation_store();
    writer.save_project(project.clone());
    app.session = Some(writer);
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new(
            (snapshot.clone(), Some(catalog_plan(project.id, &snapshot))).into(),
        )),
    }));
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    let baseline = store.load_worktree(id).unwrap().unwrap();
    assert_eq!(baseline.branch.as_deref(), Some("winner"));
    assert!(baseline.existence.is_open());

    for shadow in ["main", "changed-shadow"] {
        snapshot.worktrees[0].0.branch = Some(format!("refs/heads/{shadow}"));
        drop(app.update_git(Action::Read {
            project: project.id,
            generation: 1,
            result: Ok(Box::new((snapshot.clone(), None).into())),
        }));
        app.session
            .as_ref()
            .unwrap()
            .flush(Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            store.load_worktree(id).unwrap().unwrap(),
            baseline,
            "an unchanged final row must retain its exact durable generation and fields"
        );
    }
    snapshot.worktrees[1].0.branch = Some("refs/heads/new-winner".into());
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new((snapshot.clone(), None).into())),
    }));
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    let changed = store.load_worktree(id).unwrap().unwrap();
    assert_eq!(changed.branch.as_deref(), Some("new-winner"));
    assert_eq!(changed.path, baseline.path);
    assert!(changed.generation > baseline.generation);

    snapshot.worktrees[0].0.branch = Some("refs/heads/another-shadow".into());
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new((snapshot, None).into())),
    }));
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    assert_eq!(store.load_worktree(id).unwrap().unwrap(), changed);
}

#[test]
fn established_local_reads_skip_equal_catalog_writes_but_keep_ui_and_rearm() {
    let directory = tempfile::tempdir().unwrap();
    let mut snapshot = fixture(&directory.path().join("repo"));
    let (mut app, project) = catalog_app(&snapshot);
    let id = snapshot.worktrees[0].0.id;
    let (writer, _) = SessionRuntime::open(
        directory.path().join("window.sqlite3"),
        crate::model::BootId::new("catalog-delta"),
    )
    .unwrap();
    let store = writer.operation_store();
    writer.save_project(project.clone());
    writer.save_worktrees([worktree_ui::worktree_state(
        project.id,
        &snapshot.worktrees[0].0,
        worktree_ui::removed_outside(),
    )]);
    writer.flush(Duration::from_secs(5)).unwrap();
    let closed = store.load_worktree(id).unwrap().unwrap();
    assert!(!closed.existence.is_open());
    app.session = Some(writer);
    let plan = catalog_plan(project.id, &snapshot);
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new((snapshot.clone(), Some(plan.clone())).into())),
    }));
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    let opened = store.load_worktree(id).unwrap().unwrap();
    assert!(
        opened.existence.is_open(),
        "first equal Git facts must reopen a tombstone"
    );
    assert!(opened.generation > closed.generation);
    assert!(app.refresh_ui.git.entries[&project.id].catalog_requested);
    let last_scan = app.refresh_ui.git.entries[&project.id].last_full_scan;

    fs::write(snapshot.worktrees[0].0.path.join("tracked.txt"), "dirty\n").unwrap();
    let (dirty, next_plan) = read_local_with_plan(
        project.id,
        snapshot,
        git_watch::Change {
            worktrees: [id].into_iter().collect(),
            ..Default::default()
        },
        CancellationToken::default(),
        Some(&plan),
        &HashMap::new(),
    )
    .unwrap();
    assert!(next_plan.is_none());
    assert!(dirty.worktrees[0].1.as_ref().unwrap().dirty.is_dirty());
    snapshot = dirty;
    // Deliver real read facts repeatedly. This tests the handler/catalog
    // boundary, not physical worker concurrency or native event delivery.
    for _ in 0..64 {
        app.refresh_ui
            .git
            .entries
            .get_mut(&project.id)
            .unwrap()
            .cancellation = Some(CancellationToken::default());
        drop(app.update_git(Action::Read {
            project: project.id,
            generation: 1,
            result: Ok(Box::new((snapshot.clone(), None).into())),
        }));
        let entry = &app.refresh_ui.git.entries[&project.id];
        assert!(entry.cancellation.is_none());
        assert_eq!(entry.last_full_scan, last_scan);
        app.session
            .as_ref()
            .unwrap()
            .flush(Duration::from_secs(5))
            .unwrap();
        assert_eq!(store.load_worktree(id).unwrap().unwrap(), opened);
        let row = &app.sidebar_model.project(project.id).unwrap().worktrees[0];
        assert!(row.dirty.as_ref().unwrap().is_dirty());
    }

    git(
        &snapshot.worktrees[0].0.path,
        &["checkout", "-b", "catalog-branch"],
    );
    let (changed, next_plan) = read_local_with_plan(
        project.id,
        snapshot,
        git_watch::Change {
            worktrees: [id].into_iter().collect(),
            ..Default::default()
        },
        CancellationToken::default(),
        Some(&plan),
        &HashMap::new(),
    )
    .unwrap();
    assert!(next_plan.is_none());
    snapshot = changed;
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new((snapshot.clone(), None).into())),
    }));
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    let branched = store.load_worktree(id).unwrap().unwrap();
    assert_eq!(branched.branch.as_deref(), Some("catalog-branch"));
    assert!(branched.generation > opened.generation);

    // Equal watch values can represent a replaced directory incarnation.
    // Adopting a plan must replace the Arc and rearm, but rows that did not
    // change are not rewritten.
    let old_plan = app.refresh_ui.git.entries[&project.id]
        .plan
        .clone()
        .unwrap();
    let mut same_plan = catalog_plan(project.id, &snapshot);
    same_plan.set_baseline_generation(1);
    assert_eq!(old_plan.as_ref(), &same_plan);
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new((snapshot, Some(same_plan)).into())),
    }));
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    assert_eq!(store.load_worktree(id).unwrap().unwrap(), branched);
    let next = app.refresh_ui.git.entries[&project.id]
        .plan
        .as_ref()
        .unwrap();
    assert!(!Arc::ptr_eq(&old_plan, next));
    // Native rearming itself remains covered by the existing watcher test.
}

#[test]
fn a_plan_read_still_writes_a_row_whose_git_facts_changed() {
    let directory = tempfile::tempdir().unwrap();
    let snapshot = fixture(&directory.path().join("repo"));
    let (mut app, project) = catalog_app(&snapshot);
    let id = snapshot.worktrees[0].0.id;
    let (writer, _) = SessionRuntime::open(
        directory.path().join("window.sqlite3"),
        crate::model::BootId::new("catalog-plan-delta"),
    )
    .unwrap();
    let store = writer.operation_store();
    writer.save_project(project.clone());
    app.session = Some(writer);
    let plan = catalog_plan(project.id, &snapshot);
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new((snapshot.clone(), Some(plan.clone())).into())),
    }));
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    let baseline = store.load_worktree(id).unwrap().unwrap();

    git(
        &snapshot.worktrees[0].0.path,
        &["checkout", "-b", "plan-branch"],
    );
    let (snapshot, next_plan) = read_local_with_plan(
        project.id,
        snapshot,
        git_watch::Change {
            membership: true,
            worktrees: [id].into_iter().collect(),
            ..Default::default()
        },
        CancellationToken::default(),
        Some(&plan),
        &HashMap::new(),
    )
    .unwrap();
    let next_plan = next_plan.expect("a membership read must return a watch plan");
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new((snapshot, Some(next_plan)).into())),
    }));
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    let changed = store.load_worktree(id).unwrap().unwrap();
    assert_eq!(changed.branch.as_deref(), Some("plan-branch"));
    assert!(changed.generation > baseline.generation);
}

#[test]
fn a_full_scan_repairs_the_catalog_without_rewriting_matching_rows() {
    let directory = tempfile::tempdir().unwrap();
    let snapshot = fixture(&directory.path().join("repo"));
    let (mut app, project) = catalog_app(&snapshot);
    let id = snapshot.worktrees[0].0.id;
    let (writer, _) = SessionRuntime::open(
        directory.path().join("window.sqlite3"),
        crate::model::BootId::new("catalog-full-scan"),
    )
    .unwrap();
    let store = writer.operation_store();
    writer.save_project(project.clone());
    app.session = Some(writer);
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new(
            (snapshot.clone(), Some(catalog_plan(project.id, &snapshot))).into(),
        )),
    }));
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    let baseline = store.load_worktree(id).unwrap().unwrap();

    let rescan = |app: &mut Cagents| {
        let entry = app.refresh_ui.git.entries.get_mut(&project.id).unwrap();
        entry.read_full_scan = true;
        entry.cancellation = Some(CancellationToken::default());
        let plan = catalog_plan(project.id, &snapshot);
        drop(app.update_git(Action::Read {
            project: project.id,
            generation: 1,
            result: Ok(Box::new((snapshot.clone(), Some(plan)).into())),
        }));
        app.session
            .as_ref()
            .unwrap()
            .flush(Duration::from_secs(5))
            .unwrap();
    };
    rescan(&mut app);
    assert_eq!(store.load_worktree(id).unwrap().unwrap(), baseline);

    let closed = store
        .save_worktree(&WorktreeState {
            existence: worktree_ui::removed_outside(),
            ..baseline.clone()
        })
        .unwrap();
    rescan(&mut app);
    let reopened = store.load_worktree(id).unwrap().unwrap();
    assert_eq!(
        reopened,
        WorktreeState {
            generation: closed + 1,
            ..baseline
        }
    );
}

#[test]
fn unchanged_local_reads_leave_owed_catalog_rows_with_the_session_writer() {
    let directory = tempfile::tempdir().unwrap();
    let snapshot = fixture(&directory.path().join("repo"));
    let (mut app, project) = catalog_app(&snapshot);
    let id = snapshot.worktrees[0].0.id;
    let (writer, _) = SessionRuntime::open(
        directory.path().join("window.sqlite3"),
        crate::model::BootId::new("catalog-held-parent"),
    )
    .unwrap();
    let store = writer.operation_store();
    app.session = Some(writer);
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new(
            (snapshot.clone(), Some(catalog_plan(project.id, &snapshot))).into(),
        )),
    }));
    // A missing parent holds the child in the writer; the window barrier
    // can settle without falsely implying that this catalog row landed.
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    assert!(store.load_worktree(id).unwrap().is_none());
    assert!(app.refresh_ui.git.entries[&project.id].catalog_requested);
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new((snapshot.clone(), None).into())),
    }));
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    assert!(store.load_worktree(id).unwrap().is_none());
    app.session.as_ref().unwrap().save_project(project.clone());
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    let landed = store.load_worktree(id).unwrap().unwrap();
    assert_eq!(landed.path, snapshot.worktrees[0].0.path);
    assert!(landed.existence.is_open());
}

#[test]
fn a_read_without_a_session_cannot_suppress_the_next_catalog_baseline() {
    let directory = tempfile::tempdir().unwrap();
    let snapshot = fixture(&directory.path().join("repo"));
    let (mut app, project) = catalog_app(&snapshot);
    let id = snapshot.worktrees[0].0.id;
    let database = directory.path().join("window.sqlite3");
    let boot = crate::model::BootId::new("catalog-session-presence");
    let (writer, _) = SessionRuntime::open(&database, boot.clone()).unwrap();
    writer.save_project(project.clone());
    app.session = Some(writer);
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new(
            (snapshot.clone(), Some(catalog_plan(project.id, &snapshot))).into(),
        )),
    }));
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    assert!(app.refresh_ui.git.entries[&project.id].catalog_requested);
    let mut prior = app.session.take().unwrap();
    prior.shutdown();
    drop(prior);
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new((snapshot.clone(), None).into())),
    }));
    assert!(!app.refresh_ui.git.entries[&project.id].catalog_requested);
    assert!(app.refresh_ui.git.entries[&project.id].plan.is_some());
    let (writer, _) = SessionRuntime::open(&database, boot).unwrap();
    let store = writer.operation_store();
    writer.save_worktrees([worktree_ui::worktree_state(
        project.id,
        &snapshot.worktrees[0].0,
        worktree_ui::removed_outside(),
    )]);
    writer.flush(Duration::from_secs(5)).unwrap();
    let closed = store.load_worktree(id).unwrap().unwrap();
    assert!(!closed.existence.is_open());
    app.session = Some(writer);
    drop(app.update_git(Action::Read {
        project: project.id,
        generation: 1,
        result: Ok(Box::new((snapshot, None).into())),
    }));
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    let reopened = store.load_worktree(id).unwrap().unwrap();
    assert!(reopened.existence.is_open());
    assert!(reopened.generation > closed.generation);
    // Production bootstrap fixes SessionRuntime before repository loading;
    // this is a None->Some robustness guard, not general session migration.
}

#[test]
fn opening_reads_status_after_watch_registration_and_rescan_keeps_clean_siblings() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repo");
    fixture(&root);
    let linked = directory.path().join("linked");
    let clean = directory.path().join("clean");
    for (branch, path) in [("linked", &linked), ("clean", &clean)] {
        git(
            &root,
            &["worktree", "add", "-b", branch, path.to_str().unwrap()],
        );
    }
    let linked = linked.canonicalize().unwrap();
    let clean = clean.canonicalize().unwrap();
    let cancellation = CancellationToken::default();
    let loaded = super::super::load_repository(&root, None, cancellation.clone()).unwrap();
    let project = loaded.project.id;
    let snapshot = Snapshot {
        repository: loaded.repository.unwrap(),
        primary: loaded.primary,
        worktrees: loaded.worktrees,
        unavailable_checkouts: BTreeSet::new(),
        status_reads: HashMap::new(),
        heads: loaded.head_repositories,
        tracks: HashMap::new(),
        pushed: None,
        archived: Arc::default(),
    };
    assert_eq!(snapshot.worktrees.len(), 3);
    assert!(
        snapshot
            .worktrees
            .iter()
            .all(|(_, status)| status.is_none())
    );
    let entry = Entry::new(snapshot, 1, None);
    let interest = entry.interest(project, &BTreeMap::new());
    let (prepared, plan) = read_local_with_plan(
        project,
        entry.snapshot,
        git_watch::Change {
            membership: true,
            ..Default::default()
        },
        cancellation.clone(),
        None,
        &interest,
    )
    .unwrap();
    let plan = Arc::new(plan.unwrap());
    assert!(prepared.status_reads.is_empty());

    fs::write(linked.join("tracked.txt"), "staged before registration\n").unwrap();
    git(&linked, &["add", "tracked.txt"]);

    let (wake, registered) = std::sync::mpsc::sync_channel(1);
    let monitor = git_watch::Monitor::start(move || {
        let _ = wake.try_send(());
    })
    .unwrap();
    monitor.configure(vec![plan.clone()]);
    registered.recv_timeout(Duration::from_secs(5)).unwrap();
    let mut initial = monitor.drain().remove(&project).unwrap();
    assert!(initial.rescan && initial.topology);
    let started = Instant::now();
    let (baseline, _) = read_local_with_plan(
        project,
        prepared,
        initial.clone(),
        cancellation.clone(),
        Some(&plan),
        &interest,
    )
    .unwrap();
    assert_eq!(baseline.status_reads.len(), 3);
    assert!(
        baseline
            .status_reads
            .values()
            .all(|read| read.completed_at >= started)
    );
    let row = |path: &Path| {
        baseline
            .worktrees
            .iter()
            .find(|(record, _)| record.path == path)
            .unwrap()
    };
    let (linked_record, staged) = row(&linked);
    let linked_id = linked_record.id;
    let clean_id = row(&clean).0.id;
    assert_eq!(staged.as_ref().unwrap().dirty.staged, 1);
    git(&linked, &["restore", "--staged", "tracked.txt"]);
    let linked_read = baseline.status_reads[&linked_id].completed_at;
    let clean_status = &baseline.status_reads[&clean_id];
    let clean_read = clean_status.completed_at;
    // When filesystem metadata cannot prove this index stayed the same,
    // the overflow must refresh its status too.
    let clean_requires_check = clean_status.metadata_changed(&clean);
    // In a later overflow, only the content-watched checkout might
    // have lost a file event. The linked ones compare their metadata.
    initial.worktrees.remove(&linked_id);
    initial.worktrees.remove(&clean_id);
    let (recovered, _) = read_local_with_plan(
        project,
        baseline,
        initial,
        cancellation,
        Some(&plan),
        &interest,
    )
    .unwrap();
    let (_, status) = recovered
        .worktrees
        .iter()
        .find(|(record, _)| record.id == linked_id)
        .unwrap();
    assert_eq!(status.as_ref().unwrap().dirty.staged, 0);
    assert_eq!(status.as_ref().unwrap().dirty.unstaged, 1);
    assert!(recovered.status_reads[&linked_id].completed_at > linked_read);
    let recovered_clean = recovered.status_reads[&clean_id].completed_at;
    if clean_requires_check {
        assert!(recovered_clean > clean_read);
    } else {
        assert_eq!(recovered_clean, clean_read);
    }
}

#[test]
fn reloading_with_unchanged_watches_restores_checkout_status() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repo");
    let snapshot = fixture(&root);
    let id = snapshot.worktrees[0].0.id;
    git(&root, &["branch", "upstream"]);
    git(&root, &["branch", "--set-upstream-to=upstream", "main"]);
    git(&root, &["commit", "--allow-empty", "-m", "ahead"]);
    fs::write(root.join("tracked.txt"), "dirty\n").unwrap();

    let (mut app, project) = catalog_app(&snapshot);
    let project = project.id;
    let cancellation = CancellationToken::default();
    let (snapshot, plan) = read_local_with_plan(
        project,
        snapshot,
        git_watch::Change {
            topology: true,
            worktrees: [id].into(),
            ..Default::default()
        },
        cancellation.clone(),
        None,
        &HashMap::from([(id, git_watch::Interest::Shown)]),
    )
    .unwrap();
    app.refresh_ui.git.watch = Some(Watch::start().unwrap());
    drop(app.update_git(Action::Read {
        project,
        generation: 1,
        result: Ok(Box::new((snapshot, plan).into())),
    }));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let wait_for_watch = |app: &Cagents| {
        let receiver = &app.refresh_ui.git.watch.as_ref().unwrap().receiver;
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), receiver.recv())
                .await
                .unwrap()
                .unwrap();
        });
    };
    wait_for_watch(&app);
    let watch = app.refresh_ui.git.watch.as_ref().unwrap();
    assert_eq!(watch.monitor.drain()[&project].coverage, Some(true));
    let checkout = &app.sidebar_model.project(project).unwrap().worktrees[0];
    assert_eq!(checkout.dirty.as_ref().unwrap().unstaged, 1);
    assert_eq!((checkout.ahead, checkout.behind), (Some(1), Some(0)));

    // The UI forgets the old entry, but the monitor can coalesce its
    // removal with the next plan and keep the existing watches.
    app.refresh_ui.git.entries.remove(&project);
    app.repository_load.generations.insert(project, 2);
    let loaded = super::super::load_repository(&root, Some(project), cancellation).unwrap();
    let _ = app.repository_loaded(false, project, 2, Ok(Box::new(loaded)));
    let checkout = &app.sidebar_model.project(project).unwrap().worktrees[0];
    assert!(checkout.dirty.is_none());
    assert_eq!((checkout.ahead, checkout.behind), (None, None));
    let complete_read = |app: &mut Cagents, task| {
        let Message::GitUi(action) = super::super::tests::task_app_message(task) else {
            panic!("expected a Git read result");
        };
        drop(app.update_git(action));
    };
    let task = app.start_git_reads();
    complete_read(&mut app, task);
    assert!(
        app.refresh_ui.git.entries[&project]
            .snapshot
            .status_reads
            .is_empty()
    );
    wait_for_watch(&app);

    let task = app.update_git(Action::Changed);
    complete_read(&mut app, task);
    let checkout = &app.sidebar_model.project(project).unwrap().worktrees[0];
    assert_eq!(checkout.dirty.as_ref().unwrap().unstaged, 1);
    assert_eq!((checkout.ahead, checkout.behind), (Some(1), Some(0)));
}

/// A submodule's Git directory is kept apart from its checkout, which only
/// its `core.worktree` names. Listing its worktrees again keeps the checkout
/// as the main one, also once Git can't name it.
#[test]
fn listing_again_keeps_a_separate_main_checkout() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let (metadata, main) = (root.join("metadata"), root.join("main"));
    fixture(&main);
    git(
        &main,
        &["init", "--separate-git-dir", metadata.to_str().unwrap()],
    );
    git(&main, &["config", "core.worktree", "../main"]);
    let cancellation = CancellationToken::default();
    let loaded = super::super::load_repository_checkout(&metadata, None, &cancellation).unwrap();
    let project = loaded.project.id;
    let snapshot = Snapshot {
        repository: loaded.repository.unwrap(),
        primary: loaded.primary,
        worktrees: loaded.worktrees,
        unavailable_checkouts: BTreeSet::new(),
        status_reads: HashMap::new(),
        heads: loaded.head_repositories,
        tracks: HashMap::new(),
        pushed: None,
        archived: Arc::default(),
    };
    let listed = |snapshot: &Snapshot| {
        snapshot
            .worktrees
            .iter()
            .map(|(record, _)| record.path.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(listed(&snapshot), std::slice::from_ref(&main));
    let id = snapshot.worktrees[0].0.id;
    assert_eq!(id, crate::repository::stable_worktree_id(&main));

    let again = |snapshot| {
        read_local(
            project,
            snapshot,
            git_watch::Change {
                topology: true,
                ..Default::default()
            },
            CancellationToken::default(),
        )
        .unwrap()
        .0
    };
    git(&main, &["config", "--unset", "core.worktree"]);
    let snapshot = again(snapshot);
    assert_eq!(snapshot.primary.as_ref(), Some(&main));
    assert_eq!(listed(&snapshot), std::slice::from_ref(&main));
    assert_eq!(snapshot.worktrees[0].0.id, id);
    let interest = Entry::new(snapshot.clone(), 1, None).interest(project, &BTreeMap::new());
    assert_eq!(interest[&id], git_watch::Interest::Shown);

    // Its marker is gone, so Git would answer for whatever is around it.
    fs::remove_file(main.join(".git")).unwrap();
    let snapshot = again(snapshot);
    assert!(listed(&snapshot).is_empty());
    assert!(snapshot.unavailable_checkouts.contains(&main));
}

#[test]
fn local_read_counts_untracked_only_worktree_as_dirty() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let main = root.join("main");
    let feature = root.join("feat-auth-middleware");
    let snapshot = fixture(&main);
    git(
        &main,
        &[
            "worktree",
            "add",
            "-b",
            "feat/auth-middleware",
            feature.to_str().unwrap(),
        ],
    );
    fs::write(feature.join("auth.py"), "def check():\n    return True\n").unwrap();

    let project_id = ProjectId::new();
    let (updated, _) = read_local(
        project_id,
        snapshot,
        git_watch::Change {
            topology: true,
            ..Default::default()
        },
        CancellationToken::default(),
    )
    .unwrap();
    let (mut app, _) = catalog_app(&updated);
    apply_local(&mut app.sidebar_model.projects[0], &updated, None);

    let main_row = app.sidebar_model.projects[0]
        .worktrees
        .iter()
        .find(|row| row.branch.as_deref() == Some("main"))
        .unwrap();
    assert_eq!(sidebar::worktree_indicators(main_row).dirty_count, None);
    assert_eq!(sidebar::worktree_indicators(main_row).dirty, None);

    let feature_row = app.sidebar_model.projects[0]
        .worktrees
        .iter()
        .find(|row| row.branch.as_deref() == Some("feat/auth-middleware"))
        .unwrap();
    assert!(!feature_row.untracked_omitted);
    assert_eq!(
        feature_row.dirty.as_ref().map(|dirty| dirty.untracked),
        Some(1)
    );
    let indicators = sidebar::worktree_indicators(feature_row);
    assert_eq!(indicators.dirty_count, Some(1));
    assert_eq!(indicators.dirty, Some("1 change"));
}

#[test]
fn source_control_untracked_status_survives_membership_read_after_leaving_panel() {
    let directory = tempfile::tempdir().unwrap();
    let snapshot = fixture(&directory.path().join("repo"));
    let mut app = super::super::tests::context_inspector_test_app(true);
    let project = install_git_project(&mut app, &snapshot).id;
    let card = app.workspace.focused().unwrap();
    app.active_workspace = Some(snapshot.worktrees[0].0.path.clone());
    app.open_pane_inspector_now(card);
    app.context_sections
        .set_open(context_sections::Section::Workspace, true);
    drop(app.project_workspace(false));
    assert!(app.workspace_view_shown().is_some());
    let key = app.sidebar_state.active_worktree().unwrap().clone();

    let mut panel = sidebar::test_support::snapshot();
    panel.status = StatusSnapshot {
        dirty: crate::repository::DirtyState {
            untracked: 1,
            ..Default::default()
        },
        ..StatusSnapshot::default()
    };
    let deliver_panel = |app: &mut Cagents, panel: &crate::repository::RepositorySnapshot| {
        drop(app.update(Message::SourceControlLoaded {
            key: key.clone(),
            request: app.refresh_ui.source_generation,
            result: Ok(source_control_ui::source_control_read(
                key.clone(),
                None,
                panel.clone(),
                None,
                FileTree::Deferred,
            )),
        }));
    };
    deliver_panel(&mut app, &panel);
    fn row(app: &Cagents) -> &SidebarWorktree {
        &app.sidebar_model.projects[0].worktrees[0]
    }
    assert_eq!(sidebar::worktree_indicators(row(&app)).dirty_count, Some(1));
    assert_eq!(
        sidebar::worktree_indicators(row(&app)).dirty,
        Some("1 change")
    );

    // Leaving Source Control (e.g. switching to the Files tab) triggers a
    // membership-only local read while `workspace_shown()` is false. A terminal
    // pane folds its workspace section per-pane rather than via the window fold.
    app.pane_inspectors.set_workspace_folded(card, true);
    drop(app.project_workspace(false));
    assert!(app.workspace_view_shown().is_none());

    let cached_before_read = app.refresh_ui.git.entries[&project].snapshot.clone();
    let (membership_snapshot, _) = read_local(
        project,
        cached_before_read,
        git_watch::Change {
            membership: true,
            ..Default::default()
        },
        CancellationToken::default(),
    )
    .unwrap();
    drop(app.update(Message::GitUi(Action::Read {
        project,
        generation: 1,
        result: Ok(Box::new((membership_snapshot, None).into())),
    })));
    assert_eq!(sidebar::worktree_indicators(row(&app)).dirty_count, Some(1));
    assert_eq!(
        sidebar::worktree_indicators(row(&app)).dirty,
        Some("1 change")
    );

    // A Source Control update landing while a membership-only read is already
    // in flight must not be reverted when that read completes.
    let inflight_snapshot = app.refresh_ui.git.entries[&project].snapshot.clone();
    app.refresh_ui
        .git
        .entries
        .get_mut(&project)
        .unwrap()
        .cancellation = Some(CancellationToken::default());
    panel.status = StatusSnapshot::default();
    deliver_panel(&mut app, &panel);
    assert_eq!(sidebar::worktree_indicators(row(&app)).dirty_count, None);

    drop(app.update(Message::GitUi(Action::Read {
        project,
        generation: 1,
        result: Ok(Box::new((inflight_snapshot, None).into())),
    })));
    assert_eq!(sidebar::worktree_indicators(row(&app)).dirty_count, None);
    assert_eq!(sidebar::worktree_indicators(row(&app)).dirty, None);
}

#[test]
fn apply_local_with_panels_preserves_secondary_inspector_untracked_counts() {
    let directory = tempfile::tempdir().unwrap();
    let root_a = directory.path().join("repo");
    let _ = fixture(&root_a);
    let root_b = directory.path().join("wt-b");
    git(
        &root_a,
        &["worktree", "add", "-b", "feature", root_b.to_str().unwrap()],
    );

    let service = RepositoryService::system("git");
    let cancellation = CancellationToken::default();
    let repository = service.discover(&root_a, &cancellation).unwrap();
    let worktrees: Vec<(WorktreeRecord, Option<StatusSnapshot>)> = service
        .list_worktrees(&repository.common_dir, &cancellation)
        .unwrap()
        .into_iter()
        .map(|record| {
            let status = service
                .status_with_untracked(&record.path, false, &cancellation)
                .unwrap();
            (record, Some(status))
        })
        .collect();
    assert_eq!(worktrees.len(), 2);

    let project_id = ProjectId::new();
    let mut project = SidebarProject::new(
        project_id,
        repository.id,
        "Checkout".into(),
        repository.common_dir.clone(),
        worktrees
            .iter()
            .map(|(record, status)| SidebarWorktree::from_repository(record, status.as_ref()))
            .collect(),
        Vec::new(),
    );
    let snapshot = Snapshot {
        repository,
        primary: None,
        worktrees: worktrees.clone(),
        unavailable_checkouts: BTreeSet::new(),
        status_reads: HashMap::new(),
        heads: HashMap::new(),
        tracks: HashMap::new(),
        pushed: None,
        archived: Arc::new(ArchivedPrs::default()),
    };

    let make_panel = |record: &WorktreeRecord, untracked: u32| {
        let key = ActiveWorktreeKey {
            project_id,
            worktree_id: record.id,
            canonical_path: record.path.clone(),
        };
        let repo_snapshot = Arc::new(crate::repository::RepositorySnapshot {
            status: StatusSnapshot {
                dirty: crate::repository::DirtyState {
                    untracked,
                    ..Default::default()
                },
                ..StatusSnapshot::default()
            },
            files: crate::repository::WorkingFiles::default(),
            remotes: Vec::new(),
            local_refs: Vec::new(),
            remote_refs: Vec::new(),
            remote_heads: Vec::new(),
            operation: None,
            upstream_replaced: 0,
            upstream_others: None,
            created_base: None,
        });
        SourceControlModel::ready(key, &repo_snapshot).built_from(repo_snapshot, None)
    };
    let panel_a = make_panel(&worktrees[0].0, 2);
    let panel_b = make_panel(&worktrees[1].0, 3);

    apply_local_with_panels(&mut project, &snapshot, &[&panel_a, &panel_b]);
    assert_eq!(
        sidebar::worktree_indicators(&project.worktrees[0]).dirty_count,
        Some(2)
    );
    assert_eq!(
        sidebar::worktree_indicators(&project.worktrees[1]).dirty_count,
        Some(3)
    );
}

#[test]
fn untracked_watch_change_updates_non_inspected_sidebar_worktree() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let main = root.join("main");
    let feature = root.join("feature");
    let snapshot = fixture(&main);
    git(
        &main,
        &[
            "worktree",
            "add",
            "-b",
            "feature",
            feature.to_str().unwrap(),
        ],
    );
    let project_id = ProjectId::new();
    let (snapshot, _) = read_local(
        project_id,
        snapshot,
        git_watch::Change {
            topology: true,
            ..Default::default()
        },
        CancellationToken::default(),
    )
    .unwrap();
    let feature_id = snapshot
        .worktrees
        .iter()
        .find(|(record, _)| record.path == feature)
        .unwrap()
        .0
        .id;
    let main_id = snapshot
        .worktrees
        .iter()
        .find(|(record, _)| record.path == main)
        .unwrap()
        .0
        .id;
    let main_read_before = snapshot.read_at(main_id);

    // Without an open Changes panel, an untracked-only watch change still
    // skips workspace projection while queueing a targeted sidebar read.
    let (mut app, _) = catalog_app(&snapshot);
    let project = app.sidebar_model.projects[0].id;
    app.refresh_ui
        .git
        .entries
        .insert(project, Entry::new(snapshot.clone(), 1, None));
    app.refresh_ui
        .git
        .work
        .insert((project, feature_id), git_watch::Interest::Active);
    let change = git_watch::Change {
        untracked: BTreeSet::from([feature_id]),
        ..Default::default()
    };
    assert!(
        !app.apply_git_changes([(project, change.clone())]),
        "untracked-only watch change skips workspace projection"
    );
    assert!(
        app.refresh_ui.git.queue.contains(&project),
        "non-inspected watched worktree queues a sidebar status read"
    );

    // The targeted read picks up the new untracked file without re-reading siblings.
    fs::write(feature.join("new_file.rs"), "pub fn hi() {}\n").unwrap();
    let (updated, _) =
        read_local(project_id, snapshot, change, CancellationToken::default()).unwrap();
    assert_eq!(updated.read_at(main_id), main_read_before);
    apply_local(&mut app.sidebar_model.projects[0], &updated, None);
    let feature_row = app.sidebar_model.projects[0]
        .worktrees
        .iter()
        .find(|row| row.id == feature_id)
        .unwrap();
    assert_eq!(
        sidebar::worktree_indicators(feature_row).dirty_count,
        Some(1)
    );
}
