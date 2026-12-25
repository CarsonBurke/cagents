use super::*;
use cagents::repository::{
    ProcessFailure,
    test_fixture::git::{
        FakeExecutor, exit, fake_service, git, git_output, launched_failure, oid, path, service,
        success, unstarted_failure,
    },
};
use std::{
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

#[cfg(target_os = "linux")]
use crate::scale_support::isolated_large_pathspec_test;

/// `ls-files --unmerged` in a worktree with nothing unmerged, which
/// [`Index::stage`] reads before it stages anything.
fn no_conflicts() -> Result<ProcessOutput, ProcessFailure> {
    success(b"")
}

/// NUL-terminated names as `git ls-files -t -z` lists cached entries.
fn tagged(names: &[u8]) -> Vec<u8> {
    names
        .split_inclusive(|byte| *byte == 0)
        .flat_map(|name| [b"H ".as_slice(), name].concat())
        .collect()
}

fn tree_paths(entries: Vec<TreeEntry>) -> Vec<RepoPath> {
    entries.into_iter().map(|entry| entry.path).collect()
}

fn large_membership_paths() -> Vec<RepoPath> {
    (0..40_000)
        .map(|index| {
            path(&format!(
                "generated_component_file_with_an_extraordinarily_long_name_{index:05}.txt"
            ))
        })
        .collect()
}

#[test]
fn large_membership_queries_use_one_census_and_keep_exact_selected_paths() {
    let mut paths = large_membership_paths();
    assert_eq!(bounded_pathspec_batches(&paths).count(), 95);
    let mut expected = vec![paths[0].clone(), paths[39_999].clone()];
    let special = [
        path(":(glob)magic"),
        path("line\nname"),
        RepoPath::from_bytes(b"non-utf8-\xff").unwrap(),
        path("conflict"),
        path("vendor/gitlink"),
    ];
    paths.extend(special.iter().cloned());
    paths.push(path("directory"));
    expected.extend(special);
    let mut census = pathspec_input(&expected);
    // An unmerged index lists one name per stage. Directory descendants
    // and unrelated names must never validate the directory itself.
    census.extend_from_slice(b"conflict\0conflict\0directory/child\0unselected\0");
    let mut tree = Vec::new();
    for name in census.split_inclusive(|byte| *byte == 0) {
        tree.extend_from_slice(format!("100644 blob {}\t", oid(1)).as_bytes());
        tree.extend_from_slice(name);
    }
    let service = fake_service(vec![success(&tagged(&census)), success(&tree)]);
    let cancel = CancellationToken::new();
    assert_eq!(
        Index::new(&service)
            .indexed_paths(Path::new("/repo"), &paths, &cancel)
            .unwrap(),
        expected
    );
    assert_eq!(
        tree_paths(
            Index::new(&service)
                .head_tree_entries(Path::new("/repo"), &oid(1), &paths, &cancel)
                .unwrap()
        ),
        expected
    );
    let commands = service.executor().commands.lock().unwrap();
    assert_eq!(commands.len(), 2, "one census per membership query");
    for command in commands.iter() {
        assert_eq!(command.stdout_limit, 16 * 1024 * 1024);
        assert!(!command.arguments.contains(&paths[0].as_os_str().to_owned()));
    }
}

#[test]
fn large_membership_census_output_limit_retries_every_selected_batch() {
    let expected = large_membership_paths();
    let mut paths = expected.clone();
    paths.push(path("ghost"));
    let mut capped = launched_failure(b"ghost\0");
    capped.kind = ProcessFailureKind::OutputLimit;
    for tree in [false, true] {
        let mut outputs = vec![Err(capped.clone())];
        for batch in bounded_pathspec_batches(&paths) {
            let mut output = Vec::new();
            for path in batch.iter().filter(|path| path.as_bytes() != b"ghost") {
                if tree {
                    output.extend_from_slice(format!("100644 blob {}\t", oid(1)).as_bytes());
                } else {
                    output.extend_from_slice(b"H ");
                }
                output.extend_from_slice(path.as_bytes());
                output.push(0);
            }
            outputs.push(success(&output));
        }
        let service = fake_service(outputs);
        let cancel = CancellationToken::new();
        let listed = if tree {
            Index::new(&service)
                .head_tree_entries(Path::new("/repo"), &oid(1), &paths, &cancel)
                .map(tree_paths)
        } else {
            Index::new(&service).indexed_paths(Path::new("/repo"), &paths, &cancel)
        };
        assert_eq!(
            listed.unwrap(),
            expected,
            "discard the entire capped census"
        );
        let commands = service.executor().commands.lock().unwrap();
        assert_eq!(
            commands.len(),
            96,
            "one capped census plus 95 bounded reads"
        );
        for command in commands.iter() {
            assert_eq!(command.stdout_limit, 16 * 1024 * 1024);
        }
    }
}

#[test]
fn large_membership_census_errors_never_fall_back_or_start_a_mutation() {
    let paths = large_membership_paths();
    for response in [
        Err(launched_failure(b"partial\0")),
        Err(unstarted_failure()),
        exit(128, b""),
        success(b"truncated"),
        success(b"../outside\0"),
    ] {
        let service = fake_service(vec![success(oid(1).as_str().as_bytes()), response]);
        assert!(
            Index::new(&service)
                .unstage(
                    &UnstageRequest {
                        worktree: PathBuf::from("/repo"),
                        selection: paths.iter().cloned().map(PathSelection::new).collect(),
                    },
                    &CancellationToken::new(),
                )
                .is_err()
        );
        assert_eq!(service.executor().commands.lock().unwrap().len(), 2);
    }
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let mut capped = launched_failure(b"partial\0");
    capped.kind = ProcessFailureKind::OutputLimit;
    let service = fake_service(vec![Err(capped)]);
    assert!(
        Index::new(&service)
            .indexed_paths(Path::new("/repo"), &paths, &cancellation)
            .is_err()
    );
    assert_eq!(service.executor().commands.lock().unwrap().len(), 1);
}

#[test]
fn large_unstage_with_a_ghost_refuses_the_whole_selection() {
    let indexed = large_membership_paths();
    let mut selection: Vec<_> = indexed.iter().cloned().map(PathSelection::new).collect();
    selection.push(PathSelection::new(path("ghost")));
    let service = fake_service(vec![
        success(oid(1).as_str().as_bytes()),
        success(&tagged(&pathspec_input(&indexed))),
        success(b""),
    ]);
    assert!(matches!(
        Index::new(&service)
            .unstage(
                &UnstageRequest {
                    worktree: PathBuf::from("/repo"),
                    selection
                },
                &CancellationToken::new(),
            )
            .unwrap(),
        MutationOutcome::NotApplied {
            failure: MutationFailure::Rejected { .. }
        }
    ));
    assert_eq!(service.executor().commands.lock().unwrap().len(), 3);
}

/// `git add` and `git restore --worktree` match a pathspec against the
/// index and the working tree. The source half of a staged rename is in
/// neither, so listing it made the whole invocation fatal — exit 128,
/// nothing staged — and reported as maybe-partial.
#[test]
fn a_rename_source_the_index_has_lost_is_not_sent_as_a_pathspec() {
    let selection = vec![PathSelection {
        path: path("new name.txt"),
        old_path: Some(path("old name.txt")),
    }];
    let worktree = tempfile::tempdir().unwrap();
    fs::write(worktree.path().join("new name.txt"), b"renamed").unwrap();
    // Sources, sparse checkout, index, ignore rules, then update-index.
    let unset = exit(1, b"");

    // The index no longer has the source: only HEAD does.
    let service = fake_service(vec![
        no_conflicts(),
        success(b""),
        unset.clone(),
        success(b""),
        exit(1, b""),
        success(b""),
    ]);
    let outcome = Index::new(&service)
        .stage(
            &StageRequest {
                worktree: worktree.path().into(),
                selection: selection.clone(),
            },
            &CancellationToken::new(),
        )
        .unwrap();
    assert_eq!(
        outcome,
        MutationOutcome::Applied {
            paths: vec![path("new name.txt")]
        }
    );
    let commands = service.executor().commands.lock().unwrap();
    assert_eq!(
        commands[5].stdin.as_deref(),
        Some(b"new name.txt\0".as_slice())
    );
    drop(commands);

    // The index still has it, which is the unstaged rename this
    // application also has to stage as a pair.
    let service = fake_service(vec![
        no_conflicts(),
        success(b"H old name.txt\0"),
        unset,
        success(b"H old name.txt\0"),
        exit(1, b""),
        success(b""),
    ]);
    let outcome = Index::new(&service)
        .stage(
            &StageRequest {
                worktree: worktree.path().into(),
                selection,
            },
            &CancellationToken::new(),
        )
        .unwrap();
    assert_eq!(
        outcome,
        MutationOutcome::Applied {
            paths: vec![path("old name.txt"), path("new name.txt")]
        }
    );
}

/// Matching paths against the whole index is what made `git add` and
/// `git check-ignore` cost selected paths times index entries, so
/// tracked paths skip the untracked checks entirely.
#[test]
fn stage_checks_only_untracked_paths_and_refuses_a_path_inside_a_gitlink() {
    let worktree = tempfile::tempdir().unwrap();
    let root = worktree.path();
    // `b` was a tracked file and is now a nested repository.
    fs::create_dir_all(root.join("b/.git")).unwrap();
    fs::write(root.join("b/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::create_dir_all(root.join("dir/sub")).unwrap();
    fs::write(root.join("dir/new"), b"new").unwrap();
    fs::write(root.join("dir/sub/new"), b"new").unwrap();
    let request = |names: &[&str]| StageRequest {
        worktree: root.into(),
        selection: names
            .iter()
            .map(|name| PathSelection::new(path(name)))
            .collect(),
    };
    let selected = request(&["a", "b", "dir/new", "dir/sub/new"]);
    let cancel = CancellationToken::new();
    let unset = exit(1, b"");
    let index = success(b"H a\0H b\0");
    let listing = |entries: &[(&str, &str)]| {
        let mut listing = Vec::new();
        for (mode, name) in entries {
            listing.extend_from_slice(format!("{mode} {} 0\t{name}\0", oid(1)).as_bytes());
        }
        success(&listing)
    };
    let files = listing(&[("100644", "a"), ("100644", "b"), ("100644", "dir")]);
    let service = fake_service(vec![
        no_conflicts(),
        unset.clone(),
        index.clone(),
        files,
        exit(1, b""),
        success(b""),
    ]);
    assert!(matches!(
        Index::new(&service).stage(&selected, &cancel).unwrap(),
        MutationOutcome::Applied { .. }
    ));
    let commands = service.executor().commands.lock().unwrap();
    assert!(commands[3].arguments.contains(&OsString::from("-s")));
    assert!(
        commands[4]
            .arguments
            .contains(&OsString::from("--no-index"))
    );
    assert_eq!(
        commands[4].stdin.as_deref(),
        Some(b"./dir/new\0./dir/sub/new\0".as_slice())
    );
    // Naming `b` again adds the gitlink after its file entry is removed.
    assert_eq!(
        commands[5].stdin.as_deref(),
        Some(b"a\0b\0dir/new\0dir/sub/new\0b\0".as_slice())
    );
    drop(commands);

    // A gitlink at an enclosing directory is a submodule.
    let gitlink = listing(&[("100644", "a"), ("100644", "b"), ("160000", "dir/sub")]);
    let service = fake_service(vec![
        no_conflicts(),
        unset.clone(),
        index.clone(),
        gitlink,
        exit(1, b""),
    ]);
    let MutationOutcome::NotApplied {
        failure: MutationFailure::Rejected { reason },
    } = Index::new(&service).stage(&selected, &cancel).unwrap()
    else {
        panic!("a path inside a submodule must not be staged");
    };
    assert_eq!(reason, "dir/sub/new: path is in submodule 'dir/sub'");
    assert_eq!(service.executor().commands.lock().unwrap().len(), 5);

    // An index too large to list leaves the checks to `git add`.
    let mut capped = launched_failure(b"");
    capped.kind = ProcessFailureKind::OutputLimit;
    let service = fake_service(vec![
        no_conflicts(),
        unset.clone(),
        index.clone(),
        Err(capped),
        success(b""),
    ]);
    assert!(matches!(
        Index::new(&service).stage(&selected, &cancel).unwrap(),
        MutationOutcome::Applied { .. }
    ));
    let commands = service.executor().commands.lock().unwrap();
    assert_eq!(commands.len(), 5);
    assert!(commands[4].arguments.contains(&OsString::from("add")));
    drop(commands);

    // Only an untracked path inside a directory needs the index listing.
    let service = fake_service(vec![
        no_conflicts(),
        unset.clone(),
        success(b""),
        exit(1, b""),
        success(b""),
    ]);
    fs::write(root.join("top"), b"new").unwrap();
    assert!(matches!(
        Index::new(&service)
            .stage(&request(&["top"]), &cancel)
            .unwrap(),
        MutationOutcome::Applied { .. }
    ));
    assert_eq!(service.executor().commands.lock().unwrap().len(), 5);

    // An untracked path that no longer exists is refused before Git
    // checks ignores or writes anything.
    let service = fake_service(vec![
        no_conflicts(),
        unset.clone(),
        success(b""),
        listing(&[]),
    ]);
    let MutationOutcome::NotApplied {
        failure: MutationFailure::Rejected { reason },
    } = Index::new(&service)
        .stage(&request(&["dir/new", "gone"]), &cancel)
        .unwrap()
    else {
        panic!("a ghost must not be reported staged");
    };
    assert_eq!(reason, "gone: path does not match anything known to git");
    assert_eq!(service.executor().commands.lock().unwrap().len(), 4);

    // A sparse checkout keeps `git add`, which refuses paths outside it.
    let service = fake_service(vec![no_conflicts(), success(b"true\n"), success(b"")]);
    assert!(matches!(
        Index::new(&service).stage(&selected, &cancel).unwrap(),
        MutationOutcome::Applied { .. }
    ));
    let commands = service.executor().commands.lock().unwrap();
    assert_eq!(commands.len(), 3);
    assert!(commands[2].arguments.contains(&OsString::from("add")));
}

#[test]
fn unstage_on_an_unborn_head_with_no_indexed_paths_runs_no_mutation() {
    let service = fake_service(vec![exit(1, b""), success(b"")]);
    let outcome = Index::new(&service)
        .unstage(
            &UnstageRequest {
                worktree: PathBuf::from("/repo"),
                selection: vec![PathSelection::new(path("absent.txt"))],
            },
            &CancellationToken::new(),
        )
        .unwrap();

    assert_eq!(outcome, MutationOutcome::Applied { paths: Vec::new() });
    assert_eq!(service.executor().commands.lock().unwrap().len(), 2);
}

#[test]
fn stage_that_never_started_is_definitively_not_applied() {
    let service = fake_service(vec![
        no_conflicts(),
        exit(1, b""),
        success(b"H a.txt\0"),
        Err(unstarted_failure()),
    ]);
    let outcome = Index::new(&service)
        .stage(
            &StageRequest {
                worktree: PathBuf::from("/repo"),
                selection: vec![PathSelection::new(path("a.txt"))],
            },
            &CancellationToken::new(),
        )
        .unwrap();
    assert!(matches!(outcome, MutationOutcome::NotApplied { .. }));

    let service = fake_service(vec![
        no_conflicts(),
        exit(1, b""),
        success(b"H a.txt\0"),
        Err(launched_failure(b"")),
    ]);
    let outcome = Index::new(&service)
        .stage(
            &StageRequest {
                worktree: PathBuf::from("/repo"),
                selection: vec![PathSelection::new(path("a.txt"))],
            },
            &CancellationToken::new(),
        )
        .unwrap();
    assert!(matches!(outcome, MutationOutcome::OutcomeUnknown { .. }));
}

fn fake_discard_service(
    worktree: &Path,
    classifications: Vec<Result<ProcessOutput, ProcessFailure>>,
) -> RepositoryService<FakeExecutor> {
    fs::create_dir_all(worktree.join(".git")).unwrap();
    let mut results = Vec::new();
    for classification in classifications {
        results.push(success(b"true\n\n"));
        #[cfg(target_os = "macos")]
        results.push(success(b""));
        results.push(classification);
    }
    fake_service(results)
}

#[test]
fn discard_requires_confirmation_and_never_removes_a_directory() {
    let enclosing = tempfile::tempdir().unwrap();
    let worktree = tempfile::tempdir_in(enclosing.path()).unwrap();
    fs::create_dir(worktree.path().join("keep")).unwrap();
    fs::write(worktree.path().join("keep/file.txt"), b"data").unwrap();

    // Resolve the index and classify the selection once per request,
    // while holding the index lock against external Git writers.
    let service = fake_discard_service(worktree.path(), vec![success(b""), success(b"")]);
    let unconfirmed = Index::new(&service).discard(
        &DiscardRequest {
            worktree: worktree.path().to_path_buf(),
            tracked: Vec::new(),
            untracked: vec![path("keep/file.txt")],
            confirmed: false,
        },
        &CancellationToken::new(),
    );
    assert!(matches!(
        unconfirmed,
        Err(RepositoryError::Validation(
            ValidationError::ConfirmationRequired
        ))
    ));
    assert!(worktree.path().join("keep/file.txt").exists());

    let directory = Index::new(&service)
        .discard(
            &DiscardRequest {
                worktree: worktree.path().to_path_buf(),
                tracked: Vec::new(),
                untracked: vec![path("keep")],
                confirmed: true,
            },
            &CancellationToken::new(),
        )
        .unwrap();
    assert!(matches!(directory, MutationOutcome::NotApplied { .. }));
    assert!(worktree.path().join("keep/file.txt").exists());

    let removed = Index::new(&service)
        .discard(
            &DiscardRequest {
                worktree: worktree.path().to_path_buf(),
                tracked: Vec::new(),
                untracked: vec![path("keep/file.txt"), path("keep/file.txt")],
                confirmed: true,
            },
            &CancellationToken::new(),
        )
        .unwrap();
    assert_eq!(
        removed,
        MutationOutcome::Applied {
            paths: vec![path("keep/file.txt")]
        }
    );
    assert!(!worktree.path().join("keep").exists(), "it was emptied");
}

#[cfg(unix)]
#[test]
fn discard_refuses_to_follow_a_symlinked_directory_out_of_the_worktree() {
    let enclosing = tempfile::tempdir().unwrap();
    let worktree = tempfile::tempdir_in(enclosing.path()).unwrap();
    let outside = tempfile::tempdir_in(enclosing.path()).unwrap();
    fs::write(outside.path().join("secret.txt"), b"secret").unwrap();
    std::os::unix::fs::symlink(outside.path(), worktree.path().join("link")).unwrap();

    let service = fake_discard_service(worktree.path(), vec![success(b"")]);
    let outcome = Index::new(&service)
        .discard(
            &DiscardRequest {
                worktree: worktree.path().to_path_buf(),
                tracked: Vec::new(),
                untracked: vec![path("link/secret.txt")],
                confirmed: true,
            },
            &CancellationToken::new(),
        )
        .unwrap();

    assert!(matches!(
        outcome,
        MutationOutcome::NotApplied {
            failure: MutationFailure::Path { .. }
        }
    ));
    assert!(outside.path().join("secret.txt").exists());
}

/// Swapping an ancestor with a symlink must never redirect discard to the
/// symlink target. The move uses the retained parent instead of re-resolving it.
#[cfg(unix)]
#[test]
fn discard_never_moves_a_file_outside_the_worktree_while_an_ancestor_is_swapped() {
    const ROUNDS: usize = 400;

    let enclosing = tempfile::tempdir().unwrap();
    let worktree = tempfile::tempdir_in(enclosing.path()).unwrap();
    let outside = tempfile::tempdir_in(enclosing.path()).unwrap();
    let hostage = outside.path().join("victim.txt");
    fs::write(&hostage, b"outside").unwrap();

    let parked_directory = worktree.path().join("parked-directory");
    let parked_link = worktree.path().join("parked-link");
    let active = worktree.path().join("sub");
    fs::create_dir(&parked_directory).unwrap();
    // So that a discard doesn't empty the folder, and remove it.
    fs::write(parked_directory.join("stays"), b"").unwrap();
    std::os::unix::fs::symlink(outside.path(), &parked_link).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let swapper = {
        let stop = Arc::clone(&stop);
        let parked_directory = parked_directory.clone();
        let parked_link = parked_link.clone();
        let active = active.clone();
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                for parked in [&parked_directory, &parked_link] {
                    let _ = fs::rename(parked, &active);
                    let _ = fs::rename(&active, parked);
                }
            }
        })
    };

    let request = DiscardRequest {
        worktree: worktree.path().to_path_buf(),
        tracked: Vec::new(),
        untracked: vec![path("sub/victim.txt")],
        confirmed: true,
    };
    let service = fake_discard_service(
        worktree.path(),
        (0..=ROUNDS).map(|_| success(b"")).collect(),
    );
    for _ in 0..ROUNDS {
        let _ = fs::write(parked_directory.join("victim.txt"), b"inside");
        let _ = fs::write(active.join("victim.txt"), b"inside");
        let _ = Index::new(&service).discard(&request, &CancellationToken::new());
        assert!(
            hostage.exists(),
            "discard followed a swapped ancestor out of the worktree"
        );
    }

    stop.store(true, Ordering::Relaxed);
    swapper.join().unwrap();

    // Each swap is balanced, so the swapper leaves `active` absent and both
    // prepared entries where they started. This quiescent round proves the
    // move the loop above was racing really happens, rather than being
    // refused every time.
    fs::rename(&parked_directory, &active).unwrap();
    fs::write(active.join("victim.txt"), b"inside").unwrap();
    let outcome = Index::new(&service)
        .discard(&request, &CancellationToken::new())
        .unwrap();
    assert_eq!(
        outcome,
        MutationOutcome::Applied {
            paths: vec![path("sub/victim.txt")]
        }
    );
    assert!(!active.join("victim.txt").exists());
    assert!(hostage.exists());
}

