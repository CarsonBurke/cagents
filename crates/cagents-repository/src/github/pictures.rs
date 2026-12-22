//! Reads the pictures GitHub keeps, as whoever is signed in to it.
//!
//! gh adds that sign-in to a request for the host it was asked for, and
//! leaves it out once an answer leads to another host, such as the storage an
//! upload is kept in. Only addresses made of parts [`GitHubPicture`] has
//! checked are asked for.

use super::{CancellationToken, CommandSpec, GitHubError, GitHubService, ProcessExecutor, polling};
use crate::github_file::{GitHubFile, GitHubPicture};
use crate::github_identity::GitHubRepoKey;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(30);
/// The most ways a link to a branch is read. GitHub is asked about each, and
/// few branches are named with more slashes.
const MAX_READINGS: usize = 4;

impl<E: ProcessExecutor> GitHubService<E> {
    /// The bytes of `picture`, which fails past `limit` of them.
    pub fn picture(
        &self,
        picture: &GitHubPicture,
        limit: usize,
        cancellation: &CancellationToken,
    ) -> Result<Vec<u8>, GitHubError> {
        match picture {
            GitHubPicture::Upload(url) => {
                let host = GitHubRepoKey::new("github.com", None, "user-attachments", "assets")?;
                let command = self
                    .gh_command(["api", "--method", "GET", url.as_str()])
                    // Were storage to lead on to another of its addresses, gh
                    // would take the one for an enterprise's and add these.
                    .env_remove("GH_ENTERPRISE_TOKEN")
                    .env_remove("GITHUB_ENTERPRISE_TOKEN");
                self.read_picture(command, &host, limit, cancellation)
            }
            GitHubPicture::File(file) => {
                if let Some((commit, path)) = file.at_commit() {
                    let command = self.file_command(file, commit, path);
                    return self.read_picture(command, &file.repository, limit, cancellation);
                }
                let mut missing = None;
                for (revision, path) in file.readings().take(MAX_READINGS) {
                    let command = self.file_command(file, revision, path);
                    match self.read_picture(command, &file.repository, limit, cancellation) {
                        Err(error) if error.is_not_found() => {
                            missing.get_or_insert(error);
                        }
                        read => return read,
                    }
                }
                Err(missing.unwrap_or_else(|| {
                    GitHubError::Inspection("The link doesn't name a file".into())
                }))
            }
        }
    }

    fn file_command(&self, file: &GitHubFile, revision: &str, path: &str) -> CommandSpec {
        let authority = file.repository.authority();
        let endpoint = contents_endpoint(&file.repository, revision, path);
        self.gh_command([
            "api",
            "--hostname",
            authority.as_str(),
            "--method",
            "GET",
            "--header",
            "Accept: application/vnd.github.raw+json",
            endpoint.as_str(),
        ])
    }

    /// What GitHub answers `command` with. As for a probe, only a rate limit
    /// counts against the host's other reads: a picture that is gone says
    /// nothing about them.
    fn read_picture(
        &self,
        command: CommandSpec,
        repository: &GitHubRepoKey,
        limit: usize,
        cancellation: &CancellationToken,
    ) -> Result<Vec<u8>, GitHubError> {
        let command = command.timeout(TIMEOUT).output_limits(limit, 16 * 1024);
        self.with_transport_scope(&repository.authority(), "core", || {
            repository.validate()?;
            if let Some(limit) = polling::rate_limit(&repository.authority()) {
                return Err(GitHubError::RateLimited { limit });
            }
            let output = self.execute(&command, cancellation)?;
            self.checked_output(output, repository)
                .map(|output| output.stdout)
                .inspect_err(|error| {
                    if error.rate_limit().is_some() {
                        polling::failed(&repository.authority(), error);
                    }
                })
        })
    }
}

