use super::*;
use cagents::repository::test_fixture::git::{git, git_output, service};
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

fn named(name: &[u8]) -> RepoPath {
    RepoPath::from_bytes(name).unwrap()
}

fn outcome(worktree: &Path, name: &[u8]) -> MutationOutcome {
    let token = CancellationToken::new();
    add_to_gitignore(&service(), worktree, named(name), None, &token).unwrap()
}

fn added(worktree: &Path, name: &[u8]) {
    assert_eq!(
        outcome(worktree, name),
        MutationOutcome::Applied {
            paths: vec![named(name)]
        }
    );
}

fn refusal(worktree: &Path, name: &[u8]) -> String {
    match outcome(worktree, name) {
        MutationOutcome::NotApplied {
            failure: MutationFailure::Rejected { reason },
        } => reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn repository() -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "-b", "main", "work"]);
    let work = directory.path().join("work");
    (directory, work)
}

/// Git's own reading of the rules: the one file asked for is ignored, and
/// none that a looser pattern would take with it.
#[test]
fn git_ignores_the_file_or_folder_asked_for_and_no_other() {
    let asked: &[&[u8]] = &[
        b"plain.log",
        b"#notes",
        b"!keep",
        b"a b.txt",
        b" leading",
        b"trailing ",
        b"two trailing  ",
        b"*.log",
        b"what?.txt",
        b"[ab].c",
        b"back\\slash",
        b"ends in back\\",
        b"both\\ ",
        b"carriage\r",
        b"mid\rcarriage",
        b"deep/in here/x[1].o",
        b"\xff\xfe.bin",
        b"nested repository",
    ];
    let others: &[&[u8]] = &[
        b"other/plain.log",
        b"other/#notes",
        b"notes",
        b"keep",
        b"trailing",
        b"two trailing ",
        b"whats.txt",
        b"a.c",
        b"backslash",
        b"carriage",
        b"deep/in here/x1.o",
        b"plain.log2",
        b"other/nested repository/f",
    ];
    let starts: [(&str, Option<&[u8]>); 5] = [
        ("none", None),
        ("lf", Some(b"# built\n")),
        ("crlf", Some(b"# built\r\n")),
        ("unended", Some(b"# built")),
        ("crlf unended", Some(b"# built\r\n# more")),
    ];
    for (name, before) in starts {
        let (_directory, work) = repository();
        git(&work, &["init", "nested repository"]);
        for path in asked.iter().chain(others) {
            let path = work.join(std::ffi::OsStr::from_bytes(path));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            if !path.is_dir() {
                fs::write(path, "").unwrap();
            }
        }
        fs::write(work.join("nested repository/f"), "").unwrap();
        for path in asked {
            let rules = work.join(NAME);
            match before {
                Some(before) => fs::write(&rules, before).unwrap(),
                None => drop(fs::remove_file(&rules)),
            }
            added(&work, path);
            let ignored = git_output(
                &work,
                &[
                    "ls-files",
                    "-z",
                    "--others",
                    "--ignored",
                    "--exclude-standard",
                    "--directory",
                ],
            );
            let ignored: Vec<_> = ignored
                .split(|&byte| byte == 0)
                .filter(|path| !path.is_empty())
                .map(|path| path.strip_suffix(b"/").unwrap_or(path))
                .collect();
            assert_eq!(ignored, [*path], "{name}: {}", path.escape_ascii());
        }
    }
}

#[test]
fn the_rules_keep_their_line_endings_and_a_missing_last_one() {
    let (_directory, work) = repository();
    let rules = work.join(NAME);
    let cases: [(&[u8], &[u8]); 8] = [
        (b"", b"/a.log\n"),
        (b"x\n", b"x\n/a.log\n"),
        (b"x", b"x\n/a.log"),
        (b"x\r\n", b"x\r\n/a.log\r\n"),
        (b"x\r\ny", b"x\r\ny\r\n/a.log"),
        // Held already, unless a later rule takes it back.
        (b"/a.log\nx\n", b"/a.log\nx\n"),
        (b"/a.log\r\nx", b"/a.log\r\nx"),
        (b"/a.log\n!*.log\n", b"/a.log\n!*.log\n/a.log\n"),
    ];
    for (before, after) in cases {
        fs::write(&rules, before).unwrap();
        added(&work, b"a.log");
        let written = fs::read(&rules).unwrap();
        assert_eq!(written, after, "{}", before.escape_ascii());
    }
}

