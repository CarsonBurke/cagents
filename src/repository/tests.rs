use super::test_fixture::git::{
    FakeExecutor, exit, fake_service, launched_failure, oid, path, success, unstarted_failure,
};
use super::{service::PushEvidence, *};
use std::{ffi::OsStr, sync::Mutex};

/// Markers open and close a block at a line's start, in every style and
/// line ending Git writes; a setext heading's `=======` or a longer run
/// of `<` is not one, and a marker split across read chunks is still
/// found.
#[test]
fn conflict_marker_scan_finds_block_edges_only() {
    let scan = |bytes: &[u8]| {
        scan_conflict_markers(
            &mut io::Cursor::new(bytes),
            DEFAULT_CONFLICT_MARKER_SIZE,
            &CancellationToken::new(),
        )
        .unwrap()
    };
    assert!(scan(
        b"a\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> side\n"
    ));
    assert!(scan(
        b"a\n<<<<<<< HEAD\nours\n||||||| base\nold\n=======\ntheirs\n>>>>>>> side\n"
    ));
    assert!(scan(b"<<<<<<<\tHEAD\nours\n"));
    assert!(scan(b"<<<<<<< HEAD\r\nours\r\n"));
    assert!(scan(b"x\n>>>>>>> side"));
    assert!(scan(b"x\n<<<<<<<\n"));
    assert!(scan(b"x\n>>>>>>>"));
    assert!(!scan(b"clean text\nwith no markers\n"));
    assert!(!scan(b"Title\n=======\n"));
    assert!(!scan(b"<<<<<<<< eight\n"));
    assert!(!scan(b"  <<<<<<< indented\n"));
    assert!(!scan(b"\t>>>>>>> indented\n"));
    assert!(!scan(b"<<<<<<"));
    assert!(!scan(b""));
    // Git merges a file holding NUL as binary and writes no markers.
    assert!(!scan(b"\0\n<<<<<<< HEAD\n"));
    // A `conflict-marker-size` attribute widens the markers Git writes.
    let wide = |bytes: &[u8]| {
        scan_conflict_markers(&mut io::Cursor::new(bytes), 10, &CancellationToken::new()).unwrap()
    };
    assert!(wide(b"<<<<<<<<<< HEAD\n"));
    assert!(!wide(b"<<<<<<< HEAD\n"));

    // A reader that hands back one byte at a time splits every line.
    struct Trickle<'a>(&'a [u8]);
    impl Read for Trickle<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let Some((first, rest)) = self.0.split_first() else {
                return Ok(0);
            };
            buffer[0] = *first;
            self.0 = rest;
            Ok(1)
        }
    }
    let mut long = vec![b'x'; 100_000];
    long.extend_from_slice(b"\n>>>>>>> side\n");
    assert!(
        scan_conflict_markers(
            &mut Trickle(&long),
            DEFAULT_CONFLICT_MARKER_SIZE,
            &CancellationToken::new()
        )
        .unwrap()
    );
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(
        scan_conflict_markers(
            &mut Trickle(&long),
            DEFAULT_CONFLICT_MARKER_SIZE,
            &cancelled
        )
        .is_err()
    );
}

/// The `rev-parse --git-path` locating operation state that a snapshot
/// reads last, for a worktree in no merge, rebase, cherry-pick or revert.
fn no_operation() -> Result<ProcessOutput, ProcessFailure> {
    let mut paths = Vec::new();
    for state in OPERATION_STATE_PATHS {
        paths.extend_from_slice(format!(".git/{state}\n").as_bytes());
    }
    success(&paths)
}

mod file_inventory {
    use super::*;

    fn read_since(
        files: &[u8],
        status: &[u8],
        previous: Option<FileInventoryDigest>,
    ) -> FileInventoryRead {
        fake_service(vec![success(files), success(status)])
            .file_inventory(Path::new("/repo"), previous, &CancellationToken::new())
            .unwrap()
    }

    fn read(files: &[u8], status: &[u8]) -> FileInventory {
        match read_since(files, status, None) {
            FileInventoryRead::Changed(inventory) => *inventory,
            FileInventoryRead::Unchanged => panic!("a read without a digest always lists"),
        }
    }

    #[test]
    fn preserves_byte_exact_paths_and_both_change_areas() {
        let mut status = status_headers();
        status.extend_from_slice(
            b"1 MM N... 100644 100644 100644 a b odd \xfe name\0? untracked \xff\t\nname\0",
        );
        let inventory = read(
            b"H with spaces.txt\0? untracked \xff\t\nname\0H odd \xfe name\0",
            &status,
        );
        assert_eq!(
            inventory
                .files
                .paths
                .iter()
                .map(RepoPath::as_bytes)
                .collect::<Vec<_>>(),
            vec![
                &b"odd \xfe name"[..],
                b"untracked \xff\t\nname",
                b"with spaces.txt"
            ]
        );
        assert_eq!(inventory.files.tracked_count, 2);
        let entries = &inventory.status.entries;
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].path.as_bytes(), b"odd \xfe name");
        assert_eq!(entries[0].area, ChangeArea::Staged);
        assert_eq!(entries[1].path, entries[0].path);
        assert_eq!(entries[1].area, ChangeArea::Unstaged);
        assert_eq!(entries[0].kind, ChangeKind::Modified);
        assert_eq!(entries[1].kind, ChangeKind::Modified);
        assert_eq!(entries[2].path.as_bytes(), b"untracked \xff\t\nname");
        assert_eq!(entries[2].area, ChangeArea::Untracked);
        assert_eq!(inventory.status.dirty.staged, 1);
        assert_eq!(inventory.status.dirty.unstaged, 1);
        assert_eq!(inventory.status.dirty.untracked, 1);
    }

    #[test]
    fn retains_conflicts_and_both_deletion_areas() {
        let conflicts = [
            ("DD", ConflictKind::BothDeleted),
            ("AU", ConflictKind::AddedByUs),
            ("UD", ConflictKind::DeletedByThem),
            ("UA", ConflictKind::AddedByThem),
            ("DU", ConflictKind::DeletedByUs),
            ("AA", ConflictKind::BothAdded),
            ("UU", ConflictKind::BothModified),
        ];
        let mut files = b"H unstaged deletion\0".to_vec();
        let mut status = status_headers();
        for (xy, _) in conflicts {
            // An unmerged index can list three stages of the same path.
            for _ in 0..3 {
                files.extend_from_slice(format!("M conflict {xy}\0").as_bytes());
            }
            status.extend_from_slice(
                format!("u {xy} N... 100644 100644 100644 100644 a b c conflict {xy}\0").as_bytes(),
            );
        }
        status.extend_from_slice(b"1 D. N... 100644 000000 000000 a b staged deletion\0\x31 .D N... 100644 100644 000000 a b unstaged deletion\0");
        let inventory = read(&files, &status);
        assert_eq!(inventory.files.paths.len(), 8);
        assert_eq!(inventory.files.tracked_count, 8);
        assert!(!inventory.files.paths.contains(&path("staged deletion")));
        assert!(inventory.files.paths.contains(&path("unstaged deletion")));
        for (entry, (xy, kind)) in inventory.status.entries.iter().zip(conflicts) {
            assert_eq!(entry.path, path(&format!("conflict {xy}")));
            assert_eq!(entry.area, ChangeArea::Conflict);
            assert_eq!(entry.kind, ChangeKind::Unmerged);
            assert_eq!(entry.conflict, Some(kind));
        }
        let deleted = &inventory.status.entries[7..];
        assert_eq!(deleted.len(), 2);
        assert_eq!(deleted[0].path, path("staged deletion"));
        assert_eq!(deleted[0].area, ChangeArea::Staged);
        assert_eq!(deleted[1].path, path("unstaged deletion"));
        assert_eq!(deleted[1].area, ChangeArea::Unstaged);
        assert!(
            deleted
                .iter()
                .all(|entry| entry.kind == ChangeKind::Deleted)
        );
        assert_eq!(inventory.status.dirty.conflicted, 7);
    }

    #[test]
    fn distinguishes_copy_and_rename_sources_in_each_area() {
        for (xy, score, area, kind) in [
            ("RM", "R100", ChangeArea::Staged, ChangeKind::Renamed),
            ("CM", "C100", ChangeArea::Staged, ChangeKind::Copied),
            (".R", "R100", ChangeArea::Unstaged, ChangeKind::Renamed),
            (".C", "C100", ChangeArea::Unstaged, ChangeKind::Copied),
        ] {
            let mut files = b"H new \xfe name\0".to_vec();
            // Copies retain their source. An unstaged rename still has
            // its source in the index; the row converter handles that.
            if kind == ChangeKind::Copied || area == ChangeArea::Unstaged {
                files.extend_from_slice(b"H old \xff name\0");
            }
            let mut status = status_headers();
            status.extend_from_slice(
                format!("2 {xy} N... 100644 100644 100644 a b {score} ").as_bytes(),
            );
            status.extend_from_slice(b"new \xfe name\0old \xff name\0");
            let inventory = read(&files, &status);
            let entry = &inventory.status.entries[0];
            assert_eq!(entry.path.as_bytes(), b"new \xfe name");
            assert_eq!(
                entry.old_path.as_ref().unwrap().as_bytes(),
                b"old \xff name"
            );
            assert_eq!(entry.area, area);
            assert_eq!(entry.kind, kind);
            assert_eq!(inventory.files.paths.len(), if xy == "RM" { 1 } else { 2 });
            if area == ChangeArea::Staged {
                let modified = &inventory.status.entries[1];
                assert_eq!(modified.path, entry.path);
                assert_eq!(modified.area, ChangeArea::Unstaged);
                assert_eq!(modified.kind, ChangeKind::Modified);
                assert_eq!(modified.old_path, None);
            }
        }
    }

    #[test]
    fn digest_detects_unchanged_reads_and_changes_to_either_output() {
        let status = status_headers();
        let first = read(b"H file\0", &status);
        let same = read(b"H file\0", &status);
        assert_eq!(first.digest, same.digest);
        assert_eq!(first, same);
        assert_ne!(first.digest, read(b"H file\0? other\0", &status).digest);
        let mut modified = status;
        modified.extend_from_slice(b"1 .M N... 100644 100644 100644 a b file\0");
        assert_ne!(first.digest, read(b"H file\0", &modified).digest);
        // Both names display as the same replacement character, but the
        // inventory identity must retain the different underlying bytes.
        assert_ne!(
            read(b"H \xff\0", &modified).digest,
            read(b"H \xfe\0", &modified).digest
        );
        assert_ne!(
            file_inventory_digest(b"a", b"bc"),
            file_inventory_digest(b"ab", b"c")
        );
    }

    #[test]
    fn status_codes_round_trip_through_their_kinds() {
        for code in *b"MTADRCU?!X" {
            assert_eq!(change_kind_from_code(code).code(), code);
        }
        for xy in [b"DD", b"AU", b"UD", b"UA", b"DU", b"AA", b"UU"] {
            assert_eq!(parse_conflict_kind(xy, 0).unwrap().code(), *xy);
        }
    }

    #[test]
    fn skips_parsing_only_when_both_outputs_match_the_previous_digest() {
        let status = status_headers();
        let first = read(b"H file\0", &status);
        assert_eq!(
            read_since(b"H file\0", &status, Some(first.digest)),
            FileInventoryRead::Unchanged
        );
        assert!(matches!(
            read_since(b"H file\0? new\0", &status, Some(first.digest)),
            FileInventoryRead::Changed(inventory) if inventory.files.paths.len() == 2
        ));
        let error = fake_service(vec![success(b"H truncated"), success(&status)])
            .file_inventory(
                Path::new("/repo"),
                Some(first.digest),
                &CancellationToken::new(),
            )
            .unwrap_err();
        assert!(matches!(error, RepositoryError::InvalidGitOutput { .. }));
    }

    #[test]
    fn uses_two_read_only_commands_with_explicit_output_budgets() {
        let service = fake_service(vec![success(b""), success(&status_headers())]);
        service
            .file_inventory(Path::new("/repo"), None, &CancellationToken::new())
            .unwrap();
        let commands = service.executor.commands.lock().unwrap();
        assert_eq!(commands.len(), 2);
        assert!(commands[0].arguments.contains(&OsString::from("-tco")));
        assert!(
            commands[0]
                .arguments
                .contains(&OsString::from("--exclude-standard"))
        );
        assert!(
            commands[1]
                .arguments
                .contains(&OsString::from("--porcelain=v2"))
        );
        assert!(
            commands[1]
                .arguments
                .contains(&OsString::from("--untracked-files=all"))
        );
        assert!(
            commands[1]
                .arguments
                .contains(&OsString::from("--no-ahead-behind"))
        );
        for command in commands.iter() {
            assert_eq!(command.stdout_limit, MAX_FILE_INVENTORY_OUTPUT_BYTES);
            assert_eq!(command.stderr_limit, DEFAULT_STDERR_LIMIT);
            assert!(command.timeout.is_some());
            assert!(command.arguments.contains(&OsString::from("-z")));
            assert!(
                command
                    .arguments
                    .contains(&OsString::from("--no-optional-locks"))
            );
            assert!(
                command
                    .arguments
                    .contains(&OsString::from("diff.autoRefreshIndex=false"))
            );
            assert!(
                command
                    .arguments
                    .contains(&OsString::from("core.fsmonitor=false"))
            );
            assert_eq!(
                command.environment.get(OsStr::new("GIT_OPTIONAL_LOCKS")),
                Some(&OsString::from("0"))
            );
            for name in [
                "GIT_DIR",
                "GIT_WORK_TREE",
                "GIT_INDEX_FILE",
                "GIT_COMMON_DIR",
            ] {
                assert!(command.removed_environment.contains(&OsString::from(name)));
            }
        }
    }

    #[test]
    fn propagates_executor_failures_without_returning_a_partial_inventory() {
        for kind in [
            ProcessFailureKind::OutputLimit,
            ProcessFailureKind::TimedOut,
            ProcessFailureKind::Cancelled,
        ] {
            for failing_read in 0..2 {
                let failure = ProcessFailure {
                    kind,
                    program: PathBuf::from("git"),
                    exit_code: None,
                    signal: None,
                    stdout: b"truncated excerpt".to_vec(),
                    stderr: Vec::new(),
                    message: "inventory read failed".into(),
                    started: true,
                };
                let mut outputs = Vec::new();
                if failing_read == 1 {
                    outputs.push(success(b"H file\0"));
                }
                outputs.push(Err(failure));
                let service = fake_service(outputs);
                let error = service
                    .file_inventory(Path::new("/repo"), None, &CancellationToken::new())
                    .unwrap_err();
                assert!(matches!(error, RepositoryError::Process(failure) if failure.kind == kind));
                assert_eq!(
                    service.executor.commands.lock().unwrap().len(),
                    failing_read + 1
                );
            }
        }
    }

    #[test]
    fn preserves_parse_failure_diagnostics_for_either_read() {
        for (files, status) in [
            (&b"H truncated"[..], status_headers()),
            (&b"H file\0"[..], b"? truncated".to_vec()),
        ] {
            let service = fake_service(vec![success(files), success(&status)]);
            let error = service
                .file_inventory(Path::new("/repo"), None, &CancellationToken::new())
                .unwrap_err();
            let RepositoryError::InvalidGitOutput { process, .. } = error else {
                panic!("expected parse failure, got {error:?}");
            };
            assert_eq!(
                process.stdout,
                if files.ends_with(&[0]) {
                    &status
                } else {
                    files
                }
            );
        }
    }
}

#[test]
fn parses_worktree_porcelain_and_ignores_future_fields() {
    let input = b"worktree /repo\0HEAD 0123456789012345678901234567890123456789\0branch refs/heads/main\0locked reason\0future value\0\0worktree /repo/wt\0HEAD aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\0detached\0prunable missing\0\0";
    let records = parse_worktree_list(input).unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].path, PathBuf::from("/repo"));
    assert_eq!(records[0].branch.as_deref(), Some("refs/heads/main"));
    assert_eq!(records[0].lock.reason.as_deref(), Some("reason"));
    assert!(records[1].detached);
    assert_eq!(records[1].prunable_reason.as_deref(), Some("missing"));
}

#[test]
fn worktrees_side_by_side_have_ids_that_hash_apart() {
    use std::{
        collections::HashSet,
        hash::{BuildHasher, RandomState},
    };
    let hasher = RandomState::new();
    let hashes: HashSet<u64> = (0..2_000)
        .map(|number| PathBuf::from(format!("/work/app/.worktrees/issue-{number}")))
        .map(|path| hasher.hash_one(stable_worktree_id(&path)))
        .collect();
    assert_eq!(hashes.len(), 2_000);
}

#[test]
fn rejects_truncated_worktree_porcelain() {
    assert!(matches!(
        parse_worktree_list(b"worktree /repo"),
        Err(GitParseError::Truncated { .. })
    ));
}

#[cfg(unix)]
#[test]
fn preserves_non_utf8_worktree_paths() {
    use std::os::unix::ffi::OsStrExt;

    let mut input = b"worktree /repo/".to_vec();
    input.push(0xff);
    input.extend_from_slice(b"\0HEAD 0123456789012345678901234567890123456789\0\0");
    let records = parse_worktree_list(&input).unwrap();
    assert_eq!(records[0].path.as_os_str().as_bytes().last(), Some(&0xff));
}

/// The branch a worktree is on is a label. Requiring it to decode made one
/// worktree checked out on a branch Git accepts fail the whole listing —
/// the very degradation the status parser already applies to the same
/// value under a different name.
#[cfg(unix)]
#[test]
fn a_worktree_branch_that_is_not_utf8_costs_nothing_but_its_own_label() {
    let mut input =
        b"worktree /repo\0HEAD 0123456789012345678901234567890123456789\0branch refs/heads/b"
            .to_vec();
    input.push(0xff);
    input.extend_from_slice(b"ad\0\0worktree /repo/wt\0HEAD aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\0branch refs/heads/main\0\0");
    let records = parse_worktree_list(&input).expect("a label is not a framing failure");

    assert_eq!(records.len(), 2);
    assert_eq!(
        records[0].branch.as_deref(),
        Some(String::from_utf8_lossy(b"refs/heads/b\xffad").as_ref())
    );
    // The worktree that shares the listing is unharmed, which is the whole
    // point: `list_worktrees` is what a project load depends on.
    assert_eq!(records[1].branch.as_deref(), Some("refs/heads/main"));
    // A `branch` field with no value at all is still framing, not a label.
    assert!(matches!(
        parse_worktree_list(b"worktree /repo\0branch\0\0"),
        Err(GitParseError::Malformed { .. })
    ));
}

/// Each half of a change says whether either side it compares is a link
/// or a submodule's commit, from the modes Git reports for that half.
#[test]
fn each_change_says_whether_its_diff_compares_a_link() {
    let input = b"# branch.oid 0123456789012345678901234567890123456789\0# branch.head main\0\
1 MM N... 100644 120000 120000 a b staged-link\0\
1 TM N... 120000 100644 100644 a b was-link\0\
1 .M N... 100644 100644 100644 a b plain\0\
1 .M S.M. 160000 160000 160000 a b module\0\
u UU N... 100644 120000 100644 100644 a b c conflicted\0\
? untracked\0";
    let status = parse_status(input).unwrap();
    let links: Vec<_> = status
        .entries
        .iter()
        .map(|entry| (entry.path.to_string(), entry.area, entry.link))
        .collect();
    assert_eq!(
        links,
        [
            ("staged-link".into(), ChangeArea::Staged, Some(true)),
            ("staged-link".into(), ChangeArea::Unstaged, Some(true)),
            ("was-link".into(), ChangeArea::Staged, Some(true)),
            ("was-link".into(), ChangeArea::Unstaged, Some(false)),
            ("plain".into(), ChangeArea::Unstaged, Some(false)),
            ("module".into(), ChangeArea::Unstaged, Some(true)),
            ("conflicted".into(), ChangeArea::Conflict, Some(true)),
            ("untracked".into(), ChangeArea::Untracked, None),
        ]
    );
}

#[test]
fn parses_status_headers_changes_conflict_and_rename_source() {
    let input = b"# branch.oid 0123456789012345678901234567890123456789\0# branch.head feature\0# branch.upstream origin/feature\0# branch.ab +2 -3\x001 M. N... 100644 100644 100644 a b file\x002 .M S... 100644 100644 100644 a b R100 new name\0old name\0u UU N... 100644 100644 100644 100644 a b c conflict\0? untracked\0";
    let status = parse_status(input).unwrap();
    assert!(matches!(status.head, HeadState::Branch { ref name, .. } if name == "feature"));
    assert_eq!(status.dirty.staged, 1);
    assert_eq!(status.dirty.unstaged, 1);
    assert_eq!(status.dirty.conflicted, 1);
    assert_eq!(status.dirty.untracked, 1);
    assert_eq!(status.dirty.submodule, 1);
    assert!(matches!(
        status.tracking,
        TrackingState::Compared {
            ahead: 2,
            behind: 3,
            ..
        }
    ));
}

/// Git lists every untracked file by name, and another repository as its
/// folder. The two are told apart, since staging a folder records a pointer.
#[test]
fn an_untracked_repository_is_not_an_untracked_file() {
    let status =
        parse_status(b"# branch.oid (initial)\0# branch.head main\0? notes.md\0? vendored/\0")
            .unwrap();
    let nested: Vec<_> = status.entries.iter().map(|entry| entry.submodule).collect();
    assert_eq!(nested, [false, true]);
}

#[test]
fn a_tracked_change_names_what_the_index_holds() {
    let staged = "1111111111111111111111111111111111111111";
    let restaged = "2222222222222222222222222222222222222222";
    let none = "0000000000000000000000000000000000000000";
    let input = format!(
        "# branch.oid {staged}\0# branch.head main\x001 MM N... 100644 100644 100644 {staged} {restaged} file\x001 D. N... 100644 000000 000000 {staged} {none} gone\0"
    );
    let status = parse_status(input.as_bytes()).unwrap();
    let oids = status
        .entries
        .iter()
        .map(|entry| {
            (
                entry.path.as_path().to_str().unwrap(),
                entry.index_oid.as_deref(),
            )
        })
        .collect::<Vec<_>>();
    // Both halves of a staged and modified file compare against the same
    // index object, and a staged deletion leaves none.
    assert_eq!(
        oids,
        [
            ("file", Some(restaged)),
            ("file", Some(restaged)),
            ("gone", None)
        ]
    );
}

#[test]
fn rejects_missing_rename_source_and_malformed_ab() {
    assert!(parse_status(b"2 R. N... 100644 100644 100644 a b R100 path\0").is_err());
    assert!(parse_status(b"# branch.ab +x -2\0").is_err());
    assert_eq!(
        parse_status(b"# branch.oid 0123456789012345678901234567890123456789\0# branch.head feature\0# branch.upstream origin/feature\0# branch.ab +? -?\0")
            .unwrap()
            .tracking,
        TrackingState::Unknown {
            upstream: Some("origin/feature".into())
        }
    );
    assert!(matches!(
        parse_status(b"? path"),
        Err(GitParseError::Truncated { .. })
    ));
    assert!(parse_status(&[]).is_err());
}

#[test]
fn status_command_is_shell_free_and_explicit() {
    let service = RepositoryService::new("/usr/bin/git", Arc::new(FakeExecutor::default()));
    let command = service.status_command(Path::new("/tmp/repo; touch /tmp/pwned"));
    assert_eq!(command.program, PathBuf::from("/usr/bin/git"));
    assert_eq!(command.arguments[0], OsString::from("-C"));
    assert_eq!(
        command.arguments[1],
        OsString::from("/tmp/repo; touch /tmp/pwned")
    );
    assert!(
        !command
            .arguments
            .iter()
            .any(|argument| argument == OsStr::new("sh"))
    );
}

mod git_contracts {
    use super::test_fixture::git::{IsolatedExecutor, git, git_output, service};
    use super::*;

