use super::*;
use cagents::repository::{
    TrackingState,
    test_fixture::git::{git, git_output, service},
};
use std::path::PathBuf;

/// A clone of a bare remote, whose `main` has `line` in `file` and then a
/// commit this clone hasn't seen.
struct Fixture {
    _directory: tempfile::TempDir,
    source: PathBuf,
    work: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "--bare", "-b", "main", "remote.git"]);
        git(root, &["clone", "remote.git", "source"]);
        git(root, &["clone", "remote.git", "work"]);
        let (source, work) = (root.join("source"), root.join("work"));
        git(&source, &["checkout", "-B", "main"]);
        commit(&source, "file", "one\n");
        git(&source, &["push", "--set-upstream", "origin", "main"]);
        git(&work, &["pull", "origin", "main"]);
        git(&work, &["branch", "--set-upstream-to=origin/main", "main"]);
        Self {
            _directory: directory,
            source,
            work,
        }
    }

    /// Someone else's commit, on the remote.
    fn advance(&self, file: &str, content: &str) {
        commit(&self.source, file, content);
        git(&self.source, &["push"]);
    }

    fn tracking(&self) -> (u64, u64) {
        match service()
            .status(&self.work, &CancellationToken::new())
            .unwrap()
            .tracking
        {
            TrackingState::Compared { ahead, behind, .. } => (ahead, behind),
            other => panic!("not compared: {other:?}"),
        }
    }

    fn pull(&self, how: PullHow) -> MutationOutcome {
        pull(
            &service(),
            &self.work,
            "origin",
            &ValidatedBranchName::parse("main").unwrap(),
            how,
            &CancellationToken::new(),
        )
        .unwrap()
    }

    fn subjects(&self) -> String {
        String::from_utf8(git_output(
            &self.work,
            &["log", "--first-parent", "--format=%s"],
        ))
        .unwrap()
    }

    fn operation(&self) -> Option<cagents::repository::OperationKind> {
        service()
            .operation_kind(&self.work, &CancellationToken::new())
            .unwrap()
    }
}

fn commit(worktree: &Path, file: &str, content: &str) {
    std::fs::write(worktree.join(file), content).unwrap();
    git(worktree, &["add", file]);
    git(worktree, &["commit", "-m", file]);
}

#[test]
fn a_fetch_finds_the_remote_s_commits_and_changes_nothing_checked_out() {
    let fixture = Fixture::new();
    fixture.advance("theirs", "theirs\n");
    assert_eq!(fixture.tracking(), (0, 0), "nothing has asked the remote");
    let outcome = fetch(
        &service(),
        &fixture.work,
        "origin",
        &CancellationToken::new(),
    )
    .unwrap();
    assert!(matches!(outcome, MutationOutcome::Applied { .. }));
    assert_eq!(fixture.tracking(), (0, 1));
    assert!(!fixture.work.join("theirs").exists());
}

#[test]
fn a_pull_fast_forwards_a_branch_with_nothing_of_its_own() {
    let fixture = Fixture::new();
    fixture.advance("theirs", "theirs\n");
    let outcome = fixture.pull(PullHow::FastForward);
    assert!(
        matches!(outcome, MutationOutcome::Applied { .. }),
        "{outcome:?}"
    );
    assert_eq!(fixture.tracking(), (0, 0));
    assert_eq!(fixture.subjects(), "theirs\nfile\n");
}

