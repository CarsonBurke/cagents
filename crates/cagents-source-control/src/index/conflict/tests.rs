use super::*;
use crate::index::tests::{after_git, undoable};
use cagents::repository::{
    Conflict, ConflictSide, DiffBasis, DiffContent, DiffRequest,
    test_fixture::git::{git, git_output, path, service},
};
use std::{os::unix::fs::PermissionsExt, path::PathBuf};

use ConflictSide::{Ours, Theirs};

fn cancel() -> CancellationToken {
    CancellationToken::new()
}

/// Runs a merge, rebase or pick that has to stop at a conflict.
fn stop_at_conflict(worktree: &Path, arguments: &[&str]) {
    let service = service();
    service
        .run_checked(
            &service.git_read(worktree, arguments.iter().copied()),
            &cancel(),
        )
        .unwrap_err();
    assert!(!git_output(worktree, &["ls-files", "-u"]).is_empty());
}

fn commit(worktree: &Path, message: &str) {
    git(worktree, &["add", "-A"]);
    git(worktree, &["commit", "-qm", message]);
}

fn checkout(fixture: &Path) -> PathBuf {
    let worktree = fixture.join("checkout");
    fs::create_dir(&worktree).unwrap();
    git(&worktree, &["init", "-q", "-b", "main"]);
    git(&worktree, &["config", "user.name", "Test"]);
    git(&worktree, &["config", "user.email", "test@example.invalid"]);
    worktree
}

/// `main` and `topic` both changed `file`.
fn conflicted_file(fixture: &Path) -> PathBuf {
    let worktree = checkout(fixture);
    for (branch, contents) in [
        ("main", "base\n"),
        ("topic", "theirs\n"),
        ("main", "ours\n"),
    ] {
        if contents == "theirs\n" {
            git(&worktree, &["checkout", "-q", "-b", branch]);
        } else if contents == "ours\n" {
            git(&worktree, &["checkout", "-q", branch]);
        }
        fs::write(worktree.join("file"), contents).unwrap();
        commit(&worktree, contents.trim());
    }
    worktree
}

fn merging(fixture: &Path) -> PathBuf {
    let worktree = conflicted_file(fixture);
    stop_at_conflict(&worktree, &["merge", "topic"]);
    worktree
}

fn choice(worktree: &Path, name: &str, keep: ConflictSide) -> ResolveConflictRequest {
    let shown = service()
        .shown_conflict(&Root::open(worktree).unwrap(), &path(name), &cancel())
        .unwrap()
        .expect("the path is in conflict");
    ResolveConflictRequest {
        worktree: worktree.to_path_buf(),
        path: path(name),
        shown,
        keep,
    }
}

/// Every index entry, and what the file holds with whether it can be run.
fn state(worktree: &Path, name: &str) -> (Vec<u8>, Option<(Vec<u8>, bool)>) {
    let file = worktree.join(name);
    let contents = fs::read(&file).ok().map(|contents| {
        let mode = fs::metadata(&file).unwrap().permissions().mode();
        (contents, mode & 0o100 != 0)
    });
    (git_output(worktree, &["ls-files", "-s", "-z"]), contents)
}

fn entries(worktree: &Path, name: &str) -> String {
    String::from_utf8(git_output(
        worktree,
        &["ls-files", "--format=%(stage) %(objectmode)", "--", name],
    ))
    .unwrap()
}

fn refused(discarded: Discarded, reason: &str) {
    let MutationOutcome::NotApplied {
        failure: MutationFailure::Rejected { reason: said },
    } = &discarded.outcome
    else {
        panic!("{discarded:?}");
    };
    assert!(said.contains(reason), "{said}");
    assert_eq!(discarded.recovery, None);
}

