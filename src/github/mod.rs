//! GitHub adapters that use the shared library's checkout and UI services.

use std::{collections::HashMap, path::Path};

use crate::{
    process::{CancellationToken, ProcessExecutor},
    repository::{RemoteRecord, RepositoryService},
};

pub use cagents_repository::github::*;

pub mod review_requests {
    pub use cagents_repository::github::review_requests::*;

    pub mod shared {
        use crate::notifications::review::MonitorUpdate;
        use crate::{github::GitHubRepoKey, process::CancellationToken};

        pub use cagents_repository::github::review_requests::shared::*;

        pub fn poll_observing(
            repository: &GitHubRepoKey,
            cancellation: &CancellationToken,
            report: impl Fn(MonitorUpdate) -> Result<(), String>,
        ) -> Result<PollResult, String> {
            let result = poll(repository, cancellation)?;
            // A daemon can adopt a census from the shared cache even if another
            // process fetched the last page.
            if let Some(census) = &result.census
                && let Err(error) = report(MonitorUpdate::Completed(census.clone()))
            {
                tracing::debug!(%error, "completed review census was not reported");
            }
            Ok(result)
        }
    }
}

/// The repository `worktree` pushes `branch` to.
pub fn worktree_head_repository(
    worktree: &Path,
    branch: &str,
    cancellation: &CancellationToken,
) -> Option<GitHubRepoKey> {
    pushed_repository(&GitHubService::system("gh"), worktree, branch, cancellation)
}

fn pushed_repository<E: ProcessExecutor>(
    gh: &GitHubService<E>,
    worktree: &Path,
    branch: &str,
    cancellation: &CancellationToken,
) -> Option<GitHubRepoKey> {
    let branch = crate::repository::ValidatedBranchName::parse(branch).ok()?;
    let remote = RepositoryService::system("git")
        .branch_remote(worktree, &branch, cancellation)
        .ok()??;
    gh.remote_repository(worktree, &published_url(remote)?, cancellation)
}

/// [`worktree_head_repository`] for each checkout and its branch, in their
/// order. One command answers all of a repository's usual checkouts.
pub fn worktree_head_repositories<'a, E: ProcessExecutor, G: ProcessExecutor>(
    service: &RepositoryService<E>,
    gh: &GitHubService<G>,
    checkouts: impl IntoIterator<Item = (&'a Path, &'a str)>,
    cancellation: &CancellationToken,
) -> Vec<Option<GitHubRepoKey>> {
    let checkouts = checkouts.into_iter().collect::<Vec<_>>();
    let remotes = service.branch_remotes(checkouts.iter().copied(), cancellation);
    // Most branches push to the same few remotes, and naming one over SSH can
    // take a command.
    let mut published = HashMap::new();
    checkouts
        .iter()
        .zip(remotes)
        .map(|((checkout, _), remote)| {
            published
                .entry(published_url(remote?)?)
                .or_insert_with_key(|url| gh.remote_repository(checkout, url, cancellation))
                .clone()
        })
        .collect()
}