#[cfg(target_os = "linux")] // Beneath a private subreaper, which only Linux has.
#[test]
fn small_membership_queries_do_not_enumerate_large_index_or_head_tree() {
    isolated_large_pathspec_test(
        concat!(
            module_path!(),
            "::small_membership_queries_do_not_enumerate_large_index_or_head_tree"
        ),
        |root| {
            git(root, &["init", "-b", "main"]);
            fs::write(root.join("selected.txt"), "base").unwrap();
            git(root, &["add", "selected.txt"]);
            let blob =
                String::from_utf8(git_output(root, &["rev-parse", ":selected.txt"])).unwrap();
            let mut input = Vec::new();
            // Over 17 MB of index names, plus substantially larger ls-tree
            // records, reproduced the default 16 MiB process-output failure.
            for index in 0..250_000 {
                input.extend_from_slice(format!("100644 {}\tgenerated_component_file_with_an_extraordinarily_long_name_{index:06}.txt\0", blob.trim()).as_bytes());
            }
            let service = service();
            let cancel = CancellationToken::new();
            let command = service
                .git_mutation(root, ["update-index", "-z", "--index-info"])
                .stdin(input);
            service.run_checked(&command, &cancel).unwrap();
            git(root, &["commit", "--quiet", "-m", "large sparse fixture"]);
            fs::write(root.join("selected.txt"), "modified").unwrap();
            assert!(matches!(
                Index::new(&service)
                    .stage(
                        &StageRequest {
                            worktree: root.into(),
                            selection: vec![PathSelection {
                                path: path("selected.txt"),
                                old_path: None
                            }]
                        },
                        &cancel
                    )
                    .unwrap(),
                MutationOutcome::Applied { .. }
            ));
            assert!(matches!(
                Index::new(&service)
                    .unstage(
                        &UnstageRequest {
                            worktree: root.into(),
                            selection: vec![PathSelection {
                                path: path("selected.txt"),
                                old_path: None
                            }]
                        },
                        &cancel
                    )
                    .unwrap(),
                MutationOutcome::Applied { .. }
            ));
            let head = service.resolve_head(root, &cancel).unwrap().unwrap();
            assert_eq!(
                tree_paths(
                    Index::new(&service)
                        .head_tree_entries(root, &head, &[path("selected.txt")], &cancel)
                        .unwrap()
                ),
                vec![path("selected.txt")]
            );
        },
    );
}

