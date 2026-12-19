//! Conditional REST reads. GitHub answers a request whose `If-None-Match`
//! still matches with `304 Not Modified`, which costs none of the account's
//! rate limit, so a poll can ask whether anything changed before it pays for
//! reading what did.
use super::*;

/// Shared conditional-probe validator state for GitHub REST revalidation
/// across the desktop sidebar, review requests, and the daemon Work board.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ProbeState {
    /// No validator yet: the next probe establishes one.
    #[default]
    Unknown,
    /// Last ETag returned by GitHub for this probe resource.
    Validator(String),
    /// The repository refused this probe resource (for example, issues
    /// disabled); do not ask again until the caller's cooldown elapses.
    Unavailable(Instant),
}

impl ProbeState {
    pub fn from_etag(etag: Option<String>) -> Self {
        etag.map_or(Self::Unknown, Self::Validator)
    }

    pub fn etag(&self) -> Option<&str> {
        match self {
            Self::Validator(etag) => Some(etag.as_str()),
            Self::Unknown | Self::Unavailable(_) => None,
        }
    }

    pub fn into_etag(self) -> Option<String> {
        match self {
            Self::Validator(etag) => Some(etag),
            Self::Unknown | Self::Unavailable(_) => None,
        }
    }

    pub fn is_unavailable_within(&self, cooldown: Duration) -> bool {
        matches!(self, Self::Unavailable(at) if at.elapsed() < cooldown)
    }
}

/// Outcome of one conditional REST probe against a prior [`ProbeState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// Skipped while a prior refusal is still within cooldown, or refused now.
    Unavailable {
        state: ProbeState,
        refused_now: bool,
    },
    /// HTTP 304 Not Modified: unchanged, keeping the prior validator.
    NotModified(ProbeState),
    /// HTTP 200: changed or initial probe.
    Modified {
        state: ProbeState,
        body: Vec<u8>,
        date: Option<jiff::Timestamp>,
        signed_in: bool,
    },
    /// Transient transport, cancellation, or rate-limit failure: keep prior validator.
    Failed(ProbeState),
}

/// Canonical GitHub REST probe path for recent issue/PR activity in a
/// repository, optionally filtered to a single creator (`viewer`).
pub fn issues_probe_path(
    repository: &GitHubRepoKey,
    creator: Option<&str>,
    per_page: usize,
) -> String {
    match creator {
        Some(creator) => format!(
            "repos/{}/{}/issues?creator={creator}&state=all&sort=updated&direction=desc&per_page={per_page}",
            repository.owner, repository.name
        ),
        None => format!(
            "repos/{}/{}/issues?state=all&sort=updated&direction=desc&per_page={per_page}",
            repository.owner, repository.name
        ),
    }
}

/// What a conditional read learned about a resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Revalidation {
    /// Unchanged since the validator the caller sent.
    NotModified,
    /// Changed, or there was nothing to compare with: the validator to send
    /// next time, when GitHub returned one, what the resource now holds, and
    /// GitHub's time when it answered, to compare its dates with, and
    /// whether it answered within a signed-in account's rate limit rather
    /// than the anonymous one, which gh falls back to for a public
    /// repository on a host it holds no token for.
    Modified {
        etag: Option<String>,
        body: Vec<u8>,
        date: Option<jiff::Timestamp>,
        signed_in: bool,
    },
    /// GitHub refuses the resource itself, such as the issues of a repository
    /// that disabled them, so asking again soon would be refused again.
    Refused,
}

/// The hourly core limit GitHub grants a request that carries no token.
const ANONYMOUS_RATE_LIMIT: &str = "60";

/// How long after a push a pull request with no checks may still get some.
const CHECKS_START_WITHIN: Duration = Duration::from_secs(10 * 60);

/// Whether an open pull request's checks may still change without its
/// `updatedAt` moving, which is all a probe watches: some are pending, or
/// none have reported yet for one updated so lately that its CI may not have
/// started. A listing for which this holds is read again every poll.
pub fn checks_settling(pull_requests: &[PullRequest]) -> bool {
    pull_requests
        .iter()
        .any(|pull_request| pull_request.checks_settling(true))
}