fn undo_refused(worktree: &Path, recovery: &str, reason: &str) {
    let service = service();
    let index = Index::new(&service);
    let undone = index
        .restore_discarded(worktree, None, recovery, &cancel())
        .unwrap();
    assert!(
        format!("{:?}", undone.outcome).contains(reason),
        "{undone:?}"
    );
    assert!(undone.outcome.applied_paths().is_empty(), "{undone:?}");
    // The markers and what was edited in them are still to be had, and it says
    // where.
    let said = format!("{:?}", undone.outcome);
    let (_, kept) = said.split_once("is kept in ").expect(&said);
    let (kept, _) = kept.split_once("; copy").unwrap();
    assert!(
        fs::read_to_string(kept).unwrap().contains("<<<<<<<"),
        "{said}"
    );
    assert_eq!(undone.recovery.as_deref(), Some(recovery));
    assert_eq!(index.saved_discards(worktree).unwrap().len(), 1);
}

#[test]
fn either_side_of_every_kind_of_conflict_is_kept_and_put_back() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = checkout(fixture.path());
    let write = |name: &str, contents: &[u8]| {
        fs::create_dir_all(worktree.join(name).parent().unwrap()).unwrap();
        fs::write(worktree.join(name), contents).unwrap();
    };
    let renamed = b"one\ntwo\nthree\nfour\nfive\nsix\n";
    write(".gitattributes", b"windows text eol=crlf\n");
    write("nested/.gitattributes", b"*.a text\n");
    write("text", b"base\n");
    write("windows", b"base\r\n");
    write("binary", b"\0base");
    write("unended", b"base");
    write("script", b"base\n");
    write("gone-there", b"base\n");
    write("gone/here", b"base\n");
    write("original", renamed);
    commit(&worktree, "base");

    git(&worktree, &["checkout", "-q", "-b", "topic"]);
    write("nested/.gitattributes", b"*.b text\n");
    write("text", b"theirs\n");
    write("windows", b"theirs\r\n");
    write("binary", b"\0theirs");
    write("unended", b"theirs");
    write("script", b"theirs\n");
    write("gone/here", b"theirs\n");
    write("added", b"theirs\n");
    fs::remove_file(worktree.join("gone-there")).unwrap();
    git(&worktree, &["mv", "original", "renamed-there"]);
    commit(&worktree, "topic");

    git(&worktree, &["checkout", "-q", "main"]);
    write("nested/.gitattributes", b"*.c text\n");
    write("text", b"ours\n");
    write("windows", b"ours\r\n");
    write("binary", b"\0ours");
    write("unended", b"ours");
    write("script", b"ours\n");
    fs::set_permissions(worktree.join("script"), fs::Permissions::from_mode(0o755)).unwrap();
    write("gone-there", b"ours\n");
    write("added", b"ours\n");
    fs::remove_dir_all(worktree.join("gone")).unwrap();
    git(&worktree, &["mv", "original", "renamed-here"]);
    commit(&worktree, "main");
    stop_at_conflict(&worktree, &["merge", "topic"]);
    // Work done in the conflict is what undo has to bring back.
    let mut merged = fs::read(worktree.join("text")).unwrap();
    merged.extend_from_slice(b"an hour of work\n");
    fs::write(worktree.join("text"), merged).unwrap();
    let index_file = worktree.join(".git/index");
    fs::set_permissions(&index_file, fs::Permissions::from_mode(0o640)).unwrap();

    let service = service();
    let index = Index::new(&service);
    type Side = Option<(&'static [u8], bool)>;
    let cases: [(&str, Side, Side); 12] = [
        (
            "nested/.gitattributes",
            Some((b"*.c text\n", false)),
            Some((b"*.b text\n", false)),
        ),
        ("text", Some((b"ours\n", false)), Some((b"theirs\n", false))),
        (
            "windows",
            Some((b"ours\r\n", false)),
            Some((b"theirs\r\n", false)),
        ),
        (
            "binary",
            Some((b"\0ours", false)),
            Some((b"\0theirs", false)),
        ),
        ("unended", Some((b"ours", false)), Some((b"theirs", false))),
        (
            "script",
            Some((b"ours\n", true)),
            Some((b"theirs\n", false)),
        ),
        ("gone-there", Some((b"ours\n", false)), None),
        ("gone/here", None, Some((b"theirs\n", false))),
        (
            "added",
            Some((b"ours\n", false)),
            Some((b"theirs\n", false)),
        ),
        ("original", None, None),
        ("renamed-here", Some((renamed, false)), None),
        ("renamed-there", None, Some((renamed, false))),
    ];
    for (name, ours, theirs) in cases {
        let before = state(&worktree, name);
        for (keep, side) in [(Ours, ours), (Theirs, theirs)] {
            let resolved = index
                .resolve_conflict(&choice(&worktree, name, keep), &cancel())
                .unwrap();
            assert!(resolved.conflict);
            let recovery = undoable(resolved);
            let (_, file) = state(&worktree, name);
            assert_eq!(
                file.as_ref()
                    .map(|(contents, executable)| (contents.as_slice(), *executable)),
                side,
                "{name} {keep:?}"
            );
            assert_eq!(
                entries(&worktree, name),
                match side {
                    Some((_, true)) => "0 100755\n",
                    Some((_, false)) => "0 100644\n",
                    None => "",
                },
                "{name} {keep:?}"
            );
            assert_eq!(
                git_output(&worktree, &["diff-files", "--name-only", "--", name]),
                b"",
                "{name} {keep:?} is not left as an unstaged change"
            );
            assert_eq!(
                fs::metadata(&index_file).unwrap().permissions().mode() & 0o777,
                0o640
            );
            assert!(!worktree.join(".git/index.lock").exists());

            let undone = index
                .restore_discarded(&worktree, None, &recovery, &cancel())
                .unwrap();
            assert!(
                matches!(undone.outcome, MutationOutcome::Applied { .. }),
                "{name} {keep:?}: {undone:?}"
            );
            assert_eq!(undone.recovery, None);
            assert!(undone.conflict);
            assert_eq!(state(&worktree, name), before, "{name} {keep:?}");
            assert!(!worktree.join(".git/index.lock").exists());
        }
    }
    assert!(index.saved_discards(&worktree).unwrap().is_empty());
}