    #[test]
    fn ignored_file_listing_preserves_collapsed_folders_and_git_rules() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "-b", "main"]);
        fs::write(
            root.join(".gitignore"),
            "build/\nempty/\n*.log\n!keep.log\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("build/nested")).unwrap();
        fs::create_dir(root.join("empty")).unwrap();
        fs::write(root.join("build/nested/artifact"), "generated").unwrap();
        fs::write(root.join("build/tracked"), "tracked").unwrap();
        git(root, &["add", "-f", "build/tracked"]);
        fs::write(root.join("ignored #1.log"), "ignored").unwrap();
        fs::write(root.join("keep.log"), "included").unwrap();
        fs::write(root.join("private.txt"), "local ignore").unwrap();
        fs::create_dir_all(root.join(".git/info")).unwrap();
        fs::write(root.join(".git/info/exclude"), "private.txt\n").unwrap();
        let files = service()
            .ignored_files(
                root,
                &[path("build/tracked")],
                &CancellationToken::default(),
            )
            .unwrap();
        assert_eq!(
            files.ignored,
            vec![path("ignored #1.log"), path("private.txt")]
        );
        assert_eq!(
            files.ignored_directories,
            vec![path("build"), path("build/nested"), path("empty")]
        );
        assert!(
            !files
                .ignored
                .iter()
                .any(|path| path.display().contains("artifact")),
            "collapsed folders must not enumerate descendants"
        );
        fs::remove_dir_all(root.join("build/nested")).unwrap();
        let files = service()
            .ignored_files(
                root,
                &[path("build/tracked")],
                &CancellationToken::default(),
            )
            .unwrap();
        assert!(
            files.ignored_directories.contains(&path("build")),
            "an ignored folder with only tracked children still has ignored styling"
        );
    }

    /// Whether a file is ignored is not part of the digest, so a
    /// browsing read names the ignored entries even when the rest of
    /// the snapshot is unchanged.
    #[test]
    fn a_browsing_read_names_ignored_entries_even_when_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "-b", "main"]);
        fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        fs::write(root.join("first.log"), "").unwrap();
        let cancel = CancellationToken::new();
        let read = |previous: Option<&SnapshotDigest>| {
            service()
                .browsing_snapshot_settled_before(
                    root,
                    SnapshotOptions::default(),
                    previous,
                    std::time::SystemTime::now(),
                    &cancel,
                )
                .unwrap()
        };
        let (SnapshotRead::Changed { snapshot, digest }, ignored) = read(None) else {
            panic!("a read with no previous digest is a change");
        };
        assert!(snapshot.files.ignored.is_empty(), "named beside the read");
        assert_eq!(ignored.ignored, [path("first.log")]);
        let digest = digest.expect("no write is racy");

        fs::write(root.join("second.log"), "").unwrap();
        let (read, ignored) = read(Some(&digest));
        assert_eq!(read, SnapshotRead::Unchanged);
        assert_eq!(ignored.ignored, [path("first.log"), path("second.log")]);
    }

    #[test]
    fn a_snapshot_reads_unchanged_until_anything_it_shows_changes() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "-b", "main"]);
        fs::write(root.join("tracked.txt"), "one\n").unwrap();
        git(root, &["add", "tracked.txt"]);
        git(root, &["commit", "-m", "base"]);
        fs::write(root.join("tracked.txt"), "one\ntwo\n").unwrap();
        fs::write(root.join("untracked.txt"), "a\n").unwrap();
        let cancel = CancellationToken::new();
        // Every write below finished before its read began, so none is
        // racy; the window itself has its own test.
        let read_with = |options: SnapshotOptions, previous: Option<&SnapshotDigest>| {
            service()
                .snapshot_settled_before(
                    root,
                    options,
                    previous,
                    std::time::SystemTime::now(),
                    &cancel,
                )
                .unwrap()
        };
        let read = |previous| read_with(SnapshotOptions::default(), previous);
        let changed = |read: SnapshotRead| match read {
            SnapshotRead::Changed { snapshot, digest } => {
                (*snapshot, digest.expect("no write is racy"))
            }
            SnapshotRead::Unchanged => panic!("the read should have seen a change"),
        };
        let added = |snapshot: &RepositorySnapshot, area: ChangeArea| {
            snapshot.status.area(area).next().unwrap().added_lines
        };

        let (first, digest) = changed(read(None));
        assert_eq!(added(&first, ChangeArea::Unstaged), Some(1));
        assert_eq!(read(Some(&digest)), SnapshotRead::Unchanged);

        // Editing a file that is already modified leaves its status line
        // as it was; only the line counts move.
        fs::write(root.join("tracked.txt"), "one\ntwo\nthree\n").unwrap();
        let (edited, digest) = changed(read(Some(&digest)));
        assert_eq!(edited.status.entries.len(), first.status.entries.len());
        assert_eq!(added(&edited, ChangeArea::Unstaged), Some(2));

        // A rewrite of the same size is told apart by its times alone.
        // Two writes this close can share a coarse timestamp, which the
        // racy window exists for, so this one names its own mtime.
        fs::write(root.join("tracked.txt"), "one\nTWO\nthree\n").unwrap();
        fs::File::options()
            .write(true)
            .open(root.join("tracked.txt"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000))
            .unwrap();
        let (_, digest) = changed(read(Some(&digest)));

        // An untracked file's status line is only its name.
        fs::write(root.join("untracked.txt"), "a\nb\nc\n").unwrap();
        let (grown, digest) = changed(read(Some(&digest)));
        assert_eq!(added(&grown, ChangeArea::Untracked), Some(3));

        // Staging changes the index and nothing in the worktree.
        git(root, &["add", "tracked.txt"]);
        let (staged, digest) = changed(read(Some(&digest)));
        assert_eq!(added(&staged, ChangeArea::Staged), Some(2));

        // A new branch or remote moves no file but is listed.
        git(root, &["branch", "topic"]);
        let (branched, digest) = changed(read(Some(&digest)));
        assert_eq!(branched.local_refs.len(), 2);
        git(
            root,
            &["remote", "add", "origin", "https://example.invalid/r"],
        );
        let (remote, digest) = changed(read(Some(&digest)));
        assert_eq!(remote.remotes.len(), 1);

        // A read the caller asks for differently is a different read.
        let collapsed = SnapshotOptions {
            untracked_changes: false,
            untracked_files: true,
        };
        assert!(matches!(
            read_with(collapsed, Some(&digest)),
            SnapshotRead::Changed { .. }
        ));
        assert_eq!(read(Some(&digest)), SnapshotRead::Unchanged);
    }

    /// A file written just now could be written again within the same
    /// timestamp tick, so its identity is not trusted to stand for it.
    #[test]
    fn a_freshly_written_change_is_never_reported_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "-b", "main"]);
        fs::write(root.join("fresh.txt"), "one\n").unwrap();
        let cancel = CancellationToken::new();
        let SnapshotRead::Changed { digest, .. } = service()
            .snapshot_if_changed(root, SnapshotOptions::default(), None, &cancel)
            .unwrap()
        else {
            panic!("a read without a digest always reads in full");
        };
        assert_eq!(digest, None);
        // The same file is trusted once it was written before the cutoff.
        let SnapshotRead::Changed { digest, .. } = service()
            .snapshot_settled_before(
                root,
                SnapshotOptions::default(),
                None,
                std::time::SystemTime::now(),
                &cancel,
            )
            .unwrap()
        else {
            panic!("a read without a digest always reads in full");
        };
        assert!(digest.is_some());
    }

    /// Every listing with untracked files in it is over the limit.
    struct TooManyUntracked;

    impl ProcessExecutor for TooManyUntracked {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let lists_them = command
                .arguments
                .iter()
                .any(|argument| argument == "--untracked-files=all" || argument == "-tco");
            if lists_them {
                return Err(ProcessFailure {
                    kind: ProcessFailureKind::OutputLimit,
                    program: command.program.clone(),
                    exit_code: None,
                    signal: None,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    message: "too much".into(),
                    started: true,
                });
            }
            IsolatedExecutor.execute(command, cancellation)
        }
    }

    #[test]
    fn too_many_untracked_files_leave_the_tracked_changes_readable() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "-b", "main"]);
        fs::write(root.join("tracked.txt"), "one\n").unwrap();
        git(root, &["add", "tracked.txt"]);
        git(root, &["commit", "-m", "first"]);
        fs::write(root.join("tracked.txt"), "two\n").unwrap();
        let read = |service: RepositoryService<_>, options, previous: Option<&SnapshotDigest>| {
            service
                .snapshot_settled_before(
                    root,
                    options,
                    previous,
                    std::time::SystemTime::now() + Duration::from_secs(1),
                    &CancellationToken::new(),
                )
                .unwrap()
        };
        let limited = || RepositoryService::new("git", Arc::new(TooManyUntracked));
        let SnapshotRead::Changed { snapshot, digest } =
            read(limited(), SnapshotOptions::default(), None)
        else {
            panic!("a read without a digest always reads in full");
        };
        assert!(snapshot.status.untracked_overflow && snapshot.status.untracked_omitted);
        assert_eq!(snapshot.status.dirty.unstaged, 1);
        assert_eq!(snapshot.files.paths, vec![path("tracked.txt")]);

        // Nobody asked for them here, so nothing is said about them.
        let collapsed = SnapshotOptions {
            untracked_changes: false,
            untracked_files: false,
        };
        let SnapshotRead::Changed { snapshot, .. } = read(limited(), collapsed, None) else {
            panic!("a read without a digest always reads in full");
        };
        assert!(!snapshot.status.untracked_overflow);

        // The Files view asks for them while their changes are folded away.
        let browsing = SnapshotOptions {
            untracked_changes: false,
            untracked_files: true,
        };
        let SnapshotRead::Changed { snapshot, .. } = read(limited(), browsing, None) else {
            panic!("a read without a digest always reads in full");
        };
        assert_eq!(snapshot.files.paths, vec![path("tracked.txt")]);

        // Once they are gone the status reads the same, but isn't.
        let listed = service()
            .snapshot_settled_before(
                root,
                SnapshotOptions::default(),
                digest.as_ref(),
                std::time::SystemTime::now() + Duration::from_secs(1),
                &CancellationToken::new(),
            )
            .unwrap();
        assert!(matches!(listed, SnapshotRead::Changed { .. }));
    }

    #[test]
    fn collapsed_untracked_snapshot_skips_untracked_status_and_file_listing() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "-b", "main"]);
        fs::write(root.join("tracked.txt"), "tracked\n").unwrap();
        fs::write(root.join(".gitignore"), "ignored.txt\nignored-dir/\n").unwrap();
        git(root, &["add", "tracked.txt", ".gitignore"]);
        fs::write(root.join("untracked.txt"), "one\ntwo\n").unwrap();
        fs::write(root.join("ignored.txt"), "ignored\n").unwrap();
        fs::create_dir(root.join("ignored-dir")).unwrap();
        fs::write(root.join("ignored-dir/nested.txt"), "ignored\n").unwrap();
        fs::create_dir_all(root.join(".git/info")).unwrap();
        fs::write(root.join(".git/info/exclude"), "private.txt\n").unwrap();
        fs::write(root.join("private.txt"), "ignored\n").unwrap();
        let cancel = CancellationToken::new();
        let collapsed = service()
            .snapshot_with_options(
                root,
                SnapshotOptions {
                    untracked_changes: false,
                    untracked_files: false,
                },
                &cancel,
            )
            .unwrap();
        assert_eq!(collapsed.status.dirty.untracked, 0);
        assert_eq!(
            collapsed.files.paths,
            vec![path(".gitignore"), path("tracked.txt")]
        );
        assert!(
            collapsed
                .status
                .entries
                .iter()
                .all(|entry| entry.area != ChangeArea::Untracked)
        );
        let expanded = service()
            .snapshot_with_options(root, SnapshotOptions::default(), &cancel)
            .unwrap();
        assert_eq!(expanded.status.dirty.untracked, 1);
        assert_eq!(
            expanded.files.paths,
            vec![
                path(".gitignore"),
                path("tracked.txt"),
                path("untracked.txt")
            ]
        );
        assert_eq!(
            expanded
                .status
                .area(ChangeArea::Untracked)
                .next()
                .unwrap()
                .added_lines,
            Some(2)
        );
        let command = service().status_command_with_untracked(root, false);
        assert!(
            command
                .arguments
                .contains(&OsString::from("--untracked-files=no"))
        );
    }

    #[test]
    fn status_summary_counts_untracked_files_without_descending_into_untracked_dirs() {
        struct TooManyNormalUntracked;

        impl ProcessExecutor for TooManyNormalUntracked {
            fn execute(
                &self,
                command: &CommandSpec,
                cancellation: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                if command
                    .arguments
                    .iter()
                    .any(|argument| argument == "--untracked-files=normal")
                {
                    return Err(ProcessFailure {
                        kind: ProcessFailureKind::OutputLimit,
                        program: command.program.clone(),
                        exit_code: None,
                        signal: None,
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                        message: "too much".into(),
                        started: true,
                    });
                }
                IsolatedExecutor.execute(command, cancellation)
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "-b", "main"]);
        fs::write(root.join("tracked.txt"), "one\n").unwrap();
        fs::write(root.join(".gitignore"), "ignored.txt\nignored-dir/\n").unwrap();
        git(root, &["add", "tracked.txt", ".gitignore"]);
        git(root, &["commit", "-m", "initial"]);

        fs::write(root.join("auth.py"), "def check(): pass\n").unwrap();
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::write(root.join("nested/a.py"), "a\n").unwrap();
        fs::write(root.join("nested/b.py"), "b\n").unwrap();
        fs::write(root.join("ignored.txt"), "skip\n").unwrap();
        fs::create_dir_all(root.join("ignored-dir")).unwrap();
        fs::write(root.join("ignored-dir/skip.txt"), "skip\n").unwrap();

        let command = service().status_summary_command(root);
        assert!(
            command
                .arguments
                .contains(&OsString::from("--untracked-files=normal"))
        );
        assert!(
            !command
                .arguments
                .contains(&OsString::from("--untracked-files=all"))
        );

        let status = service()
            .status_summary(root, &CancellationToken::new())
            .unwrap();
        assert!(!status.untracked_omitted);
        assert!(!status.untracked_overflow);
        assert!(status.entries.is_empty());
        assert!(status.dirty.is_dirty());
        assert_eq!(status.dirty.staged, 0);
        assert_eq!(status.dirty.unstaged, 0);
        assert_eq!(status.dirty.submodule, 0);
        // `auth.py` and the collapsed `nested/` directory; ignored entries are excluded.
        assert_eq!(status.dirty.untracked, 2);

        fs::write(root.join("tracked.txt"), "two\n").unwrap();
        let limited = RepositoryService::new("git", Arc::new(TooManyNormalUntracked));
        let fallback = limited
            .status_summary(root, &CancellationToken::new())
            .unwrap();
        assert!(fallback.untracked_omitted && fallback.untracked_overflow);
        assert!(fallback.entries.is_empty());
        assert_eq!(fallback.dirty.unstaged, 1);
        assert_eq!(fallback.dirty.untracked, 0);
    }

    #[test]
    fn commit_navigation_reads_root_renames_and_deletions_from_immutable_objects() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "-b", "main"]);
        fs::write(root.join("old.txt"), "original\n").unwrap();
        git(root, &["add", "-A"]);
        git(root, &["commit", "-m", "initial"]);
        let cancel = CancellationToken::new();
        let first = service().resolve_head(root, &cancel).unwrap().unwrap();
        let entries = service()
            .commit_diff_entries(root, &first, None, &cancel)
            .unwrap();
        assert_eq!(entries[0].kind, ChangeKind::Added);
        git(root, &["mv", "old.txt", "new.txt"]);
        git(root, &["commit", "-m", "rename"]);
        let renamed = service().resolve_head(root, &cancel).unwrap().unwrap();
        git(root, &["rm", "new.txt"]);
        git(root, &["commit", "-m", "delete"]);
        let deleted = service().resolve_head(root, &cancel).unwrap().unwrap();
        let entries = service()
            .commit_diff_entries(root, &renamed, Some(&first), &cancel)
            .unwrap();
        assert_eq!(entries[0].kind, ChangeKind::Renamed);
        assert_eq!(entries[0].old_path, Some(path("old.txt")));
        let entries = service()
            .commit_diff_entries(root, &deleted, Some(&renamed), &cancel)
            .unwrap();
        assert_eq!(entries[0].kind, ChangeKind::Deleted);
        assert!(!root.join("new.txt").exists());
        // A historical rename remains readable after both names disappeared.
        let diff = service()
            .diff(
                &DiffRequest {
                    worktree: root.into(),
                    path: path("new.txt"),
                    old_path: Some(path("old.txt")),
                    basis: DiffBasis::CommitToParent {
                        oid: renamed,
                        parent: Some(first),
                    },
                },
                &cancel,
            )
            .unwrap();
        assert!(matches!(
            diff,
            DiffContent::Comparison {
                old: DiffSide::Text { .. },
                new: DiffSide::Text { .. },
                ..
            }
        ));
    }

    #[test]
    fn index_to_worktree_diff_keeps_original_root_after_index_read() {
        struct ReplaceAfterIndex {
            root: PathBuf,
            parked: PathBuf,
        }

        impl ProcessExecutor for ReplaceAfterIndex {
            fn execute(
                &self,
                command: &CommandSpec,
                cancellation: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                let output = IsolatedExecutor.execute(command, cancellation)?;
                if command
                    .arguments
                    .iter()
                    .any(|argument| argument == "ls-files")
                {
                    assert!(output.success);
                    assert!(output.stdout.is_empty(), "the original index is empty");
                    fs::rename(&self.root, &self.parked).unwrap();
                    fs::create_dir(&self.root).unwrap();
                    git(&self.root, &["init", "-b", "main"]);
                    fs::write(self.root.join("file"), b"foreign work\n").unwrap();
                }
                Ok(output)
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("worktree");
        let parked = directory.path().join("original");
        fs::create_dir(&root).unwrap();
        git(&root, &["init", "-b", "main"]);
        fs::write(root.join("file"), b"original work\n").unwrap();
        let service = RepositoryService::new(
            "git",
            Arc::new(ReplaceAfterIndex {
                root: root.clone(),
                parked: parked.clone(),
            }),
        );
        let content = service
            .diff(
                &DiffRequest {
                    worktree: root.clone(),
                    path: path("file"),
                    old_path: None,
                    basis: DiffBasis::IndexToWorktree,
                },
                &CancellationToken::new(),
            )
            .unwrap();
        assert!(matches!(
            content,
            DiffContent::Comparison {
                old: DiffSide::Absent,
                new: DiffSide::Text { ref text, .. },
                ..
            } if text == "original work\n"
        ));
        assert_eq!(fs::read(root.join("file")).unwrap(), b"foreign work\n");
        assert_eq!(fs::read(parked.join("file")).unwrap(), b"original work\n");
    }

    #[test]
    fn branch_comparison_remains_pinned_when_refs_move_between_git_reads() {
        struct AdvancingExecutor {
            root: PathBuf,
            next: Oid,
        }

        impl ProcessExecutor for AdvancingExecutor {
            fn execute(
                &self,
                command: &CommandSpec,
                cancellation: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                if command
                    .arguments
                    .iter()
                    .any(|argument| argument == "show-ref")
                {
                    assert_eq!(
                        command.environment.get(OsStr::new("GIT_NO_LAZY_FETCH")),
                        Some(&OsString::from("1")),
                        "selected-base reads must not fetch missing promisor objects"
                    );
                }
                let output = IsolatedExecutor.execute(command, cancellation)?;
                if command
                    .arguments
                    .iter()
                    .any(|argument| argument == "merge-base")
                {
                    git(&self.root, &["update-ref", "HEAD", self.next.as_str()]);
                    git(
                        &self.root,
                        &["update-ref", "refs/heads/base", self.next.as_str()],
                    );
                }
                Ok(output)
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let cancellation = CancellationToken::new();
        git(root, &["init", "-b", "base"]);
        fs::write(root.join("old.txt"), b"rename contents\n").unwrap();
        fs::write(root.join("deleted.txt"), b"removed\n").unwrap();
        git(root, &["add", "-A"]);
        git(root, &["commit", "-m", "ancestor"]);
        let ancestor = service()
            .resolve_head(root, &cancellation)
            .unwrap()
            .unwrap();
        git(root, &["checkout", "-b", "feature"]);
        fs::rename(root.join("old.txt"), root.join("new\nname.txt")).unwrap();
        fs::remove_file(root.join("deleted.txt")).unwrap();
        git(root, &["add", "-A"]);
        git(root, &["commit", "-m", "branch changes"]);
        let compared = service()
            .resolve_head(root, &cancellation)
            .unwrap()
            .unwrap();
        fs::write(root.join("later.txt"), b"not in comparison\n").unwrap();
        git(root, &["add", "-A"]);
        git(root, &["commit", "-m", "later"]);
        let next = service()
            .resolve_head(root, &cancellation)
            .unwrap()
            .unwrap();
        git(root, &["checkout", "base"]);
        fs::write(root.join("base-only.txt"), b"not a branch change\n").unwrap();
        git(root, &["add", "-A"]);
        git(root, &["commit", "-m", "base advanced"]);
        git(root, &["checkout", "feature"]);
        git(root, &["update-ref", "HEAD", compared.as_str()]);
        let base_ref = ValidatedRefName::parse("refs/heads/base").unwrap();
        let advancing = RepositoryService::new(
            "git",
            Arc::new(AdvancingExecutor {
                root: root.into(),
                next,
            }),
        );

        let comparison = advancing
            .branch_comparison(root, &base_ref, &cancellation)
            .unwrap();

        assert_eq!(comparison.head, compared);
        assert_eq!(comparison.merge_base, ancestor);
        assert_eq!(
            comparison.entries,
            vec![
                DiffEntry {
                    path: path("deleted.txt"),
                    old_path: None,
                    kind: ChangeKind::Deleted,
                    added_lines: Some(0),
                    removed_lines: Some(1),
                },
                DiffEntry {
                    path: path("new\nname.txt"),
                    old_path: Some(path("old.txt")),
                    kind: ChangeKind::Renamed,
                    added_lines: Some(0),
                    removed_lines: Some(0),
                },
            ]
        );
        let content = advancing
            .diff(
                &DiffRequest {
                    worktree: root.into(),
                    basis: DiffBasis::MergeBaseToHead {
                        base_ref,
                        head: comparison.head,
                        merge_base: comparison.merge_base,
                    },
                    path: path("new\nname.txt"),
                    old_path: Some(path("old.txt")),
                },
                &cancellation,
            )
            .unwrap();
        let DiffContent::Comparison { old, new, .. } = content else {
            panic!("committed range must be a comparison");
        };
        assert_eq!(old.text(), Some("rename contents\n"));
        assert_eq!(new.text(), Some("rename contents\n"));

        // A base offered by the loaded snapshot can disappear before the
        // selected comparison runs. Its full spelling must not select a tag.
        let mut unexpected_comparisons = Vec::new();
        for reference in ["refs/heads/selected", "refs/remotes/origin/selected"] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            git(root, &["init", "-b", "main"]);
            if reference.starts_with("refs/remotes/") {
                git(root, &["remote", "add", "origin", root.to_str().unwrap()]);
            }
            fs::write(root.join("tracked.txt"), b"selected base\n").unwrap();
            git(root, &["add", "tracked.txt"]);
            git(root, &["commit", "-m", "selected base"]);
            let comparison_service = service();
            let base = comparison_service
                .resolve_head(root, &cancellation)
                .unwrap()
                .unwrap();
            git(root, &["update-ref", reference, base.as_str()]);
            fs::write(root.join("tracked.txt"), b"head change\n").unwrap();
            git(root, &["add", "tracked.txt"]);
            git(root, &["commit", "-m", "head change"]);
            let head = comparison_service
                .resolve_head(root, &cancellation)
                .unwrap()
                .unwrap();
            assert_ne!(head, base);
            let snapshot = comparison_service.snapshot(root, &cancellation).unwrap();
            let selected = snapshot
                .local_refs
                .iter()
                .map(|record| &record.name)
                .chain(snapshot.remote_refs.iter().map(|record| &record.name))
                .find(|name| name.as_str() == reference)
                .cloned()
                .expect("the real snapshot offers this branch comparison base");
            let original = comparison_service
                .branch_comparison(root, &selected, &cancellation)
                .unwrap();
            assert_eq!(original.base_oid, base);
            assert_eq!(original.merge_base, base);
            assert!(!original.entries.is_empty());

            // The decoy is HEAD, so falling back to it would silently erase
            // the branch's changes from the comparison instead of failing.
            let decoy = format!("refs/tags/{reference}");
            git(root, &["update-ref", &decoy, head.as_str()]);
            git(root, &["update-ref", "-d", reference]);
            let result = comparison_service.branch_comparison(root, &selected, &cancellation);
            if !matches!(
                &result,
                Err(RepositoryError::InvalidOutput {
                    field: "base_ref",
                    ..
                })
            ) {
                unexpected_comparisons.push((reference, result));
            }
            assert_eq!(
                String::from_utf8(git_output(
                    root,
                    &["show-ref", "--verify", "--hash", "--", &decoy]
                ))
                .unwrap()
                .trim(),
                head.as_str()
            );
            assert_eq!(
                comparison_service
                    .resolve_head(root, &cancellation)
                    .unwrap(),
                Some(head)
            );
            assert_eq!(
                fs::read(root.join("tracked.txt")).unwrap(),
                b"head change\n"
            );
        }
        assert!(
            unexpected_comparisons.is_empty(),
            "an absent selected ref must not produce a tag-based comparison: {unexpected_comparisons:?}"
        );
    }

    #[test]
    fn explicit_local_worktree_base_never_falls_back_to_a_tag_or_remote() {
        let Some(_git_fixture) = isolated_git_test(concat!(
            module_path!(),
            "::explicit_local_worktree_base_never_falls_back_to_a_tag_or_remote"
        )) else {
            return;
        };

        let mut unexpected_fallbacks = Vec::new();
        for decoy in ["tag", "remote"] {
            let directory = retained_managed_fixture_directory();
            let root = directory.path();
            git(root, &["init", "-b", "main"]);
            git(root, &["commit", "--allow-empty", "-m", "initial"]);
            let head = String::from_utf8(git_output(root, &["rev-parse", "HEAD"]))
                .unwrap()
                .trim()
                .to_owned();
            git(root, &["update-ref", "refs/heads/existing", "HEAD"]);
            git(root, &["update-ref", "refs/tags/release", "HEAD"]);

            if decoy == "tag" {
                git(
                    root,
                    &["update-ref", "refs/tags/refs/heads/missing", "HEAD"],
                );
            } else {
                let unavailable = root.join("unavailable-local-remote.git");
                git(
                    root,
                    &["remote", "add", "refs", unavailable.to_str().unwrap()],
                );
                git(
                    root,
                    &["update-ref", "refs/remotes/refs/heads/missing", "HEAD"],
                );
            }

            let service = service();
            let cancellation = CancellationToken::new();
            let input = |base: &str| WorktreeInput {
                repository: root.into(),
                input: "new-from-base".into(),
                base: base.into(),
                managed_directory: ".worktrees/".into(),
                destination: String::new(),
                operation_id: OperationId::new(),
            };
            let resolve =
                |base: &str| service.resolve_worktree_request(&input(base), &cancellation);

            let local = resolve("refs/heads/existing").unwrap();
            assert_eq!(
                local.base,
                BaseRevision::LocalBranch(ValidatedBranchName::parse("existing").unwrap()),
                "an existing explicitly qualified local branch remains local"
            );
            assert!(!local.track);
            assert_eq!(
                resolve("release").unwrap().base,
                BaseRevision::object_id(head.clone()).unwrap(),
                "unqualified tag bases retain their existing meaning"
            );
            if decoy == "tag" {
                assert_eq!(
                    resolve("refs/tags/refs/heads/missing").unwrap().base,
                    BaseRevision::object_id(head.clone()).unwrap(),
                    "the decoy tag remains available through its own explicit namespace"
                );
            } else {
                for base in ["heads/missing", "refs/remotes/refs/heads/missing"] {
                    let request = resolve(base).unwrap();
                    assert_eq!(
                        request.base,
                        BaseRevision::remote_ref("refs/remotes/refs/heads/missing").unwrap(),
                        "cached remote base {base} retains its existing meaning"
                    );
                    assert!(!request.track, "a base override creates local history");
                }
            }

            // Neither a tag with this spelling nor a cached branch on the remote
            // named `refs` can satisfy a request for this absent local branch.
            let result = resolve("refs/heads/missing");
            if !matches!(
                &result,
                Err(RepositoryError::Validation(ValidationError::InvalidBase(_)))
            ) {
                unexpected_fallbacks.push((decoy, result));
            }
            assert!(
                !root.join(".worktrees").exists(),
                "resolving a base must not create the worktree destination"
            );
        }
        assert!(
            unexpected_fallbacks.is_empty(),
            "an explicitly qualified missing local branch must fail instead of selecting a decoy: {unexpected_fallbacks:?}"
        );
    }

    #[test]
    fn worktree_base_uses_the_longest_configured_remote_prefix() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "-b", "main"]);
        git(
            root,
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-m",
                "initial",
            ],
        );
        // Git 2.56 refuses `remote add` for a name nested under an existing
        // remote, but clones configured earlier, or by hand, still carry
        // both; configure them directly as such a clone would.
        for name in ["team", "team/nested"] {
            let unavailable = root.join(format!("missing-{}.git", name.replace('/', "-")));
            git(
                root,
                &[
                    "config",
                    &format!("remote.{name}.url"),
                    unavailable.to_str().unwrap(),
                ],
            );
            git(
                root,
                &[
                    "config",
                    &format!("remote.{name}.fetch"),
                    &format!("+refs/heads/*:refs/remotes/{name}/*"),
                ],
            );
        }
        // No fetch or symbolic remote HEAD: the configured remote names
        // must disambiguate this shared remote-tracking namespace.
        git(
            root,
            &["update-ref", "refs/remotes/team/nested/topic", "HEAD"],
        );
        let service = service();
        let cancellation = CancellationToken::new();
        let input = |base: &str| WorktreeInput {
            repository: root.into(),
            input: "from-cached-topic".into(),
            base: base.into(),
            managed_directory: ".worktrees/".into(),
            destination: String::new(),
            operation_id: OperationId::new(),
        };
        let result = service.resolve_worktree_request(&input("nested/topic"), &cancellation);
        assert!(
            matches!(
                &result,
                Err(RepositoryError::Validation(ValidationError::InvalidBase(_)))
            ),
            "topic on team/nested must not masquerade as nested/topic on team: {result:?}"
        );
        let expected = BaseRevision::remote_ref("refs/remotes/team/nested/topic").unwrap();
        for base in ["topic", "team/nested/topic"] {
            let request = service
                .resolve_worktree_request(&input(base), &cancellation)
                .unwrap();
            assert_eq!(request.base, expected, "base {base}");
            assert!(!request.track, "a base override creates local history");
        }
    }

    #[test]
    fn persisted_common_directory_preserves_identity_and_main_worktree() {
        let directory = tempfile::tempdir().unwrap();
        git(directory.path(), &["init", "-b", "main", "checkout"]);
        let root = directory.path().join("checkout").canonicalize().unwrap();
        let nested = root.join("nested");
        fs::create_dir(&nested).unwrap();
        let service = service();
        let cancellation = CancellationToken::new();
        let initial = service.discover(&nested, &cancellation).unwrap();
        let reopened = service
            .discover(&initial.common_dir, &cancellation)
            .unwrap();
        assert_eq!(initial.worktree_root.as_deref(), Some(root.as_path()));
        assert_eq!(reopened.worktree_root, initial.worktree_root);
        assert_eq!(reopened.id, initial.id);
        assert_eq!(reopened.common_dir, initial.common_dir);
        assert!(!reopened.is_bare);

        git(&root, &["commit", "--allow-empty", "-m", "initial"]);
        git(&root, &["worktree", "add", "-b", "linked", "../linked"]);
        let linked = directory.path().join("linked").canonicalize().unwrap();
        let linked_info = service.discover(&linked, &cancellation).unwrap();
        let linked_reopened = service
            .discover(&linked_info.git_dir, &cancellation)
            .unwrap();
        assert_eq!(
            linked_reopened.worktree_root.as_deref(),
            Some(linked.as_path())
        );
        assert_eq!(linked_reopened.id, initial.id);
        assert_eq!(linked_reopened.common_dir, initial.common_dir);
        let project_reopened = service
            .discover(&linked_info.common_dir, &cancellation)
            .unwrap();
        assert_eq!(
            project_reopened.worktree_root.as_deref(),
            Some(root.as_path())
        );
        assert_eq!(project_reopened.id, initial.id);
    }

    #[test]
    fn custom_git_directory_resolves_configured_worktree_not_metadata() {
        let directory = tempfile::tempdir().unwrap();
        git(
            directory.path(),
            &[
                "init",
                "-b",
                "main",
                "--separate-git-dir",
                "metadata",
                "checkout",
            ],
        );
        let root = directory.path().join("checkout").canonicalize().unwrap();
        let metadata = directory.path().join("metadata").canonicalize().unwrap();
        git(&root, &["config", "core.worktree", "../checkout"]);
        let service = service();
        let cancellation = CancellationToken::new();
        let initial = service.discover(&root, &cancellation).unwrap();
        let reopened = service
            .discover(&initial.common_dir, &cancellation)
            .unwrap();
        assert_eq!(reopened.common_dir, metadata);
        assert_eq!(reopened.worktree_root.as_deref(), Some(root.as_path()));
        assert_eq!(reopened.id, initial.id);
        assert!(!reopened.is_bare);
    }

    #[test]
    fn separate_git_directory_without_worktree_backlink_is_not_a_root() {
        let directory = tempfile::tempdir().unwrap();
        git(
            directory.path(),
            &[
                "init",
                "-b",
                "main",
                "--separate-git-dir",
                "metadata",
                "checkout",
            ],
        );
        let root = directory.path().join("checkout").canonicalize().unwrap();
        let metadata = directory.path().join("metadata").canonicalize().unwrap();
        let service = service();
        let cancellation = CancellationToken::new();
        assert_eq!(
            service
                .discover(&root, &cancellation)
                .unwrap()
                .worktree_root,
            Some(root),
        );
        let error = service.discover(&metadata, &cancellation).unwrap_err();
        assert!(
            matches!(&error, RepositoryError::NoWorkTree { git_dir } if git_dir == &metadata),
            "{error:?}"
        );
    }

    /// What a person is told to replace is the commit the numbers count to.
    #[test]
    fn a_fetch_during_a_read_is_in_the_count_of_a_replaced_upstream() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "-b", "topic"]);
        git(root, &["commit", "--allow-empty", "-m", "base"]);
        git(root, &["commit", "--allow-empty", "-m", "pushed"]);
        git(root, &["remote", "add", "origin", "elsewhere"]);
        git(root, &["update-ref", "refs/remotes/origin/topic", "HEAD"]);
        git(root, &["branch", "--set-upstream-to", "origin/topic"]);
        git(
            root,
            &["commit", "--amend", "--allow-empty", "-m", "amended"],
        );
        let cancel = CancellationToken::new();
        let listing = || {
            service()
                .snapshot_listing(root, SnapshotOptions::default(), &cancel)
                .unwrap()
        };
        let before = listing();
        git(root, &["checkout", "--detach", "origin/topic"]);
        git(root, &["commit", "--allow-empty", "-m", "theirs"]);
        git(root, &["update-ref", "refs/remotes/origin/topic", "HEAD"]);
        git(root, &["checkout", "topic"]);
        let torn = SnapshotListing {
            status: before.status,
            ..listing()
        };
        let snapshot = service().complete_snapshot(root, torn, &cancel).unwrap();
        assert_eq!(snapshot.upstream_replaced, 1);
        assert!(
            matches!(
                snapshot.status.tracking,
                TrackingState::Compared {
                    ahead: 1,
                    behind: 2,
                    ..
                }
            ),
            "{:?}",
            snapshot.status.tracking
        );
    }

    /// Only what still has to be brought over is named, so that one arriving
    /// after another was isn't lost behind a count.
    #[test]
    fn a_replaced_upstreams_other_commits_are_named_until_the_branch_has_copies() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let commit = |file: &str, text: &str| {
            fs::write(root.join(file), text).unwrap();
            git(root, &["add", file]);
            git(root, &["commit", "-m", file]);
        };
        let tip = || {
            let oid = git_output(root, &["rev-parse", "HEAD"]);
            Oid::parse(String::from_utf8(oid).unwrap().trim()).unwrap()
        };
        let read = || {
            let snapshot = service().snapshot(root, &CancellationToken::new()).unwrap();
            assert_eq!(snapshot.upstream_replaced, 1);
            snapshot
                .upstream_others
                .map(|others| (others.missing, others.noted))
        };
        let pushed = || git(root, &["update-ref", "refs/remotes/origin/topic", "HEAD"]);
        git(root, &["init", "-b", "main"]);
        commit("base", "base\n");
        git(root, &["checkout", "-b", "topic"]);
        commit("ours", "one\n");
        git(root, &["remote", "add", "origin", "elsewhere"]);
        pushed();
        git(root, &["branch", "--set-upstream-to", "origin/topic"]);
        fs::write(root.join("ours"), "two\n").unwrap();
        git(root, &["commit", "--amend", "-am", "amended"]);
        assert_eq!(read(), None, "there is nothing else there");

        git(root, &["checkout", "--detach", "origin/topic"]);
        commit("first", "first\n");
        let first = tip();
        pushed();
        git(root, &["checkout", "topic"]);
        assert_eq!(read(), Some((vec![first.clone()], false)));
        git(root, &["cherry-pick", "-x", first.as_str()]);
        assert_eq!(read(), Some((Vec::new(), false)), "it is an exact copy");

        git(root, &["checkout", "--detach", "origin/topic"]);
        commit("second", "second\n");
        let second = tip();
        pushed();
        git(root, &["checkout", "topic"]);
        assert_eq!(read(), Some((vec![second], false)));

        git(root, &["checkout", "-b", "side", "main"]);
        commit("side", "side\n");
        git(root, &["checkout", "--detach", "origin/topic"]);
        git(root, &["merge", "--no-ff", "-m", "merge", "side"]);
        pushed();
        git(root, &["checkout", "topic"]);
        assert_eq!(read(), None, "a merge isn't picked like the others");
    }

    /// Git's comparison takes the first two for copies of each other. A commit
    /// that is only like one here would be deleted by the push.
    #[test]
    fn a_commit_that_differs_in_white_space_is_no_copy_and_a_noted_one_is() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let commit = |file: &str, text: &str| {
            fs::write(root.join(file), text).unwrap();
            git(root, &["add", file]);
            git(root, &["commit", "-m", file]);
            let oid = git_output(root, &["rev-parse", "HEAD"]);
            Oid::parse(String::from_utf8(oid).unwrap().trim()).unwrap()
        };
        let read = || {
            let snapshot = service().snapshot(root, &CancellationToken::new()).unwrap();
            assert_eq!(snapshot.upstream_replaced, 1);
            snapshot
                .upstream_others
                .map(|others| (others.missing, others.noted))
        };
        git(root, &["init", "-b", "topic"]);
        commit("base", "base\n");
        commit("ours", "one\n");
        git(root, &["remote", "add", "origin", "elsewhere"]);
        git(root, &["checkout", "--detach"]);
        let indented = commit("block", "if x:\n    y\n");
        let conflicting = commit("both", "theirs\n");
        git(root, &["update-ref", "refs/remotes/origin/topic", "HEAD"]);
        git(root, &["checkout", "topic"]);
        git(root, &["branch", "--set-upstream-to", "origin/topic"]);
        fs::write(root.join("ours"), "two\n").unwrap();
        git(root, &["commit", "--amend", "-am", "amended"]);
        commit("block", "if x:\n  y\n");
        let neither = Some((vec![indented.clone(), conflicting.clone()], false));
        assert_eq!(read(), neither);

        // A conflict resolved to nothing, and a note beside unrelated work.
        let note = format!("(cherry picked from commit {conflicting})");
        git(
            root,
            &["commit", "--allow-empty", "-m", "both", "-m", &note],
        );
        assert_eq!(read(), neither);
        fs::write(root.join("unrelated"), "unrelated\n").unwrap();
        git(root, &["add", "unrelated"]);
        git(root, &["commit", "-m", "both", "-m", &note]);
        assert_eq!(read(), neither);

        // As a conflict leaves it: other changes, and the note of `-x`.
        fs::write(root.join("both"), "both\n").unwrap();
        git(root, &["add", "both"]);
        git(root, &["commit", "-m", "both", "-m", &note]);
        assert_eq!(read(), Some((vec![indented], true)));
    }

    #[test]
    fn a_checkout_during_a_read_pairs_no_branch_with_anothers_upstream() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "-b", "topic"]);
        git(root, &["commit", "--allow-empty", "-m", "base"]);
        git(root, &["branch", "other"]);
        git(root, &["commit", "--allow-empty", "-m", "pushed"]);
        git(root, &["remote", "add", "origin", "elsewhere"]);
        for branch in ["topic", "other"] {
            let remote = format!("refs/remotes/origin/{branch}");
            git(root, &["update-ref", &remote, "HEAD"]);
            let upstream = format!("origin/{branch}");
            git(root, &["branch", "--set-upstream-to", &upstream, branch]);
        }
        git(
            root,
            &["commit", "--amend", "--allow-empty", "-m", "amended"],
        );
        let cancel = CancellationToken::new();
        let listing = || {
            service()
                .snapshot_listing(root, SnapshotOptions::default(), &cancel)
                .unwrap()
        };
        let before = listing();
        let tracking = before.status.tracking.clone();
        let read = |listing| service().complete_snapshot(root, listing, &cancel).unwrap();
        assert_eq!(read(listing()).upstream_replaced, 1);
        git(root, &["checkout", "other"]);
        let snapshot = read(SnapshotListing {
            status: before.status,
            ..listing()
        });
        assert_eq!(snapshot.upstream_replaced, 0);
        assert_eq!(snapshot.status.tracking, tracking);
    }

    #[test]
    fn bare_repository_preserves_identity_without_a_worktree() {
        let directory = tempfile::tempdir().unwrap();
        git(
            directory.path(),
            &["init", "--bare", "-b", "main", "bare.git"],
        );
        let root = directory.path().join("bare.git").canonicalize().unwrap();
        let service = service();
        let cancellation = CancellationToken::new();
        let initial = service.discover(&root, &cancellation).unwrap();
        let reopened = service
            .discover(&initial.common_dir, &cancellation)
            .unwrap();
        assert!(reopened.is_bare);
        assert_eq!(reopened.worktree_root, None);
        assert_eq!(reopened.common_dir, root);
        assert_eq!(reopened.id, initial.id);
    }
}

