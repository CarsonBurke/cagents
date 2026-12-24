use super::super::test_fixture::git::{IsolatedExecutor, git, git_output};
use super::*;

/// Git as the other fixtures run it, keeping each fetch it was given.
#[derive(Default)]
struct Fetches(Mutex<Vec<CommandSpec>>);

impl ProcessExecutor for Fetches {
    fn execute(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        if command.arguments.iter().any(|argument| argument == "fetch") {
            self.0.lock().unwrap().push(command.clone());
        }
        IsolatedExecutor.execute(command, cancellation)
    }
}

struct Fixture {
    _directory: tempfile::TempDir,
    work: PathBuf,
    origin: PathBuf,
    executor: Arc<Fetches>,
}

impl Fixture {
    /// `work`, cloned with `options` from `origin`, which has gone on since.
    fn cloned(options: &[&str]) -> Self {
        let directory = crate::test_fixture::tempdir().unwrap();
        let origin = directory.path().join("origin");
        let work = directory.path().join("work");
        git(directory.path(), &["init", "-q", "-b", "main", "origin"]);
        git(&origin, &["commit", "-q", "--allow-empty", "-m", "first"]);
        git(&origin, &["commit", "-q", "--allow-empty", "-m", "second"]);
        git(&origin, &["config", "uploadpack.allowFilter", "true"]);
        git(&origin, &["branch", "topic"]);
        // Only an address that isn't a bare path is cloned shallow or partial.
        let address = format!("file://{}", origin.display());
        let mut arguments = vec!["clone", "-q"];
        arguments.extend(options);
        arguments.extend([address.as_str(), "work"]);
        git(directory.path(), &arguments);
        git(&origin, &["commit", "-q", "--allow-empty", "-m", "third"]);
        Self {
            _directory: directory,
            work,
            origin,
            executor: Arc::default(),
        }
    }

    fn refresh(
        &self,
        reference: &str,
        track: bool,
    ) -> Result<Option<ProcessFailure>, RepositoryError> {
        let service = RepositoryService::new("git", self.executor.clone());
        service.refresh_base(
            &self.work,
            &self.work.join(".git"),
            &RemoteBase { reference, track },
            &CancellationToken::new(),
        )
    }

    fn fetches(&self) -> Vec<CommandSpec> {
        self.executor.0.lock().unwrap().clone()
    }
}

fn oid(repository: &Path, revision: &str) -> String {
    String::from_utf8(git_output(repository, &["rev-parse", "--verify", revision])).unwrap()
}

#[test]
fn a_base_becomes_what_the_remote_has_and_nothing_else_moves() {
    for options in [&[][..], &["--depth=1"], &["--filter=blob:none"]] {
        let fixture = Fixture::cloned(options);
        git(&fixture.origin, &["branch", "-f", "topic", "main"]);
        git(&fixture.origin, &["tag", "v1"]);
        let single = options.contains(&"--depth=1");
        let topic = (!single).then(|| oid(&fixture.work, "refs/remotes/origin/topic"));
        assert!(
            fixture
                .refresh("refs/remotes/origin/main", false)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            oid(&fixture.work, "refs/remotes/origin/main"),
            oid(&fixture.origin, "main"),
            "{options:?}"
        );
        if let Some(topic) = topic {
            assert_eq!(oid(&fixture.work, "refs/remotes/origin/topic"), topic);
        }
        assert_ne!(
            oid(&fixture.work, "main"),
            oid(&fixture.origin, "main"),
            "a local branch stays where it is"
        );
        assert!(git_output(&fixture.work, &["tag", "--list"]).is_empty());
        assert!(!fixture.work.join(".git/FETCH_HEAD").exists());
    }
}

