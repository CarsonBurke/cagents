//! Whether a worktree's work was put aside in Git's stash.
//!
//! Every worktree of a repository shares one stash, so an entry outlives the
//! worktree it was made in. Its person may still mean to take it back there.
use super::*;

impl<E: ProcessExecutor> RepositoryService<E> {
    /// Whether a stash was made on `branch`, by the name Git gave it, or right
    /// at `head`, which also finds one whose name says something else.
    pub fn has_stashed_work(
        &self,
        worktree: &Path,
        branch: Option<&str>,
        head: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        let command = self.git_read(
            worktree,
            [
                "stash",
                "list",
                "-z",
                "--no-show-signature",
                "--encoding=UTF-8",
                "--format=%P%x09%gs",
            ],
        );
        let output = self.run_checked(&command, cancellation)?;
        Ok(String::from_utf8_lossy(&output.stdout)
            .split('\0')
            .any(|entry| made_at(entry, branch, head)))
    }
}

/// `entry` is the stash's parents, the first being the commit it was made at,
/// then a tab and "WIP on <branch>: …" or "On <branch>: …".
fn made_at(entry: &str, branch: Option<&str>, head: Option<&str>) -> bool {
    let Some((parents, name)) = entry.split_once('\t') else {
        return false;
    };
    let on = name
        .strip_prefix("WIP on ")
        .or_else(|| name.strip_prefix("On "))
        .and_then(|rest| rest.split_once(": "))
        .map(|(on, _)| on);
    let at = parents.split(' ').next();
    (branch.is_some() && on == branch) || (head.is_some() && at == head)
}

#[cfg(test)]
mod tests {
    use super::super::test_fixture::git::{git, service};
    use super::*;

    #[test]
    fn a_stash_counts_for_the_branch_or_commit_it_was_made_at() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "-q", "-b", "main"]);
        fs::write(root.join("notes"), "one\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", "initial"]);
        let service = service();
        let cancellation = CancellationToken::new();
        let head = service.resolve_head(root, &cancellation).unwrap();
        let head = head.unwrap().to_string();
        let stashed = |branch, head| {
            service
                .has_stashed_work(root, branch, head, &cancellation)
                .unwrap()
        };
        assert!(!stashed(Some("main"), Some(head.as_str())));

        git(root, &["switch", "-q", "-c", "fix/notes"]);
        fs::write(root.join("notes"), "two\n").unwrap();
        git(root, &["stash", "push", "-q", "-m", "WIP on main: later"]);
        assert!(stashed(Some("fix/notes"), None));
        assert!(!stashed(Some("main"), None));
        assert!(!stashed(Some("notes"), None));
        assert!(!stashed(None, None));
        assert!(stashed(Some("main"), Some(head.as_str())));

        git(root, &["stash", "drop", "-q"]);
        assert!(!stashed(Some("fix/notes"), Some(head.as_str())));
    }

    #[test]
    fn a_stash_that_cannot_be_listed_is_an_error() {
        let directory = crate::test_fixture::tempdir().unwrap();
        assert!(
            service()
                .has_stashed_work(
                    &directory.path().join("gone"),
                    Some("main"),
                    None,
                    &CancellationToken::new(),
                )
                .is_err()
        );
    }
}
