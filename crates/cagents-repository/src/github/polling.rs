//! One host budget shared by review, inspector and review-request polling.
use super::*;
use std::cell::RefCell;

thread_local! {
    /// Shared workers already captured their credential context off the UI
    /// thread. Keep that context through all service-level pacing decisions.
    static SCOPE: RefCell<Option<String>> = const { RefCell::new(None) };
    static RESOURCE: RefCell<String> = RefCell::new("graphql".into());
}

pub fn with_scope<T>(scope: &str, read: impl FnOnce() -> T) -> T {
    struct Restore(Option<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SCOPE.with(|current| *current.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(SCOPE.with(|current| current.replace(Some(scope.to_owned()))));
    read()
}

pub(crate) fn current_scope() -> Option<String> {
    SCOPE.with(|scope| scope.borrow().clone())
}

/// Foreground admission defaults to GraphQL, which owns the app's polling
/// queries. Transport workers select their actual resource without UI file IO.
pub(crate) fn with_resource<T>(resource: &str, read: impl FnOnce() -> T) -> T {
    struct Restore(String);
    impl Drop for Restore {
        fn drop(&mut self) {
            RESOURCE.with(|current| *current.borrow_mut() = std::mem::take(&mut self.0));
        }
    }
    let _restore = Restore(RESOURCE.with(|current| current.replace(resource.to_owned())));
    read()
}

pub(crate) fn resource() -> String {
    RESOURCE.with(|current| current.borrow().clone())
}

pub(crate) fn classify(text: &str, now: u64) -> Option<RateLimit> {
    RateLimit::classify_for(text, now, &resource())
}

static ACTIVE: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);

/// Workers capture credentials before starting a read. UI admission follows
/// that context without reading credential files on the UI thread. Completion
/// of an older scoped request must never change this binding.
pub(crate) fn bind_scope(host: &str, scope: &str) {
    let host = host.to_ascii_lowercase();
    let first = ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(host.clone(), scope.into())
        .is_none();
    if first {
        let mut budgets = BUDGETS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(budget) = budgets.remove(&host) {
            budgets.insert(format!("{host}:{scope}"), budget);
        }
    }
}

pub(super) fn budget_key(host: &str) -> String {
    SCOPE.with(|scope| match scope.borrow().as_deref() {
        Some(scope) => format!("{}:{scope}", host.to_ascii_lowercase()),
        None => {
            let host = host.to_ascii_lowercase();
            ACTIVE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&host)
                .map_or_else(|| host.clone(), |scope| format!("{host}:{scope}"))
        }
    })
}

#[cfg(any(feature = "ui", test))]
pub use crate::github_rate_limit::wait_for;
pub use crate::github_rate_limit::{RateLimit, now};

/// Where this process shares its GitHub cooldowns, and where it shares what
/// GitHub answered, once it has chosen to.
static SHARED: std::sync::OnceLock<(PathBuf, PathBuf)> = std::sync::OnceLock::new();
/// When each credential scope, host and resource last took on the shared
/// cooldown, so a burst of reads costs one file read.
static ADOPTED: LazyLock<Mutex<HashMap<(String, String), u64>>> = LazyLock::new(Default::default);
/// How long a process goes on its own budget before reading the shared one.
const ADOPT_EVERY: u64 = 5;

/// Shares this process's GitHub cooldowns and what GitHub answered it
/// (`repo-resolutions`, `sidebar-listings`, `branch-heads`, `numbered-items`),
/// through the host budget the agents' `cagents gh` keeps, with every other
/// window, daemon, and editor on the account: a rate limit one of them meets
/// pauses all of them until it resets, and cached GitHub answers are reused
/// without redundant `gh` calls. `cagents-ui`, `cagentsd`, and `ceditor` call
/// this as they start; tests and fixtures that don't keep their budgets and
/// caches apart.
pub fn share_cooldowns() {
    if let Ok(root) = crate::github_status::state_root() {
        let answers = repo_cache::directory(&root);
        let _ = SHARED.set((root, answers));
    }
}

/// The rate limit another process on this credential met, taken into this
/// process's budget so its own readers, the UI's scheduler among them, wait
/// for it too. Read from a worker, at most every [`ADOPT_EVERY`] seconds.
pub(crate) fn adopt_shared(host: &str) {
    let (Some(root), Some(scope)) = (shared_root(), current_scope()) else {
        return;
    };
    let resource = resource();
    let at = now();
    {
        let mut adopted = ADOPTED.lock().unwrap_or_else(|e| e.into_inner());
        let last = adopted
            .entry((budget_key(host), resource.clone()))
            .or_default();
        if at.saturating_sub(*last) < ADOPT_EVERY {
            return;
        }
        *last = at;
    }
    let Some(limit) =
        crate::github_status::peek_cooldown(&root, &scope, &host.to_ascii_lowercase(), &resource)
    else {
        return;
    };
    let mut budgets = BUDGETS.lock().unwrap_or_else(|e| e.into_inner());
    budgets.entry(budget_key(host)).or_default().pause(limit);
}

#[cfg(not(test))]
fn shared_root() -> Option<PathBuf> {
    #[cfg(feature = "test-support")]
    if let Some(root) = TEST_SHARED.with(|root| root.borrow().clone()) {
        return Some(root);
    }
    SHARED.get().map(|(root, _)| root.clone())
}

/// Where [`repo_cache`]'s files are, for a process that shares them.
#[cfg(not(test))]
pub(super) fn shared_answers() -> Option<PathBuf> {
    #[cfg(feature = "test-support")]
    if let Some(root) = TEST_SHARED.with(|root| root.borrow().clone()) {
        return Some(root);
    }
    SHARED.get().map(|(_, answers)| answers.clone())
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// A test's own shared budget: tests never touch the account's.
    static TEST_SHARED: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

#[cfg(test)]
fn shared_root() -> Option<PathBuf> {
    TEST_SHARED.with(|root| root.borrow().clone())
}

#[cfg(test)]
pub(super) fn shared_answers() -> Option<PathBuf> {
    shared_root()
}

/// Gives this thread's reads a shared directory of their own, for tests here
/// and in the crates that read through this one. Returns the one before.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn set_test_shared_root(root: Option<PathBuf>) -> Option<PathBuf> {
    TEST_SHARED.with(|slot| slot.replace(root))
}