/// The conflict of `file` as its comparison shows it.
fn named(worktree: &Path) -> Conflict {
    let request = DiffRequest {
        worktree: worktree.to_path_buf(),
        basis: DiffBasis::IndexToWorktree,
        path: path("file"),
        old_path: None,
    };
    match service().diff(&request, &cancel()).unwrap() {
        DiffContent::Unmerged {
            conflict: Some(conflict),
            ..
        } => *conflict,
        shown => panic!("{shown:?}"),
    }
}

/// Git's "ours" is the other branch during a rebase, so what a side is called
/// has to say whose it is.
#[test]
fn a_rebase_names_its_sides_by_what_they_are() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = conflicted_file(fixture.path());
    git(&worktree, &["checkout", "-q", "topic"]);
    stop_at_conflict(&worktree, &["rebase", "main"]);

    let conflict = named(&worktree);
    assert_eq!(conflict.ours, "main (new base)");
    assert!(
        conflict.theirs.ends_with(" theirs (your commit)"),
        "{}",
        conflict.theirs
    );
    let request = ResolveConflictRequest {
        worktree: worktree.clone(),
        path: path("file"),
        shown: conflict.shown,
        keep: Theirs,
    };
    undoable(
        Index::new(&service())
            .resolve_conflict(&request, &cancel())
            .unwrap(),
    );
    assert_eq!(fs::read(worktree.join("file")).unwrap(), b"theirs\n");
}