#[cfg(unix)]
#[test]
fn large_membership_census_preserves_real_git_entry_kinds_and_byte_paths() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    git(root, &["init", "-b", "main"]);
    fs::write(root.join("seed"), b"binary\0content\n").unwrap();
    git(root, &["add", "seed"]);
    let blob = String::from_utf8(git_output(root, &["rev-parse", ":seed"])).unwrap();
    let mut expected: Vec<_> = large_membership_paths().into_iter().take(600).collect();
    expected.extend([
        RepoPath::from_bytes(b":(glob)*\n\xff").unwrap(),
        path("vendor/gitlink"),
        path("symlink"),
    ]);
    let mut input = Vec::new();
    for name in expected
        .iter()
        .chain(std::iter::once(&path("directory/child")))
    {
        let (mode, object) = match name.as_bytes() {
            b"vendor/gitlink" => ("160000", oid(7).to_string()),
            b"symlink" => ("120000", blob.trim().to_owned()),
            _ => ("100644", blob.trim().to_owned()),
        };
        input.extend_from_slice(format!("{mode} {object}\t").as_bytes());
        input.extend_from_slice(name.as_bytes());
        input.push(0);
    }
    let service = service();
    let cancel = CancellationToken::new();
    let command = service.git_mutation(root, ["update-index", "-z", "--index-info"]);
    service
        .run_checked(&command.clone().stdin(input), &cancel)
        .unwrap();
    git(root, &["commit", "--quiet", "-m", "entry kinds"]);
    let head = service.resolve_head(root, &cancel).unwrap().unwrap();

    // Membership describes the index entry, even if its object is
    // unavailable locally; conflict stages likewise all name one path.
    let mut input = format!("100644 {}\tmissing-blob\0", oid(8)).into_bytes();
    for stage in 1..=3 {
        input.extend_from_slice(format!("100644 {} {stage}\tconflict\0", blob.trim()).as_bytes());
    }
    service.run_checked(&command.stdin(input), &cancel).unwrap();
    let mut paths = expected.clone();
    paths.extend([
        path("directory"),
        path("missing-blob"),
        path("conflict"),
        path("ghost"),
    ]);
    assert_eq!(bounded_pathspec_batches(&paths).count(), 2);
    let mut indexed = expected.clone();
    indexed.extend([path("missing-blob"), path("conflict")]);
    assert_eq!(
        Index::new(&service)
            .indexed_paths(root, &paths, &cancel)
            .unwrap(),
        indexed
    );
    assert_eq!(
        tree_paths(
            Index::new(&service)
                .head_tree_entries(root, &head, &paths, &cancel)
                .unwrap()
        ),
        expected
    );
}

#[cfg(unix)]
#[test]
fn unstage_preserves_worktree_head_and_unselected_index_entries() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    git(root, &["init", "-b", "feature"]);
    #[cfg(target_os = "linux")]
    let unusual = RepoPath::from_bytes(b":(glob)*\n\xff").unwrap();
    #[cfg(target_os = "macos")] // APFS requires valid UTF-8.
    let unusual = RepoPath::from_bytes(":(glob)*\n雪".as_bytes()).unwrap();
    for name in ["old.txt", "deleted.txt", "unselected.txt"] {
        fs::write(root.join(name), b"base\n").unwrap();
    }
    fs::write(root.join(unusual.as_os_str()), b"base\n").unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);
    let original_head = git_output(root, &["rev-parse", "HEAD"]);
    fs::rename(root.join("old.txt"), root.join("new.txt")).unwrap();
    fs::remove_file(root.join("deleted.txt")).unwrap();
    fs::write(root.join(unusual.as_os_str()), b"staged\n").unwrap();
    fs::write(root.join("unselected.txt"), b"keep staged\n").unwrap();
    git(root, &["add", "-A"]);
    fs::write(root.join("new.txt"), b"working rename\n").unwrap();
    fs::write(root.join(unusual.as_os_str()), b"working unusual\n").unwrap();
    fs::create_dir_all(root.join(".git/hooks")).unwrap();
    let hook = root.join(".git/hooks/post-checkout");
    fs::write(&hook, b"#!/bin/sh\nprintf invoked > hook-ran\nexit 1\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let outcome = Index::new(&service())
        .unstage(
            &UnstageRequest {
                worktree: root.into(),
                selection: vec![
                    PathSelection {
                        path: path("new.txt"),
                        old_path: Some(path("old.txt")),
                    },
                    PathSelection::new(path("deleted.txt")),
                    PathSelection::new(unusual.clone()),
                ],
            },
            &CancellationToken::new(),
        )
        .unwrap();

    assert!(matches!(outcome, MutationOutcome::Applied { .. }));
    assert_eq!(git_output(root, &["rev-parse", "HEAD"]), original_head);
    assert_eq!(
        git_output(root, &["diff", "--cached", "--name-only", "-z"]),
        b"unselected.txt\0"
    );
    assert_eq!(fs::read(root.join("new.txt")).unwrap(), b"working rename\n");
    assert_eq!(
        fs::read(root.join(unusual.as_os_str())).unwrap(),
        b"working unusual\n"
    );
    assert!(!root.join("old.txt").exists());
    assert!(!root.join("deleted.txt").exists());
    assert!(!root.join("hook-ran").exists());
}

#[test]
fn unborn_unstage_does_not_require_worktree_to_match_staged_content() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    git(root, &["init", "-b", "feature"]);
    fs::write(root.join("selected.txt"), b"staged\n").unwrap();
    fs::write(root.join("unselected.txt"), b"keep\n").unwrap();
    git(root, &["add", "-A"]);
    fs::write(root.join("selected.txt"), b"working\n").unwrap();

    let outcome = Index::new(&service())
        .unstage(
            &UnstageRequest {
                worktree: root.into(),
                selection: vec![
                    PathSelection::new(path("selected.txt")),
                    PathSelection::new(path("absent.txt")),
                ],
            },
            &CancellationToken::new(),
        )
        .unwrap();

    assert_eq!(
        outcome,
        MutationOutcome::Applied {
            paths: vec![path("selected.txt")]
        }
    );
    assert_eq!(git_output(root, &["ls-files", "-z"]), b"unselected.txt\0");
    assert_eq!(fs::read(root.join("selected.txt")).unwrap(), b"working\n");
    assert_eq!(
        service()
            .resolve_head(root, &CancellationToken::new())
            .unwrap(),
        None
    );
}

#[test]
fn unstage_index_lock_refusal_preserves_staged_content() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    git(root, &["init", "-b", "feature"]);
    fs::write(root.join("file.txt"), b"base\n").unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "base"]);
    fs::write(root.join("file.txt"), b"staged\n").unwrap();
    git(root, &["add", "-A"]);
    let index = fs::read(root.join(".git/index")).unwrap();
    fs::write(root.join(".git/index.lock"), b"another writer").unwrap();

    let outcome = Index::new(&service())
        .unstage(
            &UnstageRequest {
                worktree: root.into(),
                selection: vec![PathSelection::new(path("file.txt"))],
            },
            &CancellationToken::new(),
        )
        .unwrap();

    assert!(matches!(outcome, MutationOutcome::NotApplied { .. }));
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
    assert_eq!(fs::read(root.join("file.txt")).unwrap(), b"staged\n");
}