/// Tells the other processes on this credential about a rate limit.
fn publish(host: &str, limit: &RateLimit) {
    let (Some(root), Some(scope)) = (shared_root(), current_scope()) else {
        return;
    };
    if crate::github_status::private_directory(&root).is_err() {
        return;
    }
    let _ =
        crate::github_status::try_record_cooldown(&root, &scope, &host.to_ascii_lowercase(), limit);
}

#[derive(Default)]
struct Budget {
    failures: u32,
    /// When the last of `failures` was counted.
    counted: Option<Instant>,
    due: u64,
    rate_limited: bool,
    // Resource-local pauses include ambiguous rate errors, not only confirmed
    // primary exhaustion. Only affirmative secondary evidence sets shared due.
    primary: HashMap<String, u64>,
}
static BUDGETS: LazyLock<Mutex<HashMap<String, Budget>>> = LazyLock::new(Default::default);
/// Reads that fail within this of one another were asked for together, as an
/// opening review's are, and say no more than one of them would.
const TOGETHER: Duration = Duration::from_secs(5);

impl Budget {
    fn count_failure(&mut self) {
        if self.counted.is_none_or(|last| last.elapsed() > TOGETHER) {
            self.failures = self.failures.saturating_add(1);
            self.counted = Some(Instant::now());
        }
    }

    /// Waits out a rate limit: its resource's reset, or a secondary pause
    /// covering every resource.
    fn pause(&mut self, limit: RateLimit) {
        if let Some(resource) = limit.resource {
            let due = self.primary.entry(resource).or_default();
            *due = (*due).max(limit.retry_at);
            if let Some(secondary) = limit.secondary_retry_at {
                self.due = self.due.max(secondary);
                self.rate_limited = true;
            }
        } else {
            self.due = self.due.max(limit.retry_at);
            self.rate_limited = true;
        }
    }

    fn limit(&self, resource: &str, at: u64) -> Option<RateLimit> {
        let secondary = (self.rate_limited && self.due > at).then_some(self.due);
        if let Some(&due) = self.primary.get(resource).filter(|&&due| due > at) {
            Some(RateLimit {
                retry_at: due.max(secondary.unwrap_or(0)),
                resource: Some(resource.into()),
                secondary_retry_at: secondary,
            })
        } else {
            secondary.map(RateLimit::secondary)
        }
    }
}

/// Manual refresh bypasses transient backoff, never applicable server pacing.
/// UI callers inspect the GraphQL budget; REST transports select core/search.
pub fn ready(host: &str, manual: bool) -> bool {
    let at = now();
    BUDGETS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&budget_key(host))
        .is_none_or(|b| b.limit(&resource(), at).is_none() && (b.due <= at || manual))
}

pub fn rate_limit(host: &str) -> Option<RateLimit> {
    BUDGETS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&budget_key(host))
        .and_then(|budget| budget.limit(&resource(), now()))
}

/// The next instant an automatic GraphQL read may run, including ordinary
/// transient-failure backoff as well as rate-limit pauses. UI schedulers use
/// this rather than repeatedly waking at a project deadline that admission
/// will refuse.
pub fn ready_at(host: &str) -> Option<u64> {
    let at = now();
    BUDGETS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&budget_key(host))
        .and_then(|budget| {
            budget
                .limit(&resource(), at)
                .map(|limit| limit.retry_at)
                .into_iter()
                .chain((budget.due > at).then_some(budget.due))
                .max()
        })
}

pub fn rate_limit_for(host: &str, resource: &str) -> Option<RateLimit> {
    with_resource(resource, || rate_limit(host))
}

/// How many seconds a host that couldn't be connected to is left. The read
/// cost it nothing, and nothing says when the network is back but the next.
const UNCONNECTED_WAIT: u64 = 60;

/// Backs off after a failure in which the host asked for no pause: for longer
/// after each in a row, but not where it was never reached (`unconnected`).
fn record_transient_failure(budget: &mut Budget, host: &str, unconnected: bool) {
    if !budget.rate_limited || budget.due <= now() {
        let delay = if unconnected {
            UNCONNECTED_WAIT
        } else {
            30u64.saturating_mul(1u64 << budget.failures.saturating_sub(1).min(6))
        };
        // A per-host/time offset staggers windows recovering together.
        let jitter = host
            .bytes()
            .fold(now(), |n, b| n.wrapping_mul(31).wrapping_add(b as u64))
            % 11;
        let due = now().saturating_add(delay.min(1800) + jitter);
        // What the host's own errors asked for still stands.
        budget.due = if unconnected {
            budget.due.max(due)
        } else {
            due
        };
        budget.rate_limited = false;
    }
}

pub fn failed(host: &str, error: &GitHubError) {
    let rate_limit = error
        .rate_limit()
        .map(|limit| limit.with_resource(&resource()));
    // Closing or switching a review cancels reads without a host outage. Any
    // server pacing already observed still applies, including partial output.
    if rate_limit.is_none()
        && matches!(error, GitHubError::Process(failure) if failure.kind == ProcessFailureKind::Cancelled)
    {
        return;
    }
    if let Some(limit) = &rate_limit {
        publish(host, limit);
    }
    let mut budgets = BUDGETS.lock().unwrap_or_else(|e| e.into_inner());
    let budget = budgets.entry(budget_key(host)).or_default();
    let unconnected = rate_limit.is_none() && is_connection_failure(&error.reported_detail());
    // A missing or signed-out gh never reached the host, and the person may
    // set it up at any moment: look again soon however often it was missing.
    if !unconnected && !GitHubAvailability::from_error(error.clone()).needs_setup() {
        budget.count_failure();
    }
    if let Some(limit) = rate_limit {
        budget.pause(limit);
    } else {
        record_transient_failure(budget, host, unconnected);
    }
}

/// Records a transient non-rate-limit failure a gh elsewhere met for `host`
/// (such as a device's), backing off automatic polls in the current scope
/// only without touching any other process's shared cooldowns.
pub fn failed_scoped(host: &str) {
    let mut budgets = BUDGETS.lock().unwrap_or_else(|e| e.into_inner());
    let budget = budgets.entry(budget_key(host)).or_default();
    budget.count_failure();
    record_transient_failure(budget, host, false);
}