#[test]
fn validates_branch_names_without_normalizing_them() {
    assert_eq!(
        ValidatedBranchName::parse("feature/safe").unwrap().as_str(),
        "feature/safe"
    );
    let encoded = r#""feature/safe""#;
    let branch = serde_json::from_str::<ValidatedBranchName>(encoded).unwrap();
    assert_eq!(serde_json::to_string(&branch).unwrap(), encoded);

    for invalid in [
        "-force",
        "bad name",
        "a..b",
        "a.lock",
        "a@{b",
        "a//b",
        ".hidden",
        "feature/.hidden",
    ] {
        assert!(ValidatedBranchName::parse(invalid).is_err(), "{invalid}");
        let encoded = serde_json::to_string(invalid).unwrap();
        assert!(
            serde_json::from_str::<ValidatedBranchName>(&encoded).is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn create_command_keeps_untrusted_values_in_single_arguments() {
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("feature; echo nope");
    let request = CreateWorktreeRequest {
        resolution_warnings: Vec::new(),
        replaces_missing: false,
        setup_intent: None,
        repository: PathBuf::from("/repo"),
        managed_root: root.path().into(),
        managed_ignore_root: None,
        destination: destination.clone(),
        branch: ValidatedBranchName::parse("feature/safe").unwrap(),
        base: BaseRevision::object_id("a".repeat(40)).unwrap(),
        track: false,
        operation_id: OperationId::from_uuid(Uuid::nil()),
    };
    let service = RepositoryService::new("git", Arc::new(FakeExecutor::default()));
    let plan = service.plan_worktree_creation(&request).unwrap();
    assert_eq!(
        plan.resolve_base.arguments.last().unwrap(),
        &OsString::from(format!("{}^{{commit}}", "a".repeat(40)))
    );
    let command = service
        .create_worktree_command(&request, &"a".repeat(40))
        .unwrap();
    assert!(command.arguments.contains(&destination.into_os_string()));
    assert!(
        !command
            .arguments
            .iter()
            .any(|argument| argument == OsStr::new("sh"))
    );
}

#[test]
fn tracking_is_configured_after_creation_from_the_validated_ref() {
    let root = tempfile::tempdir().unwrap();
    let request = CreateWorktreeRequest {
        resolution_warnings: Vec::new(),
        replaces_missing: false,
        setup_intent: None,
        repository: PathBuf::from("/repo"),
        managed_root: root.path().into(),
        managed_ignore_root: None,
        destination: root.path().join("feature"),
        branch: ValidatedBranchName::parse("feature").unwrap(),
        base: BaseRevision::remote_ref("refs/remotes/origin/main").unwrap(),
        track: true,
        operation_id: OperationId::from_uuid(Uuid::nil()),
    };
    let service = RepositoryService::new("git", Arc::new(FakeExecutor::default()));
    let create = service
        .create_worktree_command(&request, &"a".repeat(40))
        .unwrap();
    assert!(create.arguments.contains(&OsString::from("--no-track")));

    let tracking = service.set_upstream_command(&request).unwrap();
    assert!(tracking.arguments.contains(&OsString::from(
        "--set-upstream-to=refs/remotes/origin/main"
    )));
    assert_eq!(tracking.arguments.last(), Some(&OsString::from("feature")));
}

fn status_headers() -> Vec<u8> {
    let mut input = b"# branch.oid ".to_vec();
    input.extend_from_slice(oid(1).as_str().as_bytes());
    input.extend_from_slice(b"\0# branch.head main\0");
    input
}

#[test]
fn repo_path_rejects_traversal_absolute_and_empty_paths() {
    assert!(matches!(RepoPath::parse(""), Err(RepoPathError::Empty)));
    assert!(matches!(
        RepoPath::parse("/etc/passwd"),
        Err(RepoPathError::NotRelative { .. })
    ));
    assert!(matches!(
        RepoPath::parse("../outside"),
        Err(RepoPathError::InvalidComponent { .. })
    ));
    assert!(matches!(
        RepoPath::parse("src/../../etc"),
        Err(RepoPathError::InvalidComponent { .. })
    ));
    assert!(matches!(
        RepoPath::parse("./here"),
        Err(RepoPathError::InvalidComponent { .. })
    ));
    assert!(matches!(
        RepoPath::parse("src//main.rs"),
        Err(RepoPathError::EmptyComponent { .. })
    ));
    // Git names a directory with one trailing separator, which is
    // canonicalized rather than refused; a second one is still an empty
    // component.
    assert_eq!(RepoPath::parse("src/").unwrap(), path("src"));
    assert!(matches!(
        RepoPath::parse("src//"),
        Err(RepoPathError::EmptyComponent { .. })
    ));
    assert!(matches!(RepoPath::parse("/"), Err(RepoPathError::Empty)));
    assert!(matches!(
        RepoPath::from_bytes(b"src/\0main.rs"),
        Err(RepoPathError::InteriorNul)
    ));

    let valid = path("src/deep/main.rs");
    assert_eq!(valid.extension().as_deref(), Some("rs"));
    assert_eq!(valid.file_name(), "main.rs");
    assert_eq!(valid.parent(), Some(path("src/deep")));
    assert_eq!(path("main.rs").parent(), None);
    assert_eq!(
        valid.resolve(Path::new("/work/tree")),
        PathBuf::from("/work/tree/src/deep/main.rs")
    );
    // A name that looks like pathspec magic is an ordinary path here; only
    // `--literal-pathspecs` keeps Git from reinterpreting it.
    assert_eq!(path(":(top)odd").display(), ":(top)odd");
}

#[cfg(unix)]
#[test]
fn repo_path_round_trips_non_utf8_bytes_through_serde() {
    let raw = b"src/\xffbroken.rs";
    let path = RepoPath::from_bytes(raw).unwrap();
    assert_eq!(path.as_bytes(), raw);
    // Lossy display must not be what is stored.
    assert_ne!(path.display().as_bytes(), raw);

    let encoded = serde_json::to_string(&path).unwrap();
    let decoded: RepoPath = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded.as_bytes(), raw);
    assert!(
        serde_json::from_str::<RepoPath>("[47, 101, 116, 99]").is_err(),
        "deserialization must re-validate the path"
    );
}

#[test]
fn oid_requires_lowercase_hex_and_rejects_the_null_id() {
    assert!(Oid::parse("a".repeat(40)).is_ok());
    assert!(Oid::parse("a".repeat(64)).is_ok());
    assert!(Oid::parse("A".repeat(40)).is_err());
    assert!(Oid::parse("a".repeat(39)).is_err());
    assert!(Oid::parse("z".repeat(40)).is_err());
    assert!(Oid::parse(ZERO_SHA1).is_ok());
    assert!(matches!(Oid::parse_object(ZERO_SHA1), Err(OidError::Null)));
}

#[test]
fn status_command_lists_every_untracked_file() {
    let service = fake_service(Vec::new());
    let command = service.status_command(Path::new("/repo"));
    assert!(
        command
            .arguments
            .contains(&OsString::from("--untracked-files=all"))
    );
    assert!(
        !command
            .arguments
            .contains(&OsString::from("--untracked-files=normal"))
    );
}

#[test]
fn status_reports_simultaneous_staged_and_unstaged_work_as_two_entries() {
    let mut input = status_headers();
    input.extend_from_slice(
        b"1 MM N... 100644 100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 src/main.rs\0",
    );
    let status = parse_status(&input).unwrap();

    assert_eq!(status.entries.len(), 2);
    assert_eq!(status.entries[0].area, ChangeArea::Staged);
    assert_eq!(status.entries[0].kind, ChangeKind::Modified);
    assert_eq!(status.entries[1].area, ChangeArea::Unstaged);
    assert_eq!(status.entries[1].kind, ChangeKind::Modified);
    assert_eq!(status.entries[0].path, path("src/main.rs"));
    assert_eq!(status.entries[0].path, status.entries[1].path);
    // The badge counts must not change because entries now exist.
    assert_eq!(status.dirty.staged, 1);
    assert_eq!(status.dirty.unstaged, 1);
    assert_eq!(status.area(ChangeArea::Staged).count(), 1);
}

#[test]
fn status_keeps_the_rename_source_on_the_renaming_half_only() {
    let mut input = status_headers();
    input.extend_from_slice(
        b"2 RM N... 100644 100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 R100 new name.txt\0old name.txt\0",
    );
    let status = parse_status(&input).unwrap();

    assert_eq!(status.entries.len(), 2);
    assert_eq!(status.entries[0].kind, ChangeKind::Renamed);
    assert_eq!(status.entries[0].old_path, Some(path("old name.txt")));
    assert_eq!(status.entries[0].path, path("new name.txt"));
    // The worktree half is a modification of the destination, so the source
    // is not part of it.
    assert_eq!(status.entries[1].kind, ChangeKind::Modified);
    assert_eq!(status.entries[1].old_path, None);
}

#[test]
fn status_maps_every_unmerged_code_to_its_conflict_kind() {
    let expected = [
        (&b"DD"[..], ConflictKind::BothDeleted),
        (b"AU", ConflictKind::AddedByUs),
        (b"UD", ConflictKind::DeletedByThem),
        (b"UA", ConflictKind::AddedByThem),
        (b"DU", ConflictKind::DeletedByUs),
        (b"AA", ConflictKind::BothAdded),
        (b"UU", ConflictKind::BothModified),
    ];
    let mut input = status_headers();
    for (code, _) in expected {
        input.extend_from_slice(b"u ");
        input.extend_from_slice(code);
        input.extend_from_slice(b" N... 100644 100644 100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 3333333333333333333333333333333333333333 conflict/");
        input.extend_from_slice(code);
        input.push(0);
    }
    let status = parse_status(&input).unwrap();

    assert_eq!(status.entries.len(), expected.len());
    assert_eq!(status.dirty.conflicted, expected.len() as u32);
    for (entry, (code, kind)) in status.entries.iter().zip(expected) {
        assert_eq!(entry.area, ChangeArea::Conflict, "{:?}", entry.path);
        assert_eq!(entry.kind, ChangeKind::Unmerged);
        assert_eq!(entry.conflict, Some(kind), "{code:?}");
        assert_eq!(entry.added_lines, None);
    }

    let mut invalid = status_headers();
    invalid.extend_from_slice(b"u XY N... 100644 100644 100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 3333333333333333333333333333333333333333 odd\0");
    assert!(parse_status(&invalid).is_err());
}

#[test]
fn status_marks_submodule_entries_and_untracked_files() {
    let mut input = status_headers();
    input.extend_from_slice(
        b"1 .M SC.. 160000 160000 160000 1111111111111111111111111111111111111111 1111111111111111111111111111111111111111 vendor/dep\0",
    );
    input.extend_from_slice(b"? build/output.log\0");
    let status = parse_status(&input).unwrap();

    assert!(status.entries[0].submodule);
    assert_eq!(status.dirty.submodule, 1);
    assert_eq!(status.entries[1].area, ChangeArea::Untracked);
    assert_eq!(status.entries[1].kind, ChangeKind::Untracked);
    assert!(!status.entries[1].submodule);
    assert_eq!(status.dirty.untracked, 1);
}

/// `--untracked-files=all` still reports an untracked nested repository as
/// a directory, because Git will not look inside another repository. That
/// must not fail the whole snapshot.
#[test]
fn a_nested_repository_is_reported_as_its_directory() {
    let mut input = status_headers();
    input.extend_from_slice(b"? subclone/\0");
    input.extend_from_slice(b"? plain/deep/file.txt\0");
    let status = parse_status(&input).unwrap();

    assert_eq!(status.entries[0].path, path("subclone"));
    assert_eq!(status.entries[0].area, ChangeArea::Untracked);
    assert_eq!(status.entries[1].path, path("plain/deep/file.txt"));

    // `ls-files -co` interleaves cached and other entries, so the list is
    // sorted for a stable file tree.
    let listed = parse_path_list(b"subclone/\0a.txt\0", "git ls-files").unwrap();
    assert_eq!(listed, vec![path("a.txt"), path("subclone")]);
}

#[cfg(unix)]
#[test]
fn status_preserves_newline_and_non_utf8_paths() {
    let mut input = status_headers();
    input.extend_from_slice(b"? two\nlines.txt\0");
    input.extend_from_slice(b"? broken-\xff.txt\0");
    input.extend_from_slice(
        b"1 A. N... 000000 100644 100644 0000000000000000000000000000000000000000 2222222222222222222222222222222222222222 odd \xfe name\0",
    );
    let status = parse_status(&input).unwrap();

    assert_eq!(status.entries[0].path.as_bytes(), b"two\nlines.txt");
    assert_eq!(status.entries[1].path.as_bytes(), b"broken-\xff.txt");
    assert_eq!(status.entries[2].path.as_bytes(), b"odd \xfe name");
}

#[test]
fn status_reports_an_unborn_head_with_its_branch() {
    let input = b"# branch.oid (initial)\0# branch.head main\0? first.txt\0";
    let status = parse_status(input).unwrap();

    assert_eq!(
        status.head,
        HeadState::Unborn {
            branch: Some("main".into())
        }
    );
    assert_eq!(status.branch(), Some("main"));
    assert_eq!(status.entries.len(), 1);
}

#[test]
fn numstat_merging_fills_text_counts_and_leaves_binary_counts_unset() {
    let mut input = status_headers();
    input.extend_from_slice(
        b"1 M. N... 100644 100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 src/main.rs\0",
    );
    input.extend_from_slice(
        b"1 A. N... 000000 100644 100644 0000000000000000000000000000000000000000 2222222222222222222222222222222222222222 art/logo.png\0",
    );
    input.extend_from_slice(
        b"2 R. N... 100644 100644 100644 1111111111111111111111111111111111111111 1111111111111111111111111111111111111111 R100 renamed.txt\0original.txt\0",
    );
    input.extend_from_slice(b"? untracked.txt\0");
    let mut status = parse_status(&input).unwrap();

    let records = parse_numstat(
        b"7\t2\tsrc/main.rs\0-\t-\tart/logo.png\x000\t0\t\0original.txt\0renamed.txt\0",
    )
    .unwrap();
    assert_eq!(records.len(), 3);
    assert_eq!(records[2].path, path("renamed.txt"));
    assert_eq!(records[2].old_path, Some(path("original.txt")));

    merge_numstat(&mut status.entries, ChangeArea::Staged, &records);
    let by_path = |name: &str| {
        status
            .entries
            .iter()
            .find(|entry| entry.path == path(name))
            .unwrap()
    };
    assert_eq!(by_path("src/main.rs").added_lines, Some(7));
    assert_eq!(by_path("src/main.rs").removed_lines, Some(2));
    // Binary files have no line counts, and a `-` must not become zero.
    assert_eq!(by_path("art/logo.png").added_lines, None);
    assert_eq!(by_path("renamed.txt").added_lines, Some(0));
    assert_eq!(by_path("untracked.txt").added_lines, None);
}

#[test]
fn numstat_rejects_a_truncated_rename_record() {
    assert!(matches!(
        parse_numstat(b"0\t0\t\0original.txt\0"),
        Err(GitParseError::Truncated { .. })
    ));
    assert!(parse_numstat(b"x\t1\tfile\0").is_err());
}

#[test]
fn name_status_keeps_rename_pairs_and_merges_counts() {
    let mut entries =
        parse_name_status(b"M\0src/main.rs\0R100\0old.txt\0new.txt\0A\0added.txt\0").unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[1].kind, ChangeKind::Renamed);
    assert_eq!(entries[1].old_path, Some(path("old.txt")));
    assert_eq!(entries[1].path, path("new.txt"));

    let records = parse_numstat(b"3\t1\tsrc/main.rs\0").unwrap();
    merge_diff_numstat(&mut entries, &records);
    assert_eq!(entries[0].added_lines, Some(3));
    assert_eq!(entries[0].removed_lines, Some(1));
    assert_eq!(entries[2].added_lines, None);
}

#[test]
fn history_parses_identities_offsets_and_bodies() {
    let mut input = Vec::new();
    input.extend_from_slice(oid(0x0a).as_str().as_bytes());
    input.push(0);
    input.extend_from_slice(oid(0x0b).as_str().as_bytes());
    input.push(b' ');
    input.extend_from_slice(oid(0x0c).as_str().as_bytes());
    input.extend_from_slice(
        b"\0Ada\0ada@example.invalid\x001700000000 +0230\0Grace\0grace@example.invalid\x001700000900 -0500\0merge branch\0body line\n\n\0",
    );
    let commits = parse_history(&input).unwrap();

    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0].oid, oid(0x0a));
    assert_eq!(commits[0].parents, vec![oid(0x0b), oid(0x0c)]);
    assert_eq!(commits[0].author.name, "Ada");
    assert_eq!(commits[0].author.timestamp, 1_700_000_000);
    assert_eq!(commits[0].author.offset_minutes, 150);
    assert_eq!(commits[0].committer.offset_minutes, -300);
    assert_eq!(commits[0].subject, "merge branch");
    assert_eq!(commits[0].body, "body line");
}

