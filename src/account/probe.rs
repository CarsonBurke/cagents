//! Asking a provider's own CLI how an account stands.
//!
//! Ordinary usage goes through the provider's official client and its
//! protocol: Claude Code's stream-json control
//! requests and `claude auth status`, Codex's app server. Reset inventory,
//! consumption and dynamic plan metadata are the narrow exception: Claude
//! exposes no control route for resets or the profile's display name,
//! so `reset_transport` reads its subscription bearer in memory for its fixed
//! private endpoint. The provider CLI still owns login and credential refresh.
//!
//! A probe runs on the async runtime, never the interface thread. It is
//! bounded in time and in how much output it will read
//! ([`OUTPUT_LIMIT`]); the CLI's stderr is discarded; and nothing it was sent
//! or printed, nor its environment, is logged, because those carry the
//! account's identity. The child is started in its own process group and the
//! group is killed on the way out, so a probe leaves nothing running.

use std::{
    ffi::{OsStr, OsString},
    io,
    os::unix::ffi::OsStringExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::Instant,
};

use super::{
    Account, Identity, UsageSnapshot, UsageSource, UsageStatus,
    cache::{Cache, Catalog, CatalogObservation, Entry, ProbeLock},
    schedule::STALE_AFTER,
};
use crate::{agent::Provider, chat::Model};

mod acp;
#[cfg(feature = "host")]
pub use acp::{AntigravitySignInCheck, AntigravitySignInLaunch};
mod antigravity_usage;
pub mod conversations;
mod inputs;
pub mod login_path;
mod muse;
mod reset_consume;
#[cfg(test)]
mod reset_contract_tests;
mod reset_transport;
pub use reset_consume::consume;

/// The standard deadline for one provider read or a bounded account operation.
pub const TIMEOUT: Duration = Duration::from_secs(30);
/// Total time account routing can wait for provider evidence.
pub const ROUTING_TIMEOUT: Duration = Duration::from_secs(12);
/// How much of a CLI's stdout a probe reads before giving up on it.
pub const OUTPUT_LIMIT: u64 = 4 * 1024 * 1024;

/// A cached identity cannot override the provider explicitly rejecting its
/// credentials. Unsupported quota reporting can still confirm an identity.
pub fn confirms_login(identity: Option<&Identity>, status: UsageStatus) -> bool {
    status != UsageStatus::NeedsLogin
        && (identity.is_some()
            || matches!(
                status,
                UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited
            ))
}
/// How long the reader's shell is given to say what `PATH` it sets up.
const SHELL_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a CLI is given to exit after its input closes.
const EXIT_GRACE: Duration = Duration::from_secs(2);
/// How much longer than its usage a probe waits for the CLI's list of
/// models.
const MODELS_GRACE: Duration = Duration::from_secs(3);
/// How often `finish` looks for the CLI to have exited on its own.
const EXIT_POLL: Duration = Duration::from_millis(20);
/// Async Antigravity probes wait this long between unsuccessful lock attempts.
const ANTIGRAVITY_LOCK_RETRY: Duration = Duration::from_millis(100);

/// Variables that would make a probe behave unlike the user's own shell:
/// cagents' own launch handshake. A provider session's markers, such as
/// Claude Code's "running inside Claude Code", go too (see [`scrub`]).
const SCRUBBED_ENVIRONMENT: &[&str] = &[
    crate::instance::UI_LAUNCH_HANDSHAKE_ENV,
    crate::instance::UI_LAUNCH_RECOVERY_PROGRESS_ENV,
];

/// Removes [`SCRUBBED_ENVIRONMENT`], `extra` and every provider session
/// variable this process holds from `command`'s environment.
fn scrub(command: &mut Command, extra: &[&str]) {
    for variable in SCRUBBED_ENVIRONMENT.iter().chain(extra) {
        command.env_remove(variable);
    }
    for (name, _) in std::env::vars_os() {
        if name.to_str().is_some_and(crate::agent::is_session_variable) {
            command.env_remove(name);
        }
    }
}

/// What the reader's shell is asked to run: print its `PATH`, and nothing
/// else of its environment, after [`SHELL_PATH_MARKER`] and its length in
/// bytes, and before a NUL that ends it. One `printf` writes it all at once,
/// so nothing a startup file printed, or a job it left running prints, lands
/// in between.
///
/// The printing is left to `/bin/sh`, whose `printf` is the same whatever
/// the reader's shell; theirs only has to run it, and every shell reads
/// single quotes as literal. `LC_ALL=C` makes `${#PATH}` count bytes where
/// `/bin/sh` would otherwise count a UTF-8 locale's characters.
const SHELL_PATH_COMMAND: &str =
    r#"exec /bin/sh -c 'LC_ALL=C; printf "__cagents_path__%d:%s\0" "${#PATH}" "$PATH"'"#;
/// What the shell prints in front of its `PATH`.
const SHELL_PATH_MARKER: &[u8] = b"__cagents_path__";
/// The most a shell may print before its `PATH`: a startup file that prints
/// more is not waited out.
const MAX_SHELL_OUTPUT: usize = 1 << 20;

/// Variables the shell asked for its `PATH` goes without as well, so that a
/// startup file that wants a password or a key's passphrase cannot put a
/// prompt in front of the reader.
const SHELL_SCRUBBED_ENVIRONMENT: &[&str] = &[
    "SSH_ASKPASS",
    "SSH_ASKPASS_REQUIRE",
    "SUDO_ASKPASS",
    "GIT_ASKPASS",
    "DISPLAY",
    "WAYLAND_DISPLAY",
];

pub use super::observations::{Outcome, cli_name};
#[cfg(feature = "host")]
mod background;
#[cfg(feature = "host")]
pub use background::{BackgroundProbes, run_probe_launcher};

/// Probes `account`, sharing the answer with other windows through `cache`.
///
/// Unless `force`d, a complete reading another window cached within
/// [`STALE_AFTER`] is returned instead of probing again, as is one whose
/// inputs have not changed, for a provider that reports no usage figures
/// (see [`inputs`]). Explicit refreshes
/// wait for an in-flight reader within the provider's deadline and take a fresh reading:
/// a read that started before a reset cannot establish its resulting state.
pub async fn run(account: Account, cache: Option<Cache>, force: bool) -> Outcome {
    let second_home = second_home(&account, &|name| std::env::var(name).ok());
    if force {
        let timeout = probe_timeout(account.provider, Reuse::Never);
        run_forced(account, cache, second_home, timeout).await
    } else {
        run_reading(account, cache, Reuse::Reading, second_home, None).await
    }
}

/// Refreshes one account inside a caller's budget for several account reads.
#[cfg(feature = "host")]
pub async fn run_with_standard_deadline(account: Account, cache: Option<Cache>) -> Outcome {
    let second_home = second_home(&account, &|name| std::env::var(name).ok());
    run_forced(account, cache, second_home, TIMEOUT).await
}

/// Read stale routing evidence without overriding another reader or probing
/// again after it has published. Unlike a forced read, a peer's answer suffices.
pub async fn run_for_routing(account: Account, cache: Cache) -> Outcome {
    let deadline = Instant::now() + ROUTING_TIMEOUT;
    let second_home = second_home(&account, &|name| std::env::var(name).ok());
    let read = async {
        let _intent = tokio::task::spawn_blocking({
            let cache = cache.clone();
            let account = account.clone();
            move || {
                cache
                    .routing_intent(&account.cache_key()?, libc::LOCK_SH)
                    .ok()?
            }
        })
        .await
        .ok()
        .flatten();
        loop {
            let answer = run_reading(
                account.clone(),
                Some(cache.clone()),
                Reuse::Routing,
                second_home.clone(),
                Some(deadline),
            )
            .await;
            if !matches!(answer, Outcome::Busy) {
                return answer;
            }
            // A window, another routing request or an account operation owns
            // the same lock. Once released, reuse its answer if still current.
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };
    tokio::time::timeout_at(deadline, read)
        .await
        .unwrap_or_else(|_| Outcome::Failed("Account usage did not refresh in time".into()))
}

/// Asks who is signed in to `account`, for callers that use only the
/// identity: any answer another window cached within [`STALE_AFTER`] serves,
/// even one whose figures a running conversation advanced since the full
/// reading, because the login it names is current either way.
pub async fn login(account: Account, cache: Option<Cache>) -> Outcome {
    let second_home = second_home(&account, &|name| std::env::var(name).ok());
    run_reading(account, cache, Reuse::Login, second_home, None).await
}

/// Which cached answer a probe may return instead of running the CLI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reuse {
    /// None: the caller needs a reading taken now.
    Never,
    /// A complete reading, whose plan, credits and windows are as current as
    /// its figures. The caller treats the answer's time as the inventory's.
    Reading,
    /// Any recent answer, for a caller that uses only the identity.
    Login,
    /// A complete reading taken recently enough for a routing decision.
    Routing,
    /// Opportunistic routing evidence, with its own cadence and no cooldown.
    #[cfg(feature = "host")]
    Background,
}

fn probe_timeout(provider: Provider, reuse: Reuse) -> Duration {
    // Full Claude reads have two serial CLI stages. Identity comparisons
    // inside account lifecycle requests keep their standard deadline.
    if provider == Provider::Claude && reuse != Reuse::Login {
        2 * TIMEOUT
    } else {
        TIMEOUT
    }
}

