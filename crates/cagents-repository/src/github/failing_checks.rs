//! The checks behind a listing's failing rows.
//!
//! A listing asks only what a pull request's checks come to, and GitHub's
//! answer stays `FAILURE` over a cancelled check that a later run replaced.
//! Only the checks themselves tell that from a failure, so the open rows
//! GitHub calls failing have theirs listed in a short read of their own.
use super::repo_cache::{CachedNumbered, CachedNumberedValue, MissedRead};
use super::*;
use crate::work::Read;
use std::thread;

/// How long a page or search someone is waiting to see waits for these
/// checks, however many requests they take and however long those wait for
/// their turn. Past it the page shows what GitHub calls them.
pub const BROWSING_CHECKS_WAIT: Duration = Duration::from_secs(1);
/// As [`BROWSING_CHECKS_WAIT`], for a refresh in the background.
pub const REFRESH_CHECKS_WAIT: Duration = Duration::from_secs(3);
/// Rows read for one listing, two requests' worth. The rest stay failing.
const ROWS: usize = 2 * PULL_REQUEST_CHECKS_BATCH;

/// How long a pull request's listed checks are shown before they are asked for
/// again, in seconds. A failing one can only be replaced; any other answer
/// can still become a failure, which GitHub's summary wouldn't show.
const FAILING_FRESH_SECS: u64 = 5 * 60;
const OTHER_FRESH_SECS: u64 = 2 * 60;
/// How soon a read that failed is tried again. Each further failure doubles
/// it, up to eight times this.
const RETRY_SECS: u64 = 60;
/// How long the last answer is shown while reads miss.
const KEPT_SECS: u64 = 15 * 60;
/// How long it is shown while little of the quota is left. GitHub renews a
/// quota within the hour, and until then the only other answer is the summary
/// these checks already explained. Finished checks of the same commit change
/// only when someone runs them again.
const LOW_QUOTA_KEPT_SECS: u64 = 60 * 60 + KEPT_SECS;