#[test]
fn an_existing_file_keeps_its_mode_and_one_that_cannot_be_edited_is_left() {
    let (_directory, work) = repository();
    let rules = work.join(NAME);
    let mode = |mode| fs::set_permissions(&rules, fs::Permissions::from_mode(mode)).unwrap();
    fs::write(&rules, "x\n").unwrap();
    mode(0o640);
    added(&work, b"a.log");
    let metadata = fs::metadata(&rules).unwrap();
    assert_eq!(metadata.permissions().mode() & 0o777, 0o640);

    mode(0o440);
    assert_eq!(refusal(&work, b"b.log"), ".gitignore is read-only.");
    assert_eq!(fs::read(&rules).unwrap(), b"x\n/a.log\n");

    assert!(refusal(&work, b"line\nbreak").contains("line break"));

    fs::remove_file(&rules).unwrap();
    fs::write(work.join("shared"), "x\n").unwrap();
    std::os::unix::fs::symlink("shared", &rules).unwrap();
    assert!(refusal(&work, b"b.log").contains("is a link"));
    assert_eq!(fs::read(work.join("shared")).unwrap(), b"x\n");
}

/// NFS, sshfs and older ZFS have no rename that refuses to replace.
#[test]
fn a_first_gitignore_is_made_without_an_exclusive_rename() {
    let (_directory, work) = repository();
    let _fault = fs_safety::fixture_no_exclusive_rename();
    added(&work, b"a.log");
    assert_eq!(fs::read(work.join(NAME)).unwrap(), b"/a.log\n");
    let mut names: Vec<_> = fs::read_dir(&work)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, [".git", NAME], "nothing temporary is left");
}

#[test]
fn a_nearer_rule_that_still_includes_the_file_is_named() {
    let (_directory, work) = repository();
    fs::create_dir(work.join("sub")).unwrap();
    fs::write(work.join("sub/keep.log"), "").unwrap();
    fs::write(work.join("sub").join(NAME), "*.tmp\n!keep.log\n").unwrap();
    // The second time the rule is there already, and changes as little.
    for _ in 0..2 {
        assert_eq!(
            outcome(&work, b"sub/keep.log"),
            MutationOutcome::PartiallyApplied {
                paths: vec![named(b"sub/keep.log")],
                failures: vec![MutationFailure::Path {
                    path: named(b"sub/keep.log"),
                    reason: "“!keep.log” on line 2 of sub/.gitignore includes it".into(),
                }],
            }
        );
        assert_eq!(fs::read(work.join(NAME)).unwrap(), b"/sub/keep.log\n");
    }
}

/// Git reads the index's rules where a sparse checkout left the file out, and
/// none where someone deleted it.
#[test]
fn a_gitignore_left_out_of_the_checkout_keeps_its_rules() {
    for (sparse, expected) in [(true, &b"*.key\n/a.log\n"[..]), (false, b"/a.log\n")] {
        let (_directory, work) = repository();
        let rules = work.join(NAME);
        fs::write(&rules, "*.key\n").unwrap();
        git(&work, &["add", NAME]);
        git(&work, &["commit", "-m", "Ignore keys"]);
        if sparse {
            git(&work, &["update-index", "--skip-worktree", NAME]);
        }
        fs::remove_file(&rules).unwrap();
        added(&work, b"a.log");
        assert_eq!(fs::read(&rules).unwrap(), expected, "sparse: {sparse}");
    }
}