#[test]
fn discard_recovery_restores_bytes_modes_non_utf8_paths_and_nested_directories() {
    use std::os::unix::fs::symlink;

    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    fs::create_dir_all(worktree.join("new/inner")).unwrap();
    git(&worktree, &["init", "-q"]);
    let file = RepoPath::from_bytes(b"new/inner/script-\xff").unwrap();
    let contents = b"#!/bin/sh\n# \0\xff\r\n";
    fs::write(worktree.join(file.as_path()), contents).unwrap();
    fs::set_permissions(
        worktree.join(file.as_path()),
        fs::Permissions::from_mode(0o751),
    )
    .unwrap();
    let other_link = fixture.path().join("still-open");
    fs::hard_link(worktree.join(file.as_path()), &other_link).unwrap();
    let link = path("new/link");
    symlink("../missing", worktree.join(link.as_path())).unwrap();
    let request = DiscardRequest {
        worktree: worktree.clone(),
        tracked: Vec::new(),
        untracked: vec![file.clone(), link.clone()],
        confirmed: true,
    };
    let cancel = CancellationToken::new();

    assert_eq!(
        Index::new(&service()).discard(&request, &cancel).unwrap(),
        MutationOutcome::Applied {
            paths: request.untracked.clone()
        }
    );
    assert!(worktree.join(file.as_path()).symlink_metadata().is_err());
    assert!(worktree.join(link.as_path()).symlink_metadata().is_err());
    // Only `.git` is left: the folders this emptied are gone.
    assert_eq!(fs::read_dir(&worktree).unwrap().count(), 1);
    assert_eq!(fs::read_dir(fixture.path()).unwrap().count(), 3);
    fs::write(&other_link, b"changed after discard").unwrap();
    fs::set_permissions(&other_link, fs::Permissions::from_mode(0o600)).unwrap();

    // Reopen recovery from the persisted manifest.
    let service = service();
    let index = Index::new(&service);
    let recoveries = index.saved_discards(&worktree).unwrap();
    let [recovery] = recoveries.as_slice() else {
        panic!("expected one retained discard, got {recoveries:?}");
    };
    assert_eq!(recovery.paths, request.untracked);
    assert_eq!(
        index
            .restore_discarded(&worktree, None, &recovery.recovery, &cancel)
            .unwrap()
            .outcome,
        MutationOutcome::Applied {
            paths: request.untracked
        }
    );
    assert_eq!(fs::read(worktree.join(file.as_path())).unwrap(), contents);
    assert_eq!(
        fs::metadata(worktree.join(file.as_path()))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o751
    );
    assert_eq!(
        fs::read_link(worktree.join(link.as_path())).unwrap(),
        Path::new("../missing")
    );
    assert!(index.saved_discards(&worktree).unwrap().is_empty());
}

#[test]
fn discard_recovery_keeps_a_collision_for_retry_without_overwriting_it() {
    use std::os::unix::fs::symlink;

    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    fs::create_dir(&worktree).unwrap();
    git(&worktree, &["init", "-q"]);
    fs::write(worktree.join("first"), b"saved first").unwrap();
    fs::write(worktree.join("second"), b"saved second").unwrap();
    let service = service();
    let index = Index::new(&service);
    let cancel = CancellationToken::new();
    let request = DiscardRequest {
        worktree: worktree.clone(),
        tracked: Vec::new(),
        untracked: vec![path("first"), path("second")],
        confirmed: true,
    };
    assert!(matches!(
        index.discard(&request, &cancel).unwrap(),
        MutationOutcome::Applied { .. }
    ));
    let recoveries = index.saved_discards(&worktree).unwrap();
    let id = &recoveries[0].recovery;
    symlink("missing", worktree.join("first")).unwrap();

    let outcome = index
        .restore_discarded(&worktree, None, id, &cancel)
        .unwrap()
        .outcome;
    assert!(matches!(outcome, MutationOutcome::PartiallyApplied {
        paths, failures
    } if paths == [path("second")] && matches!(failures.as_slice(), [MutationFailure::Path { path: refused, reason }] if *refused == path("first") && reason.contains("already exists"))));
    assert_eq!(
        fs::read_link(worktree.join("first")).unwrap(),
        Path::new("missing")
    );
    assert_eq!(fs::read(worktree.join("second")).unwrap(), b"saved second");
    assert_eq!(
        index.saved_discards(&worktree).unwrap()[0].paths,
        [path("first")]
    );

    fs::remove_file(worktree.join("first")).unwrap();
    assert_eq!(
        index
            .restore_discarded(&worktree, None, id, &cancel)
            .unwrap()
            .outcome,
        MutationOutcome::Applied {
            paths: vec![path("first")]
        }
    );
    assert_eq!(fs::read(worktree.join("first")).unwrap(), b"saved first");
}

#[test]
fn discard_recovery_still_finds_an_older_store_when_a_nearer_one_becomes_eligible() {
    let fixture = tempfile::tempdir().unwrap();
    let outer = fixture.path().join("outer");
    let worktree = outer.join("checkout");
    fs::create_dir_all(&worktree).unwrap();
    git(&outer, &["init", "-q"]);
    git(&worktree, &["init", "-q"]);
    let service = service();
    let index = Index::new(&service);
    let cancel = CancellationToken::new();
    let discard = |name: &str| {
        fs::write(worktree.join(name), name).unwrap();
        assert_eq!(
            index
                .discard(
                    &DiscardRequest {
                        worktree: worktree.clone(),
                        tracked: Vec::new(),
                        untracked: vec![path(name)],
                        confirmed: true,
                    },
                    &cancel
                )
                .unwrap(),
            MutationOutcome::Applied {
                paths: vec![path(name)]
            }
        );
    };

    discard("older");
    let original_id = index.saved_discards(&worktree).unwrap().remove(0).recovery;
    fs::rename(outer.join(".git"), fixture.path().join("parked-admin")).unwrap();
    discard("newer");
    assert_eq!(index.saved_discards(&worktree).unwrap().len(), 2);
    assert_eq!(
        index
            .restore_discarded(&worktree, None, &original_id, &cancel)
            .unwrap()
            .outcome,
        MutationOutcome::Applied {
            paths: vec![path("older")]
        }
    );
    assert_eq!(fs::read(worktree.join("older")).unwrap(), b"older");
}

/// A checkout with committed `modified`, `deleted`, `link` and
/// `gone/nested`, each changed since, and an untracked file in a new folder.
fn mixed_changes(worktree: &Path) -> DiscardRequest {
    use std::os::unix::fs::symlink;

    fs::create_dir(worktree).unwrap();
    git(worktree, &["init", "-q"]);
    git(worktree, &["config", "user.name", "Test"]);
    git(worktree, &["config", "user.email", "test@example.invalid"]);
    fs::create_dir(worktree.join("gone")).unwrap();
    fs::write(worktree.join("modified"), "committed\n").unwrap();
    fs::write(worktree.join("deleted"), "committed\n").unwrap();
    fs::write(worktree.join("gone/nested"), "committed\n").unwrap();
    symlink("modified", worktree.join("link")).unwrap();
    git(worktree, &["add", "."]);
    git(worktree, &["commit", "-qm", "base"]);

    fs::write(worktree.join("modified"), "an hour of work\n").unwrap();
    fs::set_permissions(worktree.join("modified"), fs::Permissions::from_mode(0o711)).unwrap();
    fs::remove_file(worktree.join("deleted")).unwrap();
    fs::remove_dir_all(worktree.join("gone")).unwrap();
    fs::remove_file(worktree.join("link")).unwrap();
    symlink("elsewhere", worktree.join("link")).unwrap();
    fs::create_dir(worktree.join("new")).unwrap();
    fs::write(worktree.join("new/file"), "untracked\n").unwrap();
    DiscardRequest {
        worktree: worktree.to_path_buf(),
        tracked: ["modified", "deleted", "gone/nested", "link"]
            .map(|name| PathSelection::new(path(name)))
            .to_vec(),
        untracked: vec![path("new/file")],
        confirmed: true,
    }
}

fn undoable(outcome: Discarded) -> String {
    assert!(
        matches!(outcome.outcome, MutationOutcome::Applied { .. }),
        "{outcome:?}"
    );
    outcome.recovery.expect("the discard kept what it took")
}

#[test]
fn undoing_a_discard_restores_tracked_deleted_and_untracked_files_exactly() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let request = mixed_changes(&worktree);
    let service = service();
    let index = Index::new(&service);
    let cancel = CancellationToken::new();

    let recovery = undoable(index.discard_undoably(&request, &cancel).unwrap());
    for name in ["modified", "deleted", "gone/nested"] {
        assert_eq!(fs::read(worktree.join(name)).unwrap(), b"committed\n");
    }
    assert!(!worktree.join("new").exists());

    let restored = index
        .restore_discarded(&worktree, None, &recovery, &cancel)
        .unwrap()
        .outcome;
    assert!(
        matches!(&restored, MutationOutcome::Applied { paths } if paths.len() == 5),
        "{restored:?}"
    );
    assert_eq!(
        fs::read(worktree.join("modified")).unwrap(),
        b"an hour of work\n"
    );
    let mode = |name: &str| fs::metadata(worktree.join(name)).unwrap().mode() & 0o7777;
    assert_eq!(mode("modified"), 0o711);
    assert!(!worktree.join("deleted").exists());
    assert!(!worktree.join("gone").exists());
    assert_eq!(
        fs::read_link(worktree.join("link")).unwrap(),
        Path::new("elsewhere")
    );
    assert_eq!(fs::read(worktree.join("new/file")).unwrap(), b"untracked\n");
    assert_eq!(mode("new"), {
        fs::create_dir(worktree.join("ordinary")).unwrap();
        mode("ordinary")
    });
    assert!(index.saved_discards(&worktree).unwrap().is_empty());
}