/// What a person merges or picks where a rebase stopped is not the commit the
/// rebase is at, and neither is the branch a merge it makes again brings in.
#[test]
fn a_merge_or_pick_inside_a_rebase_is_named_for_what_it_brings_in() {
    for (command, brought) in [
        ("merge", " theirs (being merged)"),
        ("cherry-pick", " theirs (being picked)"),
    ] {
        let fixture = tempfile::tempdir().unwrap();
        let worktree = conflicted_file(fixture.path());
        // Stops at `main`'s own last commit, with nothing in conflict.
        let editor = "sequence.editor=sed -i.old s/^pick/edit/";
        git(&worktree, &["-c", editor, "rebase", "-q", "-i", "HEAD~1"]);
        stop_at_conflict(&worktree, &[command, "topic"]);
        let conflict = named(&worktree);
        assert_eq!(conflict.ours, "The current commit");
        assert!(conflict.theirs.ends_with(brought), "{}", conflict.theirs);
        let recovery = undoable(
            Index::new(&service())
                .resolve_conflict(&choice(&worktree, "file", Ours), &cancel())
                .unwrap(),
        );
        assert_eq!(fs::read(worktree.join("file")).unwrap(), b"ours\n");
        // Ending it leaves `HEAD` and the rebase's step as they were.
        git(&worktree, &["reset", "-q", "--hard"]);
        undo_refused(&worktree, &recovery, "moved on since");
    }
}

#[test]
fn a_conflict_other_than_the_one_shown_is_left_alone() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = merging(fixture.path());
    let service = service();
    let index = Index::new(&service);
    let resolve =
        |request: &ResolveConflictRequest| index.resolve_conflict(request, &cancel()).unwrap();
    let request = choice(&worktree, "file", Theirs);
    let before = state(&worktree, "file");

    let mut other = request.clone();
    other.shown.theirs = other.shown.base.clone();
    refused(resolve(&other), "changed since you opened it");
    let mut other = request.clone();
    other.shown.head = None;
    refused(resolve(&other), "changed since you opened it");
    assert_eq!(state(&worktree, "file"), before);

    fs::write(worktree.join("file"), "an hour of work\n").unwrap();
    refused(resolve(&request), "changed since you opened it");
    assert_eq!(
        fs::read(worktree.join("file")).unwrap(),
        b"an hour of work\n"
    );
    assert_eq!(state(&worktree, "file").0, before.0);

    git(&worktree, &["add", "file"]);
    refused(resolve(&request), "no longer in conflict");
    assert_eq!(
        fs::read(worktree.join("file")).unwrap(),
        b"an hour of work\n"
    );
    assert!(index.saved_discards(&worktree).unwrap().is_empty());
}

/// An agent can write the file at any moment after it was looked at.
#[test]
fn an_edit_made_while_a_side_is_chosen_survives() {
    let fixture = tempfile::tempdir().unwrap();
    // Before what replaces it is made, and after.
    for (moment, gone) in [
        ("update-index", false),
        ("update-index", true),
        ("checkout-index", false),
    ] {
        let fixture = tempfile::tempdir_in(fixture.path()).unwrap();
        let worktree = if gone {
            let worktree = checkout(fixture.path());
            fs::write(worktree.join("file"), "base\n").unwrap();
            fs::write(worktree.join("other"), "base\n").unwrap();
            commit(&worktree, "base");
            git(&worktree, &["checkout", "-q", "-b", "topic"]);
            fs::remove_file(worktree.join("file")).unwrap();
            commit(&worktree, "topic");
            git(&worktree, &["checkout", "-q", "main"]);
            fs::write(worktree.join("file"), "ours\n").unwrap();
            commit(&worktree, "main");
            stop_at_conflict(&worktree, &["merge", "topic"]);
            worktree
        } else {
            merging(fixture.path())
        };
        let request = choice(&worktree, "file", Theirs);
        let (before, _) = state(&worktree, "file");
        let file = worktree.join("file");
        let racing = after_git(moment, move || {
            fs::write(&file, "an agent's work\n").unwrap();
        });
        refused(
            Index::new(&racing)
                .resolve_conflict(&request, &cancel())
                .unwrap(),
            "changed since you opened it",
        );
        assert_eq!(
            state(&worktree, "file"),
            (before, Some((b"an agent's work\n".to_vec(), false)))
        );
        assert!(!worktree.join(".git/index.lock").exists());
    }
}