async fn run_forced(
    account: Account,
    cache: Option<Cache>,
    second_home: Option<PathBuf>,
    timeout: Duration,
) -> Outcome {
    let deadline = Instant::now() + timeout;
    let reading = async {
        loop {
            let outcome = run_reading(
                account.clone(),
                cache.clone(),
                Reuse::Never,
                second_home.clone(),
                Some(deadline),
            )
            .await;
            if !matches!(outcome, Outcome::Busy) {
                return outcome;
            }
            // Only retry read admission. A consume is never part of this loop.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout_at(deadline, reading)
        .await
        .unwrap_or_else(|_| {
            Outcome::Failed(format!(
                "{} could not provide fresh usage within {} seconds",
                cli_name(account.provider),
                timeout.as_secs()
            ))
        })
}

/// [`run`], with `second_home` the home whose record of `account`'s login
/// to compare the one the CLI reports with (see [`second_home`]).
async fn run_reading(
    account: Account,
    cache: Option<Cache>,
    reuse: Reuse,
    second_home: Option<PathBuf>,
    force_deadline: Option<Instant>,
) -> Outcome {
    #[cfg(feature = "host")]
    let background = reuse == Reuse::Background;
    #[cfg(not(feature = "host"))]
    let background = false;
    let search_path = search_path().await;
    let now = now_ms();
    let setup = {
        let account = account.clone();
        let cache = cache.clone();
        let search_path = search_path.clone();
        tokio::task::spawn_blocking(move || {
            prepare(&account, cache.as_ref(), reuse, now, search_path.as_deref())
        })
        .await
    };
    let (program, key, mut lock, fingerprint) = match setup {
        Ok(Prepared::Done(outcome)) => return outcome,
        Ok(Prepared::Probe {
            program,
            key,
            lock,
            fingerprint,
        }) => (program, key, lock, fingerprint),
        Err(_) => return Outcome::Failed("The probe could not be prepared".into()),
    };
    let timeout = probe_timeout(account.provider, reuse);
    let probe_deadline = Instant::now() + timeout;
    let result_deadline = force_deadline.map_or(probe_deadline, |limit| limit.min(probe_deadline));
    let probed = tokio::time::timeout_at(
        probe_deadline,
        probe_cli(
            &account,
            &program,
            search_path.as_deref(),
            cache.as_ref().zip(key.as_deref()),
            result_deadline,
            reuse == Reuse::Routing || background,
        ),
    )
    .await;
    let mut result = match probed {
        Ok(result) => result,
        Err(_) => {
            return Outcome::Failed(format!(
                "{} did not answer within {} seconds",
                cli_name(account.provider),
                timeout.as_secs()
            ));
        }
    };
    let antigravity = result
        .as_mut()
        .ok()
        .and_then(|probed| probed.antigravity.take());
    let mut outcome = completed_probe(result);
    if let (
        Outcome::Answered {
            identity: Some(identity),
            ..
        },
        Some(cache),
        Some(key),
        Some(home),
    ) = (&mut outcome, cache.clone(), key.clone(), second_home)
    {
        let other = second_login(&account, &program, search_path.as_deref(), &home).await;
        let reported = identity.clone();
        identity.disputed_by =
            tokio::task::spawn_blocking(move || dispute(other, &cache, &key, &reported, now_ms()))
                .await
                .ok()
                .flatten();
    }
    #[cfg(feature = "host")]
    if background
        && let Outcome::Answered {
            identity, snapshot, ..
        } = &outcome
        && !background::publishable(
            account.provider,
            identity.as_ref(),
            snapshot,
            antigravity.as_ref(),
        )
    {
        return Outcome::Failed("The background probe did not obtain usage".into());
    }
    // Failed inventory is unknown, not zero. Retain disabled prior rows.
    if let Outcome::Answered {
        identity, snapshot, ..
    } = &mut outcome
        && snapshot.detail.as_deref() == Some("Reset availability could not be refreshed")
        && let Some(previous) = cache.as_ref().and_then(|cache| {
            key.as_ref()
                .and_then(|key| cache.load(now_ms()).remove(key))
        })
        && super::resets::may_act_for(identity.as_ref(), previous.identity.as_ref())
    {
        snapshot.resets = previous.snapshot.resets;
        for reset in &mut snapshot.resets {
            reset.usable = false;
            reset.unused_limit_hold = None;
            reset.restriction = None;
            reset.claude_usage = None;
        }
    }
    // Scheduled checks keep previous quota through transient failures. An
    // explicit refresh or sign-in check reports its own answer instead.
    let retryable_quota_error = antigravity
        .as_ref()
        .and_then(|agy| agy.quota_error)
        .filter(|error| matches!(reuse, Reuse::Reading | Reuse::Routing) && error.retryable());
    if let (
        Outcome::Answered {
            identity,
            snapshot,
            catalog,
        },
        Some(cache),
        Some(key),
    ) = (&outcome, cache, key)
    {
        let entry = Entry {
            identity: identity.clone(),
            snapshot: UsageSnapshot::clone(snapshot),
            inventory_observed_at: Some(snapshot.observed_at),
        };
        let catalog = catalog.clone();
        if background {
            // Provider work has stopped. Cache publication orders writes by
            // observation time and must not delay an urgent reader on disk I/O.
            drop(lock.take());
        }
        // Publish off the runtime thread, then release admission before the
        // caller receives Answered. Returning earlier lets an immediate
        // post-consume refresh collide with this probe's unfinished write.
        // A cache write failure still leaves the observed answer usable.
        let published = tokio::task::spawn_blocking(move || {
            let retained_error = retryable_quota_error.filter(|_| {
                cache.retain_antigravity_quota(
                    &key,
                    entry.snapshot.observed_at,
                    entry.snapshot.plan_display_name.clone(),
                    catalog.clone(),
                )
            });
            if retained_error.is_none() {
                let quota = antigravity
                    .filter(|agy| agy.quota_complete)
                    .and_then(|agy| {
                        Some(super::cache::CompleteAntigravityQuota {
                            observed_at: entry.snapshot.observed_at,
                            sign_in: agy.sign_in?,
                            models: agy
                                .catalog
                                .as_ref()
                                .map(super::cache::model_levels)
                                .unwrap_or_default(),
                        })
                    });
                cache.store_probe(&key, entry, fingerprint, &account, catalog, quota);
                if reuse == Reuse::Routing
                    && let Some(lock) = &lock
                    && let Err(error) = lock.routing_answered(now_ms())
                {
                    tracing::debug!(%error, "could not update routing probe cooldown");
                }
            }
            drop(lock);
            retained_error
        })
        .await;
        if let Ok(Some(error)) = published {
            return Outcome::Failed(error.detail().into());
        }
    }
    outcome
}

enum Prepared {
    Done(Outcome),
    Probe {
        program: PathBuf,
        key: Option<String>,
        lock: Option<ProbeLock>,
        /// What the answer depends on, taken before the probe starts, so a
        /// change during it makes the next one ask again.
        fingerprint: Option<String>,
    },
}

fn prepare(
    account: &Account,
    cache: Option<&Cache>,
    reuse: Reuse,
    now: u64,
    search_path: Option<&OsStr>,
) -> Prepared {
    let unavailable = |detail: String| {
        Prepared::Done(answered(
            None,
            UsageSnapshot::state(UsageStatus::Unavailable, detail, now),
        ))
    };
    // An account whose home was never created was never set up. It is not a
    // login to prompt for - most people have one of the two CLIs, not both -
    // so it reports nothing rather than a "Sign in" chip.
    let set_up = account.resolved_home().is_some_and(|home| home.is_dir());
    if !set_up && !account.provider.speaks_acp() {
        return unavailable(format!(
            "{} has not been set up",
            cli_name(account.provider)
        ));
    }
    let Some(program) = find_executable(account.provider.executable(), search_path) else {
        return unavailable(format!("{} is not installed", cli_name(account.provider)));
    };
    let key = account.cache_key();
    // An ACP agent writes that home the first time it runs, so one
    // installed without it has never been signed in, which is what the
    // reader needs to do; there is nothing to start it for. A refresh the
    // reader asked for, or the check after a sign-in, asks the agent all
    // the same, in case it signed in without writing there; once the agent
    // has answered, its answer is what stands.
    if !set_up
        && reuse != Reuse::Never
        && !cache
            .zip(key.as_ref())
            .is_some_and(|(cache, key)| cache.load(now).contains_key(key))
    {
        return Prepared::Done(answered(
            None,
            UsageSnapshot::state(
                UsageStatus::NeedsLogin,
                format!("Not signed in to {}", cli_name(account.provider)),
                now,
            ),
        ));
    }
    let Some(cache) = cache else {
        return Prepared::Probe {
            program,
            key,
            lock: None,
            fingerprint: None,
        };
    };
    #[cfg(feature = "host")]
    if reuse == Reuse::Background {
        return background::prepare(account, cache, program, key, now);
    }
    let lock = match cache.try_account_probe_lock(account, key.as_deref()) {
        Ok(Some(lock)) => Some(lock),
        Ok(None) => return Prepared::Done(Outcome::Busy),
        Err(error) if reuse == Reuse::Routing => {
            return Prepared::Done(Outcome::Failed(format!(
                "Could not reserve the account usage probe: {error}"
            )));
        }
        // Without a lock directory the probe still runs; it only loses the
        // guarantee that another window is not running the same one.
        Err(_) => None,
    };
    // A routing reply still goes through the ordinary inventory owner.
    // Reuse a complete reading if the routing freshness test accepts it.
    if reuse != Reuse::Never
        && let Some(entry) = key.as_ref().and_then(|key| cache.load(now).remove(key))
        && match reuse {
            Reuse::Routing => {
                entry.inventory_observed_at == Some(entry.snapshot.observed_at)
                    && super::routing::fresh(&entry.snapshot, now)
                    // An unidentified allowance cannot authorize a shared
                    // routing decision. Read the account directly instead.
                    && (!matches!(
                        entry.snapshot.status,
                        UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited
                    ) || super::resets::may_act_for(entry.identity.as_ref(), entry.identity.as_ref()))
            }
            _ => {
                (reuse == Reuse::Login
                    || entry.inventory_observed_at == Some(entry.snapshot.observed_at))
                    && now.saturating_sub(entry.snapshot.observed_at) < STALE_AFTER
            }
        }
    {
        let mut snapshot = entry.snapshot;
        snapshot.source = UsageSource::Cache;
        return Prepared::Done(answered(entry.identity, snapshot));
    }
    if reuse == Reuse::Routing {
        match lock
            .as_ref()
            .expect("routing requires the probe lock")
            .admit_routing_read(now)
        {
            Ok(true) => {}
            Ok(false) => {
                return Prepared::Done(Outcome::Failed(
                    "Usage was checked recently. Wait before trying again.".into(),
                ));
            }
            Err(error) => {
                return Prepared::Done(Outcome::Failed(format!(
                    "Could not reserve the account usage probe: {error}"
                )));
            }
        }
    }
    let fingerprint = inputs::fingerprint(account, &program, &|name| std::env::var(name).ok());
    if matches!(reuse, Reuse::Reading | Reuse::Login)
        && let (Some(key), Some(fingerprint)) = (&key, &fingerprint)
        && let Some(entry) = cache.unchanged(key, fingerprint, now, inputs::UNCHANGED_FOR)
        && inputs::vouches_for(entry.snapshot.status)
    {
        // Nothing the answer depends on has changed, which is as good as
        // asking again now, without starting the CLI.
        let mut snapshot = entry.snapshot;
        snapshot.source = UsageSource::Cache;
        snapshot.observed_at = now;
        return Prepared::Done(answered(entry.identity, snapshot));
    }
    Prepared::Probe {
        program,
        key,
        lock,
        fingerprint,
    }
}

fn answered(identity: Option<Identity>, snapshot: UsageSnapshot) -> Outcome {
    Outcome::Answered {
        identity,
        snapshot: Box::new(snapshot),
        catalog: None,
    }
}

/// What a CLI said about its account, and the models it listed meanwhile.
struct Probed {
    identity: Option<Identity>,
    snapshot: UsageSnapshot,
    /// Raw plan observations used only to merge verified profile metadata.
    plan_metadata: super::claude::PlanMetadata,
    /// A model response has its own observation, independent of quota.
    catalog: Option<CatalogObservation>,
    antigravity: Option<AntigravityProbe>,
}

struct AntigravityProbe {
    quota_error: Option<antigravity_usage::ReadError>,
    quota_complete: bool,
    catalog: Option<CatalogObservation>,
    sign_in: Option<super::cache::AntigravitySignIn>,
}

impl Probed {
    fn state(
        status: UsageStatus,
        detail: &str,
        observed_at: u64,
        catalog: Option<CatalogObservation>,
    ) -> Self {
        Self {
            identity: None,
            snapshot: UsageSnapshot::state(status, detail, observed_at),
            plan_metadata: Default::default(),
            catalog,
            antigravity: None,
        }
    }

    fn into_outcome(self) -> Outcome {
        Outcome::Answered {
            identity: self.identity,
            snapshot: Box::new(self.snapshot),
            catalog: self.catalog,
        }
    }
}

/// Share the production success/failure mapping with collector regressions.
/// Only Answered reaches the cache-publication branch in `run`.
fn completed_probe(result: Result<Probed, String>) -> Outcome {
    match result {
        Ok(probed) => probed.into_outcome(),
        Err(message) => Outcome::Failed(message),
    }
}

/// The local observation of one matched answer, before unrelated awaits.
/// This is neither request-start nor the provider's internal sampling time.
struct Observed<T> {
    value: T,
    observed_at: u64,
}

fn observed_catalog(models: Vec<Model>, observed_at: u64) -> Option<CatalogObservation> {
    (!models.is_empty()).then(|| {
        Catalog {
            models,
            observed_at,
            default_model: None,
            reasoning_defaults: Default::default(),
        }
        .into()
    })
}

// Keep the original result, including its observations, through actual cleanup.
async fn after_close<T>(result: T, close: impl std::future::Future<Output = ()>) -> T {
    close.await;
    result
}

fn now_ms() -> u64 {
    crate::chat::now_ms().unwrap_or_default()
}

async fn probe_cli(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
    cache: Option<(&Cache, &str)>,
    deadline: Instant,
    refresh_login: bool,
) -> Result<Probed, String> {
    match account.provider {
        Provider::Claude => probe_claude_with_path(account, program, search_path, cache).await,
        Provider::Codex => {
            probe_codex_with_path(account, program, search_path, refresh_login).await
        }
        Provider::Omp => Err("Omp does not report account usage".into()),
        Provider::Antigravity => {
            acp::probe_antigravity(account, program, search_path, deadline).await
        }
        Provider::Muse => muse::probe_muse(account, program, search_path).await,
    }
}

/// The `PATH` the reader's shell sets up, once asked: `Some(None)` when it
/// could not say.
static SHELL_PATH: tokio::sync::OnceCell<Option<OsString>> = tokio::sync::OnceCell::const_new();

/// Supplies the discovered path in an isolated test process.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn set_fixture_search_path(path: OsString) {
    SHELL_PATH
        .set(Some(path))
        .expect("unused fixture path cache");
}

/// Refreshes share one read when they overlap. Every reader receives an owned
/// path, so a later installation cannot invalidate a command already prepared.
struct ShellPathRefresh {
    serial: tokio::sync::Mutex<()>,
    state: std::sync::Mutex<(u64, Option<OsString>)>,
}

impl ShellPathRefresh {
    const fn new() -> Self {
        Self {
            serial: tokio::sync::Mutex::const_new(()),
            state: std::sync::Mutex::new((0, None)),
        }
    }

    fn path(&self) -> Option<OsString> {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .1
            .clone()
    }

    async fn refresh<F, R>(&self, read: F) -> Option<OsString>
    where
        F: FnOnce() -> R,
        R: std::future::Future<Output = Option<OsString>>,
    {
        let observed = self
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .0;
        let _serial = self.serial.lock().await;
        {
            let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if state.0 != observed {
                return state.1.clone();
            }
        }
        let path = read().await;
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        // A failed shell read preserves the last usable path, but still settles
        // this cohort of waiters rather than repeating the failed startup.
        if path.is_some() {
            state.1 = path;
        }
        state.0 = state.0.wrapping_add(1);
        state.1.clone()
    }
}

static REFRESHED_SHELL_PATH: ShellPathRefresh = ShellPathRefresh::new();

/// The directories a provider's CLI is looked for in: the ones a terminal
/// would search.
///
/// A terminal runs the reader's shell interactively, and its startup files
/// are where installers put `~/.local/bin` or a Node version manager's `bin`.
/// The interface may have been started from a desktop launcher with a much
/// shorter `PATH`, and a CLI the reader runs in every terminal would then
/// read as not installed. The first request initializes the shell path;
/// explicit Accounts discovery can refresh it after installation. Where the
/// shell cannot say, this process's own `PATH` stands in.
pub async fn search_path() -> Option<OsString> {
    SHELL_PATH.get_or_init(read_search_path).await;
    current_search_path()
}

/// What [`search_path`] would answer now, without waiting for the shell:
/// this process's own `PATH` until the shell has been asked.
pub fn current_search_path() -> Option<OsString> {
    shell_search_path().or_else(|| std::env::var_os("PATH"))
}

/// Whether the shell has been asked for its `PATH`, so that
/// [`current_search_path`] is [`search_path`]'s final answer.
pub fn shell_asked() -> bool {
    SHELL_PATH.initialized()
}

/// The shell's `PATH`, if [`search_path`] has already read one. A CLI found on
/// it runs with it, as it would in a terminal: a Node CLI's
/// `#!/usr/bin/env node` looks for Node there.
pub fn shell_search_path() -> Option<OsString> {
    REFRESHED_SHELL_PATH
        .path()
        .or_else(|| SHELL_PATH.get().cloned().flatten())
}

/// Re-read shell startup for setup discovery and fresh native launches.
/// Concurrent requests share one result and failures keep the last usable path.
pub async fn refresh_search_path() -> Option<OsString> {
    REFRESHED_SHELL_PATH
        .refresh(|| async {
            if !shell_asked() {
                search_path().await;
                SHELL_PATH.get().cloned().flatten()
            } else {
                read_search_path().await
            }
        })
        .await;
    current_search_path()
}

async fn read_search_path() -> Option<OsString> {
    #[cfg(target_os = "linux")]
    return read_linux_search_path(
        login_path::launcher_path(),
        std::env::var_os("XDG_CONFIG_HOME"),
    )
    .await;
    #[cfg(not(target_os = "linux"))]
    {
        let shell = crate::model::login_shell().ok()?;
        shell_path(Path::new(&shell), SHELL_TIMEOUT).await
    }
}

#[cfg(target_os = "linux")]
async fn read_linux_search_path(
    inherited: Option<OsString>,
    config_home: Option<OsString>,
) -> Option<OsString> {
    tokio::task::spawn_blocking(move || {
        login_path::discovery_path(inherited.as_deref(), config_home.as_deref())
    })
    .await
    .ok()
    .flatten()
}

/// Use the local client's launcher PATH and XDG profile as Accounts does.
/// Remote windows and daemon-owned launches supply no caller environment.
/// Preserve the daemon cache for its own profile only.
#[cfg(all(feature = "host", target_os = "linux"))]
pub async fn launch_shell_search_path(
    caller: Option<&std::collections::BTreeMap<String, String>>,
    refresh: bool,
) -> Option<OsString> {
    let daemon_path = login_path::launcher_path();
    let daemon_config = std::env::var_os("XDG_CONFIG_HOME");
    if let Some(caller) = caller {
        let caller_path = caller.get("PATH").map(OsStr::new);
        let caller_config = caller.get("XDG_CONFIG_HOME").map(OsStr::new);
        let path = caller_path.or(daemon_path.as_deref());
        // A launcher snapshot can select the shell's default XDG profile by
        // leaving the variable unset. A request supplying only credentials
        // does not carry a launcher snapshot.
        let config = if caller_path.is_some() || caller_config.is_some() {
            caller_config
        } else {
            daemon_config.as_deref()
        };
        if path != daemon_path.as_deref() || config != daemon_config.as_deref() {
            return read_linux_search_path(path.map(OsStr::to_owned), config.map(OsStr::to_owned))
                .await;
        }
    }
    if refresh {
        refresh_search_path().await;
    } else {
        search_path().await;
    }
    shell_search_path()
}

/// The `PATH` `shell` sets up when started interactively, as a terminal
/// starts it, or `None` if it does not say within `timeout`.
///
/// Interactive startup includes the files that add provider executables.
/// On macOS, Terminal starts an interactive login shell by default. Its
/// login startup also adds system directories that a provider's launcher
/// may need, such as the Homebrew directory containing Node for Codex.
///
/// It runs with no terminal and its output discarded but for the `PATH` it
/// prints, in its own process group, which goes with it. Nothing it starts
/// can ask the reader for anything: no terminal, no input, no display, no
/// askpass.
#[cfg(not(target_os = "linux"))]
async fn shell_path(shell: &Path, timeout: Duration) -> Option<OsString> {
    // Some shells (including tcsh) do not accept a combined login and
    // command invocation. Fall back within the original probe budget.
    let modes: &[&str] = if cfg!(target_os = "macos") {
        &["-il", "-i"]
    } else {
        &["-i"]
    };
    let deadline = tokio::time::Instant::now() + timeout;
    for &mode in modes {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        if let Some(path) = shell_path_in_mode(shell, mode, remaining).await {
            return Some(path);
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
async fn shell_path_in_mode(shell: &Path, mode: &str, timeout: Duration) -> Option<OsString> {
    let mut command = Command::new(shell);
    command.args([mode, "-c", SHELL_PATH_COMMAND]);
    scrub(&mut command, SHELL_SCRUBBED_ENVIRONMENT);
    if let Some(home) = std::env::var_os("HOME") {
        command.current_dir(home);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .process_group(0);
    let mut group = Group::spawn(command).await.ok()?;
    let mut stdout = group.stdout().ok()?;
    // A job a startup file left running may hold the pipe open long after
    // the value, so the read stops at the value rather than at the end of
    // the output.
    let read = tokio::time::timeout(timeout, async {
        let mut output = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            match stdout.read(&mut chunk).await {
                Ok(0) | Err(_) => return None,
                Ok(read) => output.extend_from_slice(&chunk[..read]),
            }
            if let Some(path) = path_from_output(&output) {
                return Some(path);
            }
            if output.len() > MAX_SHELL_OUTPUT {
                return None;
            }
        }
    })
    .await;
    drop(stdout);
    // A shell that has not answered in time is not given a grace to exit.
    if read.is_err() {
        group.kill();
    }
    group.finish().await;
    read.ok()?
}

/// The `PATH` in what the shell printed, after whatever a startup file
/// printed first: the first marker followed by a length, a colon, a value of
/// that many bytes and a NUL. The length is what tells the value apart from
/// startup output that happens to hold the marker or a NUL, and from a
/// `PATH` that holds the marker itself.
fn path_from_output(output: &[u8]) -> Option<OsString> {
    let mut from = 0;
    while let Some(found) = output[from..]
        .windows(SHELL_PATH_MARKER.len())
        .position(|window| window == SHELL_PATH_MARKER)
    {
        from += found + SHELL_PATH_MARKER.len();
        if let Some(value) = length_prefixed(&output[from..]) {
            return (!value.is_empty()).then(|| OsString::from_vec(value.to_vec()));
        }
    }
    None
}

/// The value at the start of `text`, written as its length in decimal, a
/// colon, the value and a NUL, if `text` holds all of it.
fn length_prefixed(text: &[u8]) -> Option<&[u8]> {
    let colon = text.iter().position(|byte| *byte == b':')?;
    let digits = &text[..colon];
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let length: usize = std::str::from_utf8(digits).ok()?.parse().ok()?;
    let value = &text[colon + 1..];
    (value.get(length) == Some(&0)).then(|| &value[..length])
}

/// The first executable named `name` on `search_path`.
///
/// Only absolute entries are searched: a relative entry would resolve
/// against whatever directory the interface happens to run in.
pub fn find_executable(name: &str, search_path: Option<&OsStr>) -> Option<PathBuf> {
    std::env::split_paths(search_path?)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(name))
        .find(|candidate| is_executable(candidate))
}

/// CLI availability from the search path on the machine that will launch it.
pub fn provider_installations(
    search_path: Option<&OsStr>,
) -> std::collections::BTreeMap<Provider, bool> {
    Provider::ALL
        .into_iter()
        .map(|provider| {
            (
                provider,
                provider
                    .programs()
                    .any(|program| find_executable(program, search_path).is_some()),
            )
        })
        .collect()
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
fn command(account: &Account, program: &Path) -> Command {
    command_with_path(account, program, current_search_path().as_deref())
}

fn command_with_path(account: &Account, program: &Path, search_path: Option<&OsStr>) -> Command {
    let mut command = Command::new(program);
    scrub(&mut command, &[]);
    match account.probe_environment() {
        Some((variable, home)) => {
            command.env(variable, home);
        }
        // The system account is the home the CLI resolves on its own, which
        // an account cagents selected for this process is not.
        None if account.is_system() => {
            for variable in super::inherited_selections(&|name| std::env::var(name).ok()) {
                command.env_remove(variable);
            }
        }
        None => {}
    }
    if let Some(path) = search_path {
        command.env("PATH", path);
    }
    for variable in account.credential_overrides() {
        command.env_remove(variable);
    }
    // The probe reads the sign-in from where the account's agents keep it.
    for (name, value) in super::credential_storage(account.provider) {
        command.env(name, value);
    }
    if let Some(home) = std::env::var_os("HOME") {
        command.current_dir(home);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .process_group(0);
    command
}

/// Check the installed CLI before linking an existing Antigravity home.
pub async fn require_installed_antigravity_account_home() -> Result<(), String> {
    let search_path = search_path().await;
    let search_path = search_path.as_deref();
    let program = find_executable(Provider::Antigravity.executable(), search_path)
        .ok_or_else(|| "Install the Antigravity CLI (agy) 1.5.22 or later and retry.".to_owned())?;
    require_antigravity_account_home(&program, search_path).await
}

/// Check the CLI before using a separate account home. Old versions can use
/// the system keyring, which cannot attest this account home.
pub async fn require_antigravity_account_home(
    program: &Path,
    search_path: Option<&OsStr>,
) -> Result<(), String> {
    use crate::agent::antigravity::{ACCOUNT_HOME_UNSUPPORTED, supports_account_home};
    let mut command = command_with_path(
        &Account::system(Provider::Antigravity),
        program,
        search_path,
    );
    command
        .arg("--version")
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        let mut group = Group::spawn(command).await?;
        let mut output = Vec::new();
        group
            .stdout()?
            .take(4096)
            .read_to_end(&mut output)
            .await
            .map_err(|_| ACCOUNT_HOME_UNSUPPORTED.to_owned())?;
        group.finish().await;
        Ok::<_, String>(output)
    })
    .await
    .map_err(|_| ACCOUNT_HOME_UNSUPPORTED.to_owned())??;
    let text = std::str::from_utf8(&result).unwrap_or_default();
    if text.split_ascii_whitespace().any(supports_account_home) {
        Ok(())
    } else {
        Err(ACCOUNT_HOME_UNSUPPORTED.into())
    }
}

fn antigravity_command(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
) -> Result<Command, String> {
    let mut command = command_with_path(account, program, search_path);
    if let Some(home) = account.launch_home() {
        let home = home
            .to_str()
            .filter(|home| Path::new(home).is_absolute() && !home.contains('\0'))
            .ok_or("Antigravity needs an absolute account home")?;
        command.args([crate::agent::antigravity::HOME_OPTION, home]);
    }
    Ok(command)
}

/// Runs the entry point that a new launch uses, or a staged binary awaiting
/// installation. Merely asking for the version should never trigger an update.
#[cfg(feature = "host")]
pub async fn provider_version(
    provider: Provider,
    program: &Path,
    search_path: Option<&OsStr>,
) -> Result<String, String> {
    provider_version_inner(provider, program, search_path, None).await
}

#[cfg(feature = "host")]
pub async fn managed_provider_version(
    install: &super::provider_install::managed::Install,
    program: &Path,
    search_path: Option<&OsStr>,
) -> Result<String, String> {
    let cache = (install.method.provider() == Provider::Omp).then(|| {
        if let Ok(version) = install.selected_version(program) {
            install.root.join("native-cache").join(version.to_string())
        } else {
            program.parent().unwrap().join("native-cache")
        }
    });
    provider_version_inner(
        install.method.provider(),
        program,
        search_path,
        cache.as_deref(),
    )
    .await
}

#[cfg(feature = "host")]
async fn provider_version_inner(
    provider: Provider,
    program: &Path,
    search_path: Option<&OsStr>,
    natives: Option<&Path>,
) -> Result<String, String> {
    let mut command = command_with_path(&Account::system(provider), program, search_path);
    command.arg("--version");
    if let Some(natives) = natives {
        command.env("PI_NATIVES_DIR", natives);
    }
    match provider {
        Provider::Claude => {
            command.env("DISABLE_UPDATES", "1");
        }
        Provider::Muse => {
            command
                .env_remove("MUSE_LAUNCHER_INSTALL")
                .env("MUSE_NO_AUTO_UPDATE", "1")
                .env("MUSE_LOGIN", "0");
        }
        Provider::Omp | Provider::Codex | Provider::Antigravity => {}
    }
    let (status, output) = run_provider_command(command, Duration::from_secs(5)).await?;
    if !status.success() {
        return Err(format!("--version exited with {status}"));
    }
    std::str::from_utf8(&output)
        .ok()
        .and_then(|output| {
            output.split_ascii_whitespace().find_map(|word| {
                let word = if provider == Provider::Omp {
                    word.strip_prefix("omp/").unwrap_or(word)
                } else {
                    word
                };
                version_number(word)
            })
        })
        .map(str::to_owned)
        .ok_or_else(|| "--version did not print a version number".to_owned())
}

#[cfg(feature = "host")]
fn version_number(word: &str) -> Option<&str> {
    let version = word.strip_prefix('v').unwrap_or(word);
    (version.len() <= 128 && semver::Version::parse(version).is_ok()).then_some(version)
}

/// Runs one maintenance command at low priority with a bounded output buffer.
/// Its process group is killed and reaped before an updater can roll back.
#[cfg(feature = "host")]
pub async fn run_provider_command(
    command: Command,
    timeout: Duration,
) -> Result<(std::process::ExitStatus, Vec<u8>), String> {
    let mut captured = Vec::new();
    let status =
        run_provider_command_with_output(command, timeout, &mut captured, 32 * 1024, false, None)
            .await?;
    Ok((status, captured))
}

/// Streams a maintenance download into a private staging directory. An
/// oversized reply stops the command before the extra bytes reach disk.
#[cfg(feature = "host")]
pub async fn run_provider_download(
    command: Command,
    timeout: Duration,
    path: &Path,
    max_bytes: u64,
) -> Result<std::process::ExitStatus, String> {
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|error| error.to_string())?;
    run_provider_command_with_output(command, timeout, &mut file, max_bytes, true, None).await
}

#[cfg(feature = "host")]
async fn run_provider_command_with_output(
    mut command: Command,
    timeout: Duration,
    output: &mut (impl tokio::io::AsyncWrite + Unpin),
    mut remaining: u64,
    reject_overflow: bool,
    signing_out: Option<(Provider, uuid::Uuid)>,
) -> Result<std::process::ExitStatus, String> {
    scrub(&mut command, SHELL_SCRUBBED_ENVIRONMENT);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .process_group(0);
    // SAFETY: these calls use only scalar values in the new child, before exec.
    unsafe {
        command.pre_exec(|| {
            libc::nice(10);
            #[cfg(target_os = "linux")]
            libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13); // current process, idle class
            Ok(())
        });
    }

    let admission = signing_out.map_or(AccountAdmission::Launch, AccountAdmission::SignOut);
    let kind = signing_out.map(|_| super::login_activity::ProcessKind::SignOut);
    let mut group = Group::spawn_inner(command, false, false, admission, kind).await?;
    let read = tokio::time::timeout(timeout, async {
        let mut stdout = group
            .child
            .stdout
            .take()
            .ok_or("The CLI's output could not be read")?;
        let mut buffer = [0; 8192];
        loop {
            let count = stdout
                .read(&mut buffer)
                .await
                .map_err(|error| error.to_string())?;
            if count == 0 {
                break;
            }
            if reject_overflow && count as u64 > remaining {
                return Err("The download exceeded its size limit".into());
            }
            let capture = remaining.min(count as u64) as usize;
            if capture != 0 {
                output
                    .write_all(&buffer[..capture])
                    .await
                    .map_err(|error| error.to_string())?;
                remaining -= capture as u64;
            }
        }
        output.flush().await.map_err(|error| error.to_string())?;
        while !group.leader_exited() {
            tokio::time::sleep(EXIT_POLL).await;
        }
        Ok::<_, String>(())
    })
    .await;
    group.kill();
    let status = group.wait().await.map_err(|error| error.to_string())?;
    read.map_err(|_| {
        format!(
            "The CLI did not finish within {} seconds",
            timeout.as_secs()
        )
    })??;
    Ok(status)
}

/// A spawned CLI and the process group it leads, which goes with it: when
/// the probe finishes, and when it is abandoned by its timeout, so nothing
/// the CLI started outlives the probe.
struct Group {
    child: Child,
    /// The group's id - the child's pid - until the group has been killed.
    id: Option<i32>,
    temp_dir: Option<crate::daemon::codex_temp::PrivateDir>,
    activity: Option<super::login_activity::Activity>,
    #[cfg(feature = "host")]
    background: Option<background::Processes>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AccountAdmission {
    Launch,
    #[cfg(feature = "host")]
    SignOut((Provider, uuid::Uuid)),
    /// Only used under the enclosing Antigravity probe deadline.
    Probe,
}

impl Group {
    /// Starts `command`. An executable that is still open for writing -
    /// just installed or updated, or inherited for an instant by a process
    /// another thread is forking - is busy rather than missing, so it is
    /// tried again a few times before the start counts as failed.
    async fn spawn(command: Command) -> Result<Self, String> {
        Self::spawn_inner(command, false, false, AccountAdmission::Launch, None).await
    }

    async fn spawn_inner(
        mut command: Command,
        codex_temp: bool,
        piped_stdin: bool,
        admission: AccountAdmission,
        kind: Option<super::login_activity::ProcessKind>,
    ) -> Result<Self, String> {
        use crate::daemon::codex_temp::{PrivateDir, TEMP_ENV_KEYS};

        #[cfg(feature = "host")]
        let background = background::current();
        if piped_stdin {
            command.stdin(Stdio::piped());
        }
        let mut delay = Duration::from_millis(10);
        loop {
            #[cfg(feature = "host")]
            let background = background.clone();
            let (returned, spawned) = tokio::task::spawn_blocking(move || {
                // The blocking attempt can outlive its caller. Create the
                // directory here so the spawned group's owner always has it.
                let authorized = match admission {
                    AccountAdmission::Launch => {
                        super::registry::authorize_command(command.as_std())
                    }
                    #[cfg(feature = "host")]
                    AccountAdmission::SignOut(account) => {
                        super::registry::authorize_sign_out_command(command.as_std(), account)
                    }
                    AccountAdmission::Probe => {
                        super::registry::try_authorize_command(command.as_std())
                    }
                };
                let account_lease = match authorized {
                    Ok(lease) => lease,
                    Err(error) => {
                        let error = error.into_io();
                        if admission == AccountAdmission::Probe
                            && error.kind() == io::ErrorKind::WouldBlock
                        {
                            return Ok((command, None));
                        }
                        return Err(error.to_string());
                    }
                };
                let mut temp_dir = if codex_temp {
                    let inherited = command
                        .as_std()
                        .get_envs()
                        .find_map(|(key, value)| (key == "TMPDIR").then_some(value));
                    let ambient = std::env::var_os("TMPDIR");
                    let directory = PrivateDir::create(
                        inherited.unwrap_or(ambient.as_deref()),
                        command.as_std().get_current_dir(),
                    )
                    .map_err(|error| {
                        format!("Cannot prepare Codex's temporary directory: {error}")
                    })?;
                    command.envs(TEMP_ENV_KEYS.map(|key| (key, directory.path())));
                    Some(directory)
                } else {
                    None
                };
                let launch = kind.and_then(|kind| {
                    super::login_activity::Launch::for_inheriting_command(command.as_std(), kind)
                });
                #[cfg(feature = "host")]
                let spawned = match &background {
                    Some(background) => background.spawn(&command, piped_stdin),
                    None => command.spawn(),
                };
                #[cfg(not(feature = "host"))]
                let spawned = command.spawn();
                drop(account_lease);
                let spawned = spawned.map(|child| {
                    if let Some(directory) = &mut temp_dir {
                        directory.launched();
                    }
                    let id = child.id().and_then(|id| i32::try_from(id).ok());
                    Self {
                        child,
                        id,
                        temp_dir,
                        activity: None,
                        #[cfg(feature = "host")]
                        background,
                    }
                });
                let spawned = spawned.map(|mut group| {
                    group.activity = launch.and_then(|launch| launch.started(group.child.id()?));
                    group
                });
                Ok::<_, String>((command, Some(spawned)))
            })
            .await
            .map_err(|error| error.to_string())??;
            command = returned;
            let Some(spawned) = spawned else {
                tokio::time::sleep(ANTIGRAVITY_LOCK_RETRY).await;
                continue;
            };
            match spawned {
                Ok(group) => return Ok(group),
                Err(error)
                    if error.kind() == io::ErrorKind::ExecutableFileBusy
                        && delay <= Duration::from_millis(160) =>
                {
                    tokio::time::sleep(delay).await;
                    delay *= 2;
                }
                Err(error) => return Err(spawn_failure(&error)),
            }
        }
    }

    fn stdout(&mut self) -> Result<tokio::io::Take<ChildStdout>, String> {
        self.child
            .stdout
            .take()
            .map(|stdout| stdout.take(OUTPUT_LIMIT))
            .ok_or_else(|| "The CLI's output could not be read".to_owned())
    }

    /// Lets the CLI exit on its own for a moment, then kills whatever is
    /// left of its group and only then reaps it. The caller has already
    /// dropped its ends of the pipes, so a CLI still writing cannot block on
    /// them.
    async fn finish(&mut self) {
        let deadline = tokio::time::Instant::now() + EXIT_GRACE;
        while !self.leader_exited() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(EXIT_POLL).await;
        }
        self.kill();
        let _ = self.wait().await;
        if let Some(cleanup) = self.temp_dir.take().and_then(|temp| temp.defer_cleanup())
            && let Ok(Err(error)) = cleanup.await
        {
            tracing::warn!(%error, "Codex probe temporary directory could not be cleaned up");
        }
    }

    async fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        let status = self.child.wait().await?;
        if let (Some(activity), Some(now)) = (self.activity.take(), crate::chat::now_ms()) {
            let _ = tokio::task::spawn_blocking(move || activity.reaped_at(now)).await;
        }
        Ok(status)
    }

    /// Whether the leader has exited, without reaping it: until it is
    /// reaped its pid - the group's id - cannot be handed to anyone else.
    fn leader_exited(&self) -> bool {
        let Some(id) = self.id else {
            return true;
        };
        // SAFETY: an all-zero `siginfo_t` is a valid value for `waitid` to
        // fill in; `WNOWAIT` leaves the child waitable for `Child::wait`.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let result = libc::waitid(
                libc::P_PID,
                id as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            );
            // An error means there is nothing left to wait for.
            result != 0 || info.si_pid() != 0
        }
    }

    fn kill(&mut self) {
        if let Some(id) = self.id.take() {
            #[cfg(feature = "host")]
            if let Some(background) = &self.background {
                background.kill(id);
                return;
            }
            // SAFETY: `killpg` only sends a signal. The id is a group this
            // probe created, and its leader is not reaped until after this
            // call - `finish` waits without reaping, and a dropped child is
            // reaped later by tokio - so the id cannot belong to anyone else.
            kill_group(id);
        }
    }
}

