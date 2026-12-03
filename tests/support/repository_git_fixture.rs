//! Isolated real Git worktrees used by the repository and journal contracts.
use std::{
    ffi::OsStr,
    fmt, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use cagents::repository::{
    CancellationToken, CommandSpec, Oid, ProcessExecutor, ProcessFailure, ProcessOutput,
    RepositoryService, RepositorySnapshot, SystemProcessExecutor,
};

/// Applies configuration isolation and a fixed identity to every command,
/// including the ones the service builds itself.
pub(super) struct IsolatedExecutor(pub(super) SystemProcessExecutor);

impl ProcessExecutor for IsolatedExecutor {
    fn execute(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        self.0.execute(&isolate(command.clone()), cancellation)
    }
}

pub(super) fn isolate(command: CommandSpec) -> CommandSpec {
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Cagents Contract")
        .env("GIT_AUTHOR_EMAIL", "contract@example.invalid")
        .env("GIT_COMMITTER_NAME", "Cagents Contract")
        .env("GIT_COMMITTER_EMAIL", "contract@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
}

pub(super) struct Fixture {
    pub(super) root: tempfile::TempDir,
    pub(super) git: PathBuf,
}

impl Fixture {
    /// Returns `None` when `git` is not installed, so the suite skips instead
    /// of failing on a machine without it.
    pub(super) fn new() -> Option<Self> {
        Self::new_in(None)
    }

    pub(super) fn new_in(base: Option<&Path>) -> Option<Self> {
        let git = PathBuf::from("git");
        let mut probe = Command::new(&git);
        probe.arg("--version");
        if probe.output().is_err() {
            eprintln!("skipping: `git` is not available on PATH");
            return None;
        }
        let root = base
            .map_or_else(tempfile::tempdir, tempfile::tempdir_in)
            .expect("temporary directory");
        let fixture = Self { root, git };
        fixture.run(
            fixture.root.path(),
            &["init", "--bare", "-b", "main", "origin.git"],
        );
        fixture.run(fixture.root.path(), &["init", "-b", "main", "work"]);
        // Repository-local identity as well as the environment override, so a
        // hook or a subprocess that ignores the environment still commits.
        fixture.run(
            &fixture.work(),
            &["config", "user.name", "Cagents Contract"],
        );
        fixture.run(
            &fixture.work(),
            &["config", "user.email", "contract@example.invalid"],
        );
        fixture.run(&fixture.work(), &["config", "commit.gpgsign", "false"]);
        fixture.run(&fixture.work(), &["config", "diff.renames", "true"]);
        Some(fixture)
    }

    pub(super) fn work(&self) -> PathBuf {
        self.root.path().join("work")
    }

    pub(super) fn origin(&self) -> PathBuf {
        self.root.path().join("origin.git")
    }

    pub(super) fn service(&self) -> RepositoryService<IsolatedExecutor> {
        RepositoryService::new(&self.git, Arc::new(IsolatedExecutor(SystemProcessExecutor)))
    }

    /// Runs a raw `git` command and requires success, so a broken fixture fails
    /// where it was set up rather than inside an assertion.
    ///
    /// Arguments are `OsStr` rather than `str` because a ref name is an
    /// arbitrary byte string and one of these tests has to hand `git` a branch
    /// name that no encoding decodes.
    pub(super) fn run<S: AsRef<OsStr> + fmt::Debug>(&self, cwd: &Path, arguments: &[S]) -> Vec<u8> {
        let mut command = Command::new(&self.git);
        command.current_dir(cwd).args(arguments);
        command
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", "Cagents Contract")
            .env("GIT_AUTHOR_EMAIL", "contract@example.invalid")
            .env("GIT_COMMITTER_NAME", "Cagents Contract")
            .env("GIT_COMMITTER_EMAIL", "contract@example.invalid")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE");
        let output = command.output().expect("git runs");
        assert!(
            output.status.success(),
            "git {arguments:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    pub(super) fn git_in_work<S: AsRef<OsStr> + fmt::Debug>(&self, arguments: &[S]) -> Vec<u8> {
        self.run(&self.work(), arguments)
    }

    /// Runs a raw `git` command that is expected to fail, and returns its
    /// stderr so a test can pin the reason Git gave.
    pub(super) fn run_failing(&self, cwd: &Path, arguments: &[&str]) -> String {
        self.run_failing_status(cwd, arguments).1
    }

    /// The same, keeping the exit status: Git separates a refusal it made
    /// before writing anything, which is an `error()` and exit 1, from a
    /// failure raised inside a write loop, which reaches `exit` as 255. A test
    /// that pins only the wording cannot tell those apart.
    pub(super) fn run_failing_status(
        &self,
        cwd: &Path,
        arguments: &[&str],
    ) -> (Option<i32>, String) {
        let mut command = Command::new(&self.git);
        command.current_dir(cwd).args(arguments);
        command
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE");
        let output = command.output().expect("git runs");
        assert!(
            !output.status.success(),
            "git {arguments:?} was expected to fail"
        );
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    pub(super) fn text(&self, arguments: &[&str]) -> String {
        String::from_utf8(self.git_in_work(arguments))
            .expect("UTF-8 git output")
            .trim_end()
            .to_owned()
    }

    pub(super) fn write(&self, relative: &str, contents: &[u8]) {
        let path = self.work().join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent directory");
        }
        fs::write(path, contents).expect("write fixture file");
    }

    pub(super) fn commit(&self, message: &str) -> Oid {
        self.git_in_work(&["commit", "--quiet", "-m", message]);
        self.head()
    }

    pub(super) fn commit_all(&self, message: &str) -> Oid {
        self.git_in_work(&["add", "-A"]);
        self.commit(message)
    }

    pub(super) fn head(&self) -> Oid {
        Oid::parse(self.text(&["rev-parse", "HEAD"])).expect("full object id")
    }

    pub(super) fn porcelain(&self) -> String {
        self.text(&["status", "--porcelain"])
    }

    pub(super) fn snapshot(&self) -> RepositorySnapshot {
        self.service()
            .snapshot(&self.work(), &CancellationToken::new())
            .expect("snapshot")
    }
}
