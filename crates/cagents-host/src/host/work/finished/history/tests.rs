use super::*;
use std::path::PathBuf;

fn git(directory: &Path, arguments: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
        .args(["-c", "core.hooksPath=/dev/null", "-C"])
        .arg(directory)
        .args(arguments)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.com")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.com")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// A repository with a linked worktree on `topic`, which has one commit.
struct Fixture {
    _root: tempfile::TempDir,
    repository: PathBuf,
    worktree: PathBuf,
    private: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let (repository, worktree) = (base.join("repository"), base.join("worktree"));
        git(&base, &["init", "-q", "-b", "main", "repository"]);
        let fixture = Self {
            _root: root,
            private: repository.join(".git/worktrees/worktree"),
            repository,
            worktree,
        };
        fixture.commit_in(&fixture.repository, "base");
        git(
            &fixture.repository,
            &["worktree", "add", "-q", "-b", "topic", "../worktree"],
        );
        fixture.commit("work");
        fixture
    }

    fn commit_in(&self, directory: &Path, message: &str) -> String {
        git(directory, &["commit", "-q", "--allow-empty", "-m", message]);
        git(directory, &["rev-parse", "HEAD"])
    }

    fn commit(&self, message: &str) -> String {
        self.commit_in(&self.worktree, message)
    }

    fn held(&self) -> Result<(), String> {
        ensure_held(&self.worktree, &CancellationToken::new())
    }

    fn stays(&self, why: &str) {
        let error = self.held().unwrap_err();
        assert!(error.contains(why), "{error}");
    }

    fn log(&self) -> PathBuf {
        self.private.join("logs/HEAD")
    }
}

const NOWHERE: &str = "is on no branch or tag";

#[test]
fn a_commit_made_on_no_branch_keeps_the_worktree_until_something_holds_it() {
    let fixture = Fixture::new();
    assert_eq!(fixture.held(), Ok(()));
    git(&fixture.worktree, &["switch", "-q", "--detach"]);
    let idea = fixture.commit("idea");
    git(&fixture.worktree, &["switch", "-q", "topic"]);
    fixture.stays(NOWHERE);
    fixture.stays(&idea[..12]);
    // A remote's branch may go with the next fetch.
    git(
        &fixture.repository,
        &["update-ref", "refs/remotes/origin/idea", &idea],
    );
    fixture.stays(NOWHERE);
    git(&fixture.repository, &["tag", "idea", &idea]);
    assert_eq!(fixture.held(), Ok(()));
    git(&fixture.repository, &["tag", "-d", "idea"]);
    git(
        &fixture.repository,
        &["update-ref", "refs/remotes/origin/main", &idea],
    );
    assert_eq!(fixture.held(), Ok(()));
}

#[test]
fn an_amended_or_reset_commit_keeps_the_worktree() {
    let fixture = Fixture::new();
    git(
        &fixture.worktree,
        &["commit", "-q", "--amend", "--allow-empty", "-m", "reworded"],
    );
    fixture.stays(NOWHERE);

    let fixture = Fixture::new();
    git(&fixture.worktree, &["reset", "-q", "--hard", "main"]);
    fixture.stays(NOWHERE);
}

#[test]
fn a_commit_that_only_orig_head_names_keeps_the_worktree() {
    let fixture = Fixture::new();
    let elsewhere = git(
        &fixture.repository,
        &["commit-tree", "-m", "elsewhere", "HEAD^{tree}"],
    );
    let original = fixture.private.join("ORIG_HEAD");
    fs::write(&original, format!("{elsewhere}\n")).unwrap();
    fixture.stays(NOWHERE);
    fs::write(&original, "").unwrap();
    fixture.stays("ORIG_HEAD can't be read");
    fs::remove_file(&original).unwrap();
    assert_eq!(fixture.held(), Ok(()));
}

#[test]
fn changes_that_a_merge_set_aside_keep_the_worktree() {
    let fixture = Fixture::new();
    let changes = git(&fixture.worktree, &["rev-parse", "HEAD"]);
    fs::write(
        fixture.private.join("MERGE_AUTOSTASH"),
        format!("{changes}\n"),
    )
    .unwrap();
    fixture.stays("changes that a merge set aside");
}

#[test]
fn an_incomplete_log_keeps_the_worktree() {
    let fixture = Fixture::new();
    let whole = fs::read_to_string(fixture.log()).unwrap();
    let write = |log: &str| fs::write(fixture.log(), log).unwrap();
    let incomplete = "is incomplete";
    write("");
    fixture.stays(incomplete);
    write(whole.trim_end());
    fixture.stays(incomplete);
    write(&format!("{whole}\0\0\0\n"));
    fixture.stays(incomplete);
    // Expired from its start.
    write(whole.split_once('\n').unwrap().1);
    fixture.stays(incomplete);
    // One line is missing in between.
    write(&whole);
    fixture.commit("more");
    let longer = fs::read_to_string(fixture.log()).unwrap();
    let mut lines: Vec<_> = longer.lines().collect();
    lines.remove(lines.len() - 2);
    write(&format!("{}\n", lines.join("\n")));
    fixture.stays(incomplete);
    // The end is missing, so it was elsewhere since.
    write(&whole);
    fixture.stays("doesn't end at its commit");
    write(&longer);
    assert_eq!(fixture.held(), Ok(()));
    fs::remove_file(fixture.log()).unwrap();
    fixture.stays("can't be read");
}

#[test]
fn a_commit_git_no_longer_has_keeps_the_worktree() {
    let fixture = Fixture::new();
    let gone = "1".repeat(40);
    fs::write(fixture.private.join("ORIG_HEAD"), format!("{gone}\n")).unwrap();
    fixture.stays("its commits can't be read");
}

#[test]
fn a_renamed_branch_leaves_the_log_whole() {
    let fixture = Fixture::new();
    git(&fixture.worktree, &["branch", "-m", "renamed"]);
    fixture.commit("more");
    assert_eq!(fixture.held(), Ok(()));
}
