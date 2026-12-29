#![cfg(feature = "ui")]

//! Observable Git behaviour of `RepositoryService` against the real `git`.
//!
//! Every assertion here is made against a temporary worktree and a local bare
//! remote created by this test, and is cross-checked with plain `git` where the
//! service claims a repository-visible effect. Nothing reads the developer's
//! configuration: raw setup commands and every command the service runs are
//! given `GIT_CONFIG_GLOBAL`/`GIT_CONFIG_SYSTEM` pointing at `/dev/null` plus
//! an explicit identity, so a local `diff.renames`, `commit.gpgsign`, or
//! `core.hooksPath` cannot change the outcome.

use std::{
    ffi::{OsStr, OsString},
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

use cagents::repository::{
    CancellationToken, ChangeArea, ChangeKind, CommandSpec, CommitOutcome, CommitRequest,
    ConflictKind, DiffBasis, DiffContent, DiffRequest, DiffSide, DiscardRequest, HeadState,
    HistoryRequest, HistoryRevision, InProgressOperation, IndexPatchRequest, MutationFailure,
    MutationLocks, MutationOutcome, Oid, OperationKind, PathSelection, ProcessExecutor,
    ProcessFailure, ProcessFailureKind, ProcessOutput, PullRequestFetch, PushOutcome, PushRequest,
    PushTarget, RemoteSideRef, RepoPath, RepositoryService, RepositorySnapshot, ShownCheckout,
    ShownStep, SnapshotDigest, SnapshotOptions, SnapshotRead, StageRequest, SystemProcessExecutor,
    TrackingState, UnstageRequest, ValidatedBranchName, ValidatedRefName,
};
use cagents_source_control::{HistoryMutations, Index};

#[path = "../../../../tests/support/repository_git_fixture.rs"]
mod git_fixture;
use git_fixture::{Fixture, IsolatedExecutor, isolate};

/// Runs every command for real, but reports the push itself as a launched
/// failure — exactly the state a cancelled or killed `git push` leaves behind,
/// where the remote may already have been updated.
struct AmbiguousPushExecutor(SystemProcessExecutor);

impl ProcessExecutor for AmbiguousPushExecutor {
    fn execute(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        let output = self.0.execute(&isolate(command.clone()), cancellation)?;
        if command.arguments.iter().any(|argument| argument == "push") {
            return Err(ProcessFailure {
                kind: ProcessFailureKind::Cancelled,
                program: command.program.clone(),
                exit_code: None,
                signal: None,
                stdout: output.stdout,
                stderr: output.stderr,
                message: "cancelled after launch".into(),
                started: true,
            });
        }
        Ok(output)
    }
}

fn path(value: &str) -> RepoPath {
    RepoPath::parse(value).expect("valid repository path")
}

fn entry<'snapshot>(
    snapshot: &'snapshot RepositorySnapshot,
    area: ChangeArea,
    value: &str,
) -> &'snapshot cagents::repository::ChangedPath {
    let wanted = path(value);
    snapshot
        .status
        .entries
        .iter()
        .find(|entry| entry.area == area && entry.path == wanted)
        .unwrap_or_else(|| {
            panic!(
                "no {area:?} entry for {value}; entries were {:?}",
                snapshot
                    .status
                    .entries
                    .iter()
                    .map(|entry| (entry.area, entry.path.display().into_owned(), entry.kind))
                    .collect::<Vec<_>>()
            )
        })
}

fn text_side(side: &DiffSide) -> &str {
    side.text()
        .unwrap_or_else(|| panic!("expected text content, got {side:?}"))
}

#[test]
fn symlinked_worktree_supports_snapshot_diff_and_discard() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let worktree = fixture.root.path().join("work-alias");
    std::os::unix::fs::symlink("work", &worktree).unwrap();
    fixture.write("tracked.txt", b"index\n");
    fixture.git_in_work(&["add", "tracked.txt"]);
    fixture.commit("initial");
    fixture.write("tracked.txt", b"worktree\n");
    fixture.write("draft.txt", b"one\ntwo\n");
    std::os::unix::fs::symlink("../origin.git", fixture.work().join("external")).unwrap();

    let service = fixture.service();
    let cancellation = CancellationToken::new();
    for snapshot in [
        service.snapshot(&worktree, &cancellation).unwrap(),
        match service
            .snapshot_if_changed(&worktree, SnapshotOptions::default(), None, &cancellation)
            .unwrap()
        {
            SnapshotRead::Changed { snapshot, .. } => *snapshot,
            SnapshotRead::Unchanged => panic!("a first read must return a snapshot"),
        },
    ] {
        let untracked = entry(&snapshot, ChangeArea::Untracked, "draft.txt");
        assert_eq!(
            (untracked.added_lines, untracked.removed_lines),
            (Some(2), Some(0))
        );
    }

    let diff = service
        .diff(
            &DiffRequest {
                worktree: worktree.clone(),
                basis: DiffBasis::IndexToWorktree,
                path: path("tracked.txt"),
                old_path: None,
            },
            &cancellation,
        )
        .unwrap();
    let DiffContent::Comparison { old, new, .. } = diff else {
        panic!("expected index-to-worktree comparison, got {diff:?}");
    };
    assert_eq!(old.text(), Some("index\n"));
    assert_eq!(new.text(), Some("worktree\n"));

    let outcome = Index::new(&service)
        .discard(
            &DiscardRequest {
                worktree,
                tracked: vec![PathSelection::new(path("tracked.txt"))],
                untracked: vec![path("draft.txt"), path("external/HEAD")],
                confirmed: true,
            },
            &cancellation,
        )
        .unwrap();
    let MutationOutcome::PartiallyApplied { paths, failures } = outcome else {
        panic!("expected a refusal for the symlinked subdirectory, got {outcome:?}");
    };
    assert_eq!(paths, vec![path("tracked.txt"), path("draft.txt")]);
    assert!(matches!(
        &failures[..],
        [MutationFailure::Path { path: refused, .. }] if *refused == path("external/HEAD")
    ));
    assert_eq!(
        fs::read(fixture.work().join("tracked.txt")).unwrap(),
        b"index\n"
    );
    assert!(!fixture.work().join("draft.txt").exists());
    assert!(fixture.root.path().join("origin.git/HEAD").is_file());
    assert!(!fixture.work().join(".git/index.lock").exists());
}

#[test]
fn simultaneous_staged_and_unstaged_state_is_reported_per_area() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("src/main.rs", b"one\ntwo\n");
    fixture.write("delete.txt", b"remove me\n");
    fixture.write("old-name.txt", b"rename me\n");
    // Filenames that would be read as pathspec magic without
    // `--literal-pathspecs`.
    fixture.write(":colon.txt", b"colon\n");
    fixture.write(":(top)magic.txt", b"magic\n");
    fixture.write("art/logo.bin", &[0, 1, 2, 3, 0, 4]);
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");

    fixture.git_in_work(&["mv", "old-name.txt", "new-name.txt"]);
    fixture.write("src/main.rs", b"one\ntwo\nthree\n");
    fixture.git_in_work(&["add", "src/main.rs"]);
    fixture.write("src/main.rs", b"one\ntwo\nthree\nfour\n");
    fixture.write("art/logo.bin", &[0, 9, 9, 9]);
    fixture.git_in_work(&["add", "art/logo.bin"]);
    fs::remove_file(fixture.work().join("delete.txt")).expect("remove tracked file");
    fixture.write("nested/untracked.txt", b"untracked\n");

    let snapshot = fixture.snapshot();

    // One path modified in the index and again in the worktree is two separate
    // pieces of work, so it is two entries.
    let staged = entry(&snapshot, ChangeArea::Staged, "src/main.rs");
    assert_eq!(staged.kind, ChangeKind::Modified);
    assert_eq!(staged.added_lines, Some(1));
    assert_eq!(staged.removed_lines, Some(0));
    let unstaged = entry(&snapshot, ChangeArea::Unstaged, "src/main.rs");
    assert_eq!(unstaged.kind, ChangeKind::Modified);
    assert_eq!(unstaged.added_lines, Some(1));

    let renamed = entry(&snapshot, ChangeArea::Staged, "new-name.txt");
    assert_eq!(renamed.kind, ChangeKind::Renamed);
    assert_eq!(renamed.old_path, Some(path("old-name.txt")));

    let deleted = entry(&snapshot, ChangeArea::Unstaged, "delete.txt");
    assert_eq!(deleted.kind, ChangeKind::Deleted);

    // Binary content has no line counts, and `-` must never become zero.
    let binary = entry(&snapshot, ChangeArea::Staged, "art/logo.bin");
    assert_eq!(binary.added_lines, None);
    assert_eq!(binary.removed_lines, None);

    // `--untracked-files=all` reports the file, not just its directory.
    let untracked = entry(&snapshot, ChangeArea::Untracked, "nested/untracked.txt");
    assert_eq!(untracked.kind, ChangeKind::Untracked);
    assert_eq!(untracked.added_lines, Some(1));
    assert_eq!(untracked.removed_lines, Some(0));

    assert_eq!(snapshot.status.dirty.staged, 3);
    assert!(snapshot.status.dirty.is_dirty());
    assert_eq!(snapshot.status.branch(), Some("main"));

    // Pathspec-looking names survive as ordinary tracked files.
    assert!(snapshot.files.paths.contains(&path(":colon.txt")));
    assert!(snapshot.files.paths.contains(&path(":(top)magic.txt")));
    assert!(snapshot.files.paths.contains(&path("nested/untracked.txt")));

    let tree = cagents::repository::build_file_tree(&snapshot.files.paths);
    assert!(
        tree.iter()
            .any(|row| row.directory && row.path == path("src")),
        "the file tree must synthesize directory rows"
    );
}

#[test]
fn merge_conflicts_expose_index_stages_and_conflict_kinds() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("content.txt", b"base\n");
    fixture.write("deleted.txt", b"base\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("base");

    fixture.git_in_work(&["checkout", "--quiet", "-b", "theirs"]);
    fixture.write("content.txt", b"theirs\n");
    fs::remove_file(fixture.work().join("deleted.txt")).expect("remove file");
    fixture.write("added.txt", b"theirs added\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("theirs");

    fixture.git_in_work(&["checkout", "--quiet", "main"]);
    fixture.write("content.txt", b"ours\n");
    fixture.write("deleted.txt", b"ours modified\n");
    fixture.write("added.txt", b"ours added\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("ours");

    let merge = Command::new(&fixture.git)
        .current_dir(fixture.work())
        .args(["merge", "--no-edit", "theirs"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .expect("git merge runs");
    assert!(!merge.status.success(), "the merge must conflict");

    let snapshot = fixture.snapshot();
    assert_eq!(
        entry(&snapshot, ChangeArea::Conflict, "content.txt").conflict,
        Some(ConflictKind::BothModified)
    );
    assert_eq!(
        entry(&snapshot, ChangeArea::Conflict, "added.txt").conflict,
        Some(ConflictKind::BothAdded)
    );
    assert_eq!(
        entry(&snapshot, ChangeArea::Conflict, "deleted.txt").conflict,
        Some(ConflictKind::DeletedByThem)
    );
    // A conflicted path has no measured line counts.
    assert_eq!(
        entry(&snapshot, ChangeArea::Conflict, "content.txt").added_lines,
        None
    );
    assert_eq!(snapshot.status.dirty.conflicted, 3);

    let service = fixture.service();
    let diff_of = |name: &str| {
        service
            .diff(
                &DiffRequest {
                    worktree: fixture.work(),
                    basis: DiffBasis::IndexToWorktree,
                    path: path(name),
                    old_path: None,
                },
                &CancellationToken::new(),
            )
            .expect("diff")
    };

    match diff_of("content.txt") {
        DiffContent::Unmerged {
            base,
            ours,
            theirs,
            worktree,
            conflict,
        } => {
            let conflict = conflict.expect("a conflict that can be resolved");
            assert_eq!(conflict.ours, "main (this branch)");
            assert_eq!(conflict.theirs, "theirs (being merged)");
            assert_eq!(text_side(&base), "base\n");
            assert_eq!(text_side(&ours), "ours\n");
            assert_eq!(text_side(&theirs), "theirs\n");
            // The worktree still holds Git's conflict markers.
            assert!(text_side(&worktree).contains("<<<<<<<"));
        }
        other => panic!("expected an unmerged comparison, got {other:?}"),
    }

    match diff_of("added.txt") {
        DiffContent::Unmerged {
            base, ours, theirs, ..
        } => {
            // Add/add has no common ancestor stage, but the two sides exist.
            assert_eq!(base, DiffSide::Absent);
            assert_eq!(text_side(&ours), "ours added\n");
            assert_eq!(text_side(&theirs), "theirs added\n");
        }
        other => panic!("expected an unmerged comparison, got {other:?}"),
    }

    match diff_of("deleted.txt") {
        DiffContent::Unmerged {
            base, ours, theirs, ..
        } => {
            // Modify/delete keeps stages 1 and 2; the missing stage 3 must not
            // turn the path into an added file.
            assert_eq!(text_side(&base), "base\n");
            assert_eq!(text_side(&ours), "ours modified\n");
            assert_eq!(theirs, DiffSide::Absent);
        }
        other => panic!("expected an unmerged comparison, got {other:?}"),
    }
}

#[test]
fn every_diff_basis_reads_the_matching_pair_of_sides() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    let root = fixture.commit("root");

    fixture.git_in_work(&["checkout", "--quiet", "-b", "feature"]);
    fixture.write("a.txt", b"two\n");
    fixture.git_in_work(&["add", "-A"]);
    let feature = fixture.commit("feature");

    fixture.write("a.txt", b"three\n");
    fixture.git_in_work(&["add", "a.txt"]);
    fixture.write("a.txt", b"four\n");

    let service = fixture.service();
    let sides = |basis: DiffBasis| {
        let content = service
            .diff(
                &DiffRequest {
                    worktree: fixture.work(),
                    basis,
                    path: path("a.txt"),
                    old_path: None,
                },
                &CancellationToken::new(),
            )
            .expect("diff");
        match content {
            DiffContent::Comparison {
                old,
                new,
                old_label,
                new_label,
            } => (old, new, old_label, new_label),
            other => panic!("expected a comparison, got {other:?}"),
        }
    };

    let (old, new, old_label, new_label) = sides(DiffBasis::IndexToWorktree);
    assert_eq!(text_side(&old), "three\n");
    assert_eq!(text_side(&new), "four\n");
    assert_eq!(
        (old_label.as_str(), new_label.as_str()),
        ("Index", "Working tree")
    );

    let (old, new, old_label, new_label) = sides(DiffBasis::HeadToIndex);
    assert_eq!(text_side(&old), "two\n");
    assert_eq!(text_side(&new), "three\n");
    assert_eq!((old_label.as_str(), new_label.as_str()), ("HEAD", "Index"));

    let (old, new, ..) = sides(DiffBasis::MergeBaseToHead {
        base_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
        head: feature.clone(),
        merge_base: root.clone(),
    });
    // The merge base is the root commit, not the tip of `main`.
    assert_eq!(text_side(&old), "one\n");
    assert_eq!(text_side(&new), "two\n");

    let (old, new, ..) = sides(DiffBasis::CommitToParent {
        oid: feature.clone(),
        parent: Some(root.clone()),
    });
    assert_eq!(text_side(&old), "one\n");
    assert_eq!(text_side(&new), "two\n");

    let (old, new, old_label, _) = sides(DiffBasis::CommitToParent {
        oid: root.clone(),
        parent: None,
    });
    // A root commit adds every file, so the old side is absent rather than
    // empty text.
    assert_eq!(old, DiffSide::Absent);
    assert_eq!(text_side(&new), "one\n");
    assert_eq!(old_label, "root commit");

    let base = service
        .resolve_compare_base(
            &fixture.work(),
            &ValidatedRefName::parse("refs/heads/main").unwrap(),
            &CancellationToken::new(),
        )
        .expect("merge base");
    assert_eq!(base, root);

    let branch_entries = service
        .branch_diff_entries(
            &fixture.work(),
            &ValidatedRefName::parse("refs/heads/main").unwrap(),
            &CancellationToken::new(),
        )
        .expect("branch entries");
    assert_eq!(branch_entries.len(), 1);
    assert_eq!(branch_entries[0].path, path("a.txt"));
    assert_eq!(branch_entries[0].kind, ChangeKind::Modified);
    assert_eq!(branch_entries[0].added_lines, Some(1));
    assert_eq!(branch_entries[0].removed_lines, Some(1));

    let root_entries = service
        .commit_diff_entries(&fixture.work(), &root, None, &CancellationToken::new())
        .expect("root entries");
    assert_eq!(root_entries.len(), 1);
    assert_eq!(root_entries[0].kind, ChangeKind::Added);
}

#[test]
fn history_reports_root_and_multi_parent_commits() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    let root = fixture.commit("root subject");

    fixture.git_in_work(&["checkout", "--quiet", "-b", "side"]);
    fixture.write("side.txt", b"side\n");
    fixture.git_in_work(&["add", "-A"]);
    let side = fixture.commit("side subject");

    fixture.git_in_work(&["checkout", "--quiet", "main"]);
    fixture.write("main.txt", b"main\n");
    fixture.git_in_work(&["add", "-A"]);
    let mainline = fixture.commit("main subject\n\nmain body\n");
    fixture.git_in_work(&[
        "merge",
        "--no-ff",
        "--no-edit",
        "-m",
        "merge subject",
        "side",
    ]);
    let merge = fixture.head();

    let service = fixture.service();
    let commits = service
        .history(
            &HistoryRequest {
                worktree: fixture.work(),
                revision: HistoryRevision::Head,
                page: 0,
                path: None,
            },
            &CancellationToken::new(),
        )
        .expect("history");

    assert_eq!(commits.len(), 4);
    assert_eq!(commits[0].oid, merge);
    assert_eq!(commits[0].parents, vec![mainline.clone(), side.clone()]);
    assert_eq!(commits[0].subject, "merge subject");
    let root_commit = commits.last().expect("root commit");
    assert_eq!(root_commit.oid, root);
    assert!(
        root_commit.parents.is_empty(),
        "a root commit has no parents"
    );
    assert_eq!(root_commit.author.name, "Cagents Contract");
    assert_eq!(root_commit.author.email, "contract@example.invalid");
    assert_eq!(root_commit.author.timestamp, 1_700_000_000);
    assert_eq!(root_commit.author.offset_minutes, 0);

    let with_body = commits
        .iter()
        .find(|commit| commit.oid == mainline)
        .expect("mainline commit");
    assert_eq!(with_body.subject, "main subject");
    assert_eq!(with_body.body, "main body");

    // Paging past the end is empty rather than an error.
    let second_page = service
        .history(
            &HistoryRequest {
                worktree: fixture.work(),
                revision: HistoryRevision::Head,
                page: 1,
                path: None,
            },
            &CancellationToken::new(),
        )
        .expect("second page");
    assert!(second_page.is_empty());

    // A path-restricted walk only sees commits touching that path.
    let for_path = service
        .history(
            &HistoryRequest {
                worktree: fixture.work(),
                revision: HistoryRevision::Reference {
                    name: ValidatedRefName::parse("refs/heads/side").unwrap(),
                },
                page: 0,
                path: Some(path("side.txt")),
            },
            &CancellationToken::new(),
        )
        .expect("path history");
    assert_eq!(for_path.len(), 1);
    assert_eq!(for_path[0].oid, side);
}

#[test]
fn a_work_range_is_what_a_branch_adds_since_it_left_its_base() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let add = |file: &str, message: &str| {
        fixture.write(file, b"one\ntwo\n");
        fixture.git_in_work(&["add", "-A"]);
        fixture.commit(message)
    };
    add("a.txt", "root");
    fixture.git_in_work(&["checkout", "--quiet", "-b", "feature"]);
    let first = add("first.txt", "first\n\nWhy it is there.\n");
    fixture.git_in_work(&["checkout", "--quiet", "main"]);
    let base = add("base.txt", "the base moves on");
    fixture.git_in_work(&["checkout", "--quiet", "feature"]);
    fixture.git_in_work(&["merge", "--no-edit", "--quiet", "main"]);
    let second = add("second.txt", "second");
    fixture.git_in_work(&["checkout", "--quiet", "main"]);
    add("later.txt", "the base moves on again");
    // Neither the checkout's own branch nor what is uncommitted in it counts.
    fixture.write("a.txt", b"uncommitted\n");

    let service = fixture.service();
    let read = |base: HistoryRevision, head: HistoryRevision| {
        service
            .work_range(&fixture.work(), &base, &head, &CancellationToken::new())
            .expect("work range")
    };
    let branch = |name: &str| HistoryRevision::Reference {
        name: ValidatedRefName::parse(format!("refs/heads/{name}")).unwrap(),
    };
    let range = read(branch("main"), branch("feature")).expect("both branches are here");
    assert_eq!(range.head, second);
    assert_eq!(range.merge_base, base);
    let files: Vec<_> = range
        .entries
        .iter()
        .map(|entry| (entry.path.clone(), entry.added_lines))
        .collect();
    assert_eq!(
        files,
        [(path("first.txt"), Some(2)), (path("second.txt"), Some(2))]
    );
    // The merge that brought the branch up to date is not work of its own.
    let commits: Vec<_> = range.commits.iter().map(|commit| &commit.oid).collect();
    assert_eq!(commits, [&second, &first]);
    assert_eq!(range.commits[1].body, "Why it is there.");
    assert!(!range.more_commits);
    assert_eq!(range.earlier_commits, None);

    // The same range by the commits it names, as a pull request's is.
    let named = |oid: &Oid| HistoryRevision::Object { oid: oid.clone() };
    assert_eq!(read(named(&base), named(&second)), Some(range));
    // A commit nobody fetched, or a branch that is gone, is not here to read.
    let elsewhere = named(&Oid::parse("b".repeat(40)).unwrap());
    assert_eq!(read(named(&base), elsewhere), None);
    assert_eq!(read(branch("gone"), branch("feature")), None);
    // Nor is there anything between two histories that never met.
    fixture.git_in_work(&["checkout", "--quiet", "--force", "--orphan", "apart"]);
    add("apart.txt", "another root");
    assert_eq!(read(branch("main"), branch("apart")), None);
}

#[test]
fn a_commit_is_in_history_only_while_head_reaches_it() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let add = |file: &str| {
        fixture.write(file, b"one\n");
        fixture.git_in_work(&["add", "-A"]);
        fixture.commit(file)
    };
    let first = add("first.txt");
    let second = add("second.txt");
    let service = fixture.service();
    let reached =
        |commit: &Oid| service.in_history(&fixture.work(), commit, &CancellationToken::new());
    assert_eq!(reached(&first).unwrap(), Some(true));
    assert_eq!(reached(&second).unwrap(), Some(true));
    fixture.git_in_work(&["checkout", "--quiet", "--detach", first.as_str()]);
    assert_eq!(reached(&second).unwrap(), Some(false));
    // A commit the repository doesn't have is neither in it nor out of it.
    let elsewhere = Oid::parse("b".repeat(40)).unwrap();
    assert_eq!(reached(&elsewhere).unwrap(), None);
    // A branch without commits has none of them.
    fixture.git_in_work(&["checkout", "--quiet", "--orphan", "apart"]);
    assert_eq!(reached(&second).unwrap(), Some(false));
    // Git that was cut off said nothing of the commit.
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(
        service
            .in_history(&fixture.work(), &elsewhere, &cancelled)
            .is_err()
    );
}

#[test]
fn history_of_an_unborn_branch_is_empty() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let commits = fixture
        .service()
        .history(
            &HistoryRequest {
                worktree: fixture.work(),
                revision: HistoryRevision::Head,
                page: 0,
                path: None,
            },
            &CancellationToken::new(),
        )
        .expect("history of an unborn branch");
    assert!(commits.is_empty());

    // Unstaging on an unborn branch removes the index entry instead of trying
    // to restore from a HEAD that does not exist.
    fixture.write("first.txt", b"first\n");
    fixture.git_in_work(&["add", "-A"]);
    let outcome = Index::new(&fixture.service())
        .unstage(
            &UnstageRequest {
                worktree: fixture.work(),
                selection: vec![
                    PathSelection::new(path("first.txt")),
                    PathSelection::new(path("never-existed.txt")),
                ],
            },
            &CancellationToken::new(),
        )
        .expect("unstage");
    assert_eq!(
        outcome,
        MutationOutcome::Applied {
            paths: vec![path("first.txt")]
        }
    );
    assert_eq!(fixture.porcelain(), "?? first.txt");
}

/// A brand-new repository has no HEAD, and the first commit is the path every
/// new project takes: the snapshot, the staged-change check, and the commit
/// itself all have to work against the empty tree.
#[test]
fn the_first_commit_on_an_unborn_branch_is_created() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("first.txt", b"first\n");
    let service = fixture.service();
    let outcome = Index::new(&service)
        .stage(
            &StageRequest {
                worktree: fixture.work(),
                selection: vec![PathSelection::new(path("first.txt"))],
            },
            &CancellationToken::new(),
        )
        .expect("stage");
    assert!(matches!(outcome, MutationOutcome::Applied { .. }));

    let snapshot = fixture.snapshot();
    assert_eq!(
        snapshot.status.head,
        HeadState::Unborn {
            branch: Some("main".into())
        }
    );
    let staged = entry(&snapshot, ChangeArea::Staged, "first.txt");
    assert_eq!(staged.kind, ChangeKind::Added);
    assert_eq!(staged.added_lines, Some(1));
    assert!(
        service
            .has_staged_changes(&fixture.work(), &CancellationToken::new())
            .expect("staged check")
    );

    let outcome = HistoryMutations::new(&service)
        .commit(
            &CommitRequest {
                worktree: fixture.work(),
                message: "first commit".into(),
            },
            &CancellationToken::new(),
        )
        .expect("commit");
    match outcome {
        CommitOutcome::Created { oid, .. } => assert_eq!(oid, fixture.head()),
        other => panic!("expected a created commit, got {other:?}"),
    }
    assert_eq!(fixture.text(&["log", "-1", "--format=%s"]), "first commit");
    assert!(fixture.porcelain().is_empty());
}

#[test]
fn a_complete_rename_can_be_staged_unstaged_and_discarded() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("old-name.txt", b"rename me\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");
    fixture.git_in_work(&["mv", "old-name.txt", "new-name.txt"]);

    let service = fixture.service();
    let snapshot = fixture.snapshot();
    let rename = entry(&snapshot, ChangeArea::Staged, "new-name.txt");
    let selection = vec![PathSelection::from_changed_path(rename)];

    // Unstaging must undo both halves, not just the destination.
    let outcome = Index::new(&service)
        .unstage(
            &UnstageRequest {
                worktree: fixture.work(),
                selection: selection.clone(),
            },
            &CancellationToken::new(),
        )
        .expect("unstage");
    assert!(matches!(outcome, MutationOutcome::Applied { .. }));
    assert_eq!(fixture.porcelain(), " D old-name.txt\n?? new-name.txt");

    // Staging it again restores the recognised rename.
    let outcome = Index::new(&service)
        .stage(
            &StageRequest {
                worktree: fixture.work(),
                selection: selection.clone(),
            },
            &CancellationToken::new(),
        )
        .expect("stage");
    assert!(matches!(outcome, MutationOutcome::Applied { .. }));
    assert_eq!(fixture.porcelain(), "R  old-name.txt -> new-name.txt");

    // Discarding the rename: the tracked source comes back from the index and
    // the untracked destination is deleted.
    let outcome = Index::new(&service)
        .unstage(
            &UnstageRequest {
                worktree: fixture.work(),
                selection,
            },
            &CancellationToken::new(),
        )
        .expect("unstage again");
    assert!(matches!(outcome, MutationOutcome::Applied { .. }));
    let outcome = Index::new(&service)
        .discard(
            &DiscardRequest {
                worktree: fixture.work(),
                tracked: vec![PathSelection::new(path("old-name.txt"))],
                untracked: vec![path("new-name.txt")],
                confirmed: true,
            },
            &CancellationToken::new(),
        )
        .expect("discard");
    assert_eq!(
        outcome,
        MutationOutcome::Applied {
            paths: vec![path("old-name.txt"), path("new-name.txt")]
        }
    );
    assert_eq!(fixture.porcelain(), "");
    assert!(fixture.work().join("old-name.txt").is_file());
    assert!(!fixture.work().join("new-name.txt").exists());
}

/// With copy detection on, a staged copy is shown against its source, but
/// the source stays a file of its own. Unstaging the copy must leave the
/// source's index entry alone: it can hold a deliberately staged version that
/// neither HEAD nor the working tree keeps.
#[test]
fn unstaging_a_copy_keeps_the_sources_own_staged_version() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.git_in_work(&["config", "status.renames", "copies"]);
    let original = b"line1\nline2\nline3\nline4\nline5\n";
    fixture.write("source.txt", original);
    fixture.commit_all("initial");
    fixture.write("copy.txt", original);
    fixture.write("source.txt", b"line1\nline2\nline3\nline4\nstaged\n");
    fixture.git_in_work(&["add", "source.txt", "copy.txt"]);
    fixture.write("source.txt", b"line1\nline2\nline3\nline4\nworktree\n");

    let snapshot = fixture.snapshot();
    let copy = entry(&snapshot, ChangeArea::Staged, "copy.txt");
    assert_eq!(copy.kind, ChangeKind::Copied);
    assert_eq!(copy.old_path, Some(path("source.txt")));
    let selection = vec![PathSelection::from_changed_path(copy)];

    let outcome = Index::new(&fixture.service())
        .unstage(
            &UnstageRequest {
                worktree: fixture.work(),
                selection,
            },
            &CancellationToken::new(),
        )
        .expect("unstage");
    assert_eq!(
        outcome,
        MutationOutcome::Applied {
            paths: vec![path("copy.txt")]
        }
    );
    assert_eq!(
        fixture.text(&["show", ":source.txt"]),
        "line1\nline2\nline3\nline4\nstaged"
    );
    assert_eq!(fixture.porcelain(), "MM source.txt\n?? copy.txt");
}

/// A copy recorded with intent to add, beside a source with a staged and a
/// further unstaged version of its own: what the stage and discard tests act on.
fn unstaged_copy_beside_an_edited_source() -> Option<Fixture> {
    let fixture = Fixture::new()?;
    fixture.git_in_work(&["config", "status.renames", "copies"]);
    let original = b"line1\nline2\nline3\nline4\nline5\n";
    fixture.write("source.txt", original);
    fixture.commit_all("initial");
    fixture.write("source.txt", b"line1\nline2\nline3\nline4\nstaged\n");
    fixture.git_in_work(&["add", "source.txt"]);
    fixture.write("source.txt", b"line1\nline2\nline3\nline4\nworktree\n");
    fixture.write("copy.txt", original);
    fixture.git_in_work(&["add", "--intent-to-add", "copy.txt"]);
    Some(fixture)
}

fn unstaged_copy_selection(fixture: &Fixture) -> Vec<PathSelection> {
    let snapshot = fixture.snapshot();
    let copy = entry(&snapshot, ChangeArea::Unstaged, "copy.txt");
    assert_eq!(copy.kind, ChangeKind::Copied);
    assert_eq!(copy.old_path, Some(path("source.txt")));
    vec![PathSelection::from_changed_path(copy)]
}