fn kill_group(id: i32) {
    // SAFETY: the caller owns the unreaped leader reserving this group ID.
    unsafe { libc::killpg(id, libc::SIGKILL) };
}

impl Drop for Group {
    fn drop(&mut self) {
        // Reached without `finish` when a probe is abandoned mid-way, by its
        // timeout most of all. `kill_on_drop` covers the child; this covers
        // anything it started.
        self.kill();
        if let Some(temp) = self.temp_dir.take() {
            let _ = temp.defer_cleanup();
        }
    }
}

/// A running CLI speaking JSON lines.
struct Session {
    group: Group,
    stdin: Option<ChildStdin>,
    lines: tokio::io::Lines<BufReader<tokio::io::Take<ChildStdout>>>,
}

impl Session {
    async fn spawn(command: Command) -> Result<Self, String> {
        Self::spawn_inner(command, false).await
    }

    async fn spawn_codex(
        account: &Account,
        program: &Path,
        search_path: Option<&OsStr>,
    ) -> Result<Self, String> {
        let mut command = command_with_path(account, program, search_path);
        command.arg("app-server");
        Self::spawn_inner(command, true).await
    }

    async fn spawn_inner(command: Command, codex_temp: bool) -> Result<Self, String> {
        Self::from_group(
            Group::spawn_inner(
                command,
                codex_temp,
                true,
                AccountAdmission::Launch,
                Some(super::login_activity::ProcessKind::UsageProbe),
            )
            .await?,
        )
    }

    /// Used only under the enclosing Antigravity probe deadline.
    async fn spawn_waiting_for_account(command: Command) -> Result<Self, String> {
        let group = Group::spawn_inner(command, false, true, AccountAdmission::Probe, None).await?;
        Self::from_group(group)
    }

    fn from_group(mut group: Group) -> Result<Self, String> {
        let stdin = group.child.stdin.take();
        let stdout = group.stdout()?;
        Ok(Self {
            group,
            stdin,
            lines: BufReader::new(stdout).lines(),
        })
    }

    async fn send(&mut self, frame: &Value) -> Result<(), String> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| "The CLI's input is closed".to_owned())?;
        let mut line = serde_json::to_vec(frame).map_err(|error| error.to_string())?;
        line.push(b'\n');
        stdin
            .write_all(&line)
            .await
            .map_err(|_| "The CLI stopped reading its input".to_owned())?;
        stdin
            .flush()
            .await
            .map_err(|_| "The CLI stopped reading its input".to_owned())
    }

    /// The next JSON frame the CLI printed, skipping anything else it wrote.
    async fn next(&mut self) -> Result<Value, String> {
        loop {
            match self.lines.next_line().await {
                Ok(Some(line)) => {
                    if let Ok(frame) = serde_json::from_str::<Value>(&line)
                        && frame.is_object()
                    {
                        return Ok(frame);
                    }
                }
                Ok(None) => return Err("The CLI exited before answering".into()),
                Err(_) => return Err("The CLI's output could not be read".into()),
            }
        }
    }

    /// Closes the CLI's input and output, and finishes its group.
    async fn close(self) {
        let Self {
            mut group,
            stdin,
            lines,
        } = self;
        drop(stdin);
        drop(lines);
        group.finish().await;
    }
}

fn spawn_failure(error: &io::Error) -> String {
    if error.kind() == io::ErrorKind::NotFound {
        "The CLI is not installed".into()
    } else {
        "The CLI could not be started".into()
    }
}

/// Runs a CLI that prints one JSON document and exits.
async fn run_json(command: Command) -> Result<Observed<Value>, String> {
    let mut group = Group::spawn_inner(
        command,
        false,
        false,
        AccountAdmission::Launch,
        Some(super::login_activity::ProcessKind::LoginStatus),
    )
    .await?;
    let mut output = Vec::new();
    // The output is dropped once read, so a CLI that writes past the limit
    // meets a closed pipe rather than blocking until the timeout.
    let read = group.stdout()?.read_to_end(&mut output).await;
    let result = read
        .map_err(|_| "The CLI's output could not be read".to_owned())
        .and_then(|_| observed_json(&output, now_ms));
    after_close(result, group.finish()).await
}

fn observed_json(bytes: &[u8], now: impl FnOnce() -> u64) -> Result<Observed<Value>, String> {
    let value = serde_json::from_slice(bytes)
        .map_err(|_| "The CLI printed something unexpected".to_owned())?;
    Ok(Observed {
        value,
        observed_at: now(),
    })
}

/// Signs out a managed home through the provider CLI, including when its login
/// lives in the system keyring. A failed or unknown result cannot settle an archive.
#[cfg(feature = "host")]
pub(crate) async fn logout(account: Account) -> Result<(), String> {
    let super::AccountHome::Managed { key, .. } = account.home else {
        return Err("Only managed accounts can be signed out by cagents".into());
    };
    let search_path = search_path().await;
    let executable = account.provider.executable();
    let lookup_path = search_path.clone();
    let program =
        tokio::task::spawn_blocking(move || find_executable(executable, lookup_path.as_deref()))
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| {
                format!(
                    "{} is required to sign this account out",
                    cli_name(account.provider)
                )
            })?;
    let command = logout_command(&account, &program, search_path.as_deref())?;
    let status = run_provider_command_with_output(
        command,
        TIMEOUT,
        &mut tokio::io::sink(),
        0,
        false,
        Some((account.provider, key)),
    )
    .await?;
    if !status.success() {
        return Err(format!(
            "{} could not confirm sign-out ({status})",
            cli_name(account.provider)
        ));
    }
    Ok(())
}

#[cfg(feature = "host")]
fn logout_command(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
) -> Result<Command, String> {
    let arguments: &[&str] = match account.provider {
        Provider::Claude => &["auth", "logout"],
        Provider::Codex => &["logout"],
        _ => return Err("This provider manages its own logins".into()),
    };
    let mut command = command_with_path(account, program, search_path);
    command.args(arguments);
    Ok(command)
}

/// Claude Code: `claude auth status --json` for the identity, then the
/// stream-json `get_usage` control request for the limits.
///
/// The usage session starts with no setting sources, no MCP servers, no
/// slash commands and no session persistence: it only ever answers two
/// control requests and never takes a turn, and that way it runs none of the
/// user's hooks and leaves nothing behind in their history.
#[cfg(test)]
async fn probe_claude(account: &Account, program: &Path) -> Result<Probed, String> {
    probe_claude_with_path(account, program, current_search_path().as_deref(), None).await
}

