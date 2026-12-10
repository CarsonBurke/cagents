use super::*;
use cagents::repository::{
    ProcessFailure,
    test_fixture::git::{
        FakeExecutor, exit, fake_service, git, git_output, launched_failure, oid, path, service,
        success, unstarted_failure,
    },
};
use std::{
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
    assert!(!worktree.path().join("keep/file.txt").exists());
    assert!(worktree.path().join("keep").is_dir());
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
    use std::os::unix::fs::PermissionsExt;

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
    use std::os::unix::fs::{PermissionsExt, symlink};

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
    assert_eq!(fs::read_dir(&worktree).unwrap().count(), 2);
    assert_eq!(fs::read_dir(fixture.path()).unwrap().count(), 3);
    fs::write(&other_link, b"changed after discard").unwrap();
    fs::set_permissions(&other_link, fs::Permissions::from_mode(0o600)).unwrap();

    // Reopen recovery from the persisted manifest. Remove the now-empty
    // directories to verify restore can reconstruct the original path.
    fs::remove_dir(worktree.join("new/inner")).unwrap();
    fs::remove_dir(worktree.join("new")).unwrap();
    let service = service();
    let index = Index::new(&service);
    let recoveries = index.discard_recoveries(&worktree).unwrap();
    let [recovery] = recoveries.as_slice() else {
        panic!("expected one retained discard, got {recoveries:?}");
    };
    assert_eq!(recovery.paths, request.untracked);
    assert_eq!(
        index
            .restore_discarded_untracked(&worktree, &recovery.id, &cancel)
            .unwrap(),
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
    assert!(index.discard_recoveries(&worktree).unwrap().is_empty());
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
    let recoveries = index.discard_recoveries(&worktree).unwrap();
    let id = &recoveries[0].id;
    symlink("missing", worktree.join("first")).unwrap();

    let outcome = index
        .restore_discarded_untracked(&worktree, id, &cancel)
        .unwrap();
    assert!(matches!(outcome, MutationOutcome::PartiallyApplied {
        paths, failures
    } if paths == [path("second")] && matches!(failures.as_slice(), [MutationFailure::Path { path: refused, reason }] if *refused == path("first") && reason.contains("already exists"))));
    assert_eq!(
        fs::read_link(worktree.join("first")).unwrap(),
        Path::new("missing")
    );
    assert_eq!(fs::read(worktree.join("second")).unwrap(), b"saved second");
    assert_eq!(
        index.discard_recoveries(&worktree).unwrap()[0].paths,
        [path("first")]
    );

    fs::remove_file(worktree.join("first")).unwrap();
    assert_eq!(
        index
            .restore_discarded_untracked(&worktree, id, &cancel)
            .unwrap(),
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
    let original_id = index.discard_recoveries(&worktree).unwrap().remove(0).id;
    fs::rename(outer.join(".git"), fixture.path().join("parked-admin")).unwrap();
    discard("newer");
    assert_eq!(index.discard_recoveries(&worktree).unwrap().len(), 2);
    assert_eq!(
        index
            .restore_discarded_untracked(&worktree, &original_id, &cancel)
            .unwrap(),
        MutationOutcome::Applied {
            paths: vec![path("older")]
        }
    );
    assert_eq!(fs::read(worktree.join("older")).unwrap(), b"older");
}
