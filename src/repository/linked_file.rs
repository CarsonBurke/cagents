//! Reads a file from the object database by the link on GitHub that names it,
//! such as a picture a pull request's description shows.

use super::*;
use crate::github_file::GitHubFile;

impl<E: ProcessExecutor> RepositoryService<E> {
    /// The bytes of the file `file` links to, if it names a commit that
    /// `worktree`'s repository has already and is no larger than `limit`. What
    /// a branch has is for GitHub to say.
    pub fn linked_file(
        &self,
        worktree: &Path,
        file: &GitHubFile,
        limit: usize,
        cancellation: &CancellationToken,
    ) -> Result<Option<Vec<u8>>, RepositoryError> {
        let Some((commit, path)) = file.at_commit() else {
            return Ok(None);
        };
        let request = format!("{commit}:{path}\n").into_bytes();
        let command = self
            .git_read(worktree, ["cat-file", "--batch"])
            // A partial clone would fetch the file here, however large it is.
            .env("GIT_NO_LAZY_FETCH", "1")
            // Git repeats a name it can't find.
            .output_limits(
                limit + request.len() + BATCH_HEADER_SLACK,
                DEFAULT_STDERR_LIMIT,
            )
            .stdin(request);
        match self.executor.execute(&command, cancellation) {
            Ok(output) if output.success => {
                Ok(blob(output.stdout).filter(|bytes| bytes.len() <= limit))
            }
            Ok(output) => Err(git_failure(&command, output).into()),
            Err(failure) if failure.kind == ProcessFailureKind::OutputLimit => Ok(None),
            Err(failure) => {
                log_git_failure(&command, &failure);
                Err(failure.into())
            }
        }
    }
}

/// The file in `git cat-file --batch` output, if Git found one.
fn blob(mut output: Vec<u8>) -> Option<Vec<u8>> {
    let start = output.iter().position(|byte| *byte == b'\n')? + 1;
    let header = std::str::from_utf8(&output[..start - 1]).ok()?;
    let mut fields = header.rsplit(' ');
    let size: usize = fields.next()?.parse().ok()?;
    let end = start.checked_add(size)?;
    if fields.next() != Some("blob") || end > output.len() {
        return None;
    }
    output.truncate(end);
    output.drain(..start);
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::test_fixture::git::{fake_service, git, git_output, service, success};

    const LIMIT: usize = 1024;
    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    fn linked(url: &str) -> GitHubFile {
        GitHubFile::from_url(url, "github.com").expect(url)
    }

    #[test]
    fn a_linked_picture_is_read_at_its_commit() {
        let directory = tempfile::tempdir().unwrap();
        let repository = directory.path();
        git(repository, &["init", "--quiet", "--initial-branch=main"]);
        std::fs::create_dir(repository.join("shots")).unwrap();
        let picture = b"\x89PNG\n missing\nnot really a picture\n";
        std::fs::write(repository.join("shots/after it.png"), picture).unwrap();
        git(repository, &["add", "."]);
        git(repository, &["commit", "--quiet", "--message", "Pictures"]);
        let commit = String::from_utf8(git_output(repository, &["rev-parse", "HEAD"])).unwrap();
        let commit = commit.trim();
        let read = |url: &str, limit| {
            service()
                .linked_file(repository, &linked(url), limit, &CancellationToken::new())
                .unwrap()
        };

        let at_commit =
            format!("https://github.com/octo-org/app/blob/{commit}/shots/after%20it.png?raw=true");
        assert_eq!(read(&at_commit, LIMIT).as_deref(), Some(&picture[..]));
        assert_eq!(
            read(&at_commit, picture.len()).as_deref(),
            Some(&picture[..])
        );
        assert_eq!(read(&at_commit, picture.len() - 1), None);

        for url in [
            format!("https://github.com/octo-org/app/blob/{COMMIT}/shots/after%20it.png"),
            format!("https://github.com/octo-org/app/blob/{commit}/shots/before.png"),
            format!("https://github.com/octo-org/app/blob/{commit}/shots"),
            "https://github.com/octo-org/app/blob/main/shots/after%20it.png".to_owned(),
        ] {
            assert_eq!(read(&url, LIMIT), None, "{url}");
        }
    }

    #[test]
    fn a_missing_picture_is_not_fetched_into_a_partial_clone() {
        let service = fake_service(vec![success(
            format!("{COMMIT}:shots/a.png missing\n").as_bytes(),
        )]);
        let url = format!("https://github.com/octo-org/app/blob/{COMMIT}/shots/a.png");
        let read = service.linked_file(
            Path::new("/repository"),
            &linked(&url),
            LIMIT,
            &CancellationToken::new(),
        );
        assert_eq!(read.unwrap(), None);
        let commands = service.executor.commands.lock().unwrap();
        assert_eq!(
            commands[0]
                .environment
                .get(std::ffi::OsStr::new("GIT_NO_LAZY_FETCH")),
            Some(&OsString::from("1"))
        );
    }
}