impl PullRequest {
    /// Whether this pull request calls for a fast refresh. A caller whose
    /// extra page request failed can ignore the inferred signal from
    /// unlisted checks while still following checks it saw running.
    pub fn checks_settling(&self, include_unlisted: bool) -> bool {
        if self.state.0 != "OPEN" {
            return false;
        }
        let checks = self.check_summaries();
        checks.iter().any(|check| check.bucket.0 == "pending")
            // A complete listing speaks for itself: a required check that
            // never reports keeps the rollup EXPECTED, not settling.
            || (include_unlisted
                && self.has_unlisted_checks()
                && self
                    .status_check_state
                    .as_ref()
                    .is_some_and(|state| matches!(state.0.as_str(), "PENDING" | "EXPECTED")))
            || (checks.is_empty()
                && self.updated_at.parse::<jiff::Timestamp>().is_ok_and(|updated| {
                    jiff::Timestamp::now().duration_since(updated)
                        < jiff::SignedDuration::try_from(CHECKS_START_WITHIN).unwrap_or_default()
                }))
    }
}

impl<E: ProcessExecutor> GitHubService<E> {
    /// Runs a conditional REST probe using [`ProbeState`] and a refusal
    /// cooldown, normalizing 304, 200, refusal, and transient failure into one
    /// shared state transition for all GitHub pollers.
    pub fn probe_conditional(
        &self,
        repository: &GitHubRepoKey,
        path: &str,
        previous: &ProbeState,
        refused_for: Duration,
        cancellation: &CancellationToken,
    ) -> ProbeOutcome {
        if previous.is_unavailable_within(refused_for) {
            return ProbeOutcome::Unavailable {
                state: previous.clone(),
                refused_now: false,
            };
        }
        match self.revalidate(repository, path, previous.etag(), cancellation) {
            Ok(Revalidation::NotModified) => ProbeOutcome::NotModified(previous.clone()),
            Ok(Revalidation::Modified {
                etag,
                body,
                date,
                signed_in,
            }) => ProbeOutcome::Modified {
                state: ProbeState::from_etag(etag),
                body,
                date,
                signed_in,
            },
            Ok(Revalidation::Refused) => ProbeOutcome::Unavailable {
                state: ProbeState::Unavailable(Instant::now()),
                refused_now: true,
            },
            Err(_) => ProbeOutcome::Failed(previous.clone()),
        }
    }