/// Opening it again would leave a merge half undone, or take newer work.
#[test]
fn a_conflict_that_moved_on_is_not_opened_again() {
    let resolved = |fixture: &Path| {
        let worktree = merging(fixture);
        let service = service();
        let recovery = undoable(
            Index::new(&service)
                .resolve_conflict(&choice(&worktree, "file", Ours), &cancel())
                .unwrap(),
        );
        (worktree, recovery)
    };

    let fixture = tempfile::tempdir().unwrap();
    let (worktree, recovery) = resolved(fixture.path());
    git(&worktree, &["commit", "-qm", "merged"]);
    let before = state(&worktree, "file");
    undo_refused(&worktree, &recovery, "moved on since");
    assert_eq!(state(&worktree, "file"), before);

    let fixture = tempfile::tempdir().unwrap();
    let (worktree, recovery) = resolved(fixture.path());
    fs::write(worktree.join("file"), "newer\n").unwrap();
    let before = state(&worktree, "file");
    undo_refused(&worktree, &recovery, "changed after the conflict");
    assert_eq!(state(&worktree, "file"), before);

    // The file is as the choice left it, and what is staged isn't.
    git(&worktree, &["add", "file"]);
    fs::write(worktree.join("file"), "ours\n").unwrap();
    let before = state(&worktree, "file");
    undo_refused(&worktree, &recovery, "staged again since");
    assert_eq!(state(&worktree, "file"), before);
}

/// Skipping a commit goes on to the next while `HEAD` stays.
#[test]
fn a_conflict_is_not_opened_again_in_another_commits_pick() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = conflicted_file(fixture.path());
    git(&worktree, &["checkout", "-q", "topic"]);
    fs::write(worktree.join("other"), "theirs\n").unwrap();
    commit(&worktree, "next");
    git(&worktree, &["checkout", "-q", "main"]);
    fs::write(worktree.join("other"), "ours\n").unwrap();
    commit(&worktree, "other");
    stop_at_conflict(&worktree, &["cherry-pick", "topic~1", "topic"]);
    let service = service();
    let recovery = undoable(
        Index::new(&service)
            .resolve_conflict(&choice(&worktree, "file", Ours), &cancel())
            .unwrap(),
    );
    stop_at_conflict(&worktree, &["cherry-pick", "--skip"]);
    let before = state(&worktree, "file");
    assert!(before.0.windows(6).any(|entry| entry == b"\tother"));
    undo_refused(&worktree, &recovery, "cherry-pick has moved on since");
    assert_eq!(state(&worktree, "file"), before);
}

/// Git would make room for the file by dropping what is staged in the folder.
#[test]
fn a_side_never_takes_what_is_staged_in_a_folder_of_its_name() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = merging(fixture.path());
    let blob = String::from_utf8(git_output(&worktree, &["rev-parse", "HEAD:file"])).unwrap();
    let entries = git_output(&worktree, &["ls-files", "-s", "-z"]);
    let mut nested = format!("100644 {} 0\tfile/inside\0", blob.trim()).into_bytes();
    // The conflict's stages are none of the entries this replaces.
    nested.extend_from_slice(&entries);
    let service = service();
    let command = service
        .git_literal_mutation(&worktree, ["update-index", "-z", "--index-info"])
        .stdin(nested);
    service.run_checked(&command, &cancel()).unwrap();
    let before = state(&worktree, "file");
    assert!(before.0.windows(12).any(|entry| entry == b"\tfile/inside"));
    refused(
        Index::new(&service)
            .resolve_conflict(&choice(&worktree, "file", Theirs), &cancel())
            .unwrap(),
        "staged as a folder as well as a file",
    );
    assert_eq!(state(&worktree, "file"), before);
}

