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

#[test]
fn a_cancelled_pull_changes_nothing() {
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