#[test]
fn nobody_is_asked_to_sign_in_for_a_base_that_is_here() {
    let fixture = Fixture::cloned(&[]);
    fixture.refresh("refs/remotes/origin/main", false).unwrap();
    // Going on from a branch is worth signing in for, and waiting.
    fixture.refresh("refs/remotes/origin/topic", true).unwrap();
    let fetches = fixture.fetches();
    let [recent, tracked] = &fetches[..] else {
        panic!("{fetches:?}");
    };
    let asks = |command: &CommandSpec| {
        command.environment.get(OsStr::new("SSH_ASKPASS_REQUIRE")) != Some(&"never".into())
    };
    assert!(!asks(recent));
    assert!(recent.timeout.is_some_and(|timeout| timeout <= LIMIT));
    assert!(asks(tracked));
    assert!(tracked.timeout.is_none_or(|timeout| timeout > LIMIT));
    // What Git starts to remember a password outlives the fetch, and must not
    // keep the operation's lease.
    assert!(fetches.iter().all(|fetch| fetch.inherited_lease.is_none()));
}

#[test]
fn a_remote_that_is_gone_leaves_what_was_fetched() {
    let fixture = Fixture::cloned(&[]);
    let fetched = oid(&fixture.work, "refs/remotes/origin/main");
    git(
        &fixture.work,
        &["remote", "set-url", "origin", "/nonexistent/origin.git"],
    );
    let failure = fixture
        .refresh("refs/remotes/origin/main", false)
        .unwrap()
        .expect("the remote can't be reached");
    assert!(failure.stderr_reason().is_some(), "{failure:?}");
    assert_eq!(oid(&fixture.work, "refs/remotes/origin/main"), fetched);
    // One that was never fetched has nothing to fall back on.
    assert!(fixture.refresh("refs/remotes/origin/other", false).is_err());
    // A remote that was removed left refs nothing fetches any more.
    git(
        &fixture.work,
        &["config", "--remove-section", "remote.origin"],
    );
    assert!(
        fixture
            .refresh("refs/remotes/origin/main", false)
            .unwrap()
            .is_none()
    );
    assert_eq!(fixture.fetches().len(), 2);
}

#[test]
fn the_remote_head_refreshes_the_branch_it_stands_for() {
    let fixture = Fixture::cloned(&[]);
    assert!(
        fixture
            .refresh("refs/remotes/origin/HEAD", false)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        oid(&fixture.work, "refs/remotes/origin/HEAD"),
        oid(&fixture.origin, "main")
    );
    assert_eq!(
        git_output(&fixture.work, &["symbolic-ref", "refs/remotes/origin/HEAD"]),
        b"refs/remotes/origin/main\n"
    );
}

/// A pull request's head, kept as `origin/pr/7`, isn't a branch `pr/7`.
#[test]
fn a_base_is_fetched_from_what_the_remote_calls_it() {
    let fixture = Fixture::cloned(&[]);
    let pull = "refs/remotes/origin/pr/7";
    git(&fixture.origin, &["update-ref", "refs/pull/7/head", "main"]);
    git(&fixture.origin, &["branch", "pr/7", "main~2"]);
    git(&fixture.work, &["update-ref", pull, "main"]);
    // Nothing keeps it up to date yet, so nothing is fetched into it.
    git(
        &fixture.work,
        &[
            "config",
            "remote.origin.fetch",
            "+refs/heads/main:refs/remotes/origin/main",
        ],
    );
    assert!(fixture.refresh(pull, false).unwrap().is_none());
    assert!(fixture.fetches().is_empty());
    git(
        &fixture.work,
        &[
            "config",
            "--add",
            "remote.origin.fetch",
            "+refs/pull/*/head:refs/remotes/origin/pr/*",
        ],
    );
    assert!(fixture.refresh(pull, false).unwrap().is_none());
    assert_eq!(
        oid(&fixture.work, pull),
        oid(&fixture.origin, "refs/pull/7/head")
    );
}

#[test]
fn a_turn_is_waited_for_only_so_long() {
    let locks = MutationLocks::new();
    let common_dir = Path::new("/repo/.git");
    let token = CancellationToken::new();
    let held = locks.lock(common_dir);
    assert!(
        locks
            .lock_within(common_dir, Duration::from_millis(20), &token)
            .is_none()
    );
    drop(held);
    assert!(
        locks
            .lock_within(common_dir, Duration::ZERO, &token)
            .is_some()
    );
}
