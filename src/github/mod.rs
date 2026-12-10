//! GitHub adapters that use the shared library's checkout and UI services.

use std::path::Path;

use crate::repository::CancellationToken;

pub use cagents_repository::github::*;

#[cfg(feature = "ui")]
pub mod avatar;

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

pub fn worktree_head_repository(
    worktree: &Path,
    branch: &str,
    cancellation: &CancellationToken,
) -> Option<GitHubRepoKey> {
    let branch = crate::repository::ValidatedBranchName::parse(branch).ok()?;
    let remote = crate::repository::RepositoryService::system("git")
        .branch_remote(worktree, &branch, cancellation)
        .ok()??;
    remote
        .push_url
        .as_deref()
        .or(remote.fetch_url.as_deref())
        .and_then(remote_repository_key)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        git(&["config", "branch.Feature/Case.pushRemote", "unknown"]);
        assert!(
            worktree_head_repository(temp.path(), "Feature/Case", &CancellationToken::new())
                .is_none()
        );
    }
}