/// Staging a copy stages the copy, not the source's unrelated working edits.
#[test]
fn staging_a_copy_leaves_the_sources_working_edits_unstaged() {
    let Some(fixture) = unstaged_copy_beside_an_edited_source() else {
        return;
    };
    let selection = unstaged_copy_selection(&fixture);
    let outcome = Index::new(&fixture.service())
        .stage(
            &StageRequest {
                worktree: fixture.work(),
                selection,
            },
            &CancellationToken::new(),
        )
        .expect("stage");
    assert_eq!(
        outcome,
        MutationOutcome::Applied {
            paths: vec![path("copy.txt")]
        }
    );
    assert_eq!(
        fixture.text(&["show", ":source.txt"]),
        "line1\nline2\nline3\nline4\nstaged"
    );
    assert_eq!(
        fixture.text(&["show", ":copy.txt"]),
        "line1\nline2\nline3\nline4\nline5"
    );
}

/// Discarding a copy's working change must not throw away the source's own
/// working edits, which exist nowhere else.
#[test]
fn discarding_a_copy_keeps_the_sources_working_edits() {
    let Some(fixture) = unstaged_copy_beside_an_edited_source() else {
        return;
    };
    let selection = unstaged_copy_selection(&fixture);
    let outcome = Index::new(&fixture.service())
        .discard(
            &DiscardRequest {
                worktree: fixture.work(),
                tracked: selection,
                untracked: Vec::new(),
                confirmed: true,
            },
            &CancellationToken::new(),
        )
        .expect("discard");
    assert_eq!(
        outcome,
        MutationOutcome::Applied {
            paths: vec![path("copy.txt")]
        }
    );
    assert_eq!(
        fs::read(fixture.work().join("source.txt")).unwrap(),
        b"line1\nline2\nline3\nline4\nworktree\n"
    );
    assert_eq!(
        fixture.text(&["show", ":source.txt"]),
        "line1\nline2\nline3\nline4\nstaged"
    );
}

/// A `pre-commit` hook can leave a process outside Git's process group holding
/// the stdout and stderr the executor reads. Nothing will ever close those pipes,
/// and the caller is holding this repository's mutation lock while it waits.
/// The commit itself is over by then, so it isn't reported as late either.
///
/// The failure mode being ruled out is a permanent hang, so this test's own
/// patience is what fails: it never asserts that the command was fast, only
/// that it produced a result at all and gave the lock back.
#[cfg(unix)]
#[test]
fn a_hook_that_backgrounds_a_pipe_holder_still_releases_the_mutation_lock() {
    use std::os::unix::fs::PermissionsExt;

    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");

    let holder = fixture.root.path().join("holder.pid");
    let hooks = fixture.work().join(".git/hooks");
    fs::create_dir_all(&hooks).expect("hooks directory");
    let hook = hooks.join("pre-commit");
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\n\
             setsid sh -c 'printf %s \"$$\" > \"{}\"; exec sleep 300' &\n\
             exit 0\n",
            holder.display()
        ),
    )
    .expect("write hook");
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("hook is executable");

    fixture.write("a.txt", b"two\n");
    fixture.git_in_work(&["add", "-A"]);

    let command = HistoryMutations::new(&fixture.service())
        .commit_command(&CommitRequest {
            worktree: fixture.work(),
            message: "hooked".into(),
        })
        .expect("commit command")
        // Short enough that the test does not sit through the production
        // timeout should Git itself hang.
        .timeout(Duration::from_secs(20));

    let locks = Arc::new(MutationLocks::new());
    let common = fixture.work().join(".git");
    let (report, results) = mpsc::channel();
    {
        let locks = Arc::clone(&locks);
        let common = common.clone();
        thread::spawn(move || {
            let guard = locks.lock(&common);
            let outcome = IsolatedExecutor(SystemProcessExecutor)
                .execute(&command, &CancellationToken::new());
            drop(guard);
            let _ = report.send(outcome.err().map(|failure| failure.kind));
        });
    }
    let kind = results
        .recv_timeout(Duration::from_secs(60))
        .expect("the commit never returned while a hook's child held its pipes");
    assert_eq!(kind, None, "the commit was made");
    assert!(
        holder.is_file(),
        "the hook never launched its detached child, so the hazard was not exercised"
    );

    let (acquired, acquisitions) = mpsc::channel();
    thread::spawn(move || {
        let _guard = locks.lock(&common);
        let _ = acquired.send(());
    });
    acquisitions
        .recv_timeout(Duration::from_secs(10))
        .expect("the mutation lock was still held after the command returned");

    // The sleeper is in its own session precisely so that nothing this service
    // signals can reach it, which leaves the cleanup to the test.
    if let Ok(text) = fs::read_to_string(&holder)
        && let Ok(group) = text.trim().parse::<u32>()
    {
        let _ = Command::new("kill")
            .arg("-9")
            .arg("--")
            .arg(format!("-{group}"))
            .output();
    }
}

/// A discard request is built from a snapshot and then sits in front of the
/// user in a confirmation dialog. Another Git client may stage or commit one of
/// those untracked paths in the meantime, and unlinking a file that is now
/// tracked is not what was confirmed.
#[test]
fn discard_refuses_a_path_that_became_tracked_after_it_was_selected() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");

    // Selected while it really was untracked.
    fixture.write("late.txt", b"work that exists nowhere else\n");
    let snapshot = fixture.snapshot();
    assert_eq!(
        entry(&snapshot, ChangeArea::Untracked, "late.txt").kind,
        ChangeKind::Untracked
    );
    let request = DiscardRequest {
        worktree: fixture.work(),
        tracked: Vec::new(),
        untracked: vec![path("late.txt")],
        confirmed: true,
    };

    // Another client stages it while the dialog is open.
    fixture.git_in_work(&["add", "late.txt"]);

    let outcome = Index::new(&fixture.service())
        .discard(&request, &CancellationToken::new())
        .expect("discard");
    match &outcome {
        MutationOutcome::NotApplied {
            failure: MutationFailure::Path { path: reported, .. },
        } => assert_eq!(*reported, path("late.txt")),
        other => panic!("expected a per-path refusal, got {other:?}"),
    }
    assert!(fixture.work().join("late.txt").is_file());
    assert_eq!(fixture.porcelain(), "A  late.txt");

    // Unstaging it restores the classification the request was built against,
    // and the same request then applies.
    fixture.git_in_work(&["restore", "--staged", "late.txt"]);
    let outcome = Index::new(&fixture.service())
        .discard(&request, &CancellationToken::new())
        .expect("discard");
    assert_eq!(
        outcome,
        MutationOutcome::Applied {
            paths: vec![path("late.txt")]
        }
    );
    assert!(!fixture.work().join("late.txt").exists());
}

/// Git will not look inside another repository, so even
/// `--untracked-files=all` reports a nested clone as a directory. A snapshot
/// of a worktree that contains one must still succeed.
#[test]
fn an_untracked_nested_repository_is_listed_as_its_directory() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");
    fs::create_dir(fixture.work().join("subclone")).expect("nested directory");
    fixture.run(
        &fixture.work().join("subclone"),
        &["init", "-b", "main", "."],
    );
    fixture.write("subclone/inner.txt", b"inner\n");
    fixture.write("plain/deep/file.txt", b"deep\n");

    let snapshot = fixture.snapshot();
    assert_eq!(
        entry(&snapshot, ChangeArea::Untracked, "subclone").kind,
        ChangeKind::Untracked
    );
    // The nested repository's own files are not this worktree's business.
    assert!(
        !snapshot
            .status
            .entries
            .iter()
            .any(|entry| entry.path.display().starts_with("subclone/"))
    );
    entry(&snapshot, ChangeArea::Untracked, "plain/deep/file.txt");
    assert!(snapshot.files.paths.contains(&path("subclone")));
}

fn index_entries(fixture: &Fixture) -> String {
    fixture.text(&["ls-files", "--stage", "-t"])
}

fn stage(fixture: &Fixture, paths: &[&str]) -> MutationOutcome {
    Index::new(&fixture.service())
        .stage(
            &StageRequest {
                worktree: fixture.work(),
                selection: paths
                    .iter()
                    .map(|name| PathSelection::new(path(name)))
                    .collect(),
            },
            &CancellationToken::new(),
        )
        .expect("stage")
}

fn unstage(fixture: &Fixture, paths: &[&str]) -> MutationOutcome {
    Index::new(&fixture.service())
        .unstage(
            &UnstageRequest {
                worktree: fixture.work(),
                selection: paths
                    .iter()
                    .map(|name| PathSelection::new(path(name)))
                    .collect(),
            },
            &CancellationToken::new(),
        )
        .expect("unstage")
}

/// Staging looks paths up directly rather than through `git add` pathspecs,
/// so each case below pins the index `git add -A` would have produced.
#[test]
fn staging_replaces_files_and_directories_in_either_direction() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("file/x", b"x\n");
    fixture.write("dir", b"file\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");
    let committed = index_entries(&fixture);
    fs::remove_dir_all(fixture.work().join("file")).expect("remove directory");
    fixture.write("file", b"now a file\n");
    fs::remove_file(fixture.work().join("dir")).expect("remove file");
    fixture.write("dir/y", b"now a directory\n");

    // Each row alone, in the order a status listing gives them.
    for name in ["dir", "dir/y", "file", "file/x"] {
        assert!(matches!(
            stage(&fixture, &[name]),
            MutationOutcome::Applied { .. }
        ));
    }
    assert_eq!(fixture.text(&["ls-files"]), "dir/y\nfile");
    assert_eq!(
        fixture.text(&["status", "--porcelain", "--untracked-files=all"]),
        "D  dir\nA  dir/y\nA  file\nD  file/x"
    );

    assert!(matches!(
        unstage(&fixture, &["dir", "dir/y", "file", "file/x"]),
        MutationOutcome::Applied { .. }
    ));
    assert_eq!(index_entries(&fixture), committed);
    assert_eq!(
        fs::read(fixture.work().join("file")).unwrap(),
        b"now a file\n"
    );
}

#[test]
fn staging_leaves_entries_outside_a_sparse_checkout_alone() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("sparse.txt", b"one\n");
    fixture.write("dense.txt", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");
    fixture.git_in_work(&["update-index", "--skip-worktree", "sparse.txt"]);
    let sparse = fixture.text(&["ls-files", "--stage", "-t", "sparse.txt"]);
    fs::remove_file(fixture.work().join("sparse.txt")).expect("remove sparse file");
    fixture.write("dense.txt", b"two\n");

    assert!(matches!(
        stage(&fixture, &["sparse.txt", "dense.txt"]),
        MutationOutcome::Applied { .. }
    ));
    // Absent by design, not deleted.
    assert_eq!(
        fixture.text(&["ls-files", "--stage", "-t", "sparse.txt"]),
        sparse
    );
    assert_eq!(
        fixture.text(&["diff", "--cached", "--name-only"]),
        "dense.txt"
    );
}

/// `git reset` keeps skip-worktree on an entry and sets it on one restored
/// outside the sparse checkout. Losing it would make the next stage record
/// the absent file as a deletion.
#[test]
fn unstaging_keeps_entries_outside_a_sparse_checkout_skip_worktree() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("hidden.txt", b"one\n");
    fixture.write("in/kept.txt", b"one\n");
    fixture.write("out/removed.txt", b"one\n");
    fixture.commit_all("initial");
    fixture.write("hidden.txt", b"two\n");
    fixture.git_in_work(&["add", "hidden.txt"]);
    fixture.git_in_work(&["update-index", "--skip-worktree", "hidden.txt"]);
    assert!(matches!(
        unstage(&fixture, &["hidden.txt"]),
        MutationOutcome::Applied { .. }
    ));
    assert_eq!(
        fixture.text(&["ls-files", "-t", "hidden.txt"]),
        "S hidden.txt"
    );
    assert_eq!(fixture.text(&["diff", "--cached", "--name-only"]), "");

    fixture.git_in_work(&["update-index", "--no-skip-worktree", "hidden.txt"]);
    fixture.git_in_work(&["checkout", "--", "hidden.txt"]);
    fixture.git_in_work(&["sparse-checkout", "set", "in"]);
    fixture.git_in_work(&["rm", "--quiet", "--cached", "--sparse", "out/removed.txt"]);
    assert!(matches!(
        unstage(&fixture, &["out/removed.txt"]),
        MutationOutcome::Applied { .. }
    ));
    assert_eq!(
        fixture.text(&["ls-files", "-t", "out/removed.txt"]),
        "S out/removed.txt"
    );
    assert_eq!(fixture.porcelain(), "");

    // Staging keeps `git add`'s refusal of paths outside the checkout, and
    // its partial result.
    fixture.write("in/kept.txt", b"two\n");
    fixture.write("out/new.txt", b"new\n");
    assert!(matches!(
        stage(&fixture, &["in/kept.txt", "out/new.txt"]),
        MutationOutcome::OutcomeUnknown { .. }
    ));
    assert_eq!(
        fixture.text(&["diff", "--cached", "--name-only"]),
        "in/kept.txt"
    );
    assert_eq!(fixture.text(&["ls-files", "out/new.txt"]), "");
}

#[test]
fn staging_records_a_file_replaced_by_a_repository_and_refuses_a_ghost() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("dep", b"file\n");
    fixture.commit_all("initial");
    fs::remove_file(fixture.work().join("dep")).expect("remove file");
    let nested = fixture.work().join("dep");
    fs::create_dir(&nested).expect("nested directory");
    fixture.run(&nested, &["init", "-b", "main", "."]);
    fixture.run(
        &nested,
        &["commit", "--quiet", "--allow-empty", "-m", "nested"],
    );
    let commit = String::from_utf8(fixture.run(&nested, &["rev-parse", "HEAD"])).unwrap();

    assert!(matches!(
        stage(&fixture, &["dep"]),
        MutationOutcome::Applied { .. }
    ));
    assert_eq!(
        index_entries(&fixture),
        format!("H 160000 {} 0\tdep", commit.trim())
    );

    let before = index_entries(&fixture);
    let MutationOutcome::NotApplied {
        failure: MutationFailure::Rejected { reason },
    } = stage(&fixture, &["gone.txt"])
    else {
        panic!("a path that matches nothing must not be reported staged");
    };
    assert!(reason.starts_with("gone.txt:"), "{reason}");
    assert_eq!(index_entries(&fixture), before);
}

#[test]
fn staging_refuses_a_path_inside_a_submodule() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    let nested = fixture.work().join("deps/sub");
    fs::create_dir_all(&nested).expect("nested directory");
    fixture.run(&nested, &["init", "-b", "main", "."]);
    fixture.run(
        &nested,
        &["commit", "--quiet", "--allow-empty", "-m", "nested"],
    );
    fixture.commit_all("initial");
    let committed = index_entries(&fixture);
    fixture.write("deps/sub/inner.txt", b"inner\n");
    fixture.write("a.txt", b"two\n");

    let MutationOutcome::NotApplied {
        failure: MutationFailure::Rejected { reason },
    } = stage(&fixture, &["a.txt", "deps/sub/inner.txt"])
    else {
        panic!("a path inside a submodule must not be staged");
    };
    assert!(reason.contains("submodule 'deps/sub'"), "{reason}");
    assert_eq!(index_entries(&fixture), committed);
}

#[test]
fn staging_applies_attributes_resolves_conflicts_and_records_gitlinks() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write(".gitattributes", b"*.txt text\n");
    fixture.write("c.txt", b"base\n");
    fixture.write(".gitignore", b"*.log\n");
    fixture.write("tracked.log", b"one\n");
    fixture.git_in_work(&["add", "-A", "--force"]);
    fixture.commit("initial");
    fixture.git_in_work(&["checkout", "--quiet", "-b", "side"]);
    fixture.write("c.txt", b"theirs\n");
    fixture.commit_all("theirs");
    fixture.git_in_work(&["checkout", "--quiet", "main"]);
    fixture.write("c.txt", b"ours\n");
    fixture.commit_all("ours");
    fixture.run_failing(&fixture.work(), &["merge", "--no-edit", "side"]);
    fixture.write("c.txt", b"resolved\r\n");
    // An ignored file that is already tracked is staged like any other.
    fixture.write("tracked.log", b"two\n");
    fs::create_dir(fixture.work().join("nested")).expect("nested directory");
    fixture.run(&fixture.work().join("nested"), &["init", "-b", "main", "."]);
    fixture.run(
        &fixture.work().join("nested"),
        &["commit", "--quiet", "--allow-empty", "-m", "nested"],
    );
    let nested = fixture.run(&fixture.work().join("nested"), &["rev-parse", "HEAD"]);

    assert!(matches!(
        stage(&fixture, &["c.txt", "tracked.log", "nested"]),
        MutationOutcome::Applied { .. }
    ));
    assert_eq!(fixture.text(&["ls-files", "--unmerged"]), "");
    assert_eq!(
        fixture.git_in_work(&["cat-file", "blob", ":c.txt"]),
        b"resolved\n"
    );
    assert_eq!(
        fixture.git_in_work(&["cat-file", "blob", ":tracked.log"]),
        b"two\n"
    );
    let gitlink = fixture.text(&["ls-files", "--stage", "nested"]);
    assert_eq!(
        gitlink,
        format!(
            "160000 {} 0\tnested",
            String::from_utf8_lossy(&nested).trim()
        )
    );

    assert!(matches!(
        unstage(&fixture, &["nested"]),
        MutationOutcome::Applied { .. }
    ));
    assert_eq!(fixture.text(&["ls-files", "nested"]), "");
}

#[cfg(unix)]
#[test]
fn staging_and_unstaging_keep_newline_and_non_utf8_names_exact() {
    use std::os::unix::ffi::OsStrExt;
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("base.txt", b"base\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");
    let names = [
        b"line\nbreak".as_slice(),
        b"non-utf8-\xff",
        b"-leading space",
    ];
    for name in names {
        fs::write(fixture.work().join(OsStr::from_bytes(name)), b"new\n").expect("write");
    }
    let selection: Vec<_> = names
        .iter()
        .map(|name| PathSelection::new(RepoPath::from_bytes(name).expect("path")))
        .collect();
    let service = fixture.service();
    assert!(matches!(
        Index::new(&service)
            .stage(
                &StageRequest {
                    worktree: fixture.work(),
                    selection: selection.clone(),
                },
                &CancellationToken::new(),
            )
            .expect("stage"),
        MutationOutcome::Applied { .. }
    ));
    assert_eq!(
        fixture.git_in_work(&["diff", "--cached", "--name-only", "-z"]),
        b"-leading space\0line\nbreak\0non-utf8-\xff\0"
    );
    assert!(matches!(
        Index::new(&service)
            .unstage(
                &UnstageRequest {
                    worktree: fixture.work(),
                    selection,
                },
                &CancellationToken::new(),
            )
            .expect("unstage"),
        MutationOutcome::Applied { .. }
    ));
    assert_eq!(fixture.text(&["ls-files"]), "base.txt");
}

/// A hunk patch names its file in a header the service writes, so it lands
/// on exactly that index entry, however the name has to be spelled, and on
/// nothing in the working tree. One the index no longer matches is refused
/// whole.
#[cfg(unix)]
#[test]
fn an_index_patch_changes_only_its_own_index_entry() {
    use std::os::unix::ffi::OsStrExt;
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let names = [
        b"plain.txt".as_slice(),
        b"two words \"quoted\" back\\slash.txt",
        b"line\nbreak",
        b"non-utf8-\xff",
        b"-leading",
    ];
    for name in names {
        fs::write(fixture.work().join(OsStr::from_bytes(name)), b"one\ntwo\n").expect("write");
    }
    fixture.write("bystander.txt", b"one\ntwo\n");
    fixture.commit_all("initial");
    let service = fixture.service();
    let apply = |name: &[u8]| {
        Index::new(&service)
            .apply_index_patch(
                &IndexPatchRequest {
                    worktree: fixture.work(),
                    path: RepoPath::from_bytes(name).expect("path"),
                    index: "one\ntwo\n".into(),
                    hunks: "@@ -1,2 +1,2 @@\n one\n-two\n+2\n".into(),
                    worktree_text: None,
                },
                &CancellationToken::new(),
            )
            .expect("apply")
    };
    for name in names {
        assert!(
            matches!(apply(name), MutationOutcome::Applied { .. }),
            "{}",
            String::from_utf8_lossy(name)
        );
        let mut blob = b":".to_vec();
        blob.extend_from_slice(name);
        assert_eq!(
            fixture.git_in_work(&[
                OsStr::new("cat-file"),
                OsStr::new("blob"),
                OsStr::from_bytes(&blob)
            ]),
            b"one\n2\n"
        );
        assert_eq!(
            fs::read(fixture.work().join(OsStr::from_bytes(name))).expect("read"),
            b"one\ntwo\n"
        );
        // The index has moved past the comparison the hunk came from.
        assert!(matches!(apply(name), MutationOutcome::NotApplied { .. }));
    }
    assert_eq!(
        fixture
            .git_in_work(&["diff", "--cached", "--name-only", "-z"])
            .iter()
            .filter(|byte| **byte == 0)
            .count(),
        names.len()
    );
    assert_eq!(
        fixture.text(&["diff", "--cached", "--", "bystander.txt"]),
        ""
    );
}

/// Git leaves out line endings it converts itself, so a file it stores with LF
/// and has on disk with CRLF differs only where its words do. One that would
/// be stored with CRLF differs on every line, as `git diff` shows it.
#[test]
fn a_diff_leaves_out_line_endings_git_converts() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write(".gitattributes", b"attribute.txt text eol=crlf\n");
    for name in ["attribute.txt", "config.txt"] {
        fixture.write(name, b"one\ntwo\n");
    }
    fixture.commit_all("initial");
    let service = fixture.service();
    let compared = |name: &str, disk: &str| {
        fixture.write(name, disk.as_bytes());
        let request = DiffRequest {
            worktree: fixture.work(),
            basis: DiffBasis::IndexToWorktree,
            path: path(name),
            old_path: None,
        };
        let content = service.diff(&request, &CancellationToken::new());
        let DiffContent::Comparison { old, new, .. } = content.expect("diff") else {
            panic!("expected a comparison");
        };
        assert_eq!(text_side(&new), disk);
        text_side(&old).to_owned()
    };
    let (stored, converted) = ("one\ntwo\n", "one\r\ntwo\r\n");
    assert_eq!(compared("attribute.txt", "one\r\n2\r\n"), converted);
    assert_eq!(compared("attribute.txt", "one\n2\n"), stored);
    for (setting, old) in [("false", stored), ("true", converted), ("input", converted)] {
        fixture.git_in_work(&["config", "core.autocrlf", setting]);
        assert_eq!(compared("config.txt", "one\r\n2\r\n"), old, "{setting}");
    }
}

/// Staging a hunk records the working file's bytes. Where Git's clean
/// filters would record different ones, that is refused rather than
/// bypassing them.
#[test]
fn staging_a_hunk_of_a_converted_file_is_refused() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write(".gitattributes", b"converted.txt text eol=crlf\n");
    fixture.write("converted.txt", b"one\r\ntwo\r\n");
    fixture.write("plain.txt", b"one\ntwo\n");
    fixture.commit_all("initial");
    fixture.write("converted.txt", b"one\r\n2\r\n");
    fixture.write("plain.txt", b"one\n2\n");
    let service = fixture.service();
    let stage = |name: &str, hunks: &str| {
        let shown = fs::read_to_string(fixture.work().join(name)).expect("read");
        Index::new(&service)
            .apply_index_patch(
                &IndexPatchRequest {
                    worktree: fixture.work(),
                    path: path(name),
                    index: "one\ntwo\n".into(),
                    hunks: hunks.into(),
                    worktree_text: Some(shown),
                },
                &CancellationToken::new(),
            )
            .expect("apply")
    };
    let MutationOutcome::NotApplied {
        failure: MutationFailure::Rejected { reason },
    } = stage("converted.txt", "@@ -1,2 +1,2 @@\n one\r\n-two\r\n+2\r\n")
    else {
        panic!("a converted file's hunk must not be staged raw");
    };
    assert!(reason.contains("stage the whole file"), "{reason}");
    assert_eq!(
        fixture.git_in_work(&["cat-file", "blob", ":converted.txt"]),
        b"one\ntwo\n"
    );
    assert!(matches!(
        stage("plain.txt", "@@ -1,2 +1,2 @@\n one\n-two\n+2\n"),
        MutationOutcome::Applied { .. }
    ));
    assert!(matches!(
        stage("plain.txt", "not a hunk\n"),
        MutationOutcome::NotApplied {
            failure: MutationFailure::Rejected { .. }
        }
    ));
}

/// A hunk applies only to the exact index text it was cut from, and its
/// body can carry nothing but that file's hunks: a stale comparison or a
/// second file's section smuggled after the hunks changes no index entry.
#[test]
fn an_index_patch_applies_only_to_what_it_was_cut_from() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let shown = "1\n2\n3\n4\n5\n6\n7\n8\n9\n";
    fixture.write("numbers.txt", shown.as_bytes());
    fixture.write("bystander.txt", b"one\ntwo\n");
    fixture.commit_all("initial");
    let service = fixture.service();
    let apply = |name: &str, index: &str, hunks: &str| {
        let outcome = Index::new(&service)
            .apply_index_patch(
                &IndexPatchRequest {
                    worktree: fixture.work(),
                    path: path(name),
                    index: index.into(),
                    hunks: hunks.into(),
                    worktree_text: None,
                },
                &CancellationToken::new(),
            )
            .expect("apply");
        match outcome {
            MutationOutcome::NotApplied {
                failure: MutationFailure::Rejected { reason },
            } => Some(reason),
            MutationOutcome::Applied { .. } => None,
            other => panic!("{other:?}"),
        }
    };
    let second = "@@ -1,3 +1,3 @@\n 1\n-2\n+two\n 3\n";
    // Line 9 changed in the index after the comparison was read. `git apply`
    // alone would still place this hunk, since its context is untouched.
    fixture.write("numbers.txt", b"1\n2\n3\n4\n5\n6\n7\n8\nnine\n");
    fixture.git_in_work(&["add", "numbers.txt"]);
    let reason = apply("numbers.txt", shown, second).expect("a stale hunk is refused");
    assert!(reason.contains("changed in the index"), "{reason}");
    assert_eq!(
        fixture.text(&["show", ":numbers.txt"]),
        "1\n2\n3\n4\n5\n6\n7\n8\nnine"
    );

    let current = "1\n2\n3\n4\n5\n6\n7\n8\nnine\n";
    for smuggled in [
        format!(
            "{second}diff --git a/bystander.txt b/bystander.txt\n--- a/bystander.txt\n\
             +++ b/bystander.txt\n@@ -1,2 +1,2 @@\n one\n-two\n+2\n"
        ),
        format!("{second}+extra\n"),
        "@@ -1,3 +1,3 @@\n 1\n-2\n+two\n".into(),
        "@@ -1,1 +1,1 @@\n-1\n+one".into(),
        "@@ -1 +1 @@ \n-1\n+one\n\\ No newline\n-2\n".into(),
        String::new(),
    ] {
        assert!(
            apply("numbers.txt", current, &smuggled).is_some(),
            "accepted {smuggled:?}"
        );
    }
    assert_eq!(
        fixture.text(&["diff", "--cached", "--", "bystander.txt"]),
        ""
    );
    assert_eq!(fixture.text(&["show", ":numbers.txt"]), current.trim_end());

    // The same hunk against the current index applies, and only there.
    assert_eq!(apply("numbers.txt", current, second), None);
    assert_eq!(
        fixture.text(&["show", ":numbers.txt"]),
        "1\ntwo\n3\n4\n5\n6\n7\n8\nnine"
    );
    assert_eq!(
        fs::read_to_string(fixture.work().join("numbers.txt")).expect("read"),
        current
    );
}

#[test]
fn literal_pathspecs_stage_only_the_named_file() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("keep.txt", b"keep\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");

    fixture.write(":(top)magic.txt", b"magic\n");
    fixture.write(":colon.txt", b"colon\n");
    fixture.write("other.txt", b"other\n");

    let outcome = Index::new(&fixture.service())
        .stage(
            &StageRequest {
                worktree: fixture.work(),
                selection: vec![
                    PathSelection::new(path(":(top)magic.txt")),
                    PathSelection::new(path(":colon.txt")),
                ],
            },
            &CancellationToken::new(),
        )
        .expect("stage");

    assert!(matches!(outcome, MutationOutcome::Applied { .. }));
    // Without `--literal-pathspecs`, `:(top)` and `:` would be pathspec magic
    // and this would either fail or stage a different set of files.
    let staged = fixture.text(&["diff", "--cached", "--name-only"]);
    let mut staged: Vec<_> = staged.lines().collect();
    staged.sort_unstable();
    assert_eq!(staged, vec![":(top)magic.txt", ":colon.txt"]);
    assert_eq!(
        fixture.text(&["status", "--porcelain", "--", "other.txt"]),
        "?? other.txt"
    );
}

#[test]
fn a_commit_reports_the_object_id_and_message_it_created() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");

    let service = fixture.service();
    let empty = HistoryMutations::new(&service)
        .commit(
            &CommitRequest {
                worktree: fixture.work(),
                message: "nothing staged".into(),
            },
            &CancellationToken::new(),
        )
        .expect("commit attempt");
    assert!(
        matches!(empty, CommitOutcome::NotCreated { .. }),
        "an empty index must not produce a commit, got {empty:?}"
    );

    fixture.write("a.txt", b"one\ntwo\n");
    fixture.git_in_work(&["add", "a.txt"]);
    let before = fixture.head();
    let outcome = HistoryMutations::new(&service)
        .commit(
            &CommitRequest {
                worktree: fixture.work(),
                message: "subject line\n\nbody line\n".into(),
            },
            &CancellationToken::new(),
        )
        .expect("commit");

    let created = match outcome {
        CommitOutcome::Created { oid, warnings } => {
            assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
            oid
        }
        other => panic!("expected a created commit, got {other:?}"),
    };
    assert_ne!(created, before);
    assert_eq!(created, fixture.head());
    assert_eq!(
        fixture.text(&["log", "-1", "--format=%B"]),
        "subject line\n\nbody line"
    );
    assert_eq!(fixture.porcelain(), "");
}

/// A message typed into this application's own commit box was never shown in
/// an editor, so it contains no commentary for Git to strip — which is exactly
/// why Git's own default for `-F`/`--file` is `whitespace`. Under
/// `--cleanup=strip` every line beginning with `core.commentChar` is deleted
/// from the object, silently and permanently, and the outcome still reports a
/// created commit.
#[test]
fn a_commit_message_keeps_the_lines_the_user_typed() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");

    let service = fixture.service();
    fixture.write("a.txt", b"two\n");
    fixture.git_in_work(&["add", "-A"]);
    let outcome = HistoryMutations::new(&service)
        .commit(
            &CommitRequest {
                worktree: fixture.work(),
                message: "#42 fix the thing\n\nbody line\n".into(),
            },
            &CancellationToken::new(),
        )
        .expect("commit");
    assert!(
        matches!(outcome, CommitOutcome::Created { .. }),
        "got {outcome:?}"
    );
    assert_eq!(
        fixture.text(&["log", "-1", "--format=%s"]),
        "#42 fix the thing"
    );
    assert_eq!(fixture.text(&["log", "-1", "--format=%b"]), "body line");

    // A message that is nothing but comment lines used to leave Git with an
    // empty message and abort the commit.
    fixture.write("a.txt", b"three\n");
    fixture.git_in_work(&["add", "-A"]);
    let outcome = HistoryMutations::new(&service)
        .commit(
            &CommitRequest {
                worktree: fixture.work(),
                message: "#only a reference\n".into(),
            },
            &CancellationToken::new(),
        )
        .expect("commit");
    assert!(
        matches!(outcome, CommitOutcome::Created { .. }),
        "got {outcome:?}"
    );
    assert_eq!(
        fixture.text(&["log", "-1", "--format=%s"]),
        "#only a reference"
    );
    // Trailing whitespace is still cleaned, which is what `whitespace` means.
    assert_eq!(
        fixture.text(&["log", "-1", "--format=%B"]),
        "#only a reference"
    );
}