    /// Asks whether the REST resource at `path` changed since `etag`.
    ///
    /// Only a rate limit charges the host's budget: a probe answers whether
    /// to read, so its other outcomes say nothing about the reads it guards,
    /// and a free answer must not clear their backoff.
    pub fn revalidate(
        &self,
        repository: &GitHubRepoKey,
        path: &str,
        etag: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<Revalidation, GitHubError> {
        self.with_transport_scope(&repository.authority(), "core", || {
            repository.validate()?;
            if let Some(limit) = polling::rate_limit(&repository.authority()) {
                return Err(GitHubError::RateLimited { limit });
            }
            let command = self.revalidate_command(repository, path, etag);
            let output = self.execute(&command, cancellation)?;
            let head = &output.stdout[..output.stdout.len() - graphql_body(&output.stdout).len()];
            let status = status_code(head);
            // gh reports a 304 as a failure, with the response's headers on
            // standard output.
            if etag.is_some() && status == Some(304) {
                return Ok(Revalidation::NotModified);
            }
            match self.checked_output(output, repository) {
                Ok(output) => {
                    let body = graphql_body(&output.stdout);
                    let head = &output.stdout[..output.stdout.len() - body.len()];
                    Ok(Revalidation::Modified {
                        etag: response_header(head, "etag"),
                        body: body.to_vec(),
                        date: response_header(head, "date").and_then(|date| {
                            jiff::fmt::rfc2822::DateTimeParser::new()
                                .parse_timestamp(date)
                                .ok()
                        }),
                        signed_in: response_header(head, "x-ratelimit-limit")
                            .is_some_and(|limit| limit != ANONYMOUS_RATE_LIMIT),
                    })
                }
                Err(error) if error.rate_limit().is_some() => {
                    polling::failed(&repository.authority(), &error);
                    Err(error)
                }
                Err(_) if matches!(status, Some(403 | 404 | 410)) => Ok(Revalidation::Refused),
                Err(error) => Err(error),
            }
        })
    }

    fn revalidate_command(
        &self,
        repository: &GitHubRepoKey,
        path: &str,
        etag: Option<&str>,
    ) -> CommandSpec {
        let mut command = self.gh_command([
            OsString::from("api"),
            "--include".into(),
            "--hostname".into(),
            repository.authority().into(),
            "--method".into(),
            "GET".into(),
        ]);
        if let Some(etag) = etag {
            command
                .arguments
                .extend(["--header".into(), format!("If-None-Match: {etag}").into()]);
        }
        command.arguments.push(path.into());
        command
    }
}

/// The status code of the last response in `head`, which gh prints as
/// `HTTP/2.0 304 Not Modified`.
fn status_code(head: &[u8]) -> Option<u16> {
    let head = std::str::from_utf8(head).ok()?;
    head.lines()
        .rfind(|line| line.starts_with("HTTP/"))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

fn response_header(head: &[u8], name: &str) -> Option<String> {
    String::from_utf8_lossy(head).lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Answer(Mutex<Vec<CommandSpec>>, ProcessOutput);

    impl ProcessExecutor for Answer {
        fn execute(
            &self,
            command: &CommandSpec,
            _: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            self.0.lock().unwrap().push(command.clone());
            Ok(self.1.clone())
        }
    }

    fn answer(success: bool, stdout: &str, stderr: &str) -> Arc<Answer> {
        Arc::new(Answer(
            Mutex::default(),
            ProcessOutput {
                success,
                exit_code: Some(if success { 0 } else { 1 }),
                signal: None,
                stdout: stdout.as_bytes().to_vec(),
                stderr: stderr.as_bytes().to_vec(),
            },
        ))
    }

    fn repository(host: &str) -> GitHubRepoKey {
        GitHubRepoKey::new(host, None, "owner", "repo").unwrap()
    }

    fn pull_request(state: &str, updated: &str, checks: serde_json::Value) -> PullRequest {
        serde_json::from_value(serde_json::json!({
            "number": 1, "title": "t", "state": state, "headRefName": "b",
            "baseRefName": "main", "updatedAt": updated,
            "url": "https://github.com/owner/repo/pull/1", "statusCheckRollup": checks,
        }))
        .unwrap()
    }

    #[test]
    fn checks_settle_once_none_are_pending_or_ci_has_had_time_to_start() {
        let now = jiff::Timestamp::now().to_string();
        let old = "2026-01-01T00:00:00Z";
        let pending = serde_json::json!([{"__typename": "StatusContext", "context": "ci", "state": "PENDING"}]);
        let passed = serde_json::json!([{"__typename": "StatusContext", "context": "ci", "state": "SUCCESS"}]);
        assert!(checks_settling(&[pull_request(
            "OPEN",
            old,
            pending.clone()
        )]));
        assert!(!checks_settling(&[pull_request(
            "OPEN",
            &now,
            passed.clone()
        )]));
        assert!(checks_settling(&[pull_request(
            "OPEN",
            &now,
            serde_json::json!([])
        )]));
        assert!(!checks_settling(&[pull_request(
            "OPEN",
            old,
            serde_json::json!([])
        )]));
        assert!(!checks_settling(&[pull_request("MERGED", &now, pending)]));
        // A check still running beyond those the rollup lists.
        let mut beyond = pull_request("OPEN", old, passed);
        beyond.status_check_state = Some(crate::github::RemoteValue("EXPECTED".into()));
        // Every check listed: a required check that never reports does not
        // keep the listing rereading.
        beyond.status_check_count = Some(1);
        assert!(!checks_settling(std::slice::from_ref(&beyond)));
        beyond.status_check_count = Some(130);
        assert!(checks_settling(&[beyond]));
    }

    #[test]
    fn a_matching_validator_is_not_modified_and_its_headers_are_sent() {
        let repository = repository("revalidate-304.invalid");
        let executor = answer(
            false,
            "HTTP/2.0 304 Not Modified\r\nEtag: \"abc\"\r\nX-Ratelimit-Remaining: 4000\r\n\r\n",
            "gh: HTTP 304\n",
        );
        let service = GitHubService::new("gh", executor.clone());
        let revalidation = service
            .revalidate(
                &repository,
                "repos/owner/repo/issues?per_page=1",
                Some("W/\"abc\""),
                &CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(revalidation, Revalidation::NotModified);
        let commands = executor.0.lock().unwrap();
        let arguments = commands[0]
            .arguments
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            arguments,
            [
                "api",
                "--include",
                "--hostname",
                "revalidate-304.invalid",
                "--method",
                "GET",
                "--header",
                "If-None-Match: W/\"abc\"",
                "repos/owner/repo/issues?per_page=1",
            ]
        );
        assert!(polling::ready("revalidate-304.invalid", false));
    }

    #[test]
    fn a_changed_resource_returns_its_new_validator() {
        let service = GitHubService::new(
            "gh",
            answer(
                true,
                "HTTP/2.0 200 OK\r\nDate: Thu, 12 Nov 2026 23:59:35 GMT\r\nEtag: W/\"next\"\r\nX-Ratelimit-Remaining: 4000\r\n\r\n[{\"number\":1}]",
                "",
            ),
        );
        assert_eq!(
            service
                .revalidate(
                    &repository("revalidate-200.invalid"),
                    "repos/owner/repo/issues",
                    Some("W/\"old\""),
                    &CancellationToken::new(),
                )
                .unwrap(),
            Revalidation::Modified {
                etag: Some("W/\"next\"".into()),
                body: b"[{\"number\":1}]".to_vec(),
                date: Some("2026-11-12T23:59:35Z".parse().unwrap()),
                signed_in: false,
            }
        );
    }

    #[test]
    fn a_refused_resource_is_refused_and_other_failures_are_errors() {
        let host = "revalidate-410.invalid";
        let gone = GitHubService::new(
            "gh",
            answer(
                false,
                "HTTP/2.0 410 Gone\r\n\r\n{\"message\":\"Issues are disabled for this repo\"}",
                "gh: Issues are disabled for this repo (HTTP 410)\n",
            ),
        );
        assert_eq!(
            gone.revalidate(
                &repository(host),
                "repos/owner/repo/issues",
                Some("W/\"abc\""),
                &CancellationToken::new(),
            )
            .unwrap(),
            Revalidation::Refused
        );
        // A probe's failure leaves the reads it guards to find their own.
        assert!(polling::ready(host, false));
        // Nothing to be unchanged from: a proxy's 304 is not an answer.
        let unexpected = GitHubService::new(
            "gh",
            answer(false, "HTTP/2.0 304 Not Modified\r\n\r\n", "gh: HTTP 304\n"),
        );
        assert!(
            unexpected
                .revalidate(
                    &repository("revalidate-unasked.invalid"),
                    "repos/owner/repo/issues",
                    None,
                    &CancellationToken::new(),
                )
                .is_err()
        );
        let unavailable = GitHubService::new(
            "gh",
            answer(false, "HTTP/2.0 502 Bad Gateway\r\n\r\n", "gh: HTTP 502\n"),
        );
        assert!(
            unavailable
                .revalidate(
                    &repository("revalidate-502.invalid"),
                    "repos/owner/repo/issues",
                    Some("W/\"abc\""),
                    &CancellationToken::new(),
                )
                .is_err()
        );
        assert!(polling::ready("revalidate-502.invalid", false));
    }

    #[test]
    fn an_exhausted_core_quota_is_a_rate_limit_and_leaves_graphql_available() {
        let host = "revalidate-exhausted.invalid";
        let service = GitHubService::new(
            "gh",
            answer(
                false,
                &format!(
                    "HTTP/2.0 403 Forbidden\r\nX-Ratelimit-Remaining: 0\r\nX-Ratelimit-Resource: core\r\nX-Ratelimit-Reset: {}\r\n\r\n{{\"message\":\"API rate limit exceeded\"}}",
                    polling::now() + 3600
                ),
                "gh: API rate limit exceeded (HTTP 403)\n",
            ),
        );
        polling::with_scope("revalidate-account", || {
            let error = service
                .revalidate(
                    &repository(host),
                    "repos/owner/repo/issues",
                    Some("W/\"abc\""),
                    &CancellationToken::new(),
                )
                .unwrap_err();
            assert_eq!(
                error.rate_limit().and_then(|limit| limit.resource),
                Some("core".into())
            );
            assert!(polling::with_resource("graphql", || polling::ready(
                host, false
            )));
            assert!(!polling::with_resource("core", || polling::ready(
                host, false
            )));
        });
    }

    #[test]
    fn issues_probe_path_formats_repository_and_creator_queries() {
        let repo = repository("github.com");
        assert_eq!(
            issues_probe_path(&repo, None, 1),
            "repos/owner/repo/issues?state=all&sort=updated&direction=desc&per_page=1"
        );
        assert_eq!(
            issues_probe_path(&repo, Some("octocat"), 30),
            "repos/owner/repo/issues?creator=octocat&state=all&sort=updated&direction=desc&per_page=30"
        );
    }

    #[test]
    fn probe_conditional_transitions_validators_and_refusal_cooldowns() {
        let repo = repository("probe-conditional.invalid");
        let path = issues_probe_path(&repo, None, 1);
        let cancel = CancellationToken::new();

        // Modified installs a validator.
        let modified = GitHubService::new(
            "gh",
            answer(
                true,
                "HTTP/2.0 200 OK\r\nETag: W/\"v1\"\r\nX-Ratelimit-Limit: 5000\r\n\r\n[]",
                "",
            ),
        );
        let state = match modified.probe_conditional(
            &repo,
            &path,
            &ProbeState::Unknown,
            Duration::from_secs(60),
            &cancel,
        ) {
            ProbeOutcome::Modified {
                state, signed_in, ..
            } => {
                assert!(signed_in);
                assert_eq!(state, ProbeState::Validator("W/\"v1\"".into()));
                state
            }
            other => panic!("expected Modified, got {other:?}"),
        };

        // 304 preserves validator.
        let not_modified =
            GitHubService::new("gh", answer(false, "HTTP/2.0 304 Not Modified\r\n\r\n", ""));
        assert_eq!(
            not_modified.probe_conditional(&repo, &path, &state, Duration::from_secs(60), &cancel),
            ProbeOutcome::NotModified(state.clone())
        );

        // Transient error preserves prior validator.
        let failed = GitHubService::new(
            "gh",
            answer(false, "HTTP/2.0 502 Bad Gateway\r\n\r\n", "gh: HTTP 502\n"),
        );
        assert_eq!(
            failed.probe_conditional(&repo, &path, &state, Duration::from_secs(60), &cancel),
            ProbeOutcome::Failed(state.clone())
        );

        // Refusal transitions to Unavailable and skips subsequent probes within cooldown.
        let refused = GitHubService::new(
            "gh",
            answer(false, "HTTP/2.0 410 Gone\r\n\r\n", "gh: HTTP 410\n"),
        );
        let unavailable =
            match refused.probe_conditional(&repo, &path, &state, Duration::from_secs(60), &cancel)
            {
                ProbeOutcome::Unavailable {
                    state,
                    refused_now: true,
                } => state,
                other => panic!("expected Unavailable(refused_now=true), got {other:?}"),
            };
        assert!(unavailable.is_unavailable_within(Duration::from_secs(60)));
        assert!(matches!(
            modified.probe_conditional(
                &repo,
                &path,
                &unavailable,
                Duration::from_secs(60),
                &cancel,
            ),
            ProbeOutcome::Unavailable {
                refused_now: false,
                ..
            }
        ));
    }
}