#[test]
fn undoing_a_discard_leaves_a_file_changed_since_and_keeps_its_copy() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let request = mixed_changes(&worktree);
    let service = service();
    let index = Index::new(&service);
    let cancel = CancellationToken::new();
    let recovery = undoable(index.discard_undoably(&request, &cancel).unwrap());
    fs::write(worktree.join("modified"), "newer work\n").unwrap();
    fs::write(worktree.join("deleted"), "newer work\n").unwrap();

    let restored = index
        .restore_discarded(&worktree, None, &recovery, &cancel)
        .unwrap()
        .outcome;
    let MutationOutcome::PartiallyApplied { paths, failures } = &restored else {
        panic!("{restored:?}");
    };
    assert_eq!(paths.len(), 3);
    assert_eq!(failures.len(), 2);
    assert!(
        failures.iter().all(|failure| failure
            .to_string()
            .contains("changed after it was discarded")),
        "{failures:?}"
    );
    for name in ["modified", "deleted"] {
        assert_eq!(fs::read(worktree.join(name)).unwrap(), b"newer work\n");
    }
    assert_eq!(
        index.saved_discards(&worktree).unwrap()[0].paths,
        [path("modified"), path("deleted")]
    );

    // With Git's contents back, the copy still can be.
    git(&worktree, &["restore", "modified"]);
    let retried = index
        .restore_discarded(&worktree, None, &recovery, &cancel)
        .unwrap()
        .outcome;
    assert!(
        matches!(&retried, MutationOutcome::PartiallyApplied { paths, .. } if *paths == [path("modified")]),
        "{retried:?}"
    );
    assert_eq!(
        fs::read(worktree.join("modified")).unwrap(),
        b"an hour of work\n"
    );
}

#[test]
fn undoing_a_discard_says_what_stands_in_its_folders_place() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let mut request = mixed_changes(&worktree);
    request.tracked.clear();
    let service = service();
    let index = Index::new(&service);
    let cancel = CancellationToken::new();
    let recovery = undoable(index.discard_undoably(&request, &cancel).unwrap());
    let undo = || {
        index
            .restore_discarded(&worktree, None, &recovery, &cancel)
            .unwrap()
    };

    fs::write(worktree.join("new"), "newer work\n").unwrap();
    let refused = undo();
    let MutationOutcome::NotApplied { failure } = &refused.outcome else {
        panic!("{refused:?}");
    };
    let said = failure.to_string();
    assert!(said.contains("new is no longer a folder; move"), "{said}");
    assert_eq!(fs::read(worktree.join("new")).unwrap(), b"newer work\n");

    fs::rename(worktree.join("new"), worktree.join("moved")).unwrap();
    assert_eq!(undo().recovery, None);
    assert_eq!(fs::read(worktree.join("new/file")).unwrap(), b"untracked\n");
}

/// `git restore` deletes a folder standing at a tracked file's path, or a
/// file standing at its folder's, with everything in it.
#[test]
fn discard_refuses_a_tracked_file_whose_place_other_files_have_taken() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let mut request = mixed_changes(&worktree);
    fs::create_dir(worktree.join("deleted")).unwrap();
    fs::write(worktree.join("deleted/unsaved"), "only copy\n").unwrap();
    fs::write(worktree.join("gone"), "only copy\n").unwrap();
    request.untracked.clear();
    let service = service();
    let index = Index::new(&service);
    let discarded = index
        .discard_undoably(&request, &CancellationToken::new())
        .unwrap();
    let MutationOutcome::PartiallyApplied { paths, failures } = &discarded.outcome else {
        panic!("{discarded:?}");
    };
    assert_eq!(paths, &[path("modified"), path("link")]);
    assert_eq!(failures.len(), 2, "{failures:?}");
    assert_eq!(
        fs::read(worktree.join("deleted/unsaved")).unwrap(),
        b"only copy\n"
    );
    assert_eq!(fs::read(worktree.join("gone")).unwrap(), b"only copy\n");
}

#[test]
fn a_discard_git_refuses_offers_nothing_to_undo() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let mut request = mixed_changes(&worktree);
    request.tracked.push(PathSelection::new(path("unknown")));
    let service = service();
    let index = Index::new(&service);
    let discarded = index
        .discard_undoably(&request, &CancellationToken::new())
        .unwrap();
    assert!(
        matches!(discarded.outcome, MutationOutcome::NotApplied { .. }),
        "{discarded:?}"
    );
    assert_eq!(discarded.recovery, None);
    assert_eq!(
        fs::read(worktree.join("modified")).unwrap(),
        b"an hour of work\n"
    );
    assert!(index.saved_discards(&worktree).unwrap().is_empty());
}

/// Runs Git for real, then `then` with the arguments it just finished.
struct AfterGit<F>(F);

impl<F: Fn(&[std::ffi::OsString]) + Send + Sync> ProcessExecutor for AfterGit<F> {
    fn execute(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        let output = cagents::process::SystemProcessExecutor.execute(command, cancellation);
        (self.0)(&command.arguments);
        output
    }
}

/// A service that runs Git for real, and `then` after each command whose
/// arguments include `argument`.
fn after_git(
    argument: &'static str,
    then: impl Fn() + Send + Sync + 'static,
) -> RepositoryService<AfterGit<impl Fn(&[std::ffi::OsString]) + Send + Sync>> {
    let after = move |arguments: &[std::ffi::OsString]| {
        if arguments.iter().any(|given| given == argument) {
            then();
        }
    };
    RepositoryService::new("git", Arc::new(AfterGit(after)))
}

/// The first file's folder goes with it.
#[test]
fn a_file_already_gone_with_its_folder_counts_as_discarded() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let mut request = mixed_changes(&worktree);
    request.tracked.clear();
    request.untracked = ["new/file", "new/other"].map(path).to_vec();
    let service = service();
    let outcome = Index::new(&service)
        .discard_undoably(&request, &CancellationToken::new())
        .unwrap()
        .outcome;
    let MutationOutcome::Applied { mut paths } = outcome else {
        panic!("{outcome:?}");
    };
    paths.sort();
    assert_eq!(paths, request.untracked);
    assert!(!worktree.join("new").exists());
}

/// Undo makes folders with ordinary permissions, so one with its own stays,
/// even when its parent has the same.
#[test]
fn a_discard_removes_only_the_ordinary_folders_it_empties() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let mut request = mixed_changes(&worktree);
    request.tracked.clear();
    let access = |mode| fs::Permissions::from_mode(mode);
    // What is made in it takes the setgid bit, on Linux.
    fs::set_permissions(&worktree, access(0o2701)).unwrap();
    let files = ["emptied/deep/file", "shared/file", "private/file"];
    for name in files {
        fs::create_dir_all(worktree.join(name).parent().unwrap()).unwrap();
        fs::write(worktree.join(name), "work\n").unwrap();
    }
    fs::write(worktree.join("shared/other"), "stays\n").unwrap();
    fs::set_permissions(worktree.join("private"), access(0o2701)).unwrap();
    let emptied = || fs::metadata(worktree.join("emptied")).unwrap().mode();
    let before = emptied();
    request.untracked = files.map(path).to_vec();
    let service = service();
    let index = Index::new(&service);
    let cancel = CancellationToken::new();

    let recovery = undoable(index.discard_undoably(&request, &cancel).unwrap());
    assert!(!worktree.join("emptied").exists());
    assert!(worktree.join("shared/other").exists());
    assert!(worktree.join("private").is_dir());
    let restored = index
        .restore_discarded(&worktree, None, &recovery, &cancel)
        .unwrap();
    assert_eq!(restored.recovery, None, "{restored:?}");
    for name in files {
        assert_eq!(fs::read(worktree.join(name)).unwrap(), b"work\n");
    }
    let private = fs::metadata(worktree.join("private")).unwrap();
    assert_eq!(private.mode() & 0o7777, 0o2701);
    assert_eq!(emptied(), before);
}

/// Git would replace the only copy of the one that can't be saved.
#[test]
fn a_tracked_file_too_large_to_save_is_not_discarded() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let mut request = mixed_changes(&worktree);
    request.untracked.clear();
    let length = 1024 * 1024 * 1024;
    fs::File::options()
        .write(true)
        .open(worktree.join("modified"))
        .unwrap()
        .set_len(length)
        .unwrap();
    let service = service();
    let discarded = Index::new(&service)
        .discard_undoably(&request, &CancellationToken::new())
        .unwrap();
    let MutationOutcome::PartiallyApplied { paths, failures } = &discarded.outcome else {
        panic!("{discarded:?}");
    };
    assert_eq!(paths, &[path("deleted"), path("gone/nested"), path("link")]);
    assert!(
        matches!(failures.as_slice(), [MutationFailure::Path { path: refused, reason }]
            if *refused == path("modified") && reason.contains("storage limit")),
        "{failures:?}"
    );
    assert_eq!(
        fs::metadata(worktree.join("modified")).unwrap().len(),
        length
    );
}

/// Between its copy and Git's turn, someone can write to a file.
#[test]
fn a_tracked_file_written_after_it_was_copied_is_not_discarded() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let mut request = mixed_changes(&worktree);
    request.untracked.clear();
    let written = worktree.join("modified");
    // Git says what it will write once every copy is made.
    let service = after_git("checkout-index", move || {
        fs::write(&written, "an agent's work\n").unwrap();
    });
    let index = Index::new(&service);
    let discarded = index
        .discard_undoably(&request, &CancellationToken::new())
        .unwrap();
    assert!(
        matches!(&discarded.outcome, MutationOutcome::PartiallyApplied { paths, .. }
            if !paths.contains(&path("modified"))),
        "{discarded:?}"
    );
    assert_eq!(
        fs::read(worktree.join("modified")).unwrap(),
        b"an agent's work\n"
    );
    // Undo has only the older contents, so it doesn't offer them.
    assert!(
        !index.saved_discards(&worktree).unwrap()[0]
            .paths
            .contains(&path("modified"))
    );
}

/// What Git writes at every other path can follow from this one.
#[test]
fn attributes_written_during_a_discard_stop_it() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let mut request = mixed_changes(&worktree);
    let attributes = worktree.join(".gitattributes");
    fs::write(&attributes, "*.txt eol=lf\n").unwrap();
    git(&worktree, &["add", ".gitattributes"]);
    fs::write(&attributes, "*.txt eol=crlf\n").unwrap();
    request
        .tracked
        .push(PathSelection::new(path(".gitattributes")));
    let written = attributes.clone();
    let service = after_git("restore", move || {
        fs::write(&written, "*.txt -text\n").unwrap();
    });
    let index = Index::new(&service);
    let discarded = index
        .discard_undoably(&request, &CancellationToken::new())
        .unwrap();
    assert!(
        matches!(&discarded.outcome, MutationOutcome::NotApplied { failure }
            if failure.to_string().contains(".gitattributes changed")),
        "{discarded:?}"
    );
    assert_eq!(discarded.recovery, None);
    assert_eq!(
        fs::read(worktree.join("modified")).unwrap(),
        b"an hour of work\n"
    );
    assert!(index.saved_discards(&worktree).unwrap().is_empty());
}