impl<E: ProcessExecutor> GitHubService<E> {
    /// Lists the checks of each open pull request here that GitHub only calls
    /// failing. The answers are shared between processes for a few minutes,
    /// by head commit, and only those not remembered are asked for, unless
    /// little of the quota is left. One whose checks can't be read within
    /// `wait`, or aren't for the quota, keeps its last answer for that commit
    /// for a while. Without one, or when they don't account for what GitHub
    /// says, it stays as it was, so this never fails what it is for. Each row
    /// says when the checks it was given were read.
    pub fn list_failing_checks<'a>(
        &self,
        repository: &GitHubRepoKey,
        pull_requests: impl IntoIterator<Item = &'a mut PullRequest>,
        wait: Duration,
        cancellation: &CancellationToken,
    ) {
        let failing = pull_requests
            .into_iter()
            .filter(|row| only_called_failing(row));
        self.list_checks(repository, failing, wait, cancellation);
    }

    /// As [`Self::list_failing_checks`], for whichever rows these are.
    fn list_checks<'a>(
        &self,
        repository: &GitHubRepoKey,
        rows: impl Iterator<Item = &'a mut PullRequest>,
        wait: Duration,
        cancellation: &CancellationToken,
    ) {
        let rows = rows.take(ROWS).collect::<Vec<_>>();
        if rows.is_empty() {
            return;
        }
        let shared =
            polling::shared_root().zip(crate::github_status::credential_fingerprint().ok());
        let now = polling::now();
        let mut remembered = match &shared {
            Some((root, credential)) => {
                let keys = rows
                    .iter()
                    .map(|row| fingerprint(credential, repository, row))
                    .collect::<Vec<_>>();
                repo_cache::lookup_numbered_batch(root, &keys, now)
            }
            None => vec![None; rows.len()],
        };
        let wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
        let (mut asked, mut fresh) = (Vec::new(), Vec::new());
        for (index, entry) in remembered.iter().enumerate() {
            match entry {
                Some(entry) if fresh_until(entry) > now => fresh.push((fresh_until(entry), index)),
                Some(entry) if is_held_back(entry, wait_ms, now) => {}
                _ => asked.push(index),
            }
        }
        // A request costs the same however few it asks for, so it takes along
        // the rows due next, unless someone waits for it or it asks again
        // after a miss: more take longer.
        let retries = asked.iter().any(|&index| {
            remembered[index]
                .as_ref()
                .is_some_and(|entry| entry.missed.is_some())
        });
        if wait > BROWSING_CHECKS_WAIT && !retries {
            fresh.sort_unstable();
            let room = asked.len().next_multiple_of(PULL_REQUEST_CHECKS_BATCH) - asked.len();
            asked.extend(fresh.into_iter().take(room).map(|(_, index)| index));
        }
        if !asked.is_empty() && !polling::runs_low(&repository.authority()) {
            let numbers = asked
                .iter()
                .map(|&index| rows[index].number)
                .collect::<Vec<_>>();
            let (answers, failure) = within(wait, cancellation, |bounded| {
                // A request that timed out would count against the host and hold
                // back other reads, so each is given longer than all of them have.
                self.view_numbered_with_checks(repository, &numbers, wait * 2, bounded)
            });
            if let Some(error) = failure {
                tracing::debug!(target: "cagents::github::failing_checks", %error, "failing checks could not be listed");
            }
            // An answer is as old as its request: a check that changed since
            // may not be in it.
            let asked_at = now;
            let now = polling::now();
            let mut updates = Vec::new();
            for (&index, answer) in asked.iter().zip(answers) {
                let entry = match answer {
                    Numbered::PullRequest(listed) => CachedNumbered {
                        recorded_at: asked_at,
                        expires_at: asked_at.saturating_add(LOW_QUOTA_KEPT_SECS),
                        value: CachedNumberedValue::PullRequest(listed),
                        missed: None,
                    },
                    // Only taken along, it wasn't due.
                    _ if remembered[index]
                        .as_ref()
                        .is_some_and(|entry| fresh_until(entry) > now) =>
                    {
                        continue;
                    }
                    _ => missed(remembered[index].take(), rows[index], wait_ms, now),
                };
                if let (Some((_, credential)), Some(listed)) = (&shared, listed(&entry)) {
                    updates.push((fingerprint(credential, repository, listed), entry.clone()));
                }
                remembered[index] = Some(entry);
            }
            // A read its caller ended says nothing of GitHub.
            if let Some((root, _)) = &shared
                && !cancellation.is_cancelled()
            {
                let _ = repo_cache::record_numbered_batch(root, updates, now);
            }
        }
        let kept_secs = if polling::runs_low(&repository.authority()) {
            LOW_QUOTA_KEPT_SECS
        } else {
            KEPT_SECS
        };
        for (row, entry) in rows.into_iter().zip(remembered) {
            if let Some(CachedNumbered {
                recorded_at,
                value: CachedNumberedValue::PullRequest(listed),
                ..
            }) = entry
                && now.saturating_sub(recorded_at) < kept_secs
                && listed.head_ref_oid == row.head_ref_oid
                && accounts_for_its_state(&listed)
            {
                row.take_checks(&listed, Some(recorded_at.saturating_mul(1000)));
            }
        }
    }

    /// As [`Self::list_failing_checks`], those from the `checked_out` branches
    /// first: only so many are read, and their worktrees show them too.
    pub(super) fn list_failing_checks_first(
        &self,
        repository: &GitHubRepoKey,
        pull_requests: &mut [PullRequest],
        checked_out: &[&str],
        wait: Duration,
        cancellation: &CancellationToken,
    ) {
        self.list_failing_checks(
            repository,
            checked_out_first(pull_requests, checked_out),
            wait,
            cancellation,
        );
    }

    /// Brings the checks of a listing kept because GitHub says nothing changed
    /// up to date, `checked_out` branches first: they are run again, and stop
    /// or start holding up a merge, without a change it would show. Those
    /// listed here or by another reader lately are only taken over, and
    /// without a cache to share them the listing stays as it was.
    pub(super) fn refresh_listed_checks(
        &self,
        repository: &GitHubRepoKey,
        pull_requests: &mut [PullRequest],
        checked_out: &[&str],
        wait: Duration,
        cancellation: &CancellationToken,
    ) {
        if polling::shared_root().is_none() {
            return;
        }
        let failing = checked_out_first(pull_requests, checked_out).filter(|row| {
            only_called_failing(row) || row.state.0 == "OPEN" && row.checks_read_at.is_some()
        });
        self.list_checks(repository, failing, wait, cancellation);
    }
}

