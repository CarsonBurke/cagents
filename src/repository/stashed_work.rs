//! Whether a worktree's work was put aside in Git's stash.
//!
//! Every worktree of a repository shares one stash, so an entry outlives the
//! worktree it was made in. Its person may still mean to take it back there.
use super::*;

impl<E: ProcessExecutor> RepositoryService<E> {
    /// Whether a stash was made on `branch`, by the name Git gave it. One that
    /// names a branch checked out in another worktree is that one's. Any other
    /// counts if it was made at one of the commits in `been_at`, those the
    /// worktree was at: an autostash, one made on a detached HEAD, on a branch
    /// since renamed, or on one that the worktree has left.
    pub fn has_stashed_work(
        &self,
        worktree: &Path,
        branch: Option<&str>,
        been_at: &HashSet<Vec<u8>>,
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
        let listed = self.run_checked(&command, cancellation)?.stdout;
        if listed.is_empty() {
            // The list is the log of a ref, which can be there without it.
            return match self.resolve_optional_revision(worktree, "refs/stash", cancellation)? {
                None => Ok(false),
                Some(_) => Err(RepositoryError::InvalidOutput {
                    field: "stash list",
                    reason: "it is empty, though something is stashed".to_owned(),
                }),
            };
        }
        let command = self.git_read(
            worktree,
            [
                "for-each-ref",
                "--format=%(if)%(worktreepath)%(then)%(refname)%(end)",
                "refs/heads",
            ],
        );
        let refs = self.run_checked(&command, cancellation)?.stdout;
        let checked_out: HashSet<&[u8]> = refs
            .split(|byte| *byte == b'\n')
            .filter_map(|name| name.strip_prefix(b"refs/heads/"))
            .collect();
        Ok(listed.split(|byte| *byte == 0).any(|entry| {
            let Some((base, on)) = made_at(entry) else {
                return false;
            };
            match on {
                Some(on) if branch.is_some_and(|branch| branch.as_bytes() == on) => true,
                Some(on) if checked_out.contains(on) => false,
                _ => been_at.contains(base),
            }
        }))
    }
}

/// The commit a stash `entry` was made at and the branch it says it was made
/// on. An entry is the stash's parents, the first being that commit, then a
/// tab and "WIP on <branch>: …", "On <branch>: …" or another message.
fn made_at(entry: &[u8]) -> Option<(&[u8], Option<&[u8]>)> {
    let tab = entry.iter().position(|byte| *byte == b'\t')?;
    let (parents, name) = (&entry[..tab], &entry[tab + 1..]);
    let base = parents.split(|byte| *byte == b' ').next()?;
    let on = name
        .strip_prefix(b"WIP on ")
        .or_else(|| name.strip_prefix(b"On "))
        .and_then(|rest| {
            // No branch has a colon in its name.
            let end = rest.windows(2).position(|pair| pair == b": ")?;
            Some(&rest[..end])
        });
    Some((base, on))
}

#[cfg(test)]
mod tests {
    use super::super::test_fixture::git::{git, service};
    use super::*;