/// The branch moved on after the panel read it, so the fast-forward it
/// offered is no longer possible, and nothing is joined another way.
#[test]
fn a_fast_forward_refuses_a_branch_that_has_diverged() {
    let fixture = Fixture::new();
    fixture.advance("theirs", "theirs\n");
    commit(&fixture.work, "ours", "ours\n");
    let outcome = fixture.pull(PullHow::FastForward);
    let MutationOutcome::NotApplied {
        failure: MutationFailure::Process(failure),
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert!(
        String::from_utf8_lossy(&failure.stderr).contains("fast-forward"),
        "Git says why: {failure}"
    );
    assert_eq!(fixture.tracking(), (1, 1));
}

#[test]
fn a_diverged_branch_can_be_rebased_or_merged() {
    for (how, subjects) in [
        (PullHow::Rebase, "ours\ntheirs\nfile\n"),
        (
            PullHow::Merge,
            "Merge remote-tracking branch 'origin/main'\nours\nfile\n",
        ),
    ] {
        let fixture = Fixture::new();
        // Neither of the user's settings for a bare `git pull` or `git
        // merge` overrules what they just chose.
        git(&fixture.work, &["config", "pull.ff", "only"]);
        git(&fixture.work, &["config", "merge.ff", "only"]);
        fixture.advance("theirs", "theirs\n");
        commit(&fixture.work, "ours", "ours\n");
        let outcome = fixture.pull(how);
        assert!(
            matches!(outcome, MutationOutcome::Applied { .. }),
            "{how:?}: {outcome:?}"
        );
        assert_eq!(fixture.subjects(), subjects, "{how:?}");
        assert_eq!(fixture.tracking().1, 0, "{how:?} has the remote's commit");
        assert_eq!(fixture.operation(), None);
    }
}

/// The worktree is left in the operation, for its banner to finish or abort.
#[test]
fn a_pull_that_conflicts_stops_there_without_failing() {
    use cagents::repository::OperationKind;
    for (how, operation) in [
        (PullHow::Rebase, OperationKind::Rebase),
        (PullHow::Merge, OperationKind::Merge),
    ] {
        let fixture = Fixture::new();
        fixture.advance("file", "theirs\n");
        commit(&fixture.work, "file", "ours\n");
        let outcome = fixture.pull(how);
        assert!(
            matches!(outcome, MutationOutcome::Applied { .. }),
            "{how:?}: {outcome:?}"
        );
        assert_eq!(fixture.operation(), Some(operation));
        // And another pull waits until it is over.
        assert!(
            matches!(
                fixture.pull(how),
                MutationOutcome::NotApplied {
                    failure: MutationFailure::Rejected { .. }
                }
            ),
            "{how:?}"
        );
    }
}

/// Uncommitted work the pull would overwrite stays as it was.
#[test]
fn a_pull_leaves_uncommitted_work_alone() {
    for how in [PullHow::FastForward, PullHow::Rebase, PullHow::Merge] {
        let fixture = Fixture::new();
        fixture.advance("file", "theirs\n");
        std::fs::write(fixture.work.join("file"), "unsaved\n").unwrap();
        let outcome = fixture.pull(how);
        assert!(
            matches!(outcome, MutationOutcome::NotApplied { .. }),
            "{how:?}: {outcome:?}"
        );
        assert_eq!(
            std::fs::read_to_string(fixture.work.join("file")).unwrap(),
            "unsaved\n"
        );
        assert_eq!(fixture.tracking(), (0, 1), "the fetch still counted");
    }
}

#[test]
fn a_pull_refuses_a_branch_no_longer_checked_out() {
    let fixture = Fixture::new();
    fixture.advance("theirs", "theirs\n");
    git(&fixture.work, &["checkout", "-b", "other"]);
    let outcome = fixture.pull(PullHow::FastForward);
    assert!(matches!(
        outcome,
        MutationOutcome::NotApplied {
            failure: MutationFailure::Rejected { .. }
        }
    ));
}

/// Whatever the user has set for Git in a terminal: a stash popped afterwards
/// could leave conflict markers in that work with nothing to abort.
#[test]
fn a_pull_never_stashes_uncommitted_work() {
    for how in [PullHow::Rebase, PullHow::Merge] {
        let fixture = Fixture::new();
        git(&fixture.work, &["config", "rebase.autoStash", "true"]);
        git(&fixture.work, &["config", "merge.autoStash", "true"]);
        fixture.advance("file", "theirs\n");
        commit(&fixture.work, "ours", "ours\n");
        std::fs::write(fixture.work.join("file"), "unsaved\n").unwrap();
        let outcome = fixture.pull(how);
        assert!(
            matches!(outcome, MutationOutcome::NotApplied { .. }),
            "{how:?}: {outcome:?}"
        );
        assert_eq!(
            std::fs::read_to_string(fixture.work.join("file")).unwrap(),
            "unsaved\n"
        );
        assert_eq!(fixture.operation(), None);
    }
}

/// A branch whose pushed commit was amended has one commit more and one
/// fewer than its upstream, like any that diverged, but joining the two would
/// bring back what the amend replaced.
#[test]
fn a_pull_does_not_bring_back_a_commit_the_branch_replaced() {
    let replaced = |fixture: &Fixture| {
        service()
            .snapshot(&fixture.work, &CancellationToken::new())
            .unwrap()
            .upstream_replaced
    };
    for how in [PullHow::Rebase, PullHow::Merge] {
        let fixture = Fixture::new();
        commit(&fixture.work, "secret", "secret\n");
        git(&fixture.work, &["push", "origin", "main"]);
        git(&fixture.work, &["rm", "--cached", "secret"]);
        commit(&fixture.work, "ours", "ours\n");
        assert_eq!(replaced(&fixture), 0, "it still has what it pushed");
        git(&fixture.work, &["reset", "--soft", "HEAD~2"]);
        git(&fixture.work, &["commit", "-m", "amended"]);
        assert_eq!(fixture.tracking(), (1, 1));
        assert_eq!(replaced(&fixture), 1);
        let outcome = fixture.pull(how);
        let MutationOutcome::NotApplied {
            failure: MutationFailure::Rejected { reason },
        } = outcome
        else {
            panic!("{how:?}: {outcome:?}");
        };
        assert!(reason.contains("would bring them back"), "{reason}");
        assert_eq!(fixture.subjects(), "amended\nfile\n");
    }

    let fixture = Fixture::new();
    fixture.advance("theirs", "theirs\n");
    commit(&fixture.work, "ours", "ours\n");
    git(&fixture.work, &["fetch"]);
    assert_eq!(fixture.tracking(), (1, 1));
    assert_eq!(replaced(&fixture), 0, "it never had what it is missing");
    // Its own two commits, replaced by one once someone had pushed another.
    git(&fixture.work, &["pull", "--rebase"]);
    commit(&fixture.work, "more", "more\n");
    git(&fixture.work, &["push", "origin", "main"]);
    git(&fixture.source, &["pull"]);
    fixture.advance("later", "later\n");
    git(&fixture.work, &["reset", "--soft", "HEAD~2"]);
    git(&fixture.work, &["commit", "-m", "squashed"]);
    git(&fixture.work, &["fetch"]);
    assert_eq!(fixture.tracking(), (1, 3));
    assert_eq!(replaced(&fixture), 2, "the third is someone else's");
}

/// Someone took the user's pushed commit back off the remote. Rebasing keeps
/// it: only the user decides what the branch loses.
#[test]
fn a_rebase_keeps_a_commit_the_remote_dropped() {
    let fixture = Fixture::new();
    commit(&fixture.work, "ours", "ours\n");
    git(&fixture.work, &["push", "origin", "main"]);
    commit(&fixture.source, "theirs", "theirs\n");
    git(&fixture.source, &["push", "--force"]);
    let outcome = fixture.pull(PullHow::Rebase);
    assert!(
        matches!(outcome, MutationOutcome::Applied { .. }),
        "{outcome:?}"
    );
    assert_eq!(fixture.subjects(), "ours\ntheirs\nfile\n");
}

/// Pulls with a hook that says when it is reached and then doesn't end, and
/// cancels once it has.
#[cfg(unix)]
fn pull_cancelled_in_hook(fixture: &Fixture, how: PullHow, hook: &str) -> MutationOutcome {
    pull_cancelled_after(fixture, how, hook, || {})
}

/// The same, with something done while the hook runs.
#[cfg(unix)]
fn pull_cancelled_after(
    fixture: &Fixture,
    how: PullHow,
    hook: &str,
    meanwhile: impl FnOnce() + Send,
) -> MutationOutcome {
    use std::os::unix::fs::PermissionsExt as _;
    let hooks = fixture.work.join(".git/hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let script = hooks.join(hook);
    let reached = fixture.work.join(".git/reached");
    std::fs::write(
        &script,
        format!("#!/bin/sh\n: > '{}'\nexec sleep 60\n", reached.display()),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cancellation = CancellationToken::new();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !reached.exists() {
                std::thread::sleep(Duration::from_millis(20));
            }
            meanwhile();
            cancellation.cancel();
        });
        let outcome = pull_with_grace(
            &service(),
            &fixture.work,
            "origin",
            &ValidatedBranchName::parse("main").unwrap(),
            how,
            Duration::from_millis(200),
            &cancellation,
        )
        .unwrap();
        // Lets the waiter go when the hook was never reached.
        std::fs::write(&reached, "").unwrap();
        outcome
    })
}