impl PullRequest {
    /// Keeps the checks `known` lists while all this says is that GitHub calls
    /// them failing, as a listing does of those it didn't read. They must be
    /// the same commit's and explain that verdict. `known_at` is when `known`
    /// was read, in Unix milliseconds.
    pub fn keep_listed_checks(&mut self, known: &Self, known_at: Option<u64>) {
        if self.failure_is_explained_by(known) {
            self.take_checks(known, known.checks_read_at.or(known_at));
        }
    }

    /// Shows the checks of `known` as [`Self::take_newer_checks`] does, and
    /// otherwise as [`Self::keep_listed_checks`] does.
    pub fn keep_newer_checks(
        &mut self,
        read: Option<Read>,
        known: &Self,
        known_read: Option<Read>,
    ) {
        if !self.take_newer_checks(read, known, known_read) {
            self.keep_listed_checks(known, known_read.map(|read| read.checks_at_unix_ms));
        }
    }

    /// Shows the checks of `known` where they are the same commit's and were
    /// read after these, and says whether it does. This came with `read` and
    /// `known` with `known_read`: GitHub can confirm that a list hasn't
    /// changed long after its checks were read.
    pub fn take_newer_checks(
        &mut self,
        read: Option<Read>,
        known: &Self,
        known_read: Option<Read>,
    ) -> bool {
        let read_at = |row: &Self, read: Option<Read>| {
            row.checks_read_at
                .or(read.map(|read| read.checks_at_unix_ms))
        };
        let known_at = read_at(known, known_read);
        let newer = known.number == self.number
            && known.head_ref_oid == self.head_ref_oid
            && known.status_check_rollup.is_some()
            && read
                .zip(known_read)
                .is_some_and(|(read, known_read)| read.reader == known_read.reader)
            && known_at > read_at(self, read)
            // A later read that only calls them failing says no more than
            // checks that show the failure was replaced.
            && !known.failure_is_explained_by(self);
        if newer {
            self.take_checks(known, known_at);
        }
        newer
    }

    /// Whether all this says is that GitHub calls its checks failing, and
    /// `known` lists the same commit's and why.
    fn failure_is_explained_by(&self, known: &Self) -> bool {
        only_called_failing(self)
            && known.number == self.number
            && known.head_ref_oid == self.head_ref_oid
            && matches!(
                known
                    .status_check_state
                    .as_ref()
                    .map(|state| state.0.as_str()),
                Some("FAILURE" | "ERROR")
            )
            && accounts_for_its_state(known)
    }

    /// Shows the checks of `listed`, read at `read_at` in Unix milliseconds.
    fn take_checks(&mut self, listed: &Self, read_at: Option<u64>) {
        self.status_check_rollup
            .clone_from(&listed.status_check_rollup);
        self.status_check_state
            .clone_from(&listed.status_check_state);
        self.status_check_count = listed.status_check_count;
        // Whether a required check may be missing from them.
        self.merge_state_status
            .clone_from(&listed.merge_state_status);
        self.checks_read_at = read_at;
    }
}

impl PullRequest {
    /// Keeps the checks `known` lists while all this says is that GitHub calls
    /// them failing, as a listing does of those it didn't read. They must be
    /// the same commit's and explain that verdict. `known_at` is when `known`
    /// was read, in Unix milliseconds.
    pub fn keep_listed_checks(&mut self, known: &Self, known_at: Option<u64>) {
        if only_called_failing(self)
            && known.number == self.number
            && known.head_ref_oid == self.head_ref_oid
            && matches!(
                known
                    .status_check_state
                    .as_ref()
                    .map(|state| state.0.as_str()),
                Some("FAILURE" | "ERROR")
            )
            && accounts_for_its_state(known)
        {
            self.take_checks(known, known.checks_read_at.or(known_at));
        }
    }

    /// Shows the checks of `listed`, read at `read_at` in Unix milliseconds.
    fn take_checks(&mut self, listed: &Self, read_at: Option<u64>) {
        self.status_check_rollup
            .clone_from(&listed.status_check_rollup);
        self.status_check_state
            .clone_from(&listed.status_check_state);
        self.status_check_count = listed.status_check_count;
        // Whether a required check may be missing from them.
        self.merge_state_status
            .clone_from(&listed.merge_state_status);
        self.checks_read_at = read_at;
    }
}