    /// A repository on `main` with one commit, and that commit.
    fn repository() -> (tempfile::TempDir, String) {
        let directory = crate::test_fixture::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "-q", "-b", "main"]);
        let commit = commit(root, "one\n");
        (directory, commit)
    }

    /// Commits `content` as the notes, and returns the commit.
    fn commit(root: &Path, content: &str) -> String {
        fs::write(root.join("notes"), content).unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", "notes"]);
        head(root)
    }

    fn head(root: &Path) -> String {
        let head = service().resolve_head(root, &CancellationToken::new());
        head.unwrap().unwrap().to_string()
    }

    fn stash(root: &Path, options: &[&str]) {
        fs::write(root.join("notes"), "unfinished\n").unwrap();
        let mut arguments = vec!["stash", "push", "-q"];
        arguments.extend(options);
        git(root, &arguments);
    }

    fn stashed(root: &Path, branch: Option<&str>, been_at: &[&str]) -> bool {
        let been_at = been_at.iter().map(|commit| commit.as_bytes().to_vec());
        service()
            .has_stashed_work(root, branch, &been_at.collect(), &CancellationToken::new())
            .unwrap()
    }

    #[test]
    fn a_stash_counts_for_the_branch_it_names() {
        let (directory, commit) = repository();
        let root = directory.path();
        assert!(!stashed(root, Some("main"), &[&commit]));

        git(root, &["switch", "-q", "-c", "fix/notes"]);
        stash(root, &["-m", "WIP on main: later"]);
        assert!(stashed(root, Some("fix/notes"), &[]));
        assert!(!stashed(root, Some("notes"), &[]));
        assert!(!stashed(root, None, &[]));
        // Other worktrees that were at the same commit have nothing to do
        // with it while one has its branch.
        assert!(!stashed(root, Some("main"), &[&commit]));
        assert!(!stashed(root, None, &[&commit]));
        // It may be this worktree that left the branch.
        git(root, &["switch", "-q", "main"]);
        assert!(stashed(root, Some("main"), &[&commit]));
        assert!(!stashed(root, Some("main"), &[]));
        assert!(stashed(root, Some("fix/notes"), &[]));
        git(root, &["switch", "-q", "fix/notes"]);

        git(root, &["stash", "drop", "-q"]);
        assert!(!stashed(root, Some("fix/notes"), &[&commit]));
        stash(root, &[]);
        assert!(stashed(root, Some("fix/notes"), &[]));
        assert!(!stashed(root, Some("main"), &[&commit]));
    }

    #[test]
    fn a_stash_that_names_no_branch_counts_where_it_was_made() {
        let (directory, first) = repository();
        let root = directory.path();
        git(root, &["switch", "-q", "--detach"]);
        stash(root, &[]);
        git(root, &["switch", "-q", "-c", "later"]);
        let second = commit(root, "two\n");
        assert!(stashed(root, Some("later"), &[&first, &second]));
        assert!(!stashed(root, Some("later"), &[&second]));
        git(root, &["stash", "drop", "-q"]);

        stash(root, &["-m", "for later"]);
        git(root, &["branch", "-m", "later", "newer"]);
        assert!(stashed(root, Some("newer"), &[&second]));
        assert!(!stashed(root, Some("main"), &[&first]));
    }

    #[test]
    fn an_autostash_counts_where_it_was_made() {
        for command in [
            &["rebase", "--autostash", "main"] as &[&str],
            &["merge", "--no-edit", "--autostash", "main"],
        ] {
            let (directory, first) = repository();
            let root = directory.path();
            fs::write(root.join("other"), "one\n").unwrap();
            let before = commit(root, "two\n");
            git(root, &["switch", "-q", "-c", "fix", &before]);
            fs::write(root.join("mine"), "mine\n").unwrap();
            let mine = commit(root, "two\n");
            git(root, &["switch", "-q", "main"]);
            fs::write(root.join("other"), "theirs\n").unwrap();
            let theirs = commit(root, "two\n");
            git(root, &["switch", "-q", "fix"]);
            // What is unsaved conflicts with what comes in, so Git can't put
            // it back and leaves it in the stash.
            fs::write(root.join("other"), "unfinished\n").unwrap();
            git(root, command);
            assert!(stashed(root, Some("fix"), &[&mine, &theirs]), "{command:?}");
            assert!(!stashed(root, Some("fix"), &[&first, &theirs]));
        }
    }

    #[test]
    fn a_stash_without_its_list_is_an_error() {
        let (directory, _) = repository();
        let root = directory.path();
        stash(root, &[]);
        fs::remove_file(root.join(".git/logs/refs/stash")).unwrap();
        let read = service().has_stashed_work(
            root,
            Some("main"),
            &HashSet::new(),
            &CancellationToken::new(),
        );
        assert!(read.is_err());
    }

    #[test]
    fn a_stash_that_cannot_be_listed_is_an_error() {
        let directory = crate::test_fixture::tempdir().unwrap();
        assert!(
            service()
                .has_stashed_work(
                    &directory.path().join("gone"),
                    Some("main"),
                    &HashSet::new(),
                    &CancellationToken::new(),
                )
                .is_err()
        );
    }
}
