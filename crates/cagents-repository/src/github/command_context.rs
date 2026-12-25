//! Minimal GitHub reads for saved command prompts.

use super::{CancellationToken, GitHubError, GitHubService, ProcessExecutor};
use crate::commands::{Subject, SubjectContext, SubjectKind, UntrustedContext};
use serde::Deserialize;
use std::time::Duration;

#[derive(Deserialize)]
struct Item {
    number: u64,
    url: String,
    title: String,
    body: Option<String>,
    branch: Option<String>,
    #[serde(default)]
    own_branch: bool,
}

#[derive(Deserialize)]
struct CanonicalRepository {
    full_name: String,
}

impl<E: ProcessExecutor> GitHubService<E> {
    pub fn command_context(
        &self,
        subject: &Subject,
        cancellation: &CancellationToken,
    ) -> Result<SubjectContext, GitHubError> {
        subject.validate().map_err(GitHubError::Inspection)?;
        let repository = subject
            .repository
            .as_ref()
            .ok_or_else(|| GitHubError::Inspection("The GitHub item has no repository".into()))?;
        let resource = match subject.kind {
            SubjectKind::PullRequest => "pulls",
            SubjectKind::Issue => "issues",
        };
        let endpoint = format!("repos/{}/{}", repository.owner, repository.name);
        let get = |endpoint: &str, projection: &str| {
            let command = self
                .gh_command([
                    "api",
                    "--hostname",
                    "github.com",
                    "--method",
                    "GET",
                    endpoint,
                    "--jq",
                    projection,
                ])
                .timeout(Duration::from_secs(10))
                .output_limits(512 * 1024, 16 * 1024);
            self.run_checked(&command, repository, cancellation)
                .map(|output| output.stdout)
        };
        let output = get(
            &format!("{endpoint}/{resource}/{}", subject.number),
            "{number, url: .html_url, title, body, branch: .head.ref, \
             own_branch: (.head.repo.full_name != null \
             and .head.repo.full_name == .base.repo.full_name)}",
        )?;
        let item: Item = serde_json::from_slice(&output).map_err(|_| {
            GitHubError::Inspection("GitHub returned invalid command context".into())
        })?;
        let wrong_item = || GitHubError::Inspection("GitHub returned a different item".into());
        // The issues endpoint can also return pull requests.
        let actual = Subject::parse(subject.kind, &item.url).or_else(|error| match subject.kind {
            SubjectKind::Issue => Subject::parse(SubjectKind::PullRequest, &item.url),
            SubjectKind::PullRequest => Err(error),
        });
        let actual = actual
            .ok()
            .filter(|actual| actual.number == subject.number && item.number == subject.number)
            .ok_or_else(wrong_item)?;
        let actual_repository = actual.repository.as_ref().ok_or_else(wrong_item)?;
        if !actual_repository.same_repository(repository) {
            // The requested repository endpoint follows renames and transfers.
            // Verify that it resolves to the repository in the item URL.
            let output = get(&endpoint, "{full_name}")?;
            let canonical: CanonicalRepository = serde_json::from_slice(&output).map_err(|_| {
                GitHubError::Inspection("GitHub returned an invalid repository identity".into())
            })?;
            let actual_name = format!("{}/{}", actual_repository.owner, actual_repository.name);
            if !canonical.full_name.eq_ignore_ascii_case(&actual_name) {
                return Err(wrong_item());
            }
        }
        if actual.kind != subject.kind {
            return Err(GitHubError::Inspection(format!(
                "GitHub item #{} is a pull request. Use a command that takes a pull request",
                subject.number
            )));
        }
        Ok(SubjectContext {
            text: UntrustedContext {
                title: Some(item.title),
                body: item.body,
                branch: item.branch,
            },
            own_branch: item.own_branch,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::{CommandSpec, ProcessFailure, ProcessOutput};
    use std::{
        collections::VecDeque,
        path::Path,
        sync::{Arc, Mutex},
    };

    type Reply = (&'static str, &'static [u8]);

    struct Replay(Mutex<VecDeque<Reply>>);

    impl Replay {
        fn context(subject: &Subject, replies: &[Reply]) -> Result<SubjectContext, GitHubError> {
            let replay = Arc::new(Self(Mutex::new(replies.iter().copied().collect())));
            let result = super::super::polling::with_scope("saved-command-context-fixture", || {
                GitHubService::new("fixture-gh", Arc::clone(&replay))
                    .command_context(subject, &CancellationToken::new())
            });
            assert!(replay.0.lock().unwrap().is_empty());
            result
        }
    }

    impl ProcessExecutor for Replay {
        fn execute(
            &self,
            command: &CommandSpec,
            _cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let (endpoint, stdout) = self.0.lock().unwrap().pop_front().unwrap();
            assert_eq!(command.program, Path::new("fixture-gh"));
            assert_eq!(super::super::polling::resource(), "core");
            assert_eq!(
                command.arguments[..6],
                [
                    "api",
                    "--hostname",
                    "github.com",
                    "--method",
                    "GET",
                    endpoint
                ]
            );
            assert!(command.current_dir.is_none());
            assert!(
                command
                    .removed_environment
                    .iter()
                    .any(|name| name == "GH_REPO")
            );
            Ok(ProcessOutput {
                success: true,
                exit_code: Some(0),
                signal: None,
                stdout: stdout.to_vec(),
                stderr: Vec::new(),
            })
        }
    }

    #[test]
    fn replays_bounded_pr_context_from_the_named_repository() {
        let subject = Subject::parse(
            SubjectKind::PullRequest,
            "https://github.com/owner/repo/pull/42",
        )
        .unwrap();
        let context = Replay::context(
            &subject,
            &[(
                "repos/owner/repo/pulls/42",
                br#"{"number":42,"url":"https://github.com/OWNER/Repo/pull/42","title":"Example PR","body":"```\nbody","branch":"agent/change","own_branch":true}"#,
            )],
        )
        .unwrap();
        assert!(context.own_branch);
        let context = context.text;
        assert_eq!(context.title.as_deref(), Some("Example PR"));
        assert_eq!(context.body.as_deref(), Some("```\nbody"));
        assert_eq!(context.branch.as_deref(), Some("agent/change"));
    }

    #[test]
    fn replays_issue_context_without_inventing_a_branch() {
        let subject = Subject::parse(
            SubjectKind::Issue,
            "https://github.com/owner/repo/issues/42",
        )
        .unwrap();
        let context = Replay::context(
            &subject,
            &[(
                "repos/owner/repo/issues/42",
                br#"{"number":42,"url":"https://github.com/owner/repo/issues/42","title":"Example issue","body":null,"branch":null}"#,
            )],
        )
        .unwrap();
        assert!(!context.own_branch);
        let context = context.text;
        assert_eq!(context.title.as_deref(), Some("Example issue"));
        assert!(context.body.is_none());
        assert!(context.branch.is_none());
    }

    #[test]
    fn follows_repository_renames_and_transfers_for_a_pull_request_or_issue() {
        for (kind, path, endpoint) in [
            (
                SubjectKind::PullRequest,
                "pull",
                "repos/owner/repo/pulls/42",
            ),
            (SubjectKind::Issue, "issues", "repos/owner/repo/issues/42"),
        ] {
            let subject =
                Subject::parse(kind, &format!("https://github.com/owner/repo/{path}/42")).unwrap();
            let moved = if kind == SubjectKind::PullRequest {
                br#"{"number":42,"url":"https://github.com/other/renamed/pull/42","title":"Moved item","branch":"agent/change"}"#.as_slice()
            } else {
                br#"{"number":42,"url":"https://github.com/other/renamed/issues/42","title":"Moved item"}"#
            };
            let context = Replay::context(
                &subject,
                &[
                    (endpoint, moved),
                    ("repos/owner/repo", br#"{"full_name":"Other/Renamed"}"#),
                ],
            )
            .unwrap();
            assert_eq!(context.text.title.as_deref(), Some("Moved item"));
        }
    }

    #[test]
    fn reports_when_an_issue_number_identifies_a_pull_request() {
        let subject = Subject::parse(
            SubjectKind::Issue,
            "https://github.com/owner/repo/issues/42",
        )
        .unwrap();
        let error = Replay::context(
            &subject,
            &[(
                "repos/owner/repo/issues/42",
                br#"{"number":42,"url":"https://github.com/owner/repo/pull/42","title":"Other","body":"Untrusted text"}"#,
            )],
        )
        .err()
        .unwrap();
        assert_eq!(
            error.reported_detail(),
            "GitHub item #42 is a pull request. Use a command that takes a pull request"
        );
    }

    #[test]
    fn ignores_remote_text_if_the_response_is_for_a_different_item() {
        let subject = Subject::parse(
            SubjectKind::Issue,
            "https://github.com/owner/repo/issues/42",
        )
        .unwrap();
        for replies in [
            &[
                (
                    "repos/owner/repo/issues/42",
                    br#"{"number":42,"url":"https://github.com/other/repo/issues/42","title":"Other","body":"Untrusted text"}"#.as_slice(),
                ),
                ("repos/owner/repo", br#"{"full_name":"owner/repo"}"#),
            ][..],
            &[(
                "repos/owner/repo/issues/42",
                br#"{"number":41,"url":"https://github.com/owner/repo/issues/42","title":"Other","body":"Untrusted text"}"#,
            )],
            &[(
                "repos/owner/repo/issues/42",
                br#"{"number":42,"url":"https://github.com/owner/repo/issues/41","title":"Other","body":"Untrusted text"}"#,
            )],
        ] {
            let error = Replay::context(&subject, replies).err().unwrap();
            assert_eq!(error.reported_detail(), "GitHub returned a different item");
        }
    }
}