/// During a merge the index can legitimately equal HEAD's tree — every
/// conflict resolved in favour of ours — while `MERGE_HEAD` still exists and
/// the merge commit is still required. `git commit` creates it; refusing on
/// "nothing staged" refused an operation Git accepts, and left the user in a
/// merge this application offers no other way out of.
#[test]
fn a_merge_resolved_in_favour_of_ours_is_still_committed() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("f.txt", b"base\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("base");

    fixture.git_in_work(&["checkout", "--quiet", "-b", "side"]);
    fixture.write("f.txt", b"theirs\n");
    fixture.git_in_work(&["add", "-A"]);
    let theirs = fixture.commit("theirs");

    fixture.git_in_work(&["checkout", "--quiet", "main"]);
    fixture.write("f.txt", b"ours\n");
    fixture.git_in_work(&["add", "-A"]);
    let ours = fixture.commit("ours");

    // A conflict, resolved by keeping our side exactly as it was.
    fixture.run_failing(&fixture.work(), &["merge", "--no-edit", "side"]);
    assert!(fixture.work().join(".git/MERGE_HEAD").is_file());
    fixture.write("f.txt", b"ours\n");
    fixture.git_in_work(&["add", "f.txt"]);

    // Git's own two answers to "is there anything to commit": both say no.
    let snapshot = fixture.snapshot();
    assert!(
        snapshot.status.entries.is_empty(),
        "the resolution left the index equal to HEAD, so status has nothing to report: {:?}",
        snapshot.status.entries
    );
    assert_eq!(fixture.porcelain(), "");

    let outcome = HistoryMutations::new(&fixture.service())
        .commit(
            &CommitRequest {
                worktree: fixture.work(),
                message: "merge side into main\n".into(),
            },
            &CancellationToken::new(),
        )
        .expect("commit");
    let created = match outcome {
        CommitOutcome::Created { oid, warnings } => {
            assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
            oid
        }
        other => panic!("expected the merge commit, got {other:?}"),
    };

    assert_eq!(created, fixture.head());
    assert_eq!(
        fixture.text(&["log", "-1", "--format=%P"]),
        format!("{} {}", ours.as_str(), theirs.as_str()),
        "the commit must have both parents, or it is not a merge"
    );
    assert!(
        !fixture.work().join(".git/MERGE_HEAD").exists(),
        "the merge is concluded"
    );
    // And with the merge concluded, the same refusal applies again.
    let outcome = HistoryMutations::new(&fixture.service())
        .commit(
            &CommitRequest {
                worktree: fixture.work(),
                message: "nothing left".into(),
            },
            &CancellationToken::new(),
        )
        .expect("commit attempt");
    assert!(
        matches!(outcome, CommitOutcome::NotCreated { .. }),
        "got {outcome:?}"
    );
}

/// A ref name is an arbitrary byte string with no NUL and no LF in it, and
/// `git checkout -b` accepts one that no encoding decodes. Forcing the branch
/// label through a UTF-8 conversion that can fail discarded the entire
/// snapshot — every changed path, every count, every ref — because of a label.
#[cfg(unix)]
#[test]
fn a_branch_name_that_is_not_utf8_costs_nothing_but_its_own_label() {
    use std::os::unix::ffi::OsStrExt;

    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");

    let branch = OsStr::from_bytes(b"b\xffad");
    fixture.git_in_work(&[
        OsStr::new("checkout"),
        OsStr::new("--quiet"),
        OsStr::new("-b"),
        branch,
    ]);
    // Confirm the premise: this is really what Git stored, byte for byte.
    assert_eq!(
        fixture.git_in_work(&["symbolic-ref", "HEAD"]),
        b"refs/heads/b\xffad\n".to_vec()
    );

    fixture.write("a.txt", b"two\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.write("untracked.txt", b"work\n");

    let snapshot = fixture.snapshot();
    let expected = String::from_utf8_lossy(b"b\xffad").into_owned();
    assert_eq!(snapshot.status.branch(), Some(expected.as_str()));
    // Everything the snapshot exists to report survived the label.
    assert_eq!(snapshot.status.dirty.staged, 1);
    assert_eq!(snapshot.status.dirty.untracked, 1);
    entry(&snapshot, ChangeArea::Staged, "a.txt");
    entry(&snapshot, ChangeArea::Untracked, "untracked.txt");
    assert!(snapshot.files.paths.contains(&path("a.txt")));
    // `main` is still a ref this repository has, and `for-each-ref` emitted the
    // undecodable one in the same output.
    assert!(
        snapshot
            .local_refs
            .iter()
            .any(|record| record.name.as_str() == "refs/heads/main"),
        "refs were {:?}",
        snapshot
            .local_refs
            .iter()
            .map(|record| record.name.as_str())
            .collect::<Vec<_>>()
    );
    assert!(
        !snapshot.local_refs.iter().any(|record| record.head),
        "a ref name this cannot represent is left out rather than guessed at"
    );
}

/// Git splits a commit's recorded offset as `N / 100` hours plus `N % 100`
/// minutes with no range check, so these three shapes — all of which occur in
/// CVS- and Subversion-imported histories — are what it really reports. A
/// parser that required `<sign><4 digits>` with minutes below 60 discarded the
/// whole 200-commit page over one of them.
#[test]
fn a_commit_date_git_cannot_normalise_costs_only_its_own_row() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    let root = fixture.commit("initial");
    let tree = fixture.text(&["rev-parse", "HEAD^{tree}"]);

    // Written with `--literally` because these are exactly the objects Git
    // will not produce itself but will happily read back.
    let object = fixture.root.path().join("commit-object");
    let mut parent = root.as_str().to_owned();
    let mut written = Vec::new();
    for (offset, subject) in [
        ("+051800", "five digit offset"),
        ("+0060", "sixty minutes"),
        ("+garbage", "not a number"),
    ] {
        fs::write(
            &object,
            format!(
                "tree {tree}\n\
                 parent {parent}\n\
                 author Cagents Contract <contract@example.invalid> 1700000000 {offset}\n\
                 committer Cagents Contract <contract@example.invalid> 1700000000 +0000\n\
                 \n\
                 {subject}\n"
            ),
        )
        .expect("write commit object");
        let oid = String::from_utf8(fixture.git_in_work(&[
            OsStr::new("hash-object"),
            OsStr::new("-t"),
            OsStr::new("commit"),
            OsStr::new("-w"),
            OsStr::new("--literally"),
            object.as_os_str(),
        ]))
        .expect("UTF-8 object id");
        parent = oid.trim().to_owned();
        written.push(parent.clone());
    }
    fixture.git_in_work(&["update-ref", "refs/heads/imported", &parent]);

    let commits = fixture
        .service()
        .history(
            &HistoryRequest {
                worktree: fixture.work(),
                revision: HistoryRevision::Reference {
                    name: ValidatedRefName::parse("refs/heads/imported").unwrap(),
                },
                page: 0,
                path: None,
            },
            &CancellationToken::new(),
        )
        .expect("history");

    // Newest first: garbage, +0060, +051800, then the ordinary root commit.
    assert_eq!(commits.len(), 4);
    assert_eq!(commits[3].oid, root);
    assert_eq!(commits[3].author.offset_minutes, 0);

    assert_eq!(commits[0].subject, "not a number");
    assert_eq!(commits[0].oid.as_str(), written[2]);
    // Git prints no date at all for this one, so there is nothing to render.
    assert_eq!(
        fixture.text(&["log", "-1", "--format=%ad", "--date=raw", &written[2]]),
        ""
    );
    assert_eq!(commits[0].author.timestamp, 0);
    assert_eq!(commits[0].author.offset_minutes, 0);

    assert_eq!(commits[1].subject, "sixty minutes");
    assert_eq!(
        fixture.text(&["log", "-1", "--format=%ad", "--date=raw", &written[1]]),
        "1700000000 +0060"
    );
    assert_eq!(commits[1].author.timestamp, 1_700_000_000);
    assert_eq!(commits[1].author.offset_minutes, 60);

    assert_eq!(commits[2].subject, "five digit offset");
    // Git drops the leading zero, which is how a five-digit offset reaches the
    // parser in the first place.
    assert_eq!(
        fixture.text(&["log", "-1", "--format=%ad", "--date=raw", &written[0]]),
        "1700000000 +51800"
    );
    assert_eq!(commits[2].author.offset_minutes, 518 * 60);

    // Every committer half was ordinary, and none of them was disturbed.
    assert!(
        commits
            .iter()
            .all(|commit| commit.committer.timestamp == 1_700_000_000
                && commit.committer.offset_minutes == 0)
    );
}

/// The two ways `git restore --worktree` *refuses* a request — a pathspec that
/// matches nothing, a path that is unmerged — are both settled before it
/// writes anything, so both really have changed nothing at all and both exit 1.
/// Reporting them as "may have applied part of a multi-path change" asked
/// the user to reconcile a destructive operation that never happened.
///
/// This is a claim about a refusal and not about `restore` as a whole:
/// `a_restore_that_failed_inside_its_write_loop_never_says_nothing_happened`
/// covers the other side, where Git exits 255 having destroyed work.
#[test]
fn a_refused_restore_or_stage_changed_nothing() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    fixture.write("c.txt", b"one\n");
    fixture.write(".gitignore", b"ignored.txt\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");
    fixture.write("a.txt", b"edited\n");

    // Git's own behaviour, pinned: the restore fails and a.txt stays dirty.
    // The exit code is what separates this from a failure inside the write
    // loop, so it is part of the claim.
    let (code, stderr) = fixture.run_failing_status(
        &fixture.work(),
        &["restore", "--worktree", "--", "a.txt", "no-such-file.txt"],
    );
    assert_eq!(code, Some(1), "git's exit code changed: {stderr}");
    assert!(
        stderr.contains("did not match"),
        "git's reason changed: {stderr}"
    );
    assert_eq!(fixture.porcelain(), " M a.txt");

    let service = fixture.service();
    let outcome = Index::new(&service)
        .discard(
            &DiscardRequest {
                worktree: fixture.work(),
                tracked: vec![
                    PathSelection::new(path("a.txt")),
                    PathSelection::new(path("no-such-file.txt")),
                ],
                untracked: Vec::new(),
                confirmed: true,
            },
            &CancellationToken::new(),
        )
        .expect("discard");
    assert!(
        matches!(outcome, MutationOutcome::NotApplied { .. }),
        "a restore that changed nothing is not an unknown outcome: {outcome:?}"
    );
    assert_eq!(
        fixture.porcelain(),
        " M a.txt",
        "the file the user asked to keep an eye on is untouched"
    );

    // An unmerged path is refused for a different reason, with the same
    // all-or-nothing result.
    fixture.git_in_work(&["checkout", "--quiet", "-b", "side"]);
    fixture.git_in_work(&["checkout", "--quiet", "--", "a.txt"]);
    fixture.write("c.txt", b"theirs\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("theirs");
    fixture.git_in_work(&["checkout", "--quiet", "main"]);
    fixture.write("c.txt", b"ours\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("ours");
    fixture.run_failing(&fixture.work(), &["merge", "--no-edit", "side"]);
    let (code, stderr) =
        fixture.run_failing_status(&fixture.work(), &["restore", "--worktree", "--", "c.txt"]);
    assert_eq!(code, Some(1), "git's exit code changed: {stderr}");
    assert!(
        stderr.contains("unmerged"),
        "git's reason changed: {stderr}"
    );
    let outcome = Index::new(&service)
        .discard(
            &DiscardRequest {
                worktree: fixture.work(),
                tracked: vec![PathSelection::new(path("c.txt"))],
                untracked: Vec::new(),
                confirmed: true,
            },
            &CancellationToken::new(),
        )
        .expect("discard");
    assert!(
        matches!(outcome, MutationOutcome::NotApplied { .. }),
        "got {outcome:?}"
    );
    fixture.git_in_work(&["merge", "--abort"]);

    // `git add` refuses an untracked ignored file, as must staging one that
    // became ignored after status listed it; this refuses the whole request.
    fixture.write("ignored.txt", b"ignored\n");
    fixture.write("good.txt", b"good\n");
    let outcome = Index::new(&service)
        .stage(
            &StageRequest {
                worktree: fixture.work(),
                selection: vec![
                    PathSelection::new(path("good.txt")),
                    PathSelection::new(path("ignored.txt")),
                ],
            },
            &CancellationToken::new(),
        )
        .expect("stage");
    let MutationOutcome::NotApplied {
        failure: MutationFailure::Rejected { reason },
    } = outcome
    else {
        panic!("an ignored path refuses the stage: {outcome:?}");
    };
    assert!(reason.starts_with("ignored.txt:"), "{reason}");
    assert_eq!(fixture.text(&["diff", "--cached", "--name-only"]), "");
}

/// Git reports an untracked nested repository as its directory even under
/// `--untracked-files=all`, and a directory is the one thing a discard will
/// never unlink. Abandoning the loop at that refusal made the set of files
/// that survived depend on nothing but where the directory's name sorted, and
/// reported the result as an unknown outcome naming none of them.
#[test]
fn a_discard_attempts_every_path_and_names_what_it_refused() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");

    // Sorted either side of the directory, so the old loop deleted the first
    // and kept the last.
    fixture.write("000-before.txt", b"work that exists nowhere else\n");
    fixture.write("zzz-after.txt", b"more of the same\n");
    fs::create_dir(fixture.work().join("nested")).expect("nested directory");
    fixture.run(&fixture.work().join("nested"), &["init", "-b", "main", "."]);
    fixture.write("nested/inner.txt", b"inner\n");

    // The premise, in git's own words and git's own order.
    let listed = fixture.text(&["status", "--porcelain", "--untracked-files=all"]);
    assert_eq!(
        listed.lines().collect::<Vec<_>>(),
        vec!["?? 000-before.txt", "?? nested/", "?? zzz-after.txt"]
    );

    let outcome = Index::new(&fixture.service())
        .discard(
            &DiscardRequest {
                worktree: fixture.work(),
                tracked: Vec::new(),
                untracked: vec![
                    path("000-before.txt"),
                    path("nested"),
                    path("zzz-after.txt"),
                ],
                confirmed: true,
            },
            &CancellationToken::new(),
        )
        .expect("discard");

    match outcome {
        MutationOutcome::PartiallyApplied { paths, failures } => {
            assert_eq!(paths, vec![path("000-before.txt"), path("zzz-after.txt")]);
            match failures.as_slice() {
                [MutationFailure::Path { path: refused, .. }] => {
                    assert_eq!(*refused, path("nested"));
                }
                other => panic!("expected one per-path refusal, got {other:?}"),
            }
        }
        other => panic!("expected a partial application, got {other:?}"),
    }
    // The path that sorts after the refusal was attempted, which is the whole
    // point, and the nested repository was not touched.
    assert!(!fixture.work().join("000-before.txt").exists());
    assert!(!fixture.work().join("zzz-after.txt").exists());
    assert!(fixture.work().join("nested/inner.txt").is_file());
    assert!(fixture.work().join("nested/.git").exists());
}

/// `refs/remotes/<remote>/HEAD` is a symbolic ref: it is the remote's
/// default-branch pointer, not a branch. Stripping `refs/remotes/` and
/// splitting on the first `/` turned it into a remote branch literally named
/// `HEAD`, which every clone has and which silently duplicated the default
/// branch wherever remote branches are listed. A ref that classifies as
/// neither is skipped, because one unrecognised ref is not evidence about the
/// rest of the output.
#[test]
fn a_remote_head_pointer_is_not_a_branch_and_an_odd_ref_is_not_fatal() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");
    let origin = fixture.origin();
    let origin_url = origin.to_str().expect("UTF-8 path");
    fixture.git_in_work(&["remote", "add", "origin", origin_url]);
    fixture.git_in_work(&["push", "--quiet", "origin", "main"]);
    fixture.git_in_work(&["fetch", "--quiet", "origin"]);
    // Every clone has this; a repository with a manually added remote gets it
    // the moment anything asks the remote what its default branch is.
    fixture.git_in_work(&["remote", "set-head", "origin", "main"]);
    let head_target = fixture.text(&["symbolic-ref", "refs/remotes/origin/HEAD"]);
    assert_eq!(head_target, "refs/remotes/origin/main");
    // Legal, and some tools create it: a ref directly under refs/remotes/.
    let oid = fixture.text(&["rev-parse", "HEAD"]);
    fixture.git_in_work(&["update-ref", "refs/remotes/weird", &oid]);

    let snapshot = fixture.snapshot();

    assert_eq!(
        snapshot
            .remote_refs
            .iter()
            .map(|record| (record.remote.as_str(), record.branch.as_str()))
            .collect::<Vec<_>>(),
        vec![("origin", "main")],
        "the pointer and the unclassifiable ref are both absent from the branch list"
    );
    assert_eq!(
        snapshot.remote_head("origin").map(ValidatedRefName::as_str),
        Some("refs/remotes/origin/main"),
        "and the pointer is reported as what it is"
    );
    // The rest of the snapshot is intact, which the hard error destroyed.
    assert!(
        snapshot
            .local_refs
            .iter()
            .any(|record| record.name.as_str() == "refs/heads/main" && record.head)
    );
    assert_eq!(snapshot.remotes.len(), 1);
}

/// A blobless or partial clone whose promisor remote is unreachable answers
/// `<oid> missing` on the `--batch` stream. That is Git telling the truth
/// about the object, not Git malfunctioning, and it used to surface as a parse
/// error over the whole read.
///
/// This pins the bytes Git really emits; the unit test
/// `a_missing_object_is_reported_as_unavailable_not_as_malformed_output`
/// consumes exactly this string and asserts the side becomes `Unreadable`.
#[test]
fn git_answers_missing_for_an_object_this_repository_does_not_have() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");

    // A well-formed object id this repository has never seen, and a real blob
    // beside it so the stream's framing is exercised rather than just its
    // error path.
    let absent = Oid::parse("f".repeat(40)).expect("object id");
    let present = fixture.text(&["rev-parse", "HEAD:a.txt"]);

    let mut child = Command::new("git")
        .current_dir(fixture.work())
        .args(["cat-file", "--batch"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("git cat-file --batch");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(format!("{}\n{present}\n", absent.as_str()).as_bytes())
        .expect("write object ids");
    let output = child.wait_with_output().expect("cat-file output");
    assert!(output.status.success());

    assert_eq!(
        output.stdout,
        format!("{} missing\n{present} blob 4\none\n\n", absent.as_str()).into_bytes(),
        "the `missing` header, and the normal object after it, are what the \
         parser has to accept"
    );
}

/// `git add` and `git restore --worktree` match a pathspec against the index
/// and the working tree. The source half of a *staged* rename is in neither —
/// only HEAD still has that name — so sending both halves made `add` exit 128
/// having staged nothing and `restore` exit 1 having restored nothing.
/// `restore --staged` is the exception: it does want both halves, and unstage
/// keeps sending them.
#[test]
fn a_staged_rename_sends_each_operation_only_the_halves_it_can_match() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("sp ace.txt", b"rename me\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");
    fixture.git_in_work(&["mv", "sp ace.txt", "moved.txt"]);

    // Git's own behaviour with both halves, pinned in both orders.
    for arguments in [
        &["add", "-A", "--", "sp ace.txt", "moved.txt"],
        &["add", "-A", "--", "moved.txt", "sp ace.txt"],
    ] {
        let stderr = fixture.run_failing(&fixture.work(), arguments);
        assert!(
            stderr.contains("did not match"),
            "git's reason changed: {stderr}"
        );
    }
    let stderr = fixture.run_failing(
        &fixture.work(),
        &["restore", "--worktree", "--", "sp ace.txt", "moved.txt"],
    );
    assert!(
        stderr.contains("did not match"),
        "git's reason changed: {stderr}"
    );
    // Porcelain v1 quotes a path with a space in it; the service's own
    // pathspecs are byte-exact and never quoted.
    assert_eq!(fixture.porcelain(), "R  \"sp ace.txt\" -> moved.txt");

    let service = fixture.service();
    let snapshot = fixture.snapshot();
    let rename = entry(&snapshot, ChangeArea::Staged, "moved.txt");
    assert_eq!(rename.old_path.as_ref(), Some(&path("sp ace.txt")));
    let selection = vec![PathSelection::from_changed_path(rename)];

    // Staging an already-staged rename is a no-op that must still succeed.
    let outcome = Index::new(&service)
        .stage(
            &StageRequest {
                worktree: fixture.work(),
                selection: selection.clone(),
            },
            &CancellationToken::new(),
        )
        .expect("stage");
    assert_eq!(
        outcome,
        MutationOutcome::Applied {
            paths: vec![path("moved.txt")]
        },
        "only the half `add` can match is sent"
    );
    assert_eq!(fixture.porcelain(), "R  \"sp ace.txt\" -> moved.txt");

    // Discarding the worktree half likewise restores what it can.
    fixture.write("moved.txt", b"edited after the rename\n");
    let outcome = Index::new(&service)
        .discard(
            &DiscardRequest {
                worktree: fixture.work(),
                tracked: selection.clone(),
                untracked: Vec::new(),
                confirmed: true,
            },
            &CancellationToken::new(),
        )
        .expect("discard");
    assert_eq!(
        outcome,
        MutationOutcome::Applied {
            paths: vec![path("moved.txt")]
        }
    );
    assert_eq!(fixture.porcelain(), "R  \"sp ace.txt\" -> moved.txt");
    assert_eq!(
        fs::read(fixture.work().join("moved.txt")).expect("read"),
        b"rename me\n".to_vec()
    );

    // `restore --staged` wants both halves and correctly reverts both.
    let outcome = Index::new(&service)
        .unstage(
            &UnstageRequest {
                worktree: fixture.work(),
                selection,
            },
            &CancellationToken::new(),
        )
        .expect("unstage");
    assert_eq!(
        outcome,
        MutationOutcome::Applied {
            paths: vec![path("sp ace.txt"), path("moved.txt")]
        }
    );
    assert_eq!(fixture.porcelain(), " D \"sp ace.txt\"\n?? moved.txt");
}

#[test]
fn publishing_then_pushing_a_branch_updates_the_remote() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    let first = fixture.commit("initial");
    let origin = fixture.origin();
    fixture.git_in_work(&["remote", "add", "origin", origin.to_str().unwrap()]);

    let service = fixture.service();
    let branch = ValidatedBranchName::parse("main").unwrap();
    assert_eq!(
        service
            .upstream_push_target(&fixture.work(), &branch, &CancellationToken::new())
            .expect("upstream lookup"),
        None,
        "a branch without an upstream must not be given one by guesswork"
    );

    let publish = service
        .push(
            &PushRequest {
                worktree: fixture.work(),
                branch: branch.clone(),
                target: PushTarget::SetUpstream {
                    remote: "origin".into(),
                    remote_branch: ValidatedBranchName::parse("main").unwrap(),
                },
            },
            &CancellationToken::new(),
        )
        .expect("publish");
    assert_eq!(
        publish,
        PushOutcome::Pushed {
            remote: "origin".into(),
            remote_ref: RemoteSideRef::parse("refs/heads/main").unwrap(),
            oid: first.clone(),
            warnings: Vec::new(),
        }
    );
    assert_eq!(remote_oid(&fixture, "refs/heads/main"), first);

    // The upstream is now recorded, so a later push targets it explicitly.
    let target = service
        .upstream_push_target(&fixture.work(), &branch, &CancellationToken::new())
        .expect("upstream lookup")
        .expect("upstream exists");
    assert_eq!(
        target,
        PushTarget::Upstream {
            remote: "origin".into(),
            remote_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
        }
    );

    fixture.write("a.txt", b"one\ntwo\n");
    fixture.git_in_work(&["add", "-A"]);
    let second = fixture.commit("second");
    let outcome = service
        .push(
            &PushRequest {
                worktree: fixture.work(),
                branch,
                target,
            },
            &CancellationToken::new(),
        )
        .expect("second push");
    assert!(
        matches!(outcome, PushOutcome::Pushed { ref oid, .. } if *oid == second),
        "expected the second commit to be pushed, got {outcome:?}"
    );
    assert_eq!(remote_oid(&fixture, "refs/heads/main"), second);
}

#[test]
fn a_non_fast_forward_push_is_reported_as_not_pushed() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let published = publish_main(&fixture);

    // Advance the remote behind this worktree's back, exactly as another clone
    // would.
    let origin = fixture.origin();
    let tree = fixture.text(&["rev-parse", "HEAD^{tree}"]);
    let remote_commit = String::from_utf8(fixture.run(
        &origin,
        &[
            "commit-tree",
            &tree,
            "-p",
            published.as_str(),
            "-m",
            "remote side",
        ],
    ))
    .expect("UTF-8 commit id");
    let remote_commit = remote_commit.trim();
    fixture.run(&origin, &["update-ref", "refs/heads/main", remote_commit]);

    fixture.write("a.txt", b"local divergence\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("local divergence");

    let outcome = fixture
        .service()
        .push(
            &PushRequest {
                worktree: fixture.work(),
                branch: ValidatedBranchName::parse("main").unwrap(),
                target: PushTarget::Upstream {
                    remote: "origin".into(),
                    remote_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
                },
            },
            &CancellationToken::new(),
        )
        .expect("rejected push");

    match outcome {
        PushOutcome::NotPushed { failure } => {
            let evidence = failure.to_string();
            assert!(
                !evidence.is_empty(),
                "a rejection must carry the process evidence"
            );
        }
        other => panic!("expected a rejected push to be NotPushed, got {other:?}"),
    }
    // The remote is untouched, which is what `NotPushed` promises.
    assert_eq!(
        remote_oid(&fixture, "refs/heads/main").as_str(),
        remote_commit
    );
}

/// Git pushes to every push URL a remote configures, and each reports on its
/// own. One refusing the branch while another accepts it is not a push that
/// definitively did not happen: claiming so would hide that the branch is now
/// published somewhere.
#[test]
fn a_push_refused_by_only_some_destinations_is_not_reported_as_not_pushed() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let published = publish_main(&fixture);
    let destinations = ["first-push.git", "second-push.git"].map(|name| {
        let destination = fixture.root.path().join(name);
        fixture.run(
            fixture.root.path(),
            &[
                "clone",
                "--quiet",
                "--bare",
                fixture.origin().to_str().unwrap(),
                destination.to_str().unwrap(),
            ],
        );
        fixture.git_in_work(&[
            "config",
            "--add",
            "remote.origin.pushurl",
            destination.to_str().unwrap(),
        ]);
        destination
    });
    // Another clone has moved a destination's branch on, so a fast-forward
    // from this worktree is refused there.
    let diverge = |destination: &Path| {
        let tree = fixture.text(&["rev-parse", "HEAD^{tree}"]);
        let commit = String::from_utf8(fixture.run(
            destination,
            &[
                "commit-tree",
                &tree,
                "-p",
                published.as_str(),
                "-m",
                "elsewhere",
            ],
        ))
        .unwrap();
        fixture.run(
            destination,
            &["update-ref", "refs/heads/main", commit.trim()],
        );
        commit.trim().to_owned()
    };
    let main_at = |destination: &Path| {
        String::from_utf8(fixture.run(destination, &["rev-parse", "refs/heads/main"]))
            .unwrap()
            .trim()
            .to_owned()
    };
    let request = PushRequest {
        worktree: fixture.work(),
        branch: ValidatedBranchName::parse("main").unwrap(),
        target: PushTarget::Upstream {
            remote: "origin".into(),
            remote_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
        },
    };

    let first_tip = diverge(&destinations[0]);
    fixture.write("a.txt", b"local\n");
    let local = fixture.commit_all("local");
    let outcome = fixture
        .service()
        .push(&request, &CancellationToken::new())
        .expect("push");
    assert_eq!(main_at(&destinations[0]), first_tip);
    assert_eq!(main_at(&destinations[1]), local.as_str());
    assert!(
        matches!(outcome, PushOutcome::OutcomeUnknown { .. }),
        "the second destination took the branch: {outcome:?}"
    );

    // Refused by every destination, it is definitively not pushed.
    let second_tip = diverge(&destinations[1]);
    let outcome = fixture
        .service()
        .push(&request, &CancellationToken::new())
        .expect("push");
    assert!(
        matches!(outcome, PushOutcome::NotPushed { .. }),
        "{outcome:?}"
    );
    assert_eq!(main_at(&destinations[0]), first_tip);
    assert_eq!(main_at(&destinations[1]), second_tip);
}

#[test]
fn an_ambiguous_push_is_reconciled_against_the_remote() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    publish_main(&fixture);
    fixture.write("a.txt", b"one\ntwo\n");
    fixture.git_in_work(&["add", "-A"]);
    let second = fixture.commit("second");

    // This service really runs the push, then reports it as a launched
    // failure, so only reconciliation can establish what happened.
    let service = RepositoryService::new(
        &fixture.git,
        Arc::new(AmbiguousPushExecutor(SystemProcessExecutor)),
    );
    let outcome = service
        .push(
            &PushRequest {
                worktree: fixture.work(),
                branch: ValidatedBranchName::parse("main").unwrap(),
                target: PushTarget::Upstream {
                    remote: "origin".into(),
                    remote_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
                },
            },
            &CancellationToken::new(),
        )
        .expect("ambiguous push");

    assert_eq!(
        outcome,
        PushOutcome::Pushed {
            remote: "origin".into(),
            remote_ref: RemoteSideRef::parse("refs/heads/main").unwrap(),
            oid: second.clone(),
            warnings: Vec::new(),
        },
        "a push whose ref reached the remote must be reconciled as pushed"
    );
    assert_eq!(remote_oid(&fixture, "refs/heads/main"), second);

    // The same ambiguity with a remote that never received the commit stays
    // unknown rather than claiming success.
    fixture.write("a.txt", b"one\ntwo\nthree\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("third");
    let blocked = fixture.root.path().join("missing.git");
    fixture.git_in_work(&["remote", "add", "blocked", blocked.to_str().unwrap()]);
    let outcome = service
        .push(
            &PushRequest {
                worktree: fixture.work(),
                branch: ValidatedBranchName::parse("main").unwrap(),
                target: PushTarget::Upstream {
                    remote: "blocked".into(),
                    remote_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
                },
            },
            &CancellationToken::new(),
        )
        .expect("ambiguous push to a missing remote");
    assert!(
        matches!(outcome, PushOutcome::OutcomeUnknown { .. }),
        "expected an unknown outcome, got {outcome:?}"
    );
}