/// Where the API has the file at `path` as `revision` has it.
fn contents_endpoint(repository: &GitHubRepoKey, revision: &str, path: &str) -> String {
    let mut url = url::Url::parse("https://api.invalid/repos").expect("a constant address");
    url.path_segments_mut()
        .expect("an https address has a path")
        .extend([repository.owner.as_str(), repository.name.as_str()])
        .push("contents")
        .extend(path.split('/'));
    url.query_pairs_mut().append_pair("ref", revision);
    format!(
        "{}?{}",
        url.path().trim_start_matches('/'),
        url.query().unwrap_or_default()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::{ProcessFailure, ProcessOutput};
    use std::sync::Mutex;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    /// Answers each command in turn, `None` being a file GitHub doesn't have.
    struct Forge {
        answers: Mutex<Vec<Option<&'static [u8]>>>,
        asked: Mutex<Vec<CommandSpec>>,
    }

    impl ProcessExecutor for Forge {
        fn execute(
            &self,
            command: &CommandSpec,
            _: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            self.asked.lock().unwrap().push(command.clone());
            let answer = self.answers.lock().unwrap().remove(0);
            Ok(ProcessOutput {
                success: answer.is_some(),
                exit_code: Some(i32::from(answer.is_none())),
                signal: None,
                stdout: answer.unwrap_or(br#"{"message":"Not Found"}"#).to_vec(),
                stderr: match answer {
                    Some(_) => Vec::new(),
                    None => b"gh: Not Found (HTTP 404)".to_vec(),
                },
            })
        }
    }

    /// What reading `url` gives, and the endpoints asked for it.
    fn read(
        url: &str,
        answers: &[Option<&'static [u8]>],
    ) -> (Result<Vec<u8>, GitHubError>, Vec<CommandSpec>) {
        let service = GitHubService::new(
            "gh",
            Forge {
                answers: Mutex::new(answers.to_vec()),
                asked: Mutex::default(),
            },
        );
        let picture = GitHubPicture::from_url(url, "github.com").expect(url);
        let read = service.picture(&picture, 1024, &CancellationToken::new());
        let asked = service.executor.asked.lock().unwrap().clone();
        (read, asked)
    }

    fn endpoints(asked: &[CommandSpec]) -> Vec<&str> {
        asked
            .iter()
            .map(|command| command.arguments.last().unwrap().to_str().unwrap())
            .collect()
    }

    #[test]
    fn a_file_is_asked_for_at_the_commit_its_link_names() {
        let (read, asked) = read(
            &format!("https://github.com/octo-org/app/blob/{COMMIT}/shots/a%20%7Bowner%7D%3F.png"),
            &[Some(b"\x89PNG")],
        );
        assert_eq!(read.unwrap(), b"\x89PNG");
        assert_eq!(
            endpoints(&asked),
            [format!(
                "repos/octo-org/app/contents/shots/a%20%7Bowner%7D%3F.png?ref={COMMIT}"
            )]
        );
        assert_eq!(asked[0].stdout_limit, 1024);
    }

    #[test]
    fn a_branch_is_asked_for_by_each_name_it_could_have() {
        let url = "https://github.com/octo-org/app/blob/fix/cache/a.png";
        let (found, asked) = read(url, &[None, Some(b"picture")]);
        assert_eq!(found.unwrap(), b"picture");
        assert_eq!(
            endpoints(&asked),
            [
                "repos/octo-org/app/contents/cache/a.png?ref=fix",
                "repos/octo-org/app/contents/a.png?ref=fix%2Fcache",
            ]
        );
        let (found, _) = read(url, &[None, None]);
        assert!(found.unwrap_err().is_not_found());
        let (_, asked) = read(
            "https://github.com/octo-org/app/blob/a/b/c/d/e/f/g.png",
            &[None; MAX_READINGS],
        );
        assert_eq!(asked.len(), MAX_READINGS);
    }

    #[test]
    fn an_upload_is_asked_for_without_another_hosts_sign_in() {
        let url = "https://github.com/user-attachments/assets/8c1e0f0e-0000-4000-8000-000000000000";
        let (read, asked) = read(url, &[Some(b"picture")]);
        assert_eq!(read.unwrap(), b"picture");
        assert_eq!(endpoints(&asked), [url]);
        for name in ["GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN", "GH_DEBUG"] {
            assert!(
                asked[0].removed_environment.contains(&name.into()),
                "{name}"
            );
        }
    }
}