/// Where a pull request's listed checks are remembered.
fn fingerprint(credential: &str, repository: &GitHubRepoKey, listed: &PullRequest) -> String {
    repo_cache::listed_checks_fingerprint(
        credential,
        repository,
        listed.number,
        &listed.head_ref_oid,
    )
}

fn listed(entry: &CachedNumbered) -> Option<&PullRequest> {
    match &entry.value {
        CachedNumberedValue::PullRequest(listed) => Some(listed.as_ref()),
        CachedNumberedValue::Issue(_) | CachedNumberedValue::Missing => None,
    }
}

fn fresh_secs(listed: &PullRequest) -> u64 {
    if listed.check_outcome() == Some(crate::work::CheckOutcome::Failing) {
        FAILING_FRESH_SECS
    } else {
        OTHER_FRESH_SECS
    }
}

/// When the answer kept is to be asked for again.
fn fresh_until(entry: &CachedNumbered) -> u64 {
    listed(entry).map_or(0, |listed| {
        entry.recorded_at.saturating_add(fresh_secs(listed))
    })
}

/// Whether a read missed so lately that one no more patient should wait: the
/// more have missed in a row, the longer.
fn is_held_back(entry: &CachedNumbered, wait_ms: u64, now: u64) -> bool {
    entry.missed.is_some_and(|missed| {
        let retry_secs = RETRY_SECS << missed.count.saturating_sub(1).min(3);
        missed.wait_ms >= wait_ms && now.saturating_sub(missed.at) < retry_secs
    })
}

/// What is remembered of a `row` whose read got no answer: its last one, or
/// that it has none, which is as old as can be. Misses are counted from the
/// first that waited as long as this one, since those of a shorter wait, such
/// as a page's, say nothing of a longer.
fn missed(
    last: Option<CachedNumbered>,
    row: &PullRequest,
    wait_ms: u64,
    now: u64,
) -> CachedNumbered {
    let count = last
        .as_ref()
        .and_then(|last| last.missed)
        .filter(|missed| missed.wait_ms >= wait_ms)
        .map_or(0, |missed| missed.count);
    let (recorded_at, expires_at, value) = match last {
        Some(last) => (last.recorded_at, last.expires_at, last.value),
        None => (
            0,
            0,
            CachedNumberedValue::PullRequest(Box::new(row.clone())),
        ),
    };
    CachedNumbered {
        recorded_at,
        // Past the longest wait for a retry, so misses go on being counted.
        expires_at: expires_at.max(now.saturating_add(KEPT_SECS)),
        value,
        missed: Some(MissedRead {
            at: now,
            wait_ms,
            count: count.saturating_add(1),
        }),
    }
}