/// The remote-side half of a push refspec must name the branch the *remote*
/// keeps, never the remote-tracking ref this clone keeps for it.
///
/// `refs/heads/main:refs/remotes/origin/main` is a refspec Git accepts and
/// carries out: it creates a literal `refs/remotes/origin/main` inside the
/// remote repository, reports success in `--porcelain`, exits 0, and never
/// touches the branch. No outcome check can catch that, because the push
/// really did do what it was told — so the assertion has to be made in the
/// remote repository's own ref store, and again through the card's own
/// ahead/behind, which is the only place the user would ever have seen it.
#[test]
fn a_push_moves_the_remote_branch_and_invents_no_ref_in_the_remote() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let first = publish_main(&fixture);
    assert_eq!(remote_oid(&fixture, "refs/heads/main"), first);
    assert_eq!(bare_refs(&fixture), ["refs/heads/main"]);
    // `--set-upstream` has to have named the ref Git records as the upstream,
    // or the tracking configuration this whole path depends on never lands.
    assert_eq!(
        fixture.text(&["config", "--get", "branch.main.merge"]),
        "refs/heads/main"
    );

    // Exactly what the sidebar builds from a snapshot: the upstream as *this
    // clone* spells it, which is a `refs/remotes/...` ref and not a name the
    // remote has ever heard of.
    fixture.git_in_work(&["fetch", "--quiet", "origin"]);
    fixture.write("a.txt", b"one\ntwo\n");
    fixture.git_in_work(&["add", "-A"]);
    let second = fixture.commit("second");
    let outcome = fixture
        .service()
        .push(
            &PushRequest {
                worktree: fixture.work(),
                branch: ValidatedBranchName::parse("main").unwrap(),
                target: PushTarget::Upstream {
                    remote: "origin".into(),
                    remote_ref: ValidatedRefName::parse("refs/remotes/origin/main").unwrap(),
                },
            },
            &CancellationToken::new(),
        )
        .expect("push to the recorded upstream");

    assert_eq!(
        bare_refs(&fixture),
        ["refs/heads/main"],
        "a push must not create a remote-tracking ref inside the remote repository"
    );
    assert_eq!(remote_oid(&fixture, "refs/heads/main"), second);
    assert_eq!(
        outcome,
        PushOutcome::Pushed {
            remote: "origin".into(),
            remote_ref: RemoteSideRef::parse("refs/heads/main").unwrap(),
            oid: second.clone(),
            warnings: Vec::new(),
        },
        "the reported ref is the one the remote moved, not this clone's tracking copy"
    );

    // The card's own view of it: fetched, this branch is no longer ahead.
    fixture.git_in_work(&["fetch", "--quiet", "origin"]);
    assert_eq!(
        fixture.snapshot().status.tracking,
        TrackingState::Compared {
            upstream: "origin/main".into(),
            ahead: 0,
            behind: 0,
        }
    );

    // The panel captured this branch while it existed. External Git can move
    // away and delete it before the push worker reads the source.
    let stale = Fixture::new().expect("Git remains available after the success control");
    let published = publish_main(&stale);
    stale.git_in_work(&["checkout", "--quiet", "-b", "topic"]);
    stale.write("a.txt", b"selected topic history\n");
    stale.git_in_work(&["add", "a.txt"]);
    let selected = stale.commit("selected topic");
    stale.git_in_work(&["branch", "--set-upstream-to=origin/main", "topic"]);
    let branch = ValidatedBranchName::parse("topic").unwrap();
    let service = stale.service();
    let target = service
        .upstream_push_target(&stale.work(), &branch, &CancellationToken::new())
        .unwrap()
        .expect("the captured branch has a real configured upstream");
    let request = PushRequest {
        worktree: stale.work(),
        branch,
        target,
    };
    assert_eq!(
        stale.text(&["show-ref", "--verify", "--hash", "--", "refs/heads/topic"]),
        selected.as_str()
    );

    stale.git_in_work(&["checkout", "--quiet", "main"]);
    stale.write("a.txt", b"tag-only descendant of the remote\n");
    stale.git_in_work(&["add", "a.txt"]);
    let decoy = stale.commit("decoy tag history");
    assert_ne!(decoy, selected);
    assert_ne!(decoy, published);
    stale.git_in_work(&["update-ref", "refs/tags/refs/heads/topic", decoy.as_str()]);
    stale.git_in_work(&["branch", "-D", "topic"]);
    stale.write("a.txt", b"uncommitted local work\n");
    stale.write("draft.txt", b"untracked local draft\n");
    let origin = stale.origin();
    let remote_refs = stale.run(&origin, &["show-ref"]);
    let remote_head = stale.run(&origin, &["symbolic-ref", "HEAD"]);
    let remote_head_oid = stale.run(&origin, &["rev-parse", "HEAD"]);
    let local_refs = stale.git_in_work(&["show-ref"]);
    let local_status = stale.porcelain();

    let outcome = service
        .push(&request, &CancellationToken::new())
        .expect("a stale source is a definite push refusal");
    assert_eq!(
        stale.run(&origin, &["show-ref"]),
        remote_refs,
        "a stale branch must not push a similarly named tag: {outcome:?}"
    );
    assert_eq!(stale.run(&origin, &["symbolic-ref", "HEAD"]), remote_head);
    assert_eq!(stale.run(&origin, &["rev-parse", "HEAD"]), remote_head_oid);
    assert!(
        matches!(
            &outcome,
            PushOutcome::NotPushed {
                failure: MutationFailure::Rejected { reason }
            } if reason.contains("refs/heads/topic") && reason.contains("does not exist")
        ),
        "{outcome:?}"
    );
    assert_eq!(stale.git_in_work(&["show-ref"]), local_refs);
    assert_eq!(stale.text(&["symbolic-ref", "HEAD"]), "refs/heads/main");
    assert_eq!(stale.head(), decoy);
    assert_eq!(stale.porcelain(), local_status);
    assert_eq!(
        fs::read(stale.work().join("a.txt")).unwrap(),
        b"uncommitted local work\n"
    );
    assert_eq!(
        fs::read(stale.work().join("draft.txt")).unwrap(),
        b"untracked local draft\n"
    );
    assert_eq!(
        stale.text(&[
            "show-ref",
            "--verify",
            "--hash",
            "--",
            "refs/tags/refs/heads/topic"
        ]),
        decoy.as_str()
    );
}

/// A branch published under a different name follows the *upstream's* branch
/// name on every later push, not the local one.
///
/// An upstream of `refs/remotes/origin/published` for a local `work` is what a
/// rename on either side leaves behind, and it is the case that makes deriving
/// the destination from the local branch name — the other tempting shortcut —
/// silently push to the wrong branch instead of to no branch at all.
#[test]
fn a_push_follows_the_upstream_branch_name_rather_than_the_local_one() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    publish_main(&fixture);
    fixture.git_in_work(&["checkout", "--quiet", "-b", "work"]);
    fixture.write("b.txt", b"feature\n");
    fixture.git_in_work(&["add", "-A"]);
    let first = fixture.commit("feature");

    let service = fixture.service();
    let branch = ValidatedBranchName::parse("work").unwrap();
    let publish = service
        .push(
            &PushRequest {
                worktree: fixture.work(),
                branch: branch.clone(),
                target: PushTarget::SetUpstream {
                    remote: "origin".into(),
                    remote_branch: ValidatedBranchName::parse("published").unwrap(),
                },
            },
            &CancellationToken::new(),
        )
        .expect("publish under another name");
    assert_eq!(
        publish,
        PushOutcome::Pushed {
            remote: "origin".into(),
            remote_ref: RemoteSideRef::parse("refs/heads/published").unwrap(),
            oid: first.clone(),
            warnings: Vec::new(),
        }
    );
    assert_eq!(remote_oid(&fixture, "refs/heads/published"), first);
    assert_eq!(
        fixture.text(&["config", "--get", "branch.work.merge"]),
        "refs/heads/published",
        "the tracking configuration must name the remote's branch"
    );

    // The service's own reading of that configuration, and the sidebar's
    // spelling of the same upstream, must reach the same branch on the wire.
    assert_eq!(
        service
            .upstream_push_target(&fixture.work(), &branch, &CancellationToken::new())
            .expect("upstream lookup")
            .expect("upstream exists"),
        PushTarget::Upstream {
            remote: "origin".into(),
            remote_ref: ValidatedRefName::parse("refs/heads/published").unwrap(),
        }
    );
    fixture.git_in_work(&["fetch", "--quiet", "origin"]);
    fixture.write("b.txt", b"feature\nmore\n");
    fixture.git_in_work(&["add", "-A"]);
    let second = fixture.commit("more");
    let outcome = service
        .push(
            &PushRequest {
                worktree: fixture.work(),
                branch,
                target: PushTarget::Upstream {
                    remote: "origin".into(),
                    remote_ref: ValidatedRefName::parse("refs/remotes/origin/published").unwrap(),
                },
            },
            &CancellationToken::new(),
        )
        .expect("push to the differently named upstream");
    assert_eq!(
        bare_refs(&fixture),
        ["refs/heads/main", "refs/heads/published"],
        "neither the local branch name nor a tracking ref may appear in the remote"
    );
    assert_eq!(remote_oid(&fixture, "refs/heads/published"), second);
    assert_eq!(
        outcome,
        PushOutcome::Pushed {
            remote: "origin".into(),
            remote_ref: RemoteSideRef::parse("refs/heads/published").unwrap(),
            oid: second.clone(),
            warnings: Vec::new(),
        }
    );

    fixture.git_in_work(&["fetch", "--quiet", "origin"]);
    assert_eq!(
        fixture.snapshot().status.tracking,
        TrackingState::Compared {
            upstream: "origin/published".into(),
            ahead: 0,
            behind: 0,
        }
    );
}

#[test]
fn snapshot_reports_remotes_and_reference_names_in_full() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    publish_main(&fixture);
    fixture.git_in_work(&["fetch", "--quiet", "origin"]);

    let snapshot = fixture.snapshot();
    assert_eq!(snapshot.remotes.len(), 1);
    assert_eq!(snapshot.remotes[0].name, "origin");
    assert_eq!(
        snapshot.remotes[0].fetch_url.as_deref(),
        fixture.origin().to_str()
    );
    let main = snapshot
        .local_refs
        .iter()
        .find(|reference| reference.name.as_str() == "refs/heads/main")
        .expect("local main ref");
    assert!(main.head);
    assert_eq!(
        main.upstream.as_ref().map(ValidatedRefName::as_str),
        Some("refs/remotes/origin/main")
    );
    assert!(
        snapshot
            .remote_refs
            .iter()
            .any(|reference| reference.remote == "origin" && reference.branch == "main")
    );
}

/// Commits one file, adds the local bare remote, and publishes `main`.
fn publish_main(fixture: &Fixture) -> Oid {
    fixture.write("a.txt", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    let first = fixture.commit("initial");
    let origin = fixture.origin();
    fixture.git_in_work(&["remote", "add", "origin", origin.to_str().unwrap()]);
    let outcome = fixture
        .service()
        .push(
            &PushRequest {
                worktree: fixture.work(),
                branch: ValidatedBranchName::parse("main").unwrap(),
                target: PushTarget::SetUpstream {
                    remote: "origin".into(),
                    remote_branch: ValidatedBranchName::parse("main").unwrap(),
                },
            },
            &CancellationToken::new(),
        )
        .expect("publish");
    assert!(
        matches!(outcome, PushOutcome::Pushed { .. }),
        "publishing must succeed, got {outcome:?}"
    );
    first
}

fn remote_oid(fixture: &Fixture, reference: &str) -> Oid {
    let output = fixture.run(&fixture.origin(), &["rev-parse", reference]);
    Oid::parse(String::from_utf8(output).expect("UTF-8 object id").trim()).expect("object id")
}

/// Every ref the bare remote holds, in `for-each-ref`'s own sorted order.
///
/// A push is only verified by what the remote repository ended up with: a
/// refspec that names the wrong destination still exits 0, so the absence of
/// the ref it would have created is the assertion that discriminates.
fn bare_refs(fixture: &Fixture) -> Vec<String> {
    let output = fixture.run(&fixture.origin(), &["for-each-ref", "--format=%(refname)"]);
    String::from_utf8(output)
        .expect("UTF-8 ref names")
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Pathspec magic, whitespace, newlines and leading dashes remain literal
/// paths in the NUL-delimited stdin protocol rather than becoming arguments.
#[test]
fn staging_command_keeps_literal_paths_in_nul_delimited_stdin() {
    let service: RepositoryService<IsolatedExecutor> =
        RepositoryService::new("git", Arc::new(IsolatedExecutor(SystemProcessExecutor)));
    let command = service
        .stage_command(
            Path::new("/repo"),
            &[
                path(":(top)magic.txt"),
                path("space name.txt"),
                path("line\nbreak.txt"),
                path("-leading.txt"),
            ],
        )
        .expect("stage command");
    assert_eq!(command.arguments.last(), Some(&OsString::from("--stdin")));
    assert_eq!(
        command.stdin.as_deref(),
        Some(b":(top)magic.txt\0space name.txt\0line\nbreak.txt\0-leading.txt\0".as_slice())
    );
}

/// A project remembers its Git common directory, so reopening one hands
/// `<root>/.git` straight back to discovery. Real `git` refuses
/// `rev-parse --show-toplevel` there — "this operation must be run in a work
/// tree", exit 128 — which failed one Git call on every single repository load
/// and left the reopened card rooted at `.git` and titled `.git`.
#[test]
fn a_git_directory_selected_as_the_repository_resolves_to_the_work_tree() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("src/main.rs", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");

    let git_directory = fixture.work().join(".git");
    let service = fixture.service();
    let cancellation = CancellationToken::new();

    // The premise, from real `git` rather than from memory: the work-tree
    // query is invalid inside a Git directory, so discovery must not issue it
    // there.
    let refused = IsolatedExecutor(SystemProcessExecutor)
        .execute(
            &service.worktree_root_command(&git_directory),
            &cancellation,
        )
        .expect("git runs");
    assert!(
        !refused.success,
        "git accepted --show-toplevel inside a Git directory"
    );
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("work tree"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );

    // Discovery from the same path nevertheless completes, and roots the
    // repository at the work tree rather than inside `.git`.
    let repository = service
        .discover(&git_directory, &cancellation)
        .expect("discovery from a Git directory");
    assert!(!repository.is_bare);
    let resolved = repository.worktree_root.expect("a resolved work tree");
    assert_ne!(resolved, git_directory);
    let named_from_inside =
        fixture.text(&["rev-parse", "--path-format=absolute", "--show-toplevel"]);
    assert_eq!(
        canonical(&resolved),
        canonical(Path::new(&named_from_inside)),
        "the root must be the one Git names from inside the work tree"
    );

    // A linked work tree's Git directory is `<common>/worktrees/<id>`, which
    // no path arithmetic can turn back into its work tree, so it is resolved
    // by asking each candidate for its own Git directory.
    let linked = fixture.root.path().join("linked");
    fixture.git_in_work(&[
        "worktree",
        "add",
        "-b",
        "linked",
        linked.to_str().expect("UTF-8 fixture path"),
    ]);
    let linked_git_directory = PathBuf::from(
        String::from_utf8(fixture.run(
            &linked,
            &["rev-parse", "--path-format=absolute", "--git-dir"],
        ))
        .expect("UTF-8 git output")
        .trim_end(),
    );
    let linked_repository = service
        .discover(&linked_git_directory, &cancellation)
        .expect("discovery from a linked work tree's Git directory");
    let linked_root = linked_repository
        .worktree_root
        .expect("a resolved work tree");
    assert_eq!(
        canonical(&linked_root),
        canonical(&linked),
        "a linked work tree's Git directory must resolve to that work tree"
    );
}

/// The shared workspace model keys a project by its repository, and the CLI and
/// a window derive that key independently: the CLI asks `git` directly, because
/// the shipped `cagents` binary has no Git library, while a window takes the
/// common directory discovery resolved. They must produce the same string.
///
/// They did not. The CLI asked `--show-toplevel` and got the work tree, while a
/// project stores its common directory, so a channel the CLI created was keyed
/// on `/repo` while every window's project was keyed on `/repo/.git`. No window
/// could find an owner for it, and the channel - the whole feature - never
/// appeared. This holds the two derivations to each other instead.
#[test]
fn the_cli_and_a_window_derive_one_repository_key_for_one_checkout() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("src/main.rs", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");
    fixture.write("nested/deeper/file.txt", b"two\n");
    let linked = fixture.root.path().join("linked");
    fixture.git_in_work(&[
        "worktree",
        "add",
        "-b",
        "linked",
        linked.to_str().expect("UTF-8 fixture path"),
    ]);

    let service = fixture.service();
    let cancellation = CancellationToken::new();
    // What a window stores for a project it opened, which is what it publishes
    // as `ModelEdit::OpenProject` and compares an adopted channel against.
    let published = canonical(
        &service
            .discover(&fixture.work(), &cancellation)
            .expect("discovery")
            .common_dir,
    );

    // Every place a user can be standing when they run the CLI, and every place
    // a window can be opened from. The key is the repository, not the
    // directory, so all of them have to agree - including a linked worktree,
    // whose own Git directory is `<common>/worktrees/<name>` and would have
    // keyed one project once per worktree.
    for from in [
        fixture.work(),
        fixture.work().join("nested/deeper"),
        fixture.work().join(".git"),
        linked.clone(),
    ] {
        let key = cagents::control::repository_key(&from)
            .unwrap_or_else(|error| panic!("the CLI keys {}: {error}", from.display()));
        assert_eq!(
            canonical(&key),
            published,
            "the CLI key from {} must be the key a window publishes",
            from.display()
        );
        // The window's half of the same claim. `cagents project open` in a
        // linked worktree and a window opened on the main checkout are the two
        // sides of the sidebar this shares, and a project each of them opened
        // has to be one row: discovery from anywhere in the checkout resolves
        // the same common directory the CLI derives.
        let discovered = canonical(
            &service
                .discover(&from, &cancellation)
                .unwrap_or_else(|error| panic!("a window opens {}: {error}", from.display()))
                .common_dir,
        );
        assert_eq!(
            discovered,
            published,
            "a window opened from {} must key the same project",
            from.display()
        );
    }

    // And the name the CLI supplies for that key has to be the checkout, not
    // the key's own last component, which is `.git` and names nothing.
    assert_eq!(
        cagents::workspace_model::repository_display_name(&published, None),
        fixture
            .work()
            .file_name()
            .expect("the fixture checkout is named")
            .to_string_lossy(),
    );
}

/// `git ls-files -o` lists *others*, i.e. untracked files, so counting the
/// combined listing claimed one extra tracked file for every untracked one:
/// the overview read "6 files tracked" where `git ls-files` returned five.
#[test]
fn the_tracked_file_count_agrees_with_git_ls_files() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("src/main.rs", b"one\n");
    fixture.write("Cargo.toml", b"[package]\n");
    fixture.write("keep.txt", b"keep\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");
    fixture.write("untracked-one.txt", b"one\n");
    fixture.write("nested/untracked-two.txt", b"two\n");

    let snapshot = fixture.snapshot();
    let tracked = fixture.text(&["ls-files"]).lines().count();
    let committed = fixture
        .text(&["ls-tree", "-r", "--name-only", "HEAD"])
        .lines()
        .count();

    assert_eq!(tracked, 3);
    assert_eq!(committed, 3, "the index and HEAD must agree here");
    assert_eq!(snapshot.files.tracked_count, tracked);
    // The combined listing is still what the file tree consumes, untracked
    // files included.
    assert_eq!(snapshot.files.paths.len(), tracked + 2);
    assert!(snapshot.files.paths.contains(&path("untracked-one.txt")));
    assert!(
        snapshot
            .files
            .paths
            .contains(&path("nested/untracked-two.txt"))
    );

    // One more untracked file moves the untracked total and leaves the tracked
    // count alone. Both moving together is exactly what was reported.
    fixture.write("untracked-three.txt", b"three\n");
    let after = fixture.snapshot();
    assert_eq!(after.files.tracked_count, tracked);
    assert_eq!(after.files.paths.len(), snapshot.files.paths.len() + 1);
}

/// `git status` rewrites `.git/index` when it finds the stat cache stale, and
/// `git diff` against the working tree rewrites it whatever the optional-lock
/// setting says. A filesystem watcher sees that write as a change to the
/// repository and asks for another state read, which reads again: the
/// application spawned Git processes by the hundred while sitting idle. A
/// read-only snapshot must therefore leave the index byte-for-byte alone.
#[test]
fn reading_a_snapshot_never_rewrites_the_index() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    const FILES: [&str; 3] = ["a.txt", "b.txt", "c.txt"];
    for name in FILES {
        fixture.write(name, b"content\n");
    }
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");

    // Settle the index first, then dirty the stat cache in a strictly later
    // second: Git treats an entry whose mtime falls inside the index's own
    // second as racily clean and declines to cache it, so the refresh this
    // test is about only happens once the timestamps are unambiguous. This is
    // the ordinary state of a worktree a build or a checkout has just touched.
    let _ = fixture.snapshot();
    thread::sleep(Duration::from_millis(1100));
    for name in FILES {
        let path = fixture.work().join(name);
        let contents = fs::read(&path).expect("read fixture file");
        fs::write(&path, contents).expect("rewrite fixture file with the same content");
    }

    let index = fixture.work().join(".git").join("index");
    let before = fs::read(&index).expect("read index");
    let snapshot = fixture.snapshot();

    // Nothing changed, so nothing may be reported changed either.
    assert!(
        snapshot.status.entries.is_empty(),
        "{:?}",
        snapshot.status.entries
    );
    assert_eq!(
        fs::read(&index).expect("read index"),
        before,
        "a read rewrote .git/index, which the filesystem watcher sees as a change"
    );
}

/// `git restore --worktree` resolves every pathspec before it writes anything,
/// but its checkout loop then walks the index ORing each entry's error into
/// one return value — so a failure raised *inside* the loop leaves the entries
/// it had already reached overwritten. An unwritable parent directory does
/// exactly that: exit 255, the other path's uncommitted work destroyed, in
/// either pathspec order. Classifying every non-zero `restore` as
/// "nothing was discarded" showed the user a red failure notice while the work
/// that notice promised was safe no longer existed.
#[cfg(unix)]
#[test]
fn a_restore_that_failed_inside_its_write_loop_never_says_nothing_happened() {
    use std::os::unix::fs::PermissionsExt;

    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("aaa/f", b"committed\n");
    fixture.write("zzz/f", b"committed\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");
    fixture.write("aaa/f", b"work that exists nowhere else\n");
    fixture.write("zzz/f", b"work that exists nowhere else\n");

    let blocked = fixture.work().join("aaa");
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o500)).expect("drop the write bit");
    // Root ignores a directory's write bit, so on that account the premise
    // this rests on does not hold and there is nothing here to observe.
    if fs::write(blocked.join("probe"), b"").is_ok() {
        fs::remove_file(blocked.join("probe")).expect("remove the probe");
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).expect("restore the mode");
        eprintln!("skipping: this user writes into a directory with no write bit");
        return;
    }

    // Git's own behaviour, pinned, in the order that puts the failing path
    // first: a mid-write failure is 255 and not the refusals' 1, and it takes
    // the other path's uncommitted work with it.
    let (code, stderr) = fixture.run_failing_status(
        &fixture.work(),
        &["restore", "--worktree", "--", "aaa/f", "zzz/f"],
    );
    assert_eq!(code, Some(255), "git's exit code changed: {stderr}");
    assert!(
        stderr.contains("unable to unlink old"),
        "git's reason changed: {stderr}"
    );
    assert_eq!(
        fs::read(fixture.work().join("zzz/f")).expect("read zzz/f"),
        b"committed\n",
        "the premise: git destroyed the path it did not fail on"
    );

    // And the same through the service, with the pathspecs the other way
    // round, because the loop follows index order and not the request's.
    fixture.write("zzz/f", b"work that exists nowhere else\n");
    let outcome = Index::new(&fixture.service())
        .discard(
            &DiscardRequest {
                worktree: fixture.work(),
                tracked: vec![
                    PathSelection::new(path("zzz/f")),
                    PathSelection::new(path("aaa/f")),
                ],
                untracked: Vec::new(),
                confirmed: true,
            },
            &CancellationToken::new(),
        )
        .expect("discard");
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).expect("restore the mode");

    assert_eq!(
        fs::read(fixture.work().join("zzz/f")).expect("read zzz/f"),
        b"committed\n",
        "the premise again: this discard really did destroy zzz/f"
    );
    assert!(
        matches!(outcome, MutationOutcome::OutcomeUnknown { .. }),
        "work was destroyed, so this may not be reported as a change that did not happen: {outcome:?}"
    );
}

/// `git restore --staged` and `git rm --cached` build the whole index in core
/// and write it once, after the last pathspec, so a refusal leaves every other
/// path exactly as staged as it was — the opposite of `git add`. Classifying
/// an unstage as incremental sent the user to reconcile an index Git never
/// wrote.
#[test]
fn a_refused_unstage_wrote_no_part_of_the_index() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    fixture.write("b.txt", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");
    fixture.write("a.txt", b"two\n");
    fixture.write("b.txt", b"two\n");
    fixture.git_in_work(&["add", "-A"]);

    // Git's own behaviour, pinned: exit 1, and a.txt is still staged.
    let (code, stderr) = fixture.run_failing_status(
        &fixture.work(),
        &["restore", "--staged", "--", "a.txt", "no-such-file.txt"],
    );
    assert_eq!(code, Some(1), "git's exit code changed: {stderr}");
    assert!(
        stderr.contains("did not match"),
        "git's reason changed: {stderr}"
    );
    assert_eq!(
        fixture.text(&["diff", "--cached", "--name-only"]),
        "a.txt\nb.txt",
        "the premise: the index was not written at all"
    );

    let outcome = Index::new(&fixture.service())
        .unstage(
            &UnstageRequest {
                worktree: fixture.work(),
                selection: vec![
                    PathSelection::new(path("a.txt")),
                    PathSelection::new(path("no-such-file.txt")),
                ],
            },
            &CancellationToken::new(),
        )
        .expect("unstage");
    assert!(
        matches!(outcome, MutationOutcome::NotApplied { .. }),
        "an unstage that wrote no index is not an unknown outcome: {outcome:?}"
    );
    assert_eq!(
        fixture.text(&["diff", "--cached", "--name-only"]),
        "a.txt\nb.txt",
        "and nothing was unstaged, which is why there is nothing to reconcile"
    );
}

/// `prepare-commit-msg` runs for `git commit --file=-`, and prepending is what
/// it is for: a hook putting a ticket key in front of the subject is ordinary
/// furniture in a corporate repository. Requiring the stored message to start
/// with the one this call sent made every commit in such a repository fail —
/// git exited 0, HEAD moved, the commit was real, and the user was told "git
/// reported success but HEAD names a commit this did not write".
#[cfg(unix)]
#[test]
fn a_hook_that_prepends_to_the_message_does_not_fail_the_users_own_commit() {
    use std::os::unix::fs::PermissionsExt;

    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    let first = fixture.commit("initial");

    let hooks = fixture.work().join(".git").join("hooks");
    fs::create_dir_all(&hooks).expect("hooks directory");
    let hook = hooks.join("prepare-commit-msg");
    fs::write(
        &hook,
        b"#!/bin/sh\n{ printf 'PROJ-123: '; cat \"$1\"; } > \"$1.prefixed\"\nmv \"$1.prefixed\" \"$1\"\n",
    )
    .expect("write the hook");
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("make the hook runnable");

    fixture.write("a.txt", b"two\n");
    fixture.git_in_work(&["add", "-A"]);
    let outcome = HistoryMutations::new(&fixture.service())
        .commit(
            &CommitRequest {
                worktree: fixture.work(),
                message: "subject line\n\nbody\n".into(),
            },
            &CancellationToken::new(),
        )
        .expect("commit");

    // The premise: the hook really did rewrite the message Git stored, so the
    // sent message is not a prefix of it.
    assert_eq!(
        fixture.text(&["log", "-1", "--format=%B"]),
        "PROJ-123: subject line\n\nbody"
    );
    let head = fixture.head();
    assert_ne!(head, first, "the commit is real and HEAD moved to it");
    match outcome {
        CommitOutcome::Created { oid, warnings } => {
            assert_eq!(oid, head);
            assert!(warnings.is_empty(), "nothing failed: {warnings:?}");
        }
        other => panic!("the user's own commit was reported as {other:?}"),
    }
}

/// A ref name is bytes, and `git worktree list --porcelain -z` emits an
/// undecodable branch verbatim. Requiring that label to decode failed the
/// entire worktree listing over one worktree's label — and a project load
/// propagates that failure, so the project never opened at all.
#[cfg(unix)]
#[test]
fn a_worktree_on_a_branch_that_is_not_utf8_still_lists_every_worktree() {
    use std::os::unix::ffi::OsStrExt;

    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");

    let side = fixture.root.path().join("side");
    fixture.git_in_work(&[
        OsStr::new("worktree"),
        OsStr::new("add"),
        OsStr::new("--quiet"),
        OsStr::new("-b"),
        OsStr::from_bytes(b"b\xffad"),
        side.as_os_str(),
    ]);
    // The premise: this is what Git puts in the porcelain listing, byte for
    // byte, with no substitution of its own.
    let listing = fixture.git_in_work(&["worktree", "list", "--porcelain", "-z"]);
    assert!(
        listing
            .windows(15)
            .any(|window| window == b"refs/heads/b\xffad"),
        "git no longer emits the raw bytes: {}",
        String::from_utf8_lossy(&listing)
    );

    let worktrees = fixture
        .service()
        .list_worktrees(&fixture.work(), &CancellationToken::new())
        .expect("a branch label is not a broken worktree list");
    assert_eq!(worktrees.len(), 2);
    let lossy = String::from_utf8_lossy(b"refs/heads/b\xffad").into_owned();
    let degraded = worktrees
        .iter()
        .find(|record| record.branch.as_deref() == Some(lossy.as_str()))
        .unwrap_or_else(|| panic!("no worktree carried the lossy label: {worktrees:?}"));
    assert_eq!(degraded.path.file_name(), Some(OsStr::new("side")));
    // The worktree that merely shares the listing is untouched, which is the
    // whole point of degrading a label instead of failing a read.
    assert!(
        worktrees
            .iter()
            .any(|record| record.branch.as_deref() == Some("refs/heads/main")
                && record.head_oid.is_some()),
        "{worktrees:?}"
    );
}

/// The branch label a lossy conversion produces is display data, and what
/// stops it from *acting* is not the name validator: `ValidatedBranchName`
/// screens ASCII and U+FFFD carries no byte it forbids, so the lossy name
/// parses. What refuses it is the existence check `push` makes first, which is
/// therefore load-bearing rather than incidental, and is pinned here so it
/// cannot be dropped as redundant.
#[cfg(unix)]
#[test]
fn a_lossy_branch_label_cannot_act_on_the_branch_it_names() {
    use std::os::unix::ffi::OsStrExt;

    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");
    fixture.git_in_work(&[
        OsStr::new("checkout"),
        OsStr::new("--quiet"),
        OsStr::new("-b"),
        OsStr::from_bytes(b"b\xffad"),
    ]);
    let origin = fixture.origin();
    fixture.git_in_work(&[
        OsStr::new("remote"),
        OsStr::new("add"),
        OsStr::new("origin"),
        origin.as_os_str(),
    ]);

    let label = fixture
        .snapshot()
        .status
        .branch()
        .expect("a checked-out branch has a label")
        .to_owned();
    assert_eq!(label, String::from_utf8_lossy(b"b\xffad"));
    // The validator accepts it: nothing about U+FFFD is an ASCII byte it
    // screens for, so this is not what keeps the name out of a refspec.
    let branch = ValidatedBranchName::parse(label.clone()).expect("the ASCII screen accepts it");

    let outcome = fixture
        .service()
        .push(
            &PushRequest {
                worktree: fixture.work(),
                branch,
                target: PushTarget::Upstream {
                    remote: "origin".into(),
                    remote_ref: ValidatedRefName::parse("refs/heads/main").expect("a ref name"),
                },
            },
            &CancellationToken::new(),
        )
        .expect("push");
    match outcome {
        PushOutcome::NotPushed {
            failure: MutationFailure::Rejected { reason },
        } => {
            assert!(reason.contains("does not exist"), "{reason}");
            assert!(reason.starts_with("refs/heads/b"), "{reason}");
        }
        other => panic!("a name naming no ref reached Git as {other:?}"),
    }
    // Nothing left the machine, and the branch Git really has is still there
    // under the bytes Git really has for it.
    assert!(
        fixture.run(&origin, &["for-each-ref"]).is_empty(),
        "the remote was updated by a push that should never have been spawned"
    );
    assert_eq!(
        fixture.git_in_work(&["symbolic-ref", "HEAD"]),
        b"refs/heads/b\xffad\n".to_vec()
    );
}