fn published_url(remote: RemoteRecord) -> Option<String> {
    remote.push_url.or(remote.fetch_url)
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use super::*;
    use crate::{
        process::{CommandSpec, ProcessFailure, ProcessOutput, SystemProcessExecutor},
        project_location::git_directories,
        repository::{isolated_git_test, test_fixture::git::git},
    };

    /// Runs Git and counts its reads of the configuration.
    #[derive(Default)]
    struct ConfigReads(AtomicUsize);

    impl ProcessExecutor for ConfigReads {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            if command
                .arguments
                .iter()
                .any(|argument| argument == "config")
            {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
            SystemProcessExecutor.execute(command, cancellation)
        }
    }

    fn remote_url(owner: &str) -> String {
        format!("https://github.com/{owner}/example-project.git")
    }

    /// A clone in `root` with the remotes `origin`, `fork` and `mirror`, each
    /// of an owner of its name, and its checkouts: `main`, which names no
    /// remote, `tracking`, which tracks `mirror`, and `pushing`, which tracks
    /// `mirror` and pushes to `fork`.
    fn clone_with_worktrees(root: &Path) -> Vec<(PathBuf, &'static str)> {
        let main = root.join("main");
        fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "--quiet", "-b", "main"]);
        git(
            &main,
            &["commit", "--quiet", "--allow-empty", "-m", "Start"],
        );
        for remote in ["origin", "fork", "mirror"] {
            git(&main, &["remote", "add", remote, &remote_url(remote)]);
        }
        let mut checkouts = vec![(main.clone(), "main")];
        for branch in ["tracking", "pushing"] {
            let checkout = root.join(branch);
            let path = checkout.to_str().unwrap();
            git(&main, &["worktree", "add", "--quiet", "-b", branch, path]);
            git(
                &main,
                &["config", &format!("branch.{branch}.remote"), "mirror"],
            );
            checkouts.push((checkout, branch));
        }
        git(&main, &["config", "branch.pushing.pushRemote", "fork"]);
        checkouts
    }

    /// The owner each checkout's branch publishes to, which has to be what a
    /// read of that checkout alone says, and how many reads it took.
    fn owners(checkouts: &[(PathBuf, &str)]) -> (Vec<String>, usize) {
        let cancellation = CancellationToken::new();
        let reads = Arc::new(ConfigReads::default());
        let together = worktree_head_repositories(
            &RepositoryService::new("git", reads.clone()),
            &GitHubService::system("gh"),
            checkouts
                .iter()
                .map(|(checkout, branch)| (checkout.as_path(), *branch)),
            &cancellation,
        );
        let alone = checkouts
            .iter()
            .map(|(checkout, branch)| worktree_head_repository(checkout, branch, &cancellation))
            .collect::<Vec<_>>();
        assert_eq!(together, alone);
        let owners = together.into_iter().map(|key| key.unwrap().owner).collect();
        (owners, reads.0.load(Ordering::Relaxed))
    }

    #[test]
    fn one_read_answers_every_checkout_of_a_clone() {
        let thread = std::thread::current();
        let Some(_git_fixture) = isolated_git_test(thread.name().unwrap()) else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let mut checkouts = clone_with_worktrees(&temp.path().join("clone"));
        let main = checkouts[0].0.clone();
        let expect = |checkouts: &[_], expected: &[&str], reads: usize| {
            let (owners, read) = owners(checkouts);
            assert_eq!(owners, expected);
            assert_eq!(read, reads);
        };
        expect(&checkouts, &["origin", "mirror", "fork"], 1);

        // Nothing is kept from one call to the next.
        git(&main, &["remote", "set-url", "fork", &remote_url("moved")]);
        expect(&checkouts, &["origin", "mirror", "moved"], 1);

        git(&main, &["config", "remote.pushDefault", "mirror"]);
        expect(&checkouts, &["mirror", "mirror", "moved"], 1);

        // Another clone's checkouts are answered by its own configuration.
        checkouts.extend(clone_with_worktrees(&temp.path().join("other")));
        expect(
            &checkouts,
            &["mirror", "mirror", "moved", "origin", "mirror", "fork"],
            2,
        );
    }

    /// `gh pr checkout` adds no remote for a pull request from a fork: the
    /// branch has the fork's address where a remote's name would be.
    #[test]
    fn a_fork_that_gh_checked_out_is_named_by_its_address() {
        let thread = std::thread::current();
        let Some(_git_fixture) = isolated_git_test(thread.name().unwrap()) else {
            return;
        };
        for address in [
            remote_url("author"),
            "git@github.com:author/example-project.git".to_owned(),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let checkouts = clone_with_worktrees(temp.path());
            let main = &checkouts[0].0;
            for (key, value) in [
                ("remote", address.as_str()),
                ("pushRemote", address.as_str()),
                ("merge", "refs/heads/tracking"),
            ] {
                git(main, &["config", &format!("branch.tracking.{key}"), value]);
            }

            let (owners, reads) = owners(&checkouts);
            assert_eq!(owners, ["origin", "author", "fork"]);
            assert_eq!(reads, 1);
        }
    }

    #[test]
    fn a_checkout_with_configuration_of_its_own_is_read_alone() {
        let thread = std::thread::current();
        let Some(_git_fixture) = isolated_git_test(thread.name().unwrap()) else {
            return;
        };
        for (owner, expected) in [
            (0, ["fork", "mirror", "fork"]),
            (1, ["origin", "fork", "fork"]),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let checkouts = clone_with_worktrees(temp.path());
            let checkout = &checkouts[owner].0;
            git(checkout, &["config", "extensions.worktreeConfig", "true"]);
            git(
                checkout,
                &["config", "--worktree", "remote.pushDefault", "fork"],
            );
            let private = git_directories(checkout).unwrap().private;
            assert!(private.join("config.worktree").is_file());

            let (owners, reads) = owners(&checkouts);
            assert_eq!(owners, expected);
            assert_eq!(reads, 2);
        }
    }

    #[test]
    fn a_conditional_include_has_each_checkout_read_alone() {
        let thread = std::thread::current();
        let Some(_git_fixture) = isolated_git_test(thread.name().unwrap()) else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let checkouts = clone_with_worktrees(temp.path());
        let included = temp.path().join("tracking.config");
        fs::write(&included, "[remote]\n\tpushDefault = fork\n").unwrap();
        git(
            &checkouts[0].0,
            &[
                "config",
                "includeIf.onbranch:tracking.path",
                included.to_str().unwrap(),
            ],
        );

        let (owners, reads) = owners(&checkouts);
        assert_eq!(owners, ["origin", "fork", "fork"]);
        // The shared read finds the include, and then each has its own.
        assert_eq!(reads, 1 + checkouts.len());
    }

    /// An SSH configuration in which every host is an alias of GitHub's, and
    /// how often it was read.
    #[derive(Default)]
    struct Aliased(AtomicUsize);

    impl ProcessExecutor for Aliased {
        fn execute(
            &self,
            command: &CommandSpec,
            _: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            assert_eq!(command.program.as_os_str(), "ssh");
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(ProcessOutput {
                success: true,
                exit_code: Some(0),
                signal: None,
                stdout: b"hostname github.com\n".to_vec(),
                stderr: Vec::new(),
            })
        }
    }

    #[test]
    fn a_remote_behind_an_ssh_alias_is_named_once_for_all_its_checkouts() {
        let thread = std::thread::current();
        let Some(_git_fixture) = isolated_git_test(thread.name().unwrap()) else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let checkouts = clone_with_worktrees(temp.path());
        let main = &checkouts[0].0;
        for remote in ["origin", "fork", "mirror"] {
            let url = format!("git@github-work:{remote}/example-project.git");
            git(main, &["remote", "set-url", remote, &url]);
        }
        git(main, &["config", "branch.pushing.pushRemote", "mirror"]);
        let ssh = Arc::new(Aliased::default());
        let keys = worktree_head_repositories(
            &RepositoryService::system("git"),
            &GitHubService::new("gh", ssh.clone()),
            checkouts
                .iter()
                .map(|(checkout, branch)| (checkout.as_path(), *branch)),
            &CancellationToken::new(),
        );
        let named = keys
            .iter()
            .map(|key| {
                let key = key.as_ref().unwrap();
                (key.host.as_str(), key.owner.as_str())
            })
            .collect::<Vec<_>>();
        assert_eq!(
            named,
            [
                ("github.com", "origin"),
                ("github.com", "mirror"),
                ("github.com", "mirror"),
            ]
        );
        assert_eq!(ssh.0.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn local_head_identity_uses_git_configuration_and_push_url() {
        let thread = std::thread::current();
        let Some(_git_fixture) = crate::repository::isolated_git_test(thread.name().unwrap())
        else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(temp.path())
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "--quiet"]);
        git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/ExampleContributor/example-project.git",
        ]);
        git(&[
            "remote",
            "add",
            "upstream",
            "https://github.com/ExampleUpstream/example-project.git",
        ]);
        git(&["config", "branch.Feature/Case.remote", "upstream"]);
        git(&["config", "branch.Feature/Case.pushRemote", "origin"]);
        git(&[
            "config",
            "remote.origin.pushurl",
            "git@github.com:ActualPublisher/example-project.git",
        ]);
        let key = worktree_head_repository(temp.path(), "Feature/Case", &CancellationToken::new())
            .unwrap();
        assert_eq!(key.owner, "ActualPublisher");
        assert_eq!(key.name, "example-project");
        // Its pull requests are GitHub's, however SSH is told to get there.
        git(&[
            "config",
            "remote.origin.pushurl",
            "git@github-work:ActualPublisher/example-project.git",
        ]);
        let aliased = pushed_repository(
            &GitHubService::new("gh", Arc::new(Aliased::default())),
            temp.path(),
            "Feature/Case",
            &CancellationToken::new(),
        );
        assert_eq!(aliased, Some(key));
        git(&["config", "branch.Feature/Case.pushRemote", "unknown"]);
        assert!(
            worktree_head_repository(temp.path(), "Feature/Case", &CancellationToken::new())
                .is_none()
        );
    }
}