/// Continuing a rebase that was stopped inside a commit skips the commit, so
/// one that a hook holds up is undone rather than left to be continued.
#[cfg(unix)]
#[test]
fn a_join_cut_off_in_a_hook_is_undone() {
    for (how, hook) in [
        (PullHow::Rebase, "post-commit"),
        // The first thing a rebase runs, with HEAD already detached.
        (PullHow::Rebase, "post-checkout"),
        (PullHow::Merge, "commit-msg"),
    ] {
        let fixture = Fixture::new();
        // The user's own setting, with which Git has nothing to abort yet
        // when that hook runs.
        git_output(&fixture.work, &["config", "rebase.backend", "apply"]);
        fixture.advance("theirs", "theirs\n");
        commit(&fixture.work, "ours", "ours\n");
        commit(&fixture.work, "more", "more\n");
        let outcome = pull_cancelled_in_hook(&fixture, how, hook);
        assert!(
            matches!(outcome, MutationOutcome::NotApplied { .. }),
            "{how:?}: {outcome:?}"
        );
        assert_eq!(fixture.operation(), None, "{how:?}");
        assert_eq!(fixture.subjects(), "more\nours\nfile\n", "{how:?}");
        assert!(!fixture.work.join("theirs").exists(), "{how:?}");
        assert!(
            git_output(&fixture.work, &["status", "--porcelain"]).is_empty(),
            "{how:?}"
        );
    }
}