/// Waits out a rate limit a gh elsewhere met for `host`, such as a device's,
/// in the current scope only. Unlike [`failed`], it tells no other process,
/// whose gh it doesn't describe, and counts no failure of this one's.
pub fn pause(host: &str, limit: RateLimit) {
    BUDGETS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(budget_key(host))
        .or_default()
        .pause(limit);
}

pub fn succeeded(host: &str) {
    let mut budgets = BUDGETS.lock().unwrap_or_else(|e| e.into_inner());
    let key = budget_key(host);
    if let Some(budget) = budgets.get_mut(&key) {
        budget.primary.retain(|_, due| *due > now());
        if !budget.rate_limited || budget.due <= now() {
            budget.failures = 0;
            budget.due = 0;
            budget.rate_limited = false;
        }
        if budget.primary.is_empty() && !budget.rate_limited {
            budgets.remove(&key);
        }
    }
}

/// What GitHub last said is left of an hour's quota.
struct Quota {
    limit: u64,
    remaining: u64,
    reset: u64,
}
/// By [`budget_key`] and resource.
static QUOTAS: LazyLock<Mutex<HashMap<(String, String), Quota>>> = LazyLock::new(Default::default);

/// Keeps the quota an answer's headers name.
pub(super) fn observed(host: &str, head: &[u8]) {
    let header = |name: &str| {
        super::conditional::response_header(head, name).and_then(|value| value.parse::<u64>().ok())
    };
    if let (Some(limit), Some(remaining), Some(reset)) = (
        header("x-ratelimit-limit"),
        header("x-ratelimit-remaining"),
        header("x-ratelimit-reset"),
    ) {
        let quota = Quota {
            limit,
            remaining,
            reset,
        };
        QUOTAS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((budget_key(host), resource()), quota);
    }
}

/// Whether less than a fifth of the quota was left when GitHub last said, so
/// a read nobody would miss should leave it. Unknown, it isn't low.
pub fn runs_low(host: &str) -> bool {
    QUOTAS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(budget_key(host), resource()))
        .is_some_and(|quota| quota.reset > now() && quota.remaining < quota.limit / 5)
}