#[test]
fn history_rejects_malformed_records_instead_of_skipping_them() {
    // One field short of a record.
    let mut short = Vec::new();
    short.extend_from_slice(oid(1).as_str().as_bytes());
    short.extend_from_slice(b"\0\0Ada\0ada@example.invalid\x001700000000 +0000\0Ada\0ada@example.invalid\x001700000000 +0000\0subject\0");
    assert!(matches!(
        parse_history(&short),
        Err(GitParseError::Malformed { .. })
    ));

    let mut bad_oid = Vec::new();
    bad_oid.extend_from_slice(b"nothex\0\0Ada\0ada@example.invalid\x001700000000 +0000\0Ada\0ada@example.invalid\x001700000000 +0000\0subject\0\0");
    assert!(parse_history(&bad_oid).is_err());
    assert!(matches!(
        parse_history(b"missing terminator"),
        Err(GitParseError::Truncated { .. })
    ));
}

/// Git splits the offset field as `N / 100` hours plus `N % 100` minutes
/// with no range check, so these are the offsets it really reports for
/// commit objects imported from CVS and Subversion — and a rendered
/// timestamp has to agree with `git log` on them rather than merely
/// survive them. The commit objects themselves are pinned against real
/// Git in `crates/cagents-source-control/tests/source_control_contracts/repository_git_contract.rs`.
#[test]
fn a_commit_offset_is_read_exactly_as_git_reads_it() {
    assert_eq!(parse_timezone_offset("+0230"), Some(150));
    assert_eq!(parse_timezone_offset("-0500"), Some(-300));
    // Minutes are not capped at 60: `+0060` displays an hour east of UTC.
    assert_eq!(parse_timezone_offset("+0060"), Some(60));
    // Five digits, which the old four-digit length check rejected.
    assert_eq!(parse_timezone_offset("+51800"), Some(518 * 60));
    assert_eq!(parse_timezone_offset("+9999"), Some(99 * 60 + 99));
    assert_eq!(parse_timezone_offset(""), None);
    assert_eq!(parse_timezone_offset("0230"), None);
    assert_eq!(parse_timezone_offset("+garbage"), None);
    assert_eq!(parse_timezone_offset("+99999999999999"), None);
}

/// A date this cannot read costs its own commit its timestamp and nothing
/// else. The whole 200-commit page used to be discarded instead.
#[test]
fn one_unreadable_commit_date_does_not_discard_the_page() {
    let mut input = Vec::new();
    for date in [&b"1700000000 0230"[..], b"", b"1700000000 +0060"] {
        input.extend_from_slice(oid(1).as_str().as_bytes());
        input.extend_from_slice(b"\0\0Ada\0ada@example.invalid\0");
        input.extend_from_slice(date);
        input.extend_from_slice(b"\0Ada\0ada@example.invalid\x001700000000 +0000\0subject\0\0");
    }
    let commits = parse_history(&input).unwrap();

    assert_eq!(commits.len(), 3);
    // An offset with no sign, then no date at all: both degrade to the
    // epoch in UTC without taking the record with them.
    assert_eq!(commits[0].author.timestamp, 1_700_000_000);
    assert_eq!(commits[0].author.offset_minutes, 0);
    assert_eq!(commits[1].author.timestamp, 0);
    assert_eq!(commits[1].author.offset_minutes, 0);
    assert_eq!(commits[2].author.offset_minutes, 60);
    // The committer half of every record was readable and is unaffected.
    assert!(
        commits
            .iter()
            .all(|commit| commit.committer.timestamp == 1_700_000_000)
    );
}

#[test]
fn refs_and_remotes_retain_full_names() {
    let mut input = Vec::new();
    input.extend_from_slice(b"refs/heads/main\0");
    input.extend_from_slice(oid(1).as_str().as_bytes());
    input.extend_from_slice(b"\0\0refs/remotes/origin/main\0*\n");
    input.extend_from_slice(b"refs/remotes/origin/main\0");
    input.extend_from_slice(oid(1).as_str().as_bytes());
    input.extend_from_slice(b"\0\0\0 \n");
    input.extend_from_slice(b"refs/remotes/origin/HEAD\0");
    input.extend_from_slice(oid(1).as_str().as_bytes());
    input.extend_from_slice(b"\0refs/remotes/origin/main\0\0 \n");
    let refs = parse_refs(&input).unwrap();

    assert_eq!(refs.local.len(), 1);
    assert_eq!(refs.local[0].name.as_str(), "refs/heads/main");
    assert_eq!(refs.local[0].name.short_name(), "main");
    assert!(refs.local[0].head);
    assert_eq!(
        refs.local[0]
            .upstream
            .as_ref()
            .map(ValidatedRefName::as_str),
        Some("refs/remotes/origin/main")
    );
    // `refs/remotes/origin/HEAD` is a symbolic ref, so it is the remote's
    // default-branch pointer and not a branch named `HEAD`.
    assert_eq!(refs.remote.len(), 1);
    assert_eq!(refs.remote[0].remote, "origin");
    assert_eq!(refs.remote[0].branch, "main");
    assert_eq!(refs.remote_heads.len(), 1);
    assert_eq!(refs.remote_heads[0].remote, "origin");
    assert_eq!(
        refs.remote_heads[0].target.as_str(),
        "refs/remotes/origin/main"
    );

    let remotes = parse_remote_config(
        b"remote.origin.url\nssh://git@example.invalid/repo.git\0remote.origin.fetch\n+refs/heads/*\0remote.with.dots.pushurl\nhttps://example.invalid/other.git\0remote.origin.gh-resolved\nbase\0remote.stray.gh-resolved\nbase\0includeif.gitdir:/x\xff/.path\nother\0",
    )
    .unwrap();
    assert_eq!(remotes.len(), 2);
    assert_eq!(remotes[0].gh_resolved.as_deref(), Some("base"));
    assert_eq!(remotes[1].gh_resolved, None);
    assert_eq!(remotes[0].name, "origin");
    assert_eq!(
        remotes[0].fetch_url.as_deref(),
        Some("ssh://git@example.invalid/repo.git")
    );
    assert_eq!(remotes[0].push_url, None);
    assert_eq!(remotes[1].name, "with.dots");
    assert_eq!(
        remotes[1].push_url.as_deref(),
        Some("https://example.invalid/other.git")
    );
}

/// A ref nobody asked about is not evidence that Git's answer to the
/// question that *was* asked is untrustworthy. Each of these used to
/// return `Malformed` and take the entire snapshot — every changed path,
/// every count — with it.
#[test]
fn an_unclassifiable_ref_is_skipped_rather_than_fatal() {
    let mut input = Vec::new();
    // Legal, and some tools create it: a ref directly under refs/remotes/
    // with no branch component.
    input.extend_from_slice(b"refs/remotes/weird\0");
    input.extend_from_slice(oid(1).as_str().as_bytes());
    input.extend_from_slice(b"\0\0\0 \n");
    // A branch name Git accepts and no encoding decodes.
    input.extend_from_slice(b"refs/heads/b\xffad\0");
    input.extend_from_slice(oid(2).as_str().as_bytes());
    input.extend_from_slice(b"\0\0\0 \n");
    // A tag, which this format never asks for but a caller could.
    input.extend_from_slice(b"refs/tags/v1\0");
    input.extend_from_slice(oid(3).as_str().as_bytes());
    input.extend_from_slice(b"\0\0\0 \n");
    // A symbolic remote ref that is not a HEAD pointer.
    input.extend_from_slice(b"refs/remotes/origin/alias\0");
    input.extend_from_slice(oid(4).as_str().as_bytes());
    input.extend_from_slice(b"\0refs/remotes/origin/main\0\0 \n");
    input.extend_from_slice(b"refs/heads/main\0");
    input.extend_from_slice(oid(5).as_str().as_bytes());
    input.extend_from_slice(b"\0\0\0*\n");
    let refs = parse_refs(&input).unwrap();

    assert_eq!(refs.local.len(), 1);
    assert_eq!(refs.local[0].oid, oid(5));
    assert!(refs.remote.is_empty());
    assert!(refs.remote_heads.is_empty());
    // A branch can follow either of these all the same.
    let unoffered: Vec<_> = refs
        .unoffered
        .iter()
        .map(|(name, oid)| (name.as_str(), oid))
        .collect();
    assert_eq!(
        unoffered,
        [
            ("refs/remotes/origin/alias", &oid(4)),
            ("refs/remotes/weird", &oid(1)),
        ]
    );

    // The framing itself is still a hard requirement: a record with the
    // wrong field count means the output cannot be walked at all.
    assert!(parse_refs(b"refs/heads/main\0\0\n").is_err());
}

#[test]
fn ahead_behind_counts_read_left_then_right() {
    assert_eq!(parse_ahead_behind_counts(b"3\t2\n").unwrap(), (3, 2));
    assert_eq!(parse_ahead_behind_counts(b"0\t0\n").unwrap(), (0, 0));
    assert!(parse_ahead_behind_counts(b"3\n").is_err());
    assert!(parse_ahead_behind_counts(b"3\t2\t1\n").is_err());
    assert!(parse_ahead_behind_counts(b"ahead\t2\n").is_err());
    assert!(parse_ahead_behind_counts(b"").is_err());
}

/// `git remote add te/am` is legal, so `refs/remotes/te/am/main` is `main`
/// on `te/am` or `am/main` on `te` and the ref name alone cannot say
/// which. The remote's symbolic `HEAD` is where the boundary is
/// unambiguous. Both halves of the listing must be split there, because
/// they exist to be joined on that field: naming the remote `te/am` in one
/// and `te` in the other silently lost every remote-head lookup.
#[test]
fn both_halves_of_a_ref_listing_name_a_remote_the_same_way() {
    let mut input = Vec::new();
    input.extend_from_slice(b"refs/remotes/te/am/HEAD\0");
    input.extend_from_slice(oid(1).as_str().as_bytes());
    input.extend_from_slice(b"\0refs/remotes/te/am/main\0\0 \n");
    input.extend_from_slice(b"refs/remotes/te/am/main\0");
    input.extend_from_slice(oid(2).as_str().as_bytes());
    input.extend_from_slice(b"\0\0\0 \n");
    // A branch whose own name contains a slash, on a remote whose pointer
    // arrives *after* it: the split is against the whole listing, not
    // against whatever has been read so far.
    input.extend_from_slice(b"refs/remotes/origin/feature/x\0");
    input.extend_from_slice(oid(3).as_str().as_bytes());
    input.extend_from_slice(b"\0\0\0 \n");
    input.extend_from_slice(b"refs/remotes/origin/HEAD\0");
    input.extend_from_slice(oid(4).as_str().as_bytes());
    input.extend_from_slice(b"\0refs/remotes/origin/main\0\0 \n");
    // A remote added by hand rather than cloned has no `HEAD` pointer, so
    // there is nothing to split against and the first component is the
    // only reading available — which is also the one Git's own default
    // refspec produces.
    input.extend_from_slice(b"refs/remotes/bare/main\0");
    input.extend_from_slice(oid(5).as_str().as_bytes());
    input.extend_from_slice(b"\0\0\0 \n");
    let refs = parse_refs(&input).unwrap();

    assert_eq!(refs.remote_heads.len(), 2);
    assert_eq!(refs.remote_heads[0].remote, "te/am");
    let named = |name: &str| {
        refs.remote
            .iter()
            .find(|record| record.name.as_str() == name)
            .unwrap_or_else(|| panic!("{name} is missing from {:?}", refs.remote))
    };
    assert_eq!(named("refs/remotes/te/am/main").remote, "te/am");
    assert_eq!(named("refs/remotes/te/am/main").branch, "main");
    assert_eq!(named("refs/remotes/origin/feature/x").remote, "origin");
    assert_eq!(named("refs/remotes/origin/feature/x").branch, "feature/x");
    assert_eq!(named("refs/remotes/bare/main").remote, "bare");
    assert_eq!(named("refs/remotes/bare/main").branch, "main");

    // The join the two fields exist for: every branch of a remote that has
    // a pointer finds that remote's own pointer, and never another's.
    let snapshot = RepositorySnapshot {
        status: StatusSnapshot::default(),
        files: WorkingFiles::default(),
        remotes: Vec::new(),
        local_refs: refs.local.clone(),
        remote_refs: refs.remote.clone(),
        remote_heads: refs.remote_heads.clone(),
        operation: None,
        upstream_replaced: 0,
        upstream_others: None,
        created_base: None,
    };
    assert_eq!(
        snapshot
            .remote_head(&named("refs/remotes/te/am/main").remote)
            .map(ValidatedRefName::as_str),
        Some("refs/remotes/te/am/main")
    );
    assert_eq!(
        snapshot
            .remote_head(&named("refs/remotes/origin/feature/x").remote)
            .map(ValidatedRefName::as_str),
        Some("refs/remotes/origin/main")
    );
    assert_eq!(
        snapshot.remote_head(&named("refs/remotes/bare/main").remote),
        None
    );
}

#[test]
fn file_tree_synthesizes_directories_without_touching_the_filesystem() {
    let paths = vec![
        path("src/app/main.rs"),
        path("src/lib.rs"),
        path("Cargo.toml"),
        path("src/app/ui/view.rs"),
    ];
    let rows = build_file_tree(&paths);
    let rendered: Vec<_> = rows
        .iter()
        .map(|row| (row.path.display().into_owned(), row.depth, row.directory))
        .collect();

    assert_eq!(
        rendered,
        vec![
            ("src".to_owned(), 0, true),
            ("src/app".to_owned(), 1, true),
            ("src/app/ui".to_owned(), 2, true),
            ("src/app/ui/view.rs".to_owned(), 3, false),
            ("src/app/main.rs".to_owned(), 2, false),
            ("src/lib.rs".to_owned(), 1, false),
            ("Cargo.toml".to_owned(), 0, false),
        ]
    );
}

/// The rows of [`build_change_tree`]: what each says, its path, its depth and
/// whether it is a folder.
fn change_tree(paths: &[&str]) -> Vec<(String, String, usize, bool)> {
    let paths: Vec<_> = paths.iter().copied().map(path).collect();
    build_change_tree(&paths)
        .iter()
        .map(|row| {
            (
                row.label.clone(),
                row.path.display().into_owned(),
                row.depth,
                row.directory,
            )
        })
        .collect()
}

fn change_row(
    label: &str,
    path: &str,
    depth: usize,
    directory: bool,
) -> (String, String, usize, bool) {
    (label.to_owned(), path.to_owned(), depth, directory)
}

#[test]
fn a_run_of_folders_that_hold_only_each_other_takes_one_row() {
    assert_eq!(
        change_tree(&[
            "top.rs",
            "deep/in/the/tree/one.rs",
            "deep/in/the/tree/two.rs",
            "crates/a/src/lib.rs",
            "crates/b/lib.rs",
        ]),
        [
            change_row("crates", "crates", 0, true),
            change_row("a/src", "crates/a", 1, true),
            change_row("lib.rs", "crates/a/src/lib.rs", 2, false),
            change_row("b", "crates/b", 1, true),
            change_row("lib.rs", "crates/b/lib.rs", 2, false),
            change_row("deep/in/the/tree", "deep", 0, true),
            change_row("one.rs", "deep/in/the/tree/one.rs", 1, false),
            change_row("two.rs", "deep/in/the/tree/two.rs", 1, false),
            change_row("top.rs", "top.rs", 0, false),
        ]
    );
    // A folder with a file of its own beside the next folder keeps its row.
    assert_eq!(
        change_tree(&["a/x.rs", "a/b/c/y.rs"]),
        [
            change_row("a", "a", 0, true),
            change_row("b/c", "a/b", 1, true),
            change_row("y.rs", "a/b/c/y.rs", 2, false),
            change_row("x.rs", "a/x.rs", 1, false),
        ]
    );
}

#[test]
fn a_folder_row_stays_the_same_row_as_its_run_joins_and_splits() {
    let folder = |paths: &[&str]| {
        let (_, path, depth, directory) = change_tree(paths).swap_remove(0);
        (path, depth, directory)
    };
    let joined = folder(&["crates/a/src/lib.rs"]);
    assert_eq!(joined, ("crates".to_owned(), 0, true));
    assert_eq!(folder(&["crates/a/src/lib.rs", "crates/b/x.rs"]), joined);
}

#[test]
fn a_file_replaced_by_a_folder_of_its_name_hides_nothing_in_it() {
    let replaced = [
        change_row("config", "config", 0, true),
        change_row("local.toml", "config/local.toml", 1, false),
        change_row("config", "config", 0, false),
    ];
    assert_eq!(change_tree(&["config", "config/local.toml"]), replaced);
    assert_eq!(change_tree(&["config/local.toml", "config"]), replaced);
    // Deeper, the replaced file ends the run of folders above it.
    assert_eq!(
        change_tree(&["a/b", "a/b/c.rs"]),
        [
            change_row("a", "a", 0, true),
            change_row("b", "a/b", 1, true),
            change_row("c.rs", "a/b/c.rs", 2, false),
            change_row("b", "a/b", 1, false),
        ]
    );
}

#[test]
fn file_tree_orders_numbers_by_value_and_ignores_letter_case() {
    let paths: Vec<_> = [
        "Untitled 10",
        "untitled 3",
        "Untitled",
        "Untitled 2",
        "a01.txt",
        "a1.txt",
        "B.md",
        "docs/b",
        "Docs2/a",
        "a.md",
    ]
    .into_iter()
    .map(path)
    .collect();
    let rendered: Vec<_> = build_file_tree(&paths)
        .iter()
        .map(|row| row.path.display().into_owned())
        .collect();
    assert_eq!(
        rendered,
        [
            "docs",
            "docs/b",
            "Docs2",
            "Docs2/a",
            "a.md",
            "a01.txt",
            "a1.txt",
            "B.md",
            "Untitled",
            "Untitled 2",
            "untitled 3",
            "Untitled 10",
        ]
    );
    // Names that read the same still have one order, and it is total.
    assert_eq!(
        natural_name_order(b"README", b"Readme"),
        std::cmp::Ordering::Less
    );
    assert_eq!(
        natural_name_order(b"note9", b"note10"),
        std::cmp::Ordering::Less
    );
    assert_eq!(
        natural_name_order(b"note", b"note"),
        std::cmp::Ordering::Equal
    );
}

#[test]
fn path_lists_deduplicate_unmerged_index_stages() {
    let paths = parse_path_list(b"src/main.rs\0src/main.rs\0Cargo.toml\0", "git ls-files").unwrap();
    assert_eq!(paths, vec![path("Cargo.toml"), path("src/main.rs")]);
}

#[test]
fn selection_expands_renames_and_removes_duplicates() {
    let selection = vec![
        PathSelection {
            path: path("new.txt"),
            old_path: Some(path("old.txt")),
        },
        PathSelection::new(path("old.txt")),
        PathSelection::new(path("new.txt")),
    ];
    assert_eq!(
        selection_pathspecs(&selection),
        vec![path("old.txt"), path("new.txt")]
    );
}