/// Runs Git for real, but says that it failed to restore.
struct FailsToRestore;

impl ProcessExecutor for FailsToRestore {
    fn execute(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        let output = cagents::process::SystemProcessExecutor.execute(command, cancellation)?;
        if command.arguments.iter().any(|given| given == "restore") {
            return exit(255, b"");
        }
        Ok(output)
    }
}

/// Git restores what it can before it exits with an error.
#[test]
fn what_a_failed_restore_replaced_can_be_undone() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let request = mixed_changes(&worktree);
    let service = RepositoryService::new("git", Arc::new(FailsToRestore));
    let index = Index::new(&service);
    let cancel = CancellationToken::new();
    let discarded = index.discard_undoably(&request, &cancel).unwrap();
    assert!(
        !matches!(discarded.outcome, MutationOutcome::Applied { .. }),
        "{discarded:?}"
    );
    assert_eq!(fs::read(worktree.join("modified")).unwrap(), b"committed\n");
    // The untracked file waits for a discard that works.
    assert!(worktree.join("new/file").exists());

    let restored = index
        .restore_discarded(&worktree, None, &discarded.recovery.unwrap(), &cancel)
        .unwrap();
    assert!(
        matches!(&restored.outcome, MutationOutcome::Applied { paths } if paths.len() == 4),
        "{restored:?}"
    );
    assert_eq!(
        fs::read(worktree.join("modified")).unwrap(),
        b"an hour of work\n"
    );
}

/// The device can stop at any moment once Git has begun.
#[test]
fn a_discard_that_ends_with_git_can_be_undone() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let mut request = mixed_changes(&worktree);
    request.untracked.clear();
    let stopped = after_git("restore", || panic!("the device stopped"));
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        Index::new(&stopped).discard_undoably(&request, &CancellationToken::new())
    }))
    .unwrap_err();
    assert_eq!(fs::read(worktree.join("modified")).unwrap(), b"committed\n");
    let _ = fs::remove_file(worktree.join(".git/index.lock"));

    let service = service();
    let index = Index::new(&service);
    let saved = index.saved_discards(&worktree).unwrap().remove(0);
    let restored = index
        .restore_discarded(&worktree, None, &saved.recovery, &CancellationToken::new())
        .unwrap();
    assert!(
        matches!(&restored.outcome, MutationOutcome::Applied { paths } if paths.len() == 4),
        "{restored:?}"
    );
    assert_eq!(
        fs::read(worktree.join("modified")).unwrap(),
        b"an hour of work\n"
    );
}

/// Worktrees side by side share a store.
#[test]
fn a_discard_is_undone_only_in_the_worktree_it_was_made_in() {
    let fixture = tempfile::tempdir().unwrap();
    let (first, second) = (fixture.path().join("first"), fixture.path().join("second"));
    let request = mixed_changes(&first);
    mixed_changes(&second);
    git(&second, &["restore", "."]);
    let service = service();
    let index = Index::new(&service);
    let cancel = CancellationToken::new();
    let recovery = undoable(index.discard_undoably(&request, &cancel).unwrap());

    assert!(index.saved_discards(&second).unwrap().is_empty());
    let elsewhere = index
        .restore_discarded(&second, None, &recovery, &cancel)
        .unwrap();
    assert!(
        matches!(elsewhere.outcome, MutationOutcome::NotApplied { .. }),
        "{elsewhere:?}"
    );
    assert_eq!(fs::read(second.join("modified")).unwrap(), b"committed\n");
    let here = index
        .restore_discarded(&first, None, &recovery, &cancel)
        .unwrap();
    assert!(
        matches!(here.outcome, MutationOutcome::Applied { .. }),
        "{here:?}"
    );
}

/// Git calls some of its own files changed the moment it writes them: one
/// added without its contents, and one whose filter doesn't round-trip.
#[test]
fn undoing_a_discard_knows_gits_own_files_by_what_it_writes() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let mut request = mixed_changes(&worktree);
    fs::write(worktree.join("crlf.txt"), "committed\r\n").unwrap();
    git(&worktree, &["add", "crlf.txt"]);
    fs::write(worktree.join(".gitattributes"), "*.txt text\n").unwrap();
    fs::write(worktree.join("crlf.txt"), "work\n").unwrap();
    fs::write(worktree.join("intended"), "only copy\n").unwrap();
    git(&worktree, &["add", "-N", "intended"]);
    request.tracked = ["crlf.txt", "intended"]
        .map(|name| PathSelection::new(path(name)))
        .to_vec();
    request.untracked.clear();
    let service = service();
    let index = Index::new(&service);
    let cancel = CancellationToken::new();

    let recovery = undoable(index.discard_undoably(&request, &cancel).unwrap());
    assert_eq!(fs::read(worktree.join("intended")).unwrap(), b"");
    let restored = index
        .restore_discarded(&worktree, None, &recovery, &cancel)
        .unwrap();
    assert!(
        matches!(restored.outcome, MutationOutcome::Applied { .. }),
        "{restored:?}"
    );
    assert_eq!(fs::read(worktree.join("crlf.txt")).unwrap(), b"work\n");
    assert_eq!(fs::read(worktree.join("intended")).unwrap(), b"only copy\n");
    assert_eq!(restored.recovery, None);
}

/// Git makes an empty folder for a deleted submodule. Someone can fill it
/// again, so there is nothing an undo may take away.
#[test]
fn a_discarded_submodule_deletion_offers_nothing_to_undo() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let mut request = mixed_changes(&worktree);
    let commit = "1111111111111111111111111111111111111111";
    for name in ["sub", "taken"] {
        let entry = format!("160000,{commit},{name}");
        git(&worktree, &["update-index", "--add", "--cacheinfo", &entry]);
    }
    fs::write(worktree.join("taken"), "only copy\n").unwrap();
    request.untracked.clear();
    let service = service();
    let index = Index::new(&service);
    let mut discard = |name| {
        request.tracked = vec![PathSelection::new(path(name))];
        index
            .discard_undoably(&request, &CancellationToken::new())
            .unwrap()
    };

    let discarded = discard("sub");
    assert!(
        matches!(discarded.outcome, MutationOutcome::Applied { .. }),
        "{discarded:?}"
    );
    assert_eq!(discarded.recovery, None);

    let refused = discard("taken");
    assert!(
        matches!(refused.outcome, MutationOutcome::NotApplied { .. }),
        "{refused:?}"
    );
    assert_eq!(refused.recovery, None);
    assert_eq!(fs::read(worktree.join("taken")).unwrap(), b"only copy\n");
}

/// A daemon can stop between saving the files and Git's answer.
#[test]
fn an_interrupted_discard_can_still_be_undone() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let request = mixed_changes(&worktree);
    let service = service();
    let index = Index::new(&service);
    let cancel = CancellationToken::new();
    let recovery = undoable(index.discard_undoably(&request, &cancel).unwrap());
    // As if Git had not reached this one, and had only deleted the other.
    fs::write(worktree.join("modified"), "an hour of work\n").unwrap();
    fs::set_permissions(worktree.join("modified"), fs::Permissions::from_mode(0o711)).unwrap();
    fs::remove_file(worktree.join("link")).unwrap();

    let restored = index
        .restore_discarded(&worktree, None, &recovery, &cancel)
        .unwrap();
    assert!(
        matches!(&restored.outcome, MutationOutcome::Applied { paths } if paths.len() == 5),
        "{restored:?}"
    );
    assert_eq!(restored.recovery, None);
    assert_eq!(
        fs::read(worktree.join("modified")).unwrap(),
        b"an hour of work\n"
    );
    assert_eq!(
        fs::read_link(worktree.join("link")).unwrap(),
        Path::new("elsewhere")
    );
}

/// Git leaves its lock behind when it is killed. It could also be at work, so
/// the undo changes nothing and says what the person can check.
#[test]
fn an_undo_beside_a_leftover_index_lock_says_so_and_changes_nothing() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let request = mixed_changes(&worktree);
    let service = service();
    let index = Index::new(&service);
    let cancel = CancellationToken::new();
    let recovery = undoable(index.discard_undoably(&request, &cancel).unwrap());
    let lock = worktree.join(".git/index.lock");
    fs::write(&lock, "").unwrap();
    let undo = || index.restore_discarded(&worktree, None, &recovery, &cancel);

    let refused = undo().unwrap_err().to_string();
    assert!(
        refused.contains("index.lock") && refused.contains("cut short"),
        "{refused}"
    );
    assert!(lock.exists());
    assert_eq!(fs::read(worktree.join("modified")).unwrap(), b"committed\n");

    fs::remove_file(&lock).unwrap();
    assert_eq!(undo().unwrap().recovery, None);
    assert_eq!(
        fs::read(worktree.join("modified")).unwrap(),
        b"an hour of work\n"
    );
}

/// Git converts a file by the `.gitattributes` it has restored by then, unless
/// it read the one being discarded for an earlier file of the same folder.
/// Undo has to know what either leaves.
#[test]
fn a_discard_that_also_restores_attributes_can_be_undone() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let mut request = mixed_changes(&worktree);
    fs::create_dir(worktree.join("folder")).unwrap();
    // Only `folder/-a.txt` sorts before the `.gitattributes` beside it.
    let texts = ["z.txt", "folder/-a.txt", "folder/z.txt"];
    let attributes = [".gitattributes", "folder/.gitattributes"];
    let write = |names: &[&str], contents: &str| {
        for name in names {
            fs::write(worktree.join(name), contents).unwrap();
        }
    };
    write(&attributes, "*.txt eol=lf\n");
    write(&texts, "committed\n");
    git(&worktree, &["add", "."]);
    git(&worktree, &["commit", "-qm", "texts"]);
    write(&attributes, "*.txt eol=crlf\n");
    write(&texts, "an hour of work\r\n");
    let names = [&attributes[..], &texts[..]].concat();
    request.tracked = names
        .iter()
        .map(|name| PathSelection::new(path(name)))
        .collect();
    request.untracked.clear();
    let service = service();
    let index = Index::new(&service);
    let cancel = CancellationToken::new();

    let recovery = undoable(index.discard_undoably(&request, &cancel).unwrap());
    // The restored rule applied, which the one being discarded would not have.
    assert_eq!(fs::read(worktree.join("z.txt")).unwrap(), b"committed\n");
    // Here it is the other way round.
    assert_eq!(
        fs::read(worktree.join("folder/z.txt")).unwrap(),
        b"committed\r\n"
    );
    let restored = index
        .restore_discarded(&worktree, None, &recovery, &cancel)
        .unwrap();
    assert!(
        matches!(&restored.outcome, MutationOutcome::Applied { paths } if paths.len() == names.len()),
        "{restored:?}"
    );
    for name in attributes {
        assert_eq!(fs::read(worktree.join(name)).unwrap(), b"*.txt eol=crlf\n");
    }
    for name in texts {
        assert_eq!(
            fs::read(worktree.join(name)).unwrap(),
            b"an hour of work\r\n",
            "{name}"
        );
    }
}