/// The device can stop once Git has written the file and before the index
/// says so.
#[test]
fn a_choice_cut_short_leaves_the_conflict_and_can_be_undone() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = merging(fixture.path());
    let before = state(&worktree, "file");
    let request = choice(&worktree, "file", Theirs);
    let stopped = after_git("--refresh", || panic!("the device stopped"));
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        Index::new(&stopped).resolve_conflict(&request, &cancel())
    }))
    .unwrap_err();
    let _ = fs::remove_file(worktree.join(".git/index.lock"));
    let after = state(&worktree, "file");
    assert_eq!(after.0, before.0, "still in conflict");
    assert_eq!(after.1, Some((b"theirs\n".to_vec(), false)));

    let service = service();
    let index = Index::new(&service);
    let saved = index.saved_discards(&worktree).unwrap().remove(0);
    assert!(saved.conflict);
    // Deleting the worktree would take it away for good.
    let going = index.discarded_files(&worktree).unwrap();
    assert_eq!(going.len(), 1);
    assert_eq!(going[0].path, path("file"));
    assert_eq!(
        fs::read(&going[0].copy).ok(),
        before.1.clone().map(|it| it.0)
    );
    let undone = index
        .restore_discarded(&worktree, None, &saved.recovery, &cancel())
        .unwrap();
    assert!(
        matches!(undone.outcome, MutationOutcome::Applied { .. }),
        "{undone:?}"
    );
    assert_eq!(state(&worktree, "file"), before);
}

/// Which commit a submodule is recorded at says nothing of its folder, whose
/// files belong to another repository.
#[test]
fn a_submodules_conflict_changes_only_what_is_recorded() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = checkout(fixture.path());
    fs::write(worktree.join("file"), "committed\n").unwrap();
    commit(&worktree, "base");
    let blob = String::from_utf8(git_output(&worktree, &["rev-parse", "HEAD:file"])).unwrap();
    let commit = |digit: &str| digit.repeat(blob.trim().len());
    let mut entries = String::new();
    for (stage, digit) in [(1, "1"), (2, "2"), (3, "3")] {
        entries.push_str(&format!("160000 {} {stage}\tmodule\0", commit(digit)));
    }
    entries.push_str(&format!("100644 {} 2\tmixed\0", blob.trim()));
    entries.push_str(&format!("160000 {} 3\tmixed\0", commit("3")));
    let service = service();
    let command = service
        .git_literal_mutation(&worktree, ["update-index", "-z", "--index-info"])
        .stdin(entries.into_bytes());
    service.run_checked(&command, &cancel()).unwrap();
    fs::create_dir(worktree.join("module")).unwrap();
    fs::write(worktree.join("module/work"), "unsaved\n").unwrap();
    fs::write(worktree.join("mixed"), "committed\n").unwrap();

    let index = Index::new(&service);
    let before = state(&worktree, "mixed");
    refused(
        index
            .resolve_conflict(&choice(&worktree, "mixed", Theirs), &cancel())
            .unwrap(),
        "move the file away first",
    );
    let recovery = undoable(
        index
            .resolve_conflict(&choice(&worktree, "module", Theirs), &cancel())
            .unwrap(),
    );
    assert_eq!(
        String::from_utf8(git_output(&worktree, &["ls-files", "-s", "--", "module"])).unwrap(),
        format!("160000 {} 0\tmodule\n", commit("3"))
    );
    assert!(index.discarded_files(&worktree).unwrap().is_empty());
    let undone = index
        .restore_discarded(&worktree, None, &recovery, &cancel())
        .unwrap();
    assert!(
        matches!(undone.outcome, MutationOutcome::Applied { .. }),
        "{undone:?}"
    );
    assert_eq!(state(&worktree, "mixed"), before);
    assert_eq!(
        fs::read(worktree.join("module/work")).unwrap(),
        b"unsaved\n"
    );
}