#[test]
fn pathspec_commands_place_literal_pathspecs_before_the_repository() {
    let service = fake_service(Vec::new());
    let command = service
        .stage_command(
            Path::new("/repo"),
            &[path(":(top)old.txt"), path("new name.txt")],
        )
        .unwrap();

    assert_eq!(command.program, PathBuf::from("git"));
    assert_eq!(
        command.arguments,
        vec![
            OsString::from("--literal-pathspecs"),
            OsString::from("-C"),
            OsString::from("/repo"),
            OsString::from("-c"),
            OsString::from("core.fsmonitor=false"),
            OsString::from("update-index"),
            OsString::from("--add"),
            OsString::from("--remove"),
            OsString::from("--replace"),
            OsString::from("--ignore-skip-worktree-entries"),
            OsString::from("-z"),
            OsString::from("--stdin"),
        ]
    );
    assert_eq!(
        command.stdin.as_deref(),
        Some(b":(top)old.txt\0new name.txt\0".as_slice())
    );
    // A mutation must not disable optional locks: it needs the index lock.
    assert!(
        !command
            .environment
            .contains_key(OsStr::new("GIT_OPTIONAL_LOCKS"))
    );
    assert_eq!(
        command.environment.get(OsStr::new("GIT_TERMINAL_PROMPT")),
        Some(&OsString::from("0"))
    );

    let empty = service.stage_command(Path::new("/repo"), &[]);
    assert!(matches!(empty, Err(ValidationError::EmptySelection)));
}

/// `core.fsmonitor` set to a non-boolean value names a program Git runs
/// whenever it refreshes the index, and `add`, `restore`, `rm --cached` and
/// `commit` all refresh the index. Disabling it on reads alone would let a
/// repository that arrived as an archive run code of its own choosing the
/// first time the user staged a file, so every invocation is checked here.
#[test]
fn every_git_invocation_disables_the_repository_filesystem_monitor() {
    let service = fake_service(Vec::new());
    let worktree = PathBuf::from("/repo");
    let mutations = [
        service
            .stage_command(&worktree, &[path("new.txt")])
            .unwrap(),
        service.push_command(&publish_request()).unwrap(),
        service.git_literal_mutation(&worktree, ["update-index", "-z", "--index-info"]),
        service.git_literal_mutation(
            &worktree,
            pathspec_arguments(["update-index", "--force-remove"], &[path("new.txt")]),
        ),
        service.git_literal_mutation(
            &worktree,
            pathspec_arguments(["restore", "--worktree"], &[path("new.txt")]),
        ),
    ];
    let reads = [
        service.status_command(&worktree),
        service.remotes_command(&worktree),
    ];

    for command in mutations.iter().chain(reads.iter()) {
        let position = command
            .arguments
            .iter()
            .position(|argument| argument == OsStr::new("core.fsmonitor=false"))
            .unwrap_or_else(|| panic!("{:?} does not disable core.fsmonitor", command.arguments));
        // Git only accepts `-c` ahead of the subcommand, so the flag has to
        // sit in the global option block rather than anywhere in the argv.
        assert_eq!(command.arguments[position - 1], OsString::from("-c"));
        assert!(
            position <= 4,
            "core.fsmonitor=false is not in the global option block: {:?}",
            command.arguments
        );
    }

    // The read-only lock suppression stays read-only: a mutation needs the
    // index lock it would otherwise be denied.
    for command in &mutations {
        assert!(
            !command
                .environment
                .contains_key(OsStr::new("GIT_OPTIONAL_LOCKS"))
        );
    }
    for command in &reads {
        assert_eq!(
            command.environment.get(OsStr::new("GIT_OPTIONAL_LOCKS")),
            Some(&OsString::from("0"))
        );
    }
}

#[test]
fn history_command_pages_two_hundred_commits_from_a_resolved_start() {
    let service = fake_service(Vec::new());
    let command =
        service.history_command(Path::new("/repo"), &oid(2), 3, Some(&path("src/main.rs")));

    assert_eq!(command.arguments[0], OsString::from("--literal-pathspecs"));
    assert_eq!(command.arguments[1], OsString::from("-C"));
    assert!(command.arguments.contains(&OsString::from("--skip=600")));
    assert!(
        command
            .arguments
            .contains(&OsString::from("--max-count=200"))
    );
    assert!(command.arguments.contains(&OsString::from("--date=raw")));
    assert!(
        command
            .arguments
            .contains(&OsString::from(format!("--format={HISTORY_FORMAT}")))
    );
    assert_eq!(
        command.arguments.last(),
        Some(&OsString::from("src/main.rs"))
    );
    assert_eq!(HISTORY_FORMAT.matches("%x00").count() + 1, HISTORY_FIELDS);
}

#[test]
fn history_of_an_unborn_branch_is_empty_without_running_git_log() {
    let service = fake_service(vec![exit(1, b"")]);
    let commits = service
        .history(
            &HistoryRequest {
                worktree: PathBuf::from("/repo"),
                revision: HistoryRevision::Head,
                page: 0,
                path: None,
            },
            &CancellationToken::new(),
        )
        .unwrap();

    assert!(commits.is_empty());
    assert_eq!(service.executor.commands.lock().unwrap().len(), 1);
}

#[test]
fn discard_index_guard_preserves_foreign_or_modified_evidence() {
    for replace in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let index = directory.path().join("index");
        let lock = directory.path().join("index.lock");
        let mut guard = GitFileLock::acquire(&index).unwrap();
        if replace {
            fs::remove_file(&lock).unwrap();
        }
        fs::write(&lock, b"foreign evidence").unwrap();
        assert!(guard.check().is_err());
        assert!(guard.release().is_err());
        drop(guard);
        assert_eq!(fs::read(&lock).unwrap(), b"foreign evidence");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}

#[test]
fn discard_index_guard_releases_through_its_open_directory_after_a_move() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("metadata");
    let moved = root.path().join("moved");
    fs::create_dir(&directory).unwrap();
    let mut guard = GitFileLock::acquire(&directory.join("index")).unwrap();
    fs::rename(&directory, &moved).unwrap();
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("index.lock"), b"replacement writer").unwrap();
    assert!(guard.check().is_err());
    guard.release().unwrap();
    assert!(!moved.join("index.lock").exists());
    assert_eq!(
        fs::read(directory.join("index.lock")).unwrap(),
        b"replacement writer"
    );
}

/// Git and other programs keep their locks, and so does a running cagents.
#[test]
fn only_a_lock_that_a_killed_cagents_left_is_taken_over() {
    let directory = tempfile::tempdir().unwrap();
    let index = directory.path().join("index");
    let lock = directory.path().join("index.lock");

    let running = GitFileLock::acquire(&index).unwrap();
    assert!(GitFileLock::acquire(&index).is_err());
    running.check().unwrap();
    let ours = fs::read_to_string(&lock).unwrap();
    running.leave_behind();
    let next = GitFileLock::acquire(&index).unwrap();
    next.check().unwrap();
    drop(next);
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);

    // The last one is what another computer on the same disk writes.
    let start = ours.strip_prefix("cagents ").unwrap();
    for others in [
        String::new(),
        "1234\n".into(),
        format!("{ours}more"),
        format!("cagents {}", start.replace(|c: char| c != '\n', "0")),
    ] {
        fs::write(&lock, &others).unwrap();
        assert!(GitFileLock::acquire(&index).is_err(), "{others:?}");
        assert_eq!(fs::read_to_string(&lock).unwrap(), others);
    }
}