async fn probe_claude_with_path(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
    cache: Option<(&Cache, &str)>,
) -> Result<Probed, String> {
    let read = || read_claude_cli(account, program, search_path);
    let mut probed = read().await?;
    // Identity transitions must invalidate even when this login's adapter
    // cannot load. Otherwise A -> unavailable B -> A could reuse old A data.
    let previous = if let Some((cache, key)) = cache {
        let (cache, key) = (cache.clone(), key.to_owned());
        let identity = probed.identity.clone();
        let signed_out = probed.snapshot.status == UsageStatus::NeedsLogin;
        tokio::task::spawn_blocking(move || {
            invalidate_changed_profile(&cache, &key, identity.as_ref(), signed_out)
        })
        .await
        .map_err(|_| "Claude's profile cache could not be updated")?
        .map_err(|_| "Claude's profile cache could not be updated")?
    } else {
        None
    };
    if confirms_login(probed.identity.as_ref(), probed.snapshot.status) {
        match reset_transport::Client::load(account, program, search_path).await {
            Ok(client) => {
                // Both reads use the frozen login. Reading plan metadata must
                // not consume inventory's existing probe timeout budget.
                let plan = async {
                    match probed.identity.as_ref() {
                        Some(identity) => client
                            .plan(
                                identity,
                                &probed.plan_metadata,
                                cache.map(|(cache, _)| cache),
                                cache.map(|(_, key)| key),
                            )
                            .await
                            .ok(),
                        None => None,
                    }
                };
                let (plan, inventory) = tokio::join!(plan, client.inventory());
                if let (Ok(resets), Some(previous)) = (&inventory, previous)
                    && super::resets::may_act_for(
                        probed.identity.as_ref(),
                        previous.identity.as_ref(),
                    )
                    && reset_inventory_decreased(&previous.snapshot.resets, resets)
                {
                    // The first usage answer predates the inventory read and
                    // may be from before the reset. Do not publish the lower
                    // counts with old usage even if the follow-up fails.
                    let mut refreshed = read().await?;
                    if refreshed.snapshot.status == UsageStatus::NeedsLogin {
                        invalidate_claude_plan(cache).await?;
                        return Ok(refreshed);
                    }
                    if !super::resets::may_act_for(
                        refreshed.identity.as_ref(),
                        probed.identity.as_ref(),
                    ) {
                        return Err("Claude's login changed during the usage refresh".into());
                    }
                    refreshed.catalog = refreshed.catalog.or(probed.catalog);
                    probed = refreshed;
                }
                if let Some(metadata) = plan {
                    let plan = metadata.name();
                    if let Some(identity) = &mut probed.identity {
                        identity.plan = plan.clone();
                    }
                    probed.snapshot.plan = plan;
                    probed.snapshot.plan_display_name = metadata.display_name;
                    probed.snapshot.rate_limit_tier = metadata.rate_limit_tier;
                }
                match inventory {
                    Ok(resets) => probed.snapshot.resets = resets,
                    Err(_) => {
                        probed.snapshot.detail =
                            Some("Reset availability could not be refreshed".into())
                    }
                }
            }
            Err(_) => {
                if reset_transport::login_was_removed(account).await {
                    invalidate_claude_plan(cache).await?;
                }
                probed.snapshot.detail = Some("Reset availability could not be refreshed".into())
            }
        }
    }
    Ok(probed)
}

// Compare by provider selection. Changes in availability or eligibility
// alone (for example, moving off the limit) do not imply a reset was spent.
fn reset_inventory_decreased(before: &[super::UsageReset], after: &[super::UsageReset]) -> bool {
    before.iter().any(|prior| {
        prior.available_count > 0
            && after
                .iter()
                .find(|reset| reset.id == prior.id && reset.kind == prior.kind)
                .map_or(0, |reset| reset.available_count)
                < prior.available_count
    })
}

async fn read_claude_cli(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
) -> Result<Probed, String> {
    let mut status = command_with_path(account, program, search_path);
    status.args(["auth", "status", "--json"]);
    let usage = claude_usage_command(account, program, search_path);
    read_claude_observations(run_json(status), claude_usage(usage)).await
}

fn claude_usage_command(account: &Account, program: &Path, search_path: Option<&OsStr>) -> Command {
    let mut command = command_with_path(account, program, search_path);
    command.args([
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--no-session-persistence",
        "--strict-mcp-config",
        "--setting-sources",
        "",
        "--disable-slash-commands",
    ]);
    command
}