/// The rows, those from `checked_out` branches before the others.
fn checked_out_first<'a>(
    pull_requests: &'a mut [PullRequest],
    checked_out: &[&str],
) -> impl Iterator<Item = &'a mut PullRequest> + use<'a> {
    let (first, rest) = pull_requests
        .iter_mut()
        .partition::<Vec<_>, _>(|row| checked_out.contains(&row.head_ref_name.as_str()));
    first.into_iter().chain(rest)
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
        /// The headers before each answer.
        head: String,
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
                    let body = serde_json::json!({"data": {"repository": nodes}});
                    format!("{}{body}", self.head).into_bytes()
                }),
                stderr: Vec::new(),
            })
        }
    }

    fn repository(owner: &str) -> GitHubRepoKey {
        GitHubRepoKey::new(format!("{owner}.invalid"), None, owner, "repo").unwrap()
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
        rows: Vec<PullRequest>,
        answer: F,
    ) -> (Vec<PullRequest>, Vec<Vec<u64>>)
    where
        F: Fn(u64) -> Option<serde_json::Value> + Send + Sync,
    {
        read_with(repository, rows, REFRESH_CHECKS_WAIT, "", answer)
    }

    /// As [`read`], waiting `wait`, where each answer comes after the headers
    /// in `head`.
    fn read_with<F>(
        repository: &GitHubRepoKey,
        mut rows: Vec<PullRequest>,
        wait: Duration,
        head: &str,
        answer: F,
    ) -> (Vec<PullRequest>, Vec<Vec<u64>>)
    where
        F: Fn(u64) -> Option<serde_json::Value> + Send + Sync,
    {
        let forge = Arc::new(Forge {
            asked: Mutex::default(),
            head: head.to_owned(),
            answer,
        });
        GitHubService::new("gh", forge.clone()).list_failing_checks(
            repository,
            &mut rows,
            wait,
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
            assert_eq!(rows, std::slice::from_ref(&failing));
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

    #[test]
    fn a_checked_out_branch_has_its_checks_read_among_many_failing() {
        let repository = repository("checked-out-failing");
        let head = "a".repeat(40);
        let mut rows = (1..=25)
            .map(|number| row(&repository, number, "FAILURE"))
            .collect::<Vec<_>>();
        rows[24].head_ref_name = "mine".into();
        let forge = Arc::new(Forge {
            asked: Mutex::default(),
            head: String::new(),
            answer: |number| {
                Some(listed(
                    &repository,
                    number,
                    &head,
                    &[("CANCELLED", 1), ("SUCCESS", 5)],
                ))
            },
        });
        GitHubService::new("gh", forge.clone()).list_failing_checks_first(
            &repository,
            &mut rows,
            &["mine", "unlisted"],
            REFRESH_CHECKS_WAIT,
            &CancellationToken::new(),
        );
        assert_eq!(
            forge.asked.lock().unwrap().concat(),
            std::iter::once(25).chain(1..=19).collect::<Vec<_>>()
        );
        assert_eq!(rows[24].check_outcome(), Some(CheckOutcome::Passing));
        // The listing keeps its order.
        assert!(rows.iter().map(|row| row.number).eq(1..=25));
    }

    /// A cache shared by the reads of one test, each as another window's.
    struct SharedCache {
        directory: tempfile::TempDir,
        previous: Option<PathBuf>,
    }

    impl SharedCache {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let previous = polling::set_test_shared_root(Some(directory.path().join("gh-cache")));
            Self {
                directory,
                previous,
            }
        }

        /// Makes everything remembered `seconds` older.
        fn age(&self, seconds: u64) {
            let path = self.directory.path().join("gh-cache/numbered-items.json");
            let mut cache: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            for entry in cache["entries"].as_object_mut().unwrap().values_mut() {
                for field in ["/recorded_at", "/expires_at", "/missed/at"] {
                    if let Some(at) = entry.pointer_mut(field) {
                        *at = at.as_u64().unwrap().saturating_sub(seconds).into();
                    }
                }
            }
            std::fs::write(&path, cache.to_string()).unwrap();
        }
    }

    impl Drop for SharedCache {
        fn drop(&mut self) {
            polling::set_test_shared_root(self.previous.take());
        }
    }

    #[test]
    fn listed_checks_are_remembered_between_windows_by_head() {
        let cache = SharedCache::new();
        let repository = repository("remembered-checks");
        let head = "a".repeat(40);
        let answer = |number| {
            // The first was replaced, the second failed.
            let last = if number == 1 { "SUCCESS" } else { "FAILURE" };
            Some(listed(
                &repository,
                number,
                &head,
                &[("CANCELLED", 1), (last, 5)],
            ))
        };
        let rows = vec![
            row(&repository, 1, "FAILURE"),
            row(&repository, 2, "FAILURE"),
        ];
        let outcomes = |rows: &[PullRequest]| {
            rows.iter()
                .map(|row| row.check_outcome().unwrap())
                .collect::<Vec<_>>()
        };
        let expected = [CheckOutcome::Passing, CheckOutcome::Failing];
        let (first, asked) = read(&repository, rows.clone(), answer);
        assert_eq!(
            (outcomes(&first), asked),
            (expected.to_vec(), vec![vec![1, 2]])
        );
        let (again, asked) = read(&repository, rows.clone(), answer);
        assert_eq!(again, first);
        assert!(asked.is_empty());
        // One that no longer fails can fail unseen, so it is asked for sooner.
        cache.age(OTHER_FRESH_SECS);
        let (_, asked) = read(&repository, vec![rows[1].clone()], answer);
        assert!(asked.is_empty());
        let browse = |rows| read_with(&repository, rows, BROWSING_CHECKS_WAIT, "", answer);
        let (_, asked) = browse(rows.clone());
        assert_eq!(asked, [[1]]);
        // A refresh takes the other along, which then isn't due by itself.
        cache.age(OTHER_FRESH_SECS);
        let (_, asked) = read(&repository, rows.clone(), answer);
        assert_eq!(asked, [[1, 2]]);
        cache.age(FAILING_FRESH_SECS - 60);
        let (_, asked) = read(&repository, vec![rows[1].clone()], answer);
        assert!(asked.is_empty());
        cache.age(60);
        let (_, asked) = read(&repository, vec![rows[1].clone()], answer);
        assert_eq!(asked, [[2]]);
        // Another commit's checks are its own.
        let mut pushed = rows[1].clone();
        pushed.head_ref_oid = "b".repeat(40);
        let (_, asked) = read(&repository, vec![pushed], answer);
        assert_eq!(asked, [[2]]);
    }

    #[test]
    fn a_refresh_asks_again_after_a_page_that_could_not_wait() {
        let cache = SharedCache::new();
        let repository = repository("impatient-checks");
        let head = "a".repeat(40);
        let failing = vec![row(&repository, 7, "FAILURE")];
        let asked = |wait, answers: bool| {
            let (rows, asked) = read_with(&repository, failing.clone(), wait, "", |number| {
                answers.then(|| {
                    listed(
                        &repository,
                        number,
                        &head,
                        &[("CANCELLED", 1), ("SUCCESS", 5)],
                    )
                })
            });
            (rows[0].check_outcome().unwrap(), !asked.is_empty())
        };
        let (failing, passing) = (CheckOutcome::Failing, CheckOutcome::Passing);
        assert_eq!(asked(BROWSING_CHECKS_WAIT, false), (failing, true));
        assert_eq!(asked(BROWSING_CHECKS_WAIT, true), (failing, false));
        // The refresh's own miss holds both back.
        assert_eq!(asked(REFRESH_CHECKS_WAIT, false), (failing, true));
        assert_eq!(asked(BROWSING_CHECKS_WAIT, true), (failing, false));
        assert_eq!(asked(REFRESH_CHECKS_WAIT, true), (failing, false));
        cache.age(2 * RETRY_SECS);
        assert_eq!(asked(REFRESH_CHECKS_WAIT, true), (passing, true));
    }

    #[test]
    fn a_missed_read_keeps_the_last_answer_for_a_while() {
        let cache = SharedCache::new();
        let repository = repository("missed-checks");
        let head = "a".repeat(40);
        let failing = row(&repository, 7, "FAILURE");
        let (passing, _) = read(&repository, vec![failing.clone()], |number| {
            Some(listed(
                &repository,
                number,
                &head,
                &[("CANCELLED", 1), ("SUCCESS", 5)],
            ))
        });
        assert_eq!(passing[0].check_outcome(), Some(CheckOutcome::Passing));
        let undated = |mut rows: Vec<PullRequest>| {
            rows[0].checks_read_at = None;
            rows
        };
        let passing = undated(passing);
        let miss = || {
            let (rows, asked) = read(&repository, vec![failing.clone()], |_| None);
            (undated(rows), asked)
        };
        cache.age(OTHER_FRESH_SECS);
        assert_eq!(miss(), (passing.clone(), vec![vec![7]]));
        // It isn't asked for on every listing until GitHub answers.
        assert_eq!(miss(), (passing.clone(), vec![]));
        cache.age(RETRY_SECS);
        assert_eq!(miss(), (passing.clone(), vec![vec![7]]));
        // Each further miss waits longer.
        cache.age(RETRY_SECS);
        assert_eq!(miss(), (passing, vec![]));
        // Too old to trust, it is as GitHub calls it.
        cache.age(KEPT_SECS);
        assert_eq!(miss(), (vec![failing.clone()], vec![vec![7]]));
        assert_eq!(miss(), (vec![failing.clone()], vec![]));
    }

    #[test]
    fn a_row_says_when_its_checks_were_read() {
        let cache = SharedCache::new();
        let repository = repository("dated-checks");
        let head = "a".repeat(40);
        let failing = row(&repository, 7, "FAILURE");
        let dated = || {
            let (rows, _) = read(&repository, vec![failing.clone()], |number| {
                Some(listed(
                    &repository,
                    number,
                    &head,
                    &[("CANCELLED", 1), ("SUCCESS", 5)],
                ))
            });
            rows[0].checks_read_at
        };
        let before = polling::now() * 1000;
        let first = dated().unwrap();
        assert!(first >= before);
        // Remembered, they are as old as they were.
        cache.age(60);
        assert_eq!(dated(), Some(first - 60_000));
    }

    #[test]
    fn a_failure_left_unread_keeps_the_checks_that_explain_it() {
        let repository = repository("kept-explanation");
        let head = "a".repeat(40);
        let failing = row(&repository, 7, "FAILURE");
        let (mut known, _) = read(&repository, vec![failing.clone()], |number| {
            Some(listed(
                &repository,
                number,
                &head,
                &[("CANCELLED", 1), ("SUCCESS", 5)],
            ))
        });
        let mut known = known.remove(0);
        known.checks_read_at = None;
        let kept = |row: &PullRequest, known: &PullRequest| {
            let mut row = row.clone();
            row.keep_listed_checks(known, Some(5));
            (row.check_outcome().unwrap(), row.checks_read_at)
        };
        assert_eq!(kept(&failing, &known), (CheckOutcome::Passing, Some(5)));
        // Read apart from the rest, they have their own time.
        let mut apart = known.clone();
        apart.checks_read_at = Some(3);
        assert_eq!(kept(&failing, &apart), (CheckOutcome::Passing, Some(3)));
        // Checks of another commit, or from before GitHub called them failing,
        // don't explain it.
        let mut pushed = failing.clone();
        pushed.head_ref_oid = "b".repeat(40);
        assert_eq!(kept(&pushed, &known), (CheckOutcome::Failing, None));
        let mut earlier = known.clone();
        earlier.status_check_state = Some(RemoteValue("SUCCESS".into()));
        assert_eq!(kept(&failing, &earlier), (CheckOutcome::Failing, None));
        // What a listing says otherwise is its own.
        let pending = row(&repository, 7, "PENDING");
        assert_eq!(kept(&pending, &known), (CheckOutcome::Pending, None));
    }

    #[test]
    fn the_later_read_of_the_same_checks_is_shown() {
        let repository = repository("later-checks");
        let passing = row(&repository, 7, "SUCCESS");
        let failing = row(&repository, 7, "FAILURE");
        let listed = Read::new("me", 5);
        let shown = |read: Read, known: &PullRequest, known_read: Read| {
            let mut row = passing.clone();
            row.keep_newer_checks(Some(read), known, Some(known_read));
            (row.check_outcome().unwrap(), row.checks_read_at)
        };
        let own = (CheckOutcome::Passing, None);
        assert_eq!(shown(listed, &failing, Read::new("me", 4)), own);
        assert_eq!(shown(listed, &failing, listed), own);
        let later = Read::new("me", 6);
        let newer = (CheckOutcome::Failing, Some(6));
        assert_eq!(shown(listed, &failing, later), newer);
        // GitHub confirming the list doesn't make its checks any newer.
        let confirmed = Read {
            at_unix_ms: 9,
            ..listed
        };
        assert_eq!(shown(confirmed, &failing, later), newer);
        // Another account's, another commit's, or none say nothing of these.
        assert_eq!(shown(listed, &failing, Read::new("other", 6)), own);
        let mut pushed = failing.clone();
        pushed.head_ref_oid = "b".repeat(40);
        assert_eq!(shown(listed, &pushed, later), own);
        let mut unread = failing.clone();
        unread.status_check_rollup = None;
        assert_eq!(shown(listed, &unread, later), own);
    }

    /// Whether a refresh that gets no answer asked about `rows`.
    fn missed_refresh(repository: &GitHubRepoKey, rows: &[PullRequest]) -> bool {
        !read(repository, rows.to_vec(), |_| None).1.is_empty()
    }

    #[test]
    fn each_miss_in_a_row_doubles_the_wait_up_to_eight_minutes() {
        let cache = SharedCache::new();
        let repository = repository("backoff-checks");
        let failing = [row(&repository, 7, "FAILURE")];
        assert!(missed_refresh(&repository, &failing));
        for minutes in [1, 2, 4, 8, 8] {
            // Short of it by more than the test takes.
            cache.age(minutes * 60 - 30);
            assert!(!missed_refresh(&repository, &failing), "{minutes}");
            cache.age(30);
            assert!(missed_refresh(&repository, &failing), "{minutes}");
        }
    }

    #[test]
    fn a_pages_misses_dont_lengthen_a_refreshs_wait() {
        let cache = SharedCache::new();
        let repository = repository("page-misses");
        let failing = [row(&repository, 7, "FAILURE")];
        for minutes in [1, 2, 4] {
            let (_, asked) = read_with(
                &repository,
                failing.to_vec(),
                BROWSING_CHECKS_WAIT,
                "",
                |_| None,
            );
            assert_eq!(asked, [[7]], "{minutes}");
            cache.age(minutes * 60);
        }
        // The first to wait longer, it is tried again after a minute.
        assert!(missed_refresh(&repository, &failing));
        assert!(!missed_refresh(&repository, &failing));
        cache.age(RETRY_SECS);
        assert!(missed_refresh(&repository, &failing));
        cache.age(RETRY_SECS);
        assert!(!missed_refresh(&repository, &failing));
    }

    #[test]
    fn a_retry_takes_no_other_rows_along() {
        let cache = SharedCache::new();
        let repository = repository("lone-retry");
        let head = "a".repeat(40);
        let rows = [
            row(&repository, 1, "FAILURE"),
            row(&repository, 2, "FAILURE"),
        ];
        let answer = |number| Some(listed(&repository, number, &head, &[("FAILURE", 5)]));
        assert!(missed_refresh(&repository, &rows[1..]));
        let (_, asked) = read(&repository, rows[..1].to_vec(), answer);
        assert_eq!(asked, [[1]]);
        cache.age(RETRY_SECS);
        let (_, asked) = read(&repository, rows.to_vec(), answer);
        assert_eq!(asked, [[2]]);
        // Answered, it goes along again with one that is due.
        cache.age(FAILING_FRESH_SECS - RETRY_SECS);
        let (_, asked) = read(&repository, rows.to_vec(), answer);
        assert_eq!(asked, [[1, 2]]);
    }

    #[test]
    fn a_replaced_check_stays_replaced_while_little_quota_is_left() {
        let cache = SharedCache::new();
        let repository = repository("low-quota-replaced");
        let head = "a".repeat(40);
        let failing = row(&repository, 7, "FAILURE");
        let quota = |remaining: u64| {
            format!(
                "HTTP/2.0 200 OK\r\nX-RateLimit-Limit: 5000\r\nX-RateLimit-Remaining: {remaining}\r\nX-RateLimit-Reset: {}\r\n\r\n",
                polling::now() + 3600
            )
        };
        let read_low = |row: &PullRequest| {
            let (rows, asked) = read_with(
                &repository,
                vec![row.clone()],
                REFRESH_CHECKS_WAIT,
                &quota(900),
                |number| {
                    Some(listed(
                        &repository,
                        number,
                        &head,
                        &[("CANCELLED", 1), ("SUCCESS", 5)],
                    ))
                },
            );
            (rows[0].check_outcome().unwrap(), !asked.is_empty())
        };
        // Its own answer says that little is left.
        assert_eq!(read_low(&failing), (CheckOutcome::Passing, true));
        cache.age(KEPT_SECS);
        assert_eq!(read_low(&failing), (CheckOutcome::Passing, false));
        // Another commit's checks are its own.
        let mut pushed = failing.clone();
        pushed.head_ref_oid = "b".repeat(40);
        assert_eq!(read_low(&pushed), (CheckOutcome::Failing, false));
        // With the quota back, an answer this old no longer stands for a miss.
        polling::observed(&repository.authority(), quota(5000).as_bytes());
        let (rows, asked) = read(&repository, vec![failing.clone()], |_| None);
        assert_eq!(rows, std::slice::from_ref(&failing));
        assert_eq!(asked, [[7]]);
    }

    #[test]
    fn little_quota_left_asks_for_no_checks() {
        let repository = repository("low-quota");
        let head = "a".repeat(40);
        let reset = polling::now() + 600;
        for (remaining, asks) in [(1000, true), (999, true), (998, false)] {
            let (_, asked) = read_with(
                &repository,
                vec![row(&repository, 7, "FAILURE")],
                REFRESH_CHECKS_WAIT,
                &format!(
                    "HTTP/2.0 200 OK\r\nX-RateLimit-Limit: 5000\r\nX-RateLimit-Remaining: {remaining}\r\nX-RateLimit-Reset: {reset}\r\n\r\n"
                ),
                |number| Some(listed(&repository, number, &head, &[("CANCELLED", 1)])),
            );
            assert_eq!(!asked.is_empty(), asks, "{remaining}");
        }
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
        assert_eq!(rows, std::slice::from_ref(&failing));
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