#[test]
fn a_git_command_that_was_given_a_lock_keeps_it_after_a_kill() {
    use std::io::Write as _;

    let directory = tempfile::tempdir().unwrap();
    let index = directory.path().join("index");
    let held = GitFileLock::acquire(&index).unwrap();
    let file = held.file.clone();
    let mut command = std::process::Command::new("/bin/sh");
    command
        .args(["-c", "read line"])
        .stdin(std::process::Stdio::piped());
    // A duplicate descriptor shares the lock as an inherited one does.
    command.stdout(file.try_clone().unwrap());
    let mut git = command.spawn().unwrap();
    drop(command);
    // The kill closes this process's descriptors and unlinks nothing.
    let mut held = held;
    held.active = false;
    drop((held, file));
    assert!(GitFileLock::acquire(&index).is_err());

    git.stdin.take().unwrap().write_all(b"done\n").unwrap();
    git.wait().unwrap();
    // A program that another test is starting may have the file for a moment.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while let Err(error) = GitFileLock::acquire(&index) {
        assert!(std::time::Instant::now() < deadline, "{error}");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn a_locked_file_stays_locked_when_it_is_replaced() {
    use std::io::Write as _;

    let directory = tempfile::tempdir().unwrap();
    let index = directory.path().join("index");
    let lock = GitFileLock::acquire(&index).unwrap();
    let mut unused = lock.replacement().unwrap();
    unused.file.write_all(b"unused").unwrap();
    drop(unused);
    assert!(!index.exists());

    let mut new = lock.replacement().unwrap();
    new.file.write_all(b"new").unwrap();
    new.publish().unwrap();
    assert_eq!(fs::read(&index).unwrap(), b"new");
    lock.check().unwrap();
    assert!(GitFileLock::acquire(&index).is_err());
    drop(lock);
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn discard_index_guard_releases_owned_lock_during_unwind() {
    let directory = tempfile::tempdir().unwrap();
    let result = std::panic::catch_unwind(|| {
        let _guard = GitFileLock::acquire(&directory.path().join("index")).unwrap();
        panic!("injected discard worker panic");
    });
    assert!(result.is_err());
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
}

/// `symlink_metadata` refuses to follow only the *final* component, so
/// classifying `link/secret.txt` by name reported the file the link's target
/// contains and the read that followed happily returned its bytes. Every
/// component is now resolved beneath the worktree, so a link anywhere in the
/// path is a refusal rather than a redirect.
#[cfg(unix)]
#[test]
fn a_worktree_side_is_never_read_through_a_symlinked_directory() {
    let worktree = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret.txt"), b"secret").unwrap();
    std::os::unix::fs::symlink(outside.path(), worktree.path().join("link")).unwrap();

    // An empty index listing leaves the old side absent, so the comparison
    // is decided entirely by what the worktree side reads.
    let service = fake_service(vec![success(b"")]);
    let content = service
        .diff(
            &DiffRequest {
                worktree: worktree.path().to_path_buf(),
                basis: DiffBasis::IndexToWorktree,
                path: path("link/secret.txt"),
                old_path: None,
            },
            &CancellationToken::new(),
        )
        .unwrap();

    let DiffContent::Comparison { new, .. } = content else {
        panic!("expected a comparison, got {content:?}");
    };
    assert!(
        matches!(new, DiffSide::Unreadable { .. }),
        "the worktree side was read through a symlinked directory: {new:?}"
    );
}

fn publish_request() -> PushRequest {
    PushRequest {
        worktree: PathBuf::from("/repo"),
        branch: ValidatedBranchName::parse("feature").unwrap(),
        target: PushTarget::SetUpstream {
            remote: "origin".into(),
            remote_branch: ValidatedBranchName::parse("feature").unwrap(),
        },
    }
}

#[test]
fn push_command_sets_upstream_with_an_explicit_refspec_and_never_forces() {
    let service = fake_service(Vec::new());
    let command = service.push_command(&publish_request()).unwrap();

    assert_eq!(
        command.arguments,
        vec![
            OsString::from("-C"),
            OsString::from("/repo"),
            OsString::from("-c"),
            OsString::from("core.fsmonitor=false"),
            OsString::from("push"),
            OsString::from("--porcelain"),
            OsString::from("--set-upstream"),
            OsString::from("origin"),
            OsString::from("refs/heads/feature:refs/heads/feature"),
        ]
    );
    assert!(
        !command
            .arguments
            .iter()
            .any(|argument| argument.to_string_lossy().contains("force"))
    );

    let existing = service
        .push_command(&PushRequest {
            worktree: PathBuf::from("/repo"),
            branch: ValidatedBranchName::parse("feature").unwrap(),
            target: PushTarget::Upstream {
                remote: "upstream".into(),
                remote_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
            },
        })
        .unwrap();
    assert!(
        !existing
            .arguments
            .contains(&OsString::from("--set-upstream"))
    );
    assert_eq!(
        existing.arguments.last(),
        Some(&OsString::from("refs/heads/feature:refs/heads/main"))
    );

    assert!(matches!(
        service.push_command(&PushRequest {
            worktree: PathBuf::from("/repo"),
            branch: ValidatedBranchName::parse("feature").unwrap(),
            target: PushTarget::Upstream {
                remote: "--upload-pack=evil".into(),
                remote_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
            },
        }),
        Err(ValidationError::InvalidRemote(_))
    ));
}

/// The refspec's destination is what the *remote* calls the branch, whether
/// the upstream arrived as a remote-tracking ref or out of
/// `branch.<name>.merge`.
#[test]
fn a_refspec_destination_is_never_a_remote_tracking_ref() {
    let service = fake_service(Vec::new());
    let refspec = |remote: &str, upstream: &str| {
        service
            .push_command(&PushRequest {
                worktree: PathBuf::from("/repo"),
                branch: ValidatedBranchName::parse("feature").unwrap(),
                target: PushTarget::Upstream {
                    remote: remote.into(),
                    remote_ref: ValidatedRefName::parse(upstream).unwrap(),
                },
            })
            .map(|command| command.arguments.last().unwrap().clone())
    };

    // What a snapshot's `%(upstream)` gives, which is the spelling the
    // sidebar carries. Pushing this one verbatim created a literal
    // `refs/remotes/origin/main` in the remote and left the branch alone.
    assert_eq!(
        refspec("origin", "refs/remotes/origin/main").unwrap(),
        OsString::from("refs/heads/feature:refs/heads/main")
    );
    // A branch published under another name follows the upstream's name.
    assert_eq!(
        refspec("origin", "refs/remotes/origin/published").unwrap(),
        OsString::from("refs/heads/feature:refs/heads/published")
    );
    // A slash in the branch name is not a second boundary to guess at.
    assert_eq!(
        refspec("origin", "refs/remotes/origin/topic/one").unwrap(),
        OsString::from("refs/heads/feature:refs/heads/topic/one")
    );
    // Split at the remote name that is known, not at the first slash: with
    // a remote called `te`, this ref tracks the branch `am/main`.
    assert_eq!(
        refspec("te", "refs/remotes/te/am/main").unwrap(),
        OsString::from("refs/heads/feature:refs/heads/am/main")
    );
    // What `branch.<name>.merge` holds is already the remote's own name.
    assert_eq!(
        refspec("origin", "refs/heads/main").unwrap(),
        OsString::from("refs/heads/feature:refs/heads/main")
    );
    // A tracking ref under a different remote names no branch on this one,
    // and which branch it meant is not something to guess on the wire.
    assert!(matches!(
        refspec("origin", "refs/remotes/upstream/main"),
        Err(ValidationError::ForeignTrackingRef { .. })
    ));
    // Nor can the wire-side type be spelled with a tracking ref directly,
    // which is also what keeps a deserialized outcome honest.
    assert!(matches!(
        RemoteSideRef::parse("refs/remotes/origin/main"),
        Err(ValidationError::NotARemoteSideRef(_))
    ));
    assert!(matches!(
        RemoteSideRef::parse("main"),
        Err(ValidationError::NotARemoteSideRef(_))
    ));
}

#[test]
fn push_validates_the_remote_branch_name_with_git() {
    let service = fake_service(vec![exit(1, b"")]);
    let outcome = service
        .push(&publish_request(), &CancellationToken::new())
        .unwrap();

    assert!(matches!(
        outcome,
        PushOutcome::NotPushed {
            failure: MutationFailure::Rejected { .. }
        }
    ));
    let commands = service.executor.commands.lock().unwrap();
    assert_eq!(
        commands[0].arguments,
        vec![
            OsString::from("-C"),
            OsString::from("/repo"),
            OsString::from("-c"),
            OsString::from("core.fsmonitor=false"),
            OsString::from("--no-optional-locks"),
            OsString::from("-c"),
            OsString::from("diff.autoRefreshIndex=false"),
            OsString::from("-c"),
            OsString::from("safe.bareRepository=explicit"),
            OsString::from("check-ref-format"),
            OsString::from("refs/heads/feature"),
        ]
    );
}

/// The two `check-ref-format` invocations answer the same question about
/// the same kind of argument and touch no repository state, so they are
/// both reads. One of them used to be built as a mutation, which took the
/// index lock and refreshed the index to inspect a string.
#[test]
fn every_command_that_plans_a_worktree_is_classified_as_a_read() {
    let service = fake_service(Vec::new());
    // The destination is validated against a real directory before any
    // command is built.
    let managed = tempfile::tempdir().unwrap();
    let plan = service
        .plan_worktree_creation(&CreateWorktreeRequest {
            resolution_warnings: Vec::new(),
            replaces_missing: false,
            setup_intent: None,
            repository: PathBuf::from("/repo"),
            managed_root: managed.path().to_path_buf(),
            managed_ignore_root: None,
            destination: managed.path().join("feature"),
            branch: ValidatedBranchName::parse("feature").unwrap(),
            base: BaseRevision::LocalBranch(ValidatedBranchName::parse("main").unwrap()),
            track: false,
            operation_id: OperationId::new(),
        })
        .unwrap();

    assert_eq!(
        plan.check_branch_absent
            .environment
            .get(OsStr::new("GIT_NO_LAZY_FETCH")),
        Some(&OsString::from("1")),
        "checking a new branch name must not fetch missing promisor objects"
    );

    for command in [
        &plan.validate_branch,
        &plan.resolve_base,
        &plan.check_branch_absent,
    ] {
        assert!(
            command
                .arguments
                .contains(&OsString::from("--no-optional-locks")),
            "{:?} must decline the index lock",
            command.arguments
        );
        assert!(
            command
                .arguments
                .contains(&OsString::from("diff.autoRefreshIndex=false")),
            "{:?} must not refresh the index",
            command.arguments
        );
    }
}

#[test]
fn a_successful_push_reports_the_pushed_commit() {
    let service = fake_service(vec![
        success(b""),
        success(b""),
        success(format!("{}\n", oid(4)).as_bytes()),
        success(format!("{}\n", oid(4)).as_bytes()),
        success(b"/origin\0"),
        success(b""),
        success(b"/origin\n"),
        success(b"To /origin\n*\trefs/heads/feature:refs/heads/feature\t[new branch]\nDone\n"),
        success(b""),
        success(format!("{}\n", oid(4)).as_bytes()),
        success(format!("{}\n", oid(4)).as_bytes()),
        success(b"origin\0"),
        success(b"refs/heads/feature\0"),
    ]);
    let outcome = service
        .push(&publish_request(), &CancellationToken::new())
        .unwrap();

    assert_eq!(
        outcome,
        PushOutcome::Pushed {
            remote: "origin".into(),
            remote_ref: RemoteSideRef::parse("refs/heads/feature").unwrap(),
            oid: oid(4),
            warnings: Vec::new(),
        }
    );
}

#[test]
fn a_rejected_push_is_definitively_not_pushed() {
    let service = fake_service(vec![
        success(b""),
        success(b""),
        success(format!("{}\n", oid(4)).as_bytes()),
        success(format!("{}\n", oid(4)).as_bytes()),
        success(b"/origin\0"),
        success(b""),
        success(b"/origin\n"),
        exit(
            1,
            b"To /origin\n!\trefs/heads/feature:refs/heads/feature\t[rejected] (fetch first)\nDone\n",
        ),
    ]);
    let outcome = service
        .push(&publish_request(), &CancellationToken::new())
        .unwrap();

    assert!(matches!(outcome, PushOutcome::NotPushed { .. }));
    // No endpoint lookup follows rejection; only private preflight configuration reads run.
    assert_eq!(service.executor.commands.lock().unwrap().len(), 8);
}

#[test]
fn a_push_is_refused_only_when_every_destination_refused_it() {
    let refspec = "refs/heads/main:refs/heads/main";
    let refused = |url: &str| {
        format!("To {url}\n!\t{refspec}\t[rejected] (fetch first)\nDone\n").into_bytes()
    };
    let accepted = |url: &str| format!("To {url}\n \t{refspec}\taaaa..bbbb\nDone\n").into_bytes();
    let one = [OsString::from("/a")];
    let two = [OsString::from("/a"), OsString::from("/b")];

    assert!(push_refused_everywhere(&refused("/a"), refspec, Some(&one)));
    assert!(push_refused_everywhere(
        &[refused("/a"), refused("/b")].concat(),
        refspec,
        Some(&two)
    ));
    // The second destination took the branch.
    assert!(!push_refused_everywhere(
        &[refused("/a"), accepted("/b")].concat(),
        refspec,
        Some(&two)
    ));
    // The second destination reported nothing, so it may or may not have.
    assert!(!push_refused_everywhere(
        &refused("/a"),
        refspec,
        Some(&two)
    ));
    // A refusal of some other ref says nothing about this one.
    assert!(!push_refused_everywhere(
        b"To /a\n!\trefs/heads/x:refs/heads/x\t[rejected]\nDone\n",
        refspec,
        Some(&one)
    ));
    // The connection ended before the remote said what it did.
    assert!(!push_refused_everywhere(
        format!("To /a\n!\t{refspec}\t[remote failure] (remote failed to report status)\nDone\n")
            .as_bytes(),
        refspec,
        Some(&one)
    ));
    // Without the destinations Git pushed to, nothing can be counted.
    assert!(!push_refused_everywhere(&refused("/a"), refspec, None));
}

/// A large repository's fetch takes longer than other commands may.
#[test]
fn a_review_here_lets_its_fetch_run_longer() {
    let fetch = PullRequestFetch {
        remote: "origin".into(),
        number: 7,
        base_branch: ValidatedBranchName::parse("main").unwrap(),
        base: Some(oid(1)),
        head: oid(2),
    };
    let limits = |review: bool| {
        // A review first looks for the commits here.
        let mut answers = vec![success(b"/repo/.git\n"), Err(unstarted_failure())];
        if review {
            answers.insert(0, Err(unstarted_failure()));
        }
        let service = fake_service(answers);
        let cancellation = CancellationToken::new();
        let worktree = Path::new("/repo");
        let refused = if review {
            PullRequestGit::fetch_pull_request_range(&service, worktree, &fetch, &cancellation)
        } else {
            service.fetch_pull_request_range(worktree, &fetch, &cancellation)
        };
        assert!(refused.is_err());
        let commands = service.executor.commands.lock().unwrap();
        let fetch = &commands.last().unwrap().arguments;
        for argument in ["fetch", "--no-auto-maintenance"] {
            assert!(fetch.iter().any(|given| given == argument), "{fetch:?}");
        }
        commands
            .iter()
            .map(|command| command.timeout.unwrap())
            .collect::<Vec<_>>()
    };
    let (usual, review) = (limits(false), limits(true));
    assert_eq!(usual.len(), 2);
    assert_eq!(usual[0], usual[1]);
    assert_eq!(review.len(), 3);
    assert_eq!(review[1], usual[0]);
    assert_eq!(review[2], Duration::from_secs(240));
}

#[test]
fn a_push_that_never_started_is_not_pushed() {
    let service = fake_service(vec![
        success(b""),
        success(b""),
        success(format!("{}\n", oid(4)).as_bytes()),
        success(format!("{}\n", oid(4)).as_bytes()),
        success(b"/origin\0"),
        success(b""),
        success(b"/origin\n"),
        Err(unstarted_failure()),
    ]);
    let outcome = service
        .push(&publish_request(), &CancellationToken::new())
        .unwrap();

    assert!(matches!(outcome, PushOutcome::NotPushed { .. }));
    assert_eq!(service.executor.commands.lock().unwrap().len(), 8);
}

#[test]
fn an_uncertain_push_whose_remote_matches_is_reconciled_as_pushed() {
    let service = fake_service(vec![
        success(b""),
        success(b""),
        success(format!("{}\n", oid(4)).as_bytes()),
        success(format!("{}\n", oid(4)).as_bytes()),
        success(b"/origin\0"),
        success(b""),
        success(b"/origin\n"),
        Err(launched_failure(b"To /origin\n")),
        success(b"/origin\0"),
        success(b""),
        success(b"/origin\n"),
        success(format!("{}\trefs/heads/feature\n", oid(4)).as_bytes()),
        success(b"origin\0"),
        success(b"refs/heads/feature\0"),
    ]);
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let outcome = service.push(&publish_request(), &cancelled).unwrap();

    assert_eq!(
        outcome,
        PushOutcome::Pushed {
            remote: "origin".into(),
            remote_ref: RemoteSideRef::parse("refs/heads/feature").unwrap(),
            oid: oid(4),
            warnings: Vec::new(),
        }
    );
    let commands = service.executor.commands.lock().unwrap();
    assert!(
        commands[11].timeout.unwrap() <= Duration::from_secs(3),
        "someone who cancelled is waiting for this"
    );
    let count: u32 = commands[11].environment[OsStr::new("GIT_CONFIG_COUNT")]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    let marker =
        commands[11].environment[OsStr::new(&format!("GIT_CONFIG_VALUE_{}", count - 1))].clone();
    assert_eq!(
        commands[11].environment[OsStr::new(&format!("GIT_CONFIG_KEY_{}", count - 1))],
        OsString::from("url./origin.insteadOf")
    );
    assert_eq!(
        commands[11].arguments,
        vec![
            OsString::from("-C"),
            OsString::from("/repo"),
            OsString::from("-c"),
            OsString::from("core.fsmonitor=false"),
            OsString::from("--no-optional-locks"),
            OsString::from("-c"),
            OsString::from("diff.autoRefreshIndex=false"),
            OsString::from("-c"),
            OsString::from("safe.bareRepository=explicit"),
            OsString::from("ls-remote"),
            OsString::from("--refs"),
            OsString::from("--exit-code"),
            OsString::from("--"),
            marker,
            OsString::from("refs/heads/feature"),
        ]
    );
}

#[test]
fn an_uncertain_push_whose_remote_differs_stays_unknown() {
    let service = fake_service(vec![
        success(b""),
        success(b""),
        success(format!("{}\n", oid(4)).as_bytes()),
        success(format!("{}\n", oid(4)).as_bytes()),
        success(b"/origin\0"),
        success(b""),
        success(b"/origin\n"),
        Err(launched_failure(b"")),
        success(b"/origin\0"),
        success(b""),
        success(b"/origin\n"),
        success(format!("{}\trefs/heads/feature\n", oid(5)).as_bytes()),
    ]);
    let outcome = service
        .push(&publish_request(), &CancellationToken::new())
        .unwrap();
    assert!(matches!(outcome, PushOutcome::OutcomeUnknown { .. }));

    // An absent remote ref is also not proof that the push landed.
    let service = fake_service(vec![
        success(b""),
        success(b""),
        success(format!("{}\n", oid(4)).as_bytes()),
        success(format!("{}\n", oid(4)).as_bytes()),
        success(b"/origin\0"),
        success(b""),
        success(b"/origin\n"),
        Err(launched_failure(b"")),
        success(b"/origin\0"),
        success(b""),
        success(b"/origin\n"),
        exit(2, b""),
    ]);
    let outcome = service
        .push(&publish_request(), &CancellationToken::new())
        .unwrap();
    assert!(matches!(outcome, PushOutcome::OutcomeUnknown { .. }));

    // Neither is a failed reconciliation lookup.
    let service = fake_service(vec![
        success(b""),
        success(b""),
        success(format!("{}\n", oid(4)).as_bytes()),
        success(format!("{}\n", oid(4)).as_bytes()),
        success(b"/origin\0"),
        success(b""),
        success(b"/origin\n"),
        Err(launched_failure(b"")),
        success(b"/origin\0"),
        success(b""),
        success(b"/origin\n"),
        exit(128, b""),
    ]);
    let outcome = service
        .push(&publish_request(), &CancellationToken::new())
        .unwrap();
    assert!(matches!(outcome, PushOutcome::OutcomeUnknown { .. }));
}

/// What `push` says when Git exits with `code` and the remote is then found
/// to hold `remote`.
fn push_that_exits(
    code: i32,
    stdout: &[u8],
    stderr: &[u8],
    remote: Option<ProcessOutput>,
) -> PushOutcome {
    let mut responses = vec![
        success(b""),
        success(b""),
        success(format!("{}\n", oid(4)).as_bytes()),
        success(format!("{}\n", oid(4)).as_bytes()),
        success(b"/origin\0"),
        success(b""),
        success(b"/origin\n"),
        Ok(ProcessOutput {
            stderr: stderr.to_vec(),
            ..exit(code, stdout).unwrap()
        }),
    ];
    if let Some(remote) = remote {
        responses.extend([
            success(b"/origin\0"),
            success(b""),
            success(b"/origin\n"),
            Ok(remote),
        ]);
    }
    let count = responses.len();
    let service = fake_service(responses);
    let outcome = service
        .push(&publish_request(), &CancellationToken::new())
        .unwrap();
    assert_eq!(service.executor.commands.lock().unwrap().len(), count);
    outcome
}

#[test]
fn a_push_its_hook_refused_is_not_pushed() {
    let refused = b"error: failed to push some refs to '/origin'\n";
    let other = success(format!("{}\trefs/heads/feature\n", oid(5)).as_bytes()).unwrap();
    for remote in [other.clone(), exit(2, b"").unwrap()] {
        assert!(matches!(
            push_that_exits(1, b"", refused, Some(remote)),
            PushOutcome::NotPushed { .. }
        ));
    }
    // The remote didn't say, or Git lost it and it may still be at work.
    let silent = b"To /origin\n!\trefs/heads/feature:refs/heads/feature\t\
        [remote failure] (remote failed to report status)\nDone\n";
    for (code, stdout, remote) in [
        (1, b"".as_slice(), exit(128, b"").unwrap()),
        (128, b"", other.clone()),
        (1, silent, other.clone()),
    ] {
        assert!(matches!(
            push_that_exits(code, stdout, refused, Some(remote)),
            PushOutcome::OutcomeUnknown { .. }
        ));
    }
    // What Git prints when a proxy gives up on a server that is still
    // applying the push, which the remote's refs don't show yet.
    let gave_up = b"error: RPC failed; HTTP 504 curl 22 The requested URL returned error: 504\n\
        send-pack: unexpected disconnect while reading sideband packet\n\
        fatal: the remote end hung up unexpectedly\n";
    for (stdout, stderr) in [
        (b"Done\n".as_slice(), gave_up.as_slice()),
        (b"", gave_up),
        (b"Done\n", refused),
    ] {
        assert!(matches!(
            push_that_exits(1, stdout, stderr, Some(other.clone())),
            PushOutcome::OutcomeUnknown { .. }
        ));
    }
}

#[test]
fn a_push_refused_for_its_submodules_is_told_from_a_lost_connection() {
    let refused = b"The following submodule paths contain changes that can\n\
        not be found on any remote:\n  lib\n  vendor/other one\n\n\
        Please try\n\n\tgit push --recurse-submodules=on-demand\n\n\
        fatal: Aborting.\nfatal: the remote end hung up unexpectedly\n";
    let refspec = "refs/heads/x:refs/heads/x";
    assert_eq!(
        push_refused_for_submodules(b"", refused, refspec),
        Some(vec!["lib".into(), "vendor/other one".into()])
    );
    assert_eq!(
        push_refused_for_submodules(b"Done\n", refused, refspec),
        None
    );
    let lost = b"fatal: the remote end hung up unexpectedly\n";
    assert_eq!(push_refused_for_submodules(b"", lost, refspec), None);
}

#[test]
fn unpushed_submodules_are_named() {
    let said = |names: &[&str]| {
        let names: Vec<_> = names.iter().map(|name| (*name).to_owned()).collect();
        submodules_unpushed(&names)
    };
    assert_eq!(
        said(&["theme"]),
        "The theme submodule is at a commit no remote has. Push that one first"
    );
    assert_eq!(
        said(&["lib", "theme"]),
        "The lib and theme submodules are at commits no remote has. Push those first"
    );
    assert_eq!(
        said(&["docs", "lib", "theme"]),
        "The docs, lib and theme submodules are at commits no remote has. Push those first"
    );
}

#[test]
fn a_push_checks_submodules_where_the_last_setting_asks() {
    for (config, check) in [
        (b"".as_slice(), SubmoduleCheck::Off),
        (b"push.recursesubmodules\ncheck\0", SubmoduleCheck::On),
        (b"push.recursesubmodules\non-demand\0", SubmoduleCheck::On),
        (b"submodule.recurse\0", SubmoduleCheck::On),
        (
            b"push.recursesubmodules\ncheck\0push.recursesubmodules\nno\0",
            SubmoduleCheck::Off,
        ),
        (
            b"submodule.recurse\nfalse\0push.recursesubmodules\ncheck\0",
            SubmoduleCheck::On,
        ),
    ] {
        assert_eq!(SubmoduleCheck::configured(config), check, "{config:?}");
    }
}

/// One of a remote's push URLs may have taken an update that another
/// refused, and then been pushed to by someone else.
#[test]
fn a_push_to_several_urls_may_have_sent_what_its_output_leaves_out() {
    let refspec = "refs/heads/x:refs/heads/x";
    let may_have_sent = |stdout: &[u8], urls: &[&str]| {
        let urls: Vec<OsString> = urls.iter().map(OsString::from).collect();
        push_may_have_sent(stdout, b"", refspec, Some(&urls))
    };
    let accepted = b"To /a\n*\trefs/heads/x:refs/heads/x\t[new branch]\nhook failed\n";
    assert!(may_have_sent(accepted, &["/a", "/b"]));
    let noisy = [
        b"testing\n",
        crate::process::OUTPUT_DROPPED,
        b"hook failed\n",
    ]
    .concat();
    assert!(may_have_sent(&noisy, &["/a", "/b"]));
    assert!(!may_have_sent(&noisy, &["/a"]), "its report would be last");
    // A hook's own words are not Git's report.
    assert!(!may_have_sent(b"To skip the tests, ask first\n", &["/a"]));
}

#[test]
fn a_push_that_never_reached_the_remote_is_not_pushed_and_asks_it_nothing() {
    for stderr in [
        b"ssh: connect to host example.invalid port 22: Connection timed out\n\
          fatal: Could not read from remote repository.\n\n\
          Please make sure you have the correct access rights\n"
            .as_slice(),
        b"fatal: unable to access 'https://example.invalid/a.git/': Could not resolve host\n",
        b"remote: Repository not found.\n\
          fatal: repository 'https://example.invalid/a.git/' not found\n",
    ] {
        assert!(matches!(
            push_that_exits(128, b"", stderr, None),
            PushOutcome::NotPushed { .. }
        ));
    }
    // A `pre-push` hook's own fetch failed, then the push lost its connection.
    let lost = b"fatal: unable to access 'https://example.invalid/b.git/': timed out\n\
        fatal: the remote end hung up unexpectedly\n";
    assert!(!push_never_connected(lost));
}

#[test]
fn failed_push_destination_capture_preserves_definitive_results_and_refuses_reconciliation() {
    for definite_success in [true, false] {
        let result = if definite_success {
            success(b"To /origin\n*\trefs/heads/feature:refs/heads/feature\t[new branch]\nDone\n")
        } else {
            Err(launched_failure(b""))
        };
        let mut responses = vec![
            success(b""),
            success(b""),
            success(format!("{}\n", oid(4)).as_bytes()),
            success(format!("{}\n", oid(4)).as_bytes()),
            Err(unstarted_failure()),
            result,
        ];
        if definite_success {
            responses.extend([
                success(b""),
                success(format!("{}\n", oid(4)).as_bytes()),
                success(format!("{}\n", oid(4)).as_bytes()),
                success(b"origin\0"),
                success(b"refs/heads/feature\0"),
            ]);
        }
        let service = fake_service(responses);
        let outcome = service
            .push(&publish_request(), &CancellationToken::new())
            .unwrap();
        assert!(if definite_success {
            matches!(outcome, PushOutcome::Pushed { .. })
        } else {
            matches!(outcome, PushOutcome::OutcomeUnknown { .. })
        });
        let commands = service.executor.commands.lock().unwrap();
        assert_eq!(commands.len(), if definite_success { 11 } else { 6 });
        assert!(
            commands[5]
                .arguments
                .iter()
                .any(|argument| argument == "push")
        );
        assert!(!commands.iter().any(|command| {
            command
                .arguments
                .iter()
                .any(|argument| argument == "ls-remote")
        }));
    }
}

#[test]
fn successful_push_requires_a_readable_unchanged_source_observation() {
    for (after, reads, peeled) in [
        (
            vec![
                success(b""),
                success(format!("{}\n", oid(5)).as_bytes()),
                success(format!("{}\n", oid(5)).as_bytes()),
            ],
            3,
            Some(oid(5)),
        ),
        (vec![exit(1, b"")], 1, None),
        (vec![Err(unstarted_failure())], 1, None),
        (vec![success(b""), Err(unstarted_failure())], 2, None),
        (
            vec![
                success(b""),
                success(format!("{}\n", oid(4)).as_bytes()),
                Err(unstarted_failure()),
            ],
            3,
            Some(oid(4)),
        ),
    ] {
        let mut responses = vec![
            success(b""),
            success(b""),
            success(format!("{}\n", oid(4)).as_bytes()),
            success(format!("{}\n", oid(4)).as_bytes()),
            success(b"/origin\0"),
            success(b""),
            success(b"/origin\n"),
            success(b"To /origin\n*\trefs/heads/feature:refs/heads/feature\t[new branch]\nDone\n"),
        ];
        responses.extend(after);
        let service = fake_service(responses);
        let outcome = service
            .push(&publish_request(), &CancellationToken::new())
            .unwrap();
        assert!(matches!(
            outcome,
            PushOutcome::OutcomeUnknown {
                failure: MutationFailure::Reconciliation { .. }
            }
        ));
        let commands = service.executor.commands.lock().unwrap();
        assert_eq!(commands.len(), 8 + reads);
        assert!(
            commands[8].arguments.ends_with(
                &[
                    "show-ref",
                    "--verify",
                    "--quiet",
                    "--",
                    "refs/heads/feature"
                ]
                .map(OsString::from)
            )
        );
        if reads >= 2 {
            assert!(commands[9].arguments.ends_with(
                &["show-ref", "--verify", "--hash", "--", "refs/heads/feature"].map(OsString::from)
            ));
        }
        if let Some(oid) = peeled {
            assert!(
                commands[10]
                    .arguments
                    .iter()
                    .any(|argument| argument == "rev-parse")
            );
            assert!(
                commands[10]
                    .arguments
                    .contains(&OsString::from(format!("{oid}^{{commit}}")))
            );
        }
    }
}

#[test]
fn remote_ref_parser_refuses_malformed_or_duplicate_exact_records() {
    let requested = RemoteSideRef::parse("refs/heads/main").unwrap();
    for bytes in [
        b"missing-tab\n".to_vec(),
        format!("{}\t\n", oid(1)).into_bytes(),
        b"not-an-object\trefs/heads/main\n".to_vec(),
        format!("{}\trefs/heads/main\textra\n", oid(1)).into_bytes(),
        format!("{}\trefs/heads/main\n{}\trefs/heads/main\n", oid(1), oid(2)).into_bytes(),
    ] {
        assert!(matches!(
            parse_remote_ref_oid(&bytes, &requested),
            Err(RepositoryError::InvalidOutput { .. })
        ));
    }
    assert_eq!(parse_remote_ref_oid(b"", &requested).unwrap(), None);
}

#[test]
fn push_destination_resolution_refuses_ambiguous_framing_and_preserves_path_bytes() {
    use std::os::unix::ffi::OsStrExt;
    let service = fake_service(vec![
        exit(1, b""),
        success(b"/first\0/second\0"),
        success(b""),
        success(b"/rewritten-first\n/rewritten-second\n"),
    ]);
    assert_eq!(
        service.push_destinations(Path::new("/repo"), "origin", &CancellationToken::new()),
        Some(vec![
            OsString::from("/rewritten-first"),
            OsString::from("/rewritten-second")
        ])
    );
    for responses in [
        vec![success(b"/first\n/second\0")],
        vec![
            success(b"/original\0"),
            success(b""),
            success(b"/first\n/second\n"),
        ],
        vec![success(b"\0")],
        vec![
            success(b"/original\0"),
            success(b"UrL./bad\nbase.PushInsteadOf\0"),
        ],
        vec![success(b"/original\0"), success(b"malformed-key-list")],
        vec![
            success(b"/original\0"),
            success(b""),
            success(b"/embedded\0nul\n"),
        ],
    ] {
        let service = fake_service(responses);
        assert!(
            service
                .push_destinations(Path::new("/repo"), "origin", &CancellationToken::new())
                .is_none()
        );
    }
    let service = fake_service(vec![
        success(b"/original\0"),
        success(b""),
        success(b"/non-utf8-\xff\n"),
    ]);
    let destinations = service
        .push_destinations(Path::new("/repo"), "origin", &CancellationToken::new())
        .unwrap();
    assert_eq!(destinations[0].as_os_str().as_bytes(), b"/non-utf8-\xff");
}

#[test]
fn push_endpoint_alias_preserves_bytes_and_appends_bounded_config_entries() {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let service = fake_service(vec![]);
    let endpoint = OsString::from_vec(b"/private=endpoint-\xff.git".to_vec());
    let reference = RemoteSideRef::parse("refs/heads/main").unwrap();
    let command = service
        .push_endpoint_command(
            Path::new("/repo"),
            &endpoint,
            &reference,
            Some(OsStr::new("2")),
        )
        .unwrap();
    assert_eq!(
        command.environment[OsStr::new("GIT_CONFIG_COUNT")],
        OsString::from("3")
    );
    assert_eq!(
        command.environment[OsStr::new("GIT_CONFIG_KEY_2")].as_bytes(),
        b"url./private=endpoint-\xff.git.insteadOf"
    );
    let marker = &command.environment[OsStr::new("GIT_CONFIG_VALUE_2")];
    assert!(command.arguments.contains(marker));
    assert!(!command.arguments.iter().any(|argument| {
        argument
            .as_bytes()
            .windows(b"private=endpoint".len())
            .any(|part| part == b"private=endpoint")
    }));
    assert!(
        !command
            .environment
            .contains_key(OsStr::new("GIT_CONFIG_KEY_0"))
    );
    assert!(
        !command
            .environment
            .contains_key(OsStr::new("GIT_CONFIG_KEY_1"))
    );
    assert!(
        !command
            .removed_environment
            .iter()
            .any(|name| name.as_bytes().starts_with(b"GIT_CONFIG_"))
    );
    for invalid in [
        OsString::from("-1"),
        OsString::from("not-a-count"),
        OsString::from("2147483647"),
        OsString::from("4294967296"),
        OsString::from_vec(vec![0xff]),
    ] {
        assert!(
            service
                .push_endpoint_command(Path::new("/repo"), &endpoint, &reference, Some(&invalid))
                .is_none()
        );
    }
    let default = service
        .push_endpoint_command(Path::new("/repo"), &endpoint, &reference, None)
        .unwrap();
    assert_eq!(
        default.environment[OsStr::new("GIT_CONFIG_COUNT")],
        OsString::from("1")
    );
}

#[test]
fn push_reconciliation_never_logs_resolved_credentials_or_lookup_stderr() {
    if isolated_logging_test("push_reconciliation_never_logs_resolved_credentials_or_lookup_stderr")
    {
        return;
    }
    const SECRET: &str = "synthetic-secret-for-reconciliation-test";
    let endpoint = format!("https://alice:{SECRET}@example.invalid/repository.git");
    let sensitive_failure = || {
        let mut failure = launched_failure(b"");
        failure.kind = ProcessFailureKind::TimedOut;
        failure.stderr = format!("lookup refused {endpoint}").into_bytes();
        failure.message = endpoint.clone();
        Err(failure)
    };
    let logs = captured_logs(|| {
        for responses in [
            vec![sensitive_failure()],
            vec![
                success(format!("{endpoint}\0").as_bytes()),
                sensitive_failure(),
            ],
            vec![
                success(format!("{endpoint}\0").as_bytes()),
                success(b""),
                sensitive_failure(),
            ],
            vec![
                success(format!("{endpoint}\0").as_bytes()),
                success(b""),
                success(format!("{endpoint}\n").as_bytes()),
                sensitive_failure(),
            ],
            vec![
                success(format!("{endpoint}\0").as_bytes()),
                success(b""),
                success(format!("{endpoint}\n").as_bytes()),
                Ok(ProcessOutput {
                    exit_code: Some(128),
                    signal: None,
                    success: false,
                    stdout: Vec::new(),
                    stderr: endpoint.as_bytes().to_vec(),
                }),
            ],
        ] {
            let service = fake_service(responses);
            let evidence = service.push_evidence(
                Path::new("/repo"),
                "origin",
                &[OsString::from(&endpoint)],
                &RemoteSideRef::parse("refs/heads/main").unwrap(),
                &oid(4),
                None,
                &CancellationToken::new(),
            );
            assert_eq!(evidence, PushEvidence::Unclear);
        }
    });
    assert!(
        !logs.contains(SECRET),
        "resolved credentials must not appear in diagnostics"
    );
    assert!(
        logs.is_empty(),
        "lookup failures remain unknown without exposing their argv or stderr"
    );
}

#[test]
fn a_push_of_a_missing_local_branch_is_not_pushed() {
    let service = fake_service(vec![success(b""), exit(1, b"")]);
    let outcome = service
        .push(&publish_request(), &CancellationToken::new())
        .unwrap();

    assert!(matches!(
        outcome,
        PushOutcome::NotPushed {
            failure: MutationFailure::Rejected { .. }
        }
    ));
}

#[test]
fn branch_publication_remote_honors_explicit_targets_and_never_guesses_between_forks() {
    let branch = ValidatedBranchName::parse("master").unwrap();
    let remote_config = b"remote.origin.url\nhttps://github.com/local/repo.git\0remote.upstream.url\nhttps://github.com/upstream/repo.git\0";
    for (push, default, tracking, expected) in [
        (
            Some("origin"),
            Some("upstream"),
            Some("upstream"),
            Some("origin"),
        ),
        (None, Some("origin"), Some("upstream"), Some("origin")),
        (None, None, Some("upstream"), Some("upstream")),
        (None, None, None, Some("origin")),
        (Some("missing"), None, Some("origin"), None),
        (None, None, Some("."), None),
        // As `gh pr checkout` has it for a pull request from a fork.
        (
            Some("https://github.com/fork/repo.git"),
            None,
            Some("https://github.com/fork/repo.git"),
            Some("https://github.com/fork/repo.git"),
        ),
        (
            Some("https://github.com/fork/repo.git"),
            Some("origin"),
            Some("https://github.com/fork/repo.git"),
            Some("https://github.com/fork/repo.git"),
        ),
        (
            None,
            None,
            Some("https://github.com/fork/repo.git"),
            Some("https://github.com/fork/repo.git"),
        ),
        (
            None,
            Some("origin"),
            Some("git@github.com:fork/repo.git"),
            Some("origin"),
        ),
        (
            Some("https://user:token@github.com/fork/repo.git"),
            None,
            None,
            Some("https://user:token@github.com/fork/repo.git"),
        ),
        (
            None,
            None,
            Some("github-alias:fork/repo.git"),
            Some("github-alias:fork/repo.git"),
        ),
        (Some("/srv/repo.git"), None, Some("origin"), None),
        (Some("file:///srv/repo.git"), None, Some("origin"), None),
    ] {
        let mut config = remote_config.to_vec();
        for (key, value) in [
            ("branch.master.pushremote", push),
            ("remote.pushdefault", default),
            ("branch.master.remote", tracking),
        ] {
            if let Some(value) = value {
                config.extend_from_slice(format!("{key}\n{value}\0").as_bytes());
            }
        }
        let service = fake_service(vec![success(&config)]);
        let remote = service
            .branch_remote(Path::new("/repo"), &branch, &CancellationToken::new())
            .unwrap();
        assert_eq!(remote.as_ref().map(|remote| remote.name.as_str()), expected);
    }
    let service = fake_service(vec![success(b"remote.one.url\nhttps://github.com/one/repo.git\0remote.two.url\nhttps://github.com/two/repo.git\0")]);
    assert!(
        service
            .branch_remote(Path::new("/repo"), &branch, &CancellationToken::new())
            .unwrap()
            .is_none()
    );
}

#[test]
fn the_upstream_push_target_comes_from_branch_configuration() {
    let service = fake_service(vec![success(b"origin\0"), success(b"refs/heads/main\0")]);
    let target = service
        .upstream_push_target(
            Path::new("/repo"),
            &ValidatedBranchName::parse("feature").unwrap(),
            &CancellationToken::new(),
        )
        .unwrap();

    assert_eq!(
        target,
        Some(PushTarget::Upstream {
            remote: "origin".into(),
            remote_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
        })
    );

    let service = fake_service(vec![exit(1, b""), exit(1, b"")]);
    assert_eq!(
        service
            .upstream_push_target(
                Path::new("/repo"),
                &ValidatedBranchName::parse("feature").unwrap(),
                &CancellationToken::new(),
            )
            .unwrap(),
        None
    );
}

#[test]
fn an_unmerged_path_reports_its_index_stages_rather_than_an_added_file() {
    let worktree = tempfile::tempdir().unwrap();
    fs::write(worktree.path().join("conflict.txt"), b"merged by hand\n").unwrap();
    let stages = format!(
        "100644 {} 1\tconflict.txt\0100644 {} 2\tconflict.txt\0100644 {} 3\tconflict.txt\0",
        oid(1),
        oid(2),
        oid(3)
    );
    let mut answers = vec![success(stages.as_bytes())];
    if cfg!(any(feature = "ui", feature = "host")) {
        // Not knowing what the merge is doing hides no side of it.
        answers.push(exit(128, b""));
    }
    answers.extend([
        success(format!("{} blob 5\nbase\n\n", oid(1)).as_bytes()),
        success(format!("{} blob 5\nours\n\n", oid(2)).as_bytes()),
        success(format!("{} blob 7\ntheirs\n\n", oid(3)).as_bytes()),
    ]);
    let service = fake_service(answers);
    let content = service
        .diff(
            &DiffRequest {
                worktree: worktree.path().to_path_buf(),
                basis: DiffBasis::IndexToWorktree,
                path: path("conflict.txt"),
                old_path: None,
            },
            &CancellationToken::new(),
        )
        .unwrap();

    match content {
        DiffContent::Unmerged {
            base,
            ours,
            theirs,
            worktree: working,
            conflict,
        } => {
            assert_eq!(conflict, None);
            assert_eq!(base.text(), Some("base\n"));
            assert_eq!(ours.text(), Some("ours\n"));
            assert_eq!(theirs.text(), Some("theirs\n"));
            assert_eq!(working.text(), Some("merged by hand\n"));
        }
        other => panic!("expected an unmerged comparison, got {other:?}"),
    }
}

#[test]
fn an_untracked_file_compares_against_an_absent_index_side() {
    let worktree = tempfile::tempdir().unwrap();
    fs::write(worktree.path().join("new.txt"), b"fresh\n").unwrap();
    let service = fake_service(vec![success(b"")]);
    let content = service
        .diff(
            &DiffRequest {
                worktree: worktree.path().to_path_buf(),
                basis: DiffBasis::IndexToWorktree,
                path: path("new.txt"),
                old_path: None,
            },
            &CancellationToken::new(),
        )
        .unwrap();

    assert_eq!(
        content,
        DiffContent::Comparison {
            old: DiffSide::Absent,
            new: DiffSide::Text {
                text: "fresh\n".into(),
                bytes: 6,
                executable: false,
            },
            old_label: "Index".into(),
            new_label: "Working tree".into(),
        }
    );
}

/// Both an object's recorded mode and a worktree file's own say whether it
/// can be run, unless Git is told that files don't keep theirs.
#[test]
fn a_text_side_says_whether_its_file_can_be_run() {
    use std::os::unix::fs::PermissionsExt as _;
    let worktree = tempfile::tempdir().unwrap();
    let script = worktree.path().join("run.sh");
    fs::write(&script, b"echo\n").unwrap();
    for (index, disk, kept, shown) in [
        (0o755, 0o644, exit(0, b"true\n"), 0o644),
        (0o644, 0o755, exit(1, b""), 0o755),
        (0o755, 0o644, exit(0, b"false\n"), 0o755),
        (0o644, 0o755, exit(0, b"false\n"), 0o644),
    ] {
        fs::set_permissions(&script, fs::Permissions::from_mode(disk)).unwrap();
        let service = fake_service(vec![
            success(format!("100{index:o} {} 0\trun.sh\0", oid(1)).as_bytes()),
            success(format!("{} blob 5\necho\n\n", oid(1)).as_bytes()),
            kept,
        ]);
        let content = service
            .diff(
                &DiffRequest {
                    worktree: worktree.path().to_path_buf(),
                    basis: DiffBasis::IndexToWorktree,
                    path: path("run.sh"),
                    old_path: None,
                },
                &CancellationToken::new(),
            )
            .unwrap();
        let side = |mode: u32| DiffSide::Text {
            text: "echo\n".into(),
            bytes: 5,
            executable: mode == 0o755,
        };
        assert_eq!(
            content,
            DiffContent::Comparison {
                old: side(index),
                new: side(shown),
                old_label: "Index".into(),
                new_label: "Working tree".into(),
            }
        );
    }
}

#[test]
fn binary_and_submodule_sides_are_reported_as_metadata() {
    let worktree = tempfile::tempdir().unwrap();
    let service = fake_service(vec![success(
        format!("160000 commit {}\tvendor/dep\0", oid(7)).as_bytes(),
    )]);
    let content = service
        .diff(
            &DiffRequest {
                worktree: worktree.path().to_path_buf(),
                basis: DiffBasis::CommitToParent {
                    oid: oid(8),
                    parent: None,
                },
                path: path("vendor/dep"),
                old_path: None,
            },
            &CancellationToken::new(),
        )
        .unwrap();

    match content {
        DiffContent::Comparison {
            old,
            new,
            old_label,
            ..
        } => {
            // A root commit has no parent side at all.
            assert_eq!(old, DiffSide::Absent);
            assert_eq!(old_label, "root commit");
            // The gitlink's object is never read as a blob.
            assert_eq!(new, DiffSide::Submodule { oid: Some(oid(7)) });
        }
        other => panic!("expected a comparison, got {other:?}"),
    }
    assert_eq!(service.executor.commands.lock().unwrap().len(), 1);

    assert_eq!(
        classify_bytes(b"text\n".to_vec(), 0o100_644),
        DiffSide::Text {
            text: "text\n".into(),
            bytes: 5,
            executable: false,
        }
    );
    assert_eq!(
        classify_bytes(b"bin\0ary".to_vec(), 0o100_644),
        DiffSide::Binary { bytes: 7 }
    );
    assert_eq!(
        classify_bytes(b"invalid \xff utf8".to_vec(), 0o100_644),
        DiffSide::InvalidUtf8 { bytes: 14 }
    );
}

#[test]
fn a_head_to_index_diff_uses_the_rename_source_for_the_old_side() {
    let worktree = tempfile::tempdir().unwrap();
    let service = fake_service(vec![
        success(format!("{}\n", oid(9)).as_bytes()),
        success(format!("100644 blob {}\told.txt\0", oid(1)).as_bytes()),
        success(format!("{} blob 4\nold\n\n", oid(1)).as_bytes()),
        success(format!("100644 {} 0\tnew.txt\0", oid(2)).as_bytes()),
        success(format!("{} blob 4\nnew\n\n", oid(2)).as_bytes()),
    ]);
    let content = service
        .diff(
            &DiffRequest {
                worktree: worktree.path().to_path_buf(),
                basis: DiffBasis::HeadToIndex,
                path: path("new.txt"),
                old_path: Some(path("old.txt")),
            },
            &CancellationToken::new(),
        )
        .unwrap();

    let commands = service.executor.commands.lock().unwrap();
    assert_eq!(
        commands[1].arguments,
        vec![
            OsString::from("--literal-pathspecs"),
            OsString::from("-C"),
            OsString::from(worktree.path()),
            OsString::from("-c"),
            OsString::from("core.fsmonitor=false"),
            OsString::from("--no-optional-locks"),
            OsString::from("-c"),
            OsString::from("diff.autoRefreshIndex=false"),
            OsString::from("-c"),
            OsString::from("safe.bareRepository=explicit"),
            OsString::from("ls-tree"),
            OsString::from("-z"),
            OsString::from(oid(9).as_str()),
            OsString::from("--"),
            OsString::from("old.txt"),
        ]
    );
    match content {
        DiffContent::Comparison {
            old_label,
            new_label,
            ..
        } => {
            assert_eq!(old_label, "HEAD");
            assert_eq!(new_label, "Index");
        }
        other => panic!("expected a comparison, got {other:?}"),
    }
}

#[test]
fn an_oversize_object_reports_its_size_without_being_read() {
    let service = fake_service(vec![Err(ProcessFailure {
        kind: ProcessFailureKind::OutputLimit,
        program: "git".into(),
        exit_code: None,
        signal: None,
        stdout: format!("{} blob 99999999\npartial", oid(1)).into_bytes(),
        stderr: Vec::new(),
        message: "stdout exceeded its limit".into(),
        started: true,
    })]);
    let side = service
        .object_side(
            Path::new("/repo"),
            0o100_644,
            &oid(1),
            &CancellationToken::new(),
        )
        .unwrap();

    assert_eq!(side, DiffSide::Oversize { bytes: 99_999_999 });
}

#[test]
fn batch_blobs_survive_newlines_and_nul_bytes_in_content() {
    let payload = format!("{} blob 6\na\0b\nc\n\n{} blob 0\n\n", oid(1), oid(2));
    let blobs = parse_batch_blobs(payload.as_bytes(), "git cat-file --batch").unwrap();
    assert_eq!(
        blobs,
        vec![
            BatchObject::Content(b"a\0b\nc\n".to_vec()),
            BatchObject::Content(Vec::new())
        ]
    );
    assert!(matches!(
        parse_batch_blobs(b"deadbeef blob 10\nshort", "git cat-file --batch"),
        Err(GitParseError::Truncated { .. })
    ));
    assert_eq!(batch_header_size(b"abc blob 42\nxx"), Some(42));
}

/// A blobless or partial clone whose promisor remote is unreachable
/// answers `<oid> missing`, which is Git telling the truth rather than
/// Git malfunctioning. It used to surface as a parse error over the whole
/// read.
#[test]
fn a_missing_object_is_reported_as_unavailable_not_as_malformed_output() {
    let payload = format!("{} missing\n{} blob 2\nhi\n", oid(1), oid(2));
    let objects = parse_batch_blobs(payload.as_bytes(), "git cat-file --batch").unwrap();
    assert_eq!(
        objects,
        vec![BatchObject::Missing, BatchObject::Content(b"hi".to_vec())]
    );

    // A path whose blob Git cannot produce is unreadable, not empty: an
    // empty side would render as a whole-file deletion.
    let service = fake_service(vec![success(format!("{} missing\n", oid(1)).as_bytes())]);
    let side = service
        .object_side(
            Path::new("/repo"),
            0o100_644,
            &oid(1),
            &CancellationToken::new(),
        )
        .unwrap();
    assert!(matches!(side, DiffSide::Unreadable { .. }));
}

#[test]
fn mutation_locks_serialize_one_common_directory_and_release_it() {
    let locks = MutationLocks::new();
    let first = locks.lock(Path::new("/repo/.git"));
    // A different repository never waits on this one.
    let other = locks.lock(Path::new("/other/.git"));
    assert_eq!(locks.tracked_keys(), 2);
    drop(other);

    let contender = locks.clone();
    let entered = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&entered);
    let waiter = thread::spawn(move || {
        let guard = contender.lock(Path::new("/repo/.git"));
        flag.store(true, Ordering::Release);
        drop(guard);
    });
    thread::sleep(Duration::from_millis(50));
    assert!(
        !entered.load(Ordering::Acquire),
        "a second mutation on one common directory must wait"
    );
    drop(first);
    waiter.join().unwrap();
    assert!(entered.load(Ordering::Acquire));
    // Released keys are not retained for the life of the session.
    assert_eq!(locks.tracked_keys(), 0);
}

#[test]
fn a_cancelled_wait_leaves_the_lock_to_the_next() {
    let locks = MutationLocks::new();
    let key = Path::new("/repo/.git");
    let cancellation = CancellationToken::new();
    let first = locks.lock_unless_cancelled(key, &cancellation).unwrap();
    cancellation.cancel();
    assert!(locks.lock_unless_cancelled(key, &cancellation).is_none());
    assert_eq!(locks.tracked_keys(), 1, "its holder's");
    drop(first);
    assert_eq!(locks.tracked_keys(), 0);
    drop(locks.lock(key));
}

#[test]
fn compact_line_counts_only_display_measured_nonzero_sides() {
    assert_eq!(line_change_counts(Some(881), Some(0)), "+881");
    assert_eq!(line_change_counts(Some(0), Some(3)), "−3");
    assert_eq!(line_change_counts(Some(12), Some(4)), "+12 −4");
    assert_eq!(line_change_counts(Some(0), Some(0)), "");
    assert_eq!(line_change_counts(None, None), "");
    assert_eq!(line_change_counts(Some(7), None), "+7");
}

#[test]
fn snapshot_collects_status_counts_files_remotes_and_refs() {
    let worktree = tempfile::tempdir().unwrap();
    let mut status = status_headers();
    status.extend_from_slice(
        b"1 M. N... 100644 100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 src/main.rs\0",
    );
    let untracked: &[(&str, &[u8], Option<u64>)] = &[
        ("empty.txt", b"", Some(0)),
        ("lines.txt", b"first\nsecond\n", Some(2)),
        ("unterminated.txt", b"first\nsecond", Some(2)),
        ("binary.dat", b"first\0second\n", None),
        ("invalid.txt", b"\xff\n", None),
    ];
    for (name, content, _) in untracked {
        fs::write(worktree.path().join(name), content).unwrap();
        status.extend_from_slice(format!("? {name}\0").as_bytes());
    }
    let mut refs = Vec::new();
    refs.extend_from_slice(b"refs/heads/main\0");
    refs.extend_from_slice(oid(1).as_str().as_bytes());
    refs.extend_from_slice(b"\0\0\0*\n");
    let service = fake_service(vec![
        success(&status),
        success(b"H src/main.rs\0H Cargo.toml\0"),
        // No remotes configured.
        exit(1, b""),
        success(&refs),
        no_operation(),
        success(b"4\t1\tsrc/main.rs\0"),
    ]);
    let snapshot = service
        .snapshot(worktree.path(), &CancellationToken::new())
        .unwrap();

    assert_eq!(snapshot.status.entries[0].added_lines, Some(4));
    assert_eq!(snapshot.status.entries[0].removed_lines, Some(1));
    for (name, _, added) in untracked {
        let entry = snapshot
            .status
            .entries
            .iter()
            .find(|entry| entry.path == path(name))
            .unwrap();
        assert_eq!(entry.added_lines, *added, "{name}");
        assert_eq!(entry.removed_lines, added.map(|_| 0), "{name}");
    }
    assert_eq!(
        snapshot.files.paths,
        vec![path("Cargo.toml"), path("src/main.rs")]
    );
    assert_eq!(snapshot.files.tracked_count, 2);
    assert!(snapshot.remotes.is_empty());
    assert_eq!(snapshot.local_refs.len(), 1);
    let commands = service.executor.commands.lock().unwrap();
    assert_eq!(commands.len(), 6);
    assert_eq!(commands[1].arguments.last(), Some(&OsString::from("-z")));
    assert!(commands[5].arguments.contains(&OsString::from("--cached")));
}

#[test]
fn complete_snapshot_skips_numstat_for_areas_without_entries() {
    let worktree = tempfile::tempdir().unwrap();
    let run = |status_extra: &[u8], numstats: Vec<Result<ProcessOutput, ProcessFailure>>| {
        let mut status = status_headers();
        status.extend_from_slice(status_extra);
        let mut outputs = vec![
            success(&status),
            success(b"H a.rs\0"),
            exit(1, b""),
            success(b""),
            no_operation(),
        ];
        outputs.extend(numstats);
        let service = fake_service(outputs);
        let snapshot = service
            .snapshot(worktree.path(), &CancellationToken::new())
            .unwrap();
        let numstat_commands: Vec<bool> = service
            .executor
            .commands
            .lock()
            .unwrap()
            .iter()
            .filter(|command| command.arguments.contains(&OsString::from("--numstat")))
            .map(|command| command.arguments.contains(&OsString::from("--cached")))
            .collect();
        (snapshot, numstat_commands)
    };

    // Clean tree: 0 numstat commands.
    let (_, ran) = run(b"", vec![]);
    assert!(
        ran.is_empty(),
        "clean tree should skip both numstats: {ran:?}"
    );

    // Staged only: only --cached --numstat runs.
    let (_, ran) = run(
        b"1 M. N... 100644 100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 a.rs\0",
        vec![success(b"2\t1\ta.rs\0")],
    );
    assert_eq!(ran, vec![true]);

    // Unstaged only: only unstaged --numstat runs.
    let (_, ran) = run(
        b"1 .M N... 100644 100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 a.rs\0",
        vec![success(b"3\t0\ta.rs\0")],
    );
    assert_eq!(ran, vec![false]);

    // Both staged and unstaged: both run.
    let (_, ran) = run(
        b"1 MM N... 100644 100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 a.rs\0",
        vec![success(b"1\t0\ta.rs\0"), success(b"2\t0\ta.rs\0")],
    );
    assert_eq!(ran, vec![true, false]);
}

#[test]
fn discover_uses_single_rev_parse_and_fast_worktree_root_lookup() {
    use super::test_fixture::git::git;

    struct CountingExecutor {
        commands: Mutex<Vec<Vec<OsString>>>,
    }
    impl ProcessExecutor for CountingExecutor {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            self.commands
                .lock()
                .unwrap()
                .push(command.arguments.clone());
            super::test_fixture::git::IsolatedExecutor.execute(command, cancellation)
        }
    }

    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "-b", "main", "checkout"]);
    let root = directory.path().join("checkout").canonicalize().unwrap();
    git(&root, &["commit", "--allow-empty", "-m", "initial"]);
    git(&root, &["worktree", "add", "-b", "linked", "../linked"]);
    let linked = directory.path().join("linked").canonicalize().unwrap();

    let executor = Arc::new(CountingExecutor {
        commands: Mutex::new(Vec::new()),
    });
    let service = RepositoryService::new("git", Arc::clone(&executor));
    let cancel = CancellationToken::new();

    // Normal worktree discovery: 1 combined rev-parse + 1 --show-toplevel.
    let info = service.discover(&root, &cancel).unwrap();
    assert_eq!(info.worktree_root.as_deref(), Some(root.as_path()));
    assert!(!info.is_bare);
    let rev_parses = executor
        .commands
        .lock()
        .unwrap()
        .iter()
        .filter(|args| args.iter().any(|arg| arg == "rev-parse"))
        .count();
    assert_eq!(
        rev_parses, 2,
        "expected 1 combined discovery rev-parse + 1 show-toplevel"
    );

    // Discovery from linked worktree's `.git` dir uses git_directories fast path
    // in worktree_root_of (no per-worktree `--git-dir` rev-parse loop).
    let linked_info = service.discover(&linked, &cancel).unwrap();
    executor.commands.lock().unwrap().clear();
    let reopened = service.discover(&linked_info.git_dir, &cancel).unwrap();
    assert_eq!(reopened.worktree_root.as_deref(), Some(linked.as_path()));
    assert!(
        executor
            .commands
            .lock()
            .unwrap()
            .iter()
            .all(|args| !(args.iter().any(|a| a == "--git-dir")
                && !args.iter().any(|a| a == "--is-bare-repository"))),
        "worktree_root_of should match via git_directories without per-candidate --git-dir forks"
    );
}