/// Refreshes draft model choices from the newly selected Claude executable.
/// An account reader already in flight gets to finish publishing first.
#[cfg(feature = "host")]
pub async fn refresh_claude_catalog(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
    cache: &Cache,
    version: &str,
) -> Result<(), String> {
    let result = tokio::time::timeout(TIMEOUT, async {
        let key = account.cache_key();
        let _lock = loop {
            if let Some(lock) = cache
                .try_account_probe_lock(account, key.as_deref())
                .map_err(|error| error.to_string())?
            {
                break lock;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let mut session =
            Session::spawn(claude_usage_command(account, program, search_path)).await?;
        let catalog = claude_initialize(&mut session).await;
        let (_, catalog) = after_close(catalog, session.close()).await?;
        let catalog = catalog.ok_or("Claude Code did not list available models")?;
        cache
            .store_managed_claude_catalog(catalog, version)
            .map_err(|error| error.to_string())
    })
    .await;
    result.map_err(|_| "Claude Code did not list models in time".to_owned())?
}

async fn invalidate_claude_plan(cache: Option<(&Cache, &str)>) -> Result<(), String> {
    if let Some((cache, key)) = cache {
        let (cache, key) = (cache.clone(), key.to_owned());
        tokio::task::spawn_blocking(move || cache.invalidate_plan(&key))
            .await
            .map_err(|_| "Claude's profile cache could not be updated")?
            .map_err(|_| "Claude's profile cache could not be updated")?;
    }
    Ok(())
}

fn invalidate_changed_profile(
    cache: &Cache,
    key: &str,
    current: Option<&Identity>,
    signed_out: bool,
) -> io::Result<Option<Entry>> {
    let normalized = |text: Option<&str>| {
        text.map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_lowercase)
    };
    let previous = cache.load(now_ms()).remove(key);
    let changed =
        previous
            .as_ref()
            .is_some_and(|previous| match (previous.identity.as_ref(), current) {
                (Some(previous), Some(current)) => {
                    normalized(previous.email.as_deref()) != normalized(current.email.as_deref())
                        || normalized(previous.organization.as_deref())
                            != normalized(current.organization.as_deref())
                }
                (None, None) => false,
                _ => true,
            });
    if signed_out || changed {
        cache.invalidate_plan(key)?;
    }
    Ok(previous)
}

/// The home whose record of `account`'s login may disagree with the one its
/// CLI reports, in `environment`: when `account` is the system Claude login,
/// whose CLI keeps its record in `~/.claude.json`, its home `~/.claude`,
/// where launches that exported `CLAUDE_CONFIG_DIR=~/.claude` kept another
/// (see [`Account::launch_home`]).
fn second_home(account: &Account, environment: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if account.provider != Provider::Claude
        || !matches!(account.home, super::AccountHome::System)
        || account.launch_home_in(environment).is_some()
    {
        return None;
    }
    account.home_directory(environment)
}

/// What the record that `account`'s CLI keeps when `home` is exported as its
/// configuration directory names, as that CLI reports it.
async fn second_login(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
    home: &Path,
) -> super::claude::RecordedLogin {
    use super::claude::RecordedLogin;
    // Claude Code writes that record only while the directory is exported.
    if !tokio::fs::try_exists(home.join(".claude.json"))
        .await
        .unwrap_or(false)
    {
        return RecordedLogin::Nobody;
    }
    let mut status = command_with_path(account, program, search_path);
    status.env("CLAUDE_CONFIG_DIR", home);
    status.args(["auth", "status", "--json"]);
    match tokio::time::timeout(TIMEOUT, run_json(status)).await {
        Ok(Ok(observed)) => RecordedLogin::reported(&observed.value),
        _ => RecordedLogin::Unknown,
    }
}

/// The login the second record, naming `other`, names where it disagrees
/// with `reported` and no settlement filed under `key` in `cache` covers the
/// disagreement, as of `now` in Unix milliseconds; recording what settles it.
fn dispute(
    other: super::claude::RecordedLogin,
    cache: &super::cache::Cache,
    key: &str,
    reported: &Identity,
    now: u64,
) -> Option<String> {
    cache
        .settle_with(key, |settled, previous| {
            super::claude::settle_dispute(reported, other.clone(), previous, settled, now)
        })
        .unwrap_or_else(|error| {
            // Without the settlement, the disagreement is reported as found.
            tracing::debug!(%error, "cannot record how the login's records were settled");
            super::claude::settle_dispute(reported, other, None, None, now).0
        })
}

async fn read_claude_observations(
    status: impl std::future::Future<Output = Result<Observed<Value>, String>>,
    usage: impl std::future::Future<Output = Result<ClaudeSession, String>>,
) -> Result<Probed, String> {
    // Both commands use the same provider home. Let the status process exit
    // and clean up its process group before the usage process starts.
    let status = tokio::time::timeout(TIMEOUT, status)
        .await
        .map_err(|_| "Claude Code did not report sign-in status in time".to_owned())?;
    let usage = tokio::time::timeout(TIMEOUT, usage)
        .await
        .unwrap_or_else(|_| Err("Claude Code did not report usage in time".to_owned()));
    finish_claude_probe(status, usage)
}

fn finish_claude_probe(
    status: Result<Observed<Value>, String>,
    usage: Result<ClaudeSession, String>,
) -> Result<Probed, String> {
    let (catalog, usage) = match usage {
        Ok(ClaudeSession { catalog, usage }) => (catalog, Ok(usage)),
        Err(message) => (None, Err(message)),
    };
    let auth_metadata = status
        .as_ref()
        .ok()
        .map(|status| super::claude::plan_metadata(&status.value))
        .unwrap_or_default();
    let mut identity = match status {
        Ok(status) => match super::claude::parse_auth_status(&status.value) {
            Err(state) => {
                return Ok(Probed::state(
                    state,
                    "Signed out of Claude Code",
                    status.observed_at,
                    catalog,
                ));
            }
            Ok(identity) => Some(identity),
        },
        Err(_) => None,
    };
    // An auth failure still takes precedence above. Otherwise a missing usage
    // answer remains the original failure, even when identity was available.
    let usage = usage?;
    let plan_metadata = usage
        .value
        .as_ref()
        .ok()
        .map(super::claude::plan_metadata)
        .unwrap_or_default()
        .or(auth_metadata);
    let observed_at = usage.observed_at;
    let mut snapshot = match usage.value {
        Ok(response) => super::claude::probe_usage(&response, observed_at)?,
        Err(message) => match super::claude::error_status(&message) {
            Some(UsageStatus::NeedsLogin) => UsageSnapshot::state(
                UsageStatus::NeedsLogin,
                "Signed out of Claude Code",
                observed_at,
            ),
            Some(state) => UsageSnapshot::state(
                state,
                "This version of Claude Code does not report usage",
                observed_at,
            ),
            // Most likely the service, not the account: retried with
            // backoff while the figures already on screen stay.
            None => return Err("Claude Code could not read usage just now".into()),
        },
    };
    // The merged CLI observation is already useful when the optional profile
    // lookup cannot run. Keep identity and usage on the same reported plan;
    // a rejected login retains its existing signed-out behavior.
    if confirms_login(identity.as_ref(), snapshot.status)
        && let Some(plan) = plan_metadata.name()
    {
        if let Some(identity) = &mut identity {
            identity.plan = Some(plan.clone());
        }
        snapshot.plan = Some(plan);
        snapshot.plan_display_name = plan_metadata.display_name.clone();
        snapshot.rate_limit_tier = plan_metadata.rate_limit_tier.clone();
    }
    Ok(Probed {
        identity,
        snapshot,
        plan_metadata,
        catalog,
        antigravity: None,
    })
}

/// What the usage session answered.
struct ClaudeSession {
    /// The models `initialize` listed.
    catalog: Option<CatalogObservation>,
    /// The `get_usage` control response's inner `response`, or the error
    /// message Claude answered either request with.
    usage: Observed<Result<Value, String>>,
}

async fn claude_usage(command: Command) -> Result<ClaudeSession, String> {
    let mut session = Session::spawn(command).await?;
    let result = claude_exchange(&mut session).await;
    after_close(result, session.close()).await
}

async fn claude_initialize(
    session: &mut Session,
) -> Result<(Observed<Result<Value, String>>, Option<CatalogObservation>), String> {
    const INITIALIZE: &str = "cagents-usage-initialize";
    session
        .send(&json!({"type": "control_request", "request_id": INITIALIZE,
            "request": {"subtype": "initialize"}}))
        .await?;
    let initialized = claude_response(session, INITIALIZE).await?;
    let catalog = claude_catalog(&initialized);
    Ok((initialized, catalog))
}

async fn claude_exchange(session: &mut Session) -> Result<ClaudeSession, String> {
    const USAGE: &str = "cagents-usage";
    let (initialized, catalog) = claude_initialize(session).await?;
    if initialized.value.is_err() {
        return Ok(ClaudeSession {
            catalog,
            usage: initialized,
        });
    }
    session
        .send(&json!({"type": "control_request", "request_id": USAGE,
            "request": {"subtype": "get_usage", "skip_behaviors": true}}))
        .await?;
    Ok(ClaudeSession {
        catalog,
        usage: claude_response(session, USAGE).await?,
    })
}

fn claude_catalog(initialized: &Observed<Result<Value, String>>) -> Option<CatalogObservation> {
    initialized.value.as_ref().ok().and_then(|value| {
        let entries = value["models"].as_array();
        let mut listed = models(entries, Model::from_claude);
        Model::resolve_claude_labels(&mut listed, entries.map(Vec::as_slice).unwrap_or_default());
        observed_catalog(listed, initialized.observed_at)
    })
}

/// The most models a probe keeps from one listing, which is far more than
/// any provider lists.
const MAX_MODELS: usize = 512;

/// The models `entries` lists that `parse` can read, the first of any ID
/// listed twice, and no more than [`MAX_MODELS`].
fn models(entries: Option<&Vec<Value>>, parse: fn(&Value) -> Option<Model>) -> Vec<Model> {
    let mut seen = std::collections::HashSet::new();
    entries
        .into_iter()
        .flatten()
        .filter_map(parse)
        .filter(|model| seen.insert(model.id.clone()))
        .take(MAX_MODELS)
        .collect()
}

async fn claude_response(
    session: &mut Session,
    request_id: &str,
) -> Result<Observed<Result<Value, String>>, String> {
    loop {
        let frame = session.next().await?;
        if let Some(answer) = observed_control_response(&frame, request_id, now_ms) {
            return Ok(answer);
        }
    }
}

fn observed_control_response(
    frame: &Value,
    request_id: &str,
    now: impl FnOnce() -> u64,
) -> Option<Observed<Result<Value, String>>> {
    match_control_response(frame, request_id).map(|value| Observed {
        value,
        observed_at: now(),
    })
}

/// The answer `frame` carries for `request_id`, if it is that control
/// response: the success payload, or the error message.
pub fn match_control_response(frame: &Value, request_id: &str) -> Option<Result<Value, String>> {
    if frame["type"] != "control_response" {
        return None;
    }
    let response = &frame["response"];
    if response["request_id"].as_str() != Some(request_id) {
        return None;
    }
    Some(match response["subtype"].as_str() {
        Some("success") => Ok(response["response"].clone()),
        _ => Err(response["error"]
            .as_str()
            .unwrap_or("Claude Code refused the request")
            .to_owned()),
    })
}

/// Codex: `codex app-server` over stdio, asked for the account and its
/// limits and then closed.
#[cfg(test)]
async fn probe_codex(account: &Account, program: &Path) -> Result<Probed, String> {
    probe_codex_with_path(account, program, current_search_path().as_deref(), false).await
}

async fn probe_codex_with_path(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
    refresh_login: bool,
) -> Result<Probed, String> {
    let mut session = Session::spawn_codex(account, program, search_path).await?;
    let result = codex_exchange(&mut session, refresh_login).await;
    finish_codex_probe(after_close(result, session.close()).await)
}

/// The models Codex lists, with the one a conversation that names none runs.
///
/// `model/list` flags Codex's built-in default and ignores `config.toml`,
/// which Codex itself honours, so the resolved configuration decides: its
/// `model` when set, the flagged model when it sets none, and nothing when it
/// could not be read, so the picker leaves an unknown default unnamed.
fn codex_catalog(
    answer: &Observed<RpcResult>,
    config: Option<&Observed<RpcResult>>,
) -> Option<CatalogObservation> {
    let result = answer.value.as_ref().ok()?;
    let entries = result["data"].as_array();
    let mut catalog =
        observed_catalog(self::models(entries, Model::from_codex), answer.observed_at)?;
    let mut flagged = None;
    for entry in entries.into_iter().flatten() {
        let Some(id) = entry["model"].as_str() else {
            continue;
        };
        if entry["isDefault"].as_bool() == Some(true) {
            flagged = Some(id);
        }
        if let Some(effort) = entry["defaultReasoningEffort"].as_str() {
            catalog
                .catalog
                .reasoning_defaults
                .insert(id.to_owned(), effort.to_owned());
        }
    }
    let Some(config) = config.and_then(|read| read.value.as_ref().ok()?.get("config")) else {
        return Some(catalog);
    };
    let configured = |key: &str| config[key].as_str();
    catalog.catalog.default_model = configured("model").or(flagged).map(str::to_owned);
    // A configured effort applies to every model that offers it.
    if let Some(effort) = configured("model_reasoning_effort") {
        for model in &catalog.catalog.models {
            if model.reasoning.iter().any(|level| level == effort) {
                catalog
                    .catalog
                    .reasoning_defaults
                    .insert(model.id.clone(), effort.to_owned());
            }
        }
    }
    Some(catalog)
}

fn finish_codex_probe(result: Result<CodexSession, String>) -> Result<Probed, String> {
    let CodexSession {
        account: account_read,
        limits: limits_read,
        models,
        config,
    } = result?;
    let catalog = models
        .as_ref()
        .and_then(|models| codex_catalog(models, config.as_ref()));
    let identity = match account_read.value {
        Ok(result) => match super::codex::parse_account(&result) {
            Ok(identity) => Some(identity),
            Err(state) => {
                let detail = match state {
                    UsageStatus::NeedsLogin => "Signed out of Codex",
                    _ => "Codex is not signed in to a ChatGPT plan",
                };
                return Ok(Probed::state(
                    state,
                    detail,
                    account_read.observed_at,
                    catalog,
                ));
            }
        },
        Err(error) if limits_read.is_none() => {
            if super::codex::error_status(&error) == Some(UsageStatus::NeedsLogin) {
                return Ok(Probed::state(
                    UsageStatus::NeedsLogin,
                    "Codex needs you to sign in again",
                    account_read.observed_at,
                    catalog,
                ));
            }
            return Err("Codex could not verify the account's sign-in".into());
        }
        Err(_) => None,
    };
    let limits_read = limits_read.ok_or("Codex did not provide account usage")?;
    let observed_at = limits_read.observed_at;
    let mut snapshot = match limits_read.value {
        Ok(result) => super::codex::probe_rate_limits(&result, observed_at)?,
        Err(error) => match super::codex::error_status(&error) {
            Some(UsageStatus::NeedsLogin) => UsageSnapshot::state(
                UsageStatus::NeedsLogin,
                "Codex needs you to sign in again",
                observed_at,
            ),
            Some(state) => UsageSnapshot::state(
                state,
                "This version of Codex does not report usage",
                observed_at,
            ),
            None => return Err("Codex could not read usage just now".into()),
        },
    };
    if matches!(
        snapshot.status,
        UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited
    ) && let Some(plan) = identity
        .as_ref()
        .and_then(|identity| identity.plan.as_ref())
    {
        match snapshot.plan.as_ref() {
            None => {
                snapshot.plan = Some(plan.clone());
                snapshot.codex_plan_observed_at = Some(account_read.observed_at);
            }
            Some(usage_plan) if usage_plan == plan => {
                snapshot.codex_plan_observed_at = Some(observed_at.max(account_read.observed_at));
            }
            Some(_) => {}
        }
    }
    Ok(Probed {
        identity,
        snapshot,
        plan_metadata: Default::default(),
        catalog,
        antigravity: None,
    })
}

type RpcResult = Result<Value, Value>;

/// What the app server answered.
struct CodexSession {
    account: Observed<RpcResult>,
    limits: Option<Observed<RpcResult>>,
    /// The first page of `model/list`, which lists every model Codex offers
    /// in one page of this size. A version without it answers an error, and
    /// one that did not answer within [`MODELS_GRACE`] reads as one.
    models: Option<Observed<RpcResult>>,
    /// `config/read`: the configuration Codex resolved for this home, which
    /// names the model a conversation runs when it asks for none. Waited for
    /// like the listing.
    config: Option<Observed<RpcResult>>,
}

async fn codex_exchange(
    session: &mut Session,
    refresh_login: bool,
) -> Result<CodexSession, String> {
    session
        .send(&json!({"id": 1, "method": "initialize", "params": {
            "clientInfo": {"name": "cagents", "title": "cagents", "version": env!("CARGO_PKG_VERSION")},
        }}))
        .await?;
    codex_response(session, 1)
        .await?
        .map_err(|_| "Codex refused to start".to_owned())?;
    session.send(&json!({"method": "initialized"})).await?;
    let params = if refresh_login {
        json!({"refreshToken": true})
    } else {
        json!({})
    };
    session
        .send(&json!({"id": 2, "method": "account/read", "params": params}))
        .await?;
    let mut answers = CodexAnswers::default();
    if refresh_login {
        // The native client refreshes its own session. Get that answer before
        // quota so a signed-out or unverifiable account cannot look usable.
        let value = codex_response(session, 2).await?;
        let observed_at = now_ms();
        match value.as_ref().ok().map(super::codex::parse_account) {
            Some(Ok(identity)) if identity.email.is_some() => {}
            Some(Ok(_)) => return Err("Codex did not identify the signed-in account".into()),
            _ => {
                return Ok(CodexSession {
                    account: Observed { value, observed_at },
                    limits: None,
                    models: None,
                    config: None,
                });
            }
        }
        answers.account = Some(Observed { value, observed_at });
    }
    session
        .send(&json!({"id": 3, "method": "account/rateLimits/read"}))
        .await?;
    session
        .send(&json!({"id": 4, "method": "model/list", "params": {"limit": 100}}))
        .await?;
    session
        .send(&json!({"id": 5, "method": "config/read", "params": {}}))
        .await?;
    while answers.account.is_none() || answers.limits.is_none() {
        answers.take(session.next().await?, now_ms);
    }
    // The usage is what the probe is for, so the listing and configuration are
    // only waited for a little longer, and a probe that has its answer never
    // fails for them.
    let _ = tokio::time::timeout(MODELS_GRACE, async {
        while answers.models.is_none() || answers.config.is_none() {
            answers.take(session.next().await?, now_ms);
        }
        Ok::<(), String>(())
    })
    .await;
    Ok(answers.finish())
}

#[derive(Default)]
struct CodexAnswers {
    account: Option<Observed<RpcResult>>,
    limits: Option<Observed<RpcResult>>,
    models: Option<Observed<RpcResult>>,
    config: Option<Observed<RpcResult>>,
}

impl CodexAnswers {
    /// Keeps `frame` if it answers one of the requests.
    fn take(&mut self, frame: Value, now: impl FnOnce() -> u64) {
        if frame.get("method").is_some() {
            return;
        }
        let slot = match frame["id"].as_i64() {
            Some(2) => &mut self.account,
            Some(3) => &mut self.limits,
            Some(4) => &mut self.models,
            Some(5) => &mut self.config,
            _ => return,
        };
        *slot = Some(Observed {
            value: rpc_result(frame),
            observed_at: now(),
        });
    }

    fn finish(self) -> CodexSession {
        CodexSession {
            account: self.account.unwrap(),
            limits: self.limits,
            models: self.models,
            config: self.config,
        }
    }
}

async fn codex_response(session: &mut Session, id: i64) -> Result<RpcResult, String> {
    loop {
        let frame = session.next().await?;
        if frame["id"].as_i64() == Some(id) && frame.get("method").is_none() {
            return Ok(rpc_result(frame));
        }
    }
}

fn rpc_result(mut frame: Value) -> RpcResult {
    match frame.get_mut("error").map(Value::take) {
        Some(error) if !error.is_null() => Err(error),
        _ => Ok(frame
            .get_mut("result")
            .map(Value::take)
            .unwrap_or(Value::Null)),
    }
}

#[cfg(all(any(test, feature = "test-support"), feature = "ui"))]
#[doc(hidden)]
pub mod collector_fixture {
    use super::*;
    use tokio::sync::oneshot;

    pub enum Frames {
        Claude {
            initialize: Value,
            quota: Value,
            auth: Value,
        },
        Codex {
            quota: Value,
            account: Value,
            models: Option<Value>,
        },
    }

    // Exercise the production observers/finishers without preparing an account,
    // opening a session, invoking a CLI, or starting a detached cache writer.
    pub async fn held_outcome(
        account: Account,
        frames: Frames,
        now: impl Fn() -> u64,
        quota_observed: oneshot::Sender<()>,
        nonquota_ready: oneshot::Receiver<()>,
        close_ready: oneshot::Receiver<()>,
    ) -> Result<Outcome, String> {
        let probed = match frames {
            Frames::Claude {
                initialize,
                quota,
                auth,
            } if account.provider == Provider::Claude => {
                let initialized =
                    observed_control_response(&initialize, "cagents-usage-initialize", &now)
                        .ok_or("fixture initialize did not match the original request")?;
                if initialized.value.is_err() {
                    return Err("fixture initialization did not admit a quota request".into());
                }
                let catalog = claude_catalog(&initialized);
                let usage = observed_control_response(&quota, "cagents-usage", &now)
                    .ok_or("fixture quota did not match the original request")?;
                quota_observed
                    .send(())
                    .map_err(|_| "fixture quota observer was dropped")?;
                let status = async {
                    nonquota_ready
                        .await
                        .map_err(|_| "fixture auth gate was dropped".to_owned())?;
                    let bytes = serde_json::to_vec(&auth).map_err(|error| error.to_string())?;
                    observed_json(&bytes, &now)
                };
                let usage = after_close(Ok(ClaudeSession { catalog, usage }), async {
                    close_ready
                        .await
                        .expect("fixture close gate must be released");
                });
                read_claude_observations(status, usage).await?
            }
            Frames::Codex {
                quota,
                account: account_frame,
                models,
            } if account.provider == Provider::Codex => {
                let mut answers = CodexAnswers::default();
                answers.take(quota, &now);
                if answers.limits.is_none() {
                    return Err("fixture quota did not match the original request".into());
                }
                quota_observed
                    .send(())
                    .map_err(|_| "fixture quota observer was dropped")?;
                let collected = async {
                    nonquota_ready
                        .await
                        .map_err(|_| "fixture account/models gate was dropped".to_owned())?;
                    answers.take(account_frame, &now);
                    if answers.account.is_none() {
                        return Err("fixture account did not match the original request".into());
                    }
                    if let Some(models) = models {
                        answers.take(models, &now);
                    }
                    Ok::<CodexSession, String>(answers.finish())
                };
                finish_codex_probe(
                    after_close(collected.await, async {
                        close_ready
                            .await
                            .expect("fixture close gate must be released");
                    })
                    .await,
                )?
            }
            _ => return Err("fixture provider does not match the original account".into()),
        };
        Ok(probed.into_outcome())
    }

    /// The UI fixture receives the same completion policy as `run`, including
    /// an actual Failed outcome when a collected probe has no usable quota.
    pub async fn held_completion(
        account: Account,
        frames: Frames,
        now: impl Fn() -> u64,
        quota_observed: oneshot::Sender<()>,
        nonquota_ready: oneshot::Receiver<()>,
        close_ready: oneshot::Receiver<()>,
    ) -> Outcome {
        match held_outcome(
            account,
            frames,
            now,
            quota_observed,
            nonquota_ready,
            close_ready,
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(message) => completed_probe(Err(message)),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn explicit_authentication_failure_overrides_a_cached_identity() {
        let identity = Identity::default();
        assert!(!confirms_login(Some(&identity), UsageStatus::NeedsLogin));
        assert!(!confirms_login(None, UsageStatus::NeedsLogin));
        assert!(confirms_login(Some(&identity), UsageStatus::Unavailable));
        assert!(!confirms_login(None, UsageStatus::Unavailable));
        assert!(confirms_login(None, UsageStatus::Limited));
    }

    use super::*;

    #[tokio::test]
    async fn selected_home_probes_remove_inherited_credentials_but_system_keeps_them() {
        const CHILD: &str = "CAGENTS_ACCOUNT_ENV_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let directory = tempfile::tempdir().unwrap();
            // Preserve the caller's scope; override only these fixture inputs.
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child.args(["--exact", "account::probe::tests::selected_home_probes_remove_inherited_credentials_but_system_keeps_them", "--nocapture"])
                .env(CHILD, "1").env("HOME", directory.path()).env("PATH", "/usr/bin:/bin");
            for provider in Account::PROVIDERS {
                for name in super::super::credential_overrides(provider) {
                    child.env(name, "fixture-only");
                }
            }
            assert!(child.status().unwrap().success());
            return;
        }
        for provider in Account::PROVIDERS {
            let home = std::env::temp_dir();
            for account in [
                Account::system(provider),
                Account::managed(provider, uuid::Uuid::new_v4(), home.clone()),
                Account::linked(provider, uuid::Uuid::new_v4(), home.clone()),
            ] {
                let expected = if account.is_system() { "x" } else { "" };
                let script = super::super::credential_overrides(provider)
                    .iter()
                    .map(|name| format!("[ \"${{{name}+x}}\" = '{expected}' ] || exit 17"))
                    .collect::<Vec<_>>()
                    .join("\n");
                let output = command(&account, Path::new("/bin/sh"))
                    .args(["-c", &script])
                    .output()
                    .await
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{provider:?} selected={} leaked a credential override",
                    !account.is_system()
                );
            }
        }
    }

    /// A window started inside an agent's session must not probe as that
    /// session's child, nor hand the CLI its messaging socket.
    #[tokio::test]
    async fn a_probe_never_runs_inside_the_session_cagents_was_started_from() {
        const CHILD: &str = "CAGENTS_PROBE_SESSION_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let directory = tempfile::tempdir().unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "account::probe::tests::a_probe_never_runs_inside_the_session_cagents_was_started_from",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("HOME", directory.path())
                .env("PATH", "/usr/bin:/bin")
                .env("CLAUDECODE", "1")
                .env("CLAUDE_CODE_MESSAGING_SOCKET", "/run/parent.sock")
                .env("CODEX_ESCALATE_SOCKET", "/run/parent-escalate.sock")
                .env("CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION", "10")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let script = "[ -z \"${CLAUDECODE+x}${CLAUDE_CODE_MESSAGING_SOCKET+x}${CODEX_ESCALATE_SOCKET+x}\" ] || exit 17\n\
                      [ \"$CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION\" = 10 ] || exit 18";
        let output = command(&Account::system(Provider::Claude), Path::new("/bin/sh"))
            .args(["-c", script])
            .output()
            .await
            .unwrap();
        assert!(output.status.success(), "{:?}", output.status);
    }

    #[test]
    fn login_history_connects_a_provider_to_its_signed_out_observation() {
        use super::super::{
            login_activity::{FIXTURE_ENV, ProcessKind},
            login_history,
        };
        let Some(root) = std::env::var_os(FIXTURE_ENV).map(PathBuf::from) else {
            let fixture = tempfile::tempdir().unwrap();
            let root = fixture.path();
            let bin = root.join("bin");
            std::fs::create_dir(&bin).unwrap();
            let program = bin.join("claude");
            std::fs::write(
                &program,
                "#!/bin/sh\nif [ \"$1\" = auth ]; then echo '{\"loggedIn\":false}'; fi\nexit 1\n",
            )
            .unwrap();
            make_executable(&program);
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "account::probe::tests::login_history_connects_a_provider_to_its_signed_out_observation",
                ])
                .env_clear()
                .env(FIXTURE_ENV, root)
                .env("HOME", root)
                .env("XDG_DATA_HOME", root.join("data"))
                .env("XDG_CACHE_HOME", root.join("cache"))
                .env("XDG_CONFIG_HOME", root.join("config"))
                .status()
                .unwrap();
            assert!(status.success());
            return;
        };

        SHELL_PATH
            .set(Some(root.join("bin").into_os_string()))
            .unwrap();
        let cache = Cache::installation().unwrap();
        // A fixture home outside the installation's managed namespace.
        let path = root.join("provider");
        std::fs::create_dir(&path).unwrap();
        let account = Account::linked(Provider::Claude, uuid::Uuid::new_v4(), path);
        cache
            .store_account(
                &account,
                Entry {
                    identity: None,
                    snapshot: UsageSnapshot::state(UsageStatus::Ok, "", 1),
                    inventory_observed_at: None,
                },
            )
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let outcome = runtime.block_on(run(account.clone(), Some(cache), true));
        assert!(matches!(outcome, Outcome::Answered { snapshot, .. }
            if snapshot.status == UsageStatus::NeedsLogin));
        let history = login_history::read_installation(Some(&account.id())).unwrap();
        let event = &history[0].events[0];
        assert_eq!(event.change, login_history::Change::LoginLost);
        assert!(
            event
                .processes
                .iter()
                .any(|process| { process.kind == ProcessKind::LoginStatus && process.pid > 0 })
        );
    }

    #[test]
    fn only_the_matching_control_response_answers() {
        let success = json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": "cagents-usage",
            "response": {"subscription_type": "max"}}});
        assert_eq!(
            match_control_response(&success, "cagents-usage"),
            Some(Ok(json!({"subscription_type": "max"})))
        );
        assert_eq!(match_control_response(&success, "other"), None);
        assert_eq!(
            match_control_response(
                &json!({"type": "system", "subtype": "init"}),
                "cagents-usage"
            ),
            None
        );
        let error = json!({"type": "control_response", "response": {
            "subtype": "error", "request_id": "cagents-usage", "error": "Not logged in"}});
        assert_eq!(
            match_control_response(&error, "cagents-usage"),
            Some(Err("Not logged in".into()))
        );
    }

    /// What a probe keeps of a listing: every model it can read, once.
    #[test]
    fn a_listing_keeps_each_readable_model_once() {
        let claude = json!([
            {"value": "opus", "displayName": "Opus", "supportedEffortLevels": ["high", "max"]},
            {"displayName": "no id"},
            {"value": "opus", "displayName": "again"},
            {"value": "haiku"},
        ]);
        let listed = models(claude.as_array(), Model::from_claude);
        assert_eq!(
            listed,
            [
                Model {
                    id: "opus".into(),
                    label: "Opus".into(),
                    reasoning: vec!["high".into(), "max".into()],
                },
                Model {
                    id: "haiku".into(),
                    label: "haiku".into(),
                    reasoning: Vec::new(),
                },
            ]
        );
        let codex = json!([{"model": "gpt-5", "displayName": "GPT-5",
            "supportedReasoningEfforts": [{"reasoningEffort": "low"}, {"effort": "odd"}]}]);
        assert_eq!(
            models(codex.as_array(), Model::from_codex),
            [Model {
                id: "gpt-5".into(),
                label: "GPT-5".into(),
                reasoning: vec!["low".into()],
            }]
        );
        assert!(models(None, Model::from_codex).is_empty());
    }

    fn codex_models() -> Observed<RpcResult> {
        Observed {
            observed_at: 7,
            value: Ok(json!({"data": [
                {"model":"mini", "displayName":"Mini", "isDefault":true,
                 "defaultReasoningEffort":"medium", "supportedReasoningEfforts":[
                     {"reasoningEffort":"medium"}, {"reasoningEffort":"high"}]},
                {"model":"other", "defaultReasoningEffort":"high",
                 "supportedReasoningEfforts":[{"reasoningEffort":"high"}]}
            ]})),
        }
    }

    fn codex_config(value: RpcResult) -> Observed<RpcResult> {
        Observed {
            observed_at: 8,
            value,
        }
    }

    #[test]
    fn codex_catalog_keeps_advertised_default_efforts_for_drafts() {
        let config = codex_config(Ok(json!({"config": {"model": null}})));
        let catalog = codex_catalog(&codex_models(), Some(&config)).unwrap();
        assert_eq!(catalog.default_model.as_deref(), Some("mini"));
        assert_eq!(catalog.default_effort(None), Some("medium"));
        assert_eq!(catalog.default_effort(Some("mini")), Some("medium"));
        assert_eq!(catalog.default_effort(Some("other")), Some("high"));
        assert_eq!(catalog.observed_at, 7);
    }

    /// Codex flags its built-in default in `model/list` even when
    /// `config.toml` names another model, and runs the configured one.
    #[test]
    fn codex_default_is_the_configured_model_not_the_flagged_one() {
        let config = codex_config(Ok(json!({"config": {
            "model": "other", "model_reasoning_effort": "high"}})));
        let catalog = codex_catalog(&codex_models(), Some(&config)).unwrap();
        assert_eq!(catalog.default_model.as_deref(), Some("other"));
        assert_eq!(catalog.default_effort(None), Some("high"));
        // The configured effort applies to every model that offers it.
        assert_eq!(catalog.default_effort(Some("mini")), Some("high"));
    }

    #[test]
    fn codex_default_is_unnamed_when_its_configuration_is_unknown() {
        let refused = codex_config(Err(json!({"code": -32601})));
        for config in [None, Some(&refused)] {
            let catalog = codex_catalog(&codex_models(), config).unwrap();
            assert_eq!(catalog.default_model, None);
            assert_eq!(catalog.default_effort(Some("mini")), Some("medium"));
        }
    }

    #[test]
    fn rpc_frames_split_into_results_and_errors() {
        assert_eq!(
            rpc_result(json!({"id": 2, "result": {"a": 1}})),
            Ok(json!({"a": 1}))
        );
        assert_eq!(
            rpc_result(json!({"id": 3, "error": {"code": -1}})),
            Err(json!({"code": -1}))
        );
        assert_eq!(
            rpc_result(json!({"id": 3, "error": null, "result": 5})),
            Ok(json!(5))
        );
    }

    #[test]
    fn observed_identity_transitions_invalidate_profile_before_adapter_availability() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let key = "claude:/fixture";
        let binding = "c".repeat(64);
        let identity = |email: &str, plan: &str| Identity {
            email: Some(email.into()),
            plan: Some(plan.into()),
            ..Identity::default()
        };
        let first = identity("fixture@example.test", "max");
        cache
            .store(
                key,
                Entry {
                    identity: Some(first.clone()),
                    snapshot: UsageSnapshot::state(UsageStatus::Ok, "fixture", now_ms()),
                    inventory_observed_at: None,
                },
            )
            .unwrap();
        assert!(
            cache
                .store_plan_profile(
                    key,
                    0,
                    super::super::cache::PlanProfile::new(
                        binding.clone(),
                        true,
                        Some("Ultra".into()),
                        None
                    )
                )
                .unwrap()
        );
        // Plan changes and capitalization are not a different login.
        let same = identity("FIXTURE@example.test", "future-subscription");
        invalidate_changed_profile(&cache, key, Some(&same), false).unwrap();
        assert!(cache.plan_profile(key, &binding).1.is_some());
        // B is observed before adapter loading. It may never reach plan().
        let other = identity("other@example.test", "pro");
        invalidate_changed_profile(&cache, key, Some(&other), false).unwrap();
        assert!(cache.plan_profile(key, &binding).1.is_none());
        assert!(
            !cache
                .store_plan_profile(
                    key,
                    0,
                    super::super::cache::PlanProfile::new(
                        binding.clone(),
                        true,
                        Some("Superseded".into()),
                        None
                    )
                )
                .unwrap()
        );
        let epoch = cache.plan_profile(key, &binding).0;
        assert!(
            cache
                .store_plan_profile(
                    key,
                    epoch,
                    super::super::cache::PlanProfile::new(
                        binding.clone(),
                        true,
                        Some("New login".into()),
                        None
                    )
                )
                .unwrap()
        );
        invalidate_changed_profile(&cache, key, None, true).unwrap();
        assert!(cache.plan_profile(key, &binding).1.is_none());
    }

    #[test]
    fn claude_probe_keeps_usage_plan_metadata_over_auth_without_persisting_it() {
        let auth = json!({"loggedIn":true,"email":"fixture@example.test",
            "subscriptionType":"max","planDisplayName":"Ultra","rateLimitTier":"default_claude_max_20x"});
        for display in [Some("Future Plan"), None] {
            let mut response = json!({"subscription_type":"future-subscription",
                "rate_limit_tier":"default_claude_future_subscription_17x",
                "rate_limits":{"limits":[{"kind":"session","group":"session","percent":25,"resets_at":null}]}});
            if let Some(display) = display {
                response["plan_display_name"] = json!(display);
            }
            let probed = finish_claude_probe(
                Ok(Observed {
                    value: auth.clone(),
                    observed_at: 1,
                }),
                Ok(ClaudeSession {
                    catalog: None,
                    usage: Observed {
                        value: Ok(response),
                        observed_at: 2,
                    },
                }),
            )
            .unwrap();
            assert_eq!(
                probed.plan_metadata.subscription_type.as_deref(),
                Some("future-subscription")
            );
            assert_eq!(
                probed.plan_metadata.display_name.as_deref(),
                Some(display.unwrap_or("Ultra"))
            );
            assert_eq!(
                probed.plan_metadata.rate_limit_tier.as_deref(),
                Some("default_claude_future_subscription_17x")
            );
            let encoded = serde_json::to_value(probed.into_outcome()).unwrap();
            assert!(!encoded.to_string().contains("plan_metadata"));
        }
    }

    #[test]
    fn merged_cli_plan_survives_without_an_optional_profile_lookup() {
        for (auth, mut response, expected) in [
            (
                json!({"loggedIn":true,"email":"fixture@example.test","subscriptionType":"max","planDisplayName":"Ultra"}),
                json!({"subscription_type":"max"}),
                "Ultra",
            ),
            (
                json!({"loggedIn":true,"email":"fixture@example.test","subscriptionType":"max"}),
                json!({"subscription_type":"max","plan_display_name":"Future Plan"}),
                "Future Plan",
            ),
        ] {
            response["rate_limits"] = json!({"limits":[{"kind":"session","group":"session","percent":25,"resets_at":null}]});
            let probed = finish_claude_probe(
                Ok(Observed {
                    value: auth,
                    observed_at: 1,
                }),
                Ok(ClaudeSession {
                    catalog: None,
                    usage: Observed {
                        value: Ok(response),
                        observed_at: 2,
                    },
                }),
            )
            .unwrap();
            assert_eq!(probed.snapshot.plan.as_deref(), Some(expected));
            assert_eq!(
                probed.identity.as_ref().unwrap().plan.as_deref(),
                Some(expected)
            );
            assert_eq!(probed.snapshot.status, UsageStatus::Ok);
            let encoded = serde_json::to_value(probed.into_outcome()).unwrap();
            assert!(!encoded.to_string().contains("plan_metadata"));
        }
    }

    fn claude_reply(request: &str, response: Value) -> Value {
        json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": request, "response": response}})
    }

    fn assert_pending<F: std::future::Future>(future: std::pin::Pin<&mut F>) {
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(future.poll(&mut context).is_pending());
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_full_claude_read_budgets_both_serial_observations() {
        let slow_answer = TIMEOUT - Duration::from_secs(1);
        for (timeout, completes) in [
            (probe_timeout(Provider::Claude, Reuse::Reading), true),
            (probe_timeout(Provider::Claude, Reuse::Never), true),
            (probe_timeout(Provider::Claude, Reuse::Login), false),
            (TIMEOUT, false),
        ] {
            let status = async {
                tokio::time::sleep(slow_answer).await;
                observed_json(br#"{"loggedIn":false}"#, || 1)
            };
            let usage = async {
                tokio::time::sleep(slow_answer).await;
                Ok(ClaudeSession {
                    catalog: None,
                    usage: Observed {
                        value: Err("Not logged in".into()),
                        observed_at: 2,
                    },
                })
            };
            let result =
                tokio::time::timeout(timeout, read_claude_observations(status, usage)).await;
            if completes {
                assert_eq!(
                    result.unwrap().unwrap().snapshot.status,
                    UsageStatus::NeedsLogin
                );
            } else {
                assert!(result.is_err());
            }
        }
        assert_eq!(probe_timeout(Provider::Codex, Reuse::Reading), TIMEOUT);
        let stalled = read_claude_observations(std::future::pending(), async {
            panic!("usage must not start after auth times out")
        })
        .await;
        assert!(matches!(stalled, Err(message) if message.contains("sign-in status")));

        let signed_out = read_claude_observations(
            async { observed_json(br#"{"loggedIn":false}"#, || 1) },
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(signed_out.snapshot.status, UsageStatus::NeedsLogin);
        assert_eq!(signed_out.snapshot.observed_at, 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn claude_matched_usage_keeps_observation_through_auth_and_close() {
        for signed_in in [true, false] {
            let clock = std::cell::Cell::new(5);
            let initialized = observed_control_response(
                &claude_reply("initialize", json!({"models": [{"value": "opus"}]})),
                "initialize",
                || clock.get(),
            )
            .unwrap();
            let catalog = claude_catalog(&initialized);
            clock.set(10);
            let usage = observed_control_response(
                &claude_reply(
                    "usage",
                    serde_json::from_str(include_str!(
                        "../../fixtures/accounts/claude-get-usage.json"
                    ))
                    .unwrap(),
                ),
                "usage",
                || clock.get(),
            )
            .unwrap();
            let (auth_ready, auth_wait) = tokio::sync::oneshot::channel::<()>();
            let (close_ready, close_wait) = tokio::sync::oneshot::channel::<()>();
            let auth_clock = &clock;
            let auth_finished = &std::cell::Cell::new(false);
            let status = async move {
                auth_wait.await.unwrap();
                auth_finished.set(true);
                observed_json(
                    &serde_json::to_vec(&json!({"loggedIn": signed_in,
                        "email": "user@example.com", "subscriptionType": "max"}))
                    .unwrap(),
                    || auth_clock.get(),
                )
            };
            let usage = async {
                assert!(auth_finished.get(), "usage must wait for auth");
                after_close(Ok(ClaudeSession { catalog, usage }), async {
                    close_wait.await.unwrap();
                })
                .await
            };
            let mut completion = Box::pin(read_claude_observations(status, usage));
            assert_pending(completion.as_mut());
            clock.set(30);
            auth_ready.send(()).unwrap();
            assert_pending(completion.as_mut());
            clock.set(40);
            close_ready.send(()).unwrap();
            let Outcome::Answered {
                identity,
                snapshot,
                catalog,
            } = completion.await.unwrap().into_outcome()
            else {
                panic!("the matched collector must produce its ordinary answer");
            };
            assert_eq!(catalog.unwrap().observed_at, 5);
            assert_eq!(snapshot.observed_at, if signed_in { 10 } else { 30 });
            if signed_in {
                assert_eq!(identity.unwrap().email.as_deref(), Some("user@example.com"));
                assert_eq!(snapshot.plan.as_deref(), Some("max"));
                assert!(!snapshot.windows.is_empty());
                assert_ne!(snapshot.status, UsageStatus::NeedsLogin);
            } else {
                assert!(identity.is_none());
                assert_eq!(snapshot.status, UsageStatus::NeedsLogin);
                assert!(snapshot.windows.is_empty());
            }
        }

        // A matched protocol rejection has its own observation even when the
        // separate auth process failed, and a transient error remains Failed.
        for (message, expected) in [
            ("Not logged in", Some(UsageStatus::NeedsLogin)),
            ("service overloaded", None),
        ] {
            let usage = observed_control_response(
                &json!({"type":"control_response", "response": {
                    "subtype":"error", "request_id":"usage", "error":message}}),
                "usage",
                || 12,
            )
            .unwrap();
            let result = finish_claude_probe(
                Err("auth transport failed".into()),
                Ok(ClaudeSession {
                    catalog: None,
                    usage,
                }),
            );
            if let Some(expected) = expected {
                let probed = result.unwrap();
                assert_eq!(probed.snapshot.status, expected);
                assert_eq!(probed.snapshot.observed_at, 12);
                assert!(probed.identity.is_none());
            } else {
                assert_eq!(
                    result.err().as_deref(),
                    Some("Claude Code could not read usage just now")
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn codex_collector_keeps_independent_quota_and_catalog_times_through_close() {
        for models_first in [false, true] {
            for signed_in in [false, true] {
                let clock = std::cell::Cell::new(3);
                let mut answers = CodexAnswers::default();
                let listing = json!({"id":4,"result":{"data":[{"model":"gpt-5"}]}});
                if models_first {
                    answers.take(listing.clone(), || clock.get());
                }
                clock.set(10);
                answers.take(
                    serde_json::from_str(include_str!(
                        "../../fixtures/accounts/codex-rate-limits-read.json"
                    ))
                    .unwrap(),
                    || clock.get(),
                );
                clock.set(15);
                let account = if signed_in {
                    serde_json::from_str(include_str!(
                        "../../fixtures/accounts/codex-account-read.json"
                    ))
                    .unwrap()
                } else {
                    json!({"id":2,"result":{"account":null,"requiresOpenaiAuth":true}})
                };
                answers.take(account, || clock.get());
                let (models_ready, models_wait) = tokio::sync::oneshot::channel::<()>();
                let (close_ready, close_wait) = tokio::sync::oneshot::channel::<()>();
                let models_clock = &clock;
                let collected = async move {
                    models_wait.await.unwrap();
                    if !models_first {
                        answers.take(listing, || models_clock.get());
                    }
                    Ok(answers.finish())
                };
                let mut completion = Box::pin(async {
                    finish_codex_probe(
                        after_close(collected.await, async {
                            close_wait.await.unwrap();
                        })
                        .await,
                    )
                });
                assert_pending(completion.as_mut());
                clock.set(20);
                models_ready.send(()).unwrap();
                assert_pending(completion.as_mut());
                clock.set(40);
                close_ready.send(()).unwrap();
                let Outcome::Answered {
                    identity,
                    snapshot,
                    catalog,
                } = completion.await.unwrap().into_outcome()
                else {
                    panic!("the matched collector must answer");
                };
                assert_eq!(
                    catalog.unwrap().observed_at,
                    if models_first { 3 } else { 20 }
                );
                assert_eq!(snapshot.observed_at, if signed_in { 10 } else { 15 });
                if signed_in {
                    assert_eq!(identity.unwrap().plan.as_deref(), Some("prolite"));
                    assert_eq!(snapshot.codex_plan_observed_at, Some(15));
                    assert_eq!(snapshot.ordinary_usage_allowed, Some(true));
                    assert!(!snapshot.windows.is_empty());
                } else {
                    assert!(identity.is_none());
                    assert_eq!(snapshot.status, UsageStatus::NeedsLogin);
                }
            }
        }
        for classified in [false, true] {
            let mut answers = CodexAnswers::default();
            answers.take(
                serde_json::from_str(include_str!(
                    "../../fixtures/accounts/codex-account-read.json"
                ))
                .unwrap(),
                || 5,
            );
            let error = if classified {
                serde_json::from_str(include_str!(
                    "../../fixtures/accounts/codex-rate-limits-401.json"
                ))
                .unwrap()
            } else {
                json!({"id":3,"error":{"code":-1,"message":"service overloaded"}})
            };
            answers.take(error, || 11);
            // Neither a missing nor an error model response creates a catalog.
            if classified {
                answers.take(json!({"id":4,"error":{"code":-1}}), || 14);
            }
            let result = finish_codex_probe(Ok(answers.finish()));
            if classified {
                let probed = result.unwrap();
                assert_eq!(probed.snapshot.status, UsageStatus::NeedsLogin);
                assert_eq!(probed.snapshot.observed_at, 11);
                assert!(probed.catalog.is_none());
                assert!(probed.identity.is_some());
            } else {
                assert_eq!(
                    result.err().as_deref(),
                    Some("Codex could not read usage just now")
                );
            }
        }
    }

    #[test]
    fn codex_probe_stamps_the_response_that_actually_named_the_plan() {
        for (usage_plan, plan_at, plan) in [(None, 10, "plus"), (Some("team"), 20, "team")] {
            let mut answers = CodexAnswers::default();
            answers.take(
                json!({"id": 2, "result": {"account": {
                    "type": "chatgpt", "email": "user@example.com", "planType": "plus",
                }}}),
                || 10,
            );
            answers.take(
                json!({"id": 3, "result": {
                    "ordinaryUsageAllowed": true, "rateLimits": {"planType": usage_plan},
                }}),
                || 20,
            );
            let snapshot = finish_codex_probe(Ok(answers.finish())).unwrap().snapshot;
            assert_eq!(snapshot.observed_at, 20);
            assert_eq!(snapshot.plan.as_deref(), Some(plan));
            assert_eq!(snapshot.codex_plan_observed_at, Some(plan_at));
        }
    }

    #[test]
    fn unmatched_and_duplicate_frames_keep_value_and_observation_together() {
        let calls = std::cell::Cell::new(0);
        let now = || {
            calls.set(calls.get() + 1);
            calls.get()
        };
        assert!(
            observed_control_response(&claude_reply("other", json!({})), "usage", now).is_none()
        );
        let mut answers = CodexAnswers::default();
        answers.take(json!({"id":99,"result":{}}), now);
        answers.take(json!({"id":3,"method":"notification","result":{}}), now);
        assert_eq!(calls.get(), 0, "unmatched frames are not observations");
        let first = observed_control_response(
            &claude_reply("usage", json!({"value":"first"})),
            "usage",
            now,
        )
        .unwrap();
        assert_eq!(first.value.unwrap()["value"], "first");
        assert_eq!(first.observed_at, 1);
        answers.take(json!({"id":3,"result":{"value":"old"}}), now);
        answers.take(json!({"id":3,"result":{"value":"current"}}), now);
        let limits = answers.limits.as_ref().unwrap();
        assert_eq!(limits.value.as_ref().unwrap()["value"], "current");
        assert_eq!(
            limits.observed_at, 3,
            "preserve existing same-id overwrite policy"
        );
        let initialized = observed_control_response(
            &json!({"type":"control_response","response":{
            "subtype":"error","request_id":"initialize","error":"Not logged in"}}),
            "initialize",
            now,
        )
        .unwrap();
        assert!(claude_catalog(&initialized).is_none());
        let probed = finish_claude_probe(
            Err("auth failed".into()),
            Ok(ClaudeSession {
                catalog: None,
                usage: initialized,
            }),
        )
        .unwrap();
        assert_eq!(probed.snapshot.status, UsageStatus::NeedsLogin);
        assert_eq!(probed.snapshot.observed_at, 4);
        assert!(probed.catalog.is_none());
        assert_eq!(calls.get(), 4);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn claude_sparse_quota_fails_without_publishing_a_replacement_after_late_auth() {
        for (quota, expected) in [
            (Ok(json!({})), None),
            (Ok(json!({"rate_limits": null})), None),
            (
                Ok(json!({"rate_limits":{"limits":[{"kind":"weekly_scoped","percent":20}]}})),
                None,
            ),
            (
                Ok(json!({"rate_limits": {"limits": []}, "subscription_type": "max"})),
                None,
            ),
            (
                Ok(json!({"rate_limits": {"limits": [{"kind":"session","percent":"unknown"}]}})),
                None,
            ),
            (
                Ok(json!({"rate_limits_available": false, "rate_limits": null})),
                Some(UsageStatus::Unavailable),
            ),
            (
                Ok(json!({"rate_limits": {"five_hour": {"utilization": 25}}})),
                Some(UsageStatus::Ok),
            ),
            (
                Err("Unsupported control request subtype: get_usage"),
                Some(UsageStatus::Unavailable),
            ),
            (Err("Not logged in"), Some(UsageStatus::NeedsLogin)),
        ] {
            // None is an auth-transport failure, not a signed-out answer.
            for signed_in in [Some(true), Some(false), None] {
                let clock = std::cell::Cell::new(5);
                let initialized = observed_control_response(
                    &claude_reply("initialize", json!({"models":[{"value":"opus"}]})),
                    "initialize",
                    || clock.get(),
                )
                .unwrap();
                let catalog = claude_catalog(&initialized);
                clock.set(10);
                let frame = match &quota {
                    Ok(value) => claude_reply("usage", value.clone()),
                    Err(message) => json!({"type":"control_response", "response": {
                        "subtype":"error", "request_id":"usage", "error": message,
                    }}),
                };
                let usage = observed_control_response(&frame, "usage", || clock.get()).unwrap();
                assert_eq!(usage.observed_at, 10);
                let (auth_ready, auth_wait) = tokio::sync::oneshot::channel::<()>();
                let (close_ready, close_wait) = tokio::sync::oneshot::channel::<()>();
                let auth_clock = &clock;
                let auth = async move {
                    auth_wait.await.unwrap();
                    match signed_in {
                        Some(logged_in) => observed_json(&serde_json::to_vec(&json!({
                            "loggedIn": logged_in, "email":"user@example.com", "subscriptionType":"max",
                        })).unwrap(), || auth_clock.get()),
                        None => Err("synthetic auth transport failure".into()),
                    }
                };
                let usage = after_close(Ok(ClaudeSession { catalog, usage }), async {
                    close_wait.await.unwrap();
                });
                let mut completion = Box::pin(read_claude_observations(auth, usage));
                assert_pending(completion.as_mut());
                clock.set(30);
                auth_ready.send(()).unwrap();
                assert_pending(completion.as_mut());
                clock.set(40);
                close_ready.send(()).unwrap();
                let outcome = completed_probe(completion.await);
                let expected = if signed_in == Some(false) {
                    Some(UsageStatus::NeedsLogin)
                } else {
                    expected
                };
                match (expected, outcome) {
                    (None, Outcome::Failed(message)) => assert!(!message.is_empty()),
                    (
                        Some(status),
                        Outcome::Answered {
                            identity,
                            snapshot,
                            catalog,
                        },
                    ) => {
                        assert_eq!(snapshot.status, status);
                        assert_eq!(
                            snapshot.observed_at,
                            if signed_in == Some(false) { 30 } else { 10 }
                        );
                        assert_eq!(catalog.unwrap().observed_at, 5);
                        assert_eq!(identity.is_some(), signed_in == Some(true));
                    }
                    (_, other) => panic!("unexpected sparse-quota/auth result: {other:?}"),
                }
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn codex_sparse_quota_fails_without_publishing_a_replacement_after_late_models() {
        for (quota, expected) in [
            (Ok(json!({})), None),
            (Ok(json!({"rateLimits": null})), None),
            (
                Ok(
                    json!({"rateLimitsByLimitId":{"spark":{"limitName":"Spark","secondary":{"usedPercent":20,"windowDurationMins":10080}}}}),
                ),
                None,
            ),
            (
                Ok(
                    json!({"rateLimitsByLimitId": {"codex": {"primary":{"usedPercent":"unknown"}}}}),
                ),
                None,
            ),
            (
                Ok(json!({"ordinaryUsageAllowed": true, "rateLimits": null})),
                Some(UsageStatus::Ok),
            ),
            (
                Ok(json!({"ordinaryUsageAllowed": false, "rateLimits": null})),
                Some(UsageStatus::Limited),
            ),
            (
                Ok(json!({"rateLimits":{"rateLimitReachedType":"rate_limit_reached"}})),
                Some(UsageStatus::Limited),
            ),
            (
                Ok(json!({"rateLimits":{"primary":{"usedPercent":25}}})),
                Some(UsageStatus::Ok),
            ),
            (
                Err(json!({"code":-32601,"message":"method not found"})),
                Some(UsageStatus::Unavailable),
            ),
            (
                Err(json!({"code":-1,"message":"401 unauthorized"})),
                Some(UsageStatus::NeedsLogin),
            ),
        ] {
            // Signed-in, signed-out, API-key and failed account/read controls.
            for account_kind in 0..4 {
                let clock = std::cell::Cell::new(10);
                let mut answers = CodexAnswers::default();
                answers.take(
                    match &quota {
                        Ok(value) => json!({"id":3,"result":value}),
                        Err(error) => json!({"id":3,"error":error}),
                    },
                    || clock.get(),
                );
                assert_eq!(answers.limits.as_ref().unwrap().observed_at, 10);
                let (nonquota_ready, nonquota_wait) = tokio::sync::oneshot::channel::<()>();
                let (close_ready, close_wait) = tokio::sync::oneshot::channel::<()>();
                let nonquota_clock = &clock;
                let collected = async move {
                    nonquota_wait.await.unwrap();
                    let account = match account_kind {
                        0 => {
                            json!({"id":2,"result":{"account":{"type":"chatgpt","email":"user@example.com","planType":"pro"}}})
                        }
                        1 => json!({"id":2,"result":{"account":null,"requiresOpenaiAuth":true}}),
                        2 => {
                            json!({"id":2,"result":{"account":{"type":"apiKey"},"requiresOpenaiAuth":true}})
                        }
                        _ => {
                            json!({"id":2,"error":{"code":-1,"message":"synthetic account transport failure"}})
                        }
                    };
                    answers.take(account, || nonquota_clock.get());
                    answers.take(
                        json!({"id":4,"result":{"data":[{"model":"gpt-5"}]}}),
                        || nonquota_clock.get(),
                    );
                    Ok(answers.finish())
                };
                let mut completion = Box::pin(async {
                    finish_codex_probe(
                        after_close(collected.await, async {
                            close_wait.await.unwrap();
                        })
                        .await,
                    )
                });
                assert_pending(completion.as_mut());
                clock.set(30);
                nonquota_ready.send(()).unwrap();
                assert_pending(completion.as_mut());
                clock.set(40);
                close_ready.send(()).unwrap();
                let outcome = completed_probe(completion.await);
                let expected = match account_kind {
                    1 => Some(UsageStatus::NeedsLogin),
                    2 => Some(UsageStatus::Unavailable),
                    _ => expected,
                };
                match (expected, outcome) {
                    (None, Outcome::Failed(message)) => assert!(!message.is_empty()),
                    (
                        Some(status),
                        Outcome::Answered {
                            identity,
                            snapshot,
                            catalog,
                        },
                    ) => {
                        assert_eq!(snapshot.status, status);
                        assert_eq!(
                            snapshot.observed_at,
                            if matches!(account_kind, 1 | 2) {
                                30
                            } else {
                                10
                            }
                        );
                        assert_eq!(catalog.unwrap().observed_at, 30);
                        assert_eq!(identity.is_some(), account_kind == 0);
                    }
                    (_, other) => panic!("unexpected sparse-quota/account result: {other:?}"),
                }
            }
        }
    }

    /// A fake CLI stands in for the provider's: the probe has to speak the
    /// protocol, read only the answer it asked for, and leave nothing running.
    #[tokio::test]
    async fn a_scripted_claude_answers_through_the_stream_protocol() {
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("claude");
        std::fs::write(
            &script,
            r#"#!/bin/sh
if [ "$1" = auth ]; then
  echo '{"loggedIn": true, "email": "user@example.com", "subscriptionType": "max"}'
  exit 0
fi
read init
echo 'not json'
echo '{"type":"control_response","response":{"subtype":"success","request_id":"cagents-usage-initialize","response":{"models":[{"value":"opus","displayName":"Opus"}]}}}'
read usage
echo '{"type":"control_response","response":{"subtype":"success","request_id":"someone-else","response":{}}}'
echo '{"type":"control_response","response":{"subtype":"success","request_id":"cagents-usage","response":{"subscription_type":"max","rate_limits":{"limits":[{"kind":"session","group":"session","percent":25,"resets_at":null,"is_active":true}]}}}}'
sleep 30
"#,
        )
        .unwrap();
        make_executable(&script);
        let account = Account::system(Provider::Claude);
        let Probed {
            identity,
            snapshot,
            catalog,
            ..
        } = probe_claude(&account, &script).await.unwrap();
        let models = catalog.unwrap().catalog.models;
        assert_eq!(identity.unwrap().email.as_deref(), Some("user@example.com"));
        assert_eq!(models.len(), 1, "initialize listed one model");
        assert_eq!(snapshot.windows.len(), 1);
        assert!(snapshot.windows[0].binding);
        assert_eq!(snapshot.status, UsageStatus::Ok);
    }

    #[tokio::test]
    async fn a_signed_out_claude_finishes_auth_before_reading_its_catalog() {
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("claude");
        std::fs::write(
            &script,
            r#"#!/bin/sh
auth_pid="${0%/*}/auth-pid"
if [ "$1" = auth ]; then
  printf '%s\n' "$$" > "$auth_pid"
  echo '{"loggedIn": false}'
  exit 1
fi
IFS= read -r pid < "$auth_pid" || exit 2
if kill -0 "$pid" 2>/dev/null; then exit 3; fi
IFS= read -r init
echo '{"type":"control_response","response":{"subtype":"success","request_id":"cagents-usage-initialize","response":{"models":[{"value":"opus"}]}}}'
IFS= read -r usage
echo '{"type":"control_response","response":{"subtype":"error","request_id":"cagents-usage","error":"Not logged in"}}'
"#,
        )
        .unwrap();
        make_executable(&script);
        let Probed {
            identity,
            snapshot,
            catalog,
            ..
        } = probe_claude(&Account::system(Provider::Claude), &script)
            .await
            .unwrap();
        assert!(identity.is_none());
        assert_eq!(snapshot.status, UsageStatus::NeedsLogin);
        assert_eq!(catalog.unwrap().catalog.models.len(), 1);
    }

    #[tokio::test]
    async fn a_stale_codex_login_asks_for_a_login() {
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("codex");
        let error = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("fixtures/accounts/codex-rate-limits-401.json"),
        )
        .unwrap();
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
read initialize
echo '{{"method":"remoteControl/status/changed","params":{{}}}}'
echo '{{"id":1,"result":{{"codexHome":"/tmp"}}}}'
read initialized
read account
read limits
read models
echo '{{"id":4,"result":{{"data":[{{"model":"gpt-5","displayName":"GPT-5"}}]}}}}'
echo '{{"id":2,"result":{{"account":{{"type":"chatgpt","email":"user@example.com","planType":"plus"}},"requiresOpenaiAuth":true}}}}'
printf '%s\n' '{}'
cat >/dev/null
"#,
                error.trim()
            ),
        )
        .unwrap();
        make_executable(&script);
        let Probed {
            identity,
            snapshot,
            catalog,
            ..
        } = probe_codex(&Account::system(Provider::Codex), &script)
            .await
            .unwrap();
        let models = catalog.unwrap().catalog.models;
        assert_eq!(identity.unwrap().plan.as_deref(), Some("plus"));
        assert_eq!(models.len(), 1, "a signed-out Codex still lists its models");
        assert_eq!(snapshot.status, UsageStatus::NeedsLogin);
        assert!(snapshot.windows.is_empty());
    }

    #[tokio::test]
    async fn codex_account_sessions_use_private_temp_directories() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = tempfile::tempdir().unwrap();
        let script = fixture.path().join("codex");
        let record = fixture.path().join("temp-dir");
        std::fs::write(
            &script,
            r#"#!/bin/sh
test "$1" = app-server || exit 1
test "$TMP" = "$TMPDIR" && test "$TEMP" = "$TMPDIR" || exit 1
printf '%s' "$TMPDIR" > "${0%/*}/temp-dir"
printf '%s\n' '{"ready":true}'
exec /bin/cat >/dev/null
"#,
        )
        .unwrap();
        make_executable(&script);
        let account = Account::system(Provider::Codex);
        let start = || {
            let mut command = command_with_path(&account, &script, None);
            command.arg("app-server").env("TMPDIR", fixture.path());
            Session::spawn_inner(command, true)
        };
        let read_temp = || PathBuf::from(OsString::from_vec(std::fs::read(&record).unwrap()));

        let mut first = start().await.unwrap();
        assert_eq!(first.next().await.unwrap()["ready"], true);
        let first_path = read_temp();
        assert!(first_path.is_absolute());
        assert_ne!(first_path, std::env::temp_dir());
        assert_eq!(
            std::fs::metadata(&first_path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        std::fs::write(first_path.join("marker"), b"temporary").unwrap();

        let mut second = start().await.unwrap();
        assert_eq!(second.next().await.unwrap()["ready"], true);
        let second_path = read_temp();
        assert_ne!(first_path, second_path);
        first.close().await;
        assert!(first_path.starts_with(fixture.path().canonicalize().unwrap()));
        // Reclamation needs a complete census. The focused codex_temp tests
        // cover that proof and retention under churn independently.
        #[cfg(target_os = "macos")]
        assert!(
            first_path.is_dir(),
            "Darwin retains potentially occupied directories"
        );
        assert!(second_path.is_dir());
        second.close().await;
        #[cfg(target_os = "macos")]
        assert!(second_path.is_dir());
    }

    #[tokio::test]
    async fn a_cli_that_exits_without_answering_is_a_failure() {
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("codex");
        std::fs::write(&script, "#!/bin/sh\nexit 3\n").unwrap();
        make_executable(&script);
        assert!(
            probe_codex(&Account::system(Provider::Codex), &script)
                .await
                .is_err()
        );
    }

    /// Signing a managed account out runs its CLI's own logout in its home,
    /// and never touches the system account.
    #[cfg(feature = "host")]
    #[tokio::test]
    async fn logout_selects_the_managed_home_and_refuses_the_system_account() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let account = Account::managed(Provider::Codex, uuid::Uuid::new_v4(), home.clone());
        let program = directory.path().join("codex");
        let command = logout_command(&account, &program, None).unwrap();
        let command = command.as_std();
        assert_eq!(command.get_program(), program.as_os_str());
        assert!(command.get_args().eq(["logout"]));
        assert_eq!(
            command
                .get_envs()
                .find_map(|(name, value)| (name == "CODEX_HOME").then_some(value)),
            Some(Some(home.as_os_str()))
        );
        assert!(logout(Account::system(Provider::Codex)).await.is_err());
    }

    /// A shell's startup files decide where a terminal finds the CLI, and
    /// may greet the reader first or leave a job running that holds the
    /// output open; a shell that never answers leaves the search to this
    /// process's own `PATH`, without holding anything up.
    #[cfg(not(target_os = "linux"))]
    #[tokio::test]
    async fn the_cli_is_looked_for_where_the_readers_shell_would_look() {
        let directory = tempfile::tempdir().unwrap();
        let bin = directory.path().join("shell bin");
        std::fs::create_dir_all(&bin).unwrap();
        let cli = bin.join("codex");
        std::fs::write(&cli, "#!/bin/sh\n").unwrap();
        make_executable(&cli);
        let shell = directory.path().join("shell");
        let asked = directory.path().join("asked");
        let expected_flags = if cfg!(target_os = "macos") {
            "-il -c"
        } else {
            "-i -c"
        };
        std::fs::write(
            &shell,
            format!(
                "#!/bin/sh\n\
                 [ \"$1 $2\" = '{expected_flags}' ] || exit 9\n\
                 [ -z \"${{DISPLAY-}}${{WAYLAND_DISPLAY-}}${{SSH_ASKPASS-}}\" ] || exit 8\n\
                 printf '%s' \"$3\" > '{}'\n\
                 printf 'Welcome back\\0__cagents_path__'\n\
                 sleep 30 &\n\
                 PATH='relative:{}' eval \"$3\"\n",
                asked.display(),
                bin.display()
            ),
        )
        .unwrap();
        make_executable(&shell);
        let path = shell_path(&shell, Duration::from_secs(5)).await.unwrap();
        assert_eq!(std::fs::read_to_string(&asked).unwrap(), SHELL_PATH_COMMAND);
        assert_eq!(path, OsString::from(format!("relative:{}", bin.display())));
        assert_eq!(find_executable("codex", Some(&path)), Some(cli));
        assert_eq!(find_executable("claude", Some(&path)), None);

        let silent = directory.path().join("silent");
        std::fs::write(&silent, "#!/bin/sh\nexec sleep 30\n").unwrap();
        make_executable(&silent);
        let timeout = Duration::from_millis(200);
        let started = std::time::Instant::now();
        assert_eq!(shell_path(&silent, timeout).await, None);
        assert!(
            started.elapsed() < timeout + EXIT_GRACE,
            "a shell out of time is not given a grace to exit"
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_shell_that_rejects_login_command_mode_still_supplies_a_path() {
        let directory = tempfile::tempdir().unwrap();
        let shell = directory.path().join("shell");
        std::fs::write(
            &shell,
            r#"#!/bin/sh
[ "$1 $2" = '-i -c' ] || exit 9
PATH=/fixture/bin eval "$3"
"#,
        )
        .unwrap();
        make_executable(&shell);
        assert_eq!(
            shell_path(&shell, Duration::from_secs(5)).await,
            Some("/fixture/bin".into())
        );
    }

    #[test]
    fn the_path_is_read_past_a_greeting() {
        assert_eq!(
            path_from_output(b"Hello\nthere, no newline__cagents_path__5:/a:/b\0"),
            Some(OsString::from("/a:/b"))
        );
        assert_eq!(
            path_from_output(b"a NUL\0and __cagents_path__ named__cagents_path__2:/c\0late"),
            Some(OsString::from("/c")),
            "a greeting's NUL or marker is not the value"
        );
        assert_eq!(
            path_from_output(b"__cagents_path__22:/x__cagents_path__2:/y\0"),
            Some(OsString::from("/x__cagents_path__2:/y")),
            "a PATH that holds the marker is read whole"
        );
        assert_eq!(path_from_output(b"__cagents_path__0:\0"), None);
        assert_eq!(path_from_output(b"/a:/b\0"), None, "no marker, no value");
        assert_eq!(
            path_from_output(b"__cagents_path__4:/d\0"),
            None,
            "a value of the wrong length is not taken"
        );
        assert_eq!(
            path_from_output(b"__cagents_path__4:/d/e"),
            None,
            "a value cut off is not taken"
        );
        assert_eq!(path_from_output(b"__cagents_path__+2:/f\0"), None);
        assert_eq!(path_from_output(b""), None);
    }

    fn make_executable(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_probe_excludes_an_alias_of_its_home_and_keeps_the_legacy_lock() {
        let directory = tempfile::tempdir().unwrap();
        let bin = directory.path().join("bin");
        let home = directory.path().join("home");
        let alias = directory.path().join("alias");
        let unrelated = directory.path().join("unrelated");
        for directory in [&bin, &home, &unrelated] {
            std::fs::create_dir(directory).unwrap();
        }
        std::os::unix::fs::symlink(&home, &alias).unwrap();
        let program = bin.join("codex");
        std::fs::write(&program, "#!/bin/sh\n").unwrap();
        make_executable(&program);

        let primary = Account::managed(Provider::Codex, uuid::Uuid::from_u128(1), home);
        let alias = Account::linked(Provider::Codex, uuid::Uuid::from_u128(2), alias);
        let unrelated = Account::managed(Provider::Codex, uuid::Uuid::from_u128(3), unrelated);
        let cache = Cache::at(directory.path().join("cache"));
        let prepare = |account: &Account| {
            prepare(
                account,
                Some(&cache),
                Reuse::Never,
                0,
                Some(bin.as_os_str()),
            )
        };
        assert_ne!(primary.id(), alias.id());
        assert_eq!(primary.cache_key(), alias.cache_key());

        let held = prepare(&primary);
        assert!(matches!(&held, Prepared::Probe { lock: Some(_), .. }));
        assert!(matches!(prepare(&alias), Prepared::Done(Outcome::Busy)));
        assert!(matches!(
            prepare(&unrelated),
            Prepared::Probe { lock: Some(_), .. }
        ));
        assert!(
            cache
                .try_probe_lock(&primary.lock_name())
                .unwrap()
                .is_none()
        );
        assert!(cache.try_probe_lock(&alias.lock_name()).unwrap().is_some());
        drop(held);
        assert!(matches!(
            prepare(&alias),
            Prepared::Probe { lock: Some(_), .. }
        ));

        let legacy_only = cache
            .try_account_probe_lock(&primary, None)
            .unwrap()
            .unwrap();
        assert!(matches!(prepare(&primary), Prepared::Done(Outcome::Busy)));
        assert!(matches!(
            prepare(&alias),
            Prepared::Probe { lock: Some(_), .. }
        ));
        drop(legacy_only);
    }

    /// Another window's cached answer stands in for a reading only when it
    /// is a complete one: figures a running conversation advanced past the
    /// inventory's reading, or an entry from before inventory stamps, would
    /// otherwise pass the older plan, credits and windows off as current.
    #[test]
    fn only_a_complete_cached_reading_answers_an_ordinary_probe_for_usage() {
        let directory = tempfile::tempdir().unwrap();
        let bin = directory.path().join("bin");
        let home = directory.path().join("home");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let account = Account::managed(Provider::Codex, uuid::Uuid::new_v4(), home);
        let program = bin.join(account.provider.executable());
        std::fs::write(&program, "#!/bin/sh\n").unwrap();
        make_executable(&program);
        let cache = Cache::at(directory.path().join("cache"));
        let key = account.cache_key().unwrap();
        let now = now_ms();
        let observed_at = now - 1_000;
        let answers_from_cache = |inventory_observed_at, reuse| {
            cache
                .store(
                    &key,
                    Entry {
                        identity: None,
                        snapshot: UsageSnapshot::state(UsageStatus::Ok, "", observed_at),
                        inventory_observed_at,
                    },
                )
                .unwrap();
            match prepare(&account, Some(&cache), reuse, now, Some(bin.as_os_str())) {
                Prepared::Done(Outcome::Answered { snapshot, .. }) => {
                    assert_eq!(snapshot.source, UsageSource::Cache);
                    true
                }
                Prepared::Probe { .. } => false,
                Prepared::Done(_) => panic!("neither a cached answer nor a probe"),
            }
        };
        let partial = Some(observed_at - 2 * STALE_AFTER);
        assert!(answers_from_cache(Some(observed_at), Reuse::Reading));
        assert!(!answers_from_cache(Some(observed_at), Reuse::Never));
        assert!(!answers_from_cache(partial, Reuse::Reading));
        assert!(!answers_from_cache(None, Reuse::Reading));
        // Asking only who is signed in, any recent answer serves.
        assert!(answers_from_cache(partial, Reuse::Login));
        assert!(answers_from_cache(None, Reuse::Login));
    }

    /// An ACP account's answer stands, without starting its CLI, while
    /// nothing it depends on changed and it is young enough to trust; an
    /// explicit refresh, a changed sign-in record or an answer it does not
    /// vouch for is probed. An agent installed but never run is signed out
    /// without being started.
    #[test]
    fn an_acp_account_is_probed_only_when_its_answer_can_have_changed() {
        const CHILD: &str = "CAGENTS_ACP_PREPARE_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            // The child reads its homes from these, never the reader's own.
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "account::probe::tests::an_acp_account_is_probed_only_when_its_answer_can_have_changed",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("HOME", root)
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("XDG_DATA_HOME", root.join("data"))
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let root = PathBuf::from(std::env::var_os("HOME").unwrap());
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for program in ["muse", "agy"] {
            std::fs::write(bin.join(program), "#!/bin/sh\nexit 99\n").unwrap();
            make_executable(&bin.join(program));
        }
        let muse = Account::system(Provider::Muse);
        let sign_in = inputs::muse_sign_in(&muse, &|name| std::env::var(name).ok()).unwrap();
        std::fs::create_dir_all(sign_in.parent().unwrap()).unwrap();
        std::fs::write(&sign_in, b"{}").unwrap();
        let cache = Cache::at(root.join("cache"));
        let key = muse.cache_key().unwrap();
        let path = Some(bin.as_os_str());
        let now = crate::chat::now_ms().unwrap();
        // Answered from the cache, as opposed to probed.
        let reused = |reuse| match prepare(&muse, Some(&cache), reuse, now, path) {
            Prepared::Done(Outcome::Answered { snapshot, .. }) => {
                assert_eq!(snapshot.source, UsageSource::Cache);
                assert_eq!(snapshot.observed_at, now);
                Some(snapshot.status)
            }
            Prepared::Done(_) => panic!("neither answered nor probed"),
            Prepared::Probe { .. } => None,
        };
        let Prepared::Probe { fingerprint, .. } =
            prepare(&muse, Some(&cache), Reuse::Reading, now, path)
        else {
            panic!("a first look did not probe");
        };
        let fingerprint = fingerprint.expect("Muse's inputs are read");
        // Older than another window's answer would be shared for.
        let observed_at = now - STALE_AFTER - 1;
        let store = |status| {
            let mut snapshot = UsageSnapshot::state(status, "probed", observed_at);
            snapshot.source = UsageSource::Probe;
            let entry = Entry {
                identity: None,
                snapshot,
                inventory_observed_at: Some(observed_at),
            };
            cache
                .store_observed(&key, entry, Some(fingerprint.clone()))
                .unwrap();
        };
        store(UsageStatus::Ok);
        assert_eq!(reused(Reuse::Reading), Some(UsageStatus::Ok));
        assert_eq!(reused(Reuse::Never), None);
        store(UsageStatus::NeedsLogin);
        assert_eq!(reused(Reuse::Reading), Some(UsageStatus::NeedsLogin));
        // No allowance changes with a subscription bought elsewhere.
        store(UsageStatus::Limited);
        assert_eq!(reused(Reuse::Reading), None);
        store(UsageStatus::Ok);
        std::fs::write(&sign_in, b"{\"signed\": \"again\"}").unwrap();
        assert_eq!(reused(Reuse::Reading), None);

        // Antigravity is installed, but has never run: no ~/.gemini.
        let agy = Account::system(Provider::Antigravity);
        match prepare(&agy, Some(&cache), Reuse::Reading, now, path) {
            Prepared::Done(Outcome::Answered { snapshot, .. }) => {
                assert_eq!(snapshot.status, UsageStatus::NeedsLogin);
                assert_eq!(
                    snapshot.detail.as_deref(),
                    Some("Not signed in to Antigravity")
                );
            }
            _ => panic!("an Antigravity that never ran was started"),
        }
        // The reader asking, or a sign-in's check, asks the agent anyway.
        assert!(matches!(
            prepare(&agy, Some(&cache), Reuse::Never, now, path),
            Prepared::Probe { .. }
        ));
        // A cached sign-in stands when the home is absent. Once the usage
        // schedule is due, even an old input fingerprint cannot skip the probe.
        let mut snapshot = UsageSnapshot::state(
            UsageStatus::Ok,
            "Antigravity does not report usage limits",
            observed_at,
        );
        snapshot.source = UsageSource::Probe;
        let key = agy.cache_key().unwrap();
        cache
            .store_observed(
                &key,
                Entry {
                    identity: None,
                    snapshot: snapshot.clone(),
                    inventory_observed_at: Some(observed_at),
                },
                Some("old probe inputs".into()),
            )
            .unwrap();
        assert!(matches!(
            prepare(&agy, Some(&cache), Reuse::Reading, now, path),
            Prepared::Probe {
                fingerprint: None,
                ..
            }
        ));
        // A recent check is shared with other windows on the ordinary schedule.
        snapshot.observed_at = now - 1;
        cache
            .store(
                &key,
                Entry {
                    identity: None,
                    inventory_observed_at: Some(snapshot.observed_at),
                    snapshot,
                },
            )
            .unwrap();
        assert!(matches!(
            prepare(&agy, Some(&cache), Reuse::Reading, now, path),
            Prepared::Done(Outcome::Answered { snapshot, .. })
                if snapshot.source == UsageSource::Cache
        ));
        assert!(matches!(
            prepare(&agy, Some(&cache), Reuse::Routing, now, path),
            Prepared::Probe { .. }
        ));
    }

    #[test]
    fn a_failed_quota_read_keeps_earlier_figures_and_publishes_the_new_plan_and_catalog() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path().join("cache"));
        let key = "agy:fixture";
        let now = now_ms();
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
        assert!(!cache.retain_antigravity_quota(key, now, None, None));
        snapshot.windows.push(crate::account::UsageWindow {
            key: "agy:Gemini Models:gemini-5h".into(),
            kind: crate::account::WindowKind::Scoped,
            label: "Gemini Models · 5-hour".into(),
            used: 0.3,
            resets_at: None,
            span_secs: Some(18_000),
            binding: false,
        });
        let mut entry = Entry {
            identity: Some(Identity::default()),
            snapshot,
            inventory_observed_at: Some(now),
        };
        cache
            .store_observed(key, entry.clone(), Some("fixture".into()))
            .unwrap();
        let catalog = Catalog {
            models: vec![Model {
                id: "gemini-fixture".into(),
                label: "Test model".into(),
                reasoning: Vec::new(),
            }],
            observed_at: now,
            default_model: None,
            reasoning_defaults: Default::default(),
        };
        assert!(cache.retain_antigravity_quota(
            key,
            now + 1,
            Some("Fixture Plan".into()),
            Some(catalog.clone().into())
        ));
        entry.snapshot.plan_display_name = Some("Fixture Plan".into());
        entry.identity.as_mut().unwrap().plan = Some("Fixture Plan".into());
        assert_eq!(cache.load(now).get(key), Some(&entry));
        assert_eq!(cache.unchanged(key, "fixture", now + 1, 2), Some(entry));
        assert_eq!(
            cache.catalogs(now).get(&Provider::Antigravity),
            Some(&catalog)
        );
    }

    /// The system Claude login's two records, as the probe reads them: the
    /// one in `~/.claude`, which earlier cagents launches kept, disputes the
    /// login the CLI reported until a sign-in settles which is right.
    #[test]
    fn a_second_record_disputes_the_reported_login_until_a_sign_in_settles_it() {
        use super::super::claude::RecordedLogin;
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path().join("cache"));
        const NOW: u64 = 1_000_000_000;
        let key = "claude:/home/a/.claude";
        let reported = |email: &str| Identity {
            email: Some(email.into()),
            ..Identity::default()
        };
        let names = |email: &str| RecordedLogin::Login(email.into());
        let observe = |identity: Identity, observed_at: u64| {
            cache
                .store(
                    key,
                    Entry {
                        identity: Some(identity),
                        snapshot: UsageSnapshot::state(UsageStatus::Ok, "", observed_at),
                        inventory_observed_at: Some(observed_at),
                    },
                )
                .unwrap();
        };
        let me = || reported("me@example.com");
        // Without a second record there is nothing to dispute.
        assert_eq!(
            dispute(RecordedLogin::Nobody, &cache, key, &me(), NOW),
            None
        );

        let disputed = dispute(names("other@example.com"), &cache, key, &me(), NOW);
        assert_eq!(disputed.as_deref(), Some("other@example.com"));
        observe(
            Identity {
                disputed_by: disputed,
                ..me()
            },
            1,
        );
        assert_eq!(
            dispute(names("other@example.com"), &cache, key, &me(), NOW).as_deref(),
            Some("other@example.com")
        );

        // A sign-in that cagents ran finishes; the next probe settles it.
        cache
            .settle(
                key,
                Some(super::super::cache::Settled::SignedIn { at: NOW - 1_000 }),
            )
            .unwrap();
        assert_eq!(
            dispute(names("other@example.com"), &cache, key, &me(), NOW),
            None
        );
        observe(me(), 2);
        assert_eq!(
            dispute(names("other@example.com"), &cache, key, &me(), NOW),
            None
        );

        // The second record is written by a sign-in of its own: shown again.
        let disputed = dispute(names("third@example.com"), &cache, key, &me(), NOW);
        assert_eq!(disputed.as_deref(), Some("third@example.com"));
        observe(
            Identity {
                disputed_by: disputed,
                ..me()
            },
            3,
        );
        // A record the CLI could not report, or a probe that names no login,
        // says nothing new: what was shown stays.
        assert_eq!(
            dispute(RecordedLogin::Unknown, &cache, key, &me(), NOW).as_deref(),
            Some("third@example.com")
        );
        assert_eq!(
            dispute(
                names("third@example.com"),
                &cache,
                key,
                &Identity::default(),
                NOW
            ),
            None
        );
        assert_eq!(
            dispute(names("third@example.com"), &cache, key, &me(), NOW).as_deref(),
            Some("third@example.com")
        );
        // A sign-in in the reader's own terminal changes the login the CLI's
        // record names, which settles it too.
        assert_eq!(
            dispute(
                names("third@example.com"),
                &cache,
                key,
                &reported("new@example.com"),
                NOW
            ),
            None
        );
        // Records that come to agree leave nothing settled behind.
        assert_eq!(
            dispute(
                names("new@example.com"),
                &cache,
                key,
                &reported("new@example.com"),
                NOW
            ),
            None
        );
        assert_eq!(cache.settled(key), None);
    }

    /// The second record is the one the CLI itself reports with the default
    /// home exported, and only the system Claude login without a home of the
    /// reader's choosing has one.
    #[tokio::test]
    async fn the_second_record_is_read_through_the_cli_with_the_default_home_exported() {
        use super::super::claude::RecordedLogin;
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        let home_text = home.to_str().unwrap().to_owned();
        let environment = |name: &str| (name == "HOME").then(|| home_text.clone());
        let system = Account::system(Provider::Claude);
        let second = second_home(&system, &environment).unwrap();
        assert_eq!(second, home.join(".claude"));
        let chosen = |name: &str| match name {
            "HOME" => Some(home_text.clone()),
            "CLAUDE_CONFIG_DIR" => Some(format!("{home_text}/claude-config")),
            _ => None,
        };
        assert_eq!(second_home(&system, &chosen), None);
        // The default an earlier cagents terminal exported is no home of the
        // reader's choosing; the same value set by the reader is.
        let spelled = |terminal: bool| {
            let home_text = home_text.clone();
            move |name: &str| match name {
                "HOME" => Some(home_text.clone()),
                "CLAUDE_CONFIG_DIR" => Some(format!("{home_text}/.claude")),
                "CAGENTS_TERMINAL_ID" if terminal => Some("terminal".to_owned()),
                _ => None,
            }
        };
        assert_eq!(
            second_home(&system, &spelled(true)),
            Some(home.join(".claude"))
        );
        assert_eq!(second_home(&system, &spelled(false)), None);
        assert_eq!(
            second_home(&Account::system(Provider::Codex), &environment),
            None
        );
        let linked = Account::linked(Provider::Claude, uuid::Uuid::from_u128(2), home.clone());
        assert_eq!(second_home(&linked, &environment), None);

        let program = directory.path().join("claude");
        std::fs::write(
            &program,
            r#"#!/bin/sh
[ "$1 $2 $3" = "auth status --json" ] || exit 2
case "$CLAUDE_CONFIG_DIR" in
  */home/.claude) printf '{"loggedIn":true,"email":"other@example.com"}' ;;
  *) exit 3 ;;
esac
"#,
        )
        .unwrap();
        make_executable(&program);
        // Claude Code has not kept a record there.
        assert_eq!(
            second_login(&system, &program, None, &second).await,
            RecordedLogin::Nobody
        );
        std::fs::write(second.join(".claude.json"), "{}").unwrap();
        assert_eq!(
            second_login(&system, &program, None, &second).await,
            RecordedLogin::Login("other@example.com".into())
        );
        // A CLI that fails says nothing either way.
        let elsewhere = directory.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join(".claude.json"), "{}").unwrap();
        assert_eq!(
            second_login(&system, &program, None, &elsewhere).await,
            RecordedLogin::Unknown
        );
    }

    #[tokio::test]
    async fn overlapping_path_refreshes_share_one_read_and_failure_keeps_owned_readers() {
        use std::future::Future;
        let cache = ShellPathRefresh::new();
        let calls = std::cell::Cell::new(0);
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let first_path = OsString::from("/first/private/bin");
        let mut first = Box::pin(cache.refresh(|| async {
            calls.set(calls.get() + 1);
            released.await.unwrap();
            Some(first_path.clone())
        }));
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(first.as_mut().poll(&mut context).is_pending());
        let mut waiting = Box::pin(cache.refresh(|| async {
            calls.set(calls.get() + 1);
            Some(OsString::from("/must/not/read"))
        }));
        assert!(waiting.as_mut().poll(&mut context).is_pending());
        release.send(()).unwrap();
        let (first, waiting) = tokio::join!(first, waiting);
        assert_eq!(
            calls.get(),
            1,
            "overlapping requests share the settled read"
        );
        assert_eq!(first, Some(first_path.clone()));
        assert_eq!(waiting, first);
        let old_reader = cache.path().unwrap();
        let next = OsString::from("/new/installer/bin");
        assert_eq!(
            cache.refresh(|| async { Some(next.clone()) }).await,
            Some(next.clone())
        );
        assert_eq!(
            old_reader, first_path,
            "published readers retain their owned path"
        );
        assert_eq!(cache.refresh(|| async { None }).await, Some(next.clone()));
        assert_eq!(cache.path(), Some(next));
        // No process-global PATH, shell, OnceCell or environment was changed.
    }

    #[tokio::test]
    async fn rediscovery_observes_executable_metadata_on_the_refreshed_path_without_running_it() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("old bin");
        let second = directory.path().join("new bin");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        let cache = ShellPathRefresh::new();
        let old = cache
            .refresh(|| async { Some(first.clone().into_os_string()) })
            .await
            .unwrap();
        assert!(find_executable("codex", Some(&old)).is_none());
        let codex = first.join("codex");
        std::fs::write(&codex, "not an executable program: metadata fixture only").unwrap();
        make_executable(&codex);
        assert_eq!(find_executable("codex", Some(&old)), Some(codex.clone()));
        std::fs::remove_file(codex).unwrap();
        let other = second.join("codex");
        std::fs::write(&other, "not an executable program: metadata fixture only").unwrap();
        make_executable(&other);
        let changed = cache
            .refresh(|| async { Some(second.clone().into_os_string()) })
            .await
            .unwrap();
        assert_eq!(find_executable("codex", Some(&changed)), Some(other));
        assert!(find_executable("codex", Some(&old)).is_none());
        assert_eq!(cache.refresh(|| async { None }).await, Some(changed));
        assert_eq!(
            old,
            first.into_os_string(),
            "existing readers never borrow replaced storage"
        );
    }

    #[tokio::test]
    async fn a_prepared_probe_command_keeps_its_selected_executable_and_path_together() {
        let cache = ShellPathRefresh::new();
        let selected = cache
            .refresh(|| async { Some(OsString::from("/old/node/bin:/old/cli/bin")) })
            .await;
        let _ = cache
            .refresh(|| async { Some(OsString::from("/new/node/bin:/new/cli/bin")) })
            .await;
        let command = command_with_path(
            &Account::system(Provider::Codex),
            Path::new("/old/cli/bin/codex"),
            selected.as_deref(),
        );
        assert_eq!(
            command.as_std().get_program(),
            OsStr::new("/old/cli/bin/codex")
        );
        let path = command
            .as_std()
            .get_envs()
            .find(|(key, _)| *key == OsStr::new("PATH"))
            .unwrap()
            .1;
        assert_eq!(path, selected.as_deref());
        assert_ne!(path, cache.path().as_deref());
        let missing = command_with_path(
            &Account::system(Provider::Codex),
            Path::new("/old/cli/bin/codex"),
            None,
        );
        assert!(
            !missing
                .as_std()
                .get_envs()
                .any(|(key, _)| key == OsStr::new("PATH")),
            "a missing captured path never substitutes a later published shell path"
        );
    }
}