/// Undoing a rebase resets every tracked file, so one during which somebody
/// changed a file is left for the user to abort.
#[cfg(unix)]
#[test]
fn a_rebase_cut_off_keeps_what_changed_while_it_ran() {
    for staged in [false, true] {
        let fixture = Fixture::new();
        fixture.advance("theirs", "theirs\n");
        commit(&fixture.work, "ours", "ours\n");
        let edited = fixture.work.join("file");
        let outcome = pull_cancelled_after(&fixture, PullHow::Rebase, "post-commit", || {
            std::fs::write(&edited, "an agent's work\n").unwrap();
            if staged {
                git(&fixture.work, &["add", "file"]);
            }
        });
        let MutationOutcome::PartiallyApplied { failures, .. } = outcome else {
            panic!("staged {staged}: {outcome:?}");
        };
        assert!(failures[0].to_string().contains("abort the rebase"));
        assert_eq!(
            std::fs::read_to_string(&edited).unwrap(),
            "an agent's work\n",
            "staged {staged}"
        );
        assert_eq!(fixture.operation(), Some(OperationKind::Rebase));
    }
}

/// Git runs this hook with the merge staged but before it records that one
/// is going on, so nothing but the message says whose changes those are.
#[cfg(unix)]
#[test]
fn a_merge_cut_off_before_git_records_it_says_what_is_staged() {
    let fixture = Fixture::new();
    fixture.advance("theirs", "theirs\n");
    commit(&fixture.work, "ours", "ours\n");
    let outcome = pull_cancelled_in_hook(&fixture, PullHow::Merge, "pre-merge-commit");
    let MutationOutcome::PartiallyApplied { failures, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert!(failures[0].to_string().contains("git reset --merge"));
    git(&fixture.work, &["reset", "--merge"]);
    assert!(git_output(&fixture.work, &["status", "--porcelain"]).is_empty());
    assert_eq!(fixture.subjects(), "ours\nfile\n");
}

/// Git takes an ignored file to be expendable, and it may be all there is.
#[test]
fn a_pull_does_not_replace_an_ignored_file() {
    for how in [PullHow::FastForward, PullHow::Merge, PullHow::Rebase] {
        for (theirs, mine) in [(".env", ".env"), ("local/settings", "local")] {
            let fixture = Fixture::new();
            if how != PullHow::FastForward {
                commit(&fixture.work, "ours", "ours\n");
            }
            if let Some(folder) = Path::new(theirs).parent() {
                std::fs::create_dir_all(fixture.source.join(folder)).unwrap();
            }
            fixture.advance(theirs, "theirs\n");
            std::fs::write(fixture.work.join(".git/info/exclude"), format!("{mine}\n")).unwrap();
            std::fs::write(fixture.work.join(mine), "mine\n").unwrap();
            let before = fixture.subjects();
            let outcome = fixture.pull(how);
            let MutationOutcome::NotApplied { failure } = outcome else {
                panic!("{how:?} {theirs}: {outcome:?}");
            };
            assert!(failure.to_string().contains(mine), "{failure}");
            assert_eq!(
                std::fs::read_to_string(fixture.work.join(mine)).unwrap(),
                "mine\n"
            );
            assert_eq!(fixture.subjects(), before);
            std::fs::remove_file(fixture.work.join(mine)).unwrap();
            assert!(matches!(fixture.pull(how), MutationOutcome::Applied { .. }));
        }
    }
}

/// A merge keeps a file untracked that only this side stopped tracking, so the
/// copy left on disk is safe, unless the remote changed the file meanwhile.
#[test]
fn a_merge_asks_about_an_untracked_file_only_where_it_would_write_it() {
    for changed in [false, true] {
        let fixture = Fixture::new();
        fixture.advance(".env", "shared\n");
        assert!(matches!(
            fixture.pull(PullHow::FastForward),
            MutationOutcome::Applied { .. }
        ));
        git(&fixture.work, &["rm", "-q", "--cached", ".env"]);
        git(&fixture.work, &["commit", "-qm", "untrack"]);
        std::fs::write(fixture.work.join(".git/info/exclude"), ".env\n").unwrap();
        std::fs::write(fixture.work.join(".env"), "mine\n").unwrap();
        fixture.advance(if changed { ".env" } else { "theirs" }, "theirs\n");
        let outcome = fixture.pull(PullHow::Merge);
        if changed {
            let MutationOutcome::NotApplied { failure } = outcome else {
                panic!("{outcome:?}");
            };
            assert!(failure.to_string().contains(".env"), "{failure}");
        } else {
            assert!(
                matches!(outcome, MutationOutcome::Applied { .. }),
                "{outcome:?}"
            );
            assert!(fixture.work.join("theirs").exists());
        }
        let kept = std::fs::read_to_string(fixture.work.join(".env")).unwrap();
        assert_eq!(kept, "mine\n");
    }
}

/// A rebase writes the file again for the commit that added it, and removes
/// it with the one that stopped tracking it.
#[test]
fn a_rebase_does_not_delete_a_file_the_branch_stopped_tracking() {
    let fixture = Fixture::new();
    fixture.advance("theirs", "theirs\n");
    std::fs::write(fixture.work.join(".git/info/exclude"), ".env\n").unwrap();
    std::fs::write(fixture.work.join(".env"), "mine\n").unwrap();
    git(&fixture.work, &["add", "-f", ".env"]);
    git(&fixture.work, &["commit", "-qm", "track"]);
    git(&fixture.work, &["rm", "-q", "--cached", ".env"]);
    git(&fixture.work, &["commit", "-qm", "untrack"]);
    let outcome = fixture.pull(PullHow::Rebase);
    let MutationOutcome::NotApplied { failure } = outcome else {
        panic!("{outcome:?}");
    };
    assert!(failure.to_string().contains(".env"), "{failure}");
    let kept = std::fs::read_to_string(fixture.work.join(".env")).unwrap();
    assert_eq!(kept, "mine\n");
}

/// By the time Git runs this hook the branch has its new commits, which
/// `git merge --abort` leaves in place, so they are not said to be missing.
#[cfg(unix)]
#[test]
fn a_join_cut_off_in_the_hook_after_it_is_not_reported_as_undone() {
    for (how, ours) in [(PullHow::Merge, true), (PullHow::FastForward, false)] {
        let fixture = Fixture::new();
        fixture.advance("theirs", "theirs\n");
        if ours {
            commit(&fixture.work, "ours", "ours\n");
        }
        let outcome = pull_cancelled_in_hook(&fixture, how, "post-merge");
        assert!(
            matches!(outcome, MutationOutcome::PartiallyApplied { .. }),
            "{how:?}: {outcome:?}"
        );
        assert_eq!(fixture.operation(), None, "{how:?}");
        assert_eq!(fixture.tracking().1, 0, "{how:?}");
        assert!(
            git_output(&fixture.work, &["status", "--porcelain"]).is_empty(),
            "{how:?}"
        );
    }
}

/// Cancelling while Git joins the branches lets it finish.
#[test]
fn cancelling_does_not_interrupt_a_join() {
    let fixture = Fixture::new();
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let command = service().git_mutation(&fixture.work, ["commit", "--allow-empty", "-m", "join"]);
    let outcome = join(&service(), &command, JOIN_GRACE, &cancellation);
    assert!(
        matches!(outcome, MutationOutcome::Applied { .. }),
        "{outcome:?}"
    );
    assert_eq!(fixture.subjects(), "join\nfile\n");
}

/// Another worktree of the repository is fetching, from a remote that may
/// never answer.
#[test]
fn a_fetch_waiting_for_another_can_be_cancelled() {
    let fixture = Fixture::new();
    let common_dir = service()
        .common_dir(&fixture.work, &CancellationToken::new())
        .unwrap();
    let other = REMOTE_FETCHES.lock(&common_dir);
    let cancellation = CancellationToken::new();
    let outcome = std::thread::scope(|scope| {
        let waiting =
            scope.spawn(|| fetch(&service(), &fixture.work, "origin", &cancellation).unwrap());
        std::thread::sleep(Duration::from_millis(100));
        assert!(!waiting.is_finished());
        cancellation.cancel();
        waiting.join().unwrap()
    });
    assert!(
        matches!(outcome, MutationOutcome::NotApplied { .. }),
        "{outcome:?}"
    );
    drop(other);
    assert!(matches!(
        fetch(
            &service(),
            &fixture.work,
            "origin",
            &CancellationToken::new()
        )
        .unwrap(),
        MutationOutcome::Applied { .. }
    ));
}

#[test]
fn a_cancelled_fetch_changes_nothing() {
    let fixture = Fixture::new();
    fixture.advance("theirs", "theirs\n");
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let outcome = fetch(&service(), &fixture.work, "origin", &cancellation).unwrap();
    assert!(
        matches!(outcome, MutationOutcome::NotApplied { .. }),
        "{outcome:?}"
    );
    assert_eq!(fixture.tracking(), (0, 0));
}

/// Adds a repository with a commit of its own at `folder`, which may have
/// files already.
fn nest(folder: &Path) {
    std::fs::create_dir_all(folder).unwrap();
    git(folder, &["init", "--quiet"]);
    git(
        folder,
        &["commit", "--quiet", "--allow-empty", "-m", "nested"],
    );
}

/// A pull that is refused for the repository at `named`, and goes through
/// once that is moved away as the refusal says.
fn refused_until_moved(fixture: &Fixture, how: PullHow, named: &str) {
    let before = fixture.subjects();
    let outcome = fixture.pull(how);
    let MutationOutcome::NotApplied {
        failure: MutationFailure::Rejected { reason },
    } = outcome
    else {
        panic!("{how:?} {named}: {outcome:?}");
    };
    assert!(
        reason.contains(&format!("could delete {named}, a Git repository")),
        "{reason}"
    );
    assert_eq!(fixture.subjects(), before);
    assert_eq!(fixture.operation(), None);
    let moved = fixture.work.with_file_name("moved");
    std::fs::rename(fixture.work.join(named), moved).unwrap();
    let outcome = fixture.pull(how);
    assert!(
        matches!(outcome, MutationOutcome::Applied { .. }),
        "{how:?} {named}: {outcome:?}"
    );
}

/// Git deletes a folder whole for a file that takes its place, and the
/// repository in it with it.
#[test]
fn a_pull_does_not_delete_a_repository_in_a_folder_it_replaces() {
    for how in [PullHow::FastForward, PullHow::Merge, PullHow::Rebase] {
        for (nested, named) in [("lib", "lib/.git"), ("lib/inner", "lib/inner")] {
            let fixture = Fixture::new();
            std::fs::create_dir(fixture.source.join("lib")).unwrap();
            fixture.advance("lib/a", "a\n");
            assert!(matches!(
                fixture.pull(PullHow::FastForward),
                MutationOutcome::Applied { .. }
            ));
            if how != PullHow::FastForward {
                commit(&fixture.work, "ours", "ours\n");
            }
            std::fs::write(fixture.work.join(".git/info/exclude"), "inner\n").unwrap();
            nest(&fixture.work.join(nested));
            git(&fixture.source, &["rm", "--quiet", "-r", "lib"]);
            fixture.advance("lib", "a file\n");
            refused_until_moved(&fixture, how, named);
            assert!(fixture.work.join("lib").is_file());
        }
    }
}

#[test]
fn a_pull_does_not_delete_a_submodule_it_replaces_with_a_file() {
    for how in [PullHow::FastForward, PullHow::Merge, PullHow::Rebase] {
        let fixture = Fixture::new();
        nest(&fixture.source.join("lib"));
        git(&fixture.source, &["add", "lib"]);
        git(&fixture.source, &["commit", "--quiet", "-m", "submodule"]);
        git(&fixture.source, &["push"]);
        assert!(matches!(
            fixture.pull(PullHow::FastForward),
            MutationOutcome::Applied { .. }
        ));
        if how != PullHow::FastForward {
            commit(&fixture.work, "ours", "ours\n");
        }
        nest(&fixture.work.join("lib"));
        git(&fixture.source, &["rm", "--quiet", "--cached", "lib"]);
        std::fs::remove_dir_all(fixture.source.join("lib")).unwrap();
        fixture.advance("lib", "a file\n");
        refused_until_moved(&fixture, how, "lib");
        assert!(fixture.work.join("lib").is_file());
    }
}

/// A commit of the branch's own can put the file there for a moment.
#[test]
fn a_rebase_does_not_delete_a_repository_for_a_file_that_a_later_commit_replaced() {
    for how in [PullHow::Merge, PullHow::Rebase] {
        let fixture = Fixture::new();
        commit(&fixture.work, "lib", "a file\n");
        git(&fixture.work, &["rm", "--quiet", "lib"]);
        std::fs::create_dir(fixture.work.join("lib")).unwrap();
        commit(&fixture.work, "lib/a", "a\n");
        nest(&fixture.work.join("lib"));
        fixture.advance("theirs", "theirs\n");
        if how == PullHow::Rebase {
            refused_until_moved(&fixture, how, "lib/.git");
        } else {
            let outcome = fixture.pull(how);
            assert!(
                matches!(outcome, MutationOutcome::Applied { .. }),
                "{outcome:?}"
            );
            assert!(fixture.work.join("lib/.git").exists());
        }
    }
}

/// Git leaves the repository in place then.
#[test]
fn a_pull_that_keeps_the_folder_of_a_repository_goes_through() {
    for submodule in [false, true] {
        let fixture = Fixture::new();
        std::fs::create_dir(fixture.source.join("lib")).unwrap();
        fixture.advance("lib/a", "a\n");
        assert!(matches!(
            fixture.pull(PullHow::FastForward),
            MutationOutcome::Applied { .. }
        ));
        nest(&fixture.work.join("lib"));
        if submodule {
            git(&fixture.source, &["rm", "--quiet", "-r", "lib"]);
            nest(&fixture.source.join("lib"));
            git(&fixture.source, &["add", "lib"]);
            git(&fixture.source, &["commit", "--quiet", "-m", "submodule"]);
            git(&fixture.source, &["push"]);
        } else {
            fixture.advance("lib/a", "changed\n");
        }
        let outcome = fixture.pull(PullHow::FastForward);
        assert!(
            matches!(outcome, MutationOutcome::Applied { .. }),
            "{outcome:?}"
        );
        assert_eq!(fixture.tracking(), (0, 0));
        assert!(fixture.work.join("lib/.git").exists());
    }
}

/// Git shows nothing of what is in the folder of a submodule that isn't
/// checked out.
#[test]
fn a_pull_does_not_delete_files_in_a_submodule_that_is_not_checked_out() {
    for how in [PullHow::FastForward, PullHow::Merge, PullHow::Rebase] {
        for submodule in ["lib", "lib/inner"] {
            let fixture = Fixture::new();
            nest(&fixture.source.join(submodule));
            git(&fixture.source, &["add", submodule]);
            git(&fixture.source, &["commit", "--quiet", "-m", "submodule"]);
            git(&fixture.source, &["push"]);
            assert!(matches!(
                fixture.pull(PullHow::FastForward),
                MutationOutcome::Applied { .. }
            ));
            if how != PullHow::FastForward {
                commit(&fixture.work, "ours", "ours\n");
            }
            let mine = fixture.work.join(submodule).join("mine");
            std::fs::write(&mine, "mine\n").unwrap();
            git(&fixture.source, &["rm", "--quiet", "-r", "--cached", "lib"]);
            std::fs::remove_dir_all(fixture.source.join("lib")).unwrap();
            fixture.advance("lib", "a file\n");

            let before = fixture.subjects();
            let outcome = fixture.pull(how);
            let MutationOutcome::NotApplied {
                failure: MutationFailure::Rejected { reason },
            } = outcome
            else {
                panic!("{how:?} {submodule}: {outcome:?}");
            };
            assert!(
                reason.contains(&format!("could delete the files in {submodule}, ")),
                "{reason}"
            );
            assert_eq!(fixture.subjects(), before);
            assert_eq!(fixture.operation(), None);

            std::fs::rename(&mine, fixture.work.with_file_name("moved")).unwrap();
            let outcome = fixture.pull(how);
            assert!(
                matches!(outcome, MutationOutcome::Applied { .. }),
                "{how:?} {submodule}: {outcome:?}"
            );
            assert!(fixture.work.join("lib").is_file());
        }
    }
}

/// A commit after HEAD that adds this many files, whose names alone are more
/// than a command may print by default. None of them is on the disk.
fn commit_much(worktree: &Path) -> (String, usize) {
    const FILES: usize = 5000;
    let run = |arguments: &[&str], input: String| {
        let service = service();
        let output = service
            .run_checked(
                &service
                    .git_read(worktree, arguments.iter().copied())
                    .stdin(input),
                &CancellationToken::new(),
            )
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let blob = run(&["hash-object", "-w", "--stdin"], String::new());
    let files = (0..FILES).map(|file| format!("100644 blob {blob}\t{file}\n"));
    let mut tree = run(&["mktree"], files.collect());
    let folder = "folder".repeat(40);
    for _ in 0..15 {
        tree = run(&["mktree"], format!("040000 tree {tree}\t{folder}\n"));
    }
    let commit = run(
        &["commit-tree", &tree, "-p", "HEAD", "-m", "much"],
        String::new(),
    );
    (commit, FILES)
}

/// Failing to read these would leave no way to pull, or out of what a pull
/// left stopped.
#[test]
fn a_commit_with_very_many_files_can_be_looked_through() {
    let fixture = Fixture::new();
    let work = &fixture.work;
    let service = service();
    let cancel = CancellationToken::new();
    let (much, files) = commit_much(work);
    for how in [PullHow::FastForward, PullHow::Merge] {
        let written = written_by_joining(&service, work, &much, how, &cancel).unwrap();
        assert_eq!(written.len(), files, "{how:?}");
    }

    let sequencer = work.join(".git/sequencer");
    std::fs::create_dir(&sequencer).unwrap();
    std::fs::write(
        sequencer.join("todo"),
        format!("pick {much} stopped\npick {much} later\n"),
    )
    .unwrap();
    let kind = OperationKind::CherryPick;
    let written = replaced_folders::written_by_later_steps(&service, work, kind, &cancel).unwrap();
    assert_eq!(written.len(), files);

    git(work, &["update-ref", "HEAD", &much]);
    let written =
        written_by_joining(&service, work, "origin/main", PullHow::Rebase, &cancel).unwrap();
    // And the one of the branch that the commit has taken out.
    assert_eq!(written.len(), files + 1);
    let kind = OperationKind::Merge;
    let begun_at = replaced_folders::begun_at(&service, work, kind, &cancel)
        .unwrap()
        .unwrap();
    let written =
        replaced_folders::put_back_by_abort(&service, work, kind, &begun_at, None, &cancel)
            .unwrap();
    assert_eq!(written.len(), files);
}

/// The user can tell Git to leave out what a first commit has.
#[test]
fn the_files_of_a_first_commit_count_whatever_the_settings() {
    let fixture = Fixture::new();
    let work = &fixture.work;
    let service = service();
    let cancel = CancellationToken::new();
    git(work, &["config", "log.showRoot", "false"]);
    git(work, &["checkout", "--quiet", "--orphan", "other"]);
    commit(work, "lib", "a file\n");
    let has_lib = |files: &[Written]| {
        files
            .iter()
            .any(|file| file.path.as_path() == Path::new("lib"))
    };
    let rebased =
        written_by_joining(&service, work, "origin/main", PullHow::Rebase, &cancel).unwrap();
    assert!(has_lib(&rebased));

    let head = String::from_utf8(git_output(work, &["rev-parse", "HEAD"])).unwrap();
    let head = head.trim();
    let sequencer = work.join(".git/sequencer");
    std::fs::create_dir(&sequencer).unwrap();
    std::fs::write(
        sequencer.join("todo"),
        format!("pick {head} stopped\npick {head} later\n"),
    )
    .unwrap();
    let kind = OperationKind::CherryPick;
    let picked = replaced_folders::written_by_later_steps(&service, work, kind, &cancel).unwrap();
    assert!(has_lib(&picked));
}