/// A build between the discard and its undo made its output from Git's files,
/// so what comes back has to look newer than that output.
#[test]
fn undone_files_are_newer_than_a_build_that_followed_the_discard() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let request = mixed_changes(&worktree);
    let service = service();
    let index = Index::new(&service);
    let cancel = CancellationToken::new();
    let recovery = undoable(index.discard_undoably(&request, &cancel).unwrap());
    thread::sleep(std::time::Duration::from_millis(20));
    let built = fixture.path().join("built");
    fs::write(&built, "output").unwrap();
    let changed = |path: &Path| fs::symlink_metadata(path).unwrap().modified().unwrap();

    index
        .restore_discarded(&worktree, None, &recovery, &cancel)
        .unwrap();
    for name in ["modified", "link", "new/file"] {
        assert!(changed(&worktree.join(name)) >= changed(&built), "{name}");
    }
}

/// Enough files that their copies are made durable together.
#[test]
fn a_large_discard_can_be_undone() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let mut request = mixed_changes(&worktree);
    let names = (0..100)
        .map(|number| format!("many/{number}"))
        .collect::<Vec<_>>();
    let write = |contents: &str| {
        for name in &names {
            fs::write(worktree.join(name), format!("{contents} {name}\n")).unwrap();
        }
    };
    fs::create_dir(worktree.join("many")).unwrap();
    write("committed");
    git(&worktree, &["add", "many"]);
    git(&worktree, &["commit", "-qm", "many"]);
    write("work in");
    request.tracked = names
        .iter()
        .map(|name| PathSelection::new(path(name)))
        .collect();
    let service = service();
    let index = Index::new(&service);
    let cancel = CancellationToken::new();
    let recovery = undoable(index.discard_undoably(&request, &cancel).unwrap());
    let holds = |contents: &str| {
        names.iter().all(|name| {
            fs::read_to_string(worktree.join(name)).unwrap() == format!("{contents} {name}\n")
        })
    };
    assert!(holds("committed"));
    let restored = index
        .restore_discarded(&worktree, None, &recovery, &cancel)
        .unwrap();
    assert!(
        matches!(&restored.outcome, MutationOutcome::Applied { paths } if paths.len() == 101),
        "{restored:?}"
    );
    assert!(holds("work in"));
}

/// An agent can write a file in the moment after Git restored it.
#[test]
fn undoing_a_discard_never_takes_a_write_that_followed_it_for_gits() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let request = mixed_changes(&worktree);
    let written = worktree.join("modified");
    let executor = AfterGit(move |arguments: &[std::ffi::OsString]| {
        if arguments.iter().any(|argument| argument == "restore") {
            fs::write(&written, "an agent's work\n").unwrap();
        }
    });
    let service = RepositoryService::new("git", Arc::new(executor));
    let index = Index::new(&service);
    let cancel = CancellationToken::new();
    let recovery = undoable(index.discard_undoably(&request, &cancel).unwrap());

    let restored = index
        .restore_discarded(&worktree, None, &recovery, &cancel)
        .unwrap();
    assert!(
        matches!(&restored.outcome, MutationOutcome::PartiallyApplied { paths, .. } if paths.len() == 4),
        "{restored:?}"
    );
    assert_eq!(
        fs::read(worktree.join("modified")).unwrap(),
        b"an agent's work\n"
    );
    // What is still saved is still named.
    assert_eq!(restored.recovery.as_ref(), Some(&recovery));
    assert_eq!(
        index.saved_discards(&worktree).unwrap(),
        [SavedDiscard {
            recovery,
            paths: vec![path("modified")]
        }]
    );
}

#[test]
fn a_discard_cancelled_before_git_runs_changes_and_keeps_nothing() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let request = mixed_changes(&worktree);
    fs::create_dir(worktree.join("deleted")).unwrap();
    let cancel = CancellationToken::new();
    let cancelled = cancel.clone();
    // Git is asked about the folder once the first file is saved.
    let executor = AfterGit(move |arguments: &[std::ffi::OsString]| {
        if arguments.iter().any(|argument| argument == "-s") {
            cancelled.cancel();
        }
    });
    let service = RepositoryService::new("git", Arc::new(executor));
    let index = Index::new(&service);
    let discarded = index.discard_undoably(&request, &cancel).unwrap();
    assert!(
        matches!(discarded.outcome, MutationOutcome::NotApplied { .. }),
        "{discarded:?}"
    );
    assert_eq!(discarded.recovery, None);
    assert_eq!(
        fs::read(worktree.join("modified")).unwrap(),
        b"an hour of work\n"
    );
    assert!(index.saved_discards(&worktree).unwrap().is_empty());
}

#[test]
fn undoing_a_discard_twice_says_nothing_is_kept() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let request = mixed_changes(&worktree);
    let service = service();
    let index = Index::new(&service);
    let cancel = CancellationToken::new();
    let recovery = undoable(index.discard_undoably(&request, &cancel).unwrap());
    let undo = || {
        index
            .restore_discarded(&worktree, None, &recovery, &cancel)
            .unwrap()
    };
    assert_eq!(undo().recovery, None);
    let again = undo();
    assert_eq!(again.recovery, None);
    let MutationOutcome::NotApplied { failure } = again.outcome else {
        panic!("{again:?}");
    };
    assert!(
        failure.to_string().contains("already restored"),
        "{failure}"
    );
}

/// Runs Git for real, for someone who stops waiting once `F` says so.
struct WaitedForUntil<F>(F);

impl<F: Fn() -> bool + Send + Sync> ProcessExecutor for WaitedForUntil<F> {
    fn execute(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        cagents::process::SystemProcessExecutor.execute(command, cancellation)
    }

    fn out_of_time(&self) -> bool {
        (self.0)()
    }
}

/// A checkout with two untracked files selected for a discard, and how many of
/// them are there.
fn two_drafts(
    worktree: &Path,
) -> (
    DiscardRequest,
    impl Fn() -> usize + Clone + Send + Sync + use<>,
) {
    let mut request = mixed_changes(worktree);
    fs::write(worktree.join("new/other"), "untracked\n").unwrap();
    request.tracked.clear();
    request.untracked = ["new/file", "new/other"].map(path).to_vec();
    let files = ["new/file", "new/other"].map(|name| worktree.join(name));
    let there = move || files.iter().filter(|file| file.exists()).count();
    (request, there)
}

/// Whoever asked may write to the files that are left from then on.
#[test]
fn a_discard_takes_no_file_once_its_time_is_up() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let (request, there) = two_drafts(&worktree);
    let cancel = CancellationToken::new();
    let counted = there.clone();
    let service = RepositoryService::new("git", Arc::new(WaitedForUntil(move || counted() < 2)));
    let discarded = Index::new(&service)
        .discard_undoably(&request, &cancel)
        .unwrap();
    let MutationOutcome::PartiallyApplied { paths, failures } = &discarded.outcome else {
        panic!("{discarded:?}");
    };
    assert_eq!((paths.len(), failures.len()), (1, 1), "{discarded:?}");
    assert!(
        failures[0].to_string().contains("ran out of time"),
        "{failures:?}"
    );
    assert_eq!(there(), 1);

    // What it took can be put back.
    let service = self::service();
    let restored = Index::new(&service)
        .restore_discarded(&worktree, None, &discarded.recovery.unwrap(), &cancel)
        .unwrap();
    assert_eq!(restored.recovery, None, "{restored:?}");
    assert_eq!(there(), 2);
}

#[test]
fn a_discard_replaces_no_tracked_file_once_its_time_is_up() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let request = mixed_changes(&worktree);
    let service = RepositoryService::new("git", Arc::new(WaitedForUntil(|| true)));
    let index = Index::new(&service);
    let discarded = index
        .discard_undoably(&request, &CancellationToken::new())
        .unwrap();
    assert!(
        matches!(&discarded.outcome, MutationOutcome::NotApplied { failure }
            if failure.to_string().contains("ran out of time")),
        "{discarded:?}"
    );
    assert_eq!(discarded.recovery, None);
    assert_eq!(
        fs::read(worktree.join("modified")).unwrap(),
        b"an hour of work\n"
    );
    assert!(worktree.join("new/file").exists());
    assert!(!worktree.join(".git/index.lock").exists());
    assert!(index.saved_discards(&worktree).unwrap().is_empty());
}

#[test]
fn an_undo_that_ran_out_of_time_can_be_finished_later() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let (request, there) = two_drafts(&worktree);
    let cancel = CancellationToken::new();
    let service = self::service();
    let index = Index::new(&service);
    let recovery = undoable(index.discard_undoably(&request, &cancel).unwrap());
    assert_eq!(there(), 0);

    let counted = there.clone();
    let hurried = RepositoryService::new("git", Arc::new(WaitedForUntil(move || counted() > 0)));
    let restored = Index::new(&hurried)
        .restore_discarded(&worktree, None, &recovery, &cancel)
        .unwrap();
    let MutationOutcome::PartiallyApplied { paths, failures } = &restored.outcome else {
        panic!("{restored:?}");
    };
    assert_eq!((paths.len(), failures.len()), (1, 1), "{restored:?}");
    assert!(
        failures[0].to_string().contains("ran out of time"),
        "{failures:?}"
    );
    assert_eq!(there(), 1);

    let saved = index.saved_discards(&worktree).unwrap().remove(0);
    let restored = index
        .restore_discarded(&worktree, None, &saved.recovery, &cancel)
        .unwrap();
    assert_eq!(restored.recovery, None, "{restored:?}");
    assert_eq!(there(), 2);
}

/// Runs Git for real, but stops it in the middle of `modified` and `deleted`,
/// which has just been begun.
struct StopsMidFile(std::path::PathBuf);