/// Many worktrees change at once after a fetch or a switch of branches.
#[test]
fn snapshots_taken_at_once_share_the_git_processes_beside_them() {
    use super::test_fixture::git::{IsolatedExecutor, git};

    #[derive(Default)]
    struct Busiest {
        running: Mutex<usize>,
        most: Mutex<usize>,
    }
    impl ProcessExecutor for Busiest {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            {
                let mut running = self.running.lock().unwrap();
                *running += 1;
                let mut most = self.most.lock().unwrap();
                *most = (*most).max(*running);
            }
            let output = IsolatedExecutor.execute(command, cancellation);
            *self.running.lock().unwrap() -= 1;
            output
        }
    }

    const SNAPSHOTS: usize = 6;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    git(&root, &["init", "-b", "main"]);
    fs::write(root.join("one.txt"), "one\n").unwrap();
    git(&root, &["add", "one.txt"]);
    git(&root, &["commit", "-m", "initial"]);
    let executor = Arc::new(Busiest::default());
    let service = RepositoryService::new("git", Arc::clone(&executor));
    let together = std::sync::Barrier::new(SNAPSHOTS);
    std::thread::scope(|scope| {
        for _ in 0..SNAPSHOTS {
            scope.spawn(|| {
                together.wait();
                let snapshot = service.snapshot(&root, &CancellationToken::new()).unwrap();
                assert_eq!(snapshot.files.tracked_count, 1);
            });
        }
    });
    let most = *executor.most.lock().unwrap();
    assert!(most <= SNAPSHOTS + side_reads::SIDE_READS, "{most}");
}

#[test]
fn snapshot_without_files_reads_index_count_without_ls_files() {
    use super::test_fixture::git::git;

    struct RecordingExecutor {
        commands: Mutex<Vec<Vec<OsString>>>,
    }
    impl ProcessExecutor for RecordingExecutor {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            self.commands
                .lock()
                .unwrap()
                .push(command.arguments.clone());
            super::test_fixture::git::IsolatedExecutor.execute(command, cancellation)
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    git(&root, &["init", "-b", "main"]);
    fs::write(root.join("one.txt"), "one\n").unwrap();
    fs::write(root.join("two.txt"), "two\n").unwrap();
    git(&root, &["add", "one.txt", "two.txt"]);
    git(&root, &["commit", "-m", "initial"]);

    let executor = Arc::new(RecordingExecutor {
        commands: Mutex::new(Vec::new()),
    });
    let service = RepositoryService::new("git", Arc::clone(&executor));
    let cancel = CancellationToken::new();
    let racy_after = std::time::SystemTime::now() + Duration::from_secs(1);

    let SnapshotRead::Changed {
        snapshot,
        digest: Some(digest_without_files),
    } = service
        .snapshot_settled_before_with_files(
            &root,
            SnapshotOptions::default(),
            None,
            false,
            racy_after,
            &cancel,
        )
        .unwrap()
    else {
        panic!("expected changed snapshot");
    };
    assert_eq!(snapshot.files.tracked_count, 2);
    assert!(snapshot.files.paths.is_empty());
    assert!(
        !executor
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|args| args.iter().any(|arg| arg == "ls-files")),
        "include_files=false should read tracked_count from .git/index without running ls-files"
    );

    // Repeating with include_files=false returns Unchanged.
    let repeat = service
        .snapshot_settled_before_with_files(
            &root,
            SnapshotOptions::default(),
            Some(&digest_without_files),
            false,
            racy_after,
            &cancel,
        )
        .unwrap();
    assert_eq!(repeat, SnapshotRead::Unchanged);

    // Switching to include_files=true must NOT treat the prior files=false
    // digest as Unchanged, and must return the full file list.
    let SnapshotRead::Changed { snapshot: full, .. } = service
        .snapshot_settled_before_with_files(
            &root,
            SnapshotOptions::default(),
            Some(&digest_without_files),
            true,
            racy_after,
            &cancel,
        )
        .unwrap()
    else {
        panic!("switching from files=false to files=true must return Changed");
    };
    assert_eq!(full.files.tracked_count, 2);
    assert_eq!(full.files.paths, vec![path("one.txt"), path("two.txt")]);
}

#[test]
fn untracked_counts_refuse_unsafe_nonregular_and_oversize_paths() {
    use std::os::unix::fs::symlink;

    let worktree = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret.txt"), b"secret\n").unwrap();
    symlink(outside.path(), worktree.path().join("link")).unwrap();
    symlink(
        outside.path().join("secret.txt"),
        worktree.path().join("direct"),
    )
    .unwrap();
    fs::create_dir(worktree.path().join("nested-repository")).unwrap();
    fs::File::create(worktree.path().join("large"))
        .unwrap()
        .set_len(MAX_DIFF_SIDE_BYTES + 1)
        .unwrap();
    let mut status = parse_status(
        b"# branch.oid (initial)\0# branch.head main\0? link/secret.txt\0? direct\0? nested-repository/\0? large\0? vanished\0",
    )
    .unwrap();
    measure_untracked(
        worktree.path(),
        &mut status.entries,
        &CancellationToken::new(),
    );
    for entry in status.entries {
        assert_eq!(entry.added_lines, None, "{}", entry.path);
        assert_eq!(entry.removed_lines, None, "{}", entry.path);
    }
}

#[test]
fn untracked_counts_obey_read_budget_and_cancellation() {
    let worktree = tempfile::tempdir().unwrap();
    fs::write(worktree.path().join("text"), b"one\ntwo").unwrap();
    let root = fs_safety::Root::open(worktree.path()).unwrap();
    let cancellation = CancellationToken::new();
    let mut bytes = Vec::new();
    let mut remaining = 4;
    assert_eq!(
        untracked_line_count(
            &root,
            &path("text"),
            &cancellation,
            &mut remaining,
            &mut bytes
        ),
        None
    );
    remaining = 16;
    assert_eq!(
        untracked_line_count(
            &root,
            &path("text"),
            &cancellation,
            &mut remaining,
            &mut bytes
        ),
        Some(2)
    );
    assert_eq!(remaining, 9);
    cancellation.cancel();
    assert_eq!(
        untracked_line_count(
            &root,
            &path("text"),
            &cancellation,
            &mut remaining,
            &mut bytes
        ),
        None
    );
    assert_eq!(remaining, 9);
}

/// `git ls-files -o` lists *others*, i.e. untracked files. The combined
/// listing is what the file tree wants — it shows untracked files — but
/// counting all of it as tracked claimed one extra tracked file for every
/// untracked one, which is how "6 files tracked" appeared beside a
/// `git ls-files` that returned five.
#[test]
fn a_snapshot_counts_only_the_files_git_tracks() {
    let mut status = status_headers();
    status.extend_from_slice(b"? new.txt\0");
    let service = fake_service(vec![
        success(&status),
        success(b"? new.txt\0H Cargo.toml\0H src/main.rs\0"),
        // No remotes configured.
        exit(1, b""),
        success(b""),
        no_operation(),
        success(b""),
        success(b""),
    ]);
    let snapshot = service
        .snapshot(Path::new("/repo"), &CancellationToken::new())
        .unwrap();

    // The tree still shows the untracked file.
    assert_eq!(
        snapshot.files.paths,
        vec![path("Cargo.toml"), path("new.txt"), path("src/main.rs")]
    );
    assert_eq!(snapshot.files.tracked_count, 2);
    assert_eq!(snapshot.status.dirty.untracked, 1);
}

/// The reads past the listing are what an unchanged worktree is spared:
/// both numstat walks, and with them every untracked file's contents.
#[test]
fn an_unchanged_snapshot_runs_only_the_listing_reads() {
    let mut status = status_headers();
    status.extend_from_slice(b"? new.txt\0");
    let listing = || {
        vec![
            success(&status),
            success(b"? new.txt\0H Cargo.toml\0"),
            exit(1, b""),
            success(b""),
            // No operation in progress.
            no_operation(),
        ]
    };
    // An empty worktree: the listed file is absent, so nothing is racy.
    let worktree = tempfile::tempdir().unwrap();
    let mut outputs = listing();
    outputs.extend([success(b""), success(b"")]);
    let read = fake_service(outputs)
        .snapshot_if_changed(
            worktree.path(),
            SnapshotOptions::default(),
            None,
            &CancellationToken::new(),
        )
        .unwrap();
    let SnapshotRead::Changed {
        digest: Some(digest),
        ..
    } = read
    else {
        panic!("an absent path is not racy: {read:?}");
    };

    let executor = Arc::new(FakeExecutor::with_outputs(listing()));
    let read = RepositoryService::new("git", Arc::clone(&executor))
        .snapshot_if_changed(
            worktree.path(),
            SnapshotOptions::default(),
            Some(&digest),
            &CancellationToken::new(),
        )
        .unwrap();
    assert_eq!(read, SnapshotRead::Unchanged);
    let commands = executor.commands.lock().unwrap();
    assert_eq!(commands.len(), 5);
    assert!(
        commands
            .iter()
            .all(|command| !command.arguments.contains(&OsString::from("--numstat"))),
        "{commands:?}"
    );
}