/// `git remote add te/am` is legal, and it makes `refs/remotes/te/am/main`
/// ambiguous: `main` on `te/am`, or `am/main` on `te`. The remote's own
/// symbolic `HEAD` is where the boundary is not ambiguous, and both halves of
/// the ref listing are split there — because they exist to be joined on that
/// field. Splitting the branch records at the first slash instead made them
/// say `te` while the head record said `te/am`, and the consumer that asks a
/// branch's remote for its default branch fell through to origin's.
#[test]
fn a_remote_whose_name_contains_a_slash_is_named_the_same_way_by_both_halves() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("initial");
    let origin = fixture.origin();
    fixture.git_in_work(&[
        OsStr::new("remote"),
        OsStr::new("add"),
        OsStr::new("te/am"),
        origin.as_os_str(),
    ]);
    fixture.git_in_work(&["push", "--quiet", "te/am", "main"]);
    fixture.git_in_work(&["fetch", "--quiet", "te/am"]);
    fixture.git_in_work(&["remote", "set-head", "te/am", "main"]);
    fixture.git_in_work(&["branch", "--set-upstream-to", "te/am/main", "main"]);

    let snapshot = fixture.snapshot();
    let head = snapshot
        .remote_heads
        .iter()
        .find(|head| head.remote == "te/am")
        .unwrap_or_else(|| panic!("{:?}", snapshot.remote_heads));
    assert_eq!(head.target.as_str(), "refs/remotes/te/am/main");
    let record = snapshot
        .remote_refs
        .iter()
        .find(|record| record.name.as_str() == "refs/remotes/te/am/main")
        .unwrap_or_else(|| panic!("{:?}", snapshot.remote_refs));
    assert_eq!(record.remote, "te/am");
    assert_eq!(record.branch, "main");

    // End to end through the consumer these two fields exist for: the branch's
    // upstream names its remote, and that remote names its default branch.
    assert_eq!(
        snapshot
            .default_branch_base()
            .map(|name| name.as_str().to_owned()),
        Some("refs/remotes/te/am/main".to_owned())
    );
}

/// Git resolves symbolic links when it reports an absolute path, so a
/// comparison against a temporary directory's path has to do the same.
fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|error| panic!("canonicalize {path:?}: {error}"))
}

/// A pull request review reads the forge's head without checking it out. The
/// fetch writes only the private `refs/cagents/pull/N/*` pair, forces only
/// those, and proves the head it fetched is the one the caller was told about
/// before anything is compared against it.
#[test]
fn a_pull_request_fetch_writes_only_its_private_refs_and_proves_the_head() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    fixture.git_in_work(&["add", "-A"]);
    let root = fixture.commit("root");
    let origin = fixture.origin();
    let origin_url = origin.to_str().expect("UTF-8 path");
    fixture.git_in_work(&["remote", "add", "origin", origin_url]);
    fixture.git_in_work(&["push", "--quiet", "origin", "main"]);
    fixture.git_in_work(&["fetch", "--quiet", "origin"]);
    // Base moves on after the branch point, as a real base branch does.
    fixture.write("b.txt", b"base\n");
    fixture.git_in_work(&["add", "-A"]);
    let base_tip = fixture.commit("base moves");
    fixture.git_in_work(&["push", "--quiet", "origin", "main"]);
    // The contributor's branch, published the way a forge exposes a pull
    // request: as `refs/pull/N/head` on the base repository, not as a branch.
    fixture.git_in_work(&["checkout", "--quiet", "-b", "feature", root.as_str()]);
    fixture.write("a.txt", b"two\n");
    fixture.git_in_work(&["add", "-A"]);
    let feature = fixture.commit("feature");
    fixture.git_in_work(&["push", "--quiet", "origin", "feature:refs/pull/12/head"]);
    // Back on a different local state, with a tag the fetch must not touch.
    fixture.git_in_work(&["checkout", "--quiet", "main"]);
    fixture.git_in_work(&["tag", "v1", root.as_str()]);
    fixture.git_in_work(&["branch", "-D", "feature"]);
    let refs_before = fixture.text(&["for-each-ref"]);
    let fetch_head = fixture.work().join(".git/FETCH_HEAD");
    let fetch_head_before = fs::read(&fetch_head).ok();

    let service = fixture.service();
    let fetch = PullRequestFetch {
        remote: "origin".into(),
        number: 12,
        base_branch: ValidatedBranchName::parse("main").unwrap(),
        base: Some(base_tip.clone()),
        head: feature.clone(),
    };
    let range = service
        .fetch_pull_request_range(&fixture.work(), &fetch, &CancellationToken::new())
        .expect("fetch pull request range");
    assert_eq!(range.number, 12);
    assert_eq!(range.head, feature);
    assert_eq!(range.base_tip, base_tip);
    assert_eq!(range.merge_base, root);
    assert_eq!(range.base_branch.as_str(), "main");
    assert_eq!(range.head_mirror.as_str(), "refs/cagents/pull/12/head");
    assert_eq!(range.base_mirror.as_str(), "refs/cagents/pull/12/base");

    // Exactly the two private refs appeared; every other ref is unchanged.
    let refs_after = fixture.text(&["for-each-ref"]);
    let new_lines: Vec<&str> = refs_after
        .lines()
        .filter(|line| !refs_before.contains(line))
        .collect();
    assert_eq!(new_lines.len(), 2, "{refs_after}");
    assert!(
        new_lines
            .iter()
            .all(|line| line.contains("refs/cagents/pull/12/"))
    );
    for line in refs_before.lines() {
        assert!(refs_after.contains(line), "{line} moved or vanished");
    }
    assert_eq!(
        fs::read(&fetch_head).ok(),
        fetch_head_before,
        "FETCH_HEAD is the user's, not this fetch's"
    );
    // The namespace is invisible to the ref listing the branch pickers read.
    let snapshot = fixture.snapshot();
    assert!(
        snapshot
            .local_refs
            .iter()
            .all(|record| !record.name.as_str().starts_with("refs/cagents/"))
    );

    // The range reads like any other immutable comparison.
    let entries = service
        .range_diff_entries(
            &fixture.work(),
            &range.merge_base,
            &range.head,
            &CancellationToken::new(),
        )
        .expect("range entries");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].path, path("a.txt"));
    let content = service
        .diff(
            &DiffRequest {
                worktree: fixture.work(),
                basis: range.basis(),
                path: path("a.txt"),
                old_path: None,
            },
            &CancellationToken::new(),
        )
        .expect("diff");
    let DiffContent::Comparison {
        old,
        new,
        old_label,
        new_label,
    } = content
    else {
        panic!("expected a comparison");
    };
    assert_eq!(text_side(&old), "one\n");
    assert_eq!(text_side(&new), "two\n");
    // The chrome names the base branch the user knows, never the private mirror.
    assert!(old_label.starts_with("main ("), "{old_label}");
    assert!(new_label.starts_with("#12 ("), "{new_label}");

    // Everything it needs is here now, so the same range is read with no
    // remote to ask, and its refs are written again.
    fixture.git_in_work(&["update-ref", "-d", "refs/cagents/pull/12/head"]);
    fixture.git_in_work(&["remote", "set-url", "origin", "/nowhere"]);
    let here = service
        .pull_request_range_here(&fixture.work(), &fetch, &CancellationToken::new())
        .expect("a range that is here");
    assert_eq!(here, range);
    assert_eq!(fixture.text(&["for-each-ref"]), refs_after);
    // A commit that isn't here, or a base known only as a branch, is for a
    // fetch to answer.
    for lacking in [
        PullRequestFetch {
            head: Oid::parse("d".repeat(40)).unwrap(),
            ..fetch.clone()
        },
        PullRequestFetch {
            base: None,
            ..fetch.clone()
        },
    ] {
        assert_eq!(
            service.pull_request_range_here(&fixture.work(), &lacking, &CancellationToken::new()),
            None
        );
    }
    // So is a commit that is here without all of its files.
    fixture.git_in_work(&["checkout", "--quiet", "-b", "partial"]);
    fixture.write("c.txt", b"lost\n");
    fixture.git_in_work(&["add", "-A"]);
    let partial = fixture.commit("partial");
    let lost = fixture.text(&["rev-parse", "HEAD:c.txt"]);
    let (directory, file) = lost.trim().split_at(2);
    fixture.git_in_work(&["checkout", "--quiet", "main"]);
    fixture.git_in_work(&["branch", "-D", "partial"]);
    fs::remove_file(
        fixture
            .work()
            .join(".git/objects")
            .join(directory)
            .join(file),
    )
    .expect("a loose object");
    let partial = PullRequestFetch {
        head: partial,
        ..fetch.clone()
    };
    assert_eq!(
        service.pull_request_range_here(&fixture.work(), &partial, &CancellationToken::new()),
        None
    );
    assert_eq!(fixture.text(&["for-each-ref"]), refs_after);
    fixture.git_in_work(&["remote", "set-url", "origin", origin_url]);

    // A head the forge no longer serves is refused rather than reviewed.
    let moved = service.fetch_pull_request_range(
        &fixture.work(),
        &PullRequestFetch {
            head: root.clone(),
            ..fetch.clone()
        },
        &CancellationToken::new(),
    );
    assert!(
        matches!(
            moved,
            Err(cagents::repository::RepositoryError::PullRequestHeadMoved { ref expected, ref actual })
                if *expected == root && *actual == feature
        ),
        "{moved:?}"
    );
    // The remote name is validated before any process runs: a path-shaped
    // remote is refused by this application, not merely by Git.
    let refused = service.fetch_pull_request_range(
        &fixture.work(),
        &PullRequestFetch {
            remote: "../evil".into(),
            ..fetch.clone()
        },
        &CancellationToken::new(),
    );
    assert!(
        matches!(
            refused,
            Err(cagents::repository::RepositoryError::Validation(
                cagents::repository::ValidationError::InvalidRemote(ref name)
            )) if name == "../evil"
        ),
        "{refused:?}"
    );

    // A base the remote doesn't serve, as a commit or, for a window that
    // names none, as a branch, is a distinct failure. It leaves both refs as
    // the last fetch wrote them.
    let vanished = ValidatedBranchName::parse("vanished").unwrap();
    for (base, base_branch, named) in [
        (
            Some(Oid::parse("d".repeat(40)).unwrap()),
            fetch.base_branch.clone(),
            "commit dddddddd of main",
        ),
        (None, vanished, "branch vanished"),
    ] {
        let missing = service.fetch_pull_request_range(
            &fixture.work(),
            &PullRequestFetch {
                base,
                base_branch,
                ..fetch.clone()
            },
            &CancellationToken::new(),
        );
        assert!(
            matches!(
                missing,
                Err(cagents::repository::RepositoryError::PullRequestBaseUnavailable { ref base, .. })
                    if base == named
            ),
            "{missing:?}"
        );
        assert_eq!(
            fixture.text(&["rev-parse", "refs/cagents/pull/12/head"]),
            feature.as_str()
        );
        assert_eq!(
            fixture.text(&["rev-parse", "refs/cagents/pull/12/base"]),
            base_tip.as_str()
        );
    }
    // A pull request the remote doesn't have is not a missing base.
    let unknown = service.fetch_pull_request_range(
        &fixture.work(),
        &PullRequestFetch {
            number: 99,
            ..fetch.clone()
        },
        &CancellationToken::new(),
    );
    assert!(
        matches!(
            unknown,
            Err(cagents::repository::RepositoryError::Process(_))
        ),
        "{unknown:?}"
    );

    // Pruning removes only the pairs the caller no longer retains.
    fixture.git_in_work(&[
        "push",
        "--quiet",
        "origin",
        &format!("{}:refs/pull/13/head", feature.as_str()),
    ]);
    service
        .fetch_pull_request_range(
            &fixture.work(),
            &PullRequestFetch {
                number: 13,
                ..fetch
            },
            &CancellationToken::new(),
        )
        .expect("fetch second pull request");
    fixture.git_in_work(&["update-ref", "refs/cagents/pull/notes", feature.as_str()]);
    let pruned = service
        .prune_pull_request_refs(
            &fixture.work(),
            |number| number == 13,
            &CancellationToken::new(),
        )
        .expect("prune");
    assert_eq!(pruned, vec![12]);
    let remaining = fixture.text(&["for-each-ref", "--format=%(refname)", "refs/cagents/"]);
    assert_eq!(
        remaining.lines().collect::<Vec<_>>(),
        vec![
            "refs/cagents/pull/13/base",
            "refs/cagents/pull/13/head",
            "refs/cagents/pull/notes",
        ],
        "{remaining}"
    );
}

/// A pull request is compared with the commit its forge recorded, whatever its
/// base branch did since. Here the pull request was merged with a merge
/// commit, so the branch's tip already holds every change it made and would
/// compare as none; then the branch moved on and was deleted, so no ref leads
/// to the recorded commit any more.
#[test]
fn a_merged_pull_request_is_compared_with_the_base_its_forge_recorded() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let root = publish_main(&fixture);
    fixture.write("base.txt", b"base\n");
    fixture.git_in_work(&["add", "-A"]);
    let recorded = fixture.commit("base before the merge");
    fixture.git_in_work(&["checkout", "--quiet", "-b", "feature", root.as_str()]);
    fixture.write("a.txt", b"two\n");
    fixture.git_in_work(&["add", "-A"]);
    let feature = fixture.commit("feature");
    fixture.git_in_work(&["push", "--quiet", "origin", "feature:refs/pull/12/head"]);
    fixture.git_in_work(&["checkout", "--quiet", "main"]);
    fixture.git_in_work(&["merge", "--quiet", "--no-ff", "--no-edit", "feature"]);
    fixture.write("base.txt", b"moved on\n");
    fixture.git_in_work(&["add", "-A"]);
    fixture.commit("base moves on");
    fixture.git_in_work(&["push", "--quiet", "origin", "main"]);

    // A repository that has none of it yet, so everything comes from the
    // remote.
    let reviewer = fixture.root.path().join("reviewer");
    fixture.run(fixture.root.path(), &["init", "--quiet", "reviewer"]);
    let origin = fixture.origin();
    fixture.run(
        &reviewer,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    let service = fixture.service();
    let range = |base: Option<&Oid>| {
        service
            .fetch_pull_request_range(
                &reviewer,
                &PullRequestFetch {
                    remote: "origin".into(),
                    number: 12,
                    base_branch: ValidatedBranchName::parse("main").unwrap(),
                    base: base.cloned(),
                    head: feature.clone(),
                },
                &CancellationToken::new(),
            )
            .expect("fetch pull request range")
    };
    assert_eq!(
        range(None).merge_base,
        feature,
        "the branch's tip holds the pull request, so the fixture tells the two apart"
    );

    fixture.run(
        &reviewer,
        &["update-ref", "-d", "refs/cagents/pull/12/base"],
    );
    fixture.run(
        &reviewer,
        &["update-ref", "-d", "refs/cagents/pull/12/head"],
    );
    fixture.run(&reviewer, &["gc", "--quiet", "--prune=now"]);
    fixture.run(&origin, &["update-ref", "-d", "refs/heads/main"]);
    let range = range(Some(&recorded));
    assert_eq!(range.base_tip, recorded);
    assert_eq!(range.merge_base, root);
    let entries = service
        .range_diff_entries(
            &reviewer,
            &range.merge_base,
            &range.head,
            &CancellationToken::new(),
        )
        .expect("range entries");
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect::<Vec<_>>(),
        vec![path("a.txt")]
    );
}

/// Reviewing a pull request must not refresh the user's own view of the
/// remote. Given a command-line refspec, Git also applies the remote's
/// configured fetch mapping to what it transferred, which would advance a
/// stale `origin/main` and change its ahead/behind counts and the expectation
/// an implicit `--force-with-lease` relies on. The base is asked for by name
/// only by a window that names no commit.
#[test]
fn a_pull_request_fetch_leaves_a_stale_tracking_ref_where_the_user_left_it() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let root = publish_main(&fixture);
    fixture.git_in_work(&["fetch", "--quiet", "origin"]);
    let tracking_before = fixture.text(&["rev-parse", "refs/remotes/origin/main"]);
    assert_eq!(tracking_before, root.as_str());
    let remote_refs = || fixture.text(&["for-each-ref", "refs/remotes/"]);
    let remote_refs_before = remote_refs();

    // Someone else advances the base and opens a pull request from a second
    // clone, so this worktree's `origin/main` is now stale.
    let other = fixture.root.path().join("other");
    fixture.run(
        fixture.root.path(),
        &[
            "clone",
            "--quiet",
            fixture.origin().to_str().unwrap(),
            "other",
        ],
    );
    fixture.run(
        &other,
        &["commit", "--quiet", "--allow-empty", "-m", "base moves"],
    );
    fixture.run(&other, &["push", "--quiet", "origin", "main"]);
    let base_tip = Oid::parse(
        String::from_utf8(fixture.run(&other, &["rev-parse", "HEAD"]))
            .unwrap()
            .trim(),
    )
    .unwrap();
    fixture.run(
        &other,
        &["commit", "--quiet", "--allow-empty", "-m", "feature"],
    );
    fixture.run(
        &other,
        &["push", "--quiet", "origin", "HEAD:refs/pull/7/head"],
    );
    let feature = Oid::parse(
        String::from_utf8(fixture.run(&other, &["rev-parse", "HEAD"]))
            .unwrap()
            .trim(),
    )
    .unwrap();

    for base in [None, Some(base_tip.clone())] {
        let range = fixture
            .service()
            .fetch_pull_request_range(
                &fixture.work(),
                &PullRequestFetch {
                    remote: "origin".into(),
                    number: 7,
                    base_branch: ValidatedBranchName::parse("main").unwrap(),
                    base,
                    head: feature.clone(),
                },
                &CancellationToken::new(),
            )
            .expect("fetch pull request range");
        assert_eq!(range.base_tip, base_tip);
        assert_eq!(
            fixture.text(&["rev-parse", "refs/remotes/origin/main"]),
            tracking_before,
            "the review fetch advanced the user's remote-tracking ref"
        );
        assert_eq!(remote_refs(), remote_refs_before);
    }
}

/// Multi-valued URLs use Git's first destination, so forge association cannot
/// identify a different repository than `git fetch <remote>` reads (#828).
#[test]
fn remotes_report_gits_primary_fetch_and_push_urls() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    for (key, urls) in [
        (
            "remote.origin.url",
            [
                "https://github.com/acme/fetch-first.git",
                "https://github.com/acme/fetch-second.git",
            ],
        ),
        (
            "remote.origin.pushurl",
            [
                "https://github.com/acme/push-first.git",
                "https://github.com/acme/push-second.git",
            ],
        ),
    ] {
        for url in urls {
            fixture.git_in_work(&["config", "--add", key, url]);
        }
    }
    let remotes = fixture
        .service()
        .remotes(&fixture.work(), &CancellationToken::new())
        .unwrap();
    assert_eq!(remotes.len(), 1);
    let primary_fetch = fixture.text(&["remote", "get-url", "origin"]);
    let primary_push = fixture.text(&["remote", "get-url", "--push", "origin"]);
    assert_eq!(
        remotes[0].fetch_url.as_deref(),
        Some(primary_fetch.as_str())
    );
    assert_eq!(remotes[0].push_url.as_deref(), Some(primary_push.as_str()));
    let key = cagents::github::remote_repository_key(&primary_fetch).unwrap();
    assert_eq!(
        cagents::github::remote_for_repository(&remotes, &key).as_deref(),
        Some("origin")
    );
    let secondary =
        cagents::github::remote_repository_key("https://github.com/acme/fetch-second.git").unwrap();
    assert_eq!(
        cagents::github::remote_for_repository(&remotes, &secondary),
        None
    );
}
/// Inject failures only after Git has really destroyed the tracked edits.
/// The result must still identify that applied half and leave the rest intact.
#[test]
fn discard_reports_restored_paths_when_untracked_classification_fails() {
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Clone, Copy)]
    enum ReadFailure {
        Cancelled,
        Launch,
        Malformed,
        Incomplete,
    }
    struct FailClassification {
        restored: AtomicBool,
        failure: ReadFailure,
    }
    impl ProcessExecutor for FailClassification {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            if self.restored.load(Ordering::Relaxed)
                && command.arguments.iter().any(|arg| arg == "ls-files")
            {
                return match self.failure {
                    ReadFailure::Malformed => Ok(ProcessOutput {
                        exit_code: Some(0),
                        signal: None,
                        success: true,
                        stdout: b"unterminated path".to_vec(),
                        stderr: Vec::new(),
                    }),
                    ReadFailure::Incomplete => Ok(ProcessOutput {
                        exit_code: Some(0),
                        signal: None,
                        success: true,
                        stdout: Vec::new(),
                        stderr: b"error: cannot read a sparse index tree\n".to_vec(),
                    }),
                    ReadFailure::Cancelled | ReadFailure::Launch => Err(ProcessFailure {
                        kind: match self.failure {
                            ReadFailure::Cancelled => ProcessFailureKind::Cancelled,
                            _ => ProcessFailureKind::Spawn,
                        },
                        program: command.program.clone(),
                        exit_code: None,
                        signal: None,
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                        message: "injected classification failure".into(),
                        started: matches!(self.failure, ReadFailure::Cancelled),
                    }),
                };
            }
            let output = SystemProcessExecutor.execute(&isolate(command.clone()), cancellation)?;
            if output.success && command.arguments.iter().any(|arg| arg == "restore") {
                self.restored.store(true, Ordering::Relaxed);
            }
            Ok(output)
        }
    }

    for failure in [
        ReadFailure::Cancelled,
        ReadFailure::Launch,
        ReadFailure::Malformed,
        ReadFailure::Incomplete,
    ] {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        fixture.write("tracked.txt", b"committed\n");
        fixture.git_in_work(&["add", "tracked.txt"]);
        fixture.commit("initial");
        fixture.write("tracked.txt", b"uncommitted edits\n");
        fixture.write("first.txt", b"first untracked\n");
        fixture.write("second.txt", b"second untracked\n");
        let executor = Arc::new(FailClassification {
            restored: AtomicBool::new(false),
            failure,
        });
        let service = RepositoryService::new(&fixture.git, Arc::clone(&executor));
        let outcome = Index::new(&service)
            .discard(
                &DiscardRequest {
                    worktree: fixture.work(),
                    tracked: vec![PathSelection::new(path("tracked.txt"))],
                    untracked: vec![path("first.txt"), path("second.txt"), path("first.txt")],
                    confirmed: true,
                },
                &CancellationToken::new(),
            )
            .expect("the applied tracked half must not disappear into a read error");
        assert!(executor.restored.load(Ordering::Relaxed));
        let MutationOutcome::PartiallyApplied { paths, failures } = outcome else {
            panic!("expected exact partial accounting, got {outcome:?}");
        };
        assert_eq!(paths, vec![path("tracked.txt")]);
        assert_eq!(failures.len(), 2);
        for (failure, name) in failures.iter().zip(["first.txt", "second.txt"]) {
            assert!(
                matches!(failure, MutationFailure::Path { path: refused, reason }
                if *refused == path(name) && reason.contains("could not verify"))
            );
        }
        assert_eq!(
            fs::read(fixture.work().join("tracked.txt")).unwrap(),
            b"committed\n"
        );
        assert_eq!(
            fs::read(fixture.work().join("first.txt")).unwrap(),
            b"first untracked\n"
        );
        assert_eq!(
            fs::read(fixture.work().join("second.txt")).unwrap(),
            b"second untracked\n"
        );
        assert!(!fixture.work().join(".git/index.lock").exists());
    }
}

#[test]
fn tracked_discard_uses_the_linked_checkout_and_its_own_index_after_relocation() {
    struct RelocateAtRestore {
        worktree: PathBuf,
        relocated: PathBuf,
    }

    impl ProcessExecutor for RelocateAtRestore {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            if command.arguments.iter().any(|arg| arg == "restore") {
                fs::rename(&self.worktree, &self.relocated).unwrap();
                fs::create_dir(&self.worktree).unwrap();
                fs::write(self.worktree.join("selected.txt"), b"replacement edits").unwrap();
            }
            SystemProcessExecutor.execute(&isolate(command.clone()), cancellation)
        }
    }

    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("selected.txt", b"base");
    fixture.git_in_work(&["add", "selected.txt"]);
    fixture.commit("base");
    let linked = fixture.root.path().join("linked");
    fixture.git_in_work(&[
        OsStr::new("worktree"),
        OsStr::new("add"),
        OsStr::new("--detach"),
        linked.as_os_str(),
    ]);
    // Give the staged data, worktree edit and index the same mtime. Git
    // must compare contents even when the size and cached stat data match.
    fixture.run(&linked, &["config", "core.trustctime", "false"]);
    let timestamp = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_001);
    let times = fs::FileTimes::new().set_modified(timestamp);
    let selected = linked.join("selected.txt");
    fs::write(&selected, b"linked stage").unwrap();
    fs::File::open(&selected).unwrap().set_times(times).unwrap();
    fixture.run(&linked, &["add", "selected.txt"]);
    fixture.run(&linked, &["update-index", "--split-index"]);
    let index = fixture.run(
        &linked,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    );
    let index = PathBuf::from(String::from_utf8(index).unwrap().trim());
    fs::File::open(&index).unwrap().set_times(times).unwrap();
    fs::write(&selected, b"linked edits").unwrap();
    fs::File::open(&selected).unwrap().set_times(times).unwrap();
    let original_index = fs::read(&index).unwrap();
    let relocated = linked.with_file_name("relocated");
    let service = RepositoryService::new(
        &fixture.git,
        Arc::new(RelocateAtRestore {
            worktree: linked.clone(),
            relocated: relocated.clone(),
        }),
    );

    let outcome = Index::new(&service)
        .discard(
            &DiscardRequest {
                worktree: linked.clone(),
                tracked: vec![PathSelection::new(path("selected.txt"))],
                untracked: Vec::new(),
                confirmed: true,
            },
            &CancellationToken::new(),
        )
        .unwrap();
    assert_eq!(
        outcome,
        MutationOutcome::Applied {
            paths: vec![path("selected.txt")],
        }
    );
    assert_eq!(
        fs::read(linked.join("selected.txt")).unwrap(),
        b"replacement edits"
    );
    assert_eq!(
        fs::read(relocated.join("selected.txt")).unwrap(),
        b"linked stage"
    );
    assert_eq!(fs::read(index).unwrap(), original_index);
    assert_eq!(
        fs::read(fixture.work().join("selected.txt")).unwrap(),
        b"base"
    );
    assert!(!relocated.read_dir().unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".cagents-tmp-")
    }));
}

#[test]
fn tracked_discard_requires_the_selected_checkout_after_git_changes_directory() {
    struct EnterReplacement(PathBuf);

    impl ProcessExecutor for EnterReplacement {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let mut command = isolate(command.clone());
            if command.arguments.iter().any(|arg| arg == "restore") {
                // Model Git having entered a replacement after resolving its
                // canonical worktree. Keep the selected index and Git dirs.
                command = command.cwd(&self.0);
            }
            SystemProcessExecutor.execute(&command, cancellation)
        }
    }

    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("selected.txt", b"staged");
    fixture.git_in_work(&["add", "selected.txt"]);
    fixture.write("selected.txt", b"original edits");
    fixture.write("draft.txt", b"original draft");
    let replacement = fixture.root.path().join("replacement");
    fs::create_dir(&replacement).unwrap();
    fs::write(replacement.join("selected.txt"), b"replacement edits").unwrap();
    let service = RepositoryService::new(
        &fixture.git,
        Arc::new(EnterReplacement(replacement.clone())),
    );

    let outcome = Index::new(&service)
        .discard(
            &DiscardRequest {
                worktree: fixture.work(),
                tracked: vec![PathSelection::new(path("selected.txt"))],
                untracked: vec![path("draft.txt")],
                confirmed: true,
            },
            &CancellationToken::new(),
        )
        .unwrap();
    assert!(!matches!(outcome, MutationOutcome::Applied { .. }));
    assert_eq!(
        fs::read(replacement.join("selected.txt")).unwrap(),
        b"replacement edits"
    );
    assert_eq!(
        fs::read(fixture.work().join("selected.txt")).unwrap(),
        b"original edits"
    );
    assert_eq!(
        fs::read(fixture.work().join("draft.txt")).unwrap(),
        b"original draft"
    );
    assert!(!fixture.work().join(".git/index.lock").exists());
}