impl ProcessExecutor for StopsMidFile {
    fn execute(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        let output = cagents::process::SystemProcessExecutor.execute(command, cancellation)?;
        if command.arguments.iter().any(|given| given == "restore") {
            fs::write(self.0.join("modified"), "commit").unwrap();
            fs::write(self.0.join("deleted"), "").unwrap();
            return exit(255, b"");
        }
        Ok(output)
    }
}

#[test]
fn undoing_a_discard_replaces_a_file_git_was_stopped_in_the_middle_of() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let mut request = mixed_changes(&worktree);
    request.untracked.clear();
    let service = RepositoryService::new("git", Arc::new(StopsMidFile(worktree.clone())));
    let cancel = CancellationToken::new();
    let discarded = Index::new(&service)
        .discard_undoably(&request, &cancel)
        .unwrap();
    // Not the beginning of what Git writes, so it is someone's.
    fs::write(worktree.join("gone/nested"), "come\n").unwrap();

    let service = self::service();
    let restored = Index::new(&service)
        .restore_discarded(&worktree, None, &discarded.recovery.unwrap(), &cancel)
        .unwrap();
    let MutationOutcome::PartiallyApplied { paths, failures } = &restored.outcome else {
        panic!("{restored:?}");
    };
    assert_eq!(paths.len(), 3, "{restored:?}");
    assert!(
        matches!(failures.as_slice(), [MutationFailure::Path { path: refused, .. }]
            if *refused == path("gone/nested")),
        "{failures:?}"
    );
    let modified = worktree.join("modified");
    assert_eq!(fs::read(&modified).unwrap(), b"an hour of work\n");
    assert_eq!(
        fs::metadata(&modified).unwrap().mode() & 0o777,
        0o711,
        "the file keeps its own permissions"
    );
    assert!(!worktree.join("deleted").exists());
    assert_eq!(fs::read(worktree.join("gone/nested")).unwrap(), b"come\n");
}

/// Git no longer has the text that is there, so it could be the only copy.
#[test]
fn a_cut_off_file_stays_once_the_index_holds_something_else() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let mut request = mixed_changes(&worktree);
    request.untracked.clear();
    request.tracked.truncate(1);
    let service = RepositoryService::new("git", Arc::new(StopsMidFile(worktree.clone())));
    let cancel = CancellationToken::new();
    let discarded = Index::new(&service)
        .discard_undoably(&request, &cancel)
        .unwrap();
    let modified = worktree.join("modified");
    fs::write(&modified, "something else\n").unwrap();
    git(&worktree, &["add", "modified"]);
    fs::write(&modified, "commit").unwrap();

    let service = self::service();
    let restored = Index::new(&service)
        .restore_discarded(&worktree, None, &discarded.recovery.unwrap(), &cancel)
        .unwrap();
    assert!(
        matches!(restored.outcome, MutationOutcome::NotApplied { .. }),
        "{restored:?}"
    );
    assert!(restored.recovery.is_some());
    assert_eq!(fs::read(&modified).unwrap(), b"commit");
}

/// Git had written the whole file, so someone has shortened it since.
#[test]
fn undoing_a_finished_discard_leaves_a_file_that_was_shortened_since() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let mut request = mixed_changes(&worktree);
    request.untracked.clear();
    let service = service();
    let index = Index::new(&service);
    let cancel = CancellationToken::new();
    let recovery = undoable(index.discard_undoably(&request, &cancel).unwrap());
    fs::write(worktree.join("modified"), "commit").unwrap();

    let restored = index
        .restore_discarded(&worktree, None, &recovery, &cancel)
        .unwrap();
    assert!(
        matches!(&restored.outcome, MutationOutcome::PartiallyApplied { paths, .. }
            if paths.len() == 3),
        "{restored:?}"
    );
    assert_eq!(fs::read(worktree.join("modified")).unwrap(), b"commit");
}

/// A discard of `modified` alone that Git was stopped in the middle of.
fn stopped_mid_file(worktree: &Path) -> String {
    let mut request = mixed_changes(worktree);
    request.untracked.clear();
    request.tracked.truncate(1);
    let service = RepositoryService::new("git", Arc::new(StopsMidFile(worktree.to_path_buf())));
    let discarded = Index::new(&service)
        .discard_undoably(&request, &CancellationToken::new())
        .unwrap();
    assert_eq!(fs::read(worktree.join("modified")).unwrap(), b"commit");
    discarded.recovery.unwrap()
}

/// Where the discard `id` keeps its copies.
fn batch_directory(worktree: &Path, id: &str) -> PathBuf {
    let checkout = DiscardCheckout::open(worktree, None).unwrap();
    Store::existing(checkout.root(), checkout.admin())
        .unwrap()
        .iter()
        .find_map(|store| store.for_restore(checkout.root(), id).unwrap())
        .map(|(batch, _)| batch.path().to_path_buf())
        .unwrap()
}

/// Undoes the discard `id`, which leaves the file at `modified` alone.
fn refuses_to_replace_modified(worktree: &Path, id: &str) {
    let service = service();
    let restored = Index::new(&service)
        .restore_discarded(worktree, None, id, &CancellationToken::new())
        .unwrap();
    assert!(
        matches!(&restored.outcome, MutationOutcome::NotApplied { failure }
            if failure.to_string().contains("changed after it was discarded")),
        "{restored:?}"
    );
    assert_eq!(restored.recovery.as_deref(), Some(id));
}

/// It could have finished, and someone have shortened the file since.
#[test]
fn a_discard_saved_by_an_earlier_version_never_passes_for_one_cut_short() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let recovery = stopped_mid_file(&worktree);
    fs::remove_file(batch_directory(&worktree, &recovery).join("unfinished")).unwrap();

    refuses_to_replace_modified(&worktree, &recovery);
    assert_eq!(fs::read(worktree.join("modified")).unwrap(), b"commit");
}

/// Runs Git for real, and puts a folder where each discard saved in the given
/// folder keeps its mark, which then can't be removed as a file.
struct BlocksTheMark(PathBuf);

impl ProcessExecutor for BlocksTheMark {
    fn execute(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        let output = cagents::process::SystemProcessExecutor.execute(command, cancellation)?;
        if command.arguments.iter().any(|given| given == "restore") {
            let inside = |folder: &Path| {
                fs::read_dir(folder)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .collect::<Vec<_>>()
            };
            let store = inside(&self.0)
                .into_iter()
                .find(|path| path != &self.0.join("checkout"))
                .unwrap();
            for batch in inside(&store).into_iter().filter(|path| path.is_dir()) {
                let mark = batch.join("unfinished");
                if mark.exists() {
                    fs::remove_file(&mark).unwrap();
                    fs::create_dir(&mark).unwrap();
                }
            }
        }
        Ok(output)
    }
}

/// While the mark is there, an undo could replace a file shortened since.
#[test]
fn a_discard_says_when_it_could_not_be_marked_as_finished() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let mut request = mixed_changes(&worktree);
    request.untracked.clear();
    let service =
        RepositoryService::new("git", Arc::new(BlocksTheMark(fixture.path().to_path_buf())));
    let discarded = Index::new(&service)
        .discard_undoably(&request, &CancellationToken::new())
        .unwrap();

    let MutationOutcome::PartiallyApplied { paths, failures } = &discarded.outcome else {
        panic!("{discarded:?}");
    };
    assert_eq!(paths.len(), 4, "{discarded:?}");
    assert!(
        matches!(failures.as_slice(), [MutationFailure::Rejected { reason }]
            if reason.contains("could not mark the discard as finished")),
        "{failures:?}"
    );
    assert!(discarded.recovery.is_some());
    assert_eq!(fs::read(worktree.join("modified")).unwrap(), b"committed\n");
}

#[test]
fn a_cut_off_file_someone_made_executable_stays() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let recovery = stopped_mid_file(&worktree);
    let modified = worktree.join("modified");
    let executable = (fs::metadata(&modified).unwrap().mode() & 0o777) ^ 0o100;
    fs::set_permissions(&modified, fs::Permissions::from_mode(executable)).unwrap();

    refuses_to_replace_modified(&worktree, &recovery);
    assert_eq!(fs::read(&modified).unwrap(), b"commit");
    assert_eq!(fs::metadata(&modified).unwrap().mode() & 0o777, executable);
}

/// Not even one that leads to a file with the same beginning.
#[test]
fn a_symlink_in_place_of_a_cut_off_file_stays() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let recovery = stopped_mid_file(&worktree);
    let modified = worktree.join("modified");
    fs::rename(&modified, worktree.join("beside")).unwrap();
    std::os::unix::fs::symlink("beside", &modified).unwrap();

    refuses_to_replace_modified(&worktree, &recovery);
    assert_eq!(fs::read_link(&modified).unwrap(), Path::new("beside"));
    assert_eq!(fs::read(worktree.join("beside")).unwrap(), b"commit");
}

/// Runs Git for real, and cancels once it has written the whole files that a
/// cut off one is compared with.
struct CancelsOnceCompared;

impl ProcessExecutor for CancelsOnceCompared {
    fn execute(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        let output = cagents::process::SystemProcessExecutor.execute(command, cancellation)?;
        if command
            .arguments
            .iter()
            .any(|given| given == "checkout-index")
        {
            cancellation.cancel();
        }
        Ok(output)
    }
}

/// The background service can stop after the saved copy is back and before
/// the beginning that Git left has gone from beside the copies.
#[test]
fn an_undo_that_stopped_before_dropping_a_cut_off_file_can_be_cleared() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().join("checkout");
    let recovery = stopped_mid_file(&worktree);
    let modified = worktree.join("modified");
    let batch = batch_directory(&worktree, &recovery);
    let hurried = RepositoryService::new("git", Arc::new(CancelsOnceCompared));
    let restored = Index::new(&hurried)
        .restore_discarded(&worktree, None, &recovery, &CancellationToken::new())
        .unwrap();
    assert!(
        matches!(&restored.outcome, MutationOutcome::NotApplied { failure }
            if failure.to_string().contains("cancelled")),
        "{restored:?}"
    );
    assert_eq!(fs::read(&modified).unwrap(), b"commit");
    fs::rename(&modified, batch.join("replaced-0")).unwrap();
    fs::rename(batch.join("0"), &modified).unwrap();

    let service = service();
    let index = Index::new(&service);
    let restored = index
        .restore_discarded(&worktree, None, &recovery, &CancellationToken::new())
        .unwrap();
    assert_eq!(restored.recovery, None, "{restored:?}");
    assert!(!batch.exists(), "{restored:?}");
    assert_eq!(fs::read(&modified).unwrap(), b"an hour of work\n");
}