#[test]
fn working_files_are_classified_by_tag_and_counted_once_per_path() {
    // An unmerged path arrives once per index stage, and `S` is an index
    // entry marked skip-worktree, which is tracked like any other.
    let files =
        parse_working_files(b"M c.txt\0M c.txt\0M c.txt\0? u.txt\0S skipped.txt\0").unwrap();

    assert_eq!(
        files.paths,
        vec![path("c.txt"), path("skipped.txt"), path("u.txt")]
    );
    assert_eq!(files.tracked_count, 2);
    assert_eq!(files.untracked, [2]);
}

#[test]
fn a_working_file_record_without_a_status_tag_is_rejected() {
    // Without `-t` the record is the bare path, and reading its first byte
    // as a tag would silently truncate every filename by two characters.
    assert!(parse_working_files(b"untagged.txt\0").is_err());
    assert!(parse_working_files(b"H\0").is_err());
    assert!(parse_working_files(b"H \0").is_err());

    // Only the tag and its separator are stripped; the path stays exact.
    let files = parse_working_files(b"H sp ace.txt\0").unwrap();
    assert_eq!(files.paths, vec![path("sp ace.txt")]);
    assert_eq!(files.tracked_count, 1);
}

#[test]
fn index_paths_collapse_conflict_stages_and_flag_gitlinks() {
    let blob = "0123456789012345678901234567890123456789";
    let index = [
        format!("100644 {blob} 1\tconflict.rs"),
        format!("100644 {blob} 2\tconflict.rs"),
        format!("100644 {blob} 3\tconflict.rs"),
        format!("100644 {blob} 0\tsrc/main.rs"),
        format!("160000 {blob} 0\tvendor/library"),
    ]
    .map(|entry| entry + "\0")
    .concat();
    let index = parse_index_paths(index.as_bytes()).unwrap();
    assert_eq!(
        index.paths,
        ["conflict.rs", "src/main.rs", "vendor/library"]
            .map(|path| RepoPath::from_bytes(path.as_bytes()).unwrap())
    );
    assert!(index.gitlinks);
    assert!(!parse_index_paths(b"").unwrap().gitlinks);
}

/// `git status` rewrites `.git/index` whenever it finds the stat cache
/// stale, and `git diff` against the working tree rewrites it whatever the
/// optional-lock setting says. The card's freshness poll sees either write
/// as a change and asks for another state read, which runs both commands
/// again: an idle window spinning Git processes by the hundred. Both
/// suppressions therefore belong on every read — and on no mutation, which
/// is entitled to the index lock and to the refresh.
#[test]
fn every_read_declines_the_index_lock_and_the_index_refresh() {
    let service = fake_service(Vec::new());
    let worktree = PathBuf::from("/repo");
    let reads = [
        service.status_command(&worktree),
        service.numstat_command(&worktree, false),
        service.numstat_command(&worktree, true),
        service.working_files_command(&worktree),
        service.remotes_command(&worktree),
        service.refs_command(&worktree),
        service.worktree_list_command(&worktree),
        service.worktree_root_command(&worktree),
        service.history_command(&worktree, &oid(2), 0, None),
    ];
    let mutations = [
        service
            .stage_command(&worktree, &[path("new.txt")])
            .unwrap(),
        service.push_command(&publish_request()).unwrap(),
    ];

    for command in &reads {
        let lock = command
            .arguments
            .iter()
            .position(|argument| argument == OsStr::new("--no-optional-locks"))
            .unwrap_or_else(|| panic!("{:?} takes the index lock", command.arguments));
        let refresh = command
            .arguments
            .iter()
            .position(|argument| argument == OsStr::new("diff.autoRefreshIndex=false"))
            .unwrap_or_else(|| panic!("{:?} refreshes the index", command.arguments));
        // Git accepts a global option only ahead of the subcommand, so both
        // have to sit in the global option block rather than anywhere in
        // the argv.
        assert_eq!(command.arguments[refresh - 1], OsString::from("-c"));
        assert!(lock < refresh);
        assert!(
            refresh <= 7,
            "the index-refresh suppression left the global option block: {:?}",
            command.arguments
        );
    }
    for command in &mutations {
        assert!(
            !command
                .arguments
                .contains(&OsString::from("--no-optional-locks")),
            "{:?} must be allowed the index lock",
            command.arguments
        );
        assert!(
            !command
                .arguments
                .contains(&OsString::from("diff.autoRefreshIndex=false")),
            "{:?} must be allowed to refresh the index",
            command.arguments
        );
    }
}

/// Subscriber interest is cached across threads. Give logging assertions
/// their own process so other tests cannot change the active dispatcher set.
fn isolated_logging_test(name: &str) -> bool {
    const CHILD: &str = "CAGENTS_REPOSITORY_LOGGING_TEST";
    if std::env::var(CHILD).as_deref() == Ok(name) {
        return false;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("repository::tests::{name}"),
            "--nocapture",
        ])
        .env(CHILD, name)
        .output()
        .expect("start isolated logging test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "isolated logging test {name} failed: {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    true
}

/// Collects one subscriber's output so a test can read what was logged.
#[derive(Clone)]
struct LogSink(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogSink {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Runs `body` with every log line captured, on this thread only.
fn captured_logs(body: impl FnOnce()) -> String {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let writer = sink.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || LogSink(writer.clone()))
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .finish();
    crate::test_tracing::with_thread_subscriber(subscriber, body);
    String::from_utf8(sink.lock().unwrap().clone()).expect("UTF-8 log output")
}

/// A whole run under `RUST_LOG=cagents=trace` produced no `cagents::` line
/// at all, so the `git: process exited with status 128` banner named
/// neither the command that failed nor Git's own reason for failing.
/// Attributing it needed a shim on `PATH`. Every failure now carries its
/// argv, its status and Git's message.
#[test]
fn a_failing_git_command_is_logged_with_its_argv_status_and_reason() {
    if isolated_logging_test("a_failing_git_command_is_logged_with_its_argv_status_and_reason") {
        return;
    }
    let refusal = Ok(ProcessOutput {
        exit_code: Some(128),
        signal: None,
        success: false,
        stdout: Vec::new(),
        stderr: b"fatal: this operation must be run in a work tree\n".to_vec(),
    });
    let logs = captured_logs(|| {
        let service = fake_service(vec![refusal]);
        service
            .discover(Path::new("/repo/.git"), &CancellationToken::new())
            .expect_err("a refused query is a failure");
    });

    assert!(logs.contains("git command failed"), "{logs}");
    assert!(logs.contains("--is-bare-repository"), "{logs}");
    assert!(logs.contains("128"), "{logs}");
    assert!(logs.contains("must be run in a work tree"), "{logs}");
}

/// Superseding an in-flight read is how this application refreshes, so a
/// cancellation is routine rather than a fault. Logging one would bury the
/// failures worth reading under the noise of ordinary typing.
#[test]
fn a_cancelled_git_command_is_not_logged_as_a_failure() {
    if isolated_logging_test("a_cancelled_git_command_is_not_logged_as_a_failure") {
        return;
    }
    let cancelled = ProcessFailure {
        kind: ProcessFailureKind::Cancelled,
        program: "git".into(),
        exit_code: None,
        signal: None,
        stdout: Vec::new(),
        stderr: b"cancelled".into(),
        message: "cancelled".into(),
        started: true,
    };
    let logs = captured_logs(|| {
        let service = fake_service(vec![Err(cancelled)]);
        service
            .discover(Path::new("/repo"), &CancellationToken::new())
            .expect_err("a cancelled query is an error");
    });

    assert!(logs.is_empty(), "{logs}");
}

/// Runs Git and keeps the global options of each command, up to its
/// subcommand.
#[derive(Default)]
struct GlobalOptions(Mutex<Vec<Vec<String>>>);

impl ProcessExecutor for GlobalOptions {
    fn execute(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        self.0.lock().unwrap().push(global_options(command));
        super::test_fixture::git::IsolatedExecutor.execute(command, cancellation)
    }
}

fn global_options(command: &CommandSpec) -> Vec<String> {
    let mut options = Vec::new();
    let mut arguments = command
        .arguments
        .iter()
        .map(|argument| argument.to_string_lossy());
    while let Some(option) = arguments
        .next()
        .filter(|argument| argument.starts_with('-'))
    {
        let value = matches!(&*option, "-c" | "-C").then(|| arguments.next().unwrap());
        options.push(value.unwrap_or(option).into_owned());
    }
    options
}

/// The value Git uses for `setting`: the last one given.
fn effective<'a>(options: &'a [String], setting: &str) -> Option<&'a str> {
    options
        .iter()
        .rev()
        .find_map(|option| option.strip_prefix(setting)?.strip_prefix('='))
}

#[test]
fn reads_carry_the_conservative_settings_and_changes_keep_their_own() {
    let service = fake_service(vec![exit(0, b"")]);
    let worktree = Path::new("/repo");
    assert!(
        !service
            .has_staged_changes(worktree, &CancellationToken::new())
            .unwrap()
    );
    let staged = service.executor.commands.lock().unwrap().pop().unwrap();
    let (old, new) = (oid(1), oid(2));
    let diffs = [
        staged,
        service.numstat_command(worktree, false),
        service.numstat_command(worktree, true),
        service.range_diff_command(worktree, Some(&old), &new, "--numstat"),
        service.range_diff_command(worktree, None, &new, "--name-status"),
    ];
    for diff in &diffs {
        for flag in git_read::PLAIN_DIFF {
            assert!(
                diff.arguments.contains(&OsString::from(flag)),
                "{:?}",
                diff.arguments
            );
        }
    }
    let mut reads = service.discovery_commands(worktree);
    reads.extend(diffs);
    reads.extend([
        service.worktree_root_command(worktree),
        service.worktree_list_command(worktree),
        service.status_command(worktree),
        service.working_files_command(worktree),
        service.remotes_command(worktree),
        service.refs_command(worktree),
        service.check_ref_format_command(worktree, "main"),
        service.git_literal_read(worktree, ["show", "HEAD:file"]),
        service.git_read_anywhere(worktree, ["ls-files"]),
    ]);
    for read in reads {
        let options = global_options(&read);
        assert_eq!(
            effective(&options, "safe.bareRepository"),
            Some("explicit"),
            "{options:?}"
        );
        assert_eq!(
            effective(&options, "core.fsmonitor"),
            Some("false"),
            "{options:?}"
        );
        assert!(
            options.iter().any(|option| option == "--no-optional-locks"),
            "{options:?}"
        );
    }

    for change in [
        service.git_mutation(worktree, ["commit"]),
        service.git_literal_mutation(worktree, ["add", "file"]),
    ] {
        let options = global_options(&change);
        assert_eq!(
            effective(&options, "safe.bareRepository"),
            None,
            "{options:?}"
        );
        assert_eq!(
            effective(&options, "core.fsmonitor"),
            Some("false"),
            "{options:?}"
        );
    }
}

#[test]
fn a_hook_finds_a_tool_only_the_shells_path_names() {
    use super::test_fixture::git::git;
    static TOOLS: std::sync::OnceLock<OsString> = std::sync::OnceLock::new();
    let directory = crate::test_fixture::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let tools = root.join("tools");
    let repository = root.join("repository");
    fs::create_dir(&tools).unwrap();
    git(&root, &["init", "-b", "main", "repository"]);
    git(&repository, &["config", "user.name", "Test"]);
    git(
        &repository,
        &["config", "user.email", "test@example.invalid"],
    );
    git(&repository, &["config", "commit.gpgsign", "false"]);
    let hooks = repository.join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    git(
        &repository,
        &["config", "core.hooksPath", hooks.to_str().unwrap()],
    );
    for (program, script) in [
        (tools.join("cagents-fixture-linter"), "#!/bin/sh\nexit 0\n"),
        (
            hooks.join("pre-commit"),
            "#!/bin/sh\nexec cagents-fixture-linter\n",
        ),
    ] {
        crate::test_fixture::write_script(&program, script).unwrap();
    }
    let own = std::env::var_os("PATH").unwrap();
    let path = std::env::join_paths(std::env::split_paths(&own).chain([tools])).unwrap();
    TOOLS.set(path).unwrap();

    let commit = |service: &RepositoryService| {
        service.run_checked(
            &service.git_mutation(&repository, ["commit", "--allow-empty", "-m", "first"]),
            &CancellationToken::new(),
        )
    };
    // A shell that hasn't answered changes nothing.
    let mut service = RepositoryService::new("git", Arc::new(SystemProcessExecutor));
    let name = OsString::from("PATH");
    let environment = service.git_mutation(&repository, ["commit"]).environment;
    assert!(!environment.contains_key(&name));
    assert!(commit(&service).is_err());

    service.tool_path = || TOOLS.get().cloned();
    commit(&service).unwrap();
    let read = service.git_read(&repository, ["status"]);
    assert!(!read.environment.contains_key(&name));
}

#[test]
fn a_bare_project_with_worktrees_reads_as_it_was_opened() {
    use super::test_fixture::git::{git, git_output};
    let directory = crate::test_fixture::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    git(&root, &["init", "-b", "main", "source"]);
    let source = root.join("source");
    fs::write(source.join("file"), "one\n").unwrap();
    git(&source, &["add", "file"]);
    git(&source, &["commit", "-m", "initial"]);
    git(&root, &["clone", "--bare", "source", "project.git"]);
    let project = root.join("project.git");
    git(&project, &["worktree", "add", "-b", "topic", "../topic"]);
    let topic = root.join("topic");
    fs::create_dir(topic.join("folder")).unwrap();
    fs::write(topic.join("file"), "one\ntwo\n").unwrap();
    fs::write(topic.join("folder/new"), "new\n").unwrap();

    let service = RepositoryService::new("git", Arc::new(GlobalOptions::default()));
    let cancellation = CancellationToken::new();
    let opened = service.discover(&project, &cancellation).unwrap();
    assert!(opened.is_bare);
    assert_eq!(opened.common_dir, project);
    let checkout = service.discover(&topic, &cancellation).unwrap();
    assert_eq!(checkout.id, opened.id);
    assert_eq!(checkout.common_dir, project);
    assert_eq!(checkout.worktree_root.as_deref(), Some(topic.as_path()));
    assert_eq!(
        service
            .list_worktrees(&project, &cancellation)
            .unwrap()
            .into_iter()
            .map(|worktree| worktree.path)
            .collect::<Vec<_>>(),
        [project.clone(), topic.clone()]
    );
    let refs = service
        .run_checked(&service.refs_command(&project), &cancellation)
        .unwrap();
    assert!(String::from_utf8_lossy(&refs.stdout).contains("refs/heads/topic"));
    let numstat = service
        .run_checked(&service.numstat_command(&topic, false), &cancellation)
        .unwrap();
    assert_eq!(numstat.stdout, b"1\t0\tfile\0");
    let status = service
        .run_checked(&service.status_command(&topic), &cancellation)
        .unwrap();
    assert!(String::from_utf8_lossy(&status.stdout).contains("folder/new"));
    assert_eq!(
        git_output(&topic, &["rev-parse", "HEAD"]),
        git_output(&source, &["rev-parse", "HEAD"])
    );

    // Only the project itself, which the person named, is accepted bare.
    for options in service.executor.0.lock().unwrap().iter() {
        let expected = if options.iter().any(|option| Path::new(option) == topic) {
            "explicit"
        } else {
            "all"
        };
        assert_eq!(
            effective(options, "safe.bareRepository"),
            Some(expected),
            "{options:?}"
        );
    }
}

#[test]
fn an_opened_file_belongs_to_its_checkout_but_not_to_a_bare_repository() {
    use super::test_fixture::git::{git, service};
    let directory = crate::test_fixture::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    git(&root, &["init", "-b", "main", "checkout"]);
    let checkout = root.join("checkout");
    git(&checkout, &["commit", "--allow-empty", "-m", "initial"]);
    git(&checkout, &["worktree", "add", "-b", "linked", "../linked"]);
    git(&checkout, &["init", "--bare", "-b", "main", "stored.git"]);
    let (linked, stored) = (root.join("linked"), checkout.join("stored.git"));
    fs::create_dir(linked.join("folder")).unwrap();

    let service = service();
    let cancellation = CancellationToken::new();
    let root_of = |folder: &Path| {
        service
            .discover_file_worktree_root(folder, &cancellation)
            .ok()
            .flatten()
    };
    assert_eq!(root_of(&checkout), Some(checkout.clone()));
    assert_eq!(root_of(&linked.join("folder")), Some(linked));
    assert_eq!(root_of(&checkout.join(".git")), Some(checkout.clone()));
    assert_eq!(root_of(&stored), None);
    // Opened itself, it is still a project.
    assert!(service.discover(&stored, &cancellation).unwrap().is_bare);
}

#[test]
fn streaming_status_parser_caps_forty_thousand_untracked_and_preserves_tracked_across_chunks() {
    let mut raw = Vec::new();
    raw.extend_from_slice(
        b"# branch.oid 0123456789abcdef0123456789abcdef01234567\0\
          # branch.head main\0\
          1 .M N... 100644 100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 src/tracked.rs\0\
          2 R. N... 100644 100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 R100 src/new_name.rs\0src/old_name.rs\0",
    );
    let total_untracked = 40_000usize;
    for index in 0..total_untracked {
        raw.extend_from_slice(format!("? gen/dir/file_{index:05}.txt\0").as_bytes());
    }

    // Feed through tiny odd-sized chunks to exercise boundary handling across
    // headers, `1` records, `2` rename+source pairs, and `?` overflow entries.
    let mut parser = StatusStreamParser::new();
    let mut stopped_early = false;
    for chunk in raw.chunks(17) {
        if parser.push_chunk(chunk) == StreamControl::Stop {
            stopped_early = true;
            break;
        }
    }
    assert!(
        !stopped_early,
        "40k paths (~1.1 MiB) fit under overflow byte cap"
    );
    let (status, _) = parser.finish(stopped_early).unwrap();
    assert!(status.untracked_overflow);
    assert!(!status.untracked_omitted);
    assert!(!status.untracked_overflow_at_least);
    assert_eq!(
        status.untracked_overflow_count,
        (total_untracked - MAX_UNTRACKED_ENTRIES) as u64
    );
    assert_eq!(status.dirty.staged, 1);
    assert_eq!(status.dirty.unstaged, 1);
    assert_eq!(status.dirty.untracked, total_untracked as u32);
    assert_eq!(
        status.area(ChangeArea::Untracked).count(),
        MAX_UNTRACKED_ENTRIES
    );
    assert_eq!(
        status
            .area(ChangeArea::Unstaged)
            .next()
            .unwrap()
            .path
            .as_os_str(),
        "src/tracked.rs"
    );
    let renamed = status.area(ChangeArea::Staged).next().unwrap();
    assert_eq!(renamed.path.as_os_str(), "src/new_name.rs");
    assert_eq!(
        renamed.old_path.as_ref().map(RepoPath::as_os_str),
        Some(std::ffi::OsStr::new("src/old_name.rs"))
    );
    assert_eq!(
        status
            .area(ChangeArea::Untracked)
            .next()
            .unwrap()
            .path
            .as_os_str(),
        "gen/dir/file_00000.txt"
    );
    assert_eq!(
        status
            .area(ChangeArea::Untracked)
            .last()
            .unwrap()
            .path
            .as_os_str(),
        std::ffi::OsStr::new(&format!(
            "gen/dir/file_{:05}.txt",
            MAX_UNTRACKED_ENTRIES - 1
        ))
    );
}

#[test]
fn oversized_untracked_status_streams_capped_snapshot_instead_of_error() {
    use super::test_fixture::git::git;

    /// Streams >20 MiB of valid porcelain-v2 status output (exceeding the 16 MiB
    /// `DEFAULT_STDOUT_LIMIT`) through a real OS pipe via `SystemProcessExecutor`.
    struct OversizedUntrackedStream;

    impl ProcessExecutor for OversizedUntrackedStream {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            super::test_fixture::git::IsolatedExecutor.execute(command, cancellation)
        }

        fn execute_streaming_stdout(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
            on_stdout: &mut dyn FnMut(&[u8]) -> StreamControl,
        ) -> Result<StreamedProcessOutput, ProcessFailure> {
            if command
                .arguments
                .iter()
                .any(|arg| arg == "--untracked-files=all")
            {
                let producer = CommandSpec::new("/usr/bin/python3")
                    .args([
                        "-c",
                        "import sys; w = sys.stdout.buffer.write; \
                         w(b'# branch.oid 0123456789abcdef0123456789abcdef01234567\\x00# branch.head main\\x00'); \
                         w(b'1 .M N... 100644 100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 tracked.txt\\x00'); \
                         chunk = b''.join(f'? deeply/nested/generated/output/dir/file_{i:06d}.txt\\x00'.encode() for i in range(1000)); \
                         [w(chunk) for _ in range(450)]",
                    ])
                    .output_limits(command.stdout_limit, command.stderr_limit)
                    .timeout(Duration::from_secs(15));
                return SystemProcessExecutor.execute_streaming_stdout(
                    &producer,
                    cancellation,
                    on_stdout,
                );
            }
            super::test_fixture::git::IsolatedExecutor.execute_streaming_stdout(
                command,
                cancellation,
                on_stdout,
            )
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    git(root, &["init", "-b", "main"]);
    fs::write(root.join("tracked.txt"), "one\n").unwrap();
    git(root, &["add", "tracked.txt"]);
    git(root, &["commit", "-m", "first"]);
    fs::write(root.join("tracked.txt"), "two\n").unwrap();

    let service = RepositoryService::new("git", Arc::new(OversizedUntrackedStream));
    let snapshot = service
        .snapshot(root, &CancellationToken::new())
        .expect("oversized >20 MiB untracked status must yield a capped snapshot, not an error");
    assert!(snapshot.status.untracked_overflow);
    assert!(!snapshot.status.untracked_omitted);
    assert!(
        snapshot.status.untracked_overflow_at_least,
        "stream should stop at the 16 MiB overflow byte limit with at_least=true"
    );
    assert!(snapshot.status.untracked_overflow_count > 100_000);
    assert_eq!(snapshot.status.dirty.unstaged, 1);
    assert_eq!(
        snapshot.status.area(ChangeArea::Untracked).count(),
        MAX_UNTRACKED_ENTRIES
    );
    assert_eq!(
        snapshot
            .status
            .area(ChangeArea::Unstaged)
            .next()
            .unwrap()
            .path
            .as_os_str(),
        "tracked.txt"
    );
}

#[test]
fn real_git_repo_caps_twelve_thousand_untracked_files_while_keeping_tracked_changes() {
    use super::test_fixture::git::{git, service};

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    git(root, &["init", "-b", "main"]);
    fs::write(root.join("tracked.txt"), "one\n").unwrap();
    git(root, &["add", "tracked.txt"]);
    git(root, &["commit", "-m", "first"]);
    fs::write(root.join("tracked.txt"), "two\n").unwrap();

    let generated = root.join("gen");
    fs::create_dir(&generated).unwrap();
    let total_untracked = MAX_UNTRACKED_ENTRIES + 2_000;
    for index in 0..total_untracked {
        fs::File::create(generated.join(format!("f_{index:05}.txt"))).unwrap();
    }

    let snapshot = service()
        .snapshot(root, &CancellationToken::new())
        .expect("real 12k-file worktree must cap untracked cleanly");
    assert!(snapshot.status.untracked_overflow);
    assert!(!snapshot.status.untracked_omitted);
    assert!(!snapshot.status.untracked_overflow_at_least);
    assert_eq!(snapshot.status.untracked_overflow_count, 2_000);
    assert_eq!(snapshot.status.dirty.unstaged, 1);
    assert_eq!(snapshot.status.dirty.untracked, total_untracked as u32);
    assert_eq!(
        snapshot.status.area(ChangeArea::Untracked).count(),
        MAX_UNTRACKED_ENTRIES
    );
    assert_eq!(
        snapshot
            .status
            .area(ChangeArea::Unstaged)
            .next()
            .unwrap()
            .path
            .as_os_str(),
        "tracked.txt"
    );
}

#[test]
fn streaming_status_parser_is_chunk_boundary_invariant_at_overflow_limit() {
    let mut payload = Vec::new();
    payload.extend_from_slice(b"# branch.oid 0123456789abcdef0123456789abcdef01234567\0");
    payload.extend_from_slice(b"# branch.head main\0");
    payload.extend_from_slice(
        b"1 .M N... 100644 100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 src/tracked.rs\0",
    );
    // Emit enough untracked entries to exceed the 16 MiB overflow byte limit
    // well past MAX_UNTRACKED_ENTRIES.
    let line = b"? deeply/nested/generated/output/dir/chunk_invariant_file_000000.txt\0";
    let needed = MAX_UNTRACKED_ENTRIES + (17 * 1024 * 1024) / line.len();
    for index in 0..needed {
        payload.extend_from_slice(
            format!("? deeply/nested/generated/output/dir/chunk_invariant_file_{index:06}.txt\0")
                .as_bytes(),
        );
    }

    let parse_with = |chunk_size: usize| {
        let mut parser = StatusStreamParser::new();
        let mut stopped = false;
        for chunk in payload.chunks(chunk_size) {
            if parser.push_chunk(chunk) == StreamControl::Stop {
                stopped = true;
                break;
            }
        }
        assert!(stopped, "chunk_size={chunk_size} must stop at 16 MiB limit");
        parser.finish(stopped).expect("overflow parse succeeds")
    };

    let (small_status, small_hash) = parse_with(17);
    let (large_status, large_hash) = parse_with(1024);
    assert!(small_status.untracked_overflow);
    assert!(small_status.untracked_overflow_at_least);
    assert_eq!(
        small_hash, large_hash,
        "status_hash must not depend on OS read chunk size"
    );
    assert_eq!(
        small_status.untracked_overflow_count, large_status.untracked_overflow_count,
        "untracked_overflow_count must not depend on OS read chunk size"
    );
    assert_eq!(small_status.entries, large_status.entries);
}