#[test]
fn discard_keeps_files_when_the_admin_directory_is_replaced_under_its_lock() {
    struct ReplaceAdmin {
        admin: PathBuf,
        relocated: PathBuf,
    }

    impl ProcessExecutor for ReplaceAdmin {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let output = SystemProcessExecutor.execute(&isolate(command.clone()), cancellation)?;
            if command.arguments.iter().any(|arg| arg == "ls-files") {
                fs::rename(&self.admin, &self.relocated).unwrap();
                fs::create_dir(&self.admin).unwrap();
                fs::write(self.admin.join("index.lock"), b"replacement lock").unwrap();
            }
            Ok(output)
        }
    }

    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("draft.txt", b"keep this draft");
    let admin = fixture.work().join(".git");
    let relocated = fixture.root.path().join("relocated-git");
    let service = RepositoryService::new(
        &fixture.git,
        Arc::new(ReplaceAdmin {
            admin: admin.clone(),
            relocated: relocated.clone(),
        }),
    );
    let outcome = Index::new(&service)
        .discard(
            &DiscardRequest {
                worktree: fixture.work(),
                tracked: Vec::new(),
                untracked: vec![path("draft.txt")],
                confirmed: true,
            },
            &CancellationToken::new(),
        )
        .unwrap();

    assert!(matches!(outcome, MutationOutcome::NotApplied { .. }));
    assert_eq!(
        fs::read(fixture.work().join("draft.txt")).unwrap(),
        b"keep this draft"
    );
    assert!(!relocated.join("index.lock").exists());
    assert_eq!(
        fs::read(admin.join("index.lock")).unwrap(),
        b"replacement lock"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn discard_keeps_using_captured_git_metadata_after_pathspec_handoff() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    struct RelocateAfterInput {
        common: PathBuf,
        replacement: PathBuf,
        relocated: PathBuf,
        unrelated: [String; 2],
        cross_volume: bool,
    }

    impl ProcessExecutor for RelocateAfterInput {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            if command.arguments.iter().any(|arg| arg == "restore") {
                let scratch = &command.environment[OsStr::new("GIT_COMMON_DIR")];
                if self.cross_volume {
                    assert_ne!(
                        fs::metadata(&self.common).unwrap().dev(),
                        fs::metadata(scratch).unwrap().dev(),
                    );
                }
                let objects = Command::new("/usr/bin/git")
                    .args([
                        "cat-file",
                        "--batch-all-objects",
                        "--batch-check=%(objectname)",
                    ])
                    .envs(&command.environment)
                    .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
                    .output()
                    .unwrap();
                assert!(objects.status.success(), "{objects:?}");
                let objects = String::from_utf8(objects.stdout).unwrap();
                for oid in &self.unrelated {
                    assert!(
                        !objects.lines().any(|line| line == oid),
                        "private store has {oid}"
                    );
                }
                assert!(
                    Path::new(scratch)
                        .join("lfs/objects/unrelated")
                        .symlink_metadata()
                        .is_err()
                );
            }
            SystemProcessExecutor.execute(
                &isolate(command.clone())
                    .env("TEST_COMMON", &self.common)
                    .env("TEST_REPLACEMENT", &self.replacement)
                    .env("TEST_RELOCATED", &self.relocated),
                cancellation,
            )
        }
    }

    let source_volume = std::env::var_os("CAGENTS_TEST_DISCARD_SOURCE_VOLUME").map(PathBuf::from);
    for linked in [false, true] {
        let Some(fixture) = Fixture::new_in(source_volume.as_deref()) else {
            return;
        };
        let name = ":(glob)selected.txt";
        fixture.write(name, b"base\n");
        fixture.write("packed-unselected", b"unselected data in a pack");
        fixture.git_in_work(&[
            "--literal-pathspecs",
            "add",
            "--",
            name,
            "packed-unselected",
        ]);
        fixture.commit("base");
        fixture.git_in_work(&["gc"]);
        fixture.write("loose-unselected", b"unselected loose data");
        let identity = |output: Vec<u8>| String::from_utf8(output).unwrap().trim().to_owned();
        let unrelated = [
            identity(fixture.git_in_work(&["rev-parse", "HEAD:packed-unselected"])),
            identity(fixture.git_in_work(&["hash-object", "-w", "loose-unselected"])),
        ];
        let lfs_content = b"linked stage\n";
        let lfs_oid = "d86ed64db7b4acd55d545d020dd8851d0c91bcfff85881c715ddabf6a27ac39c";
        let media_path = Path::new(&lfs_oid[..2]).join(&lfs_oid[2..4]).join(lfs_oid);
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{lfs_oid}\nsize {}\n",
            lfs_content.len(),
        );

        let checkout = if linked {
            let checkout = fixture.root.path().join("linked");
            fixture.git_in_work(&[
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("--detach"),
                checkout.as_os_str(),
            ]);
            fs::write(checkout.join(name), &pointer).unwrap();
            fixture.run(&checkout, &["--literal-pathspecs", "add", "--", name]);
            fixture.run(&checkout, &["update-index", "--split-index"]);
            checkout
        } else {
            fixture.work()
        };
        let common = fixture.work().join(".git").canonicalize().unwrap();
        let git_dir = if linked {
            common.join("worktrees/linked")
        } else {
            common.clone()
        };
        let include = format!("includeIf.gitdir:{}.path", git_dir.display());
        fixture.git_in_work(&["config", &include, "discard-config"]);
        let filter = if linked { "lfs" } else { "discard" };
        fs::write(
            common.join("discard-config"),
            format!("[filter \"{filter}\"]\n required = true\n clean = cat\n smudge = ./checkout-filter\n"),
        )
        .unwrap();
        let filter_script = checkout.join("checkout-filter");
        let attributes = if linked {
            fixture.git_in_work(&["config", "core.attributesFile", "/dev/null"]);
            fixture.git_in_work(&["config", "lfs.storage", "custom-lfs"]);
            fs::create_dir_all(common.join("custom-lfs/objects")).unwrap();
            // An unrelated payload must never be opened or copied.
            std::os::unix::fs::symlink("../missing", common.join("custom-lfs/objects/unrelated"))
                .unwrap();
            fs::write(checkout.join(".gitattributes"), b"* -filter\n").unwrap();
            std::os::unix::fs::symlink("../checkout-attributes", common.join("info/attributes"))
                .unwrap();
            let alternate_media = common.join("reference/lfs/objects").join(&media_path);
            fs::create_dir_all(alternate_media.parent().unwrap()).unwrap();
            fs::write(alternate_media, lfs_content).unwrap();
            fs::rename(common.join("objects"), common.join("reference/objects")).unwrap();
            fs::create_dir_all(common.join("objects/info")).unwrap();
            fs::write(
                common.join("objects/info/alternates"),
                b"../reference/objects\n",
            )
            .unwrap();
            // Check the same private paths a Git LFS filter uses, without
            // depending on git-lfs or contacting a remote.
            fs::write(
                &filter_script,
                r#"#!/bin/sh
set -eu
test -f checkout-marker
admin=$(git rev-parse --absolute-git-dir)
common=$(cat "$admin/commondir")
case "$common" in /*) ;; *) common="$admin/$common" ;; esac
storage=$(git config --get lfs.storage)
case "$storage" in /*) ;; *) storage="$common/$storage" ;; esac
pointer=$(cat)
oid=$(printf '%s\n' "$pointer" | sed -n 's/^oid sha256://p')
first=$(printf '%s' "$oid" | cut -c1-2)
second=$(printf '%s' "$oid" | cut -c3-4)
media="$storage/objects/$first/$second/$oid"
if test -f "$media"; then
    if command -v git-lfs >/dev/null; then
        content=$(printf '%s\n' "$pointer" | git-lfs smudge)
        printf 'selected: %s\n' "$content"
        exit 0
    fi
    exec sed 's/^/selected: /' "$media"
fi
# Plain Git can read the original reference cache. After handoff the
# source directory has been replaced and only the private cache exists.
alternate=$(git count-objects -v | sed -n 's/^alternate: //p')
exec sed 's/^/selected: /' "$(dirname "$alternate")/lfs/objects/$first/$second/$oid"
"#,
            )
            .unwrap();
            "info/attributes"
        } else {
            // Register LFS while restoring a path that uses another driver.
            fixture.git_in_work(&["config", "filter.lfs.smudge", "false"]);
            fs::create_dir_all(common.join("lfs/objects")).unwrap();
            std::os::unix::fs::symlink("../missing", common.join("lfs/objects/unrelated")).unwrap();
            fixture.git_in_work(&["config", "core.attributesFile", ".git/selected-attributes"]);
            fs::rename(common.join("objects"), common.join("physical-objects")).unwrap();
            std::os::unix::fs::symlink("physical-objects", common.join("objects")).unwrap();
            fs::write(
                &filter_script,
                "#!/bin/sh\nset -eu\ntest -f checkout-marker\nexec sed 's/^/selected: /'\n",
            )
            .unwrap();
            "selected-attributes"
        };
        fs::set_permissions(&filter_script, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(common.join(attributes), format!("* filter={filter}\n")).unwrap();
        fs::write(checkout.join("checkout-marker"), b"present\n").unwrap();
        fs::write(checkout.join(name), b"unstaged edit\n").unwrap();
        fs::write(checkout.join("selected.txt"), b"unselected file\n").unwrap();

        fixture.run(
            &checkout,
            &["--literal-pathspecs", "restore", "--worktree", "--", name],
        );
        let restored: &[u8] = if linked {
            b"selected: linked stage\n"
        } else {
            b"selected: base\n"
        };
        assert_eq!(fs::read(checkout.join(name)).unwrap(), restored);
        fs::write(checkout.join(name), b"unstaged edit\n").unwrap();

        let replacement = fixture.root.path().join("replacement-git");
        assert!(
            Command::new("/bin/cp")
                .arg("-R")
                .arg(&common)
                .arg(&replacement)
                .status()
                .unwrap()
                .success()
        );
        fs::write(replacement.join(attributes), b"* -filter\n").unwrap();
        fs::remove_dir_all(replacement.join("objects")).unwrap();
        fs::create_dir(replacement.join("objects")).unwrap();
        if linked {
            fs::remove_dir_all(replacement.join("reference")).unwrap();
            fs::remove_dir_all(replacement.join("custom-lfs")).unwrap();
        } else {
            fs::remove_dir_all(replacement.join("physical-objects")).unwrap();
        }
        let relocated = fixture.root.path().join("relocated-git");

        let admin = if linked {
            PathBuf::from("worktrees/linked")
        } else {
            PathBuf::new()
        };
        fs::write(
            replacement.join(&admin).join("index.lock"),
            b"replacement lock",
        )
        .unwrap();
        let shared_index = |common: &Path| {
            fs::read_dir(common.join(&admin))
                .unwrap()
                .map(Result::unwrap)
                .find(|entry| {
                    entry
                        .file_name()
                        .as_encoded_bytes()
                        .starts_with(b"sharedindex.")
                })
                .map(|entry| {
                    (
                        entry.file_name(),
                        entry.metadata().unwrap().modified().unwrap(),
                    )
                })
        };
        let original_companion = shared_index(&common);
        let replacement_companion = shared_index(&replacement);
        assert_eq!(original_companion.is_some(), linked);
        let index = fs::read(common.join(&admin).join("index")).unwrap();
        let gate = fixture.root.path().join("git-discard-after-handoff");
        fs::write(
            &gate,
            r#"#!/bin/sh
set -eu
remaining=$#
while [ "$remaining" -gt 0 ]; do
    arg=$1
    shift
    case "$arg" in
        --pathspec-from-file=*)
            source=${arg#*=}
            selection="$source.selection"
            /bin/cat "$source" > "$selection"
            /bin/mv "$TEST_COMMON" "$TEST_RELOCATED"
            /bin/mv "$TEST_REPLACEMENT" "$TEST_COMMON"
            arg="--pathspec-from-file=$selection"
            ;;
    esac
    set -- "$@" "$arg"
    remaining=$((remaining - 1))
done
exec /usr/bin/git "$@"
"#,
        )
        .unwrap();
        fs::set_permissions(&gate, fs::Permissions::from_mode(0o700)).unwrap();

        let service = RepositoryService::new(
            &gate,
            Arc::new(RelocateAfterInput {
                common: common.clone(),
                replacement,
                relocated: relocated.clone(),
                unrelated,
                cross_volume: source_volume.is_some(),
            }),
        );
        let result = Index::new(&service)
            .discard(
                &DiscardRequest {
                    worktree: checkout.clone(),
                    tracked: vec![PathSelection::new(path(name))],
                    untracked: Vec::new(),
                    confirmed: true,
                },
                &CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(
            result,
            MutationOutcome::Applied {
                paths: vec![path(name)]
            }
        );
        assert_eq!(fs::read(checkout.join(name)).unwrap(), restored);
        assert_eq!(
            fs::read(checkout.join("selected.txt")).unwrap(),
            b"unselected file\n"
        );
        assert_eq!(
            fs::read(relocated.join(&admin).join("index")).unwrap(),
            index
        );
        assert_eq!(fs::read(common.join(&admin).join("index")).unwrap(), index);
        assert_eq!(shared_index(&relocated), original_companion);
        assert_eq!(shared_index(&common), replacement_companion);
        assert!(!relocated.join(admin.join("index.lock")).exists());
        assert_eq!(
            fs::read(common.join(&admin).join("index.lock")).unwrap(),
            b"replacement lock"
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn discard_captures_attributes_from_the_index_and_an_explicit_tree() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fs::create_dir(fixture.work().join("nested")).unwrap();
    fixture.write("nested/.gitattributes", b"* filter=discard\n");
    // The v2 index can contain the sparse extension's byte pattern in the
    // padding after this ordinary filename.
    fixture.write("nested/sdir", b"committed\n");
    fixture.git_in_work(&["add", "nested"]);
    fixture.commit("attributes");
    fs::remove_file(fixture.work().join("nested/.gitattributes")).unwrap();
    fixture.git_in_work(&["config", "filter.discard.required", "true"]);
    fixture.git_in_work(&["config", "filter.discard.smudge", "sed 's/^/filtered: /'"]);

    let target = path("nested/sdir");
    let discard = || {
        fixture.write("nested/sdir", b"working edits\n");
        let outcome = Index::new(&fixture.service())
            .discard(
                &DiscardRequest {
                    worktree: fixture.work(),
                    tracked: vec![PathSelection::new(target.clone())],
                    untracked: Vec::new(),
                    confirmed: true,
                },
                &CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(
            outcome,
            MutationOutcome::Applied {
                paths: vec![target.clone()]
            }
        );
        assert_eq!(
            fs::read(fixture.work().join("nested/sdir")).unwrap(),
            b"filtered: committed\n"
        );
    };

    discard();
    fixture.git_in_work(&["rm", "--cached", "nested/.gitattributes"]);
    fixture.git_in_work(&["config", "attr.tree", "HEAD"]);
    discard();
}

#[cfg(target_os = "macos")]
#[test]
fn discard_captures_the_object_chosen_by_gits_replacement_setting() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("selected", b"staged blob\n");
    fixture.write("replacement", b"replacement blob\n");
    fixture.git_in_work(&["add", "selected"]);
    let original = fixture.git_in_work(&["rev-parse", ":selected"]);
    let replacement = fixture.git_in_work(&["hash-object", "-w", "replacement"]);
    fixture.git_in_work(&[
        "replace",
        std::str::from_utf8(&original).unwrap().trim(),
        std::str::from_utf8(&replacement).unwrap().trim(),
    ]);

    for (enabled, expected) in [
        ("true", b"replacement blob\n".as_slice()),
        ("false", b"staged blob\n"),
    ] {
        fixture.git_in_work(&["config", "core.useReplaceRefs", enabled]);
        fixture.write("selected", b"working edits\n");
        let target = path("selected");
        let outcome = Index::new(&fixture.service())
            .discard(
                &DiscardRequest {
                    worktree: fixture.work(),
                    tracked: vec![PathSelection::new(target.clone())],
                    untracked: Vec::new(),
                    confirmed: true,
                },
                &CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(
            outcome,
            MutationOutcome::Applied {
                paths: vec![target]
            }
        );
        assert_eq!(fs::read(fixture.work().join("selected")).unwrap(), expected);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn discard_preserves_symbolic_git_refs() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("tracked", b"committed data\n");
    fixture.git_in_work(&["add", "tracked"]);
    fixture.commit("base");

    let git_dir = fixture.work().join(".git");
    let head = git_dir.join("HEAD");
    let remote_head = git_dir.join("refs/remotes/origin/HEAD");
    fs::remove_file(&head).unwrap();
    fs::create_dir_all(remote_head.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink("refs/heads/main", &head).unwrap();
    std::os::unix::fs::symlink("refs/heads/main", &remote_head).unwrap();
    assert_eq!(
        fixture.git_in_work(&["symbolic-ref", "HEAD"]),
        b"refs/heads/main\n"
    );
    assert_eq!(
        fixture.git_in_work(&["symbolic-ref", "refs/remotes/origin/HEAD"]),
        b"refs/heads/main\n"
    );

    fixture.write("tracked", b"staged data\n");
    fixture.git_in_work(&["add", "tracked"]);
    fixture.write("tracked", b"working edit\n");
    fixture.write("untracked", b"scratch data\n");
    let service = fixture.service();
    for (tracked, untracked, expected) in [
        (Vec::new(), vec![path("untracked")], path("untracked")),
        (
            vec![PathSelection::new(path("tracked"))],
            Vec::new(),
            path("tracked"),
        ),
    ] {
        let outcome = Index::new(&service)
            .discard(
                &DiscardRequest {
                    worktree: fixture.work(),
                    tracked,
                    untracked,
                    confirmed: true,
                },
                &CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(
            outcome,
            MutationOutcome::Applied {
                paths: vec![expected]
            }
        );
    }
    assert!(!fixture.work().join("untracked").exists());
    assert_eq!(
        fs::read(fixture.work().join("tracked")).unwrap(),
        b"staged data\n"
    );
    for reference in [head, remote_head] {
        assert_eq!(
            fs::read_link(reference).unwrap(),
            Path::new("refs/heads/main")
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn discard_reads_sparse_index_trees_even_after_the_patterns_are_removed() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    for directory in ["inside", "outside"] {
        fs::create_dir(fixture.work().join(directory)).unwrap();
    }
    fixture.write("inside/selected", b"inside");
    fixture.write("outside/tracked", b"tracked");
    fixture.git_in_work(&["add", "inside", "outside"]);
    fixture.commit("base");
    fixture.git_in_work(&[
        "sparse-checkout",
        "set",
        "--cone",
        "--sparse-index",
        "inside",
    ]);
    let sparse = fixture.git_in_work(&["ls-files", "--sparse", "--stage", "--", "outside/"]);
    assert!(sparse.starts_with(b"040000 "));
    fs::remove_file(fixture.work().join(".git/info/sparse-checkout")).unwrap();
    fs::create_dir(fixture.work().join("outside")).unwrap();
    fixture.write("outside/tracked", b"working edits");

    let target = path("outside/tracked");
    let outcome = Index::new(&fixture.service())
        .discard(
            &DiscardRequest {
                worktree: fixture.work(),
                tracked: Vec::new(),
                untracked: vec![target.clone()],
                confirmed: true,
            },
            &CancellationToken::new(),
        )
        .unwrap();
    assert!(
        matches!(&outcome, MutationOutcome::NotApplied {
            failure: MutationFailure::Path { path, reason }
        } if *path == target && reason.contains("tracked now")),
        "expected Git to identify the file as tracked, got {outcome:?}"
    );
    assert_eq!(
        fs::read(fixture.work().join("outside/tracked")).unwrap(),
        b"working edits"
    );
    fixture.write("inside/selected", b"visible worktree edits");
    let inside = path("inside/selected");
    let outcome = Index::new(&fixture.service())
        .discard(
            &DiscardRequest {
                worktree: fixture.work(),
                tracked: vec![PathSelection::new(inside.clone())],
                untracked: vec![target],
                confirmed: true,
            },
            &CancellationToken::new(),
        )
        .unwrap();
    assert!(
        matches!(outcome, MutationOutcome::PartiallyApplied { paths, .. } if paths == [inside])
    );
    assert_eq!(
        fs::read(fixture.work().join("inside/selected")).unwrap(),
        b"inside"
    );
    assert_eq!(
        fs::read(fixture.work().join("outside/tracked")).unwrap(),
        b"working edits"
    );
}

#[test]
fn discard_restores_tracked_content_with_linked_git_locator_files() {
    use std::os::unix::fs::symlink;

    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("tracked.txt", b"committed\n");
    fixture.git_in_work(&["add", "tracked.txt"]);
    fixture.commit("initial");
    let worktree = fixture.root.path().join("linked");
    fixture.git_in_work(&[
        "worktree".as_ref(),
        "add".as_ref(),
        "--detach".as_ref(),
        worktree.as_os_str(),
    ]);
    let admin = fixture.run(&worktree, &["rev-parse", "--absolute-git-dir"]);
    let admin = PathBuf::from(String::from_utf8(admin).unwrap().trim_end_matches('\n'));

    for (name, directory) in [(".git", worktree.as_path()), ("commondir", admin.as_path())] {
        let source = directory.join(name);
        let target = fixture.root.path().join(format!("linked-{name}"));
        fs::rename(&source, &target).unwrap();
        symlink(target, source).unwrap();
    }
    let index = admin.join("linked-index");
    fs::rename(admin.join("index"), &index).unwrap();
    symlink("linked-index", admin.join("index")).unwrap();
    fs::write(worktree.join("tracked.txt"), b"keep staged\n").unwrap();
    fixture.run(&worktree, &["add", "tracked.txt"]);
    let before = fs::read(&index).unwrap();
    fs::write(worktree.join("tracked.txt"), b"discard this\n").unwrap();

    let outcome = Index::new(&fixture.service())
        .discard(
            &DiscardRequest {
                worktree: worktree.clone(),
                tracked: vec![PathSelection::new(path("tracked.txt"))],
                untracked: Vec::new(),
                confirmed: true,
            },
            &CancellationToken::new(),
        )
        .unwrap();
    assert_eq!(
        outcome,
        MutationOutcome::Applied {
            paths: vec![path("tracked.txt")]
        }
    );
    assert_eq!(
        fs::read(worktree.join("tracked.txt")).unwrap(),
        b"keep staged\n"
    );
    assert_eq!(fs::read(&index).unwrap(), before);
    assert!(!index.with_extension("lock").exists());

    fs::write(worktree.join("draft.txt"), b"keep this draft").unwrap();
    for target in ["missing/", "missing/.", "missing/.."] {
        fs::remove_file(admin.join("index")).unwrap();
        symlink(target, admin.join("index")).unwrap();
        let refused = Index::new(&fixture.service()).discard(
            &DiscardRequest {
                worktree: worktree.clone(),
                tracked: Vec::new(),
                untracked: vec![path("draft.txt")],
                confirmed: true,
            },
            &CancellationToken::new(),
        );
        assert!(refused.is_err(), "{target}");
        assert_eq!(
            fs::read(worktree.join("draft.txt")).unwrap(),
            b"keep this draft"
        );
    }
}

#[test]
fn discard_refuses_retargeted_linked_worktree_metadata() {
    struct RetargetGitfile {
        locator: PathBuf,
        target: PathBuf,
        indirect: bool,
    }

    fn write_gitfile(path: &Path, target: &Path) {
        let mut contents = b"gitdir: ".to_vec();
        contents.extend_from_slice(target.as_os_str().as_encoded_bytes());
        contents.push(b'\n');
        fs::write(path, contents).unwrap();
    }

    impl ProcessExecutor for RetargetGitfile {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let output = SystemProcessExecutor.execute(&isolate(command.clone()), cancellation)?;
            if command.arguments.iter().any(|arg| arg == "ls-files") {
                if self.indirect {
                    fs::remove_file(&self.locator).unwrap();
                    std::os::unix::fs::symlink(&self.target, &self.locator).unwrap();
                } else {
                    let replacement = self.locator.with_extension("replacement");
                    write_gitfile(&replacement, &self.target);
                    fs::rename(replacement, &self.locator).unwrap();
                }
            }
            Ok(output)
        }
    }

    for (indirect, link_to_file) in [(false, false), (true, false), (false, true)] {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        fixture.write("draft.txt", b"tracked in the main checkout");
        fixture.git_in_work(&["add", "draft.txt"]);
        fixture.commit("base");
        let linked = fixture.root.path().join("linked");
        fixture.git_in_work(&[
            OsStr::new("worktree"),
            OsStr::new("add"),
            OsStr::new("--detach"),
            linked.as_os_str(),
        ]);
        fixture.run(&linked, &["rm", "--cached", "draft.txt"]);
        fs::write(linked.join("draft.txt"), b"linked work to keep").unwrap();
        let gitfile = linked.join(".git");
        let locator = if indirect {
            let admin = fixture.run(&linked, &["rev-parse", "--absolute-git-dir"]);
            let admin = PathBuf::from(String::from_utf8(admin).unwrap().trim());
            let alias = linked.join("admin-alias");
            std::os::unix::fs::symlink(admin, &alias).unwrap();
            write_gitfile(&gitfile, Path::new("admin-alias"));
            alias
        } else if link_to_file {
            let target = fixture.root.path().join("linked-gitfile");
            fs::rename(&gitfile, &target).unwrap();
            std::os::unix::fs::symlink(&target, &gitfile).unwrap();
            target
        } else {
            gitfile
        };
        let service = RepositoryService::new(
            &fixture.git,
            Arc::new(RetargetGitfile {
                locator,
                target: fixture.work().join(".git"),
                indirect,
            }),
        );
        let outcome = Index::new(&service)
            .discard(
                &DiscardRequest {
                    worktree: linked.clone(),
                    tracked: Vec::new(),
                    untracked: vec![path("draft.txt")],
                    confirmed: true,
                },
                &CancellationToken::new(),
            )
            .unwrap();

        assert!(matches!(outcome, MutationOutcome::NotApplied { .. }));
        assert_eq!(
            fs::read(linked.join("draft.txt")).unwrap(),
            b"linked work to keep"
        );
    }
}

#[test]
fn discard_preserves_gits_repository_ownership_check() {
    use cagents::repository::RepositoryError;

    struct DifferentOwner;

    impl ProcessExecutor for DifferentOwner {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            SystemProcessExecutor.execute(
                &isolate(command.clone()).env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "true"),
                cancellation,
            )
        }
    }

    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("draft.txt", b"keep this draft");
    let service = RepositoryService::new(&fixture.git, Arc::new(DifferentOwner));
    let result = Index::new(&service).discard(
        &DiscardRequest {
            worktree: fixture.work(),
            tracked: Vec::new(),
            untracked: vec![path("draft.txt")],
            confirmed: true,
        },
        &CancellationToken::new(),
    );
    assert!(matches!(result, Err(RepositoryError::Process(failure))
        if String::from_utf8_lossy(&failure.stderr).contains("dubious ownership")));
    assert_eq!(
        fs::read(fixture.work().join("draft.txt")).unwrap(),
        b"keep this draft"
    );
}

/// Both main and linked worktrees must hold their own index lock, so an
/// external Git client cannot stage a selected file after classification.
#[test]
fn discard_blocks_external_staging_under_the_correct_worktree_index_lock() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct TryStageDuringDiscard {
        attempted: AtomicBool,
        worktree: PathBuf,
        index_lock: PathBuf,
        retarget: Option<(PathBuf, PathBuf)>,
    }
    impl ProcessExecutor for TryStageDuringDiscard {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let output = SystemProcessExecutor.execute(&isolate(command.clone()), cancellation)?;
            if command.arguments.iter().any(|arg| arg == "ls-files")
                && !self.attempted.swap(true, Ordering::Relaxed)
            {
                assert!(output.success);
                assert!(output.stdout.is_empty());
                assert!(
                    self.index_lock.is_file(),
                    "discard must hold this index lock"
                );
                let stage = CommandSpec::new(&command.program)
                    .args([OsString::from("-C"), self.worktree.as_os_str().to_owned()])
                    .args(["add", "--", "selected.txt"]);
                let refused = SystemProcessExecutor.execute(&isolate(stage), cancellation)?;
                assert!(
                    !refused.success,
                    "external staging crossed the classification/unlink fence"
                );
                assert!(String::from_utf8_lossy(&refused.stderr).contains("index.lock"));
                if let Some((link, target)) = &self.retarget {
                    fs::remove_file(link).unwrap();
                    std::os::unix::fs::symlink(target, link).unwrap();
                }
            }
            Ok(output)
        }
    }

    for (linked, index_link, retarget) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        (true, true, true),
    ] {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        fixture.write("tracked.txt", b"committed\n");
        fixture.git_in_work(&["add", "tracked.txt"]);
        fixture.commit("initial");
        let worktree = if linked {
            let linked = fixture.root.path().join("linked");
            fixture.git_in_work(&[
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("-b"),
                OsStr::new("linked"),
                linked.as_os_str(),
            ]);
            linked
        } else {
            fixture.work()
        };
        fs::write(
            worktree.join("selected.txt"),
            b"selected untracked content\n",
        )
        .unwrap();
        let index = fixture.run(
            &worktree,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        );
        let index = PathBuf::from(String::from_utf8(index).unwrap().trim());
        let locked_index = if index_link {
            let target = fixture.root.path().join("linked-index");
            fs::rename(&index, &target).unwrap();
            std::os::unix::fs::symlink(&target, &index).unwrap();
            target
        } else {
            index.clone()
        };
        let mut lock_name = locked_index.as_os_str().to_owned();
        lock_name.push(".lock");
        let index_lock = PathBuf::from(lock_name);
        let retarget_to = retarget.then(|| {
            let target = fixture.root.path().join("replacement-index");
            fs::copy(&locked_index, &target).unwrap();
            (index.clone(), target)
        });
        let foreign_main_lock = fixture.work().join(".git/index.lock");
        if linked {
            assert_ne!(index_lock, foreign_main_lock);
            fs::write(&foreign_main_lock, b"main worktree writer").unwrap();
        }
        let executor = Arc::new(TryStageDuringDiscard {
            attempted: AtomicBool::new(false),
            worktree: worktree.clone(),
            index_lock: index_lock.clone(),
            retarget: retarget_to,
        });
        let service = RepositoryService::new(&fixture.git, Arc::clone(&executor));
        let outcome = Index::new(&service)
            .discard(
                &DiscardRequest {
                    worktree: worktree.clone(),
                    tracked: Vec::new(),
                    untracked: vec![path("selected.txt")],
                    confirmed: true,
                },
                &CancellationToken::new(),
            )
            .unwrap();
        assert!(executor.attempted.load(Ordering::Relaxed));
        if retarget {
            assert!(matches!(outcome, MutationOutcome::NotApplied { .. }));
            assert!(worktree.join("selected.txt").is_file());
            assert!(!index_lock.exists());
            assert_eq!(
                fs::read(&foreign_main_lock).unwrap(),
                b"main worktree writer"
            );
            continue;
        }
        assert_eq!(
            outcome,
            MutationOutcome::Applied {
                paths: vec![path("selected.txt")]
            }
        );
        assert!(!worktree.join("selected.txt").exists());
        assert!(!index_lock.exists(), "the owned lock must be released");
        assert!(
            !fs::read_dir(index.parent().unwrap())
                .unwrap()
                .any(|entry| entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".cagents-tmp-"))
        );
        if linked {
            assert_eq!(
                fs::read(&foreign_main_lock).unwrap(),
                b"main worktree writer"
            );
            fs::remove_file(&foreign_main_lock).unwrap();
        }
        fs::write(worktree.join("after.txt"), b"later stage\n").unwrap();
        fixture.run(&worktree, &["add", "after.txt"]);
    }
}

#[test]
fn symlinked_worktree_discard_keeps_using_the_original_index_after_retargeting() {
    struct RetargetDuringClassification {
        alias: PathBuf,
        target: PathBuf,
    }
    impl ProcessExecutor for RetargetDuringClassification {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            if command.arguments.iter().any(|arg| arg == "ls-files") {
                fs::remove_file(&self.alias).unwrap();
                std::os::unix::fs::symlink(&self.target, &self.alias).unwrap();
            }
            SystemProcessExecutor.execute(&isolate(command.clone()), cancellation)
        }
    }

    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("base.txt", b"base\n");
    fixture.git_in_work(&["add", "base.txt"]);
    fixture.commit("initial");
    let linked = fixture.root.path().join("linked");
    fixture.git_in_work(&[
        OsStr::new("worktree"),
        OsStr::new("add"),
        OsStr::new("-b"),
        OsStr::new("linked"),
        linked.as_os_str(),
    ]);
    fixture.write("draft.txt", b"untracked in the original checkout\n");
    fs::write(linked.join("draft.txt"), b"tracked in the other checkout\n").unwrap();
    fixture.run(&linked, &["add", "draft.txt"]);
    let alias = fixture.root.path().join("work-alias");
    std::os::unix::fs::symlink(fixture.work(), &alias).unwrap();
    let service = RepositoryService::new(
        &fixture.git,
        Arc::new(RetargetDuringClassification {
            alias: alias.clone(),
            target: linked.clone(),
        }),
    );

    let outcome = Index::new(&service)
        .discard(
            &DiscardRequest {
                worktree: alias.clone(),
                tracked: Vec::new(),
                untracked: vec![path("draft.txt")],
                confirmed: true,
            },
            &CancellationToken::new(),
        )
        .unwrap();
    assert_eq!(
        outcome,
        MutationOutcome::Applied {
            paths: vec![path("draft.txt")]
        }
    );
    assert_eq!(fs::read_link(alias).unwrap(), linked);
    assert!(!fixture.work().join("draft.txt").exists());
    assert_eq!(
        fs::read(linked.join("draft.txt")).unwrap(),
        b"tracked in the other checkout\n"
    );
    assert!(!fixture.work().join(".git/index.lock").exists());
}

#[test]
fn discard_refuses_foreign_index_lock_and_releases_its_lock_after_path_refusal() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("selected.txt", b"keep while locked\n");
    let index_lock = fixture.work().join(".git/index.lock");
    fs::write(&index_lock, b"foreign writer evidence").unwrap();
    let request = DiscardRequest {
        worktree: fixture.work(),
        tracked: Vec::new(),
        untracked: vec![path("selected.txt")],
        confirmed: true,
    };
    let outcome = Index::new(&fixture.service())
        .discard(&request, &CancellationToken::new())
        .unwrap();
    assert!(
        matches!(&outcome, MutationOutcome::NotApplied { failure }
            if failure.to_string().contains(index_lock.to_str().unwrap())),
        "contention must identify the actual lock path: {outcome:?}"
    );
    assert_eq!(fs::read(&index_lock).unwrap(), b"foreign writer evidence");
    assert_eq!(
        fs::read(fixture.work().join("selected.txt")).unwrap(),
        b"keep while locked\n"
    );
    fs::remove_file(&index_lock).unwrap();
    fs::create_dir(fixture.work().join("directory")).unwrap();
    let mut refused = request;
    refused.untracked = vec![path("directory")];
    let outcome = Index::new(&fixture.service())
        .discard(&refused, &CancellationToken::new())
        .unwrap();
    assert!(matches!(outcome, MutationOutcome::NotApplied { .. }));
    assert!(fixture.work().join("directory").is_dir());
    assert!(!index_lock.exists());
    assert!(
        !fs::read_dir(fixture.work().join(".git"))
            .unwrap()
            .any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".cagents-tmp-"))
    );
}

#[test]
fn discard_cancelled_after_classification_keeps_files_and_releases_the_index_lock() {
    struct CancelAfterClassification;
    impl ProcessExecutor for CancelAfterClassification {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let output = SystemProcessExecutor.execute(&isolate(command.clone()), cancellation)?;
            if command.arguments.iter().any(|arg| arg == "ls-files") {
                cancellation.cancel();
            }
            Ok(output)
        }
    }
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("first.txt", b"first untracked\n");
    fixture.write("second.txt", b"second untracked\n");
    let service = RepositoryService::new(&fixture.git, Arc::new(CancelAfterClassification));
    let cancellation = CancellationToken::new();
    let outcome = Index::new(&service)
        .discard(
            &DiscardRequest {
                worktree: fixture.work(),
                tracked: Vec::new(),
                untracked: vec![path("first.txt"), path("second.txt")],
                confirmed: true,
            },
            &cancellation,
        )
        .unwrap();
    assert!(cancellation.is_cancelled());
    assert!(
        matches!(outcome, MutationOutcome::NotApplied { failure: MutationFailure::Path { reason, .. } } if reason.contains("cancelled"))
    );
    assert_eq!(
        fs::read(fixture.work().join("first.txt")).unwrap(),
        b"first untracked\n"
    );
    assert_eq!(
        fs::read(fixture.work().join("second.txt")).unwrap(),
        b"second untracked\n"
    );
    assert!(!fixture.work().join(".git/index.lock").exists());
}

#[test]
fn mixed_discard_retains_accounting_and_foreign_lock_evidence() {
    #[derive(Clone, Copy)]
    enum Intervention {
        AcquireAfterRestore,
        ReplaceAfterClassification,
        ModifyAfterClassification,
    }
    struct InterfereWithLock {
        index_lock: PathBuf,
        intervention: Intervention,
    }
    impl ProcessExecutor for InterfereWithLock {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let output = SystemProcessExecutor.execute(&isolate(command.clone()), cancellation)?;
            let has_arg = |name: &str| command.arguments.iter().any(|arg| arg == name);
            let trigger = match self.intervention {
                Intervention::AcquireAfterRestore => has_arg("restore"),
                _ => has_arg("ls-files") && has_arg("-t"),
            };
            if output.success && trigger {
                if matches!(self.intervention, Intervention::ReplaceAfterClassification) {
                    fs::remove_file(&self.index_lock).unwrap();
                }
                fs::write(&self.index_lock, b"foreign lock evidence").unwrap();
            }
            Ok(output)
        }
    }
    for intervention in [
        Intervention::AcquireAfterRestore,
        Intervention::ReplaceAfterClassification,
        Intervention::ModifyAfterClassification,
    ] {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        fixture.write("tracked.txt", b"committed\n");
        fixture.git_in_work(&["add", "tracked.txt"]);
        fixture.commit("initial");
        fixture.write("tracked.txt", b"uncommitted tracked edits\n");
        fixture.write("selected.txt", b"untracked content to keep\n");
        let index_lock = fixture.work().join(".git/index.lock");
        let service = RepositoryService::new(
            &fixture.git,
            Arc::new(InterfereWithLock {
                index_lock: index_lock.clone(),
                intervention,
            }),
        );
        let outcome = Index::new(&service)
            .discard(
                &DiscardRequest {
                    worktree: fixture.work(),
                    tracked: vec![PathSelection::new(path("tracked.txt"))],
                    untracked: vec![path("selected.txt")],
                    confirmed: true,
                },
                &CancellationToken::new(),
            )
            .unwrap();
        let MutationOutcome::PartiallyApplied { paths, failures } = outcome else {
            panic!("tracked restore must stay known: {outcome:?}");
        };
        assert_eq!(paths, vec![path("tracked.txt")]);
        assert!(failures.iter().any(|failure| matches!(failure,
            MutationFailure::Path { path: refused, .. } if *refused == path("selected.txt"))));
        assert_eq!(
            fs::read(fixture.work().join("tracked.txt")).unwrap(),
            b"committed\n"
        );
        assert_eq!(
            fs::read(fixture.work().join("selected.txt")).unwrap(),
            b"untracked content to keep\n"
        );
        assert_eq!(fs::read(&index_lock).unwrap(), b"foreign lock evidence");
        assert!(
            !fs::read_dir(fixture.work().join(".git"))
                .unwrap()
                .any(|entry| entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".cagents-tmp-"))
        );
    }
}

#[test]
fn slash_path_without_configured_fetch_url_is_not_a_remote_argument() {
    for push_url in [None, Some("https://example.invalid/push.git")] {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        fixture.write("a.txt", b"initial\n");
        fixture.git_in_work(&["add", "a.txt"]);
        fixture.commit("initial");
        // A pushurl alone does not configure a fetch destination: Git still
        // falls back to interpreting the remote name as a local path.
        if let Some(push_url) = push_url {
            fixture.git_in_work(&["config", "remote.te/am.pushurl", push_url]);
        }
        // This is a real bare repository Git would accept as a relative target.
        fixture.run(&fixture.work(), &["init", "--bare", "te/am"]);
        let service = fixture.service();
        let cancellation = CancellationToken::new();
        let request = PushRequest {
            worktree: fixture.work(),
            branch: ValidatedBranchName::parse("main").unwrap(),
            target: PushTarget::SetUpstream {
                remote: "te/am".into(),
                remote_branch: ValidatedBranchName::parse("main").unwrap(),
            },
        };
        assert!(matches!(
            service.push(&request, &cancellation),
            Err(cagents::repository::RepositoryError::Validation(
                cagents::repository::ValidationError::InvalidRemote(_)
            ))
        ));
        assert!(matches!(
            service.remote_ref_oid(
                &fixture.work(),
                "te/am",
                &RemoteSideRef::parse("refs/heads/main").unwrap(),
                &cancellation,
            ),
            Err(cagents::repository::RepositoryError::Validation(
                cagents::repository::ValidationError::InvalidRemote(_)
            ))
        ));
        assert!(
            fixture
                .run(&fixture.work().join("te/am"), &["for-each-ref"])
                .is_empty()
        );
    }
}

#[test]
fn remote_ref_lookup_requires_the_exact_name_and_retains_tag_object_ids() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let published = publish_main(&fixture);
    fixture.write("other.txt", b"another commit\n");
    fixture.git_in_work(&["add", "other.txt"]);
    let other = fixture.commit("nested branch");
    fixture.git_in_work(&["push", "origin", "HEAD:refs/heads/a/refs/heads/main"]);
    let listing = fixture.text(&["ls-remote", "origin", "refs/heads/main"]);
    assert!(listing.starts_with(other.as_str()), "{listing}");
    let requested = RemoteSideRef::parse("refs/heads/main").unwrap();
    let service = fixture.service();
    assert_eq!(
        service
            .remote_ref_oid(
                &fixture.work(),
                "origin",
                &requested,
                &CancellationToken::new()
            )
            .unwrap(),
        Some(published),
        "an earlier suffix match must not replace the exact branch"
    );
    fixture.run(&fixture.origin(), &["update-ref", "-d", "refs/heads/main"]);
    assert_eq!(
        service
            .remote_ref_oid(
                &fixture.work(),
                "origin",
                &requested,
                &CancellationToken::new()
            )
            .unwrap(),
        None,
        "suffix-only matches must not invent the requested branch"
    );
    fixture.git_in_work(&["tag", "-a", "v1", "-m", "annotated"]);
    fixture.git_in_work(&["push", "origin", "refs/tags/v1"]);
    let tag = Oid::parse_object(fixture.text(&["rev-parse", "refs/tags/v1"])).unwrap();
    assert_ne!(tag, other);
    assert_eq!(
        service
            .remote_ref_oid(
                &fixture.work(),
                "origin",
                &RemoteSideRef::parse("refs/tags/v1").unwrap(),
                &CancellationToken::new(),
            )
            .unwrap(),
        Some(tag),
        "an annotated tag lookup returns its tag object rather than its peeled commit"
    );
}

#[test]
fn ambiguous_push_reconciliation_uses_push_urls_and_git_url_rewrites() {
    for configuration in 0..3 {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        let first = publish_main(&fixture);
        let push = fixture.root.path().join("push.git");
        fixture.run(
            fixture.root.path(),
            &[
                "clone",
                "--bare",
                fixture.origin().to_str().unwrap(),
                push.to_str().unwrap(),
            ],
        );
        if configuration != 0 {
            fixture.git_in_work(&["remote", "set-url", "origin", "rewrite:repository"]);
            let fetch_key = format!("url.{}.insteadOf", fixture.origin().display());
            let push_key = format!("url.{}.pushInsteadOf", push.display());
            fixture.git_in_work(&["config", &fetch_key, "rewrite:repository"]);
            fixture.git_in_work(&["config", &push_key, "rewrite:repository"]);
            if configuration == 2 {
                let unmatched = fixture.root.path().join("unmatched-fetch.git");
                fixture.git_in_work(&[
                    "config",
                    "--add",
                    "remote.origin.url",
                    unmatched.to_str().unwrap(),
                ]);
                assert_eq!(
                    fixture.text(&["remote", "get-url", "--push", "--all", "origin"]),
                    push.to_str().unwrap()
                );
            }
        } else {
            fixture.git_in_work(&[
                "remote",
                "set-url",
                "--push",
                "origin",
                push.to_str().unwrap(),
            ]);
        }
        fixture.write("second.txt", b"second\n");
        fixture.git_in_work(&["add", "second.txt"]);
        let second = fixture.commit("second");
        let service = RepositoryService::new(
            &fixture.git,
            Arc::new(AmbiguousPushExecutor(SystemProcessExecutor)),
        );
        let request = PushRequest {
            worktree: fixture.work(),
            branch: ValidatedBranchName::parse("main").unwrap(),
            target: PushTarget::Upstream {
                remote: "origin".into(),
                remote_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
            },
        };
        let outcome = service.push(&request, &CancellationToken::new()).unwrap();
        assert!(
            matches!(outcome, PushOutcome::Pushed { ref oid, .. } if *oid == second),
            "{outcome:?}"
        );
        assert_eq!(remote_oid(&fixture, "refs/heads/main"), first);
        assert_eq!(
            String::from_utf8(fixture.run(&push, &["rev-parse", "refs/heads/main"]))
                .unwrap()
                .trim(),
            second.as_str()
        );

        // The fetch endpoint now has the desired commit, while the push
        // endpoint is missing. That fetch evidence cannot prove a push.
        // The mixed-rewrite fixture has multiple fetch URLs: reset all of them.
        fixture.git_in_work(&[
            "config",
            "--replace-all",
            "remote.origin.url",
            fixture.origin().to_str().unwrap(),
        ]);
        fixture.git_in_work(&[
            "remote",
            "set-url",
            "--push",
            "origin",
            fixture.origin().to_str().unwrap(),
        ]);
        fixture.git_in_work(&["push", "origin", "refs/heads/main:refs/heads/main"]);
        let missing = fixture.root.path().join("missing-push.git");
        fixture.git_in_work(&[
            "remote",
            "set-url",
            "--push",
            "origin",
            missing.to_str().unwrap(),
        ]);
        let outcome = service.push(&request, &CancellationToken::new()).unwrap();
        assert!(
            matches!(outcome, PushOutcome::OutcomeUnknown { .. }),
            "{outcome:?}"
        );
        assert_eq!(remote_oid(&fixture, "refs/heads/main"), second);
        assert!(!missing.exists());
    }
}

#[test]
fn ambiguous_push_requires_the_ref_at_every_configured_push_destination() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    publish_main(&fixture);
    let first_push = fixture.root.path().join("first-push.git");
    let second_push = fixture.root.path().join("second-push.git");
    for destination in [&first_push, &second_push] {
        fixture.run(
            fixture.root.path(),
            &[
                "clone",
                "--bare",
                fixture.origin().to_str().unwrap(),
                destination.to_str().unwrap(),
            ],
        );
        fixture.git_in_work(&[
            "config",
            "--add",
            "remote.origin.pushurl",
            destination.to_str().unwrap(),
        ]);
    }
    fixture.write("second.txt", b"second\n");
    fixture.git_in_work(&["add", "second.txt"]);
    let second = fixture.commit("second");
    let service = RepositoryService::new(
        &fixture.git,
        Arc::new(AmbiguousPushExecutor(SystemProcessExecutor)),
    );
    let request = PushRequest {
        worktree: fixture.work(),
        branch: ValidatedBranchName::parse("main").unwrap(),
        target: PushTarget::Upstream {
            remote: "origin".into(),
            remote_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
        },
    };
    let outcome = service.push(&request, &CancellationToken::new()).unwrap();
    assert!(
        matches!(outcome, PushOutcome::Pushed { ref oid, .. } if *oid == second),
        "{outcome:?}"
    );
    for destination in [&first_push, &second_push] {
        assert_eq!(
            String::from_utf8(fixture.run(destination, &["rev-parse", "refs/heads/main"]))
                .unwrap()
                .trim(),
            second.as_str()
        );
    }
    let missing = fixture.root.path().join("missing-push.git");
    fixture.git_in_work(&[
        "remote",
        "set-url",
        "--push",
        "origin",
        missing.to_str().unwrap(),
        second_push.to_str().unwrap(),
    ]);
    let outcome = service.push(&request, &CancellationToken::new()).unwrap();
    assert!(
        matches!(outcome, PushOutcome::OutcomeUnknown { .. }),
        "the first destination alone cannot prove success: {outcome:?}"
    );
    assert!(!missing.exists());
}

#[test]
fn ambiguous_push_resolves_chained_rewrites_once_and_preserves_inherited_config() {
    const CHILD: &str = "CAGENTS_TEST_PUSH_ALIAS_ENV";
    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &test_name!(
                    ambiguous_push_resolves_chained_rewrites_once_and_preserves_inherited_config
                ),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_0", "protocol.allow")
            .env("GIT_CONFIG_VALUE_0", "never")
            .env("GIT_CONFIG_KEY_1", "protocol.file.allow")
            .env("GIT_CONFIG_VALUE_1", "always")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "isolated URL alias test failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let published = publish_main(&fixture);
    let actual_push = fixture.root.path().join("first=push.git");
    fixture.git_in_work(&["remote", "set-url", "origin", "rewrite:repository"]);
    fixture.git_in_work(&[
        "config",
        &format!("url.{}.insteadOf", actual_push.display()),
        "rewrite:repository",
    ]);
    fixture.git_in_work(&[
        "config",
        &format!("url.{}.insteadOf", fixture.origin().display()),
        actual_push.to_str().unwrap(),
    ]);
    assert_eq!(
        fixture.text(&["remote", "get-url", "--push", "origin"]),
        actual_push.to_str().unwrap()
    );
    assert!(
        fixture
            .text(&[
                "ls-remote",
                actual_push.to_str().unwrap(),
                "refs/heads/main"
            ])
            .starts_with(published.as_str()),
        "ordinary lookup of the resolved URL applies the second rewrite"
    );
    let service = RepositoryService::new(
        &fixture.git,
        Arc::new(AmbiguousPushExecutor(SystemProcessExecutor)),
    );
    let request = PushRequest {
        worktree: fixture.work(),
        branch: ValidatedBranchName::parse("main").unwrap(),
        target: PushTarget::Upstream {
            remote: "origin".into(),
            remote_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
        },
    };
    let outcome = service.push(&request, &CancellationToken::new()).unwrap();
    assert!(
        matches!(outcome, PushOutcome::OutcomeUnknown { .. }),
        "second-rewrite evidence must not prove a failed actual destination: {outcome:?}"
    );
    assert!(!actual_push.exists());

    fixture.run(
        fixture.root.path(),
        &[
            "clone",
            "--bare",
            fixture.origin().to_str().unwrap(),
            actual_push.to_str().unwrap(),
        ],
    );
    fixture.run(&fixture.origin(), &["update-ref", "-d", "refs/heads/main"]);
    let outcome = service.push(&request, &CancellationToken::new()).unwrap();
    assert!(
        matches!(outcome, PushOutcome::Pushed { ref oid, .. } if *oid == published),
        "the actual destination with '=' in its path must still reconcile: {outcome:?}"
    );
    assert_eq!(
        String::from_utf8(fixture.run(&actual_push, &["rev-parse", "refs/heads/main"]))
            .unwrap()
            .trim(),
        published.as_str()
    );
    assert!(bare_refs(&fixture).is_empty());
    assert_eq!(
        fixture.text(&["config", "--get", "protocol.allow"]),
        "never"
    );
    assert_eq!(
        fixture.text(&["config", "--get", "protocol.file.allow"]),
        "always"
    );
}
/// Configuration changes after the actual failed push must not be
/// mistaken for evidence from the destination that command tried to update.
#[test]
fn ambiguous_push_refuses_evidence_from_a_retargeted_push_url() {
    struct RetargetAfterFailedPush {
        destination: PathBuf,
        worktree: PathBuf,
    }
    impl ProcessExecutor for RetargetAfterFailedPush {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let output = SystemProcessExecutor.execute(&isolate(command.clone()), cancellation)?;
            if command.arguments.iter().any(|argument| argument == "push") {
                assert!(
                    !output.success,
                    "the actual missing-destination push must fail"
                );
                let retarget = CommandSpec::new(&command.program)
                    .cwd(&self.worktree)
                    .args(["remote", "set-url", "--push", "origin"])
                    .arg(&self.destination);
                let changed =
                    SystemProcessExecutor.execute(&isolate(retarget), &CancellationToken::new())?;
                assert!(changed.success);
                return Err(ProcessFailure {
                    kind: ProcessFailureKind::Cancelled,
                    program: command.program.clone(),
                    exit_code: None,
                    signal: None,
                    stdout: output.stdout,
                    stderr: output.stderr,
                    message: "injected uncertainty after failed push and external config update"
                        .into(),
                    started: true,
                });
            }
            Ok(output)
        }
    }
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let expected = publish_main(&fixture);
    let missing = fixture.root.path().join("actual-missing-push.git");
    fixture.git_in_work(&[
        "remote",
        "set-url",
        "--push",
        "origin",
        missing.to_str().unwrap(),
    ]);
    let service = RepositoryService::new(
        &fixture.git,
        Arc::new(RetargetAfterFailedPush {
            destination: fixture.origin(),
            worktree: fixture.work(),
        }),
    );
    let outcome = service
        .push(
            &PushRequest {
                worktree: fixture.work(),
                branch: ValidatedBranchName::parse("main").unwrap(),
                target: PushTarget::Upstream {
                    remote: "origin".into(),
                    remote_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
                },
            },
            &CancellationToken::new(),
        )
        .unwrap();
    assert!(
        matches!(outcome, PushOutcome::OutcomeUnknown { .. }),
        "{outcome:?}"
    );
    assert!(!missing.exists());
    assert_eq!(remote_oid(&fixture, "refs/heads/main"), expected);
    assert_eq!(
        fixture.text(&["remote", "get-url", "--push", "origin"]),
        fixture.origin().to_str().unwrap()
    );
}
/// A source advanced while Git starts cannot be reported as its previous OID.
/// First-publish still records the requested configured remote and branch.
#[test]
fn successful_push_refuses_a_changed_source_oid_and_preserves_first_publish() {
    struct MoveSourceBeforePush {
        worktree: PathBuf,
        before: Oid,
        after: Oid,
    }
    impl ProcessExecutor for MoveSourceBeforePush {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let is_push = command.arguments.iter().any(|argument| argument == "push");
            if is_push {
                let update = CommandSpec::new(&command.program)
                    .cwd(&self.worktree)
                    .args([
                        "update-ref",
                        "refs/heads/main",
                        self.after.as_str(),
                        self.before.as_str(),
                    ]);
                let changed = SystemProcessExecutor.execute(&isolate(update), cancellation)?;
                assert!(changed.success);
            }
            let output = SystemProcessExecutor.execute(&isolate(command.clone()), cancellation)?;
            if is_push {
                assert!(
                    output.success,
                    "the actual push of the externally advanced branch succeeds"
                );
            }
            Ok(output)
        }
    }
    for sets_upstream in [false, true] {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        let before = publish_main(&fixture);
        fixture.write("new-source.txt", b"externally advanced branch\n");
        fixture.git_in_work(&["add", "new-source.txt"]);
        let after = fixture.commit("external source advancement");
        fixture.git_in_work(&["reset", "--hard", before.as_str()]);
        let service = RepositoryService::new(
            &fixture.git,
            Arc::new(MoveSourceBeforePush {
                worktree: fixture.work(),
                before: before.clone(),
                after: after.clone(),
            }),
        );
        let outcome = service
            .push(
                &PushRequest {
                    worktree: fixture.work(),
                    branch: ValidatedBranchName::parse("main").unwrap(),
                    target: if sets_upstream {
                        PushTarget::SetUpstream {
                            remote: "origin".into(),
                            remote_branch: ValidatedBranchName::parse("published-race").unwrap(),
                        }
                    } else {
                        PushTarget::Upstream {
                            remote: "origin".into(),
                            remote_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
                        }
                    },
                },
                &CancellationToken::new(),
            )
            .unwrap();
        assert!(
            matches!(
                outcome,
                PushOutcome::OutcomeUnknown {
                    failure: MutationFailure::Reconciliation { .. }
                }
            ),
            "{outcome:?}"
        );
        assert_ne!(before, after);
        let destination = if sets_upstream {
            "refs/heads/published-race"
        } else {
            "refs/heads/main"
        };
        assert_eq!(remote_oid(&fixture, destination), after);
        if sets_upstream {
            assert_eq!(fixture.text(&["config", "branch.main.remote"]), "origin");
            assert_eq!(fixture.text(&["config", "branch.main.merge"]), destination);
        }
        assert_eq!(
            fixture.text(&["rev-parse", "refs/heads/main"]),
            after.as_str()
        );
    }

    // A successful push can also be followed by external deletion. A tag at
    // the same OID is not evidence that the captured source branch survived.
    struct RemoveSourceAfterPush {
        worktree: PathBuf,
        source: Oid,
    }
    impl ProcessExecutor for RemoveSourceAfterPush {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let output = SystemProcessExecutor.execute(&isolate(command.clone()), cancellation)?;
            if command.arguments.iter().any(|argument| argument == "push") {
                assert!(output.success, "the real first-publish push succeeds");
                for arguments in [
                    vec![
                        "update-ref",
                        "refs/tags/refs/heads/main",
                        self.source.as_str(),
                    ],
                    vec!["update-ref", "-d", "refs/heads/main", self.source.as_str()],
                ] {
                    let update = CommandSpec::new(&command.program)
                        .cwd(&self.worktree)
                        .args(arguments);
                    let changed = SystemProcessExecutor.execute(&isolate(update), cancellation)?;
                    assert!(changed.success);
                }
            }
            Ok(output)
        }
    }
    let fixture = Fixture::new().expect("Git remains available after the source-race controls");
    let first = publish_main(&fixture);
    fixture.write("a.txt", b"source committed before first publish\n");
    fixture.git_in_work(&["add", "a.txt"]);
    let source = fixture.commit("source later removed externally");
    let service = RepositoryService::new(
        &fixture.git,
        Arc::new(RemoveSourceAfterPush {
            worktree: fixture.work(),
            source: source.clone(),
        }),
    );
    let outcome = service
        .push(
            &PushRequest {
                worktree: fixture.work(),
                branch: ValidatedBranchName::parse("main").unwrap(),
                target: PushTarget::SetUpstream {
                    remote: "origin".into(),
                    remote_branch: ValidatedBranchName::parse("published-after-removal").unwrap(),
                },
            },
            &CancellationToken::new(),
        )
        .unwrap();
    assert!(
        matches!(
            &outcome,
            PushOutcome::OutcomeUnknown {
                failure: MutationFailure::Reconciliation { .. }
            }
        ),
        "a same-OID tag cannot confirm a deleted branch: {outcome:?}"
    );
    assert_eq!(
        bare_refs(&fixture),
        ["refs/heads/main", "refs/heads/published-after-removal"]
    );
    assert_eq!(remote_oid(&fixture, "refs/heads/main"), first);
    assert_eq!(
        remote_oid(&fixture, "refs/heads/published-after-removal"),
        source
    );
    assert_eq!(fixture.text(&["config", "branch.main.remote"]), "origin");
    assert_eq!(
        fixture.text(&["config", "branch.main.merge"]),
        "refs/heads/published-after-removal"
    );
    assert_eq!(
        fixture
            .run_failing_status(
                &fixture.work(),
                &["show-ref", "--verify", "--quiet", "--", "refs/heads/main"]
            )
            .0,
        Some(1)
    );
    assert_eq!(
        fixture.text(&[
            "show-ref",
            "--verify",
            "--hash",
            "--",
            "refs/tags/refs/heads/main"
        ]),
        source.as_str()
    );
    assert_eq!(
        fs::read(fixture.work().join("a.txt")).unwrap(),
        b"source committed before first publish\n"
    );
}

/// Two branches that both changed `f.txt` and `g.txt` from a shared base,
/// with `main` checked out.
fn diverged(fixture: &Fixture) -> (Oid, Oid) {
    fixture.write("f.txt", b"base\n");
    fixture.write("g.txt", b"base\n");
    fixture.commit_all("base");
    fixture.git_in_work(&["checkout", "--quiet", "-b", "side"]);
    fixture.write("f.txt", b"theirs\n");
    fixture.write("g.txt", b"theirs\n");
    let theirs = fixture.commit_all("theirs");
    fixture.git_in_work(&["checkout", "--quiet", "main"]);
    fixture.write("f.txt", b"ours\n");
    fixture.write("g.txt", b"ours\n");
    let ours = fixture.commit_all("ours");
    (ours, theirs)
}

fn operation(fixture: &Fixture) -> Option<InProgressOperation> {
    fixture
        .service()
        .in_progress_operation(&fixture.work(), &CancellationToken::new())
        .expect("operation state")
}

/// The panel names the operation a worktree stopped in, from the state Git
/// leaves behind, and carries the merge message Git prepared without the
/// conflict list it appends as comments.
#[test]
fn snapshot_reports_each_operation_in_progress() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    diverged(&fixture);
    assert_eq!(operation(&fixture), None);
    assert_eq!(fixture.snapshot().operation, None);

    fixture.run_failing(&fixture.work(), &["merge", "--no-edit", "side"]);
    let merge = fixture.snapshot().operation.expect("a merge in progress");
    assert_eq!(merge.kind, OperationKind::Merge);
    assert!(merge.pending_commit);
    assert!(!merge.sequence);
    assert_eq!(merge.message.as_deref(), Some("Merge branch 'side'"));
    fixture.git_in_work(&["merge", "--abort"]);

    fixture.run_failing(&fixture.work(), &["cherry-pick", "side"]);
    let pick = operation(&fixture).expect("a cherry-pick in progress");
    assert_eq!(pick.kind, OperationKind::CherryPick);
    assert!(pick.pending_commit);
    assert_eq!(
        pick.subject.as_deref(),
        Some("theirs"),
        "the subject of the commit being picked"
    );
    assert_eq!(pick.message.as_deref(), Some("theirs"));
    fixture.git_in_work(&["cherry-pick", "--abort"]);

    fixture.git_in_work(&["checkout", "--quiet", "side"]);
    fixture.run_failing(&fixture.work(), &["rebase", "main"]);
    let rebase = operation(&fixture).expect("a rebase in progress");
    assert_eq!(rebase.kind, OperationKind::Rebase);
    assert_eq!(rebase.subject.as_deref(), Some("side"));
    assert_eq!(rebase.progress, Some((1, 1)));
    assert!(
        !rebase.pending_commit,
        "a rebase's steps are committed by --continue, not by a commit"
    );
    assert_eq!(
        rebase.message.as_deref(),
        Some("theirs"),
        "the stopped commit's message, for the commit box"
    );
}

/// A revert that conflicts is reported as a revert.
#[test]
fn snapshot_reports_a_conflicted_revert() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("f.txt", b"one\n");
    fixture.commit_all("one");
    fixture.write("f.txt", b"two\n");
    let two = fixture.commit_all("two");
    fixture.write("f.txt", b"three\n");
    fixture.commit_all("three");
    fixture.run_failing(&fixture.work(), &["revert", "--no-edit", two.as_str()]);
    let revert = operation(&fixture).expect("a revert in progress");
    assert_eq!(revert.kind, OperationKind::Revert);
    assert!(revert.pending_commit);
    assert_eq!(revert.subject.as_deref(), Some("Revert \"two\""));
    assert!(
        revert
            .message
            .as_deref()
            .is_some_and(|message| message.starts_with("Revert \"two\"")),
        "{revert:?}"
    );
}

/// Staging a conflicted file is how Git is told it is resolved, so a file
/// still holding conflict markers is refused, staging nothing, until the
/// user confirms; a resolved one stages as before.
#[test]
fn symlinked_worktree_staging_conflict_markers_needs_confirmation() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    diverged(&fixture);
    fixture.run_failing(&fixture.work(), &["merge", "--no-edit", "side"]);
    fixture.write("g.txt", b"resolved\n");
    let worktree = fixture.root.path().join("work-alias");
    std::os::unix::fs::symlink("work", &worktree).unwrap();
    let request = StageRequest {
        worktree,
        selection: vec![
            PathSelection::new(path("f.txt")),
            PathSelection::new(path("g.txt")),
        ],
    };

    let outcome = Index::new(&fixture.service())
        .stage(&request, &CancellationToken::new())
        .expect("stage");
    assert_eq!(
        outcome,
        MutationOutcome::NotApplied {
            failure: MutationFailure::ConflictMarkers {
                paths: vec![path("f.txt")]
            }
        }
    );
    assert_eq!(
        fixture
            .text(&["ls-files", "--unmerged", "--", "g.txt"])
            .lines()
            .count(),
        3,
        "nothing in the refused selection was staged"
    );

    let outcome = Index::new(&fixture.service())
        .stage_with_conflict_markers(&request, &CancellationToken::new())
        .expect("stage");
    assert!(
        matches!(outcome, MutationOutcome::Applied { .. }),
        "{outcome:?}"
    );
    assert_eq!(fixture.text(&["ls-files", "--unmerged"]), "");
    assert!(
        fixture
            .git_in_work(&["cat-file", "blob", ":f.txt"])
            .starts_with(b"<<<<<<< HEAD\n"),
        "the confirmed stage records the file as it is"
    );
}

/// Abort returns the worktree to the commit and contents it had before the
/// merge began; Continue resumes a rebase once its conflict is resolved.
#[test]
fn abort_restores_the_pre_merge_state_and_continue_finishes_a_rebase() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let (ours, _) = diverged(&fixture);
    fixture.run_failing(&fixture.work(), &["merge", "--no-edit", "side"]);
    let service = fixture.service();
    let cancel = CancellationToken::new();

    // The operation the user saw must be the one aborted.
    let refused = HistoryMutations::new(&service)
        .abort_operation(&fixture.work(), OperationKind::Rebase, &cancel)
        .expect("abort")
        .outcome;
    assert!(
        matches!(refused, MutationOutcome::NotApplied { .. }),
        "{refused:?}"
    );
    assert!(fixture.work().join(".git/MERGE_HEAD").exists());

    let aborted = HistoryMutations::new(&service)
        .abort_operation(&fixture.work(), OperationKind::Merge, &cancel)
        .expect("abort")
        .outcome;
    assert!(
        matches!(aborted, MutationOutcome::Applied { .. }),
        "{aborted:?}"
    );
    assert_eq!(fixture.head(), ours);
    assert_eq!(fixture.porcelain(), "");
    assert_eq!(operation(&fixture), None);

    fixture.git_in_work(&["checkout", "--quiet", "side"]);
    fixture.run_failing(&fixture.work(), &["rebase", "main"]);
    fixture.write("f.txt", b"rebased\n");
    fixture.write("g.txt", b"rebased\n");
    fixture.git_in_work(&["add", "f.txt", "g.txt"]);
    let continued = HistoryMutations::new(&service)
        .continue_operation(
            &fixture.work(),
            OperationKind::Rebase,
            None,
            Some("theirs, reworded\n\nWith a body."),
            &cancel,
        )
        .expect("continue");
    assert!(
        matches!(continued, MutationOutcome::Applied { .. }),
        "{continued:?}"
    );
    assert_eq!(operation(&fixture), None);
    assert_eq!(
        fixture.text(&["log", "-1", "--format=%B"]),
        "theirs, reworded\n\nWith a body.",
        "the step records the message from the commit box"
    );
    assert_eq!(
        fixture.text(&["rev-parse", "HEAD~1"]),
        ours.as_str(),
        "the step was replayed onto main"
    );
}

/// A cherry-pick whose changes are already present leaves nothing to commit,
/// and Git refuses to commit it empty; Skip is what concludes it. Only a
/// merge may be committed with nothing staged.
#[test]
fn an_empty_cherry_pick_is_skipped_rather_than_committed() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let (ours, _) = diverged(&fixture);
    fixture.run_failing(&fixture.work(), &["cherry-pick", "side"]);
    // Resolved in favour of ours: the index matches HEAD again.
    fixture.git_in_work(&["checkout", "--ours", "--", "f.txt", "g.txt"]);
    fixture.git_in_work(&["add", "f.txt", "g.txt"]);
    let service = fixture.service();
    let cancel = CancellationToken::new();
    assert!(!service.has_pending_merge(&fixture.work(), &cancel).unwrap());

    let committed = HistoryMutations::new(&service)
        .commit(
            &CommitRequest {
                worktree: fixture.work(),
                message: "theirs".into(),
            },
            &cancel,
        )
        .expect("commit");
    assert!(
        matches!(committed, CommitOutcome::NotCreated { .. }),
        "{committed:?}"
    );
    assert_eq!(fixture.head(), ours);

    let refused = HistoryMutations::new(&service)
        .skip_operation(&fixture.work(), OperationKind::Merge, &cancel)
        .expect("skip");
    assert!(
        matches!(refused, MutationOutcome::NotApplied { .. }),
        "{refused:?}"
    );
    let skipped = HistoryMutations::new(&service)
        .skip_operation(&fixture.work(), OperationKind::CherryPick, &cancel)
        .expect("skip");
    assert!(
        matches!(skipped, MutationOutcome::Applied { .. }),
        "{skipped:?}"
    );
    assert_eq!(operation(&fixture), None);
    assert_eq!(fixture.head(), ours);
}

/// `git rebase --skip` resets the files, and any `--skip` the index. An
/// agent may have edited one, or taken the operation on to another step, since
/// the panel offered to skip a step with nothing in it.
#[test]
fn a_skip_that_would_throw_changes_away_is_refused() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let (_, theirs) = diverged(&fixture);
    fixture.write("h.txt", b"base\n");
    let sub = fixture.work().join("sub");
    fs::create_dir_all(&sub).unwrap();
    fixture.run(&sub, &["init", "--quiet", "-b", "main", "."]);
    let commit_in_sub = || {
        fixture.run(
            &sub,
            &["commit", "--quiet", "--allow-empty", "-m", "nested"],
        );
    };
    commit_in_sub();
    fixture.commit_all("another file and a submodule");
    let service = fixture.service();
    let skip = |kind| {
        HistoryMutations::new(&service)
            .skip_operation(&fixture.work(), kind, &CancellationToken::new())
            .expect("skip")
    };
    let read = |name: &str| fs::read(fixture.work().join(name)).unwrap();

    fixture.git_in_work(&["checkout", "--quiet", "side"]);
    fixture.run_failing(&fixture.work(), &["rebase", "main"]);
    let refused = skip(OperationKind::Rebase);
    assert!(
        matches!(refused, MutationOutcome::NotApplied { .. }),
        "the step is in conflict: {refused:?}"
    );
    fixture.git_in_work(&["checkout", "--ours", "--", "f.txt", "g.txt"]);
    fixture.git_in_work(&["add", "f.txt", "g.txt"]);
    fixture.write("h.txt", b"an agent's edit\n");
    let refused = skip(OperationKind::Rebase);
    assert!(
        matches!(refused, MutationOutcome::NotApplied { .. }),
        "{refused:?}"
    );
    assert_eq!(read("h.txt"), b"an agent's edit\n");
    fixture.git_in_work(&["checkout", "--", "h.txt"]);
    // Such as a notebook's output, which its filter keeps out of commits.
    fixture.git_in_work(&["config", "filter.strip.clean", "sed /^out/d"]);
    let info = fixture.work().join(".git/info");
    fs::create_dir_all(&info).unwrap();
    fs::write(info.join("attributes"), "h.txt filter=strip\n").unwrap();
    fixture.write("h.txt", b"base\nout mine\n");
    let refused = skip(OperationKind::Rebase);
    assert!(
        matches!(refused, MutationOutcome::NotApplied { .. }),
        "{refused:?}"
    );
    assert_eq!(read("h.txt"), b"base\nout mine\n");
    fixture.git_in_work(&["checkout", "--", "h.txt"]);
    fixture.write("untracked.txt", b"stays\n");
    // What a submodule has checked out stays as it is through a reset.
    commit_in_sub();
    let skipped = skip(OperationKind::Rebase);
    assert!(
        matches!(skipped, MutationOutcome::Applied { .. }),
        "{skipped:?}"
    );
    assert_eq!(operation(&fixture), None);
    assert_eq!(read("untracked.txt"), b"stays\n");

    // A cherry-pick's skip leaves unstaged edits alone, but not staged ones.
    fixture.git_in_work(&["checkout", "--quiet", "main"]);
    fixture.run_failing(&fixture.work(), &["cherry-pick", theirs.as_str()]);
    assert!(matches!(
        skip(OperationKind::CherryPick),
        MutationOutcome::NotApplied { .. }
    ));
    fixture.git_in_work(&["checkout", "--ours", "--", "f.txt", "g.txt"]);
    fixture.git_in_work(&["add", "f.txt", "g.txt"]);
    fixture.write("h.txt", b"an agent's edit\n");
    fixture.git_in_work(&["add", "h.txt"]);
    assert!(matches!(
        skip(OperationKind::CherryPick),
        MutationOutcome::NotApplied { .. }
    ));
    fixture.git_in_work(&["reset", "--quiet", "--", "h.txt"]);
    let skipped = skip(OperationKind::CherryPick);
    assert!(
        matches!(skipped, MutationOutcome::Applied { .. }),
        "{skipped:?}"
    );
    assert_eq!(read("h.txt"), b"an agent's edit\n");
}

/// Unstaging writes one entry for the path. In place of a conflict's three it
/// would mark the file resolved, without the other side's version.
#[test]
fn a_file_in_conflict_by_now_is_not_unstaged() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    diverged(&fixture);
    fixture.run_failing(&fixture.work(), &["merge", "--no-edit", "side"]);
    fixture.write("new.txt", b"new\n");
    fixture.git_in_work(&["add", "new.txt"]);
    let before = fixture.text(&["ls-files", "--stage"]);
    let outcome = Index::new(&fixture.service())
        .unstage(
            &UnstageRequest {
                worktree: fixture.work(),
                selection: vec![
                    PathSelection::new(path("new.txt")),
                    PathSelection::new(path("f.txt")),
                ],
            },
            &CancellationToken::new(),
        )
        .expect("unstage");
    assert!(
        matches!(
            &outcome,
            MutationOutcome::NotApplied {
                failure: MutationFailure::Rejected { reason }
            } if reason.contains("f.txt is in conflict")
        ),
        "{outcome:?}"
    );
    assert_eq!(fixture.text(&["ls-files", "--stage"]), before);
}

/// An agent may switch what is checked out between the panel showing it and
/// the person committing to it.
#[test]
fn a_commit_goes_only_to_the_branch_that_was_shown() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let service = fixture.service();
    let cancel = CancellationToken::new();
    let look = || {
        let snapshot = service
            .snapshot(&fixture.work(), &cancel)
            .expect("snapshot");
        ShownCheckout {
            head: snapshot.status.head,
            operation: snapshot.operation.map(|operation| operation.kind),
        }
    };
    let commit = |shown: &ShownCheckout| {
        HistoryMutations::new(&service)
            .commit_shown(
                &CommitRequest {
                    worktree: fixture.work(),
                    message: "edit".into(),
                },
                false,
                None,
                Some(shown),
                &cancel,
            )
            .expect("commit")
    };
    let refused = |shown: &ShownCheckout, says: &str| {
        let before = fixture.text(&["for-each-ref"]);
        let outcome = commit(shown);
        assert!(
            matches!(
                &outcome,
                CommitOutcome::NotCreated {
                    failure: MutationFailure::Rejected { reason }
                } if reason.contains(says)
            ),
            "{outcome:?}"
        );
        assert_eq!(fixture.text(&["for-each-ref"]), before);
    };
    let edit = |contents: &[u8]| {
        fixture.write("f.txt", contents);
        fixture.git_in_work(&["add", "f.txt"]);
    };

    edit(b"first\n");
    let unborn = look();
    assert!(
        matches!(unborn.head, HeadState::Unborn { .. }),
        "{unborn:?}"
    );
    fixture.git_in_work(&["symbolic-ref", "HEAD", "refs/heads/elsewhere"]);
    refused(&unborn, "main is no longer checked out; elsewhere is");
    fixture.git_in_work(&["symbolic-ref", "HEAD", "refs/heads/main"]);
    let created = commit(&unborn);
    assert!(
        matches!(created, CommitOutcome::Created { .. }),
        "{created:?}"
    );

    let main = look();
    fixture.git_in_work(&["checkout", "--quiet", "-b", "another"]);
    edit(b"second\n");
    refused(&main, "main is no longer checked out; another is");
    fixture.git_in_work(&["checkout", "--quiet", "--detach"]);
    refused(&main, "no other branch is");
    let detached = look();
    assert!(
        matches!(detached.head, HeadState::Detached { .. }),
        "{detached:?}"
    );
    fixture.git_in_work(&["checkout", "--quiet", "main"]);
    refused(&detached, "main is checked out now");
    // A commit an agent made on the branch since is no reason to refuse.
    fixture.git_in_work(&["commit", "--quiet", "--message", "an agent's"]);
    edit(b"third\n");
    let created = commit(&main);
    assert!(
        matches!(created, CommitOutcome::Created { .. }),
        "{created:?}"
    );

    // Nor is one on a detached HEAD, but another place in history is.
    fixture.git_in_work(&["checkout", "--quiet", "--detach"]);
    let detached = look();
    fixture.git_in_work(&["commit", "--quiet", "--allow-empty", "-m", "an agent's"]);
    edit(b"fourth\n");
    let created = commit(&detached);
    assert!(
        matches!(created, CommitOutcome::Created { .. }),
        "{created:?}"
    );
    let detached = look();
    fixture.git_in_work(&["checkout", "--quiet", "--detach", "main"]);
    edit(b"fifth\n");
    refused(&detached, "Another commit is checked out now");
}

/// A commit made while a merge is under way concludes it. An agent may have
/// begun one since the panel showed ordinary changes, or ended one it showed.
#[test]
fn a_commit_does_not_conclude_a_merge_that_was_not_shown() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    diverged(&fixture);
    let service = fixture.service();
    let cancel = CancellationToken::new();
    let look = || {
        let snapshot = service
            .snapshot(&fixture.work(), &cancel)
            .expect("snapshot");
        ShownCheckout {
            head: snapshot.status.head,
            operation: snapshot.operation.map(|operation| operation.kind),
        }
    };
    let commit = |shown: &ShownCheckout| {
        HistoryMutations::new(&service)
            .commit_shown(
                &CommitRequest {
                    worktree: fixture.work(),
                    message: "mine".into(),
                },
                false,
                None,
                Some(shown),
                &cancel,
            )
            .expect("commit")
    };
    let ordinary = look();
    fixture.run_failing(&fixture.work(), &["merge", "--no-edit", "side"]);
    fixture.write("f.txt", b"resolved\n");
    fixture.write("g.txt", b"resolved\n");
    fixture.git_in_work(&["add", "f.txt", "g.txt"]);
    let merging = look();
    assert_eq!(merging.operation, Some(OperationKind::Merge));
    let before = fixture.head();
    let refused = commit(&ordinary);
    assert!(
        matches!(
            &refused,
            CommitOutcome::NotCreated {
                failure: MutationFailure::Rejected { reason }
            } if reason.contains("A merge is in progress now")
        ),
        "{refused:?}"
    );
    assert_eq!(fixture.head(), before);
    let created = commit(&merging);
    assert!(
        matches!(created, CommitOutcome::Created { .. }),
        "{created:?}"
    );
    fixture.write("f.txt", b"later\n");
    fixture.git_in_work(&["add", "f.txt"]);
    let refused = commit(&merging);
    assert!(
        matches!(
            &refused,
            CommitOutcome::NotCreated {
                failure: MutationFailure::Rejected { reason }
            } if reason.contains("The merge is over")
        ),
        "{refused:?}"
    );
}

/// The message box holds the message of the step that was shown. An agent may
/// have continued to the next one, which that message isn't about.
#[test]
fn a_continue_is_for_the_step_that_was_shown() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("f.txt", b"base\n");
    fixture.commit_all("base");
    fixture.git_in_work(&["checkout", "--quiet", "-b", "side"]);
    fixture.write("f.txt", b"side one\n");
    fixture.commit_all("side one");
    fixture.write("f.txt", b"side two\n");
    fixture.commit_all("side two");
    fixture.git_in_work(&["checkout", "--quiet", "main"]);
    fixture.write("f.txt", b"main\n");
    fixture.commit_all("main");
    fixture.git_in_work(&["checkout", "--quiet", "side"]);
    fixture.run_failing(&fixture.work(), &["rebase", "main"]);
    let step = || ShownStep {
        head: Some(fixture.head().as_str().to_owned()),
        progress: operation(&fixture).and_then(|operation| operation.progress),
    };
    let go_on = |shown: &ShownStep, message: &str| {
        fixture.write("f.txt", message.as_bytes());
        fixture.git_in_work(&["add", "f.txt"]);
        HistoryMutations::new(&fixture.service())
            .continue_operation(
                &fixture.work(),
                OperationKind::Rebase,
                Some(shown),
                Some(message),
                &CancellationToken::new(),
            )
            .expect("continue")
    };
    let first = step();
    assert_eq!(first.progress, Some((1, 2)));
    let continued = go_on(&first, "one, reworded");
    assert!(
        matches!(continued, MutationOutcome::Applied { .. }),
        "{continued:?}"
    );
    let second = step();
    assert_eq!(second.progress, Some((2, 2)));
    let refused = go_on(&first, "one, again");
    assert!(
        matches!(
            &refused,
            MutationOutcome::NotApplied {
                failure: MutationFailure::Rejected { reason }
            } if reason.contains("has moved on")
        ),
        "{refused:?}"
    );
    assert_eq!(step(), second);
    let continued = go_on(&second, "two, reworded");
    assert!(
        matches!(continued, MutationOutcome::Applied { .. }),
        "{continued:?}"
    );
    assert_eq!(
        fixture.text(&["log", "--format=%s", "-3"]),
        "two, reworded\none, reworded\nmain"
    );
}

/// Git calls a publish a success although it couldn't write the branch's
/// upstream, as when a crashed command left the configuration locked. The
/// panel would offer to publish the branch again without saying why.
#[test]
fn a_publish_that_could_not_record_its_upstream_says_so() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    let first = fixture.commit_all("initial");
    let origin = fixture.origin();
    fixture.git_in_work(&["remote", "add", "origin", origin.to_str().unwrap()]);
    let lock = fixture.work().join(".git/config.lock");
    fs::write(&lock, "").unwrap();
    let main = ValidatedBranchName::parse("main").unwrap();
    let publish = || {
        let outcome = fixture
            .service()
            .push(
                &PushRequest {
                    worktree: fixture.work(),
                    branch: main.clone(),
                    target: PushTarget::SetUpstream {
                        remote: "origin".into(),
                        remote_branch: main.clone(),
                    },
                },
                &CancellationToken::new(),
            )
            .expect("publish");
        let PushOutcome::Pushed { oid, warnings, .. } = outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!(oid, first);
        warnings
    };
    let warnings = publish();
    assert_eq!(remote_oid(&fixture, "refs/heads/main"), first);
    let [MutationFailure::Process(failure)] = warnings.as_slice() else {
        panic!("{warnings:?}");
    };
    let remedy = cagents::repository::git_remedy(failure);
    assert!(
        remedy
            .as_deref()
            .is_some_and(|remedy| remedy.contains("config.lock")),
        "{remedy:?} from {failure:?}"
    );
    fs::remove_file(&lock).unwrap();
    assert_eq!(publish(), []);
}

/// A clone of one branch keeps no tracking branch for another, which `git
/// branch --set-upstream-to` insists on.
#[test]
fn a_commit_published_from_a_single_branch_clone_is_followed() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"one\n");
    let first = fixture.commit_all("initial");
    let origin = fixture.origin();
    fixture.git_in_work(&["remote", "add", "origin", origin.to_str().unwrap()]);
    fixture.git_in_work(&[
        "config",
        "remote.origin.fetch",
        "+refs/heads/main:refs/remotes/origin/main",
    ]);
    fixture.git_in_work(&["checkout", "--quiet", "-b", "feature"]);
    let feature = ValidatedBranchName::parse("feature").unwrap();
    let outcome = fixture
        .service()
        .push_commit(
            &PushRequest {
                worktree: fixture.work(),
                branch: feature.clone(),
                target: PushTarget::SetUpstream {
                    remote: "origin".into(),
                    remote_branch: feature,
                },
            },
            &first,
            &CancellationToken::new(),
        )
        .expect("publish");
    assert!(
        matches!(&outcome, PushOutcome::Pushed { warnings, .. } if warnings.is_empty()),
        "{outcome:?}"
    );
    assert_eq!(remote_oid(&fixture, "refs/heads/feature"), first);
    assert_eq!(
        fixture.text(&["config", "--get-regexp", r"^branch\.feature\."]),
        "branch.feature.remote origin\nbranch.feature.merge refs/heads/feature"
    );
}

/// `side`, checked out, with two commits that each conflict with `main`: the
/// first in `f.txt`, the second in `g.txt`.
fn two_conflicting_steps(fixture: &Fixture) {
    fixture.write("f.txt", b"base\n");
    fixture.write("g.txt", b"base\n");
    fixture.commit_all("base");
    fixture.git_in_work(&["checkout", "--quiet", "-b", "side"]);
    fixture.write("f.txt", b"side one\n");
    fixture.commit_all("side one");
    fixture.write("g.txt", b"side two\n");
    fixture.commit_all("side two");
    fixture.git_in_work(&["checkout", "--quiet", "main"]);
    fixture.write("f.txt", b"main\n");
    fixture.write("g.txt", b"main\n");
    fixture.commit_all("main");
    fixture.git_in_work(&["checkout", "--quiet", "side"]);
}

/// A Continue that commits one step and stops at the next step's conflict
/// has made progress, and says so rather than reporting a failure.
#[test]
fn a_continue_that_stops_at_the_next_conflict_is_progress() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    two_conflicting_steps(&fixture);
    fixture.run_failing(&fixture.work(), &["rebase", "main"]);
    assert_eq!(operation(&fixture).and_then(|op| op.progress), Some((1, 2)));
    let before = fixture.head();

    fixture.write("f.txt", b"resolved\n");
    fixture.git_in_work(&["add", "f.txt"]);
    let continued = HistoryMutations::new(&fixture.service())
        .continue_operation(
            &fixture.work(),
            OperationKind::Rebase,
            None,
            None,
            &CancellationToken::new(),
        )
        .expect("continue");
    assert!(
        matches!(continued, MutationOutcome::Applied { .. }),
        "{continued:?}"
    );
    assert_ne!(fixture.head(), before, "the first step was committed");
    let next = operation(&fixture).expect("stopped at the second step");
    assert_eq!(next.kind, OperationKind::Rebase);
    assert_eq!(next.progress, Some((2, 2)));
    assert_eq!(next.message.as_deref(), Some("side two"));
}

/// With the stopped pick committed, Continue only applies the next one. HEAD
/// stays where it was when that conflicts, and it is progress all the same.
#[test]
fn a_continue_after_a_committed_pick_that_conflicts_at_once_is_progress() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    two_conflicting_steps(&fixture);
    fixture.git_in_work(&["checkout", "--quiet", "main"]);
    fixture.run_failing(&fixture.work(), &["cherry-pick", "side~1", "side"]);
    fixture.write("f.txt", b"resolved\n");
    fixture.git_in_work(&["add", "f.txt"]);
    fixture.git_in_work(&["commit", "--quiet", "--no-edit"]);
    let before = fixture.head();

    let continued = HistoryMutations::new(&fixture.service())
        .continue_operation(
            &fixture.work(),
            OperationKind::CherryPick,
            None,
            None,
            &CancellationToken::new(),
        )
        .expect("continue");
    assert!(
        matches!(continued, MutationOutcome::Applied { .. }),
        "{continued:?}"
    );
    assert_eq!(fixture.head(), before);
    let next = operation(&fixture).expect("stopped at the second pick");
    assert!(next.pending_commit);
    assert_eq!(next.subject.as_deref(), Some("side two"));
}

/// A rebase step resolved to nothing is dropped without a commit, so the next
/// step's conflict comes with HEAD where it was.
#[test]
fn dropping_an_empty_step_before_a_conflict_is_progress() {
    for skip in [true, false] {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        two_conflicting_steps(&fixture);
        fixture.run_failing(&fixture.work(), &["rebase", "main"]);
        let before = fixture.head();
        let service = fixture.service();
        let history = HistoryMutations::new(&service);
        let work = fixture.work();
        let cancellation = CancellationToken::new();
        let resume = || {
            history
                .continue_operation(&work, OperationKind::Rebase, None, None, &cancellation)
                .expect("continue")
        };
        // Conflicts that are still there are why it can't go on.
        let refused = resume();
        assert!(
            matches!(refused, MutationOutcome::NotApplied { .. }),
            "{refused:?}"
        );
        assert_eq!(operation(&fixture).and_then(|op| op.progress), Some((1, 2)));

        fixture.write("f.txt", b"main\n");
        fixture.git_in_work(&["add", "f.txt"]);
        let dropped = if skip {
            history
                .skip_operation(&work, OperationKind::Rebase, &cancellation)
                .expect("skip")
        } else {
            resume()
        };
        assert!(
            matches!(dropped, MutationOutcome::Applied { .. }),
            "skip: {skip}, {dropped:?}"
        );
        assert_eq!(fixture.head(), before);
        assert_eq!(operation(&fixture).and_then(|op| op.progress), Some((2, 2)));
    }
}

/// A linked worktree keeps its operation state in its own administrative
/// directory, and the main worktree knows nothing of it.
#[test]
fn a_linked_worktree_reports_its_own_merge() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    diverged(&fixture);
    let linked = fixture.root.path().join("linked");
    fixture.git_in_work(&[
        "worktree",
        "add",
        "--quiet",
        "-b",
        "linked",
        linked.to_str().expect("UTF-8 fixture path"),
        "main",
    ]);
    fixture.run_failing(&linked, &["merge", "--no-edit", "side"]);
    let service = fixture.service();
    let cancel = CancellationToken::new();
    let merge = service
        .in_progress_operation(&linked, &cancel)
        .expect("operation state")
        .expect("a merge in the linked worktree");
    assert_eq!(merge.kind, OperationKind::Merge);
    assert!(service.has_pending_merge(&linked, &cancel).unwrap());
    assert_eq!(operation(&fixture), None);
    assert!(!service.has_pending_merge(&fixture.work(), &cancel).unwrap());
}

/// The reftable backend keeps `CHERRY_PICK_HEAD` in the ref store, with no
/// file for it, and a stopped cherry-pick is still found.
#[test]
fn a_cherry_pick_is_found_under_the_reftable_backend() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let reftable = fixture.root.path().join("reftable");
    let probe = Command::new("git")
        .args(["init", "--quiet", "--ref-format=reftable", "-b", "main"])
        .arg(&reftable)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .expect("git runs");
    if !probe.success() {
        eprintln!("skipping: this git has no reftable backend");
        return;
    }
    let git = |arguments: &[&str]| {
        Command::new("git")
            .current_dir(&reftable)
            .args([
                "-c",
                "user.name=Contract",
                "-c",
                "user.email=c@example.invalid",
            ])
            .args(arguments)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git runs")
    };
    fs::write(reftable.join("f.txt"), "base\n").unwrap();
    git(&["add", "f.txt"]);
    git(&["commit", "--quiet", "-m", "base"]);
    git(&["checkout", "--quiet", "-b", "side"]);
    fs::write(reftable.join("f.txt"), "theirs\n").unwrap();
    git(&["commit", "--quiet", "-am", "theirs"]);
    git(&["checkout", "--quiet", "main"]);
    fs::write(reftable.join("f.txt"), "ours\n").unwrap();
    git(&["commit", "--quiet", "-am", "ours"]);
    assert!(!git(&["cherry-pick", "side"]).status.success());

    let pick = fixture
        .service()
        .in_progress_operation(&reftable, &CancellationToken::new())
        .expect("operation state")
        .expect("a cherry-pick in progress");
    assert_eq!(pick.kind, OperationKind::CherryPick);
    assert_eq!(pick.subject.as_deref(), Some("theirs"));
}

/// The commit box's message goes to the stopped step only when something
/// is staged for it. At an `edit` stop with nothing staged, Continue commits
/// nothing there, and the first editor Git opens is the next `reword`
/// step's; that commit keeps its own message.
#[test]
fn a_continue_with_nothing_staged_leaves_later_messages_alone() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    for name in ["one", "two", "three"] {
        fixture.write("f.txt", format!("{name}\n").as_bytes());
        fixture.commit_all(name);
    }
    fixture.git_in_work(&[
        "-c",
        "sequence.editor=sed -i -e 1s/^pick/edit/ -e 2s/^pick/reword/",
        "rebase",
        "--quiet",
        "-i",
        "HEAD~2",
    ]);
    let stopped = operation(&fixture).expect("stopped at the edit");
    assert_eq!(stopped.kind, OperationKind::Rebase);

    let continued = HistoryMutations::new(&fixture.service())
        .continue_operation(
            &fixture.work(),
            OperationKind::Rebase,
            None,
            Some("the box's message"),
            &CancellationToken::new(),
        )
        .expect("continue");
    assert!(
        matches!(continued, MutationOutcome::Applied { .. }),
        "{continued:?}"
    );
    assert_eq!(operation(&fixture), None);
    assert_eq!(
        fixture.text(&["log", "--format=%s", "-3"]),
        "three\ntwo\none",
        "no commit took the box's message"
    );
}

/// Starting or skipping an empty cherry-pick changes neither the status nor
/// HEAD, so a refresh that compares only those would keep the old banner;
/// the operation is part of what decides whether a worktree changed.
#[test]
fn a_refresh_sees_an_operation_that_changes_nothing_else() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    diverged(&fixture);
    let service = fixture.service();
    let cancel = CancellationToken::new();
    let read = |previous: Option<&SnapshotDigest>| {
        service
            .snapshot_if_changed(
                &fixture.work(),
                SnapshotOptions::default(),
                previous,
                &cancel,
            )
            .expect("snapshot")
    };
    let SnapshotRead::Changed { digest, .. } = read(None) else {
        panic!("a first read is a full one");
    };
    let clean = digest.expect("nothing changed recently");
    assert_eq!(read(Some(&clean)), SnapshotRead::Unchanged);

    fixture.run_failing(&fixture.work(), &["cherry-pick", "side"]);
    fixture.git_in_work(&["checkout", "--ours", "--", "f.txt", "g.txt"]);
    fixture.git_in_work(&["add", "f.txt", "g.txt"]);
    assert_eq!(fixture.porcelain(), "", "the tree reads as before");
    let SnapshotRead::Changed { snapshot, digest } = read(Some(&clean)) else {
        panic!("the stopped cherry-pick is a change");
    };
    assert_eq!(
        snapshot.operation.map(|operation| operation.kind),
        Some(OperationKind::CherryPick)
    );
    let picking = digest.expect("nothing changed recently");

    HistoryMutations::new(&service)
        .skip_operation(&fixture.work(), OperationKind::CherryPick, &cancel)
        .expect("skip");
    let SnapshotRead::Changed { snapshot, .. } = read(Some(&picking)) else {
        panic!("the skipped cherry-pick is a change");
    };
    assert_eq!(snapshot.operation, None);
}

/// A Continue that commits a step and then stops for a reason other than
/// a conflict reports both: the progress, and why it stopped.
#[test]
fn a_continue_that_stops_for_another_reason_says_why() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("f.txt", b"base\n");
    fixture.commit_all("base");
    fixture.git_in_work(&["checkout", "--quiet", "-b", "side"]);
    fixture.write("f.txt", b"side\n");
    fixture.commit_all("side one");
    fixture.write("new.txt", b"from side\n");
    fixture.commit_all("side two");
    fixture.git_in_work(&["checkout", "--quiet", "main"]);
    fixture.write("f.txt", b"main\n");
    fixture.commit_all("main");
    fixture.git_in_work(&["checkout", "--quiet", "side"]);
    fixture.run_failing(&fixture.work(), &["rebase", "main"]);
    fixture.write("f.txt", b"resolved\n");
    fixture.git_in_work(&["add", "f.txt"]);
    // The next step would overwrite this untracked file.
    fixture.write("new.txt", b"in the way\n");
    let before = fixture.head();

    let continued = HistoryMutations::new(&fixture.service())
        .continue_operation(
            &fixture.work(),
            OperationKind::Rebase,
            None,
            None,
            &CancellationToken::new(),
        )
        .expect("continue");
    assert_ne!(fixture.head(), before, "the first step was committed");
    assert!(
        matches!(
            &continued,
            MutationOutcome::PartiallyApplied { failures, .. } if failures.len() == 1
        ),
        "{continued:?}"
    );
}