/// When it was `at`, in Unix seconds, on the clock that says `now` at
/// `now_unix_ms`. An answer another process shared expires as if this one had
/// asked then.
pub fn shared_instant(now: Instant, now_unix_ms: u64, at: u64) -> Instant {
    let age = Duration::from_millis(now_unix_ms.saturating_sub(at.saturating_mul(1000)));
    now.checked_sub(age).unwrap_or(now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    /// Has the next failure count, as one of a read that waited the last out.
    fn wait_out(host: &str) {
        let mut budgets = BUDGETS.lock().unwrap();
        budgets.get_mut(&budget_key(host)).unwrap().counted = None;
    }

    #[test]
    fn a_gh_to_set_up_is_looked_for_again_soon_however_often_it_was_missing() {
        let failure = |kind| {
            let command = CommandSpec::new("gh");
            crate::process::process_failure(&command, kind, "fixture", false)
        };
        let waits = |host: &str, error: GitHubError| {
            with_scope("gh-to-set-up", || {
                for _ in 0..8 {
                    failed(host, &error);
                    wait_out(host);
                }
                let waits = ready_at(host).unwrap().saturating_sub(now());
                BUDGETS.lock().unwrap().remove(&budget_key(host));
                waits
            })
        };
        let missing = GitHubError::Process(failure(ProcessFailureKind::Spawn));
        assert!(waits("missing-gh.invalid", missing) <= 40);
        // As the first read, `gh repo view`, leaves it, and as later ones do.
        let mut signed_out = failure(ProcessFailureKind::Exit);
        signed_out.exit_code = Some(4);
        assert!(waits("signed-out.invalid", signed_out.clone().into()) <= 40);
        let signed_out = GitHubError::AuthenticationRequired {
            host: "signed-out.invalid".into(),
            failure: Box::new(signed_out),
        };
        assert!(waits("signed-out.invalid", signed_out) <= 40);
        // A host that doesn't answer is still asked less and less often.
        let silent = GitHubError::Process(failure(ProcessFailureKind::TimedOut));
        assert!(waits("silent.invalid", silent) > 1000);
    }

    #[test]
    fn reads_that_fail_together_back_off_as_one() {
        with_scope("failed-together", || {
            let host = "failed-together.invalid";
            for _ in 0..3 {
                failed(host, &GitHubError::Inspection("HTTP 502".into()));
            }
            assert_eq!(BUDGETS.lock().unwrap()[&budget_key(host)].failures, 1);
            BUDGETS.lock().unwrap().remove(&budget_key(host));
        });
    }

    /// The agents' `cagents gh` and this process keep one host budget: a
    /// limit either meets pauses the other's reads of that resource, and
    /// only that resource, without a request.
    #[test]
    fn a_rate_limit_another_process_met_pauses_this_one_and_this_ones_pauses_others() {
        struct Answers(Mutex<Vec<&'static str>>);
        impl ProcessExecutor for Answers {
            fn execute(
                &self,
                command: &CommandSpec,
                _: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                self.0.lock().unwrap().push(command_resource(command));
                Ok(ProcessOutput {
                    success: true,
                    exit_code: Some(0),
                    signal: None,
                    stdout: br#"{"data":{"viewer":{"login":"reader"}}}"#.to_vec(),
                    stderr: vec![],
                })
            }
        }
        let root = tempfile::tempdir().unwrap();
        let shared = root.path().join("github-status");
        TEST_SHARED.with(|root| *root.borrow_mut() = Some(shared.clone()));
        let credentials = "shared-cooldown-account";
        let host = "shared-cooldown.invalid";
        let repository = GitHubRepoKey::new(host, None, "o", "r").unwrap();
        let executor = Arc::new(Answers(Mutex::default()));
        let service = GitHubService::new("gh", executor.clone());
        let cancellation = CancellationToken::new();
        with_scope(credentials, || {
            // An agent's `cagents gh` met the account's spent GraphQL quota.
            let reset = now() + 600;
            crate::github_status::private_directory(&shared).unwrap();
            crate::github_status::record_cooldown(
                &shared,
                credentials,
                host,
                &RateLimit {
                    retry_at: reset,
                    resource: Some("graphql".into()),
                    secondary_retry_at: None,
                },
                &cancellation,
            )
            .unwrap();
            // Reading it waits for no lock, which a stopped `cagents gh`
            // could hold.
            let _held = crate::github_status::lock(
                &crate::github_status::host_paths(&shared, credentials, host).0,
                &cancellation,
            )
            .unwrap();
            let refused = service
                .graphql(&repository, "query{viewer{login}}", vec![], &cancellation)
                .unwrap_err();
            assert_eq!(
                refused.rate_limit().map(|limit| limit.retry_at),
                Some(reset)
            );
            assert!(executor.0.lock().unwrap().is_empty());
            // The UI's scheduler, which reads no files, now waits as well.
            assert_eq!(ready_at(host), Some(reset));
            // REST quota is still there to read with.
            let rest = service.gh_command(["api", "--include", "repos/o/r"]);
            service
                .run_checked(&rest, &repository, &cancellation)
                .unwrap();
            assert_eq!(*executor.0.lock().unwrap(), ["core"]);
            BUDGETS.lock().unwrap().remove(&budget_key(host));
        });

        // A limit this process meets is the others' to wait for too, from a
        // fresh state directory.
        std::fs::remove_dir_all(&shared).unwrap();
        let other = "shared-publish.invalid";
        let meet = || {
            with_scope(credentials, || {
                failed(
                    other,
                    &GitHubError::RateLimited {
                        limit: RateLimit::secondary(now() + 120),
                    },
                );
                BUDGETS.lock().unwrap().remove(&budget_key(other));
            })
        };
        let published = |resource| {
            crate::github_status::peek_cooldown(&shared, credentials, other, resource).is_some()
        };
        // Publishing waits for no lock either: a busy one drops the update,
        // which this process keeps in its own budget.
        crate::github_status::private_directory(&shared).unwrap();
        let held = crate::github_status::lock(
            &crate::github_status::host_paths(&shared, credentials, other).0,
            &cancellation,
        )
        .unwrap();
        let started = std::time::Instant::now();
        meet();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(!published("graphql"));
        drop(held);
        meet();
        assert!(published("graphql") && published("core"));
        TEST_SHARED.with(|root| *root.borrow_mut() = None);
    }

    #[test]
    fn headerless_plain_cli_graphql_failure_leaves_rest_reads_and_comments_available() {
        struct Headerless {
            commands: Mutex<Vec<CommandSpec>>,
        }
        impl ProcessExecutor for Headerless {
            fn execute(
                &self,
                command: &CommandSpec,
                _: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                self.commands.lock().unwrap().push(command.clone());
                let graphql = command_resource(command) == "graphql";
                if graphql {
                    assert_eq!(command.arguments[0], "pr");
                    assert_eq!(command.arguments[1], "view");
                    assert!(!command.arguments.iter().any(|arg| arg == "--include"));
                }
                Ok(ProcessOutput {
                    success: !graphql,
                    exit_code: Some(if graphql { 1 } else { 0 }),
                    signal: None,
                    stdout: if graphql {
                        vec![]
                    } else {
                        br#"{"id":1,"ok":true}"#.to_vec()
                    },
                    stderr: if graphql {
                        b"GraphQL: API rate limit already exceeded\n".to_vec()
                    } else {
                        vec![]
                    },
                })
            }
        }
        let repository =
            GitHubRepoKey::new("headerless-rate-scope.invalid", None, "owner", "repo").unwrap();
        let key = PullRequestKey::new(repository.clone(), 1).unwrap();
        let executor = Arc::new(Headerless {
            commands: Mutex::new(vec![]),
        });
        let service = GitHubService::new("gh", executor.clone());
        let cancellation = CancellationToken::new();
        with_scope("headerless-account", || {
            let error = service.view(&key, &cancellation).unwrap_err();
            let limit = error.rate_limit().unwrap();
            assert_eq!(limit.resource.as_deref(), Some("graphql"));
            assert_eq!(limit.secondary_retry_at, None);
            assert!(!ready(&repository.authority(), false));
            assert!(with_resource("core", || ready(
                &repository.authority(),
                false
            )));
            let rest = service.gh_command(["api", "--include", "repos/owner/repo"]);
            service
                .run_checked(&rest, &repository, &cancellation)
                .unwrap();
            assert!(matches!(
                service.post_single_review_comment(
                    &key,
                    &"a".repeat(40),
                    &AddReviewThreadRequest {
                        review_id: "unused".into(),
                        path: "file.rs".into(),
                        subject: ReviewThreadSubject::File,
                        body: "A comment".into(),
                    },
                    &cancellation,
                ),
                Ok(ReviewMutationOutcome::Applied(()))
            ));
            assert!(service.view(&key, &cancellation).is_err());
            assert!(
                service
                    .graphql(&repository, "query{viewer{login}}", vec![], &cancellation)
                    .is_err()
            );
            assert_eq!(executor.commands.lock().unwrap().len(), 3);
            BUDGETS
                .lock()
                .unwrap()
                .remove(&budget_key(&repository.authority()));
        });
    }

    #[test]
    fn primary_resources_do_not_block_other_transports_but_secondary_pacing_does() {
        struct Healthy {
            commands: Mutex<Vec<CommandSpec>>,
            exhausted: Mutex<Option<&'static str>>,
        }
        impl ProcessExecutor for Healthy {
            fn execute(
                &self,
                command: &CommandSpec,
                _: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                self.commands.lock().unwrap().push(command.clone());
                let resource = command_resource(command);
                let mut exhausted = self.exhausted.lock().unwrap();
                if *exhausted == Some(resource) {
                    *exhausted = None;
                    return Ok(ProcessOutput { success: false, exit_code: Some(1), signal: None,
                        stdout: format!("HTTP/2.0 403 Forbidden\r\nX-RateLimit-Remaining: 0\r\nX-RateLimit-Resource: {resource}\r\nX-RateLimit-Reset: {}\r\n\r\n{{\"message\":\"API rate limit exceeded\"}}", now() + 3600).into_bytes(), stderr: vec![] });
                }
                Ok(ProcessOutput {
                    success: true,
                    exit_code: Some(0),
                    signal: None,
                    stdout: if command_resource(command) == "graphql" {
                        br#"{"data":{"viewer":{"login":"reader"}}}"#.to_vec()
                    } else {
                        br#"{"id":1,"ok":true}"#.to_vec()
                    },
                    stderr: vec![],
                })
            }
        }
        let host = "resource-isolation.invalid";
        let repository = GitHubRepoKey::new(host, None, "owner", "repo").unwrap();
        let executor = Arc::new(Healthy {
            commands: Mutex::new(vec![]),
            exhausted: Mutex::new(Some("graphql")),
        });
        let service = GitHubService::new("gh", executor.clone());
        let cancellation = CancellationToken::new();
        with_scope("resource-account", || {
            assert!(
                service
                    .graphql(&repository, "query{viewer{login}}", vec![], &cancellation)
                    .is_err()
            );
            assert!(!ready(host, false));
            let rest = service.gh_command(["api", "--include", "repos/owner/repo"]);
            assert!(
                service
                    .run_checked(&rest, &repository, &cancellation)
                    .is_ok()
            );
            assert!(matches!(
                service.post_single_review_comment(
                    &PullRequestKey::new(repository.clone(), 1).unwrap(),
                    &"a".repeat(40),
                    &AddReviewThreadRequest {
                        review_id: "unused".into(),
                        path: "file.rs".into(),
                        subject: ReviewThreadSubject::File,
                        body: "A comment".into()
                    },
                    &cancellation,
                ),
                Ok(ReviewMutationOutcome::Applied(()))
            ));
            assert!(
                service
                    .graphql(&repository, "query{viewer{login}}", vec![], &cancellation)
                    .is_err()
            );
            assert_eq!(executor.commands.lock().unwrap().len(), 3);
            BUDGETS.lock().unwrap().remove(&budget_key(host));
            *executor.exhausted.lock().unwrap() = Some("core");
            assert!(
                service
                    .run_checked(&rest, &repository, &cancellation)
                    .is_err()
            );
            assert!(
                ready(host, false),
                "UI GraphQL admission ignores core exhaustion"
            );
            service
                .graphql(&repository, "query{viewer{login}}", vec![], &cancellation)
                .unwrap();
            assert!(
                service
                    .run_checked(&rest, &repository, &cancellation)
                    .is_err()
            );
            assert_eq!(executor.commands.lock().unwrap().len(), 5);
            let secondary = classify("secondary rate limit\nRetry-After: 60", now()).unwrap();
            failed(host, &GitHubError::RateLimited { limit: secondary });
            assert!(!ready(host, true));
            assert!(
                service
                    .graphql(&repository, "query{viewer{login}}", vec![], &cancellation)
                    .is_err()
            );
            assert!(
                service
                    .run_checked(&rest, &repository, &cancellation)
                    .is_err()
            );
            assert_eq!(executor.commands.lock().unwrap().len(), 5);
            with_scope("another-account", || {
                assert!(ready(host, false));
                service
                    .run_checked(&rest, &repository, &cancellation)
                    .unwrap();
            });
            BUDGETS.lock().unwrap().remove(&budget_key(host));
        });
    }

    #[test]
    fn enterprise_ports_keep_primary_and_secondary_worker_and_ui_budgets_separate() {
        struct Enterprise {
            headers: String,
            commands: Mutex<Vec<CommandSpec>>,
        }
        impl ProcessExecutor for Enterprise {
            fn execute(
                &self,
                command: &CommandSpec,
                _: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                self.commands.lock().unwrap().push(command.clone());
                let limited = command
                    .arguments
                    .iter()
                    .any(|arg| arg.to_string_lossy().ends_with(":8443"));
                Ok(ProcessOutput {
                    success: !limited,
                    exit_code: Some(if limited { 1 } else { 0 }),
                    signal: None,
                    stdout: if limited {
                        format!("HTTP/2.0 403 Forbidden\r\n{}\r\n\r\n{{\"message\":\"API rate limit exceeded\"}}", self.headers).into_bytes()
                    } else {
                        br#"{"data":{"viewer":{"login":"reader"}}}"#.to_vec()
                    },
                    stderr: vec![],
                })
            }
        }
        for (suffix, headers) in [
            (
                "primary",
                format!(
                    "X-RateLimit-Remaining: 0\r\nX-RateLimit-Resource: graphql\r\nX-RateLimit-Reset: {}",
                    now() + 3600
                ),
            ),
            ("secondary", "Retry-After: 60".into()),
        ] {
            let host = format!("ports-{suffix}.invalid");
            let first = GitHubRepoKey::new(&host, Some(8443), "owner", "repo").unwrap();
            let second = GitHubRepoKey::new(&host, Some(9443), "owner", "repo").unwrap();
            bind_scope(&first.authority(), "same-account");
            bind_scope(&second.authority(), "same-account");
            let executor = Arc::new(Enterprise {
                headers,
                commands: Mutex::new(vec![]),
            });
            let service = GitHubService::new("gh", executor.clone());
            with_scope("same-account", || {
                assert!(
                    service
                        .graphql(
                            &first,
                            "query{viewer{login}}",
                            vec![],
                            &CancellationToken::new()
                        )
                        .is_err()
                );
                service
                    .graphql(
                        &second,
                        "query{viewer{login}}",
                        vec![],
                        &CancellationToken::new(),
                    )
                    .unwrap();
                assert!(
                    service
                        .graphql(
                            &first,
                            "query{viewer{login}}",
                            vec![],
                            &CancellationToken::new()
                        )
                        .is_err()
                );
            });
            // UI admission uses the worker's authority binding without touching
            // credential files or the shared cache on its thread.
            assert!(!ready(&first.authority(), false));
            assert!(ready(&second.authority(), false));
            assert_eq!(executor.commands.lock().unwrap().len(), 2);
            BUDGETS
                .lock()
                .unwrap()
                .retain(|key, _| !key.starts_with(&host));
            ACTIVE.lock().unwrap().remove(&first.authority());
            ACTIVE.lock().unwrap().remove(&second.authority());
        }
    }

    #[test]
    fn local_coordination_refusal_proves_no_mutation_was_submitted() {
        struct Deferred;
        impl ProcessExecutor for Deferred {
            fn execute(
                &self,
                command: &CommandSpec,
                _: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                assert_eq!(
                    command
                        .environment
                        .get(&OsString::from("CAGENTS_GH_NONBLOCKING")),
                    Some(&OsString::from("1"))
                );
                Ok(ProcessOutput { success: false, exit_code: Some(75), signal: None, stdout: vec![],
                    stderr: b"cagents-gh: deferred GitHub requests are paused by the shared rate limit.\nRetry-After: 3600\n".to_vec() })
            }
        }
        let repository =
            GitHubRepoKey::new("local-deferral.invalid", None, "owner", "repo").unwrap();
        let service = GitHubService::new("gh", Arc::new(Deferred));
        let outcome = service
            .mutate(
                &repository,
                "mutation{test}",
                vec![],
                "/test",
                &CancellationToken::new(),
            )
            .unwrap();
        let ReviewMutationOutcome::NotApplied { failure } = outcome else {
            panic!("local refusal is never an unknown write outcome")
        };
        assert!(!failure.started);
        assert!(
            failure
                .to_string()
                .contains("paused by the shared rate limit")
        );
        assert!(GitHubError::Process(failure).rate_limit().unwrap().retry_at >= now() + 3599);
        BUDGETS
            .lock()
            .unwrap()
            .retain(|key, _| !key.starts_with(&repository.host));
        ACTIVE.lock().unwrap().remove(&repository.host);
    }

    #[test]
    fn late_old_account_error_does_not_poison_the_current_account_budget() {
        struct Delayed {
            started: mpsc::Sender<()>,
            release: Mutex<mpsc::Receiver<()>>,
        }
        impl ProcessExecutor for Delayed {
            fn execute(
                &self,
                _: &CommandSpec,
                _: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                self.started.send(()).unwrap();
                self.release.lock().unwrap().recv().unwrap();
                Ok(ProcessOutput {
                    success: false,
                    exit_code: Some(1),
                    signal: None,
                    stdout: br#"HTTP/2.0 200 OK
Retry-After: 120

{"data":null,"errors":[{"type":"RATE_LIMITED","message":"secondary rate limit"}]}"#
                        .to_vec(),
                    stderr: vec![],
                })
            }
        }
        struct Healthy;
        impl ProcessExecutor for Healthy {
            fn execute(
                &self,
                _: &CommandSpec,
                _: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                Ok(ProcessOutput {
                    success: true,
                    exit_code: Some(0),
                    signal: None,
                    stdout: br#"{"data":{"viewer":{"login":"current"}}}"#.to_vec(),
                    stderr: vec![],
                })
            }
        }
        let host = "late-account-error.invalid";
        let repository = GitHubRepoKey::new(host, None, "owner", "repo").unwrap();
        let (started, wait_started) = mpsc::channel();
        let (release, wait_release) = mpsc::channel();
        bind_scope(host, "old-account");
        let old_repository = repository.clone();
        let old = thread::spawn(move || {
            with_scope("old-account", || {
                GitHubService::new(
                    "gh",
                    Arc::new(Delayed {
                        started,
                        release: Mutex::new(wait_release),
                    }),
                )
                .graphql(
                    &old_repository,
                    "query{viewer{login}}",
                    vec![],
                    &CancellationToken::new(),
                )
            })
        });
        wait_started.recv_timeout(Duration::from_secs(5)).unwrap();
        let current = GitHubService::new("gh", Arc::new(Healthy));
        current
            .graphql(
                &repository,
                "query{viewer{login}}",
                vec![],
                &CancellationToken::new(),
            )
            .unwrap();
        release.send(()).unwrap();
        assert!(old.join().unwrap().is_err());
        assert!(
            ready(host, false),
            "an old in-flight response cannot pause the new account"
        );
        with_scope("old-account", || assert!(!ready(host, false)));
        current
            .graphql(
                &repository,
                "query{viewer{login}}",
                vec![],
                &CancellationToken::new(),
            )
            .unwrap();
        let current_scope = crate::github_status::credential_fingerprint().unwrap();
        with_scope(&current_scope, || {
            failed(
                host,
                &GitHubError::RateLimited {
                    limit: RateLimit::secondary(now() + 120),
                },
            )
        });
        assert!(
            !ready(host, false),
            "shared scan limits still pause ordinary app reads"
        );
        assert!(
            current
                .graphql(
                    &repository,
                    "query{viewer{login}}",
                    vec![],
                    &CancellationToken::new()
                )
                .is_err()
        );
        BUDGETS
            .lock()
            .unwrap()
            .retain(|key, _| !key.starts_with(host));
        ACTIVE.lock().unwrap().remove(host);
    }

    #[test]
    fn captured_credentials_isolate_pacing_and_restore_scope_after_unwind() {
        let host = "credential-scope.invalid";
        let limit = GitHubError::RateLimited {
            limit: RateLimit::secondary(now() + 120),
        };
        failed(host, &limit);
        assert!(!ready(host, false));
        with_scope("first", || {
            assert!(ready(host, false));
            failed(host, &limit);
            assert!(!ready(host, false));
            with_scope("second", || assert!(ready(host, false)));
            assert!(!ready(host, false));
        });
        let _ = std::panic::catch_unwind(|| with_scope("panic", || panic!("scope test")));
        assert_eq!(budget_key(host), host);
        with_scope("first", || {
            assert!(!ready(host, false));
            BUDGETS.lock().unwrap().remove(&budget_key(host));
        });
        BUDGETS.lock().unwrap().remove(host);
    }
    #[test]
    fn classifies_primary_secondary_graphql_and_abuse_limits() {
        for text in [
            "API rate limit exceeded\nX-RateLimit-Reset: 200",
            "X-RateLimit-Remaining: 0\nX-RateLimit-Reset: 200",
            "secondary rate limit\nRetry-After: 100",
            "GraphQL RATE_LIMITED\nRetry-After: 100",
            "abuse detection\nRetry-After: 100",
        ] {
            assert_eq!(
                RateLimit::classify(text, 100).unwrap().retry_at,
                200,
                "{text}"
            );
        }
        assert_eq!(RateLimit::classify("secondary rate limit\nRetry-After: 100\nX-RateLimit-Remaining: 4000\nX-RateLimit-Reset: 3600", 100).unwrap().retry_at, 200);
        assert_eq!(
            RateLimit::classify(
                "X-RateLimit-Remaining: 0\nX-RateLimit-Reset: 105\nRetry-After: 20",
                100
            )
            .unwrap()
            .retry_at,
            120
        );
        assert_eq!(
            RateLimit::classify(
                "X-RateLimit-Remaining: 0\nX-RateLimit-Reset: 150\nRetry-After: 20",
                100
            )
            .unwrap()
            .retry_at,
            150
        );
        assert!(RateLimit::classify("network disconnected", 100).is_none());
        assert!(RateLimit::classify("Access-Control-Expose-Headers: Retry-After, X-RateLimit-Remaining, X-RateLimit-Reset\nX-RateLimit-Remaining: 4000\nX-RateLimit-Reset: 200", 100).is_none());
    }
    #[test]
    fn one_host_budget_pauses_all_pollers_and_manual_bypasses_only_transient_failures() {
        let host = "polling-test.invalid";
        failed(host, &GitHubError::Inspection("offline".into()));
        assert!(!ready(host, false));
        assert!(ready(host, true));
        let first = BUDGETS.lock().unwrap().get(host).unwrap().due;
        wait_out(host);
        failed(host, &GitHubError::Inspection("offline".into()));
        assert!(BUDGETS.lock().unwrap().get(host).unwrap().due > first);
        failed(
            host,
            &GitHubError::RateLimited {
                limit: RateLimit::secondary(now() + 120),
            },
        );
        assert!(!ready(host, false));
        assert!(!ready(host, true));
        succeeded(host);
        assert!(!ready(host, false));
        BUDGETS.lock().unwrap().remove(host);
    }

    /// A night offline leaves nothing to wait out once the network is back.
    #[test]
    fn a_host_out_of_reach_is_tried_again_every_minute() {
        let host = "polling-unconnected-test.invalid";
        let failure = |stderr: &str| {
            GitHubError::Process(ProcessFailure {
                kind: ProcessFailureKind::Exit,
                program: "gh".into(),
                exit_code: Some(1),
                signal: None,
                stdout: vec![],
                stderr: stderr.into(),
                message: "gh exited with status 1".into(),
                started: true,
            })
        };
        let wait = || BUDGETS.lock().unwrap().get(host).unwrap().due - now();
        for _ in 0..40 {
            failed(
                host,
                &failure(
                    "error connecting to api.github.com\ncheck your internet connection or https://githubstatus.com\n",
                ),
            );
            assert!(!ready(host, false));
            assert!(ready(host, true));
            assert!(wait() <= UNCONNECTED_WAIT + 10);
        }
        for _ in 0..40 {
            failed(host, &failure("gh: Bad Gateway (HTTP 502)\n"));
            wait_out(host);
        }
        assert!(wait() > 1000);
        failed(host, &failure("error connecting to api.github.com\n"));
        assert!(wait() > 1000);
        BUDGETS.lock().unwrap().remove(host);
    }

    #[test]
    fn cancelled_process_leaves_new_and_existing_host_budgets_unchanged() {
        let host = "polling-cancelled-process-test.invalid";
        let mut failure = ProcessFailure {
            kind: ProcessFailureKind::Cancelled,
            program: "gh".into(),
            exit_code: None,
            signal: None,
            stdout: vec![],
            stderr: vec![],
            message: "operation cancelled".into(),
            started: false,
        };
        for started in [false, true] {
            failure.started = started;
            failed(host, &GitHubError::Process(failure.clone()));
            assert!(ready(host, false));
            assert!(!BUDGETS.lock().unwrap().contains_key(host));
        }
        // A timeout remains a transient failure even with the same message.
        let cancelled = GitHubError::Process(failure.clone());
        failure.kind = ProcessFailureKind::TimedOut;
        failed(host, &GitHubError::Process(failure));
        assert!(!ready(host, false));
        assert!(ready(host, true));
        let snapshot = || {
            let budgets = BUDGETS.lock().unwrap();
            let budget = budgets.get(host).unwrap();
            (budget.failures, budget.due, budget.rate_limited)
        };
        let transient = snapshot();
        failed(host, &cancelled);
        assert_eq!(snapshot(), transient);

        let limit = RateLimit::secondary(now() + 120);
        failed(
            host,
            &GitHubError::RateLimited {
                limit: limit.clone(),
            },
        );
        let rate_limited = snapshot();
        failed(host, &cancelled);
        assert_eq!(snapshot(), rate_limited);
        assert_eq!(rate_limit(host), Some(limit));
        assert!(!ready(host, true));
        BUDGETS.lock().unwrap().remove(host);
    }

    #[test]
    fn cancelled_process_preserves_server_pacing_from_partial_output() {
        let host = "polling-cancelled-rate-limit-test.invalid";
        let retry_at = now() + 120;
        failed(
            host,
            &GitHubError::Process(ProcessFailure {
                kind: ProcessFailureKind::Cancelled,
                program: "gh".into(),
                exit_code: None,
                signal: None,
                stdout: format!(
                    "HTTP/2.0 403 Forbidden\r\nX-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: {retry_at}\r\n\r\n"
                )
                .into_bytes(),
                stderr: vec![],
                message: "operation cancelled".into(),
                started: true,
            }),
        );
        assert_eq!(
            rate_limit(host),
            Some(RateLimit::primary("graphql", retry_at))
        );
        assert!(!ready(host, false));
        assert!(!ready(host, true));
        BUDGETS.lock().unwrap().remove(host);
    }

    #[test]
    fn any_completed_request_clears_a_transient_backoff() {
        struct Healthy;
        impl ProcessExecutor for Healthy {
            fn execute(
                &self,
                _: &CommandSpec,
                _: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                Ok(ProcessOutput {
                    success: true,
                    exit_code: Some(0),
                    signal: None,
                    stdout: br#"{"data":{"viewer":{"login":"octo"}}}"#.to_vec(),
                    stderr: Vec::new(),
                })
            }
        }
        let repository =
            GitHubRepoKey::new("polling-recover.invalid", None, "owner", "repo").unwrap();
        failed(&repository.host, &GitHubError::Inspection("offline".into()));
        assert!(!ready(&repository.host, false));
        // A surface other than the one that backed off completes a request.
        GitHubService::new("gh", Arc::new(Healthy))
            .graphql(
                &repository,
                "query{viewer{login}}",
                Vec::new(),
                &CancellationToken::new(),
            )
            .unwrap();
        assert!(ready(&repository.host, false));
    }

    #[test]
    fn applied_mutations_clear_transient_backoff_without_clearing_rate_limits() {
        struct Scripted(Mutex<VecDeque<ProcessOutput>>);
        impl ProcessExecutor for Scripted {
            fn execute(
                &self,
                _: &CommandSpec,
                _: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                Ok(self
                    .0
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("scripted mutation output"))
            }
        }
        let ok = |stdout: Vec<u8>| ProcessOutput {
            success: true,
            exit_code: Some(0),
            signal: None,
            stdout,
            stderr: Vec::new(),
        };
        let host = "polling-mutation-recover.invalid";
        let repository = GitHubRepoKey::new(host, None, "owner", "repo").unwrap();
        let key = PullRequestKey::new(repository.clone(), 7).unwrap();
        let reset = now() + 600;
        let executor = Arc::new(Scripted(Mutex::new(VecDeque::from([
            ok(br#"{"data":{"test":{"ok":true}}}"#.to_vec()),
            ok(br#"{"data":{"test":{"ok":true}}}"#.to_vec()),
            ok(format!(
                "HTTP/2.0 200 OK\r\nX-RateLimit-Remaining: 0\r\nX-RateLimit-Resource: graphql\r\nX-RateLimit-Reset: {reset}\r\n\r\n{{\"data\":{{\"test\":{{\"ok\":true}}}}}}"
            )
            .into_bytes()),
            ok(br#"{"id":42}"#.to_vec()),
            ok(br#"{"data":{"f0":{"clientMutationId":null}}}"#.to_vec()),
        ]))));
        let service = GitHubService::new("gh", executor);
        let cancellation = CancellationToken::new();
        with_scope("mutation-recover-account", || {
            // 1. A clean GraphQL mutation clears transient backoff.
            failed(host, &GitHubError::Inspection("offline".into()));
            assert!(!ready(host, false));
            assert!(matches!(
                service.mutate(
                    &repository,
                    "mutation{test}",
                    vec![],
                    "/test",
                    &cancellation
                ),
                Ok(ReviewMutationOutcome::Applied(_))
            ));
            assert!(ready(host, false));

            // 2. Clearing transient backoff preserves an unrelated core rate limit.
            with_resource("core", || {
                failed(
                    host,
                    &GitHubError::RateLimited {
                        limit: RateLimit::primary("core", reset),
                    },
                );
            });
            failed(host, &GitHubError::Inspection("offline".into()));
            assert!(!ready(host, false));
            assert!(rate_limit_for(host, "core").is_some());
            assert!(matches!(
                service.mutate(
                    &repository,
                    "mutation{test}",
                    vec![],
                    "/test",
                    &cancellation
                ),
                Ok(ReviewMutationOutcome::Applied(_))
            ));
            assert!(ready(host, false));
            assert!(rate_limit_for(host, "core").is_some());
            assert!(with_resource("core", || !ready(host, true)));
            BUDGETS.lock().unwrap().remove(&budget_key(host));

            // 3. A mutation whose response exhausts GraphQL quota keeps that limit.
            assert!(matches!(
                service.mutate(
                    &repository,
                    "mutation{test}",
                    vec![],
                    "/test",
                    &cancellation
                ),
                Ok(ReviewMutationOutcome::Applied(_))
            ));
            assert_eq!(rate_limit(host).map(|limit| limit.retry_at), Some(reset));
            assert!(!ready(host, true));

            // 4. A clean REST single-comment mutation clears transient backoff
            // while preserving the active GraphQL primary rate limit.
            failed(host, &GitHubError::Inspection("offline".into()));
            assert!(with_resource("core", || !ready(host, false)));
            assert!(matches!(
                service.post_single_review_comment(
                    &key,
                    &"a".repeat(40),
                    &AddReviewThreadRequest {
                        review_id: "unused".into(),
                        path: "file.rs".into(),
                        subject: ReviewThreadSubject::File,
                        body: "A comment".into(),
                    },
                    &cancellation,
                ),
                Ok(ReviewMutationOutcome::Applied(()))
            ));
            assert!(with_resource("core", || ready(host, false)));
            assert_eq!(rate_limit(host).map(|limit| limit.retry_at), Some(reset));
            assert!(!ready(host, true));
            BUDGETS.lock().unwrap().remove(&budget_key(host));

            // 5. A clean batched viewed mutation also clears transient backoff.
            failed(host, &GitHubError::Inspection("offline".into()));
            assert!(!ready(host, false));
            let results = service.viewed_batch(
                &repository,
                "PR_1",
                &["file.rs".into()],
                true,
                &cancellation,
            );
            assert!(matches!(
                results.as_slice(),
                [(_, Ok(ReviewMutationOutcome::Applied(())))]
            ));
            assert!(ready(host, false));
            BUDGETS.lock().unwrap().remove(&budget_key(host));
        });
    }

    /// What a pull request says of a rate limit isn't GitHub refusing a read:
    /// the error beside it is, and nobody else has to wait.
    #[test]
    fn a_title_beside_an_error_is_not_a_rate_limit() {
        struct Partial;
        impl ProcessExecutor for Partial {
            fn execute(
                &self,
                _: &CommandSpec,
                _: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                Ok(ProcessOutput {
                    success: false,
                    exit_code: Some(1),
                    signal: None,
                    stdout: b"HTTP/2.0 200 OK\r\nX-RateLimit-Remaining: 4000\r\n\r\n{\"data\":{\"repository\":{\"title\":\"Wait out a secondary rate limit\"}},\"errors\":[{\"type\":\"FORBIDDEN\",\"message\":\"Resource not accessible\"}]}".to_vec(),
                    stderr: b"gh: Resource not accessible\n".to_vec(),
                })
            }
        }
        let root = tempfile::tempdir().unwrap();
        let shared = root.path().join("github-status");
        TEST_SHARED.with(|root| *root.borrow_mut() = Some(shared.clone()));
        let credentials = "titled-limit-account";
        let host = "titled-limit.invalid";
        let repository = GitHubRepoKey::new(host, None, "owner", "repo").unwrap();
        with_scope(credentials, || {
            let error = GitHubService::new("gh", Arc::new(Partial))
                .graphql(
                    &repository,
                    "query{viewer{login}}",
                    Vec::new(),
                    &CancellationToken::new(),
                )
                .unwrap_err();
            assert!(matches!(error, GitHubError::Process(_)), "{error:?}");
            assert!(error.rate_limit().is_none());
            for resource in ["graphql", "core"] {
                assert!(rate_limit_for(host, resource).is_none());
                assert!(
                    crate::github_status::peek_cooldown(&shared, credentials, host, resource)
                        .is_none()
                );
            }
        });
        TEST_SHARED.with(|root| *root.borrow_mut() = None);
    }
}
