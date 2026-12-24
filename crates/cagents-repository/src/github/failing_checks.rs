//! The checks behind a listing's failing rows.
//!
//! A listing asks only what a pull request's checks come to, and GitHub's
//! answer stays `FAILURE` over a cancelled check that a later run replaced.
//! Only the checks themselves tell that from a failure, so the open rows
//! GitHub calls failing have theirs listed in a short read of their own.
use super::*;

/// How long a page or search someone is waiting to see waits for these
/// checks, however many requests they take and however long those wait for
/// their turn. Past it the page shows what GitHub calls them.
pub const BROWSING_CHECKS_WAIT: Duration = Duration::from_secs(1);
/// As [`BROWSING_CHECKS_WAIT`], for a refresh in the background.
pub const REFRESH_CHECKS_WAIT: Duration = Duration::from_secs(3);
/// Rows read for one listing, two requests' worth. The rest stay failing.
const ROWS: usize = 2 * PULL_REQUEST_CHECKS_BATCH;

impl<E: ProcessExecutor> GitHubService<E> {
    /// Lists the checks of each open pull request here that GitHub only calls
    /// failing. One whose checks can't be read within `wait`, or don't account
    /// for what GitHub says, stays as it was, so this never fails what it is
    /// for.
    pub fn list_failing_checks<'a>(
        &self,
        repository: &GitHubRepoKey,
        pull_requests: impl IntoIterator<Item = &'a mut PullRequest>,
        wait: Duration,
        cancellation: &CancellationToken,
    ) {
        let rows = pull_requests
            .into_iter()
            .filter(|row| only_called_failing(row))
            .take(ROWS)
            .collect::<Vec<_>>();
        if rows.is_empty() {
            return;
        }
        let numbers = rows.iter().map(|row| row.number).collect::<Vec<_>>();
        let (answers, failure) = within(wait, cancellation, |bounded| {
            // A request that timed out would count against the host and hold
            // back other reads, so each is given longer than all of them have.
            self.view_numbered_with_checks(repository, &numbers, wait * 2, bounded)
        });
        if let Some(error) = failure {
            tracing::debug!(target: "cagents::github::failing_checks", %error, "failing checks could not be listed");
        }
        for (row, answer) in rows.into_iter().zip(answers) {
            if let Numbered::PullRequest(listed) = answer
                && listed.head_ref_oid == row.head_ref_oid
                && accounts_for_its_state(&listed)
            {
                row.status_check_rollup = listed.status_check_rollup;
                row.status_check_state = listed.status_check_state;
                row.status_check_count = listed.status_check_count;
                // Whether a required check may be missing from them.
                row.merge_state_status = listed.merge_state_status;
            }
        }
    }
}

/// Whether all a row says of its checks is that GitHub calls them failing.
fn only_called_failing(row: &PullRequest) -> bool {
    row.state.0 == "OPEN"
        && row.status_check_state.is_none()
        && matches!(
            row.status_check_rollup.as_deref(),
            Some([PullRequestCheckRollup::StatusContext { state, .. }]) if state.0 == "FAILURE"
        )
}

/// Whether the checks listed explain what GitHub says of them all: a failure
/// among them, or one that was replaced. Otherwise GitHub knows of a failure
/// they don't show.
fn accounts_for_its_state(listed: &PullRequest) -> bool {
    let Some(state) = &listed.status_check_state else {
        return false;
    };
    !matches!(state.0.as_str(), "FAILURE" | "ERROR")
        || listed.lists_its_verdict()
        || listed.lists_replaced_checks()
}

/// What `read` answers, cancelled once `wait` is over or `cancellation` is.
/// It stays on this thread, which holds the scope its polling is counted in.
fn within<T>(
    wait: Duration,
    cancellation: &CancellationToken,
    read: impl FnOnce(&CancellationToken) -> T,
) -> T {
    let bounded = &CancellationToken::new();
    let (end, ended) = mpsc::sync_channel(1);
    let _waker = cancellation.register_signal(end.clone());
    if cancellation.is_cancelled() {
        bounded.cancel();
    }
    thread::scope(|scope| {
        scope.spawn(move || {
            // Ended or out of time, nobody waits for the read any longer.
            let _ = ended.recv_timeout(wait);
            bounded.cancel();
        });
        let answer = read(bounded);
        // Full, it already holds a signal.
        let _ = end.try_send(());
        answer
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work::CheckOutcome;

    /// Answers each number asked with its checks, by `answer`.
    struct Forge<F> {
        asked: Mutex<Vec<Vec<u64>>>,
        answer: F,
    }

    impl<F> ProcessExecutor for Forge<F>
    where
        F: Fn(u64) -> Option<serde_json::Value> + Send + Sync,
    {
        fn execute(
            &self,
            command: &CommandSpec,
            _: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let numbers = command
                .arguments
                .iter()
                .filter_map(|argument| {
                    let (name, number) = argument.to_str()?.split_once('=')?;
                    name.strip_prefix('p')?.parse::<usize>().ok()?;
                    number.parse().ok()
                })
                .collect::<Vec<u64>>();
            self.asked.lock().unwrap().push(numbers.clone());
            let nodes = numbers
                .iter()
                .enumerate()
                .map(|(index, &number)| Some((format!("p{index}"), (self.answer)(number)?)))
                .collect::<Option<serde_json::Map<_, _>>>();
            Ok(ProcessOutput {
                success: nodes.is_some(),
                exit_code: Some(i32::from(nodes.is_none())),
                signal: None,
                stdout: nodes.map_or_else(Vec::new, |nodes| {
                    serde_json::json!({"data": {"repository": nodes}})
                        .to_string()
                        .into_bytes()
                }),
                stderr: Vec::new(),
            })
        }
    }

    fn repository(owner: &str) -> GitHubRepoKey {
        GitHubRepoKey::new(&format!("{owner}.invalid"), None, owner, "repo").unwrap()
    }

    /// A listing's row, whose checks only come to `state`.
    fn row(repository: &GitHubRepoKey, number: u64, state: &str) -> PullRequest {
        let mut row = fixture_pull_request(number);
        row.url = Url::parse(&format!(
            "https://{}/{}/repo/pull/{number}",
            repository.host, repository.owner
        ))
        .unwrap();
        row.status_check_rollup = Some(
            serde_json::from_value(serde_json::json!([
                {"__typename": "StatusContext", "context": "All checks", "state": state},
            ]))
            .unwrap(),
        );
        row
    }

    /// GitHub's answer for a pull request at `head` with `checks`, each a
    /// conclusion and the minute it finished, of one CI job.
    fn listed(
        repository: &GitHubRepoKey,
        number: u64,
        head: &str,
        checks: &[(&str, u8)],
    ) -> serde_json::Value {
        let contexts = checks
            .iter()
            .map(|(conclusion, minute)| {
                let at = format!("2026-12-01T10:{minute:02}:00Z");
                serde_json::json!({
                    "__typename": "CheckRun", "name": "test", "status": "COMPLETED",
                    "conclusion": conclusion, "detailsUrl": null, "startedAt": at,
                    "completedAt": at,
                    "checkSuite": {"workflowRun": {"event": "push", "workflow": {"name": "CI"}}},
                })
            })
            .collect::<Vec<_>>();
        let mut node = serde_json::to_value(row(repository, number, "FAILURE")).unwrap();
        node["__typename"] = "PullRequest".into();
        node["headRefOid"] = head.into();
        node["mergeStateStatus"] = "UNSTABLE".into();
        node["commits"] = serde_json::json!({"nodes": [{"commit": {"statusCheckRollup": {
            "state": "FAILURE",
            "contexts": {"totalCount": contexts.len(), "nodes": contexts,
                "pageInfo": {"hasNextPage": false, "endCursor": null}},
        }}}]});
        node
    }

    /// `rows` once their failing checks were asked for, and what was asked.
    fn read<F>(
        repository: &GitHubRepoKey,
        mut rows: Vec<PullRequest>,
        answer: F,
    ) -> (Vec<PullRequest>, Vec<Vec<u64>>)
    where
        F: Fn(u64) -> Option<serde_json::Value> + Send + Sync,
    {
        let forge = Arc::new(Forge {
            asked: Mutex::default(),
            answer,
        });
        GitHubService::new("gh", forge.clone()).list_failing_checks(
            repository,
            &mut rows,
            REFRESH_CHECKS_WAIT,
            &CancellationToken::new(),
        );
        let asked = std::mem::take(&mut *forge.asked.lock().unwrap());
        (rows, asked)
    }

    #[test]
    fn a_replaced_cancelled_check_lists_as_passing() {
        let repository = repository("replaced-check");
        let head = "a".repeat(40);
        for (checks, outcome) in [
            (
                &[("CANCELLED", 1), ("SUCCESS", 5)][..],
                CheckOutcome::Passing,
            ),
            (&[("CANCELLED", 1), ("FAILURE", 5)], CheckOutcome::Failing),
            (&[("CANCELLED", 1)], CheckOutcome::Cancelled),
        ] {
            let (rows, _) = read(
                &repository,
                vec![row(&repository, 7, "FAILURE")],
                |number| Some(listed(&repository, number, &head, checks)),
            );
            assert_eq!(rows[0].check_outcome(), Some(outcome), "{checks:?}");
            assert_eq!(rows[0].status_check_count, Some(checks.len() as u64));
        }
    }

    #[test]
    fn a_replaced_check_waits_for_a_required_one_that_may_be_missing() {
        let repository = repository("blocked-replaced");
        let mut answer = listed(
            &repository,
            7,
            &"a".repeat(40),
            &[("CANCELLED", 1), ("SUCCESS", 5)],
        );
        answer["mergeStateStatus"] = "BLOCKED".into();
        let (rows, _) = read(&repository, vec![row(&repository, 7, "FAILURE")], |_| {
            Some(answer.clone())
        });
        assert_eq!(rows[0].check_outcome(), Some(CheckOutcome::Pending));
    }

    #[test]
    fn only_failing_summaries_are_read_again() {
        let repository = repository("failing-summaries");
        let mut closed = row(&repository, 4, "FAILURE");
        closed.state = RemoteValue("CLOSED".into());
        let mut already = row(&repository, 5, "FAILURE");
        already.status_check_state = Some(RemoteValue("FAILURE".into()));
        let rows = vec![
            row(&repository, 1, "SUCCESS"),
            row(&repository, 2, "PENDING"),
            row(&repository, 3, "FAILURE"),
            closed,
            already,
            row(&repository, 6, "ERROR"),
        ];
        let (_, asked) = read(&repository, rows.clone(), |_| None);
        assert_eq!(asked, [[3]]);
        let (_, asked) = read(&repository, rows[..2].to_vec(), |_| None);
        assert!(asked.is_empty());
    }

    #[test]
    fn a_row_keeps_its_failure_unless_its_checks_account_for_it() {
        let repository = repository("unexplained-failure");
        let head = "a".repeat(40);
        let failing = row(&repository, 7, "FAILURE");
        // GitHub says FAILURE of a check that passed: it knows of another.
        let unexplained = listed(&repository, 7, &head, &[("SUCCESS", 5)]);
        // Pushed to since the listing, the checks are another commit's.
        let pushed = listed(
            &repository,
            7,
            &"b".repeat(40),
            &[("CANCELLED", 1), ("SUCCESS", 5)],
        );
        for answer in [Some(unexplained), Some(pushed), None] {
            let (rows, asked) = read(&repository, vec![failing.clone()], |_| answer.clone());
            assert_eq!(rows, [failing.clone()]);
            assert_eq!(asked.len(), 1);
        }
    }

    #[test]
    fn at_most_twenty_failing_rows_are_read() {
        let repository = repository("many-failing");
        let head = "a".repeat(40);
        let rows = (1..=25)
            .map(|number| row(&repository, number, "FAILURE"))
            .collect();
        let (rows, asked) = read(&repository, rows, |number| {
            Some(listed(
                &repository,
                number,
                &head,
                &[("CANCELLED", 1), ("SUCCESS", 5)],
            ))
        });
        assert_eq!(asked.iter().map(Vec::len).collect::<Vec<_>>(), [10, 10]);
        let passing = rows
            .iter()
            .filter(|row| row.check_outcome() == Some(CheckOutcome::Passing))
            .count();
        assert_eq!(passing, 20);
    }

    /// Answers nothing until it is cancelled.
    struct Stalled(mpsc::SyncSender<()>);

    impl ProcessExecutor for Stalled {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let (sender, cancelled) = mpsc::sync_channel(1);
            let _waker = cancellation.register_signal(sender);
            let _ = self.0.try_send(());
            if !cancellation.is_cancelled() {
                cancelled.recv().unwrap();
            }
            Err(ProcessFailure {
                kind: ProcessFailureKind::Cancelled,
                program: command.program.clone(),
                exit_code: None,
                signal: None,
                stdout: Vec::new(),
                stderr: Vec::new(),
                message: "operation was cancelled".into(),
                started: true,
            })
        }
    }

    #[test]
    fn a_stalled_read_ends_with_its_wait_or_its_caller() {
        let repository = repository("stalled-checks");
        let failing = row(&repository, 7, "FAILURE");
        let (started, has_started) = mpsc::sync_channel(1);
        let service = GitHubService::new("gh", Arc::new(Stalled(started)));
        let mut rows = [failing.clone()];
        service.list_failing_checks(
            &repository,
            &mut rows,
            Duration::from_millis(20),
            &CancellationToken::new(),
        );
        assert_eq!(rows, [failing.clone()]);
        // Out of time before it could start, it says nothing.
        let _ = has_started.try_recv();

        // Far longer than the test may take: only its caller ends this one.
        let cancellation = &CancellationToken::new();
        thread::scope(|scope| {
            scope.spawn(move || {
                has_started.recv().unwrap();
                cancellation.cancel();
            });
            service.list_failing_checks(
                &repository,
                &mut rows,
                Duration::from_secs(600),
                cancellation,
            );
        });
        assert_eq!(rows, [failing]);
    }
}
